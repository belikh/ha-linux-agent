use serde::Deserialize;
use std::path::{Path, PathBuf};

fn default_device_id() -> String {
    hostname()
}

fn default_device_name() -> String {
    hostname()
}

fn hostname() -> String {
    std::fs::read_to_string("/etc/hostname")
        .map(|s| s.trim().to_string())
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "linux-host".to_string())
}

fn default_mqtt_port() -> u16 {
    1883
}

fn default_discovery_prefix() -> String {
    "homeassistant".to_string()
}

fn default_poll_interval() -> u64 {
    30
}

fn default_discovery_jitter() -> u64 {
    30
}

/// How often the agent re-publishes its retained discovery config and
/// availability topic while connected. Recovers from a broker that restarted
/// with an empty retained store while the agent's connection stayed up or
/// reconnected cleanly.
fn default_reassert_interval() -> u64 {
    300
}

fn default_state_dir() -> String {
    if let Ok(sd) = std::env::var("STATE_DIRECTORY") {
        if let Some(first) = sd.split(':').find(|s| !s.is_empty()) {
            return first.to_string();
        }
    }
    "/var/lib/ha-linux-agent".to_string()
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Deserialize)]
pub struct Config {
    #[serde(default)]
    pub device: DeviceConfig,
    pub mqtt: MqttConfig,
    #[serde(default)]
    pub backends: BackendsConfig,
    /// Directory for the agent's persisted state (`last-discovery.json` and
    /// the once-per-install `discovery-migration` marker). The NixOS module's
    /// `StateDirectory=` provides this; tests point it at a tempdir.
    #[serde(default = "default_state_dir")]
    pub state_dir: String,
}

impl Config {
    pub fn load(path: &Path) -> anyhow::Result<Self> {
        let raw = std::fs::read_to_string(path)
            .map_err(|e| anyhow::anyhow!("reading config {}: {e}", path.display()))?;
        let cfg: Config = toml::from_str(&raw)
            .map_err(|e| anyhow::anyhow!("parsing config {}: {e}", path.display()))?;
        Ok(cfg)
    }

    /// Resolve the state directory path, falling back to `STATE_DIRECTORY`,
    /// `XDG_STATE_HOME`, or `~/.local/state/ha-linux-agent` if `state_dir` is
    /// empty.
    pub fn resolve_state_dir(&self) -> Option<PathBuf> {
        if !self.state_dir.is_empty() {
            return Some(PathBuf::from(&self.state_dir));
        }
        if let Ok(sd) = std::env::var("STATE_DIRECTORY") {
            if let Some(first) = sd.split(':').find(|s| !s.is_empty()) {
                return Some(PathBuf::from(first));
            }
        }
        if let Some(xdg) = std::env::var_os("XDG_STATE_HOME") {
            if !xdg.is_empty() {
                return Some(PathBuf::from(xdg).join("ha-linux-agent"));
            }
        }
        std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/state/ha-linux-agent"))
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct DeviceConfig {
    #[serde(default = "default_device_id")]
    pub id: String,
    #[serde(default = "default_device_name")]
    pub name: String,
}

impl Default for DeviceConfig {
    fn default() -> Self {
        Self {
            id: default_device_id(),
            name: default_device_name(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct MqttConfig {
    pub host: String,
    #[serde(default = "default_mqtt_port")]
    pub port: u16,
    #[serde(default)]
    pub username: Option<String>,
    #[serde(default)]
    pub password: Option<String>,
    /// Path to a file containing the password — preferred over inline
    /// `password` so the config file itself can be world-readable (mirrors
    /// how jupiter-os and most secret managers hand out credentials as
    /// files, e.g. sops-nix).
    #[serde(default)]
    pub password_file: Option<String>,
    #[serde(default)]
    pub tls: bool,
    /// PEM-encoded CA certificate the broker's TLS cert chains to.
    /// Required when `tls = true` — rumqttc's TLS transport builds its root
    /// store from these bytes and rejects an empty chain, so a TLS turn-on
    /// without a CA is a startup error, not a silent no-op.
    #[serde(default)]
    pub ca_file: Option<String>,
    #[serde(default = "default_discovery_prefix")]
    pub discovery_prefix: String,
    #[serde(default = "default_poll_interval")]
    pub poll_interval_secs: u64,
    /// Upper bound on the random delay before re-publishing discovery on
    /// Home Assistant's birth message — HA's docs recommend the delay to
    /// avoid an IO spike when many devices republish at once. Zero disables
    /// the delay (tests set 0; the 30 s default mirrors Zigbee2MQTT's
    /// max_jitter).
    #[serde(default = "default_discovery_jitter")]
    pub discovery_jitter_secs: u64,
    /// Periodic discovery + availability re-assert interval in seconds. Set
    /// to 0 to disable (not recommended — it is the only recovery path for a
    /// broker that lost its retained store while the agent stayed connected).
    #[serde(default = "default_reassert_interval")]
    pub reassert_interval_secs: u64,
    /// Suppress redundant state publishes when the serialised state payload
    /// is identical to the previous publish (reduces Home Assistant recorder
    /// write amplification). A periodic heartbeat still fires before
    /// `expire_after / 2` so sensors never expire.
    #[serde(default = "default_true")]
    pub change_only: bool,
    /// Maximum seconds between state publishes when `change_only = true` and
    /// values have not changed. Automatically clamped strictly below
    /// `expire_after / 2` so HA's `expire_after` never fires falsely.
    #[serde(default)]
    pub heartbeat_interval_secs: Option<u64>,
}

impl MqttConfig {
    pub fn resolve_password(&self) -> anyhow::Result<Option<String>> {
        if let Some(p) = &self.password_file {
            let pw = std::fs::read_to_string(p)
                .map_err(|e| anyhow::anyhow!("reading mqtt password_file {p}: {e}"))?;
            return Ok(Some(pw.trim_end().to_string()));
        }
        Ok(self.password.clone())
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct BackendsConfig {
    #[serde(default)]
    pub generic: GenericBackendConfig,
    #[serde(default)]
    pub niri: NiriBackendConfig,
    #[serde(default)]
    pub kde: KdeBackendConfig,
    #[serde(default)]
    pub zfs: ZfsBackendConfig,
    #[serde(default)]
    pub syncthing: SyncthingBackendConfig,
    #[serde(default)]
    pub headscale: HeadscaleBackendConfig,
    #[serde(default)]
    pub gamescope: GamescopeBackendConfig,
    #[serde(default)]
    pub lutris: LutrisBackendConfig,
    #[serde(default)]
    pub launcher: LauncherBackendConfig,
    #[serde(default)]
    pub hardware: HardwareBackendConfig,
    #[serde(default)]
    pub audio: AudioBackendConfig,
    #[serde(default)]
    pub wayland: WaylandBackendConfig,
    #[serde(default)]
    pub systemd: SystemdBackendConfig,
    #[serde(default)]
    pub network: NetworkBackendConfig,
    #[serde(default)]
    pub containers: ContainersBackendConfig,
    #[serde(default)]
    pub updates: UpdatesBackendConfig,
    #[serde(default)]
    pub tcxwave: TcxWaveBackendConfig,
}

#[derive(Debug, Clone, Deserialize)]
pub struct HardwareBackendConfig {
    #[serde(default = "default_true")]
    pub enable: bool,
    #[serde(default)]
    pub backlight_device: Option<String>,
    /// Whether to expose the plain `backlight_brightness` number control at
    /// all. Default true for backward compatibility, but set this false
    /// wherever a `backend-launcher` profile already exposes the same
    /// backlight as a unified `light` (brightness + on/off).
    #[serde(default = "default_true")]
    pub backlight: bool,
    #[serde(default = "default_true")]
    pub cpu_governor: bool,
    #[serde(default = "default_true")]
    pub cpu_epp: bool,
    /// Writing `scaling_min_freq`/`scaling_max_freq` needs root, like the
    /// governor/EPP writes — default off so a non-root install doesn't
    /// silently publish controls that always no-op.
    #[serde(default)]
    pub cpu_freq: bool,
    /// Linux Pressure Stall Information (`/proc/pressure/{cpu,memory,io}`).
    #[serde(default = "default_true")]
    pub psi: bool,
    /// Fan RPM sensors via hwmon.
    #[serde(default = "default_true")]
    pub fans: bool,
    /// GPU utilisation/temperature/power sensors (DRM / amdgpu / nvidia).
    #[serde(default = "default_true")]
    pub gpu: bool,
    /// NVMe composite temperature sensors via hwmon.
    #[serde(default = "default_true")]
    pub nvme_temp: bool,
    /// Intel/AMD RAPL package power telemetry (`energy_uj` -> Watts) and
    /// read-only PL1/PL2 power-limit sensors via `/sys/class/powercap/intel-rapl:0`.
    #[serde(default = "default_true")]
    pub rapl: bool,
    /// Opt-in write controls (`number` entities) for RAPL PL1/PL2 package power
    /// limits (`constraint_{0,1}_power_limit_uw`). Default false so non-root
    /// hosts do not expose controls that fail with EACCES.
    #[serde(default)]
    pub rapl_control: bool,
}

impl Default for HardwareBackendConfig {
    fn default() -> Self {
        Self {
            enable: true,
            backlight_device: None,
            backlight: true,
            cpu_governor: true,
            cpu_epp: true,
            cpu_freq: false,
            psi: true,
            fans: true,
            gpu: true,
            nvme_temp: true,
            rapl: true,
            rapl_control: false,
        }
    }
}

/// Toshiba TCxWave 6140-E45 POS hardware backend: ATmega168P front control
/// panel over Intel i801 SMBus (`0x20`), 2x20 customer LCD (`0f66:4500` If 2),
/// NCT6793D `pwm4` LCD backlight, and read-only MSR status (`0f66:4500` If 1).
#[derive(Debug, Clone, Deserialize)]
pub struct TcxWaveBackendConfig {
    #[serde(default = "default_true")]
    pub enable: bool,
    /// ATmega168P front control panel (POH, firmware, LEDs, capacitive button locks).
    #[serde(default = "default_true")]
    pub front_panel: bool,
    /// Integrated 2x20 customer LCD (`0f66:4500` Interface 02).
    #[serde(default = "default_true")]
    pub customer_display: bool,
    /// Read-only status query on MSR (`0f66:4500` Interface 01, `0x00 0x20 0x00`).
    /// Never switches Interface 01 out of keyboard-wedge mode.
    #[serde(default = "default_true")]
    pub msr_status: bool,
    /// Expose NCT6793D hwmon `pwm4` (Bank 8 Reg 0x09) as a dimmable 2x20 LCD backlight.
    #[serde(default = "default_true")]
    pub lcd_backlight_pwm: bool,
    /// Optional explicit I2C bus number (e.g. `1` for `/dev/i2c-1`). Auto-detects
    /// Intel `i801_smbus` when unset.
    #[serde(default)]
    pub i2c_bus: Option<u32>,
    /// Optional explicit 2x20 LCD hidraw path (prefers `/dev/tcxwave-lcd`).
    #[serde(default)]
    pub lcd_hidraw: Option<String>,
    /// Optional explicit MSR hidraw path (prefers `/dev/tcxwave-msr`).
    #[serde(default)]
    pub msr_hidraw: Option<String>,
}

impl Default for TcxWaveBackendConfig {
    fn default() -> Self {
        Self {
            enable: true,
            front_panel: true,
            customer_display: true,
            msr_status: true,
            lcd_backlight_pwm: true,
            i2c_bus: None,
            lcd_hidraw: None,
            msr_hidraw: None,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct GenericBackendConfig {
    #[serde(default = "default_true")]
    pub enable: bool,
    /// Mount points to report disk usage for. Empty = report "/" only.
    #[serde(default)]
    pub disks: Vec<String>,
    #[serde(default = "default_true")]
    pub notifications: bool,
    /// Opt-in destructive power actions (reboot, poweroff, hibernate).
    #[serde(default)]
    pub power_actions: bool,
    /// Expose `power-profiles-daemon` profile selector.
    #[serde(default = "default_true")]
    pub power_profiles: bool,
    /// Expose logind sleep inhibitor switch.
    #[serde(default = "default_true")]
    pub sleep_inhibitor: bool,
}

impl Default for GenericBackendConfig {
    fn default() -> Self {
        Self {
            enable: true,
            disks: Vec::new(),
            notifications: true,
            power_actions: false,
            power_profiles: true,
            sleep_inhibitor: true,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct AudioBackendConfig {
    #[serde(default = "default_true")]
    pub enable: bool,
    /// Privacy indicators (microphone/camera active binary sensors).
    #[serde(default = "default_true")]
    pub privacy: bool,
    /// Volume and mute controls via PipeWire/PulseAudio.
    #[serde(default = "default_true")]
    pub controls: bool,
    /// MPRIS media player state and playback controls.
    #[serde(default = "default_true")]
    pub mpris: bool,
}

impl Default for AudioBackendConfig {
    fn default() -> Self {
        Self {
            enable: true,
            privacy: true,
            controls: true,
            mpris: true,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct WaylandBackendConfig {
    #[serde(default = "default_true")]
    pub enable: bool,
}

impl Default for WaylandBackendConfig {
    fn default() -> Self {
        Self { enable: true }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct SystemdBackendConfig {
    #[serde(default = "default_true")]
    pub enable: bool,
    /// Specific systemd units to track individually.
    #[serde(default)]
    pub watch_units: Vec<String>,
}

impl Default for SystemdBackendConfig {
    fn default() -> Self {
        Self {
            enable: true,
            watch_units: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct NetworkBackendConfig {
    #[serde(default = "default_true")]
    pub enable: bool,
    /// Specific network interfaces to monitor; empty = auto-detect primary.
    #[serde(default)]
    pub interfaces: Vec<String>,
    #[serde(default = "default_true")]
    pub bluetooth: bool,
    #[serde(default = "default_true")]
    pub wifi: bool,
}

impl Default for NetworkBackendConfig {
    fn default() -> Self {
        Self {
            enable: true,
            interfaces: Vec::new(),
            bluetooth: true,
            wifi: true,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct ContainersBackendConfig {
    #[serde(default = "default_true")]
    pub enable: bool,
    /// Optional explicit Docker/Podman socket path.
    #[serde(default)]
    pub socket: Option<String>,
    /// Opt-in start/stop/restart switches for discovered containers.
    #[serde(default)]
    pub control_containers: bool,
}

impl Default for ContainersBackendConfig {
    fn default() -> Self {
        Self {
            enable: true,
            socket: None,
            control_containers: false,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct UpdatesBackendConfig {
    #[serde(default = "default_true")]
    pub enable: bool,
}

impl Default for UpdatesBackendConfig {
    fn default() -> Self {
        Self { enable: true }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct NiriBackendConfig {
    #[serde(default = "default_true")]
    pub enable: bool,
}

impl Default for NiriBackendConfig {
    fn default() -> Self {
        Self { enable: true }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct KdeBackendConfig {
    #[serde(default = "default_true")]
    pub enable: bool,
}

impl Default for KdeBackendConfig {
    fn default() -> Self {
        Self { enable: true }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct ZfsBackendConfig {
    #[serde(default = "default_true")]
    pub enable: bool,
    /// Pools to report on. Empty = auto-discover every imported pool.
    #[serde(default)]
    pub pools: Vec<String>,
}

impl Default for ZfsBackendConfig {
    fn default() -> Self {
        Self {
            enable: true,
            pools: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct SyncthingBackendConfig {
    #[serde(default = "default_true")]
    pub enable: bool,
    #[serde(default = "default_syncthing_address")]
    pub address: String,
    #[serde(default)]
    pub api_key: Option<String>,
    /// Path to a file containing the API key — preferred over inline
    /// `api_key`, same rationale as `MqttConfig::password_file`.
    #[serde(default)]
    pub api_key_file: Option<String>,
}

fn default_syncthing_address() -> String {
    "http://127.0.0.1:8384".to_string()
}

impl Default for SyncthingBackendConfig {
    fn default() -> Self {
        Self {
            enable: true,
            address: default_syncthing_address(),
            api_key: None,
            api_key_file: None,
        }
    }
}

impl SyncthingBackendConfig {
    pub fn resolve_api_key(&self) -> anyhow::Result<Option<String>> {
        if let Some(p) = &self.api_key_file {
            let key = std::fs::read_to_string(p)
                .map_err(|e| anyhow::anyhow!("reading syncthing api_key_file {p}: {e}"))?;
            return Ok(Some(key.trim_end().to_string()));
        }
        Ok(self.api_key.clone())
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct HeadscaleBackendConfig {
    #[serde(default = "default_true")]
    pub enable: bool,
}

impl Default for HeadscaleBackendConfig {
    fn default() -> Self {
        Self { enable: true }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct GamescopeBackendConfig {
    #[serde(default = "default_true")]
    pub enable: bool,
}

impl Default for GamescopeBackendConfig {
    fn default() -> Self {
        Self { enable: true }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct LutrisBackendConfig {
    #[serde(default = "default_true")]
    pub enable: bool,
}

impl Default for LutrisBackendConfig {
    fn default() -> Self {
        Self { enable: true }
    }
}

/// Mirrors `ha_agent_backend_launcher::UnitScope`. Duplicated here (rather
/// than imported) because `core` must not depend on backend crates — they
/// depend on `core`, not the other way around. `agentd` maps this to the
/// backend's real type when constructing the launcher backend.
#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LauncherScope {
    User,
    System,
}

/// Mirrors `ha_agent_backend_launcher::LauncherProfile` — see `LauncherScope`
/// doc comment for why this is duplicated rather than imported.
#[derive(Debug, Clone, Deserialize)]
pub struct LauncherProfileConfig {
    pub id: String,
    pub name: String,
    pub unit: String,
    pub scope: LauncherScope,
    #[serde(default)]
    pub group: Option<String>,
    #[serde(default)]
    pub icon: Option<String>,
    /// Set to expose this profile as a dimmable HA `light` instead of a
    /// plain `switch`.
    #[serde(default)]
    pub backlight: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct LauncherBackendConfig {
    /// No separate `enable` toggle — an empty `apps` list already means
    /// "nothing to do", which is exactly what the backend's own `detect()`
    /// checks for.
    #[serde(default)]
    pub apps: Vec<LauncherProfileConfig>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn minimal(extra: &str) -> Config {
        toml::from_str(&format!("[mqtt]\nhost = \"127.0.0.1\"\n{extra}")).unwrap()
    }

    #[test]
    fn new_reliability_and_wave2_keys_have_defaults_and_are_optional() {
        let cfg = minimal("");
        assert_eq!(cfg.mqtt.reassert_interval_secs, 300);
        assert_eq!(cfg.mqtt.poll_interval_secs, 30);
        assert_eq!(cfg.mqtt.discovery_jitter_secs, 30);
        assert!(cfg.mqtt.change_only);
        assert_eq!(cfg.mqtt.heartbeat_interval_secs, None);

        assert!(!cfg.backends.generic.power_actions);
        assert!(cfg.backends.generic.power_profiles);
        assert!(cfg.backends.generic.sleep_inhibitor);

        assert!(!cfg.backends.hardware.cpu_freq);
        assert!(cfg.backends.hardware.psi);
        assert!(cfg.backends.hardware.fans);
        assert!(cfg.backends.hardware.gpu);
        assert!(cfg.backends.hardware.nvme_temp);
        assert!(cfg.backends.hardware.rapl);
        assert!(!cfg.backends.hardware.rapl_control);

        assert!(cfg.backends.tcxwave.enable);
        assert!(cfg.backends.tcxwave.front_panel);
        assert!(cfg.backends.tcxwave.customer_display);
        assert!(cfg.backends.tcxwave.msr_status);
        assert!(cfg.backends.tcxwave.lcd_backlight_pwm);
        assert_eq!(cfg.backends.tcxwave.i2c_bus, None);

        assert!(cfg.backends.audio.enable);
        assert!(cfg.backends.audio.privacy);
        assert!(cfg.backends.audio.controls);
        assert!(cfg.backends.audio.mpris);
        assert!(cfg.backends.wayland.enable);
        assert!(cfg.backends.systemd.enable);
        assert!(cfg.backends.systemd.watch_units.is_empty());
        assert!(cfg.backends.network.enable);
        assert!(cfg.backends.network.bluetooth);
        assert!(cfg.backends.network.wifi);
        assert!(cfg.backends.containers.enable);
        assert!(!cfg.backends.containers.control_containers);
        assert!(cfg.backends.updates.enable);

        let cfg = minimal("reassert_interval_secs = 0\nchange_only = false\n");
        assert_eq!(cfg.mqtt.reassert_interval_secs, 0);
        assert!(!cfg.mqtt.change_only);
    }

    #[test]
    fn explicit_state_dir_wins() {
        let cfg: Config =
            toml::from_str("state_dir = \"/var/lib/ha-linux-agent\"\n[mqtt]\nhost = \"h\"\n")
                .unwrap();
        assert_eq!(
            cfg.resolve_state_dir(),
            Some(PathBuf::from("/var/lib/ha-linux-agent"))
        );
    }
}
