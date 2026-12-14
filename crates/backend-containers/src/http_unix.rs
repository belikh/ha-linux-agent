//! Minimal pure-Rust HTTP/1.1 client over Unix domain sockets.
//!
//! Avoids pulling in `hyper`/`reqwest` while supporting the Docker Engine and
//! Podman libpod REST APIs, including `Transfer-Encoding: chunked` responses.

use anyhow::{anyhow, bail, Context, Result};
use std::collections::HashMap;
use std::path::Path;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;
use tokio::time::timeout;

/// Maximum response size accepted from a local container daemon (16 MiB).
const MAX_RESPONSE_BYTES: usize = 16 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpResponse {
    pub status: u16,
    pub headers: HashMap<String, String>,
    pub body: Vec<u8>,
}

/// Sends a single HTTP/1.1 request over a Unix domain socket and parses the
/// full response.
pub async fn request_unix(
    socket: &Path,
    method: &str,
    path: &str,
    io_timeout: Duration,
) -> Result<HttpResponse> {
    timeout(io_timeout, async {
        let mut stream = UnixStream::connect(socket)
            .await
            .with_context(|| format!("connecting to container socket {}", socket.display()))?;

        let req = if method.eq_ignore_ascii_case("POST") {
            format!(
                "{method} {path} HTTP/1.1\r\nHost: localhost\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            )
        } else {
            format!("{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        };

        stream
            .write_all(req.as_bytes())
            .await
            .context("writing HTTP request to container socket")?;
        stream.flush().await.ok();

        let mut buf = Vec::new();
        let mut limited = stream.take((MAX_RESPONSE_BYTES + 1) as u64);
        limited
            .read_to_end(&mut buf)
            .await
            .context("reading HTTP response from container socket")?;
        if buf.len() > MAX_RESPONSE_BYTES {
            bail!("container daemon HTTP response exceeded {MAX_RESPONSE_BYTES} bytes");
        }

        parse_http_response(&buf)
    })
    .await
    .map_err(|_| anyhow!("timed out communicating with container socket {}", socket.display()))?
}

/// Parses a raw HTTP/1.1 response byte slice into status, lowercased headers,
/// and decoded body (handling both `Content-Length` and `Transfer-Encoding: chunked`).
pub fn parse_http_response(raw: &[u8]) -> Result<HttpResponse> {
    let header_end = find_subsequence(raw, b"\r\n\r\n")
        .ok_or_else(|| anyhow!("malformed HTTP response: missing header terminator"))?;

    let head_str = std::str::from_utf8(&raw[..header_end])
        .context("malformed HTTP response: headers are not valid UTF-8")?;
    let mut lines = head_str.split("\r\n");

    let status_line = lines
        .next()
        .ok_or_else(|| anyhow!("malformed HTTP response: empty status line"))?;
    let mut parts = status_line.split_whitespace();
    let version = parts
        .next()
        .ok_or_else(|| anyhow!("malformed HTTP status line: {status_line}"))?;
    if !version.starts_with("HTTP/1.") {
        bail!("unsupported HTTP version in status line: {status_line}");
    }
    let status: u16 = parts
        .next()
        .ok_or_else(|| anyhow!("missing HTTP status code in: {status_line}"))?
        .parse()
        .with_context(|| format!("invalid HTTP status code in: {status_line}"))?;

    let mut headers = HashMap::new();
    for line in lines {
        if let Some((name, val)) = line.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), val.trim().to_string());
        }
    }

    let raw_body = &raw[header_end + 4..];
    let is_chunked = headers
        .get("transfer-encoding")
        .map(|v| v.to_ascii_lowercase().contains("chunked"))
        .unwrap_or(false);

    let body = if is_chunked {
        decode_chunked_body(raw_body)?
    } else if let Some(cl_str) = headers.get("content-length") {
        let cl: usize = cl_str
            .parse()
            .with_context(|| format!("invalid Content-Length header: {cl_str}"))?;
        if raw_body.len() < cl {
            bail!(
                "truncated HTTP body: expected {cl} bytes, got {}",
                raw_body.len()
            );
        }
        raw_body[..cl].to_vec()
    } else {
        raw_body.to_vec()
    };

    Ok(HttpResponse {
        status,
        headers,
        body,
    })
}

/// Decodes an HTTP/1.1 `Transfer-Encoding: chunked` payload.
pub fn decode_chunked_body(mut data: &[u8]) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let crlf = find_subsequence(data, b"\r\n")
            .ok_or_else(|| anyhow!("malformed chunked body: missing chunk size terminator"))?;
        let size_line = std::str::from_utf8(&data[..crlf])
            .context("malformed chunked body: non-UTF-8 chunk size")?;
        // Strip optional chunk extensions (`;ext=val`).
        let size_hex = size_line.split(';').next().unwrap_or("").trim();
        let chunk_size = usize::from_str_radix(size_hex, 16)
            .with_context(|| format!("invalid chunk size '{size_hex}'"))?;

        data = &data[crlf + 2..];
        if chunk_size == 0 {
            break;
        }
        if data.len() < chunk_size + 2 {
            bail!("truncated chunked body: expected {chunk_size} bytes");
        }
        out.extend_from_slice(&data[..chunk_size]);
        if &data[chunk_size..chunk_size + 2] != b"\r\n" {
            bail!("malformed chunked body: missing CRLF after chunk payload");
        }
        data = &data[chunk_size + 2..];
    }
    Ok(out)
}

fn find_subsequence(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_content_length_response() {
        let raw = b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 13\r\n\r\n{\"ok\":true}!!\x00";
        let resp = parse_http_response(raw).unwrap();
        assert_eq!(resp.status, 200);
        assert_eq!(resp.body, b"{\"ok\":true}!!");
    }

    #[test]
    fn parses_chunked_response_with_extensions_and_trailers() {
        let raw = concat!(
            "HTTP/1.1 200 OK\r\n",
            "Content-Type: application/json\r\n",
            "Transfer-Encoding: chunked\r\n",
            "\r\n",
            "5;ext=foo\r\n",
            "[{\"Id\r\n",
            "A\r\n",
            "\":\"abc123\"\r\n",
            "2\r\n",
            "}]\r\n",
            "0\r\n",
            "X-Trailer: done\r\n",
            "\r\n"
        );
        let resp = parse_http_response(raw.as_bytes()).unwrap();
        assert_eq!(resp.status, 200);
        assert_eq!(std::str::from_utf8(&resp.body).unwrap(), "[{\"Id\":\"abc123\"}]");
    }

    #[test]
    fn parses_204_no_content_response() {
        let raw = b"HTTP/1.1 204 No Content\r\n\r\n";
        let resp = parse_http_response(raw).unwrap();
        assert_eq!(resp.status, 204);
        assert!(resp.body.is_empty());
    }

    #[test]
    fn rejects_malformed_or_truncated_responses() {
        assert!(parse_http_response(b"not http at all").is_err());
        assert!(
            parse_http_response(b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\nshort").is_err()
        );
        assert!(
            parse_http_response(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nab")
                .is_err()
        );
    }
}
