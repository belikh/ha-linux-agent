mod dbus;

use async_trait::async_trait;
use dbus::ActivitiesProxy;
use ha_agent_core::model::{SensorDescriptor, SensorState};
use ha_agent_core::SensorBackend;
use tracing::warn;
use zbus::Connection;

/// KDE Plasma sensors, currently the active Activity via
/// kactivitymanagerd's `org.kde.ActivityManager` session-bus API.
pub struct KdeBackend {
    session_bus: Connection,
}

fn is_kde_desktop_env(xdg_current_desktop: Option<&str>) -> bool {
    xdg_current_desktop
        .map(|v| v.to_ascii_uppercase().contains("KDE"))
        .unwrap_or(false)
}

fn kde_sensor_descriptors() -> Vec<SensorDescriptor> {
    vec![SensorDescriptor::sensor("kde_activity", "Active Activity").with_icon("mdi:widgets")]
}

fn resolve_activity_name(id: &str, name: Option<String>) -> String {
    match name {
        Some(n) if !n.trim().is_empty() => n,
        _ => id.to_string(),
    }
}

impl KdeBackend {
    /// Available only inside a running Plasma session with kactivitymanagerd
    /// registered on the session bus.
    pub async fn detect() -> bool {
        let env = std::env::var("XDG_CURRENT_DESKTOP").ok();
        if !is_kde_desktop_env(env.as_deref()) {
            return false;
        }
        match Connection::session().await {
            Ok(conn) => ActivitiesProxy::new(&conn).await.is_ok(),
            Err(_) => false,
        }
    }

    pub async fn new() -> anyhow::Result<Self> {
        let session_bus = Connection::session().await?;
        Ok(Self { session_bus })
    }
}

#[async_trait]
impl SensorBackend for KdeBackend {
    fn id(&self) -> &str {
        "kde"
    }

    fn sensors(&self) -> Vec<SensorDescriptor> {
        kde_sensor_descriptors()
    }

    async fn poll(&self) -> Vec<SensorState> {
        let mut out = Vec::new();
        match ActivitiesProxy::new(&self.session_bus).await {
            Ok(proxy) => match proxy.current_activity().await {
                Ok(id) => {
                    let name = resolve_activity_name(&id, proxy.activity_name(&id).await.ok());
                    out.push(SensorState::new("kde_activity", name));
                }
                Err(e) => warn!("kde backend: CurrentActivity failed: {e}"),
            },
            Err(e) => warn!("kde backend: ActivityManager proxy: {e}"),
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ha_agent_core::model::Component;

    #[test]
    fn detects_kde_in_xdg_current_desktop_case_insensitively() {
        assert!(is_kde_desktop_env(Some("KDE")));
        assert!(is_kde_desktop_env(Some("plasma:kde")));
        assert!(!is_kde_desktop_env(Some("GNOME")));
        assert!(!is_kde_desktop_env(Some("")));
        assert!(!is_kde_desktop_env(None));
    }

    #[test]
    fn sensor_descriptors_expose_kde_activity() {
        let sensors = kde_sensor_descriptors();
        assert_eq!(sensors.len(), 1);
        assert_eq!(sensors[0].id, "kde_activity");
        assert_eq!(sensors[0].name, "Active Activity");
        assert_eq!(sensors[0].component, Component::Sensor);
        assert_eq!(sensors[0].icon.as_deref(), Some("mdi:widgets"));
    }

    #[test]
    fn resolve_activity_name_falls_back_to_id_when_missing_or_blank() {
        assert_eq!(
            resolve_activity_name("uuid-1", Some("Work".into())),
            "Work"
        );
        assert_eq!(resolve_activity_name("uuid-1", Some("   ".into())), "uuid-1");
        assert_eq!(resolve_activity_name("uuid-1", None), "uuid-1");
    }
}
