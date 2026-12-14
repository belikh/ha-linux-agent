//! OS update status and reboot-required detection backend.
//!
//! Exposes:
//! - `os_update` (`Component::Update`): published via `AgentEvent::UpdateState`
//!   to the dedicated retained update topic. On NixOS, compares
//!   `/run/booted-system` (installed/running) against `/run/current-system`
//!   (latest activated generation). On generic Linux, reports the OS version
//!   from `/etc/os-release`.
//! - `reboot_required` (`binary_sensor`, `device_class: problem`,
//!   `entity_category: diagnostic`): ON when `/var/run/reboot-required` exists
//!   or (on NixOS) `/run/booted-system/kernel` resolves to a different target
//!   than `/run/current-system/kernel`.

use async_trait::async_trait;
use ha_agent_core::config::UpdatesBackendConfig;
use ha_agent_core::model::{SensorDescriptor, SensorState};
use ha_agent_core::traits::{AgentEvent, EventSender};
use ha_agent_core::SensorBackend;
use serde_json::json;
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tracing::debug;

const UPDATE_RECHECK_INTERVAL: Duration = Duration::from_secs(60);
const INITIAL_PUBLISH_DELAY: Duration = Duration::from_secs(2);

pub struct UpdatesBackend {
    _config: UpdatesBackendConfig,
    /// Filesystem root — `/` in production, a tempdir in unit tests.
    root: PathBuf,
    /// Interval between `os_update` state checks in `subscribe()`.
    check_interval: Duration,
    /// Delay before the first `UpdateState` emission in `subscribe()`.
    initial_delay: Duration,
}

impl UpdatesBackend {
    /// True if NixOS system links or `/etc/os-release` exist on the host.
    pub fn detect() -> bool {
        Self::detect_in(Path::new("/"))
    }

    /// Testable variant of [`Self::detect`] with an injectable filesystem root.
    pub fn detect_in(root: &Path) -> bool {
        is_nixos(root) || root.join("etc/os-release").is_file()
    }

    pub fn new(config: UpdatesBackendConfig) -> Self {
        Self::with_root(config, PathBuf::from("/"))
    }

    /// Constructor with an explicit filesystem root — the test seam.
    pub fn with_root(config: UpdatesBackendConfig, root: PathBuf) -> Self {
        Self {
            _config: config,
            root,
            check_interval: UPDATE_RECHECK_INTERVAL,
            initial_delay: INITIAL_PUBLISH_DELAY,
        }
    }

    /// Compute the HA MQTT `update` entity JSON payload for `os_update`.
    pub fn os_update_payload(&self) -> Option<serde_json::Value> {
        build_os_update_payload(&self.root)
    }

    /// Evaluate whether a reboot is currently required.
    pub fn reboot_required(&self) -> bool {
        is_reboot_required(&self.root)
    }
}

fn is_nixos(root: &Path) -> bool {
    let current = root.join("run/current-system");
    let booted = root.join("run/booted-system");
    fs::symlink_metadata(&current).is_ok() && fs::symlink_metadata(&booted).is_ok()
}

/// Resolve a symlink target (preferring `canonicalize`, falling back to
/// `read_link` so dangling test symlinks still compare deterministically).
fn resolve_link_target(path: &Path) -> Option<PathBuf> {
    fs::canonicalize(path).ok().or_else(|| fs::read_link(path).ok())
}

/// Extract a human-readable derivation/version label from a NixOS system link.
/// Prefers `<link>/nixos-version` if present, combined with a short derivation
/// tag if needed, or falls back to the symlink target's basename.
fn nixos_generation_label(link_path: &Path) -> Option<String> {
    let target = resolve_link_target(link_path)?;
    let basename = target
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| target.to_string_lossy().into_owned());

    if let Ok(ver) = fs::read_to_string(link_path.join("nixos-version")) {
        let ver = ver.trim();
        if !ver.is_empty() {
            // Include the first 8 chars of the store hash if the basename looks
            // like `<hash>-nixos-system-...`, so two generations with the same
            // nixos-version string still compare unequal when derivations differ.
            if let Some(hash) = basename.split('-').next().filter(|h| h.len() >= 8) {
                return Some(format!("{ver} ({})", &hash[..8]));
            }
            return Some(ver.to_string());
        }
    }

    Some(basename)
}

/// Parse `/etc/os-release` key=value lines, stripping optional surrounding quotes.
pub fn parse_os_release(content: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Some((key, raw_val)) = trimmed.split_once('=') {
            let val = raw_val
                .trim()
                .trim_matches('"')
                .trim_matches('\'')
                .to_string();
            map.insert(key.trim().to_string(), val);
        }
    }
    map
}

fn build_os_update_payload(root: &Path) -> Option<serde_json::Value> {
    if is_nixos(root) {
        let booted_path = root.join("run/booted-system");
        let current_path = root.join("run/current-system");
        let installed = nixos_generation_label(&booted_path)?;
        let latest = nixos_generation_label(&current_path)?;
        return Some(json!({
            "installed_version": installed,
            "latest_version": latest,
            "title": "NixOS",
        }));
    }

    let os_release_path = root.join("etc/os-release");
    let content = fs::read_to_string(&os_release_path).ok()?;
    let fields = parse_os_release(&content);
    let title = fields
        .get("NAME")
        .or_else(|| fields.get("PRETTY_NAME"))
        .cloned()
        .unwrap_or_else(|| "Linux".to_string());
    let version = fields
        .get("VERSION_ID")
        .or_else(|| fields.get("VERSION"))
        .or_else(|| fields.get("PRETTY_NAME"))
        .cloned()?;

    Some(json!({
        "installed_version": version,
        "latest_version": version,
        "title": title,
    }))
}

fn is_reboot_required(root: &Path) -> bool {
    if root.join("var/run/reboot-required").exists() {
        return true;
    }

    if is_nixos(root) {
        let booted_kernel = resolve_link_target(&root.join("run/booted-system/kernel"));
        let current_kernel = resolve_link_target(&root.join("run/current-system/kernel"));
        if let (Some(b), Some(c)) = (booted_kernel, current_kernel) {
            return b != c;
        }
    }

    false
}

#[async_trait]
impl SensorBackend for UpdatesBackend {
    fn id(&self) -> &str {
        "updates"
    }

    fn sensors(&self) -> Vec<SensorDescriptor> {
        vec![
            SensorDescriptor::update("os_update", "OS Update")
                .with_entity_category("diagnostic")
                .with_icon("mdi:package-up"),
            SensorDescriptor::binary_sensor("reboot_required", "Reboot Required")
                .with_device_class("problem")
                .with_entity_category("diagnostic")
                .with_icon("mdi:restart-alert"),
        ]
    }

    async fn poll(&self) -> Vec<SensorState> {
        vec![SensorState::binary(
            "reboot_required",
            self.reboot_required(),
        )]
    }

    async fn subscribe(&self, tx: EventSender) {
        if !self.initial_delay.is_zero() {
            tokio::time::sleep(self.initial_delay).await;
        }

        let mut ticker = tokio::time::interval(self.check_interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        loop {
            ticker.tick().await;
            if let Some(payload) = self.os_update_payload() {
                debug!(%payload, "updates backend: publishing os_update state");
                if tx
                    .send(AgentEvent::UpdateState {
                        id: "os_update".to_string(),
                        payload,
                    })
                    .await
                    .is_err()
                {
                    return;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ha_agent_core::model::Component;
    use std::os::unix::fs::symlink;

    fn make_nixos_fixture(same_system: bool, same_kernel: bool) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("run")).unwrap();

        let store_booted = root.join("nix/store/aaaa1111bbbb-nixos-system-host-24.11");
        let store_current = if same_system {
            store_booted.clone()
        } else {
            root.join("nix/store/cccc2222dddd-nixos-system-host-24.11")
        };

        fs::create_dir_all(&store_booted).unwrap();
        fs::create_dir_all(&store_current).unwrap();
        fs::write(store_booted.join("nixos-version"), "24.11.20260101\n").unwrap();
        fs::write(store_current.join("nixos-version"), "24.11.20260115\n").unwrap();

        let kernel_a = root.join("nix/store/k111-linux-6.12.1/bzImage");
        let kernel_b = if same_kernel {
            kernel_a.clone()
        } else {
            root.join("nix/store/k222-linux-6.12.2/bzImage")
        };
        fs::create_dir_all(kernel_a.parent().unwrap()).unwrap();
        fs::create_dir_all(kernel_b.parent().unwrap()).unwrap();
        fs::write(&kernel_a, "kernel-a").unwrap();
        fs::write(&kernel_b, "kernel-b").unwrap();

        symlink(&kernel_a, store_booted.join("kernel")).unwrap();
        if !same_system {
            symlink(&kernel_b, store_current.join("kernel")).unwrap();
        }

        symlink(&store_booted, root.join("run/booted-system")).unwrap();
        symlink(&store_current, root.join("run/current-system")).unwrap();

        dir
    }

    #[test]
    fn descriptors_match_ha_update_and_reboot_contract() {
        let dir = tempfile::tempdir().unwrap();
        let backend = UpdatesBackend::with_root(UpdatesBackendConfig::default(), dir.path().to_path_buf());
        let sensors = backend.sensors();
        assert_eq!(sensors.len(), 2);

        let upd = sensors.iter().find(|s| s.id == "os_update").unwrap();
        assert_eq!(upd.component, Component::Update);
        assert!(!upd.expires);

        let reboot = sensors.iter().find(|s| s.id == "reboot_required").unwrap();
        assert_eq!(reboot.component, Component::BinarySensor);
        assert_eq!(reboot.device_class.as_deref(), Some("problem"));
        assert_eq!(reboot.entity_category.as_deref(), Some("diagnostic"));
    }

    #[tokio::test]
    async fn nixos_same_generation_reports_up_to_date_and_no_reboot() {
        let dir = make_nixos_fixture(true, true);
        assert!(UpdatesBackend::detect_in(dir.path()));

        let backend =
            UpdatesBackend::with_root(UpdatesBackendConfig::default(), dir.path().to_path_buf());
        let payload = backend.os_update_payload().expect("nixos payload");
        assert_eq!(payload["title"], "NixOS");
        assert_eq!(payload["installed_version"], payload["latest_version"]);
        assert!(!backend.reboot_required());

        let states = backend.poll().await;
        assert_eq!(states.len(), 1);
        assert_eq!(states[0].id, "reboot_required");
        assert_eq!(states[0].value, json!("OFF"));
    }

    #[tokio::test]
    async fn nixos_different_generation_and_kernel_reports_update_and_reboot() {
        let dir = make_nixos_fixture(false, false);
        let backend =
            UpdatesBackend::with_root(UpdatesBackendConfig::default(), dir.path().to_path_buf());

        let payload = backend.os_update_payload().expect("nixos payload");
        assert_ne!(payload["installed_version"], payload["latest_version"]);
        assert!(backend.reboot_required());

        let states = backend.poll().await;
        assert_eq!(states[0].value, json!("ON"));
    }

    #[test]
    fn nixos_different_generation_same_kernel_does_not_require_reboot() {
        let dir = make_nixos_fixture(false, true);
        let backend =
            UpdatesBackend::with_root(UpdatesBackendConfig::default(), dir.path().to_path_buf());

        let payload = backend.os_update_payload().expect("nixos payload");
        assert_ne!(payload["installed_version"], payload["latest_version"]);
        assert!(!backend.reboot_required());
    }

    #[tokio::test]
    async fn generic_linux_reads_os_release_and_reboot_required_file() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("etc")).unwrap();
        fs::write(
            root.join("etc/os-release"),
            "NAME=\"Debian GNU/Linux\"\nVERSION_ID=\"12\"\nPRETTY_NAME=\"Debian GNU/Linux 12 (bookworm)\"\n",
        )
        .unwrap();

        assert!(UpdatesBackend::detect_in(root));
        let backend = UpdatesBackend::with_root(UpdatesBackendConfig::default(), root.to_path_buf());

        let payload = backend.os_update_payload().expect("os-release payload");
        assert_eq!(payload["title"], "Debian GNU/Linux");
        assert_eq!(payload["installed_version"], "12");
        assert_eq!(payload["latest_version"], "12");
        assert!(!backend.reboot_required());

        // Create /var/run/reboot-required
        fs::create_dir_all(root.join("var/run")).unwrap();
        fs::write(root.join("var/run/reboot-required"), "*** System restart required ***\n")
            .unwrap();
        assert!(backend.reboot_required());
        let states = backend.poll().await;
        assert_eq!(states[0].value, json!("ON"));
    }

    #[tokio::test]
    async fn subscribe_emits_update_state_event() {
        let dir = make_nixos_fixture(false, false);
        let mut backend =
            UpdatesBackend::with_root(UpdatesBackendConfig::default(), dir.path().to_path_buf());
        backend.initial_delay = Duration::ZERO;
        backend.check_interval = Duration::from_secs(3600);

        let (tx, mut rx) = tokio::sync::mpsc::channel(4);
        let handle = tokio::spawn(async move {
            backend.subscribe(tx).await;
        });

        let ev = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("timed out waiting for UpdateState")
            .expect("channel closed");

        match ev {
            AgentEvent::UpdateState { id, payload } => {
                assert_eq!(id, "os_update");
                assert_eq!(payload["title"], "NixOS");
                assert_ne!(payload["installed_version"], payload["latest_version"]);
            }
            other => panic!("unexpected event: {other:?}"),
        }
        handle.abort();
    }

    #[test]
    fn empty_root_is_not_detected() {
        let dir = tempfile::tempdir().unwrap();
        assert!(!UpdatesBackend::detect_in(dir.path()));
    }
}
