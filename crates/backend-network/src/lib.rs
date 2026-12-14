//! Network, Wi-Fi, and Bluetooth backend for `ha-linux-agent`.
//!
//! Uses Linux `/proc/net/dev`, `/sys/class/net`, `/proc/net/fib_trie`, and
//! `/proc/net/wireless` alongside NetworkManager and BlueZ D-Bus interfaces.

mod dbus;
pub mod procfs;

use async_trait::async_trait;
use dbus::{
    NetworkManagerProxy, NmAccessPointProxy, NmActiveConnectionProxy, NmDeviceProxy,
    NmIp4ConfigProxy, NmWirelessDeviceProxy, NM_DEVICE_STATE_ACTIVATED, NM_DEVICE_TYPE_WIFI,
};
use ha_agent_core::config::NetworkBackendConfig;
use ha_agent_core::model::{SensorDescriptor, SensorState};
use ha_agent_core::SensorBackend;
use procfs::{
    compute_rate_kbps, detect_sysfs_wireless, parse_fib_trie_local_ipv4s, parse_proc_net_dev,
    parse_proc_net_wireless, read_sys_class_net, select_primary_interface, NetDevCounters,
};
use serde_json::{json, Value};
use std::fs;
use std::path::Path;
use std::time::Instant;
use tokio::sync::Mutex;
use tracing::warn;
use zbus::fdo::{ManagedObjects, ObjectManagerProxy};
use zbus::Connection;

const BLUETOOTH_DEVICES_ATTRS_KEY: &str = "bluetooth_devices_attrs";

#[derive(Debug, Clone)]
struct RateSample {
    interface: String,
    counters: NetDevCounters,
    at: Instant,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BluetoothDeviceInfo {
    pub name: String,
    pub address: String,
    pub battery_percent: Option<u8>,
}

pub struct NetworkBackend {
    config: NetworkBackendConfig,
    system_bus: Option<Connection>,
    has_wifi: bool,
    has_bluetooth: bool,
    last_sample: Mutex<Option<RateSample>>,
}

impl NetworkBackend {
    /// Returns `true` when Linux network counters (`/proc/net/dev`) are
    /// readable.
    pub fn detect() -> bool {
        Path::new("/proc/net/dev").is_file()
    }

    pub async fn new(config: NetworkBackendConfig) -> Self {
        let system_bus = match Connection::system().await {
            Ok(c) => Some(c),
            Err(e) => {
                warn!("network backend: no system bus, NetworkManager/BlueZ disabled: {e}");
                None
            }
        };

        let has_wifi = if config.wifi {
            detect_sysfs_wireless() || detect_nm_wifi(system_bus.as_ref()).await
        } else {
            false
        };

        let has_bluetooth = if config.bluetooth {
            detect_bluez(system_bus.as_ref()).await
        } else {
            false
        };

        // Seed the first rate sample so the first poll tick can already compute
        // a rate if enough time has elapsed.
        let initial_sample = take_rate_sample(&config.interfaces);

        Self {
            config,
            system_bus,
            has_wifi,
            has_bluetooth,
            last_sample: Mutex::new(initial_sample),
        }
    }

    async fn poll_primary_ip(&self) -> Option<String> {
        if let Some(bus) = &self.system_bus {
            if let Some(ip) = query_nm_primary_ip(bus).await {
                return Some(ip);
            }
        }
        let content = fs::read_to_string("/proc/net/fib_trie").ok()?;
        parse_fib_trie_local_ipv4s(&content)
            .into_iter()
            .next()
            .map(|ip| ip.to_string())
    }

    async fn poll_wifi(&self) -> (Option<String>, Option<u8>) {
        if let Some(bus) = &self.system_bus {
            if let Some((ssid, strength)) = query_nm_wifi(bus).await {
                return (Some(ssid), Some(strength));
            }
        }
        if let Ok(content) = fs::read_to_string("/proc/net/wireless") {
            if let Some(first) = parse_proc_net_wireless(&content).into_iter().next() {
                return (None, Some(first.signal_percent()));
            }
        }
        (None, None)
    }

    async fn poll_bluetooth(&self) -> Option<Vec<BluetoothDeviceInfo>> {
        let bus = self.system_bus.as_ref()?;
        query_bluez_connected_devices(bus).await
    }
}

#[async_trait]
impl SensorBackend for NetworkBackend {
    fn id(&self) -> &str {
        "network"
    }

    fn sensors(&self) -> Vec<SensorDescriptor> {
        build_sensor_descriptors(self.has_wifi, self.has_bluetooth)
    }

    async fn poll(&self) -> Vec<SensorState> {
        let mut out = Vec::new();

        if let Some(current) = take_rate_sample(&self.config.interfaces) {
            let mut guard = self.last_sample.lock().await;
            if let Some(prev) = guard.as_ref() {
                if prev.interface == current.interface {
                    let elapsed = current.at.saturating_duration_since(prev.at);
                    if let Some(rx) = compute_rate_kbps(
                        prev.counters.rx_bytes,
                        current.counters.rx_bytes,
                        elapsed,
                    ) {
                        out.push(SensorState::new("net_rx_rate", rx));
                    }
                    if let Some(tx) = compute_rate_kbps(
                        prev.counters.tx_bytes,
                        current.counters.tx_bytes,
                        elapsed,
                    ) {
                        out.push(SensorState::new("net_tx_rate", tx));
                    }
                }
            }
            *guard = Some(current);
        }

        if let Some(ip) = self.poll_primary_ip().await {
            out.push(SensorState::new("net_ip", ip));
        }

        if self.has_wifi {
            let (ssid, signal) = self.poll_wifi().await;
            if let Some(ssid) = ssid {
                out.push(SensorState::new("wifi_ssid", ssid));
            }
            if let Some(signal) = signal {
                out.push(SensorState::new("wifi_signal", signal));
            }
        }

        if self.has_bluetooth {
            if let Some(devices) = self.poll_bluetooth().await {
                out.push(SensorState::new(
                    "bluetooth_connected_devices",
                    devices.len(),
                ));
                out.push(SensorState::new(
                    BLUETOOTH_DEVICES_ATTRS_KEY,
                    format_bluetooth_attrs(&devices),
                ));
            }
        }

        out
    }
}

/// Builds static sensor descriptors based on detected Wi-Fi and Bluetooth capabilities.
pub fn build_sensor_descriptors(has_wifi: bool, has_bluetooth: bool) -> Vec<SensorDescriptor> {
    let mut sensors = vec![
        SensorDescriptor::sensor("net_rx_rate", "Network Download Rate")
            .with_unit("kB/s")
            .with_device_class("data_rate")
            .with_state_class("measurement")
            .with_suggested_display_precision(1)
            .with_icon("mdi:download-network-outline"),
        SensorDescriptor::sensor("net_tx_rate", "Network Upload Rate")
            .with_unit("kB/s")
            .with_device_class("data_rate")
            .with_state_class("measurement")
            .with_suggested_display_precision(1)
            .with_icon("mdi:upload-network-outline"),
        SensorDescriptor::sensor("net_ip", "IP Address")
            .with_entity_category("diagnostic")
            .with_icon("mdi:ip-network-outline"),
    ];

    if has_wifi {
        sensors.push(
            SensorDescriptor::sensor("wifi_ssid", "Wi-Fi SSID")
                .with_entity_category("diagnostic")
                .with_icon("mdi:wifi"),
        );
        sensors.push(
            SensorDescriptor::sensor("wifi_signal", "Wi-Fi Signal")
                .with_unit("%")
                .with_state_class("measurement")
                .with_entity_category("diagnostic")
                .with_icon("mdi:wifi-strength-3"),
        );
    }

    if has_bluetooth {
        sensors.push(
            SensorDescriptor::sensor("bluetooth_connected_devices", "Bluetooth Connected Devices")
                .with_state_class("measurement")
                .with_entity_category("diagnostic")
                .with_icon("mdi:bluetooth-connect")
                .with_json_attributes_key(BLUETOOTH_DEVICES_ATTRS_KEY),
        );
    }

    sensors
}

fn take_rate_sample(configured_interfaces: &[String]) -> Option<RateSample> {
    let content = fs::read_to_string("/proc/net/dev").ok()?;
    let counters = parse_proc_net_dev(&content);
    let candidates = read_sys_class_net();
    let iface = select_primary_interface(configured_interfaces, &candidates)?;
    let iface_counters = counters.get(&iface).copied()?;
    Some(RateSample {
        interface: iface,
        counters: iface_counters,
        at: Instant::now(),
    })
}

async fn detect_nm_wifi(bus: Option<&Connection>) -> bool {
    let Some(bus) = bus else {
        return false;
    };
    let Ok(nm) = NetworkManagerProxy::new(bus).await else {
        return false;
    };
    let Ok(devices) = nm.get_all_devices().await else {
        return false;
    };
    for path in devices {
        if let Ok(builder) = NmDeviceProxy::builder(bus).path(path) {
            if let Ok(dev) = builder.build().await {
                if dev.device_type().await.ok() == Some(NM_DEVICE_TYPE_WIFI) {
                    return true;
                }
            }
        }
    }
    false
}

async fn query_nm_primary_ip(bus: &Connection) -> Option<String> {
    let nm = NetworkManagerProxy::new(bus).await.ok()?;
    let active_path = nm.primary_connection().await.ok()?;
    if active_path.as_str() == "/" {
        return None;
    }
    let active = NmActiveConnectionProxy::builder(bus)
        .path(active_path)
        .ok()?
        .build()
        .await
        .ok()?;
    let ip4_path = active.ip4_config().await.ok()?;
    if ip4_path.as_str() == "/" {
        return None;
    }
    let ip4 = NmIp4ConfigProxy::builder(bus)
        .path(ip4_path)
        .ok()?
        .build()
        .await
        .ok()?;
    let addrs = ip4.address_data().await.ok()?;
    for entry in addrs {
        if let Some(val) = entry.get("address") {
            if let Ok(addr) = <&str>::try_from(val) {
                if !addr.is_empty() {
                    return Some(addr.to_string());
                }
            }
        }
    }
    None
}

async fn query_nm_wifi(bus: &Connection) -> Option<(String, u8)> {
    let nm = NetworkManagerProxy::new(bus).await.ok()?;
    let devices = nm.get_all_devices().await.ok()?;
    for path in devices {
        let Ok(dev) = NmDeviceProxy::builder(bus).path(path.clone()).ok()?.build().await else {
            continue;
        };
        if dev.device_type().await.ok() != Some(NM_DEVICE_TYPE_WIFI) {
            continue;
        }
        if dev.state().await.ok() != Some(NM_DEVICE_STATE_ACTIVATED) {
            continue;
        }
        let Ok(wifi) = NmWirelessDeviceProxy::builder(bus)
            .path(path)
            .ok()?
            .build()
            .await
        else {
            continue;
        };
        let Ok(ap_path) = wifi.active_access_point().await else {
            continue;
        };
        if ap_path.as_str() == "/" {
            continue;
        }
        let Ok(ap) = NmAccessPointProxy::builder(bus)
            .path(ap_path)
            .ok()?
            .build()
            .await
        else {
            continue;
        };
        let ssid_bytes = ap.ssid().await.ok()?;
        let strength = ap.strength().await.ok()?;
        let ssid = String::from_utf8_lossy(&ssid_bytes).to_string();
        return Some((ssid, strength));
    }
    None
}

async fn detect_bluez(bus: Option<&Connection>) -> bool {
    let Some(bus) = bus else {
        return false;
    };
    let Ok(om) = ObjectManagerProxy::builder(bus)
        .destination("org.bluez")
        .and_then(|b| b.path("/"))
    else {
        return false;
    };
    let Ok(om) = om.build().await else {
        return false;
    };
    om.get_managed_objects().await.is_ok()
}

async fn query_bluez_connected_devices(bus: &Connection) -> Option<Vec<BluetoothDeviceInfo>> {
    let om = ObjectManagerProxy::builder(bus)
        .destination("org.bluez")
        .ok()?
        .path("/")
        .ok()?
        .build()
        .await
        .ok()?;
    let objects = om.get_managed_objects().await.ok()?;
    Some(extract_connected_bluetooth_devices(&objects))
}

/// Extracts connected Bluetooth devices and optional `org.bluez.Battery1`
/// percentages from a BlueZ `ObjectManager::GetManagedObjects` map.
pub fn extract_connected_bluetooth_devices(objects: &ManagedObjects) -> Vec<BluetoothDeviceInfo> {
    let mut devices = Vec::new();
    for interfaces in objects.values() {
        let Some(dev) = interfaces.get("org.bluez.Device1") else {
            continue;
        };
        let connected = dev
            .get("Connected")
            .and_then(|v| bool::try_from(v).ok())
            .unwrap_or(false);
        if !connected {
            continue;
        }
        let address = dev
            .get("Address")
            .and_then(|v| <&str>::try_from(v).ok())
            .unwrap_or("")
            .to_string();
        let name = dev
            .get("Name")
            .or_else(|| dev.get("Alias"))
            .and_then(|v| <&str>::try_from(v).ok())
            .unwrap_or(&address)
            .to_string();
        let battery_percent = interfaces
            .get("org.bluez.Battery1")
            .and_then(|b| b.get("Percentage"))
            .and_then(|v| u8::try_from(v).ok());

        devices.push(BluetoothDeviceInfo {
            name,
            address,
            battery_percent,
        });
    }
    devices.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.address.cmp(&b.address)));
    devices
}

/// Formats `bluetooth_devices_attrs` JSON object.
pub fn format_bluetooth_attrs(devices: &[BluetoothDeviceInfo]) -> Value {
    let items: Vec<Value> = devices
        .iter()
        .map(|d| {
            let mut obj = serde_json::Map::new();
            obj.insert("name".into(), json!(d.name));
            obj.insert("address".into(), json!(d.address));
            if let Some(pct) = d.battery_percent {
                obj.insert("battery_percent".into(), json!(pct));
            }
            Value::Object(obj)
        })
        .collect();
    json!({ "devices": items })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_network_descriptors_according_to_capabilities() {
        let minimal = build_sensor_descriptors(false, false);
        assert_eq!(minimal.len(), 3);
        assert!(minimal.iter().any(|d| d.id == "net_rx_rate" && d.unit.as_deref() == Some("kB/s")));
        assert!(minimal.iter().any(|d| d.id == "net_tx_rate" && d.device_class.as_deref() == Some("data_rate")));
        assert!(minimal.iter().any(|d| d.id == "net_ip" && d.entity_category.as_deref() == Some("diagnostic")));

        let full = build_sensor_descriptors(true, true);
        assert_eq!(full.len(), 6);
        assert!(full.iter().any(|d| d.id == "wifi_ssid"));
        assert!(full.iter().any(|d| d.id == "wifi_signal" && d.unit.as_deref() == Some("%")));
        let bt = full
            .iter()
            .find(|d| d.id == "bluetooth_connected_devices")
            .unwrap();
        assert_eq!(
            bt.json_attributes_key.as_deref(),
            Some("bluetooth_devices_attrs")
        );
    }

    #[test]
    fn formats_bluetooth_device_attributes() {
        let devices = vec![
            BluetoothDeviceInfo {
                name: "Keychron K2".into(),
                address: "AA:BB:CC:DD:EE:FF".into(),
                battery_percent: Some(85),
            },
            BluetoothDeviceInfo {
                name: "WH-1000XM5".into(),
                address: "11:22:33:44:55:66".into(),
                battery_percent: None,
            },
        ];
        let attrs = format_bluetooth_attrs(&devices);
        assert_eq!(
            attrs,
            json!({
                "devices": [
                    {
                        "name": "Keychron K2",
                        "address": "AA:BB:CC:DD:EE:FF",
                        "battery_percent": 85
                    },
                    {
                        "name": "WH-1000XM5",
                        "address": "11:22:33:44:55:66"
                    }
                ]
            })
        );
    }
}
