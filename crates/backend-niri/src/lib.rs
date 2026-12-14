use async_trait::async_trait;
use ha_agent_core::model::{SensorDescriptor, SensorState};
use ha_agent_core::util::which_in_path;
use ha_agent_core::SensorBackend;
use tokio::process::Command;
use tracing::warn;

/// niri (Wayland scrollable-tiling compositor) sensors: active window,
/// active workspace, keyboard layout.
pub struct NiriBackend;

impl NiriBackend {
    /// Available only inside a running niri session.
    pub fn detect() -> bool {
        std::env::var_os("NIRI_SOCKET").is_some() && which_in_path("niri").is_some()
    }

    pub fn new() -> Self {
        Self
    }
}

impl Default for NiriBackend {
    fn default() -> Self {
        Self::new()
    }
}

async fn niri_json(args: &[&str]) -> Option<serde_json::Value> {
    let mut cmd = Command::new("niri");
    cmd.arg("msg").arg("--json").args(args);
    match cmd.output().await {
        Ok(out) if out.status.success() => serde_json::from_slice(&out.stdout).ok(),
        Ok(out) => {
            warn!(
                "niri msg --json {} failed: {}",
                args.join(" "),
                String::from_utf8_lossy(&out.stderr)
            );
            None
        }
        Err(e) => {
            warn!("running niri msg --json {}: {e}", args.join(" "));
            None
        }
    }
}

fn parse_focused_window(v: &serde_json::Value) -> Vec<SensorState> {
    let mut out = Vec::new();
    if let Some(title) = v.get("title").and_then(|t| t.as_str()) {
        out.push(SensorState::new("niri_window_title", title));
    }
    if let Some(app_id) = v.get("app_id").and_then(|a| a.as_str()) {
        out.push(SensorState::new("niri_window_app_id", app_id));
    }
    out
}

fn parse_active_workspace(v: &serde_json::Value) -> Option<SensorState> {
    let workspaces = v.as_array()?;
    let active = workspaces.iter().find(|w| {
        w.get("is_focused")
            .or_else(|| w.get("is_active"))
            .and_then(|b| b.as_bool())
            .unwrap_or(false)
    })?;
    let label = active
        .get("name")
        .and_then(|n| n.as_str())
        .map(str::to_string)
        .or_else(|| active.get("idx").and_then(|i| i.as_u64()).map(|i| i.to_string()))?;
    Some(SensorState::new("niri_workspace", label))
}

fn parse_keyboard_layout(v: &serde_json::Value) -> Option<SensorState> {
    let names = v.get("names").and_then(|n| n.as_array())?;
    let idx = v.get("current_idx").and_then(|i| i.as_u64())?;
    let layout = names.get(idx as usize).and_then(|n| n.as_str())?;
    Some(SensorState::new("niri_keyboard_layout", layout))
}

#[async_trait]
impl SensorBackend for NiriBackend {
    fn id(&self) -> &str {
        "niri"
    }

    fn sensors(&self) -> Vec<SensorDescriptor> {
        vec![
            SensorDescriptor::sensor("niri_window_title", "Active Window Title")
                .with_icon("mdi:window-maximize"),
            SensorDescriptor::sensor("niri_window_app_id", "Active Window App")
                .with_icon("mdi:application"),
            SensorDescriptor::sensor("niri_workspace", "Active Workspace")
                .with_icon("mdi:view-grid"),
            SensorDescriptor::sensor("niri_keyboard_layout", "Keyboard Layout")
                .with_icon("mdi:keyboard"),
        ]
    }

    async fn poll(&self) -> Vec<SensorState> {
        let mut out = Vec::new();

        if let Some(v) = niri_json(&["focused-window"]).await {
            out.extend(parse_focused_window(&v));
        }

        if let Some(v) = niri_json(&["workspaces"]).await {
            if let Some(ws) = parse_active_workspace(&v) {
                out.push(ws);
            }
        }

        if let Some(v) = niri_json(&["keyboard-layouts"]).await {
            if let Some(layout) = parse_keyboard_layout(&v) {
                out.push(layout);
            }
        }

        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn descriptors_match_niri_sensors() {
        let backend = NiriBackend::new();
        assert_eq!(backend.id(), "niri");
        let ids: Vec<String> = backend.sensors().into_iter().map(|s| s.id).collect();
        assert_eq!(
            ids,
            vec![
                "niri_window_title",
                "niri_window_app_id",
                "niri_workspace",
                "niri_keyboard_layout",
            ]
        );
    }

    #[test]
    fn parse_focused_window_extracts_title_and_app_id() {
        let states = parse_focused_window(&json!({
            "id": 7,
            "title": "Alacritty",
            "app_id": "Alacritty"
        }));
        assert_eq!(states.len(), 2);
        assert_eq!(states[0].id, "niri_window_title");
        assert_eq!(states[0].value, json!("Alacritty"));
        assert_eq!(states[1].id, "niri_window_app_id");
        assert_eq!(states[1].value, json!("Alacritty"));

        assert!(parse_focused_window(&json!(null)).is_empty());
    }

    #[test]
    fn parse_active_workspace_prefers_name_and_falls_back_to_idx() {
        let named = json!([
            { "idx": 1, "name": "web", "is_focused": false },
            { "idx": 2, "name": "code", "is_focused": true }
        ]);
        let ws = parse_active_workspace(&named).unwrap();
        assert_eq!(ws.value, json!("code"));

        let unnamed = json!([
            { "idx": 3, "name": null, "is_active": true }
        ]);
        let ws = parse_active_workspace(&unnamed).unwrap();
        assert_eq!(ws.value, json!("3"));

        assert!(parse_active_workspace(&json!([])).is_none());
    }

    #[test]
    fn parse_keyboard_layout_handles_valid_and_out_of_bounds_index() {
        let valid = json!({
            "names": ["English (AU)", "Croatian"],
            "current_idx": 1
        });
        let layout = parse_keyboard_layout(&valid).unwrap();
        assert_eq!(layout.id, "niri_keyboard_layout");
        assert_eq!(layout.value, json!("Croatian"));

        let oob = json!({
            "names": ["English (AU)"],
            "current_idx": 5
        });
        assert!(parse_keyboard_layout(&oob).is_none());
    }
}
