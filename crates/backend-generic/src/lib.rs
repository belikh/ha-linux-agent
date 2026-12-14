mod dbus;

use std::collections::HashMap;

use async_trait::async_trait;
use dbus::{
    HadessPowerProfilesProxy, Login1ManagerProxy, Login1SessionProxy, NotificationsProxy,
    UPowerDeviceProxy, UPowerPowerProfilesProxy, UPowerProxy,
};
use ha_agent_core::config::GenericBackendConfig;
use ha_agent_core::model::{CommandDescriptor, SensorDescriptor, SensorState};
use ha_agent_core::{AgentEvent, CommandBackend, EventSender, SensorBackend};
use sysinfo::{Disks, System};
use tokio::sync::Mutex;
use tracing::{debug, warn};
use zbus::export::futures_core::Stream;
use zbus::fdo::DBusProxy;
use zbus::names::BusName;
use zbus::zvariant::{OwnedFd, OwnedObjectPath, OwnedValue};
use zbus::Connection;

const NOTIFICATIONS_BUS_NAME: &str = "org.freedesktop.Notifications";
const UPOWER_PPD_BUS_NAME: &str = "org.freedesktop.UPower.PowerProfiles";
const HADESS_PPD_BUS_NAME: &str = "net.hadess.PowerProfiles";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PowerProfilesKind {
    UPower,
    Hadess,
}

#[derive(Debug, Clone)]
struct PowerProfilesInfo {
    kind: PowerProfilesKind,
    profiles: Vec<String>,
}

/// DE-agnostic sensors/commands: works on any Linux box with systemd-logind
/// and (optionally) UPower / power-profiles-daemon / a notification daemon.
/// This is the backend every install gets by default — see
/// `ha-agent-backend-niri` or `ha-agent-backend-wayland` for DE-specific
/// backends layered on top.
pub struct GenericBackend {
    config: GenericBackendConfig,
    sys: Mutex<System>,
    disks: Mutex<Disks>,
    system_bus: Option<Connection>,
    session_bus: Option<Connection>,
    has_notifications: bool,
    login1_session: Option<OwnedObjectPath>,
    battery_device: Option<OwnedObjectPath>,
    power_profiles: Option<PowerProfilesInfo>,
    inhibit_fd: Mutex<Option<OwnedFd>>,
    /// Boot time as an RFC3339 UTC timestamp, computed ONCE here rather than
    /// per tick. `now - uptime` recomputed every poll jitters by a second in
    /// either direction (both clocks tick independently, and `uptime` is
    /// whole seconds), which HA records as a real state change.
    last_boot: Option<String>,
}

impl GenericBackend {
    /// Always available — pure D-Bus/procfs, no DE assumptions.
    pub fn detect() -> bool {
        true
    }

    pub async fn new(config: GenericBackendConfig) -> Self {
        let system_bus = match Connection::system().await {
            Ok(c) => Some(c),
            Err(e) => {
                warn!("generic backend: no system bus, login1/UPower sensors disabled: {e}");
                None
            }
        };
        let session_bus = match Connection::session().await {
            Ok(c) => Some(c),
            Err(e) => {
                warn!("generic backend: no session bus, notifications disabled: {e}");
                None
            }
        };

        let has_notifications = match &session_bus {
            Some(bus) if config.notifications => probe_dbus_service(bus, NOTIFICATIONS_BUS_NAME).await,
            _ => false,
        };

        let login1_session = match &system_bus {
            Some(bus) => match Login1ManagerProxy::new(bus).await {
                Ok(mgr) => match mgr.get_session_by_pid(std::process::id()).await {
                    Ok(path) => Some(path),
                    Err(e) => {
                        warn!("generic backend: could not resolve login1 session: {e}");
                        None
                    }
                },
                Err(e) => {
                    warn!("generic backend: login1 manager proxy: {e}");
                    None
                }
            },
            None => None,
        };

        let battery_device = match &system_bus {
            Some(bus) => match UPowerProxy::new(bus).await {
                Ok(up) => match up.enumerate_devices().await {
                    // Heuristic: pick the first device whose path looks like a
                    // battery rather than a line power / display aggregate.
                    Ok(devices) => devices
                        .into_iter()
                        .find(|p| p.as_str().contains("battery")),
                    Err(e) => {
                        warn!("generic backend: UPower EnumerateDevices: {e}");
                        None
                    }
                },
                Err(e) => {
                    warn!("generic backend: UPower proxy: {e}");
                    None
                }
            },
            None => None,
        };

        let power_profiles = match &system_bus {
            Some(bus) if config.power_profiles => detect_power_profiles(bus).await,
            _ => None,
        };

        // `System::new()` + targeted refreshes, never `new_all()` /
        // `refresh_all()`: sysinfo 0.32's `refresh_all` refreshes processes
        // with `remove_dead_processes = false`, so the process table (cmd,
        // environ, exe, an open `stat` fd each) gains an entry for every
        // process that ever existed and never shrinks. This backend reads
        // only global CPU and memory, so it never asks for processes.
        let mut sys = System::new();
        // Seed the CPU baseline; usage is a delta between two refreshes.
        sys.refresh_cpu_usage();

        Self {
            config,
            sys: Mutex::new(sys),
            disks: Mutex::new(Disks::new_with_refreshed_list()),
            system_bus,
            session_bus,
            has_notifications,
            login1_session,
            battery_device,
            power_profiles,
            inhibit_fd: Mutex::new(None),
            last_boot: boot_time_rfc3339(),
        }
    }

    async fn login1_session_proxy(&self) -> Option<Login1SessionProxy<'_>> {
        let bus = self.system_bus.as_ref()?;
        let path = self.login1_session.as_ref()?;
        Login1SessionProxy::builder(bus)
            .path(path.clone())
            .ok()?
            .build()
            .await
            .ok()
    }

    async fn battery_proxy(&self) -> Option<UPowerDeviceProxy<'_>> {
        let bus = self.system_bus.as_ref()?;
        let path = self.battery_device.as_ref()?;
        UPowerDeviceProxy::builder(bus)
            .path(path.clone())
            .ok()?
            .build()
            .await
            .ok()
    }

    async fn read_active_power_profile(&self) -> Option<String> {
        let bus = self.system_bus.as_ref()?;
        let pp = self.power_profiles.as_ref()?;
        match pp.kind {
            PowerProfilesKind::UPower => {
                let proxy = UPowerPowerProfilesProxy::new(bus).await.ok()?;
                proxy.active_profile().await.ok()
            }
            PowerProfilesKind::Hadess => {
                let proxy = HadessPowerProfilesProxy::new(bus).await.ok()?;
                proxy.active_profile().await.ok()
            }
        }
    }

    async fn write_active_power_profile(&self, profile: &str) -> anyhow::Result<()> {
        let bus = self
            .system_bus
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("no system bus available"))?;
        let pp = self
            .power_profiles
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("power profiles daemon not available"))?;
        if !pp.profiles.iter().any(|p| p == profile) {
            anyhow::bail!(
                "unsupported power profile {:?} (available: {:?})",
                profile,
                pp.profiles
            );
        }
        match pp.kind {
            PowerProfilesKind::UPower => {
                let proxy = UPowerPowerProfilesProxy::new(bus).await?;
                proxy.set_active_profile(profile).await?;
            }
            PowerProfilesKind::Hadess => {
                let proxy = HadessPowerProfilesProxy::new(bus).await?;
                proxy.set_active_profile(profile).await?;
            }
        }
        Ok(())
    }

    /// Number of processes the sysinfo `System` is tracking. Must stay 0:
    /// a non-zero count means a process refresh crept back in and the
    /// table grows with every process the host ever spawns.
    #[cfg(test)]
    async fn tracked_process_count(&self) -> usize {
        self.sys.lock().await.processes().len()
    }

    fn disk_mounts(&self) -> Vec<String> {
        if self.config.disks.is_empty() {
            vec!["/".to_string()]
        } else {
            self.config.disks.clone()
        }
    }
}

/// Returns `true` if `bus_name` currently has an owner on `bus` or is listed
/// as an activatable service. Used to avoid advertising `notify` on headless
/// systems where no notification daemon exists (Issue #1).
async fn probe_dbus_service(bus: &Connection, bus_name: &str) -> bool {
    let Ok(dbus) = DBusProxy::new(bus).await else {
        return false;
    };
    if let Ok(name) = BusName::try_from(bus_name) {
        if let Ok(true) = dbus.name_has_owner(name).await {
            return true;
        }
    }
    if let Ok(activatable) = dbus.list_activatable_names().await {
        if activatable.iter().any(|n| n.as_str() == bus_name) {
            return true;
        }
    }
    false
}

async fn detect_power_profiles(bus: &Connection) -> Option<PowerProfilesInfo> {
    if probe_dbus_service(bus, UPOWER_PPD_BUS_NAME).await {
        if let Ok(proxy) = UPowerPowerProfilesProxy::new(bus).await {
            if let Ok(raw) = proxy.profiles().await {
                let profiles = extract_profile_names(&raw);
                if !profiles.is_empty() {
                    return Some(PowerProfilesInfo {
                        kind: PowerProfilesKind::UPower,
                        profiles,
                    });
                }
            }
        }
    }
    if probe_dbus_service(bus, HADESS_PPD_BUS_NAME).await {
        if let Ok(proxy) = HadessPowerProfilesProxy::new(bus).await {
            if let Ok(raw) = proxy.profiles().await {
                let profiles = extract_profile_names(&raw);
                if !profiles.is_empty() {
                    return Some(PowerProfilesInfo {
                        kind: PowerProfilesKind::Hadess,
                        profiles,
                    });
                }
            }
        }
    }
    None
}

fn extract_profile_names(entries: &[HashMap<String, OwnedValue>]) -> Vec<String> {
    let mut out = Vec::new();
    for entry in entries {
        if let Some(val) = entry.get("Profile") {
            if let Ok(name) = <&str>::try_from(val) {
                if !name.is_empty() && !out.iter().any(|p| p == name) {
                    out.push(name.to_string());
                }
            }
        }
    }
    out
}

#[async_trait]
impl SensorBackend for GenericBackend {
    fn id(&self) -> &str {
        "generic"
    }

    fn sensors(&self) -> Vec<SensorDescriptor> {
        let mut sensors = vec![
            SensorDescriptor::sensor("cpu_usage", "CPU Usage")
                .with_unit("%")
                .with_state_class("measurement")
                .with_suggested_display_precision(1)
                .with_icon("mdi:cpu-64-bit"),
            SensorDescriptor::sensor("memory_usage", "Memory Usage")
                .with_unit("%")
                .with_state_class("measurement")
                .with_suggested_display_precision(1)
                .with_icon("mdi:memory"),
            SensorDescriptor::sensor("load_1m", "Load Average (1m)")
                .with_state_class("measurement")
                .with_suggested_display_precision(2)
                .with_icon("mdi:gauge"),
        ];
        if self.last_boot.is_some() {
            // Replaces the old `uptime_seconds` counter. A `timestamp` sensor
            // holding the boot instant changes once per boot rather than every
            // poll tick, matching Home Assistant's own integrations.
            sensors.push(
                SensorDescriptor::sensor("last_boot", "Last Boot")
                    .with_device_class("timestamp")
                    .with_entity_category("diagnostic")
                    .without_expiry()
                    .with_icon("mdi:clock-outline"),
            );
        }
        for mount in self.disk_mounts() {
            let id = disk_sensor_id(&mount);
            sensors.push(
                SensorDescriptor::sensor(id, format!("Disk Usage ({mount})"))
                    .with_unit("%")
                    .with_state_class("measurement")
                    .with_suggested_display_precision(1)
                    .with_icon("mdi:harddisk"),
            );
        }
        if self.login1_session.is_some() {
            sensors.push(
                // Deliberately NO device_class: `running` renders ON as
                // "Running" at the exact moments the session is idle.
                SensorDescriptor::binary_sensor("idle", "Idle")
                    .with_entity_category("diagnostic")
                    .with_icon("mdi:sleep"),
            );
            // No standalone "locked" binary_sensor: the `lock` command entity
            // reads back the "locked" key poll() publishes (Issue #13).
        }
        if self.system_bus.is_some() {
            sensors.push(
                SensorDescriptor::event(
                    "session_event",
                    "Session Event",
                    vec![
                        "locked".into(),
                        "unlocked".into(),
                        "idle".into(),
                        "active".into(),
                        "sleep_prepare".into(),
                        "sleep_resume".into(),
                    ],
                )
                .with_entity_category("diagnostic")
                .with_icon("mdi:account-clock"),
            );
        }
        if self.battery_device.is_some() {
            sensors.push(
                SensorDescriptor::sensor("battery_percent", "Battery")
                    .with_unit("%")
                    .with_device_class("battery")
                    .with_state_class("measurement")
                    .with_suggested_display_precision(0)
                    .with_force_update(true)
                    .with_icon("mdi:battery"),
            );
            sensors.push(
                SensorDescriptor::binary_sensor("battery_charging", "Battery Charging")
                    .with_device_class("battery_charging")
                    .with_icon("mdi:battery-charging"),
            );
        }
        sensors
    }

    async fn poll(&self) -> Vec<SensorState> {
        let mut out = Vec::new();

        {
            let mut sys = self.sys.lock().await;
            sys.refresh_cpu_usage();
            sys.refresh_memory();
            out.push(SensorState::new("cpu_usage", round1(sys.global_cpu_usage())));
            let mem_pct = if sys.total_memory() > 0 {
                100.0 * sys.used_memory() as f64 / sys.total_memory() as f64
            } else {
                0.0
            };
            out.push(SensorState::new("memory_usage", round1(mem_pct as f32)));
        }

        let load = System::load_average();
        out.push(SensorState::new("load_1m", round1(load.one as f32)));
        if let Some(last_boot) = &self.last_boot {
            out.push(SensorState::new("last_boot", last_boot.clone()));
        }

        {
            let mut disks = self.disks.lock().await;
            disks.refresh_list();
            for mount in self.disk_mounts() {
                if let Some(disk) = disks
                    .iter()
                    .find(|d| d.mount_point().to_string_lossy() == mount)
                {
                    let total = disk.total_space();
                    let avail = disk.available_space();
                    if total > 0 {
                        let used_pct = 100.0 * (total - avail) as f64 / total as f64;
                        out.push(SensorState::new(
                            disk_sensor_id(&mount),
                            round1(used_pct as f32),
                        ));
                    }
                }
            }
        }

        if let Some(session) = self.login1_session_proxy().await {
            if let Ok(idle) = session.idle_hint().await {
                out.push(SensorState::binary("idle", idle));
            }
            if let Ok(locked) = session.locked_hint().await {
                out.push(SensorState::binary("locked", locked));
            }
        }

        if let Some(battery) = self.battery_proxy().await {
            if let Ok(pct) = battery.percentage().await {
                out.push(SensorState::new("battery_percent", round1(pct as f32)));
            }
            if let Ok(state) = battery.state().await {
                // UPower device state: 1 = charging, others = not charging.
                out.push(SensorState::binary("battery_charging", state == 1));
            }
        }

        if self.system_bus.is_some() && self.config.sleep_inhibitor {
            let active = self.inhibit_fd.lock().await.is_some();
            out.push(SensorState::binary("keep_awake", active));
        }

        if let Some(profile) = self.read_active_power_profile().await {
            out.push(SensorState::new("power_profile", profile));
        }

        out
    }

    async fn subscribe(&self, tx: EventSender) {
        let Some(bus) = self.system_bus.clone() else {
            return;
        };

        let tx_sleep = tx.clone();
        let bus_sleep = bus.clone();
        let sleep_task = async move {
            let mgr = match Login1ManagerProxy::new(&bus_sleep).await {
                Ok(m) => m,
                Err(e) => {
                    warn!("generic backend: login1 manager proxy for PrepareForSleep: {e}");
                    return;
                }
            };
            let mut stream = match mgr.receive_prepare_for_sleep().await {
                Ok(s) => s,
                Err(e) => {
                    warn!("generic backend: subscribe PrepareForSleep: {e}");
                    return;
                }
            };
            while let Some(signal) = next_item(&mut stream).await {
                let Ok(args) = signal.args() else {
                    continue;
                };
                let event_type = if args.start {
                    "sleep_prepare"
                } else {
                    "sleep_resume"
                };
                debug!("generic backend: login1 PrepareForSleep({})", args.start);
                if tx_sleep
                    .send(AgentEvent::HaEvent {
                        id: "session_event".to_string(),
                        event_type: event_type.to_string(),
                        attributes: serde_json::Map::new(),
                    })
                    .await
                    .is_err()
                {
                    break;
                }
                if !args.start && tx_sleep.send(AgentEvent::ReconnectMqtt).await.is_err() {
                    break;
                }
            }
        };

        let session_path = self.login1_session.clone();
        let session_task = async move {
            let Some(path) = session_path else {
                return;
            };
            let session = match Login1SessionProxy::builder(&bus)
                .path(path)
                .ok()
                .map(|b| b.build())
            {
                Some(fut) => match fut.await {
                    Ok(p) => p,
                    Err(e) => {
                        warn!("generic backend: login1 session proxy for subscribe: {e}");
                        return;
                    }
                },
                None => return,
            };

            let mut locked_stream = session.receive_locked_hint_changed().await;
            let mut idle_stream = session.receive_idle_hint_changed().await;

            let mut last_locked: Option<bool> = None;
            let mut last_idle: Option<bool> = None;

            loop {
                tokio::select! {
                    Some(prop) = next_item(&mut locked_stream) => {
                        if let Ok(locked) = prop.get().await {
                            let changed = last_locked.replace(locked).is_some_and(|prev| prev != locked);
                            if tx
                                .send(AgentEvent::StateUpdate(vec![SensorState::binary("locked", locked)]))
                                .await
                                .is_err()
                            {
                                break;
                            }
                            if changed {
                                let event_type = if locked { "locked" } else { "unlocked" };
                                if tx
                                    .send(AgentEvent::HaEvent {
                                        id: "session_event".to_string(),
                                        event_type: event_type.to_string(),
                                        attributes: serde_json::Map::new(),
                                    })
                                    .await
                                    .is_err()
                                {
                                    break;
                                }
                            }
                        }
                    }
                    Some(prop) = next_item(&mut idle_stream) => {
                        if let Ok(idle) = prop.get().await {
                            let changed = last_idle.replace(idle).is_some_and(|prev| prev != idle);
                            if tx
                                .send(AgentEvent::StateUpdate(vec![SensorState::binary("idle", idle)]))
                                .await
                                .is_err()
                            {
                                break;
                            }
                            if changed {
                                let event_type = if idle { "idle" } else { "active" };
                                if tx
                                    .send(AgentEvent::HaEvent {
                                        id: "session_event".to_string(),
                                        event_type: event_type.to_string(),
                                        attributes: serde_json::Map::new(),
                                    })
                                    .await
                                    .is_err()
                                {
                                    break;
                                }
                            }
                        }
                    }
                    else => break,
                }
            }
        };

        tokio::join!(sleep_task, session_task);
    }
}

#[async_trait]
impl CommandBackend for GenericBackend {
    fn id(&self) -> &str {
        "generic"
    }

    fn commands(&self) -> Vec<CommandDescriptor> {
        let mut cmds = Vec::new();
        if self.login1_session.is_some() {
            // Single self-reporting `lock` entity — state reads back from
            // the "locked" state-JSON key poll() publishes (Issue #13).
            cmds.push(
                CommandDescriptor::lock("lock", "Lock Screen")
                    .with_state_key("locked")
                    .with_icon("mdi:lock"),
            );
        }
        if self.system_bus.is_some() {
            cmds.push(CommandDescriptor::button("suspend", "Suspend").with_icon("mdi:power-sleep"));
            if self.config.sleep_inhibitor {
                cmds.push(
                    CommandDescriptor::switch("keep_awake", "Keep Awake").with_icon("mdi:coffee"),
                );
            }
            if self.config.power_actions {
                cmds.push(CommandDescriptor::button("reboot", "Reboot").with_icon("mdi:restart"));
                cmds.push(CommandDescriptor::button("shutdown", "Shutdown").with_icon("mdi:power"));
                cmds.push(
                    CommandDescriptor::button("hibernate", "Hibernate")
                        .with_icon("mdi:power-sleep"),
                );
            }
        }
        if let Some(pp) = &self.power_profiles {
            if self.config.power_profiles {
                cmds.push(
                    CommandDescriptor::select("power_profile", "Power Profile", pp.profiles.clone())
                        .with_icon("mdi:speedometer"),
                );
            }
        }
        if self.has_notifications && self.config.notifications {
            // A first-class HA notify entity (2024.5+): only advertised when
            // a notification daemon actually exists on the session bus.
            cmds.push(
                CommandDescriptor::notify("notify", "Send Notification").with_icon("mdi:bell"),
            );
        }
        cmds
    }

    async fn handle(&self, command_id: &str, payload: &str) -> anyhow::Result<()> {
        match command_id {
            "lock" => {
                // HA's `lock` domain sends both LOCK and UNLOCK over the
                // same command_topic. login1 has no D-Bus path to unlock a
                // session without user authentication, so UNLOCK is a no-op.
                if payload.trim().eq_ignore_ascii_case("unlock") {
                    warn!(
                        "generic backend: ignoring UNLOCK — login1 has no unlock capability by design"
                    );
                    return Ok(());
                }
                let session = self
                    .login1_session_proxy()
                    .await
                    .ok_or_else(|| anyhow::anyhow!("no login1 session available"))?;
                session.lock().await?;
                Ok(())
            }
            "suspend" => {
                let bus = self
                    .system_bus
                    .as_ref()
                    .ok_or_else(|| anyhow::anyhow!("no system bus available"))?;
                let mgr = Login1ManagerProxy::new(bus).await?;
                mgr.suspend(true).await?;
                Ok(())
            }
            "reboot" => {
                if !self.config.power_actions {
                    anyhow::bail!("power_actions is disabled in configuration");
                }
                let bus = self
                    .system_bus
                    .as_ref()
                    .ok_or_else(|| anyhow::anyhow!("no system bus available"))?;
                let mgr = Login1ManagerProxy::new(bus).await?;
                mgr.reboot(false).await?;
                Ok(())
            }
            "shutdown" => {
                if !self.config.power_actions {
                    anyhow::bail!("power_actions is disabled in configuration");
                }
                let bus = self
                    .system_bus
                    .as_ref()
                    .ok_or_else(|| anyhow::anyhow!("no system bus available"))?;
                let mgr = Login1ManagerProxy::new(bus).await?;
                mgr.power_off(false).await?;
                Ok(())
            }
            "hibernate" => {
                if !self.config.power_actions {
                    anyhow::bail!("power_actions is disabled in configuration");
                }
                let bus = self
                    .system_bus
                    .as_ref()
                    .ok_or_else(|| anyhow::anyhow!("no system bus available"))?;
                let mgr = Login1ManagerProxy::new(bus).await?;
                mgr.hibernate(false).await?;
                Ok(())
            }
            "keep_awake" => {
                if !self.config.sleep_inhibitor {
                    anyhow::bail!("sleep_inhibitor is disabled in configuration");
                }
                let enable = parse_bool_payload(payload)
                    .ok_or_else(|| anyhow::anyhow!("invalid keep_awake payload: {payload:?}"))?;
                let mut guard = self.inhibit_fd.lock().await;
                if enable {
                    if guard.is_none() {
                        let bus = self
                            .system_bus
                            .as_ref()
                            .ok_or_else(|| anyhow::anyhow!("no system bus available"))?;
                        let mgr = Login1ManagerProxy::new(bus).await?;
                        let fd = mgr
                            .inhibit(
                                "sleep:idle",
                                "ha-linux-agent",
                                "Requested via Home Assistant",
                                "block",
                            )
                            .await?;
                        *guard = Some(fd);
                    }
                } else {
                    *guard = None;
                }
                Ok(())
            }
            "power_profile" => {
                let profile = payload.trim();
                self.write_active_power_profile(profile).await
            }
            "notify" => {
                let bus = self
                    .session_bus
                    .as_ref()
                    .ok_or_else(|| anyhow::anyhow!("no session bus available"))?;
                let proxy = NotificationsProxy::new(bus).await?;
                let (title, body) = parse_notify_payload(payload);
                proxy
                    .notify(
                        "Home Assistant",
                        0,
                        "",
                        &title,
                        &body,
                        &[],
                        Default::default(),
                        5000,
                    )
                    .await?;
                Ok(())
            }
            other => Err(anyhow::anyhow!("unknown generic command: {other}")),
        }
    }
}

/// Boot instant as an RFC3339 UTC timestamp, or None if the clock is
/// nonsense (uptime longer than the wall clock — a real state on a machine
/// booted before NTP has run).
fn boot_time_rfc3339() -> Option<String> {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_secs();
    let boot = now.checked_sub(System::uptime())?;
    Some(rfc3339_utc(boot))
}

/// Formats a Unix timestamp as RFC3339 UTC, e.g. `2026-08-09T00:39:42+00:00`.
fn rfc3339_utc(epoch_secs: u64) -> String {
    let days = (epoch_secs / 86_400) as i64;
    let secs_of_day = epoch_secs % 86_400;

    // civil_from_days: days since 1970-01-01 -> (y, m, d)
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };

    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}+00:00",
        y,
        m,
        d,
        secs_of_day / 3600,
        (secs_of_day % 3600) / 60,
        secs_of_day % 60
    )
}

fn disk_sensor_id(mount: &str) -> String {
    if mount == "/" {
        "disk_usage_root".to_string()
    } else {
        format!("disk_usage_{}", mount.trim_matches('/').replace('/', "_"))
    }
}

/// Parse an HA switch payload (`ON`/`OFF`, `true`/`false`, `1`/`0`).
fn parse_bool_payload(payload: &str) -> Option<bool> {
    match payload.trim().to_ascii_lowercase().as_str() {
        "on" | "true" | "1" => Some(true),
        "off" | "false" | "0" => Some(false),
        _ => None,
    }
}

/// Notify payload shapes: raw text (`message`), a JSON object with optional
/// `title` plus `message`, or empty (a friendly default).
fn parse_notify_payload(payload: &str) -> (String, String) {
    if payload.is_empty() {
        return (
            "Home Assistant".to_string(),
            "Hello from Home Assistant".to_string(),
        );
    }
    if let Ok(v) = serde_json::from_str::<serde_json::Value>(payload) {
        if let Some(obj) = v.as_object() {
            let message = obj
                .get("message")
                .and_then(|m| m.as_str())
                .unwrap_or("Hello from Home Assistant");
            let title = obj
                .get("title")
                .and_then(|t| t.as_str())
                .unwrap_or("Home Assistant");
            return (title.to_string(), message.to_string());
        }
    }
    ("Home Assistant".to_string(), payload.to_string())
}

fn round1(v: f32) -> f64 {
    ((v as f64) * 10.0).round() / 10.0
}

async fn next_item<S: Stream + Unpin>(stream: &mut S) -> Option<S::Item> {
    std::future::poll_fn(|cx| std::pin::Pin::new(&mut *stream).poll_next(cx)).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use ha_agent_core::model::Component;
    use zbus::zvariant::Value;

    /// Regression: poll() used `refresh_all()`, which never evicts dead
    /// processes, so RSS grew ~130 MB/day on a host with process churn.
    #[tokio::test]
    async fn poll_does_not_accumulate_process_table() {
        let backend = GenericBackend::new(GenericBackendConfig::default()).await;
        for _ in 0..50 {
            let mut child = std::process::Command::new("true")
                .spawn()
                .expect("spawn true");
            child.wait().expect("wait");
            let states = backend.poll().await;
            assert!(states.iter().any(|s| s.id == "cpu_usage"));
            assert!(states.iter().any(|s| s.id == "memory_usage"));
        }
        assert_eq!(backend.tracked_process_count().await, 0);
    }

    #[tokio::test]
    async fn numeric_sensors_carry_state_class_and_precision() {
        let backend = GenericBackend::new(GenericBackendConfig::default()).await;
        for d in backend.sensors() {
            let is_numeric_unit = matches!(d.unit.as_deref(), Some("%") | Some("s"));
            if is_numeric_unit {
                assert!(d.state_class.is_some(), "{} is missing state_class", d.id);
            }
            if d.unit.as_deref() == Some("%") {
                assert!(
                    d.suggested_display_precision.is_some(),
                    "{} is missing suggested_display_precision",
                    d.id
                );
            }
        }
    }

    #[tokio::test]
    async fn load_average_has_no_unit_but_keeps_its_statistics() {
        let backend = GenericBackend::new(GenericBackendConfig::default()).await;
        let load = backend
            .sensors()
            .into_iter()
            .find(|d| d.id == "load_1m")
            .unwrap();
        assert_eq!(load.unit, None);
        assert_eq!(load.state_class.as_deref(), Some("measurement"));
        assert_eq!(load.suggested_display_precision, Some(2));
    }

    #[tokio::test]
    async fn idle_sensor_is_not_labelled_running() {
        let backend = GenericBackend::new(GenericBackendConfig::default()).await;
        if let Some(idle) = backend.sensors().into_iter().find(|d| d.id == "idle") {
            assert_eq!(
                idle.device_class, None,
                "ON must not be labelled 'Running' for an idle sensor"
            );
            assert_eq!(idle.entity_category.as_deref(), Some("diagnostic"));
        }
    }

    #[tokio::test]
    async fn last_boot_is_constant_across_polls_and_never_expires() {
        let backend = GenericBackend::new(GenericBackendConfig::default()).await;
        let Some(descriptor) = backend.sensors().into_iter().find(|d| d.id == "last_boot") else {
            return;
        };
        assert_eq!(descriptor.device_class.as_deref(), Some("timestamp"));
        assert!(!descriptor.expires);
        assert_eq!(descriptor.state_class, None);
        assert!(backend.sensors().iter().all(|d| d.id != "uptime_seconds"));

        let first = backend
            .poll()
            .await
            .into_iter()
            .find(|s| s.id == "last_boot")
            .unwrap();
        let second = backend
            .poll()
            .await
            .into_iter()
            .find(|s| s.id == "last_boot")
            .unwrap();
        assert_eq!(first.value, second.value);
    }

    #[tokio::test]
    async fn no_id_collisions_between_sensors_and_commands() {
        let cfg = GenericBackendConfig {
            power_actions: true,
            ..Default::default()
        };
        let backend = GenericBackend::new(cfg).await;
        let sensor_ids: std::collections::HashSet<_> =
            backend.sensors().into_iter().map(|d| d.id).collect();
        for cmd in backend.commands() {
            assert!(
                !sensor_ids.contains(&cmd.id),
                "command id {} collides with a sensor id",
                cmd.id
            );
        }
    }

    #[tokio::test]
    async fn power_actions_are_opt_in() {
        let default_backend = GenericBackend::new(GenericBackendConfig::default()).await;
        let default_cmds: Vec<_> = default_backend
            .commands()
            .into_iter()
            .map(|c| c.id)
            .collect();
        assert!(!default_cmds.contains(&"reboot".to_string()));
        assert!(!default_cmds.contains(&"shutdown".to_string()));
        assert!(!default_cmds.contains(&"hibernate".to_string()));

        let opt_in = GenericBackend::new(GenericBackendConfig {
            power_actions: true,
            ..Default::default()
        })
        .await;
        if opt_in.system_bus.is_some() {
            let cmds: Vec<_> = opt_in.commands().into_iter().map(|c| c.id).collect();
            assert!(cmds.contains(&"reboot".to_string()));
            assert!(cmds.contains(&"shutdown".to_string()));
            assert!(cmds.contains(&"hibernate".to_string()));
        }
    }

    #[tokio::test]
    async fn session_event_has_expected_event_types() {
        let backend = GenericBackend::new(GenericBackendConfig::default()).await;
        if backend.system_bus.is_some() {
            let ev = backend
                .sensors()
                .into_iter()
                .find(|s| s.id == "session_event")
                .expect("session_event descriptor");
            assert_eq!(ev.component, Component::Event);
            assert!(!ev.expires);
            let types = ev.event_types.expect("event_types");
            for expected in [
                "locked",
                "unlocked",
                "idle",
                "active",
                "sleep_prepare",
                "sleep_resume",
            ] {
                assert!(types.contains(&expected.to_string()), "missing {expected}");
            }
        }
    }

    #[tokio::test]
    async fn keep_awake_and_notifications_respect_config() {
        let backend = GenericBackend::new(GenericBackendConfig {
            notifications: false,
            sleep_inhibitor: false,
            power_profiles: false,
            ..Default::default()
        })
        .await;
        let cmds: Vec<_> = backend.commands().into_iter().map(|c| c.id).collect();
        assert!(!cmds.contains(&"notify".to_string()));
        assert!(!cmds.contains(&"keep_awake".to_string()));
        assert!(!cmds.contains(&"power_profile".to_string()));
    }

    #[test]
    fn rfc3339_utc_formats_known_instants() {
        assert_eq!(rfc3339_utc(0), "1970-01-01T00:00:00+00:00");
        assert_eq!(rfc3339_utc(1_786_235_982), "2026-08-09T00:39:42+00:00");
        assert_eq!(rfc3339_utc(1_709_164_800), "2024-02-29T00:00:00+00:00");
        assert_eq!(rfc3339_utc(1_735_689_599), "2024-12-31T23:59:59+00:00");
    }

    #[test]
    fn notify_payload_accepts_raw_text() {
        let (title, body) = parse_notify_payload("washing machine done");
        assert_eq!(title, "Home Assistant");
        assert_eq!(body, "washing machine done");
    }

    #[test]
    fn notify_payload_accepts_json_title_and_message() {
        let (title, body) =
            parse_notify_payload(r#"{"title": "Alert", "message": "pool level low"}"#);
        assert_eq!(title, "Alert");
        assert_eq!(body, "pool level low");
    }

    #[test]
    fn notify_payload_defaults_when_empty() {
        let (title, body) = parse_notify_payload("");
        assert_eq!(title, "Home Assistant");
        assert!(!body.is_empty());
    }

    #[test]
    fn parse_bool_payload_handles_common_forms() {
        assert_eq!(parse_bool_payload("ON"), Some(true));
        assert_eq!(parse_bool_payload(" on "), Some(true));
        assert_eq!(parse_bool_payload("true"), Some(true));
        assert_eq!(parse_bool_payload("1"), Some(true));
        assert_eq!(parse_bool_payload("OFF"), Some(false));
        assert_eq!(parse_bool_payload("false"), Some(false));
        assert_eq!(parse_bool_payload("0"), Some(false));
        assert_eq!(parse_bool_payload("maybe"), None);
    }

    #[test]
    fn extract_profile_names_reads_and_deduplicates_profiles() {
        let mk = |name: &str| {
            let mut m = HashMap::new();
            m.insert(
                "Profile".to_string(),
                OwnedValue::try_from(Value::from(name)).unwrap(),
            );
            m
        };
        let entries = vec![mk("power-saver"), mk("balanced"), mk("balanced"), mk("performance")];
        assert_eq!(
            extract_profile_names(&entries),
            vec!["power-saver", "balanced", "performance"]
        );
    }

    #[test]
    fn disk_sensor_id_formats_mounts() {
        assert_eq!(disk_sensor_id("/"), "disk_usage_root");
        assert_eq!(disk_sensor_id("/home"), "disk_usage_home");
        assert_eq!(disk_sensor_id("/var/lib/data/"), "disk_usage_var_lib_data");
    }
}
