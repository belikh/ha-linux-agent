use serde::Serialize;

/// Attribution for discovery payloads, per HA's "adding information about
/// the origin of a discovery message" convention. Built once from the
/// crate's own version and threaded into every discovery payload.
#[derive(Debug, Clone, Serialize)]
pub struct Origin {
    pub name: String,
    pub sw_version: String,
    pub support_url: String,
}

impl Origin {
    pub fn agent() -> Self {
        Self {
            name: "ha-linux-agent".to_string(),
            sw_version: env!("CARGO_PKG_VERSION").to_string(),
            support_url: "https://github.com/belikh/ha-linux-agent".to_string(),
        }
    }
}

/// HA MQTT discovery component kind. Only the kinds backends actually use —
/// extend as new backend needs arise.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Component {
    Sensor,
    BinarySensor,
    Button,
    Switch,
    Number,
    Select,
    Lock,
    Light,
    /// HA's native MQTT notify entity (HA 2024.5+): one-way message
    /// delivery over a command topic — the first-class replacement for the
    /// old payload-hack notify button.
    Notify,
    /// HA's native MQTT event entity: stateless one-shot events published to a
    /// dedicated non-retained topic.
    Event,
    /// HA's native MQTT update entity: software/firmware update state
    /// published as retained JSON to a dedicated update topic.
    Update,
    /// HA's native MQTT text entity: self-reporting editable text value.
    Text,
}

impl Component {
    pub fn discovery_key(&self) -> &'static str {
        match self {
            Component::Sensor => "sensor",
            Component::BinarySensor => "binary_sensor",
            Component::Button => "button",
            Component::Lock => "lock",
            Component::Switch => "switch",
            Component::Number => "number",
            Component::Select => "select",
            Component::Light => "light",
            Component::Notify => "notify",
            Component::Event => "event",
            Component::Update => "update",
            Component::Text => "text",
        }
    }
}

/// Static metadata for one entity a `SensorBackend` exposes. Published once
/// (per connect) as an HA MQTT discovery config.
#[derive(Debug, Clone)]
pub struct SensorDescriptor {
    /// Unique within the device, e.g. "cpu_usage". Used to build topics and
    /// the `value_json.get('<id>')` template HA uses to pull this field out
    /// of the shared state payload.
    pub id: String,
    pub name: String,
    pub component: Component,
    pub device_class: Option<String>,
    pub state_class: Option<String>,
    pub unit: Option<String>,
    pub icon: Option<String>,
    pub entity_category: Option<String>,
    pub suggested_display_precision: Option<u8>,
    pub force_update: Option<bool>,
    /// Whether this sensor gets an `expire_after` in its discovery config.
    /// True for normal polled sensors; false for static sensors (`last_boot`)
    /// and dedicated-topic components (`Component::Event`, `Component::Update`).
    pub expires: bool,
    /// Valid `event_types` for `Component::Event` entities.
    pub event_types: Option<Vec<String>>,
    /// Whether HA enables this entity by default on discovery.
    pub enabled_by_default: Option<bool>,
    /// Key inside the shared state JSON blob carrying a JSON object of extra
    /// attributes for this entity (`json_attributes_topic` +
    /// `json_attributes_template`).
    pub json_attributes_key: Option<String>,
}

impl SensorDescriptor {
    pub fn sensor(id: impl Into<String>, name: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            component: Component::Sensor,
            device_class: None,
            state_class: None,
            unit: None,
            icon: None,
            entity_category: None,
            suggested_display_precision: None,
            force_update: None,
            expires: true,
            event_types: None,
            enabled_by_default: None,
            json_attributes_key: None,
        }
    }

    pub fn binary_sensor(id: impl Into<String>, name: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            component: Component::BinarySensor,
            device_class: None,
            state_class: None,
            unit: None,
            icon: None,
            entity_category: None,
            suggested_display_precision: None,
            force_update: None,
            expires: true,
            event_types: None,
            enabled_by_default: None,
            json_attributes_key: None,
        }
    }

    /// An HA MQTT `event` entity. Uses its own dedicated non-retained topic
    /// (`ha-linux-agent/<device>/event/<id>`) and never sets `expire_after`.
    pub fn event(
        id: impl Into<String>,
        name: impl Into<String>,
        event_types: Vec<String>,
    ) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            component: Component::Event,
            device_class: None,
            state_class: None,
            unit: None,
            icon: None,
            entity_category: None,
            suggested_display_precision: None,
            force_update: None,
            expires: false,
            event_types: Some(event_types),
            enabled_by_default: None,
            json_attributes_key: None,
        }
    }

    /// An HA MQTT `update` entity. Uses its own dedicated retained JSON topic
    /// (`ha-linux-agent/<device>/update/<id>`) and never sets `expire_after`.
    pub fn update(id: impl Into<String>, name: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            component: Component::Update,
            device_class: None,
            state_class: None,
            unit: None,
            icon: None,
            entity_category: None,
            suggested_display_precision: None,
            force_update: None,
            expires: false,
            event_types: None,
            enabled_by_default: None,
            json_attributes_key: None,
        }
    }

    /// Sets `unit_of_measurement`, normalising the empty string to "no unit"
    /// rather than passing it through. `Some("")` is NOT `None`: it makes
    /// HA receive a real, empty `unit_of_measurement`, which renders as a
    /// stray gap after the value and marks the entity as having a unit for
    /// statistics purposes.
    pub fn with_unit(mut self, unit: impl Into<String>) -> Self {
        let unit = unit.into();
        self.unit = (!unit.is_empty()).then_some(unit);
        self
    }

    /// Opts this sensor out of `expire_after` — see the `expires` field.
    pub fn without_expiry(mut self) -> Self {
        self.expires = false;
        self
    }

    pub fn with_device_class(mut self, class: impl Into<String>) -> Self {
        self.device_class = Some(class.into());
        self
    }

    pub fn with_state_class(mut self, class: impl Into<String>) -> Self {
        self.state_class = Some(class.into());
        self
    }

    pub fn with_icon(mut self, icon: impl Into<String>) -> Self {
        self.icon = Some(icon.into());
        self
    }

    pub fn with_entity_category(mut self, category: impl Into<String>) -> Self {
        self.entity_category = Some(category.into());
        self
    }

    pub fn with_suggested_display_precision(mut self, precision: u8) -> Self {
        self.suggested_display_precision = Some(precision);
        self
    }

    pub fn with_force_update(mut self, force_update: bool) -> Self {
        self.force_update = Some(force_update);
        self
    }

    pub fn with_enabled_by_default(mut self, enabled: bool) -> Self {
        self.enabled_by_default = Some(enabled);
        self
    }

    pub fn with_json_attributes_key(mut self, key: impl Into<String>) -> Self {
        self.json_attributes_key = Some(key.into());
        self
    }
}

/// One sensor's current value, pre-rendered as the JSON value that should land
/// in the shared state JSON payload (numbers as JSON numbers via
/// `serde_json::Value`, binary sensors as "ON"/"OFF").
#[derive(Debug, Clone)]
pub struct SensorState {
    pub id: String,
    pub value: serde_json::Value,
}

impl SensorState {
    pub fn new(id: impl Into<String>, value: impl Into<serde_json::Value>) -> Self {
        Self {
            id: id.into(),
            value: value.into(),
        }
    }

    pub fn binary(id: impl Into<String>, on: bool) -> Self {
        Self::new(id, if on { "ON" } else { "OFF" })
    }
}

#[derive(Debug, Clone)]
pub struct CommandDescriptor {
    pub id: String,
    pub name: String,
    pub component: Component,
    pub icon: Option<String>,
    pub min: Option<f64>,
    pub max: Option<f64>,
    pub options: Option<Vec<String>>,
    pub entity_category: Option<String>,
    /// State-JSON key to read this entity's live state back from (via
    /// `value_template`), when it differs from `id`. Defaults to `id` when
    /// unset.
    pub state_key: Option<String>,
    pub unit: Option<String>,
    pub step: Option<f64>,
    /// Whether this descriptor gets its own HA discovery config published.
    /// Always true except for `light_brightness` — that one exists purely
    /// so `agent.rs` subscribes to its command topic and routes it to the
    /// backend; the entity a user sees is the paired `light()` descriptor.
    pub discoverable: bool,
    /// Whether HA enables this entity by default on discovery.
    pub enabled_by_default: Option<bool>,
    /// Optional key inside the shared state JSON blob carrying extra JSON
    /// attributes for this command entity.
    pub json_attributes_key: Option<String>,
}

impl CommandDescriptor {
    fn base(id: impl Into<String>, name: impl Into<String>, component: Component) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            component,
            icon: None,
            min: None,
            max: None,
            options: None,
            entity_category: None,
            state_key: None,
            unit: None,
            step: None,
            discoverable: true,
            enabled_by_default: None,
            json_attributes_key: None,
        }
    }

    pub fn button(id: impl Into<String>, name: impl Into<String>) -> Self {
        Self::base(id, name, Component::Button)
    }

    pub fn switch(id: impl Into<String>, name: impl Into<String>) -> Self {
        Self::base(id, name, Component::Switch)
    }

    pub fn number(id: impl Into<String>, name: impl Into<String>, min: f64, max: f64) -> Self {
        let mut d = Self::base(id, name, Component::Number);
        d.min = Some(min);
        d.max = Some(max);
        d
    }

    pub fn select(id: impl Into<String>, name: impl Into<String>, options: Vec<String>) -> Self {
        let mut d = Self::base(id, name, Component::Select);
        d.options = Some(options);
        d
    }

    pub fn lock(id: impl Into<String>, name: impl Into<String>) -> Self {
        Self::base(id, name, Component::Lock)
    }

    /// A dimmable on/off light. Uses HA's default/basic MQTT light schema:
    /// plain `ON`/`OFF` on `command_topic`, state reshaped out of the
    /// shared state topic via `state_value_template`.
    pub fn light(id: impl Into<String>, name: impl Into<String>) -> Self {
        Self::base(id, name, Component::Light)
    }

    /// The brightness half of a light: registers `id`'s command topic so
    /// `agent.rs` subscribes and routes it, but publishes no discovery
    /// config of its own.
    pub fn light_brightness(id: impl Into<String>) -> Self {
        let mut d = Self::base(id, String::new(), Component::Light);
        d.discoverable = false;
        d
    }

    /// A notify entity (HA 2024.5+): `notify.<device>` in HA, message text
    /// delivered on the command topic.
    pub fn notify(id: impl Into<String>, name: impl Into<String>) -> Self {
        Self::base(id, name, Component::Notify)
    }

    /// A text entity: self-reporting editable text value via `state_keys()`.
    pub fn text(id: impl Into<String>, name: impl Into<String>) -> Self {
        Self::base(id, name, Component::Text)
    }

    pub fn with_icon(mut self, icon: impl Into<String>) -> Self {
        self.icon = Some(icon.into());
        self
    }

    pub fn with_state_key(mut self, state_key: impl Into<String>) -> Self {
        self.state_key = Some(state_key.into());
        self
    }

    pub fn with_entity_category(mut self, category: impl Into<String>) -> Self {
        self.entity_category = Some(category.into());
        self
    }

    /// Sets `unit_of_measurement`. Same empty-string normalisation as
    /// `SensorDescriptor::with_unit`.
    pub fn with_unit(mut self, unit: impl Into<String>) -> Self {
        let unit = unit.into();
        self.unit = (!unit.is_empty()).then_some(unit);
        self
    }

    pub fn with_step(mut self, step: f64) -> Self {
        self.step = Some(step);
        self
    }

    pub fn with_enabled_by_default(mut self, enabled: bool) -> Self {
        self.enabled_by_default = Some(enabled);
        self
    }

    pub fn with_json_attributes_key(mut self, key: impl Into<String>) -> Self {
        self.json_attributes_key = Some(key.into());
        self
    }

    /// Every key in the shared state JSON blob that this descriptor's
    /// discovery config reads back through a `value_template`.
    pub fn state_keys(&self) -> Vec<String> {
        match self.component {
            Component::Switch
            | Component::Number
            | Component::Select
            | Component::Lock
            | Component::Text => {
                vec![self.state_key.clone().unwrap_or_else(|| self.id.clone())]
            }
            Component::Light if self.discoverable => vec![
                self.state_key
                    .clone()
                    .unwrap_or_else(|| format!("{}_active", self.id)),
                format!("{}_brightness", self.id),
            ],
            _ => Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct DeviceInfo {
    // serialized verbatim into HA discovery payloads' "device" key
    pub identifiers: Vec<String>,
    pub name: String,
    pub model: String,
    pub manufacturer: String,
    pub sw_version: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub configuration_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hw_version: Option<String>,
    /// `[[type, identifier], ...]`, e.g. `[["mac", "aa:bb:cc:dd:ee:ff"]]`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub connections: Option<Vec<(String, String)>>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_unit_normalises_to_none() {
        assert_eq!(
            SensorDescriptor::sensor("load_1m", "Load").with_unit("").unit,
            None
        );
        assert_eq!(
            SensorDescriptor::sensor("cpu_usage", "CPU")
                .with_unit("%")
                .unit
                .as_deref(),
            Some("%")
        );
        assert_eq!(
            CommandDescriptor::number("x", "X", 0.0, 1.0)
                .with_unit("")
                .unit,
            None
        );
    }

    #[test]
    fn sensors_expire_by_default_and_opt_out_explicitly() {
        assert!(SensorDescriptor::sensor("cpu_usage", "CPU").expires);
        assert!(
            !SensorDescriptor::sensor("last_boot", "Last Boot")
                .without_expiry()
                .expires
        );
        assert!(
            !SensorDescriptor::event("power", "Power Event", vec!["suspend".into()]).expires
        );
        assert!(!SensorDescriptor::update("system_updates", "System Updates").expires);
    }

    #[test]
    fn state_keys_match_what_discovery_templates_read() {
        assert!(CommandDescriptor::button("suspend", "Suspend")
            .state_keys()
            .is_empty());
        assert!(CommandDescriptor::notify("notify", "Notify")
            .state_keys()
            .is_empty());
        assert_eq!(
            CommandDescriptor::switch("launcher_x", "X")
                .with_state_key("launcher_x_active")
                .state_keys(),
            vec!["launcher_x_active".to_string()]
        );
        assert_eq!(
            CommandDescriptor::select("cpu_governor", "Governor", vec![]).state_keys(),
            vec!["cpu_governor".to_string()]
        );
        assert_eq!(
            CommandDescriptor::text("clipboard", "Clipboard").state_keys(),
            vec!["clipboard".to_string()]
        );
        assert_eq!(
            CommandDescriptor::light("screen", "Screen").state_keys(),
            vec![
                "screen_active".to_string(),
                "screen_brightness".to_string()
            ]
        );
        assert!(CommandDescriptor::light_brightness("screen_brightness")
            .state_keys()
            .is_empty());
    }
}
