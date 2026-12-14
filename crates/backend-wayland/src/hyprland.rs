use std::path::{Path, PathBuf};

use ha_agent_core::model::SensorState;
use ha_agent_core::{AgentEvent, EventSender};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tracing::warn;

#[derive(Debug, Clone)]
pub struct HyprlandClient {
    cmd_socket: PathBuf,
    event_socket: PathBuf,
}

impl HyprlandClient {
    pub fn detect() -> Option<Self> {
        let sig = std::env::var("HYPRLAND_INSTANCE_SIGNATURE").ok()?;
        if sig.is_empty() {
            return None;
        }
        let xdg = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from);
        let dir = resolve_hypr_dir(xdg.as_deref(), &sig);
        Some(Self {
            cmd_socket: dir.join(".socket.sock"),
            event_socket: dir.join(".socket2.sock"),
        })
    }

    async fn query_json(&self, cmd: &str) -> Option<serde_json::Value> {
        let mut stream = match UnixStream::connect(&self.cmd_socket).await {
            Ok(s) => s,
            Err(e) => {
                warn!("wayland/hyprland: connect {}: {e}", self.cmd_socket.display());
                return None;
            }
        };
        if let Err(e) = stream.write_all(cmd.as_bytes()).await {
            warn!("wayland/hyprland: write {cmd}: {e}");
            return None;
        }
        let _ = stream.shutdown().await;
        let mut buf = Vec::new();
        if let Err(e) = stream.read_to_end(&mut buf).await {
            warn!("wayland/hyprland: read {cmd}: {e}");
            return None;
        }
        serde_json::from_slice(&buf).ok()
    }

    pub async fn poll(&self) -> Vec<SensorState> {
        let mut out = Vec::new();
        if let Some(v) = self.query_json("j/activewindow").await {
            let (title, class) = parse_active_window_json(&v);
            if let Some(title) = title {
                out.push(SensorState::new("hyprland_window_title", title));
            }
            if let Some(class) = class {
                out.push(SensorState::new("hyprland_window_class", class));
            }
        }
        if let Some(v) = self.query_json("j/activeworkspace").await {
            if let Some(ws) = parse_active_workspace_json(&v) {
                out.push(SensorState::new("hyprland_workspace", ws));
            }
        }
        out
    }

    pub async fn subscribe(&self, tx: EventSender) {
        let stream = match UnixStream::connect(&self.event_socket).await {
            Ok(s) => s,
            Err(e) => {
                warn!(
                    "wayland/hyprland: connect event socket {}: {e}",
                    self.event_socket.display()
                );
                return;
            }
        };
        let mut lines = BufReader::new(stream).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let updates = parse_hyprland_event_line(&line);
            if !updates.is_empty() && tx.send(AgentEvent::StateUpdate(updates)).await.is_err() {
                break;
            }
        }
    }
}

fn resolve_hypr_dir(xdg_runtime_dir: Option<&Path>, signature: &str) -> PathBuf {
    if let Some(xdg) = xdg_runtime_dir {
        let candidate = xdg.join("hypr").join(signature);
        if candidate.exists() {
            return candidate;
        }
    }
    PathBuf::from("/tmp/hypr").join(signature)
}

/// Parse Hyprland `j/activewindow` JSON into `(title, class)`.
pub fn parse_active_window_json(v: &serde_json::Value) -> (Option<String>, Option<String>) {
    let title = v
        .get("title")
        .and_then(|t| t.as_str())
        .map(ToOwned::to_owned);
    let class = v
        .get("class")
        .and_then(|c| c.as_str())
        .map(ToOwned::to_owned);
    (title, class)
}

/// Parse Hyprland `j/activeworkspace` JSON into workspace name or ID string.
pub fn parse_active_workspace_json(v: &serde_json::Value) -> Option<String> {
    if let Some(name) = v.get("name").and_then(|n| n.as_str()) {
        if !name.is_empty() {
            return Some(name.to_string());
        }
    }
    v.get("id").and_then(|i| i.as_i64()).map(|i| i.to_string())
}

/// Parse a single Hyprland `.socket2.sock` event line (`EVENT>>DATA`) into
/// immediate `SensorState` updates.
pub fn parse_hyprland_event_line(line: &str) -> Vec<SensorState> {
    let Some((event, data)) = line.split_once(">>") else {
        return Vec::new();
    };
    match event {
        "activewindow" => {
            // Format: `CLASS,TITLE` (title itself may contain commas).
            let (class, title) = data.split_once(',').unwrap_or((data, ""));
            vec![
                SensorState::new("hyprland_window_class", class),
                SensorState::new("hyprland_window_title", title),
            ]
        }
        "workspace" => {
            if data.is_empty() {
                Vec::new()
            } else {
                vec![SensorState::new("hyprland_workspace", data)]
            }
        }
        "workspacev2" => {
            // Format: `WORKSPACEID,WORKSPACENAME`
            let name = data
                .split_once(',')
                .map(|(_, n)| n)
                .filter(|n| !n.is_empty())
                .unwrap_or(data);
            if name.is_empty() {
                Vec::new()
            } else {
                vec![SensorState::new("hyprland_workspace", name)]
            }
        }
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parse_active_window_extracts_title_and_class() {
        let v = json!({
            "address": "0x55a1",
            "class": "firefox",
            "title": "Home Assistant — Mozilla Firefox"
        });
        assert_eq!(
            parse_active_window_json(&v),
            (
                Some("Home Assistant — Mozilla Firefox".to_string()),
                Some("firefox".to_string())
            )
        );
        assert_eq!(parse_active_window_json(&json!({})), (None, None));
    }

    #[test]
    fn parse_active_workspace_prefers_name_falls_back_to_id() {
        assert_eq!(
            parse_active_workspace_json(&json!({"id": 2, "name": "dev"})),
            Some("dev".to_string())
        );
        assert_eq!(
            parse_active_workspace_json(&json!({"id": 3, "name": ""})),
            Some("3".to_string())
        );
    }

    #[test]
    fn parse_hyprland_events_handles_activewindow_and_workspace() {
        let win = parse_hyprland_event_line("activewindow>>Alacritty,vim — main.rs, line 1");
        assert_eq!(win.len(), 2);
        assert_eq!(win[0].id, "hyprland_window_class");
        assert_eq!(win[0].value, "Alacritty");
        assert_eq!(win[1].id, "hyprland_window_title");
        assert_eq!(win[1].value, "vim — main.rs, line 1");

        let ws = parse_hyprland_event_line("workspace>>4");
        assert_eq!(ws.len(), 1);
        assert_eq!(ws[0].id, "hyprland_workspace");
        assert_eq!(ws[0].value, "4");

        let ws2 = parse_hyprland_event_line("workspacev2>>2,web");
        assert_eq!(ws2.len(), 1);
        assert_eq!(ws2[0].value, "web");

        assert!(parse_hyprland_event_line("openwindow>>abc").is_empty());
        assert!(parse_hyprland_event_line("malformed").is_empty());
    }
}
