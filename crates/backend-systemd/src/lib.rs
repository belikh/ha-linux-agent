//! Native systemd D-Bus backend for `ha-linux-agent`.
//!
//! Exposes overall manager state (`systemd_system_state`), failed unit count
//! with unit-name attributes (`systemd_failed_units`), optional per-unit
//! `binary_sensor` entities from `config.watch_units`, and a push-driven
//! `systemd_event` entity fed by D-Bus `JobRemoved` and `PropertiesChanged`
//! signals.

mod dbus;

use async_trait::async_trait;
use dbus::{SystemdManagerProxy, SystemdUnitProxy};
use ha_agent_core::config::SystemdBackendConfig;
use ha_agent_core::model::{SensorDescriptor, SensorState};
use ha_agent_core::{AgentEvent, EventSender, SensorBackend};
use serde_json::{json, Map, Value};
use std::collections::BTreeSet;
use tracing::{debug, warn};
use zbus::export::futures_util::StreamExt;
use zbus::Connection;

const SYSTEMD_EVENT_ID: &str = "systemd_event";
const FAILED_UNITS_ATTRS_KEY: &str = "systemd_failed_units_attrs";

pub struct SystemdBackend {
    config: SystemdBackendConfig,
    system_bus: Connection,
}

impl SystemdBackend {
    /// Returns `true` when `org.freedesktop.systemd1.Manager` is reachable on
    /// the system bus and answers a `SystemState` query.
    pub async fn detect() -> bool {
        let Ok(conn) = Connection::system().await else {
            return false;
        };
        let Ok(proxy) = SystemdManagerProxy::new(&conn).await else {
            return false;
        };
        proxy.system_state().await.is_ok()
    }

    /// Connects to the system bus and creates the systemd backend.
    pub async fn new(config: SystemdBackendConfig) -> anyhow::Result<Self> {
        let system_bus = Connection::system().await?;
        Ok(Self { config, system_bus })
    }

    async fn list_failed_units(&self, manager: &SystemdManagerProxy<'_>) -> anyhow::Result<Vec<String>> {
        let units = match manager.list_units_by_states(&["failed"]).await {
            Ok(units) => units,
            Err(e) => {
                debug!("systemd backend: ListUnitsByStates failed ({e}), falling back to ListUnits");
                manager
                    .list_units()
                    .await?
                    .into_iter()
                    .filter(|u| u.3 == "failed")
                    .collect()
            }
        };
        Ok(normalise_failed_units(units.into_iter().map(|u| u.0)))
    }

    async fn poll_unit_active(&self, manager: &SystemdManagerProxy<'_>, unit: &str) -> Option<bool> {
        let path = match manager.get_unit(unit).await {
            Ok(p) => p,
            Err(_) => match manager.load_unit(unit).await {
                Ok(p) => p,
                Err(e) => {
                    warn!("systemd backend: could not load unit '{unit}': {e}");
                    return None;
                }
            },
        };

        let unit_proxy = match SystemdUnitProxy::builder(&self.system_bus)
            .path(path)
            .ok()
        {
            Some(builder) => match builder.build().await {
                Ok(p) => p,
                Err(e) => {
                    warn!("systemd backend: unit proxy for '{unit}': {e}");
                    return None;
                }
            },
            None => return None,
        };

        match unit_proxy.active_state().await {
            Ok(state) => Some(is_unit_active(&state)),
            Err(e) => {
                warn!("systemd backend: ActiveState for '{unit}': {e}");
                None
            }
        }
    }
}

#[async_trait]
impl SensorBackend for SystemdBackend {
    fn id(&self) -> &str {
        "systemd"
    }

    fn sensors(&self) -> Vec<SensorDescriptor> {
        build_sensor_descriptors(&self.config)
    }

    async fn poll(&self) -> Vec<SensorState> {
        let mut out = Vec::new();
        let manager = match SystemdManagerProxy::new(&self.system_bus).await {
            Ok(m) => m,
            Err(e) => {
                warn!("systemd backend: Manager proxy: {e}");
                return out;
            }
        };

        match manager.system_state().await {
            Ok(state) => {
                out.push(SensorState::new("systemd_system_state", state));
            }
            Err(e) => warn!("systemd backend: SystemState failed: {e}"),
        }

        match self.list_failed_units(&manager).await {
            Ok(failed) => {
                out.push(SensorState::new("systemd_failed_units", failed.len()));
                out.push(SensorState::new(
                    FAILED_UNITS_ATTRS_KEY,
                    format_failed_units_attrs(&failed),
                ));
            }
            Err(e) => warn!("systemd backend: listing failed units failed: {e}"),
        }

        for unit in &self.config.watch_units {
            if let Some(active) = self.poll_unit_active(&manager, unit).await {
                out.push(SensorState::binary(unit_sensor_id(unit), active));
            }
        }

        out
    }

    async fn subscribe(&self, tx: EventSender) {
        let manager = match SystemdManagerProxy::new(&self.system_bus).await {
            Ok(m) => m,
            Err(e) => {
                warn!("systemd backend: subscribe Manager proxy: {e}");
                return;
            }
        };

        if let Err(e) = manager.subscribe().await {
            warn!("systemd backend: Manager.Subscribe() failed (signals may be quiet): {e}");
        }

        let mut last_state = manager.system_state().await.ok();

        let mut job_stream = match manager.receive_job_removed().await {
            Ok(s) => s,
            Err(e) => {
                warn!("systemd backend: could not subscribe to JobRemoved: {e}");
                return;
            }
        };

        let mut state_stream = manager.receive_system_state_changed().await;

        loop {
            tokio::select! {
                maybe_job = job_stream.next() => {
                    let Some(signal) = maybe_job else {
                        break;
                    };
                    let Ok(args) = signal.args() else {
                        continue;
                    };
                    if is_job_failure(&args.result) {
                        let mut attrs = Map::new();
                        attrs.insert("unit".into(), json!(args.unit));
                        attrs.insert("result".into(), json!(args.result));
                        let ev = AgentEvent::HaEvent {
                            id: SYSTEMD_EVENT_ID.to_string(),
                            event_type: "unit_failed".to_string(),
                            attributes: attrs,
                        };
                        if tx.send(ev).await.is_err() {
                            break;
                        }
                    }
                }
                maybe_prop = state_stream.next() => {
                    let Some(prop) = maybe_prop else {
                        break;
                    };
                    let Ok(next_state) = prop.get().await else {
                        continue;
                    };
                    let transition = classify_state_transition(last_state.as_deref(), &next_state);
                    let prev_state = last_state.replace(next_state.clone());

                    if tx
                        .send(AgentEvent::StateUpdate(vec![SensorState::new(
                            "systemd_system_state",
                            next_state.clone(),
                        )]))
                        .await
                        .is_err()
                    {
                        break;
                    }

                    if let Some(event_type) = transition {
                        let mut attrs = Map::new();
                        attrs.insert("state".into(), json!(next_state));
                        if let Some(prev) = prev_state {
                            attrs.insert("previous_state".into(), json!(prev));
                        }
                        let ev = AgentEvent::HaEvent {
                            id: SYSTEMD_EVENT_ID.to_string(),
                            event_type: event_type.to_string(),
                            attributes: attrs,
                        };
                        if tx.send(ev).await.is_err() {
                            break;
                        }
                    }
                }
            }
        }
    }
}

/// Builds the static sensor descriptors for a given `SystemdBackendConfig`.
pub fn build_sensor_descriptors(config: &SystemdBackendConfig) -> Vec<SensorDescriptor> {
    let mut sensors = vec![
        SensorDescriptor::sensor("systemd_system_state", "Systemd State")
            .with_entity_category("diagnostic")
            .with_icon("mdi:cog-outline"),
        SensorDescriptor::sensor("systemd_failed_units", "Failed Units")
            .with_state_class("measurement")
            .with_entity_category("diagnostic")
            .with_icon("mdi:alert-circle-outline")
            .with_json_attributes_key(FAILED_UNITS_ATTRS_KEY),
        SensorDescriptor::event(
            SYSTEMD_EVENT_ID,
            "Systemd Event",
            vec![
                "unit_failed".to_string(),
                "system_degraded".to_string(),
                "system_recovered".to_string(),
            ],
        )
        .with_icon("mdi:bell-alert-outline"),
    ];

    for unit in &config.watch_units {
        sensors.push(
            SensorDescriptor::binary_sensor(unit_sensor_id(unit), format!("Unit {unit}"))
                .with_device_class("running")
                .with_icon("mdi:application-cog-outline"),
        );
    }

    sensors
}

/// Sanitises a systemd unit name into a safe lowercase identifier fragment
/// suitable for Home Assistant entity IDs (`[a-z0-9_]`).
pub fn sanitise_unit_name(unit: &str) -> String {
    let mut out = String::with_capacity(unit.len());
    let mut last_was_underscore = false;

    for ch in unit.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            last_was_underscore = false;
        } else if !last_was_underscore {
            out.push('_');
            last_was_underscore = true;
        }
    }

    let trimmed = out.trim_matches('_');
    if trimmed.is_empty() {
        "unit".to_string()
    } else {
        trimmed.to_string()
    }
}

/// Full sensor entity ID for a watched systemd unit.
pub fn unit_sensor_id(unit: &str) -> String {
    format!("systemd_unit_{}", sanitise_unit_name(unit))
}

/// Returns `true` if a systemd unit `ActiveState` represents a running unit.
pub fn is_unit_active(active_state: &str) -> bool {
    active_state == "active"
}

/// Returns `true` if a systemd `JobRemoved` result represents a failure.
pub fn is_job_failure(result: &str) -> bool {
    matches!(result, "failed" | "timeout")
}

/// Classifies a systemd manager `SystemState` transition into a Home Assistant
/// `systemd_event` event type, if the transition is noteworthy.
pub fn classify_state_transition(prev: Option<&str>, next: &str) -> Option<&'static str> {
    match (prev, next) {
        (Some("degraded"), "degraded") => None,
        (_, "degraded") => Some("system_degraded"),
        (Some("degraded"), "running") => Some("system_recovered"),
        _ => None,
    }
}

/// Sorts and deduplicates failed unit names for deterministic attribute output.
pub fn normalise_failed_units<I>(units: I) -> Vec<String>
where
    I: IntoIterator<Item = String>,
{
    let set: BTreeSet<String> = units.into_iter().filter(|u| !u.is_empty()).collect();
    set.into_iter().collect()
}

/// Formats the `systemd_failed_units_attrs` JSON object.
pub fn format_failed_units_attrs(failed_units: &[String]) -> Value {
    json!({
        "failed_units": failed_units,
        "count": failed_units.len(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use ha_agent_core::Component;

    #[test]
    fn sanitises_unit_names_cleanly() {
        assert_eq!(sanitise_unit_name("sshd.service"), "sshd_service");
        assert_eq!(
            sanitise_unit_name("wg-quick@wg0.service"),
            "wg_quick_wg0_service"
        );
        assert_eq!(
            sanitise_unit_name("NixOS--Upgrade.timer"),
            "nixos_upgrade_timer"
        );
        assert_eq!(sanitise_unit_name("..."), "unit");
        assert_eq!(sanitise_unit_name(""), "unit");
        assert_eq!(
            unit_sensor_id("nginx.service"),
            "systemd_unit_nginx_service"
        );
    }

    #[test]
    fn classifies_unit_and_system_states() {
        assert!(is_unit_active("active"));
        assert!(!is_unit_active("activating"));
        assert!(!is_unit_active("inactive"));
        assert!(!is_unit_active("failed"));

        assert!(is_job_failure("failed"));
        assert!(is_job_failure("timeout"));
        assert!(!is_job_failure("done"));
        assert!(!is_job_failure("canceled"));

        assert_eq!(
            classify_state_transition(Some("running"), "degraded"),
            Some("system_degraded")
        );
        assert_eq!(
            classify_state_transition(None, "degraded"),
            Some("system_degraded")
        );
        assert_eq!(
            classify_state_transition(Some("degraded"), "degraded"),
            None
        );
        assert_eq!(
            classify_state_transition(Some("degraded"), "running"),
            Some("system_recovered")
        );
        assert_eq!(
            classify_state_transition(Some("starting"), "running"),
            None
        );
    }

    #[test]
    fn formats_failed_units_attributes_sorted_and_deduplicated() {
        let normalised = normalise_failed_units(vec![
            "b.service".to_string(),
            "a.service".to_string(),
            "b.service".to_string(),
            String::new(),
        ]);
        assert_eq!(normalised, vec!["a.service", "b.service"]);

        let attrs = format_failed_units_attrs(&normalised);
        assert_eq!(
            attrs,
            json!({
                "failed_units": ["a.service", "b.service"],
                "count": 2,
            })
        );

        let empty_attrs = format_failed_units_attrs(&[]);
        assert_eq!(
            empty_attrs,
            json!({
                "failed_units": [],
                "count": 0,
            })
        );
    }

    #[test]
    fn builds_expected_sensor_descriptors() {
        let cfg = SystemdBackendConfig {
            enable: true,
            watch_units: vec!["sshd.service".into(), "wg-quick@wg0.service".into()],
        };
        let descriptors = build_sensor_descriptors(&cfg);
        assert_eq!(descriptors.len(), 5);

        let state = descriptors
            .iter()
            .find(|d| d.id == "systemd_system_state")
            .unwrap();
        assert_eq!(state.component, Component::Sensor);
        assert_eq!(state.entity_category.as_deref(), Some("diagnostic"));

        let failed = descriptors
            .iter()
            .find(|d| d.id == "systemd_failed_units")
            .unwrap();
        assert_eq!(failed.state_class.as_deref(), Some("measurement"));
        assert_eq!(failed.entity_category.as_deref(), Some("diagnostic"));
        assert_eq!(
            failed.json_attributes_key.as_deref(),
            Some("systemd_failed_units_attrs")
        );

        let event = descriptors
            .iter()
            .find(|d| d.id == "systemd_event")
            .unwrap();
        assert_eq!(event.component, Component::Event);
        assert_eq!(
            event.event_types.as_deref(),
            Some(
                &[
                    "unit_failed".to_string(),
                    "system_degraded".to_string(),
                    "system_recovered".to_string()
                ][..]
            )
        );

        let sshd = descriptors
            .iter()
            .find(|d| d.id == "systemd_unit_sshd_service")
            .unwrap();
        assert_eq!(sshd.component, Component::BinarySensor);
        assert_eq!(sshd.device_class.as_deref(), Some("running"));
    }
}
