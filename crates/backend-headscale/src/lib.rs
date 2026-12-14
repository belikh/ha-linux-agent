//! Tailscale/headscale mesh connectivity backend.
//!
//! headscale is a self-hosted, open-source implementation of the Tailscale
//! control-plane server; from the perspective of any mesh member the client
//! side is indistinguishable from stock Tailscale — the same `tailscale`
//! CLI is installed and driven the same way regardless of which control
//! server it's pointed at. This backend therefore shells out to the
//! standard `tailscale` binary (`tailscale status --json`), the same as it
//! would on a host talking to Tailscale's own coordination server.

use async_trait::async_trait;
use ha_agent_core::model::{SensorDescriptor, SensorState};
use ha_agent_core::util::which_in_path;
use ha_agent_core::SensorBackend;
use tokio::process::Command;
use tracing::warn;

pub struct HeadscaleBackend;

impl HeadscaleBackend {
    /// True if a `tailscale` binary is present on `$PATH`.
    pub fn detect() -> bool {
        which_in_path("tailscale").is_some()
    }

    pub fn new() -> Self {
        Self
    }
}

impl Default for HeadscaleBackend {
    fn default() -> Self {
        Self::new()
    }
}

async fn tailscale_status_json() -> Option<serde_json::Value> {
    let mut cmd = Command::new("tailscale");
    cmd.arg("status").arg("--json");
    match cmd.output().await {
        Ok(out) if out.status.success() => match serde_json::from_slice(&out.stdout) {
            Ok(v) => Some(v),
            Err(e) => {
                warn!("parsing tailscale status --json output: {e}");
                None
            }
        },
        Ok(out) => {
            warn!(
                "tailscale status --json failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            None
        }
        Err(e) => {
            warn!("running tailscale status --json: {e}");
            None
        }
    }
}

/// Pure parser for `tailscale status --json` output.
fn parse_status(v: &serde_json::Value) -> Vec<SensorState> {
    let mut out = Vec::new();

    let backend_state = v.get("BackendState").and_then(|s| s.as_str());

    if let Some(state) = backend_state {
        out.push(SensorState::new("mesh_backend_state", state));
    } else {
        warn!("tailscale status --json missing BackendState field");
    }

    let self_online = v
        .get("Self")
        .and_then(|s| s.get("Online"))
        .and_then(|o| o.as_bool());

    let connected = match backend_state {
        Some("Running") => self_online.unwrap_or(true),
        Some(_) | None => false,
    };
    out.push(SensorState::binary("mesh_connected", connected));

    if let Some(ip) = v
        .get("Self")
        .and_then(|s| s.get("TailscaleIPs"))
        .and_then(|ips| ips.as_array())
        .and_then(|ips| ips.first())
        .and_then(|ip| ip.as_str())
    {
        out.push(SensorState::new("mesh_ip", ip));
    }

    out
}

#[async_trait]
impl SensorBackend for HeadscaleBackend {
    fn id(&self) -> &str {
        "headscale"
    }

    fn sensors(&self) -> Vec<SensorDescriptor> {
        vec![
            SensorDescriptor::binary_sensor("mesh_connected", "Mesh Connected")
                .with_device_class("connectivity")
                .with_icon("mdi:lan-connect"),
            SensorDescriptor::sensor("mesh_backend_state", "Mesh Backend State")
                .with_icon("mdi:lan"),
            SensorDescriptor::sensor("mesh_ip", "Mesh IP").with_icon("mdi:ip-network"),
        ]
    }

    async fn poll(&self) -> Vec<SensorState> {
        let Some(v) = tailscale_status_json().await else {
            return Vec::new();
        };
        parse_status(&v)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ha_agent_core::model::Component;
    use serde_json::json;
    use std::collections::HashMap;

    fn as_map(states: Vec<SensorState>) -> HashMap<String, serde_json::Value> {
        states.into_iter().map(|s| (s.id, s.value)).collect()
    }

    #[test]
    fn descriptors_expose_mesh_sensors() {
        let backend = HeadscaleBackend::new();
        assert_eq!(backend.id(), "headscale");
        let sensors = backend.sensors();
        assert_eq!(sensors.len(), 3);
        assert_eq!(sensors[0].id, "mesh_connected");
        assert_eq!(sensors[0].component, Component::BinarySensor);
        assert_eq!(sensors[0].device_class.as_deref(), Some("connectivity"));
        assert_eq!(sensors[1].id, "mesh_backend_state");
        assert_eq!(sensors[2].id, "mesh_ip");
    }

    #[test]
    fn parse_status_running_and_online() {
        let v = json!({
            "BackendState": "Running",
            "Self": {
                "Online": true,
                "TailscaleIPs": ["100.64.0.10", "fd7a:115c:a1e0::10"]
            }
        });
        let map = as_map(parse_status(&v));
        assert_eq!(map.get("mesh_backend_state"), Some(&json!("Running")));
        assert_eq!(map.get("mesh_connected"), Some(&json!("ON")));
        assert_eq!(map.get("mesh_ip"), Some(&json!("100.64.0.10")));
    }

    #[test]
    fn parse_status_running_but_offline_and_stopped() {
        let offline = json!({
            "BackendState": "Running",
            "Self": { "Online": false }
        });
        let map = as_map(parse_status(&offline));
        assert_eq!(map.get("mesh_connected"), Some(&json!("OFF")));
        assert!(!map.contains_key("mesh_ip"));

        let stopped = json!({
            "BackendState": "Stopped",
            "Self": { "Online": true }
        });
        let map = as_map(parse_status(&stopped));
        assert_eq!(map.get("mesh_backend_state"), Some(&json!("Stopped")));
        assert_eq!(map.get("mesh_connected"), Some(&json!("OFF")));
    }

    #[test]
    fn parse_status_handles_missing_fields_gracefully() {
        let map = as_map(parse_status(&json!({})));
        assert!(!map.contains_key("mesh_backend_state"));
        assert_eq!(map.get("mesh_connected"), Some(&json!("OFF")));
        assert!(!map.contains_key("mesh_ip"));
    }
}
