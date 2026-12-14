//! gamescope (SteamOS-style "gaming mode" compositor) presence sensor.
//!
//! This backend publishes a single binary sensor reporting whether a
//! gamescope process is currently running on the host.

use async_trait::async_trait;
use ha_agent_core::model::{SensorDescriptor, SensorState};
use ha_agent_core::util::which_in_path;
use ha_agent_core::SensorBackend;
use std::path::Path;
use tracing::warn;

pub struct GamescopeBackend;

impl GamescopeBackend {
    /// Static host-capability check: is gamescope installed and/or is this
    /// process running inside a gamescope session? Cheap — PATH scan plus an
    /// env var check, no subprocess calls.
    pub fn detect() -> bool {
        which_in_path("gamescope").is_some()
            || std::env::var_os("GAMESCOPE_WAYLAND_DISPLAY").is_some()
    }

    pub fn new() -> Self {
        Self
    }
}

impl Default for GamescopeBackend {
    fn default() -> Self {
        Self::new()
    }
}

/// Scan `proc_root` (normally `/proc`) for a process whose `comm` is exactly
/// `gamescope`. Tolerates per-entry I/O errors by skipping that entry.
async fn gamescope_process_running_in(proc_root: &Path) -> bool {
    let mut entries = match tokio::fs::read_dir(proc_root).await {
        Ok(entries) => entries,
        Err(e) => {
            warn!("reading {}: {e}", proc_root.display());
            return false;
        }
    };

    loop {
        let entry = match entries.next_entry().await {
            Ok(Some(entry)) => entry,
            Ok(None) => break,
            Err(_) => continue,
        };

        let pid: u32 = match entry.file_name().to_str().and_then(|s| s.parse().ok()) {
            Some(pid) => pid,
            None => continue,
        };

        let comm_path = proc_root.join(pid.to_string()).join("comm");
        if let Ok(comm) = tokio::fs::read_to_string(&comm_path).await {
            if comm.trim() == "gamescope" {
                return true;
            }
        }
    }

    false
}

#[async_trait]
impl SensorBackend for GamescopeBackend {
    fn id(&self) -> &str {
        "gamescope"
    }

    fn sensors(&self) -> Vec<SensorDescriptor> {
        vec![SensorDescriptor::binary_sensor(
            "gamescope_running",
            "Gamescope Running",
        )
        .with_device_class("running")
        .with_icon("mdi:gamepad-variant")]
    }

    async fn poll(&self) -> Vec<SensorState> {
        vec![SensorState::binary(
            "gamescope_running",
            gamescope_process_running_in(Path::new("/proc")).await,
        )]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ha_agent_core::model::Component;
    use std::fs;

    #[test]
    fn descriptor_is_running_binary_sensor() {
        let backend = GamescopeBackend::new();
        assert_eq!(backend.id(), "gamescope");
        let sensors = backend.sensors();
        assert_eq!(sensors.len(), 1);
        assert_eq!(sensors[0].id, "gamescope_running");
        assert_eq!(sensors[0].component, Component::BinarySensor);
        assert_eq!(sensors[0].device_class.as_deref(), Some("running"));
    }

    #[tokio::test]
    async fn proc_scan_detects_exact_gamescope_comm() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();

        // Non-PID entry and partial match must not trigger.
        fs::create_dir_all(root.join("self")).unwrap();
        fs::write(root.join("self/comm"), "gamescope\n").unwrap();
        fs::create_dir_all(root.join("100")).unwrap();
        fs::write(root.join("100/comm"), "gamescope-wl\n").unwrap();

        assert!(!gamescope_process_running_in(root).await);

        // Exact PID + comm match triggers true.
        fs::create_dir_all(root.join("4242")).unwrap();
        fs::write(root.join("4242/comm"), "gamescope\n").unwrap();
        assert!(gamescope_process_running_in(root).await);
    }

    #[tokio::test]
    async fn missing_proc_root_returns_false_without_panicking() {
        let dir = tempfile::tempdir().unwrap();
        let nonexistent = dir.path().join("does-not-exist");
        assert!(!gamescope_process_running_in(&nonexistent).await);
    }
}
