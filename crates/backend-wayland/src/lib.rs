pub mod gnome;
pub mod hyprland;
pub mod sway;

use async_trait::async_trait;
use gnome::GnomeClient;
use ha_agent_core::config::WaylandBackendConfig;
use ha_agent_core::model::{SensorDescriptor, SensorState};
use ha_agent_core::{EventSender, SensorBackend};
use hyprland::HyprlandClient;
use sway::SwayClient;

#[derive(Debug, Clone)]
enum Compositor {
    Hyprland(HyprlandClient),
    Sway(SwayClient),
    Gnome(GnomeClient),
    None,
}

/// Auto-detecting Wayland compositor backend for Hyprland, Sway, and GNOME.
/// Deliberately does not probe niri or KDE (those have dedicated backends).
pub struct WaylandBackend {
    _config: WaylandBackendConfig,
    compositor: Compositor,
}

impl WaylandBackend {
    /// Quick synchronous hint: true if Hyprland, Sway, or a GNOME session
    /// appears to be running.
    pub fn detect() -> bool {
        if std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE")
            .is_some_and(|v| !v.is_empty())
        {
            return true;
        }
        if std::env::var_os("SWAYSOCK").is_some_and(|v| !v.is_empty()) {
            return true;
        }
        std::env::var("XDG_CURRENT_DESKTOP")
            .map(|d| d.to_ascii_uppercase().contains("GNOME"))
            .unwrap_or(false)
    }

    pub async fn new(config: WaylandBackendConfig) -> Self {
        let compositor = if !config.enable {
            Compositor::None
        } else if let Some(hypr) = HyprlandClient::detect() {
            Compositor::Hyprland(hypr)
        } else if let Some(sway) = SwayClient::detect() {
            Compositor::Sway(sway)
        } else if let Some(gnome) = GnomeClient::detect().await {
            Compositor::Gnome(gnome)
        } else {
            Compositor::None
        };

        Self {
            _config: config,
            compositor,
        }
    }

    /// Returns `true` if a supported Wayland compositor was detected.
    pub fn is_available(&self) -> bool {
        !matches!(self.compositor, Compositor::None)
    }
}

#[async_trait]
impl SensorBackend for WaylandBackend {
    fn id(&self) -> &str {
        "wayland"
    }

    fn sensors(&self) -> Vec<SensorDescriptor> {
        match &self.compositor {
            Compositor::Hyprland(_) => vec![
                SensorDescriptor::sensor("hyprland_window_title", "Active Window Title")
                    .with_entity_category("diagnostic")
                    .with_icon("mdi:window-maximize"),
                SensorDescriptor::sensor("hyprland_window_class", "Active Window Class")
                    .with_entity_category("diagnostic")
                    .with_icon("mdi:application"),
                SensorDescriptor::sensor("hyprland_workspace", "Active Workspace")
                    .with_entity_category("diagnostic")
                    .with_icon("mdi:view-grid"),
            ],
            Compositor::Sway(_) => vec![
                SensorDescriptor::sensor("sway_window_title", "Active Window Title")
                    .with_entity_category("diagnostic")
                    .with_icon("mdi:window-maximize"),
                SensorDescriptor::sensor("sway_window_app_id", "Active Window App")
                    .with_entity_category("diagnostic")
                    .with_icon("mdi:application"),
                SensorDescriptor::sensor("sway_workspace", "Active Workspace")
                    .with_entity_category("diagnostic")
                    .with_icon("mdi:view-grid"),
            ],
            Compositor::Gnome(g) => {
                let mut sensors = Vec::new();
                if g.has_screensaver {
                    sensors.push(
                        SensorDescriptor::binary_sensor(
                            "gnome_screensaver_active",
                            "GNOME Screensaver Active",
                        )
                        .with_entity_category("diagnostic")
                        .with_icon("mdi:lock"),
                    );
                }
                if g.has_idle_monitor {
                    sensors.push(
                        SensorDescriptor::sensor("gnome_idle_seconds", "GNOME Idle Time")
                            .with_unit("s")
                            .with_state_class("measurement")
                            .with_suggested_display_precision(0)
                            .with_entity_category("diagnostic")
                            .with_icon("mdi:timer-sand"),
                    );
                }
                sensors
            }
            Compositor::None => Vec::new(),
        }
    }

    async fn poll(&self) -> Vec<SensorState> {
        match &self.compositor {
            Compositor::Hyprland(h) => h.poll().await,
            Compositor::Sway(s) => s.poll().await,
            Compositor::Gnome(g) => g.poll().await,
            Compositor::None => Vec::new(),
        }
    }

    async fn subscribe(&self, tx: EventSender) {
        if let Compositor::Hyprland(h) = &self.compositor {
            h.subscribe(tx).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn disabled_config_exposes_no_sensors() {
        let backend = WaylandBackend::new(WaylandBackendConfig { enable: false }).await;
        assert!(!backend.is_available());
        assert!(backend.sensors().is_empty());
        assert!(backend.poll().await.is_empty());
    }
}
