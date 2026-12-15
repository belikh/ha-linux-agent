use ha_agent_backend_audio::AudioBackend;
use ha_agent_backend_containers::ContainersBackend;
use ha_agent_backend_gamescope::GamescopeBackend;
use ha_agent_backend_generic::GenericBackend;
use ha_agent_backend_hardware::HardwareBackend;
use ha_agent_backend_headscale::HeadscaleBackend;
use ha_agent_backend_kde::KdeBackend;
use ha_agent_backend_launcher::{LauncherBackend, LauncherProfile, UnitScope};
use ha_agent_backend_lutris::LutrisBackend;
use ha_agent_backend_network::NetworkBackend;
use ha_agent_backend_niri::NiriBackend;
use ha_agent_backend_syncthing::SyncthingBackend;
use ha_agent_backend_systemd::SystemdBackend;
use ha_agent_backend_tcxwave::TcxWaveBackend;
use ha_agent_backend_updates::UpdatesBackend;
use ha_agent_backend_wayland::WaylandBackend;
use ha_agent_backend_zfs::ZfsBackend;
use ha_agent_core::config::LauncherScope;
use ha_agent_core::traits::{CommandBackend, SensorBackend};
use ha_agent_core::util::which_in_path;
use ha_agent_core::{Agent, Config};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

enum CliAction {
    Run { config: Option<PathBuf> },
    Decommission { config: Option<PathBuf> },
    Check { config: Option<PathBuf> },
    DumpDiscovery { config: Option<PathBuf> },
    ListBackends { config: Option<PathBuf> },
    Doctor { config: Option<PathBuf> },
    Version,
    Help,
}

fn parse_cli(args: &[String]) -> CliAction {
    let rest: Vec<&str> = args.iter().skip(1).map(String::as_str).collect();
    if rest.iter().any(|a| *a == "--version" || *a == "-V") {
        return CliAction::Version;
    }
    if rest.iter().any(|a| *a == "--help" || *a == "-h") {
        return CliAction::Help;
    }
    if rest.contains(&"--decommission") {
        let cfg = rest
            .iter()
            .find(|a| !a.starts_with('-'))
            .map(PathBuf::from);
        return CliAction::Decommission { config: cfg };
    }
    match rest.first().copied() {
        Some("check") => CliAction::Check {
            config: rest.get(1).map(PathBuf::from),
        },
        Some("dump-discovery") => CliAction::DumpDiscovery {
            config: rest.get(1).map(PathBuf::from),
        },
        Some("list-backends") => CliAction::ListBackends {
            config: rest.get(1).map(PathBuf::from),
        },
        Some("doctor") => CliAction::Doctor {
            config: rest.get(1).map(PathBuf::from),
        },
        Some(arg) if !arg.starts_with('-') => CliAction::Run {
            config: Some(PathBuf::from(arg)),
        },
        _ => CliAction::Run { config: None },
    }
}

fn resolve_config_path(explicit: Option<PathBuf>) -> PathBuf {
    if let Some(p) = explicit {
        return p;
    }
    if let Ok(env_path) = std::env::var("HA_LINUX_AGENT_CONFIG") {
        return PathBuf::from(env_path);
    }
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME") {
        let p = PathBuf::from(xdg).join("ha-linux-agent/config.toml");
        if p.exists() {
            return p;
        }
    }
    if let Some(home) = std::env::var_os("HOME") {
        let p = PathBuf::from(home).join(".config/ha-linux-agent/config.toml");
        if p.exists() {
            return p;
        }
    }
    PathBuf::from("/etc/ha-linux-agent/config.toml")
}

struct BackendInfo {
    name: &'static str,
    enabled: bool,
    detected: bool,
    sensors: usize,
    commands: usize,
}

async fn build_backends(
    config: &Config,
) -> (
    Vec<Box<dyn SensorBackend>>,
    Vec<Box<dyn CommandBackend>>,
    Vec<BackendInfo>,
) {
    let mut sensor_backends: Vec<Box<dyn SensorBackend>> = Vec::new();
    let mut command_backends: Vec<Box<dyn CommandBackend>> = Vec::new();
    let mut report: Vec<BackendInfo> = Vec::new();

    {
        let enabled = config.backends.generic.enable;
        let detected = GenericBackend::detect();
        let (mut s, mut c) = (0, 0);
        if enabled && detected {
            let backend = Arc::new(GenericBackend::new(config.backends.generic.clone()).await);
            s = backend.sensors().len();
            c = backend.commands().len();
            sensor_backends.push(Box::new(backend.clone()));
            command_backends.push(Box::new(backend));
        }
        report.push(BackendInfo {
            name: "generic",
            enabled,
            detected,
            sensors: s,
            commands: c,
        });
    }

    {
        let enabled = config.backends.hardware.enable;
        let detected = HardwareBackend::detect();
        let (mut s, mut c) = (0, 0);
        if enabled && detected {
            let backend = Arc::new(HardwareBackend::new(config.backends.hardware.clone()));
            if !backend.is_empty() {
                s = backend.sensors().len();
                c = backend.commands().len();
                sensor_backends.push(Box::new(backend.clone()));
                command_backends.push(Box::new(backend));
            }
        }
        report.push(BackendInfo {
            name: "hardware",
            enabled,
            detected,
            sensors: s,
            commands: c,
        });
    }

    {
        let enabled = config.backends.tcxwave.enable;
        let detected = TcxWaveBackend::detect();
        let (mut s, mut c) = (0, 0);
        if enabled && detected {
            let backend = Arc::new(TcxWaveBackend::new(config.backends.tcxwave.clone()));
            if !backend.is_empty() {
                s = backend.sensors().len();
                c = backend.commands().len();
                if s > 0 {
                    sensor_backends.push(Box::new(backend.clone()));
                }
                if c > 0 {
                    command_backends.push(Box::new(backend));
                }
            }
        }
        report.push(BackendInfo {
            name: "tcxwave",
            enabled,
            detected,
            sensors: s,
            commands: c,
        });
    }

    {
        let enabled = config.backends.niri.enable;
        let detected = NiriBackend::detect();
        let mut s = 0;
        if enabled && detected {
            let backend = NiriBackend::new();
            s = backend.sensors().len();
            sensor_backends.push(Box::new(backend));
        }
        report.push(BackendInfo {
            name: "niri",
            enabled,
            detected,
            sensors: s,
            commands: 0,
        });
    }

    {
        let enabled = config.backends.kde.enable;
        let detected = KdeBackend::detect().await;
        let mut s = 0;
        if enabled && detected {
            match KdeBackend::new().await {
                Ok(backend) => {
                    s = backend.sensors().len();
                    sensor_backends.push(Box::new(backend));
                }
                Err(e) => tracing::warn!("kde backend init failed: {e}"),
            }
        }
        report.push(BackendInfo {
            name: "kde",
            enabled,
            detected,
            sensors: s,
            commands: 0,
        });
    }

    {
        let enabled = config.backends.zfs.enable;
        let detected = ZfsBackend::detect();
        let mut s = 0;
        if enabled && detected {
            let backend = ZfsBackend::new_async(config.backends.zfs.pools.clone()).await;
            s = backend.sensors().len();
            sensor_backends.push(Box::new(backend));
        }
        report.push(BackendInfo {
            name: "zfs",
            enabled,
            detected,
            sensors: s,
            commands: 0,
        });
    }

    {
        let enabled = config.backends.headscale.enable;
        let detected = HeadscaleBackend::detect();
        let mut s = 0;
        if enabled && detected {
            let backend = HeadscaleBackend::new();
            s = backend.sensors().len();
            sensor_backends.push(Box::new(backend));
        }
        report.push(BackendInfo {
            name: "headscale",
            enabled,
            detected,
            sensors: s,
            commands: 0,
        });
    }

    {
        let enabled = config.backends.gamescope.enable;
        let detected = GamescopeBackend::detect();
        let mut s = 0;
        if enabled && detected {
            let backend = GamescopeBackend::new();
            s = backend.sensors().len();
            sensor_backends.push(Box::new(backend));
        }
        report.push(BackendInfo {
            name: "gamescope",
            enabled,
            detected,
            sensors: s,
            commands: 0,
        });
    }

    {
        let enabled = config.backends.syncthing.enable;
        let mut detected = false;
        let mut s = 0;
        if enabled {
            match config.backends.syncthing.resolve_api_key() {
                Ok(Some(api_key)) => {
                    let address = config.backends.syncthing.address.clone();
                    detected = SyncthingBackend::detect(&address, &api_key).await;
                    if detected {
                        match SyncthingBackend::new(address, api_key).await {
                            Ok(backend) => {
                                s = backend.sensors().len();
                                sensor_backends.push(Box::new(backend));
                            }
                            Err(e) => tracing::warn!("syncthing backend init failed: {e}"),
                        }
                    }
                }
                Ok(None) => {}
                Err(e) => tracing::warn!("resolving syncthing api key: {e}"),
            }
        }
        report.push(BackendInfo {
            name: "syncthing",
            enabled,
            detected,
            sensors: s,
            commands: 0,
        });
    }

    {
        let enabled = config.backends.lutris.enable;
        let detected = LutrisBackend::detect();
        let mut c = 0;
        if enabled && detected {
            match LutrisBackend::new().await {
                Ok(backend) => {
                    c = backend.commands().len();
                    command_backends.push(Box::new(backend));
                }
                Err(e) => tracing::warn!("lutris backend init failed: {e}"),
            }
        }
        report.push(BackendInfo {
            name: "lutris",
            enabled,
            detected,
            sensors: 0,
            commands: c,
        });
    }

    {
        let profiles: Vec<LauncherProfile> = config
            .backends
            .launcher
            .apps
            .iter()
            .map(|p| LauncherProfile {
                id: p.id.clone(),
                name: p.name.clone(),
                unit: p.unit.clone(),
                scope: match p.scope {
                    LauncherScope::User => UnitScope::User,
                    LauncherScope::System => UnitScope::System,
                },
                group: p.group.clone(),
                icon: p.icon.clone(),
                backlight: p.backlight.clone(),
            })
            .collect();
        let enabled = !profiles.is_empty();
        let detected = LauncherBackend::detect(&profiles);
        let (mut s, mut c) = (0, 0);
        if enabled && detected {
            let backend = Arc::new(LauncherBackend::new(profiles));
            s = backend.sensors().len();
            c = backend.commands().len();
            sensor_backends.push(Box::new(backend.clone()));
            command_backends.push(Box::new(backend));
        }
        report.push(BackendInfo {
            name: "launcher",
            enabled,
            detected,
            sensors: s,
            commands: c,
        });
    }

    {
        let enabled = config.backends.audio.enable;
        let detected = AudioBackend::detect();
        let (mut s, mut c) = (0, 0);
        if enabled && detected {
            let backend = Arc::new(AudioBackend::new(config.backends.audio.clone()).await);
            s = backend.sensors().len();
            c = backend.commands().len();
            if s > 0 {
                sensor_backends.push(Box::new(backend.clone()));
            }
            if c > 0 {
                command_backends.push(Box::new(backend));
            }
        }
        report.push(BackendInfo {
            name: "audio",
            enabled,
            detected,
            sensors: s,
            commands: c,
        });
    }

    {
        let enabled = config.backends.wayland.enable;
        let detected = WaylandBackend::detect();
        let mut s = 0;
        if enabled && detected {
            let backend = WaylandBackend::new(config.backends.wayland.clone()).await;
            s = backend.sensors().len();
            if s > 0 {
                sensor_backends.push(Box::new(backend));
            }
        }
        report.push(BackendInfo {
            name: "wayland",
            enabled,
            detected,
            sensors: s,
            commands: 0,
        });
    }

    {
        let enabled = config.backends.systemd.enable;
        let detected = SystemdBackend::detect().await;
        let mut s = 0;
        if enabled && detected {
            match SystemdBackend::new(config.backends.systemd.clone()).await {
                Ok(backend) => {
                    s = backend.sensors().len();
                    sensor_backends.push(Box::new(backend));
                }
                Err(e) => tracing::warn!("systemd backend init failed: {e}"),
            }
        }
        report.push(BackendInfo {
            name: "systemd",
            enabled,
            detected,
            sensors: s,
            commands: 0,
        });
    }

    {
        let enabled = config.backends.network.enable;
        let detected = NetworkBackend::detect();
        let mut s = 0;
        if enabled && detected {
            let backend = NetworkBackend::new(config.backends.network.clone()).await;
            s = backend.sensors().len();
            if s > 0 {
                sensor_backends.push(Box::new(backend));
            }
        }
        report.push(BackendInfo {
            name: "network",
            enabled,
            detected,
            sensors: s,
            commands: 0,
        });
    }

    {
        let enabled = config.backends.containers.enable;
        let detected = ContainersBackend::detect(&config.backends.containers);
        let (mut s, mut c) = (0, 0);
        if enabled && detected {
            match ContainersBackend::new(config.backends.containers.clone()).await {
                Ok(backend) => {
                    let backend = Arc::new(backend);
                    s = backend.sensors().len();
                    c = backend.commands().len();
                    sensor_backends.push(Box::new(backend.clone()));
                    if c > 0 {
                        command_backends.push(Box::new(backend));
                    }
                }
                Err(e) => tracing::warn!("containers backend init failed: {e}"),
            }
        }
        report.push(BackendInfo {
            name: "containers",
            enabled,
            detected,
            sensors: s,
            commands: c,
        });
    }

    {
        let enabled = config.backends.updates.enable;
        let detected = UpdatesBackend::detect();
        let mut s = 0;
        if enabled && detected {
            let backend = UpdatesBackend::new(config.backends.updates.clone());
            s = backend.sensors().len();
            if s > 0 {
                sensor_backends.push(Box::new(backend));
            }
        }
        report.push(BackendInfo {
            name: "updates",
            enabled,
            detected,
            sensors: s,
            commands: 0,
        });
    }

    (sensor_backends, command_backends, report)
}

fn validate_config(path: &Path) -> anyhow::Result<Config> {
    let config = Config::load(path)?;
    let _ = config.mqtt.resolve_password()?;
    if config.mqtt.tls {
        let ca = config
            .mqtt
            .ca_file
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("mqtt.tls = true requires mqtt.ca_file"))?;
        let pem = std::fs::read(ca)
            .map_err(|e| anyhow::anyhow!("reading mqtt.ca_file {ca}: {e}"))?;
        if pem.is_empty() {
            anyhow::bail!("mqtt.ca_file {ca} is empty");
        }
    }
    Ok(config)
}

async fn dbus_name_has_owner(conn: &zbus::Connection, name: &str) -> bool {
    let Ok(proxy) = zbus::fdo::DBusProxy::new(conn).await else {
        return false;
    };
    let Ok(bus_name) = zbus::names::BusName::try_from(name) else {
        return false;
    };
    proxy.name_has_owner(bus_name).await.unwrap_or(false)
}

async fn run_doctor(config_path: &Path) -> anyhow::Result<()> {
    let mut failures = 0usize;

    let report = |status: &str, check: &str, detail: &str| {
        println!("[{status}] {check}: {detail}");
    };

    // 1. Config & credentials
    let config = match validate_config(config_path) {
        Ok(cfg) => {
            report(
                "PASS",
                "config",
                &format!(
                    "loaded {} (device={}, mqtt={}:{})",
                    config_path.display(),
                    cfg.device.id,
                    cfg.mqtt.host,
                    cfg.mqtt.port
                ),
            );
            Some(cfg)
        }
        Err(e) => {
            failures += 1;
            report(
                "FAIL",
                "config",
                &format!("{e} — pass a valid path or set HA_LINUX_AGENT_CONFIG"),
            );
            None
        }
    };

    // 2. MQTT TCP reachability
    if let Some(cfg) = &config {
        let addr = format!("{}:{}", cfg.mqtt.host, cfg.mqtt.port);
        match tokio::time::timeout(
            Duration::from_secs(3),
            tokio::net::TcpStream::connect(&addr),
        )
        .await
        {
            Ok(Ok(_)) => report("PASS", "mqtt.tcp", &format!("reachable at {addr}")),
            Ok(Err(e)) => {
                failures += 1;
                report(
                    "FAIL",
                    "mqtt.tcp",
                    &format!("cannot connect to {addr}: {e} — check broker host/port and firewall"),
                );
            }
            Err(_) => {
                failures += 1;
                report(
                    "FAIL",
                    "mqtt.tcp",
                    &format!("timed out connecting to {addr} after 3s"),
                );
            }
        }
    }

    // 3. System D-Bus + system services
    match zbus::Connection::system().await {
        Ok(sys) => {
            report("PASS", "dbus.system", "connected to system bus");
            for (svc, label, hint) in [
                (
                    "org.freedesktop.login1",
                    "dbus.login1",
                    "needed for lock/suspend/idle/sleep-inhibitor",
                ),
                (
                    "org.freedesktop.UPower",
                    "dbus.upower",
                    "needed for battery sensors",
                ),
                (
                    "org.freedesktop.NetworkManager",
                    "dbus.networkmanager",
                    "needed for network/Wi-Fi backend",
                ),
                (
                    "org.bluez",
                    "dbus.bluez",
                    "needed for Bluetooth backend",
                ),
            ] {
                if dbus_name_has_owner(&sys, svc).await {
                    report("PASS", label, &format!("{svc} is active"));
                } else {
                    report("WARN", label, &format!("{svc} not owned ({hint})"));
                }
            }
            let ppd = dbus_name_has_owner(&sys, "org.freedesktop.UPower.PowerProfiles").await
                || dbus_name_has_owner(&sys, "net.hadess.PowerProfiles").await;
            if ppd {
                report("PASS", "dbus.power-profiles", "power-profiles-daemon active");
            } else {
                report(
                    "WARN",
                    "dbus.power-profiles",
                    "power-profiles-daemon not active (install/enable power-profiles-daemon or tuned-ppd)",
                );
            }
        }
        Err(e) => {
            report(
                "WARN",
                "dbus.system",
                &format!("unavailable: {e} — system D-Bus backends will be disabled"),
            );
        }
    }

    // 4. Session D-Bus + Notifications
    match zbus::Connection::session().await {
        Ok(sess) => {
            report("PASS", "dbus.session", "connected to session bus");
            if dbus_name_has_owner(&sess, "org.freedesktop.Notifications").await {
                report(
                    "PASS",
                    "dbus.notifications",
                    "org.freedesktop.Notifications is owned",
                );
            } else {
                report(
                    "WARN",
                    "dbus.notifications",
                    "no notification daemon owns org.freedesktop.Notifications (start mako/dunst/swaync/DE daemon)",
                );
            }
        }
        Err(e) => {
            report(
                "WARN",
                "dbus.session",
                &format!("unavailable ({e}) — normal for headless/system-role hosts"),
            );
        }
    }

    // 5. Backlight & cpufreq permissions
    let backlight_dir = Path::new("/sys/class/backlight");
    if let Ok(mut entries) = std::fs::read_dir(backlight_dir) {
        if let Some(Ok(first)) = entries.next() {
            let bfile = first.path().join("brightness");
            let writable = std::fs::OpenOptions::new().write(true).open(&bfile).is_ok();
            if writable {
                report(
                    "PASS",
                    "sysfs.backlight",
                    &format!("{} is writable", bfile.display()),
                );
            } else {
                report(
                    "WARN",
                    "sysfs.backlight",
                    &format!(
                        "{} is read-only — add udev rule or video group for brightness control",
                        bfile.display()
                    ),
                );
            }
        } else {
            report("WARN", "sysfs.backlight", "no backlight devices found");
        }
    } else {
        report("WARN", "sysfs.backlight", "/sys/class/backlight not present");
    }

    let gov_path = Path::new("/sys/devices/system/cpu/cpu0/cpufreq/scaling_governor");
    if gov_path.exists() {
        let writable = std::fs::OpenOptions::new()
            .write(true)
            .open(gov_path)
            .is_ok();
        if writable {
            report("PASS", "sysfs.cpufreq", "scaling_governor is writable");
        } else {
            report(
                "WARN",
                "sysfs.cpufreq",
                "scaling_governor is read-only (run as root or configure udev/sysfs permissions for writes)",
            );
        }
    } else {
        report("WARN", "sysfs.cpufreq", "cpufreq sysfs interface not present");
    }

    // 5b. Intel/AMD RAPL package power & limit permissions
    let rapl_dir = Path::new("/sys/class/powercap/intel-rapl:0");
    if rapl_dir.is_dir() {
        let energy_readable = std::fs::read_to_string(rapl_dir.join("energy_uj")).is_ok();
        let pl1_writable = std::fs::OpenOptions::new()
            .write(true)
            .open(rapl_dir.join("constraint_0_power_limit_uw"))
            .is_ok();
        if energy_readable && pl1_writable {
            report(
                "PASS",
                "sysfs.rapl",
                "intel-rapl:0 energy_uj readable and PL1 limit writable",
            );
        } else if energy_readable {
            report(
                "PASS",
                "sysfs.rapl",
                "intel-rapl:0 energy_uj readable (PL1/PL2 limits read-only)",
            );
        } else {
            report(
                "WARN",
                "sysfs.rapl",
                "intel-rapl:0 present but energy_uj is not readable (add udev rule for video group if RAPL telemetry is desired)",
            );
        }
    }

    // 5c. Toshiba TCxWave 6140-E45 hardware permissions (only when detected)
    if TcxWaveBackend::detect() {
        let lcd = Path::new("/dev/tcxwave-lcd");
        if lcd.exists() {
            let ok = std::fs::OpenOptions::new().read(true).write(true).open(lcd).is_ok();
            if ok {
                report("PASS", "tcxwave.lcd", "/dev/tcxwave-lcd is accessible");
            } else {
                report(
                    "WARN",
                    "tcxwave.lcd",
                    "/dev/tcxwave-lcd exists but is not rw — add agent user to plugdev group",
                );
            }
        } else {
            report(
                "WARN",
                "tcxwave.lcd",
                "/dev/tcxwave-lcd not found (install 99-toshiba-tcxwave.rules)",
            );
        }

        if let Some(bus) = ha_agent_backend_tcxwave::cp::discover_i801_bus(Path::new("/sys")) {
            let i2c_path = format!("/dev/i2c-{bus}");
            let ok = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(&i2c_path)
                .is_ok();
            if ok {
                report("PASS", "tcxwave.i2c", &format!("{i2c_path} (i801_smbus) is accessible"));
            } else {
                report(
                    "WARN",
                    "tcxwave.i2c",
                    &format!("{i2c_path} is not rw — load i2c-dev and add agent user to i2c group"),
                );
            }
        } else {
            report("WARN", "tcxwave.i2c", "SMBus I801 adapter not found (load i2c-i801)");
        }

        if let Some(pwm4) = ha_agent_backend_tcxwave::display::discover_nct_pwm4(Path::new("/sys")) {
            let ok = std::fs::OpenOptions::new().write(true).open(&pwm4).is_ok();
            if ok {
                report(
                    "PASS",
                    "tcxwave.pwm4",
                    &format!("{} is writable", pwm4.display()),
                );
            } else {
                report(
                    "WARN",
                    "tcxwave.pwm4",
                    &format!("{} is read-only — add udev video-group rule", pwm4.display()),
                );
            }
        } else {
            report(
                "WARN",
                "tcxwave.pwm4",
                "nct6793 pwm4 not found (boot with acpi_enforce_resources=lax and load nct6775)",
            );
        }
    }

    // 6. Wayland env
    match (
        std::env::var("WAYLAND_DISPLAY").ok(),
        std::env::var("XDG_RUNTIME_DIR").ok(),
    ) {
        (Some(wd), Some(xrd)) if !wd.is_empty() && !xrd.is_empty() => {
            report(
                "PASS",
                "wayland.env",
                &format!("WAYLAND_DISPLAY={wd}, XDG_RUNTIME_DIR={xrd}"),
            );
        }
        _ => {
            report(
                "WARN",
                "wayland.env",
                "WAYLAND_DISPLAY/XDG_RUNTIME_DIR not set (normal for headless/system-role hosts)",
            );
        }
    }

    // 7. zpool / tailscale binaries
    for (bin, label) in [("zpool", "bin.zpool"), ("tailscale", "bin.tailscale")] {
        match which_in_path(bin) {
            Some(p) => report("PASS", label, &format!("found at {}", p.display())),
            None => report("WARN", label, &format!("{bin} not found on PATH")),
        }
    }

    // 8. Docker / Podman socket
    let mut candidates = vec![
        PathBuf::from("/run/docker.sock"),
        PathBuf::from("/run/podman/podman.sock"),
    ];
    if let Some(xrd) = std::env::var_os("XDG_RUNTIME_DIR") {
        candidates.push(PathBuf::from(xrd).join("podman/podman.sock"));
    }
    if let Some(found) = candidates.into_iter().find(|p| p.exists()) {
        report(
            "PASS",
            "containers.socket",
            &format!("found {}", found.display()),
        );
    } else {
        report(
            "WARN",
            "containers.socket",
            "no Docker or Podman socket found (/run/docker.sock or podman.sock)",
        );
    }

    if failures > 0 {
        anyhow::bail!("doctor found {failures} failing check(s)");
    }
    Ok(())
}

fn print_help() {
    println!(
        "\
ha-linux-agent {} — Home Assistant MQTT companion daemon for Linux

USAGE:
    ha-linux-agent [config.toml]
    ha-linux-agent --decommission [config.toml]
    ha-linux-agent check [config.toml]
    ha-linux-agent dump-discovery [config.toml]
    ha-linux-agent list-backends [config.toml]
    ha-linux-agent doctor [config.toml]
    ha-linux-agent --version | -V
    ha-linux-agent --help | -h",
        env!("CARGO_PKG_VERSION")
    );
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let action = parse_cli(&args);

    match action {
        CliAction::Version => {
            println!("ha-linux-agent {}", env!("CARGO_PKG_VERSION"));
            return Ok(());
        }
        CliAction::Help => {
            print_help();
            return Ok(());
        }
        CliAction::Check { config } => {
            let path = resolve_config_path(config);
            let cfg = validate_config(&path)?;
            println!(
                "OK: {} (device={}, mqtt={}:{}, tls={})",
                path.display(),
                cfg.device.id,
                cfg.mqtt.host,
                cfg.mqtt.port,
                cfg.mqtt.tls
            );
            return Ok(());
        }
        CliAction::Doctor { config } => {
            let path = resolve_config_path(config);
            return run_doctor(&path).await;
        }
        CliAction::DumpDiscovery { config } => {
            let path = resolve_config_path(config);
            let cfg = Config::load(&path)?;
            let (sensors, commands, _) = build_backends(&cfg).await;
            let agent = Agent::new(cfg, sensors, commands);
            let (topic, payload) = agent.build_discovery_payload();
            eprintln!("# topic: {topic}");
            println!("{}", serde_json::to_string_pretty(&payload)?);
            return Ok(());
        }
        CliAction::ListBackends { config } => {
            let path = resolve_config_path(config);
            let cfg = Config::load(&path)?;
            let (_, _, report) = build_backends(&cfg).await;
            println!(
                "{:<14} {:<9} {:<10} {:>8} {:>9}",
                "BACKEND", "ENABLED", "DETECTED", "SENSORS", "COMMANDS"
            );
            for b in report {
                println!(
                    "{:<14} {:<9} {:<10} {:>8} {:>9}",
                    b.name,
                    if b.enabled { "yes" } else { "no" },
                    if b.detected { "yes" } else { "no" },
                    b.sensors,
                    b.commands
                );
            }
            return Ok(());
        }
        CliAction::Run { config } | CliAction::Decommission { config } => {
            let decommission = matches!(parse_cli(&args), CliAction::Decommission { .. });
            tracing_subscriber::fmt()
                .with_env_filter(
                    tracing_subscriber::EnvFilter::try_from_default_env()
                        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
                )
                .init();

            let path = resolve_config_path(config);
            let cfg = Config::load(&path)?;
            tracing::info!(path = %path.display(), device = %cfg.device.id, "loaded config");

            let (sensor_backends, command_backends, _) = build_backends(&cfg).await;
            if sensor_backends.is_empty() && command_backends.is_empty() {
                tracing::warn!("no backends enabled");
            }

            let agent = Agent::new(cfg, sensor_backends, command_backends);
            if decommission {
                agent.run_decommission().await
            } else {
                agent.run().await
            }
        }
    }
}
