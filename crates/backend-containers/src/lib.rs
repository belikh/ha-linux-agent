//! Docker and Podman container backend for `ha-linux-agent`.
//!
//! Speaks HTTP/1.1 directly over the local Unix domain socket
//! (`/var/run/docker.sock`, `$XDG_RUNTIME_DIR/podman/podman.sock`, or an
//! explicit `config.socket`), exposing running/total/unhealthy container
//! sensors and optional allowlisted start/stop switches.

pub mod http_unix;

use anyhow::{anyhow, bail, Result};
use async_trait::async_trait;
use ha_agent_core::config::ContainersBackendConfig;
use ha_agent_core::model::{CommandDescriptor, SensorDescriptor, SensorState};
use ha_agent_core::{CommandBackend, SensorBackend};
use http_unix::request_unix;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::net::UnixStream as StdUnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tracing::warn;

const UNHEALTHY_ATTRS_KEY: &str = "containers_unhealthy_attrs";
const POLL_TIMEOUT: Duration = Duration::from_secs(5);
const CONTROL_TIMEOUT: Duration = Duration::from_secs(15);

/// Raw container record returned by `GET /containers/json?all=1`.
#[derive(Debug, Clone, Deserialize)]
struct RawContainer {
    #[serde(rename = "Id", default)]
    id: String,
    #[serde(rename = "Names", default)]
    names: Vec<String>,
    #[serde(rename = "State", default)]
    state: String,
    #[serde(rename = "Status", default)]
    status: String,
}

/// Normalised container summary derived from the daemon response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContainerInfo {
    pub name: String,
    pub state: String,
    pub status: String,
    pub running: bool,
    pub unhealthy: bool,
}

/// Aggregate counts and unhealthy container names across all containers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContainerSummary {
    pub running: usize,
    pub total: usize,
    pub unhealthy_names: Vec<String>,
    pub by_name: BTreeMap<String, ContainerInfo>,
}

#[derive(Debug, Clone)]
struct ControlledContainer {
    name: String,
    switch_id: String,
}

pub struct ContainersBackend {
    socket: PathBuf,
    controlled: Vec<ControlledContainer>,
}

impl ContainersBackend {
    /// Returns `true` if a Docker or Podman Unix socket exists and accepts a
    /// connection.
    pub fn detect(config: &ContainersBackendConfig) -> bool {
        resolve_socket(config.socket.as_deref()).is_some()
    }

    /// Creates the container backend against the auto-detected (or configured)
    /// Docker/Podman socket.
    ///
    /// When `config.control_containers` is `true`, discovers the current
    /// container names once at startup and registers them as the immutable
    /// allowlist for start/stop switches.
    pub async fn new(config: ContainersBackendConfig) -> Result<Self> {
        let socket = resolve_socket(config.socket.as_deref())
            .ok_or_else(|| anyhow!("no readable Docker or Podman socket found"))?;

        let allowlist = if config.control_containers {
            match fetch_containers(&socket).await {
                Ok(summary) => summary.by_name.keys().cloned().collect(),
                Err(e) => {
                    warn!("containers backend: initial container discovery failed: {e}");
                    Vec::new()
                }
            }
        } else {
            Vec::new()
        };

        Ok(Self::with_allowlist(socket, allowlist))
    }

    /// Constructs a backend with an explicit socket path and container
    /// allowlist (only containers in `allowlist` get switches and may be
    /// started/stopped).
    pub fn with_allowlist(socket: PathBuf, allowlist: Vec<String>) -> Self {
        let mut seen_ids = BTreeSet::new();
        let mut controlled = Vec::new();
        for name in allowlist {
            if !is_safe_container_name(&name) {
                warn!("containers backend: skipping unsafe container name '{name}'");
                continue;
            }
            let switch_id = container_switch_id(&name);
            if seen_ids.insert(switch_id.clone()) {
                controlled.push(ControlledContainer { name, switch_id });
            }
        }
        Self { socket, controlled }
    }

    pub fn socket_path(&self) -> &Path {
        &self.socket
    }
}

#[async_trait]
impl SensorBackend for ContainersBackend {
    fn id(&self) -> &str {
        "containers"
    }

    fn sensors(&self) -> Vec<SensorDescriptor> {
        vec![
            SensorDescriptor::sensor("containers_running", "Containers Running")
                .with_state_class("measurement")
                .with_icon("mdi:docker"),
            SensorDescriptor::sensor("containers_total", "Containers Total")
                .with_entity_category("diagnostic")
                .with_icon("mdi:docker"),
            SensorDescriptor::binary_sensor("containers_unhealthy", "Containers Unhealthy")
                .with_device_class("problem")
                .with_icon("mdi:alert-octagon-outline")
                .with_json_attributes_key(UNHEALTHY_ATTRS_KEY),
        ]
    }

    async fn poll(&self) -> Vec<SensorState> {
        let summary = match fetch_containers(&self.socket).await {
            Ok(s) => s,
            Err(e) => {
                warn!("containers backend: poll failed: {e}");
                return Vec::new();
            }
        };

        let mut out = vec![
            SensorState::new("containers_running", summary.running),
            SensorState::new("containers_total", summary.total),
            SensorState::binary("containers_unhealthy", !summary.unhealthy_names.is_empty()),
            SensorState::new(
                UNHEALTHY_ATTRS_KEY,
                format_unhealthy_attrs(&summary.unhealthy_names),
            ),
        ];

        // Emit self-reporting switch states for allowlisted containers.
        for ctrl in &self.controlled {
            let running = summary
                .by_name
                .get(&ctrl.name)
                .map(|c| c.running)
                .unwrap_or(false);
            out.push(SensorState::binary(&ctrl.switch_id, running));
        }

        out
    }
}

#[async_trait]
impl CommandBackend for ContainersBackend {
    fn id(&self) -> &str {
        "containers"
    }

    fn commands(&self) -> Vec<CommandDescriptor> {
        self.controlled
            .iter()
            .map(|c| {
                CommandDescriptor::switch(&c.switch_id, format!("Container {}", c.name))
                    .with_icon("mdi:docker")
            })
            .collect()
    }

    async fn handle(&self, command_id: &str, payload: &str) -> Result<()> {
        let target = self
            .controlled
            .iter()
            .find(|c| c.switch_id == command_id)
            .ok_or_else(|| anyhow!("container command '{command_id}' is not allowlisted"))?;

        let action = match payload.trim().to_ascii_uppercase().as_str() {
            "ON" => "start",
            "OFF" => "stop",
            other => bail!("invalid container switch payload '{other}', expected ON or OFF"),
        };

        let path = format!("/containers/{}/{action}", target.name);
        let resp = request_unix(&self.socket, "POST", &path, CONTROL_TIMEOUT).await?;
        // Docker & Podman return 204 No Content on success, or 304 Not Modified
        // if the container was already started/stopped.
        if resp.status == 204 || resp.status == 304 || (200..300).contains(&resp.status) {
            Ok(())
        } else {
            let msg = String::from_utf8_lossy(&resp.body);
            bail!(
                "container {action} for '{}' failed with HTTP {}: {}",
                target.name,
                resp.status,
                msg.trim()
            );
        }
    }
}

/// Resolves the first existing and connectable Docker or Podman Unix socket.
pub fn resolve_socket(configured: Option<&str>) -> Option<PathBuf> {
    if let Some(explicit) = configured {
        let p = PathBuf::from(explicit);
        return is_connectable_socket(&p).then_some(p);
    }

    let mut candidates = vec![
        PathBuf::from("/var/run/docker.sock"),
        PathBuf::from("/run/docker.sock"),
    ];
    if let Some(xdg) = std::env::var_os("XDG_RUNTIME_DIR") {
        if !xdg.is_empty() {
            candidates.push(PathBuf::from(xdg).join("podman/podman.sock"));
        }
    }
    candidates.push(PathBuf::from("/run/podman/podman.sock"));

    candidates.into_iter().find(|p| is_connectable_socket(p))
}

fn is_connectable_socket(path: &Path) -> bool {
    path.exists() && StdUnixStream::connect(path).is_ok()
}

async fn fetch_containers(socket: &Path) -> Result<ContainerSummary> {
    let resp = request_unix(socket, "GET", "/containers/json?all=1", POLL_TIMEOUT).await?;
    if resp.status != 200 {
        let msg = String::from_utf8_lossy(&resp.body);
        bail!(
            "GET /containers/json?all=1 failed with HTTP {}: {}",
            resp.status,
            msg.trim()
        );
    }
    parse_containers_json(&resp.body)
}

/// Parses the JSON array returned by Docker/Podman `GET /containers/json?all=1`.
pub fn parse_containers_json(body: &[u8]) -> Result<ContainerSummary> {
    let raw: Vec<RawContainer> = serde_json::from_slice(body)?;
    let mut running = 0usize;
    let mut unhealthy_names = Vec::new();
    let mut by_name = BTreeMap::new();

    for c in raw {
        let name = c
            .names
            .first()
            .map(|n| n.trim_start_matches('/').to_string())
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| c.id.chars().take(12).collect());

        let state_lower = c.state.to_ascii_lowercase();
        let status_lower = c.status.to_ascii_lowercase();
        let is_running = state_lower == "running";
        let is_unhealthy = state_lower == "restarting"
            || state_lower == "dead"
            || status_lower.contains("(unhealthy)");

        if is_running {
            running += 1;
        }
        if is_unhealthy {
            unhealthy_names.push(name.clone());
        }

        by_name.insert(
            name.clone(),
            ContainerInfo {
                name,
                state: c.state,
                status: c.status,
                running: is_running,
                unhealthy: is_unhealthy,
            },
        );
    }

    unhealthy_names.sort();
    unhealthy_names.dedup();

    Ok(ContainerSummary {
        running,
        total: by_name.len(),
        unhealthy_names,
        by_name,
    })
}

/// Formats `containers_unhealthy_attrs` JSON object.
pub fn format_unhealthy_attrs(unhealthy_names: &[String]) -> Value {
    json!({
        "unhealthy_containers": unhealthy_names,
        "count": unhealthy_names.len(),
    })
}

/// Validates a container name before interpolating it into a Unix-socket HTTP
/// request path (prevents path traversal or request smuggling).
pub fn is_safe_container_name(name: &str) -> bool {
    !name.is_empty()
        && !name.contains("..")
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
}

/// Sanitises a container name into a Home Assistant entity ID fragment.
pub fn sanitise_container_name(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    let mut last_was_underscore = false;

    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            last_was_underscore = false;
        } else if !last_was_underscore {
            out.push('_');
            last_was_underscore = true;
        }
    }

    let trimmed = out.trim_matches('_');
    if trimmed.is_empty() {
        "container".to_string()
    } else {
        trimmed.to_string()
    }
}

/// Full switch entity ID for an allowlisted container.
pub fn container_switch_id(name: &str) -> String {
    format!("container_{}", sanitise_container_name(name))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::UnixListener;
    use tokio::sync::Mutex;

    #[test]
    fn parses_container_json_and_identifies_unhealthy() {
        let payload = br#"[
            {"Id": "aaa111", "Names": ["/nginx"], "State": "running", "Status": "Up 3 hours (healthy)"},
            {"Id": "bbb222", "Names": ["/postgres"], "State": "running", "Status": "Up 2 minutes (unhealthy)"},
            {"Id": "ccc333", "Names": ["/worker"], "State": "restarting", "Status": "Restarting (1) 5 seconds ago"},
            {"Id": "ddd444", "Names": ["/backup"], "State": "exited", "Status": "Exited (0) 2 hours ago"}
        ]"#;

        let summary = parse_containers_json(payload).unwrap();
        assert_eq!(summary.total, 4);
        assert_eq!(summary.running, 2);
        assert_eq!(summary.unhealthy_names, vec!["postgres", "worker"]);
        assert!(summary.by_name["nginx"].running);
        assert!(!summary.by_name["nginx"].unhealthy);
        assert!(summary.by_name["postgres"].unhealthy);
        assert!(!summary.by_name["backup"].running);
    }

    #[test]
    fn rejects_unsafe_container_names() {
        assert!(is_safe_container_name("nginx-proxy_1.2"));
        assert!(!is_safe_container_name(""));
        assert!(!is_safe_container_name("../etc/passwd"));
        assert!(!is_safe_container_name("foo/bar"));
        assert!(!is_safe_container_name("foo bar"));
        assert!(!is_safe_container_name("foo\r\nInjected: 1"));
    }

    #[tokio::test]
    async fn polls_chunked_unix_socket_and_enforces_allowlist() {
        let dir = tempfile::tempdir().unwrap();
        let sock_path = dir.path().join("docker.sock");
        let listener = UnixListener::bind(&sock_path).unwrap();
        let seen_requests = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen_clone = seen_requests.clone();

        let server = tokio::spawn(async move {
            for _ in 0..3 {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = vec![0u8; 1024];
                let n = stream.read(&mut buf).await.unwrap();
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                let first_line = req.lines().next().unwrap_or("").to_string();
                seen_clone.lock().await.push(first_line.clone());

                if first_line.starts_with("GET /containers/json?all=1") {
                    let body = r#"[{"Id":"1","Names":["/web"],"State":"running","Status":"Up 1h"},{"Id":"2","Names":["/db"],"State":"exited","Status":"Exited (0)"}]"#;
                    let chunk1 = &body[..40];
                    let chunk2 = &body[40..];
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n{}\r\n{:x}\r\n{}\r\n0\r\n\r\n",
                        chunk1.len(),
                        chunk1,
                        chunk2.len(),
                        chunk2
                    );
                    stream.write_all(resp.as_bytes()).await.unwrap();
                } else if first_line.starts_with("POST /containers/web/stop")
                    || first_line.starts_with("POST /containers/web/start")
                {
                    stream
                        .write_all(b"HTTP/1.1 204 No Content\r\n\r\n")
                        .await
                        .unwrap();
                } else {
                    stream
                        .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 9\r\n\r\nnot found")
                        .await
                        .unwrap();
                }
            }
        });

        // Allowlist contains only "web", NOT "db" and NOT an unsafe path.
        let backend = ContainersBackend::with_allowlist(
            sock_path,
            vec!["web".to_string(), "../escape".to_string()],
        );

        let cmds = backend.commands();
        assert_eq!(cmds.len(), 1);
        assert_eq!(cmds[0].id, "container_web");

        // Poll over chunked Unix socket.
        let states = backend.poll().await;
        let find_state = |id: &str| states.iter().find(|s| s.id == id).map(|s| s.value.clone());
        assert_eq!(find_state("containers_running"), Some(json!(1)));
        assert_eq!(find_state("containers_total"), Some(json!(2)));
        assert_eq!(find_state("containers_unhealthy"), Some(json!("OFF")));
        assert_eq!(find_state("container_web"), Some(json!("ON")));

        // Allowlisted container commands succeed.
        backend.handle("container_web", "OFF").await.unwrap();
        backend.handle("container_web", "ON").await.unwrap();

        // Non-allowlisted container is rejected without hitting the socket.
        let err = backend.handle("container_db", "ON").await.unwrap_err();
        assert!(err.to_string().contains("not allowlisted"));

        // Invalid payload rejected.
        assert!(backend.handle("container_web", "RESTART").await.is_err());

        server.await.unwrap();
        let reqs = seen_requests.lock().await;
        assert_eq!(reqs.len(), 3);
        assert!(reqs[0].starts_with("GET /containers/json?all=1"));
        assert!(reqs[1].starts_with("POST /containers/web/stop"));
        assert!(reqs[2].starts_with("POST /containers/web/start"));
    }
}
