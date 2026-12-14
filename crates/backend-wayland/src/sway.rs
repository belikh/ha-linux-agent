use std::path::PathBuf;

use ha_agent_core::model::SensorState;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;
use tracing::warn;

pub const SWAY_IPC_MAGIC: &[u8; 6] = b"i3-ipc";
pub const SWAY_IPC_HEADER_LEN: usize = 14;
pub const SWAY_MSG_GET_WORKSPACES: u32 = 1;
pub const SWAY_MSG_GET_TREE: u32 = 4;

#[derive(Debug, Clone)]
pub struct SwayClient {
    socket_path: PathBuf,
}

impl SwayClient {
    pub fn detect() -> Option<Self> {
        let sock = std::env::var_os("SWAYSOCK")?;
        if sock.is_empty() {
            return None;
        }
        Some(Self {
            socket_path: PathBuf::from(sock),
        })
    }

    async fn request_json(&self, msg_type: u32) -> Option<serde_json::Value> {
        let mut stream = match UnixStream::connect(&self.socket_path).await {
            Ok(s) => s,
            Err(e) => {
                warn!("wayland/sway: connect {}: {e}", self.socket_path.display());
                return None;
            }
        };
        let frame = encode_sway_ipc_frame(msg_type, b"");
        if let Err(e) = stream.write_all(&frame).await {
            warn!("wayland/sway: write IPC frame: {e}");
            return None;
        }

        let mut header = [0u8; SWAY_IPC_HEADER_LEN];
        if let Err(e) = stream.read_exact(&mut header).await {
            warn!("wayland/sway: read IPC header: {e}");
            return None;
        }
        let (payload_len, _reply_type) = match decode_sway_ipc_header(&header) {
            Ok(h) => h,
            Err(e) => {
                warn!("wayland/sway: invalid IPC header: {e}");
                return None;
            }
        };

        // Guard against a corrupt/hostile length exhausting memory.
        if payload_len > 16 * 1024 * 1024 {
            warn!("wayland/sway: IPC payload too large ({payload_len} bytes)");
            return None;
        }

        let mut payload = vec![0u8; payload_len as usize];
        if let Err(e) = stream.read_exact(&mut payload).await {
            warn!("wayland/sway: read IPC payload: {e}");
            return None;
        }
        serde_json::from_slice(&payload).ok()
    }

    pub async fn poll(&self) -> Vec<SensorState> {
        let mut out = Vec::new();
        if let Some(tree) = self.request_json(SWAY_MSG_GET_TREE).await {
            if let Some((title, app_id)) = find_focused_window(&tree) {
                out.push(SensorState::new("sway_window_title", title));
                out.push(SensorState::new("sway_window_app_id", app_id));
            }
        }
        if let Some(workspaces) = self.request_json(SWAY_MSG_GET_WORKSPACES).await {
            if let Some(ws) = find_focused_workspace(&workspaces) {
                out.push(SensorState::new("sway_workspace", ws));
            }
        }
        out
    }
}

/// Encode a Sway/i3 IPC binary frame: `"i3-ipc"` (6 bytes) + little-endian
/// payload length (`u32`) + little-endian message type (`u32`) + payload.
pub fn encode_sway_ipc_frame(msg_type: u32, payload: &[u8]) -> Vec<u8> {
    let mut buf = Vec::with_capacity(SWAY_IPC_HEADER_LEN + payload.len());
    buf.extend_from_slice(SWAY_IPC_MAGIC);
    buf.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    buf.extend_from_slice(&msg_type.to_le_bytes());
    buf.extend_from_slice(payload);
    buf
}

/// Decode a 14-byte Sway/i3 IPC header into `(payload_len, msg_type)`.
pub fn decode_sway_ipc_header(header: &[u8; SWAY_IPC_HEADER_LEN]) -> anyhow::Result<(u32, u32)> {
    if &header[..6] != SWAY_IPC_MAGIC {
        anyhow::bail!("invalid sway IPC magic: {:?}", &header[..6]);
    }
    let len = u32::from_le_bytes([header[6], header[7], header[8], header[9]]);
    let msg_type = u32::from_le_bytes([header[10], header[11], header[12], header[13]]);
    Ok((len, msg_type))
}

/// Recursively traverse a Sway `GET_TREE` JSON value to find the focused
/// window node, returning `(title, app_id)`.
pub fn find_focused_window(node: &serde_json::Value) -> Option<(String, String)> {
    let is_focused = node
        .get("focused")
        .and_then(|f| f.as_bool())
        .unwrap_or(false);
    let node_type = node.get("type").and_then(|t| t.as_str()).unwrap_or("");
    if is_focused && matches!(node_type, "con" | "floating_con") {
        let title = node
            .get("name")
            .and_then(|n| n.as_str())
            .unwrap_or("")
            .to_string();
        let app_id = node
            .get("app_id")
            .and_then(|a| a.as_str())
            .or_else(|| {
                node.get("window_properties")
                    .and_then(|wp| wp.get("class"))
                    .and_then(|c| c.as_str())
            })
            .unwrap_or("")
            .to_string();
        return Some((title, app_id));
    }

    for key in ["nodes", "floating_nodes"] {
        if let Some(children) = node.get(key).and_then(|c| c.as_array()) {
            for child in children {
                if let Some(found) = find_focused_window(child) {
                    return Some(found);
                }
            }
        }
    }
    None
}

/// Find the focused workspace name from a Sway `GET_WORKSPACES` JSON array.
pub fn find_focused_workspace(workspaces: &serde_json::Value) -> Option<String> {
    workspaces
        .as_array()?
        .iter()
        .find(|w| w.get("focused").and_then(|f| f.as_bool()).unwrap_or(false))
        .and_then(|w| w.get("name").and_then(|n| n.as_str()))
        .map(ToOwned::to_owned)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn sway_ipc_frame_roundtrip() {
        let frame = encode_sway_ipc_frame(SWAY_MSG_GET_TREE, b"hello");
        assert_eq!(&frame[..6], b"i3-ipc");
        assert_eq!(frame.len(), SWAY_IPC_HEADER_LEN + 5);

        let header: [u8; SWAY_IPC_HEADER_LEN] = frame[..SWAY_IPC_HEADER_LEN].try_into().unwrap();
        let (len, msg_type) = decode_sway_ipc_header(&header).unwrap();
        assert_eq!(len, 5);
        assert_eq!(msg_type, SWAY_MSG_GET_TREE);
        assert_eq!(&frame[SWAY_IPC_HEADER_LEN..], b"hello");
    }

    #[test]
    fn sway_ipc_header_rejects_bad_magic() {
        let bad = *b"notipc\x00\x00\x00\x00\x04\x00\x00\x00";
        assert!(decode_sway_ipc_header(&bad).is_err());
    }

    #[test]
    fn find_focused_window_traverses_nested_and_floating_nodes() {
        let tree = json!({
            "type": "root",
            "focused": false,
            "nodes": [
                {
                    "type": "output",
                    "focused": false,
                    "nodes": [
                        {
                            "type": "workspace",
                            "name": "1",
                            "focused": false,
                            "nodes": [
                                {
                                    "type": "con",
                                    "name": "Terminal",
                                    "app_id": "foot",
                                    "focused": false
                                }
                            ],
                            "floating_nodes": [
                                {
                                    "type": "floating_con",
                                    "name": "Calculator",
                                    "window_properties": { "class": "Qalculate" },
                                    "focused": true
                                }
                            ]
                        }
                    ]
                }
            ]
        });

        assert_eq!(
            find_focused_window(&tree),
            Some(("Calculator".to_string(), "Qalculate".to_string()))
        );
    }

    #[test]
    fn find_focused_workspace_picks_focused_entry() {
        let ws = json!([
            {"name": "1:term", "focused": false},
            {"name": "2:code", "focused": true},
        ]);
        assert_eq!(find_focused_workspace(&ws), Some("2:code".to_string()));
    }
}
