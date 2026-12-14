use ha_agent_core::model::SensorState;
use zbus::fdo::DBusProxy;
use zbus::names::BusName;
use zbus::proxy;
use zbus::Connection;

const GNOME_SCREENSAVER_BUS: &str = "org.gnome.ScreenSaver";
const GNOME_IDLE_MONITOR_BUS: &str = "org.gnome.Mutter.IdleMonitor";

#[proxy(
    interface = "org.gnome.ScreenSaver",
    default_service = "org.gnome.ScreenSaver",
    default_path = "/org/gnome/ScreenSaver"
)]
trait GnomeScreenSaver {
    fn get_active(&self) -> zbus::Result<bool>;
}

#[proxy(
    interface = "org.gnome.Mutter.IdleMonitor",
    default_service = "org.gnome.Mutter.IdleMonitor",
    default_path = "/org/gnome/Mutter/IdleMonitor/Core"
)]
trait GnomeIdleMonitor {
    fn get_idletime(&self) -> zbus::Result<u64>;
}

#[derive(Debug, Clone)]
pub struct GnomeClient {
    session_bus: Connection,
    pub has_screensaver: bool,
    pub has_idle_monitor: bool,
}

impl GnomeClient {
    pub async fn detect() -> Option<Self> {
        let bus = Connection::session().await.ok()?;
        let dbus = DBusProxy::new(&bus).await.ok()?;

        let has_screensaver = match BusName::try_from(GNOME_SCREENSAVER_BUS) {
            Ok(n) => dbus.name_has_owner(n).await.unwrap_or(false),
            Err(_) => false,
        };
        let has_idle_monitor = match BusName::try_from(GNOME_IDLE_MONITOR_BUS) {
            Ok(n) => dbus.name_has_owner(n).await.unwrap_or(false),
            Err(_) => false,
        };

        if !has_screensaver && !has_idle_monitor {
            return None;
        }
        Some(Self {
            session_bus: bus,
            has_screensaver,
            has_idle_monitor,
        })
    }

    pub async fn poll(&self) -> Vec<SensorState> {
        let mut out = Vec::new();
        if self.has_screensaver {
            if let Ok(proxy) = GnomeScreenSaverProxy::new(&self.session_bus).await {
                if let Ok(active) = proxy.get_active().await {
                    out.push(SensorState::binary("gnome_screensaver_active", active));
                }
            }
        }
        if self.has_idle_monitor {
            if let Ok(proxy) = GnomeIdleMonitorProxy::new(&self.session_bus).await {
                if let Ok(ms) = proxy.get_idletime().await {
                    out.push(SensorState::new("gnome_idle_seconds", ms / 1000));
                }
            }
        }
        out
    }
}
