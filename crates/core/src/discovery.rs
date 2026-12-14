use crate::model::{CommandDescriptor, Component, DeviceInfo, Origin, SensorDescriptor};
use serde_json::json;
use tracing::warn;

/// Topic the agent publishes its merged sensor-state JSON to. One topic per
/// device, individual entities pulled out via `value_template`.
pub fn state_topic(device_id: &str) -> String {
    format!("ha-linux-agent/{device_id}/state")
}

/// LWT / availability topic: "online" while connected, "offline" if the
/// agent dies without a clean disconnect.
pub fn availability_topic(device_id: &str) -> String {
    format!("ha-linux-agent/{device_id}/availability")
}

/// The modern `availability` list-form entry for this device's single LWT
/// topic. A list (rather than the legacy singular `availability_topic`)
/// unblocks future per-entity availability sources without a payload shape
/// change.
fn availability(device_id: &str) -> serde_json::Value {
    json!({
        "topic": availability_topic(device_id),
        "payload_available": "online",
        "payload_not_available": "offline",
    })
}

/// Topic HA publishes to in order to invoke a command entity.
pub fn command_topic(device_id: &str, command_id: &str) -> String {
    format!(
        "ha-linux-agent/{}/cmd/{}",
        sanitize_object_id(device_id),
        sanitize_object_id(command_id)
    )
}

/// Dedicated non-retained topic for a `Component::Event` entity.
pub fn event_topic(device_id: &str, id: &str) -> String {
    format!(
        "ha-linux-agent/{}/event/{}",
        sanitize_object_id(device_id),
        sanitize_object_id(id)
    )
}

/// Dedicated retained JSON topic for a `Component::Update` entity.
pub fn update_topic(device_id: &str, id: &str) -> String {
    format!(
        "ha-linux-agent/{}/update/{}",
        sanitize_object_id(device_id),
        sanitize_object_id(id)
    )
}

/// Maps any character outside HA's discovery `object_id`/`node_id` class
/// (`[a-zA-Z0-9_-]`) to `_`, then trims stray leading/trailing underscores.
/// Only for topic segments — internal routing keys and `value_json` lookups
/// keep using the raw id.
pub fn sanitize_object_id(s: &str) -> String {
    let mapped: String = s
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let trimmed = mapped.trim_matches('_');
    if trimmed.is_empty() {
        "_".to_string()
    } else {
        trimmed.to_string()
    }
}

/// `homeassistant/<component>/<device_id>_<entity_id>/config` — the legacy
/// single-entity discovery topic shape. No longer published to as a real
/// entity config (see `device_discovery`); only used to compute the *old*
/// topic an upgrading install needs migrated away from.
pub(crate) fn discovery_config_topic(
    prefix: &str,
    component: &str,
    device_id: &str,
    entity_id: &str,
) -> String {
    format!(
        "{prefix}/{component}/{}_{}/config",
        sanitize_object_id(device_id),
        sanitize_object_id(entity_id)
    )
}

/// `<discovery_prefix>/device/<device_id>/config` — HA's recommended
/// single-payload-per-device discovery topic.
pub fn device_discovery_topic(prefix: &str, device_id: &str) -> String {
    format!("{prefix}/device/{}/config", sanitize_object_id(device_id))
}

/// Every retained MQTT topic this agent owns, in decommission order: state,
/// update topics, and availability FIRST, device discovery config LAST —
/// mirroring Homie's state-first removal ordering so a half-commissioned
/// device never shows live state. Zero-length retained payloads on these
/// topics are HA's official entity-removal semantic.
pub fn owned_topics(
    prefix: &str,
    device_id: &str,
    sensors: &[SensorDescriptor],
    _commands: &[CommandDescriptor],
) -> Vec<String> {
    let mut topics = vec![state_topic(device_id), availability_topic(device_id)];
    for d in sensors {
        if d.component == Component::Update {
            topics.push(update_topic(device_id, &d.id));
        }
    }
    topics.push(device_discovery_topic(prefix, device_id));
    topics
}

fn unique_id(device_id: &str, entity_id: &str) -> String {
    format!("{device_id}_{entity_id}")
}

/// The Jinja expression an entity uses to pull its own field out of the
/// shared state blob.
///
/// `value_json.get('x')` rather than `value_json['x']`, because the two
/// behave completely differently when the key is missing — bracket indexing
/// raises on a missing key and freezes the entity at its last value while
/// spamming HA template warnings, whereas `.get()` returns Jinja `None`,
/// which HA maps cleanly to `unknown`.
fn value_template(key: &str) -> String {
    format!("{{{{ value_json.get('{key}') }}}}")
}

/// Jinja expression for `json_attributes_template` pulling an object out of
/// the shared state blob.
fn json_attributes_template(key: &str) -> String {
    format!("{{{{ value_json.get('{key}') | tojson }}}}")
}

/// Strips a leading, case-insensitive `"<device name> "` from an entity
/// name. Under device-based discovery HA composes an entity's friendly name
/// as `"<device name> <entity name>"` itself, so a backend that also bakes
/// the hostname into the name would otherwise produce `"host host Screen"`.
fn strip_device_name_prefix(device_name: &str, name: &str) -> String {
    if device_name.is_empty() {
        return name.to_string();
    }
    let prefix = format!("{device_name} ");
    match name.get(..prefix.len()) {
        Some(head) if head.eq_ignore_ascii_case(&prefix) && name.len() > prefix.len() => {
            name[prefix.len()..].to_string()
        }
        _ => name.to_string(),
    }
}

/// A component this codebase published under device discovery in the past
/// and no longer declares. Omitting a component from `components` does not
/// delete its HA registry entry; the documented removal is a platform-only
/// stub (`{"p": "<platform>"}`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetiredComponent {
    pub platform: String,
    pub object_id: String,
}

impl RetiredComponent {
    pub fn new(platform: impl Into<String>, object_id: impl Into<String>) -> Self {
        Self {
            platform: platform.into(),
            object_id: sanitize_object_id(&object_id.into()),
        }
    }
}

/// One retained payload per device, per HA's recommended "device discovery"
/// (`components`) shape: `device`, `origin`, and the shared
/// `state_topic`/`availability` are sent once, instead of once per entity.
#[allow(clippy::too_many_arguments)]
pub fn device_discovery(
    prefix: &str,
    device: &DeviceInfo,
    origin: &Origin,
    device_id: &str,
    expire_after: u64,
    sensor_descriptors: &[SensorDescriptor],
    command_descriptors: &[CommandDescriptor],
    retired: &[RetiredComponent],
) -> (String, serde_json::Value) {
    let mut components = serde_json::Map::new();

    for d in sensor_descriptors {
        let object_id = sanitize_object_id(&d.id);
        let mut entry = json!({
            "platform": d.component.discovery_key(),
            "name": strip_device_name_prefix(&device.name, &d.name),
            "unique_id": unique_id(device_id, &d.id),
        });
        let obj = entry.as_object_mut().unwrap();

        match d.component {
            Component::Event => {
                obj.insert("state_topic".into(), json!(event_topic(device_id, &d.id)));
                if let Some(event_types) = &d.event_types {
                    obj.insert("event_types".into(), json!(event_types));
                }
            }
            Component::Update => {
                obj.insert("state_topic".into(), json!(update_topic(device_id, &d.id)));
            }
            _ => {
                obj.insert("value_template".into(), json!(value_template(&d.id)));
                if d.expires {
                    obj.insert("expire_after".into(), json!(expire_after));
                }
            }
        }

        if let Some(unit) = &d.unit {
            obj.insert("unit_of_measurement".into(), json!(unit));
        }
        if let Some(class) = &d.device_class {
            obj.insert("device_class".into(), json!(class));
        }
        if let Some(state_class) = &d.state_class {
            obj.insert("state_class".into(), json!(state_class));
        }
        if let Some(icon) = &d.icon {
            obj.insert("icon".into(), json!(icon));
        }
        if let Some(category) = &d.entity_category {
            obj.insert("entity_category".into(), json!(category));
        }
        if let Some(precision) = d.suggested_display_precision {
            obj.insert("suggested_display_precision".into(), json!(precision));
        }
        if let Some(force_update) = d.force_update {
            obj.insert("force_update".into(), json!(force_update));
        }
        if let Some(enabled) = d.enabled_by_default {
            obj.insert("enabled_by_default".into(), json!(enabled));
        }
        if let Some(attr_key) = &d.json_attributes_key {
            obj.insert("json_attributes_topic".into(), json!(state_topic(device_id)));
            obj.insert(
                "json_attributes_template".into(),
                json!(json_attributes_template(attr_key)),
            );
        }
        insert_component(&mut components, object_id, entry);
    }

    for d in command_descriptors {
        if !d.discoverable {
            continue;
        }

        let object_id = sanitize_object_id(&d.id);
        let mut entry = json!({
            "platform": d.component.discovery_key(),
            "name": strip_device_name_prefix(&device.name, &d.name),
            "unique_id": unique_id(device_id, &d.id),
            "command_topic": command_topic(device_id, &d.id),
        });
        let obj = entry.as_object_mut().unwrap();
        if let Some(icon) = &d.icon {
            obj.insert("icon".into(), json!(icon));
        }
        if let Some(category) = &d.entity_category {
            obj.insert("entity_category".into(), json!(category));
        }
        if let Some(enabled) = d.enabled_by_default {
            obj.insert("enabled_by_default".into(), json!(enabled));
        }
        if let Some(attr_key) = &d.json_attributes_key {
            obj.insert("json_attributes_topic".into(), json!(state_topic(device_id)));
            obj.insert(
                "json_attributes_template".into(),
                json!(json_attributes_template(attr_key)),
            );
        }
        if d.component == Component::Number {
            if let Some(unit) = &d.unit {
                obj.insert("unit_of_measurement".into(), json!(unit));
            }
        }
        if matches!(
            d.component,
            Component::Switch
                | Component::Number
                | Component::Select
                | Component::Lock
                | Component::Text
        ) {
            let state_key = d.state_key.clone().unwrap_or_else(|| d.id.clone());
            obj.insert("value_template".into(), json!(value_template(&state_key)));
        }
        if d.component == Component::Lock {
            obj.insert("state_locked".into(), json!("ON"));
            obj.insert("state_unlocked".into(), json!("OFF"));
            obj.insert("payload_lock".into(), json!("LOCK"));
            obj.insert("payload_unlock".into(), json!("UNLOCK"));
        }
        if d.component == Component::Light {
            let state_key = d
                .state_key
                .clone()
                .unwrap_or_else(|| format!("{}_active", d.id));
            obj.insert("state_topic".into(), json!(state_topic(device_id)));
            obj.insert(
                "state_value_template".into(),
                json!(value_template(&state_key)),
            );
            obj.insert(
                "brightness_command_topic".into(),
                json!(command_topic(device_id, &format!("{}_brightness", d.id))),
            );
            obj.insert(
                "brightness_state_topic".into(),
                json!(state_topic(device_id)),
            );
            obj.insert(
                "brightness_value_template".into(),
                json!(value_template(&format!("{}_brightness", d.id))),
            );
            obj.insert("brightness_scale".into(), json!(255));
        }
        if let Some(min) = d.min {
            obj.insert("min".into(), json!(min));
        }
        if let Some(max) = d.max {
            obj.insert("max".into(), json!(max));
        }
        if let Some(step) = d.step {
            obj.insert("step".into(), json!(step));
        }
        if let Some(options) = &d.options {
            obj.insert("options".into(), json!(options));
        }
        insert_component(&mut components, object_id, entry);
    }

    // Removal stubs last, and only for object_ids no live component claims.
    for r in retired {
        if components.contains_key(&r.object_id) {
            warn!(
                "device_discovery: retired component {:?} shares its object_id with a live component — \
                 skipping the removal stub; delete the stale entity from HA's registry by hand",
                r.object_id
            );
            continue;
        }
        components.insert(r.object_id.clone(), json!({ "p": r.platform }));
    }

    let payload = json!({
        "device": device,
        "origin": origin,
        "state_topic": state_topic(device_id),
        "availability": [availability(device_id)],
        "components": components,
    });
    (device_discovery_topic(prefix, device_id), payload)
}

fn insert_component(
    components: &mut serde_json::Map<String, serde_json::Value>,
    object_id: String,
    entry: serde_json::Value,
) {
    if components.contains_key(&object_id) {
        warn!(
            "device_discovery: object_id {object_id:?} collides with an existing component — the earlier entity is overwritten"
        );
    }
    components.insert(object_id, entry);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{DeviceInfo, SensorDescriptor, SensorState};

    fn test_device() -> DeviceInfo {
        DeviceInfo {
            identifiers: vec!["jupiter".to_string()],
            name: "jupiter".to_string(),
            model: "ha-linux-agent".to_string(),
            manufacturer: "ha-linux-agent".to_string(),
            sw_version: "0.1.0".to_string(),
            configuration_url: None,
            hw_version: None,
            connections: None,
        }
    }

    fn one_sensor(d: SensorDescriptor) -> serde_json::Value {
        let (_topic, payload) = device_discovery(
            "homeassistant",
            &test_device(),
            &Origin::agent(),
            "jupiter",
            90,
            &[d],
            &[],
            &[],
        );
        payload
    }

    fn one_command(d: CommandDescriptor) -> serde_json::Value {
        let (_topic, payload) = device_discovery(
            "homeassistant",
            &test_device(),
            &Origin::agent(),
            "jupiter",
            90,
            &[],
            &[d],
            &[],
        );
        payload
    }

    #[test]
    fn load_1m_is_numeric_with_state_class() {
        let descriptor = SensorDescriptor::sensor("load_1m", "Load Average (1m)")
            .with_unit("")
            .with_state_class("measurement")
            .with_icon("mdi:gauge");

        let payload = one_sensor(descriptor);
        assert_eq!(payload["components"]["load_1m"]["state_class"], "measurement");
        assert!(payload["components"]["load_1m"]
            .get("unit_of_measurement")
            .is_none());

        let state = SensorState::new("load_1m", 1.5_f64);
        assert_eq!(serde_json::to_string(&state.value).unwrap(), "1.5");
        assert!(state.value.is_number());
    }

    #[test]
    fn device_discovery_includes_origin_and_availability_list() {
        let payload = one_sensor(SensorDescriptor::sensor("cpu_usage", "CPU Usage"));
        assert_eq!(payload["origin"]["name"], "ha-linux-agent");
        assert_eq!(payload["origin"]["sw_version"], env!("CARGO_PKG_VERSION"));
        assert!(payload.get("availability_topic").is_none());
        let avail = payload["availability"].as_array().unwrap();
        assert_eq!(avail.len(), 1);
        assert_eq!(avail[0]["topic"], "ha-linux-agent/jupiter/availability");
    }

    #[test]
    fn templates_never_use_bracket_indexing() {
        let sensors = vec![SensorDescriptor::sensor("cpu_usage", "CPU Usage")];
        let commands = vec![
            CommandDescriptor::switch("sw", "Switch"),
            CommandDescriptor::number("num", "Number", 0.0, 100.0),
            CommandDescriptor::select("sel", "Select", vec!["a".into()]),
            CommandDescriptor::lock("lock", "Lock").with_state_key("locked"),
            CommandDescriptor::light("screen", "Screen"),
            CommandDescriptor::text("clip", "Clipboard"),
        ];
        let (_topic, payload) = device_discovery(
            "homeassistant",
            &test_device(),
            &Origin::agent(),
            "jupiter",
            90,
            &sensors,
            &commands,
            &[],
        );
        let rendered = serde_json::to_string(&payload).unwrap();
        assert!(!rendered.contains("value_json["));
        assert!(rendered.contains("value_json.get("));
    }

    #[test]
    fn event_and_update_components_use_dedicated_topics_without_expiry() {
        let ev = SensorDescriptor::event(
            "power_event",
            "Power Event",
            vec!["suspend".into(), "resume".into()],
        )
        .with_icon("mdi:power");
        let upd = SensorDescriptor::update("system_updates", "System Updates");
        let (_topic, payload) = device_discovery(
            "homeassistant",
            &test_device(),
            &Origin::agent(),
            "jupiter",
            90,
            &[ev, upd],
            &[],
            &[],
        );

        let ev_entry = &payload["components"]["power_event"];
        assert_eq!(ev_entry["platform"], "event");
        assert_eq!(
            ev_entry["state_topic"],
            "ha-linux-agent/jupiter/event/power_event"
        );
        assert_eq!(ev_entry["event_types"], json!(["suspend", "resume"]));
        assert!(ev_entry.get("value_template").is_none());
        assert!(ev_entry.get("expire_after").is_none());

        let upd_entry = &payload["components"]["system_updates"];
        assert_eq!(upd_entry["platform"], "update");
        assert_eq!(
            upd_entry["state_topic"],
            "ha-linux-agent/jupiter/update/system_updates"
        );
        assert!(upd_entry.get("value_template").is_none());
        assert!(upd_entry.get("expire_after").is_none());
    }

    #[test]
    fn text_notify_enabled_by_default_and_json_attributes_round_trip() {
        let s = SensorDescriptor::sensor("gpu_temp", "GPU Temp")
            .with_enabled_by_default(false)
            .with_json_attributes_key("gpu_attrs");
        let payload = one_sensor(s);
        let entry = &payload["components"]["gpu_temp"];
        assert_eq!(entry["enabled_by_default"], false);
        assert_eq!(
            entry["json_attributes_topic"],
            "ha-linux-agent/jupiter/state"
        );
        assert_eq!(
            entry["json_attributes_template"],
            "{{ value_json.get('gpu_attrs') | tojson }}"
        );

        let text_payload = one_command(CommandDescriptor::text("clip", "Clipboard"));
        let text_entry = &text_payload["components"]["clip"];
        assert_eq!(text_entry["platform"], "text");
        assert_eq!(text_entry["value_template"], "{{ value_json.get('clip') }}");

        let notify_payload = one_command(CommandDescriptor::notify("notify", "Notify"));
        let notify_entry = &notify_payload["components"]["notify"];
        assert_eq!(notify_entry["platform"], "notify");
        assert!(notify_entry.get("value_template").is_none());
    }

    #[test]
    fn retired_component_and_prefix_stripping_behave_safely() {
        let (_topic, payload) = device_discovery(
            "homeassistant",
            &test_device(),
            &Origin::agent(),
            "jupiter",
            90,
            &[],
            &[CommandDescriptor::light("screen", "Jupiter Screen")],
            &[
                RetiredComponent::new("sensor", "uptime_seconds"),
                RetiredComponent::new("switch", "screen"),
            ],
        );
        assert_eq!(payload["components"]["screen"]["name"], "Screen");
        assert_eq!(payload["components"]["screen"]["platform"], "light");
        assert_eq!(payload["components"]["uptime_seconds"], json!({ "p": "sensor" }));

        assert_eq!(strip_device_name_prefix("ab", "aé Screen"), "aé Screen");
        assert_eq!(strip_device_name_prefix("é", "é Screen"), "Screen");
        assert_eq!(strip_device_name_prefix("jupiter", "jupiter"), "jupiter");
    }

    #[test]
    fn owned_topics_places_state_and_availability_before_device_config() {
        let sensors = vec![
            SensorDescriptor::sensor("cpu", "CPU"),
            SensorDescriptor::update("sys_upd", "Updates"),
        ];
        let topics = owned_topics("homeassistant", "jupiter", &sensors, &[]);
        assert_eq!(
            topics,
            vec![
                "ha-linux-agent/jupiter/state",
                "ha-linux-agent/jupiter/availability",
                "ha-linux-agent/jupiter/update/sys_upd",
                "homeassistant/device/jupiter/config",
            ]
        );
    }
}
