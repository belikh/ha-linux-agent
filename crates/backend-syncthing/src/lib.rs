//! Syncthing per-folder sync status sensors, read from Syncthing's local
//! REST API (<https://docs.syncthing.net/dev/rest.html>).

use async_trait::async_trait;
use ha_agent_core::model::{SensorDescriptor, SensorState};
use ha_agent_core::SensorBackend;
use serde::Deserialize;
use std::time::Duration;
use tracing::warn;

/// Bound for every syncthing REST call (connect + total). reqwest has no
/// default timeout; without this a wedged daemon froze the agent's whole
/// shared poll loop.
const HTTP_TIMEOUT: Duration = Duration::from_secs(5);

/// One Syncthing-configured folder, as discovered from `/rest/config` at
/// startup.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Folder {
    /// Syncthing's own folder ID (e.g. "abcde-fghij"), used as the query
    /// param against `/rest/db/status`.
    id: String,
    /// Sanitised (lowercase, non-alphanumeric -> `_`) form of `id`, used to
    /// build this folder's entity IDs.
    slug: String,
    /// Human-readable folder label, used in entity names. Falls back to
    /// `id` if the folder has no label set.
    label: String,
}

/// Syncthing sync-status sensors: overall connection count plus, per
/// configured folder, its sync state and an out-of-sync binary sensor.
pub struct SyncthingBackend {
    client: reqwest::Client,
    address: String,
    api_key: String,
    folders: Vec<Folder>,
}

fn sanitize(id: &str) -> String {
    id.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '_'
            }
        })
        .collect()
}

impl SyncthingBackend {
    /// Lightweight reachability probe against `/rest/system/ping`.
    pub async fn detect(address: &str, api_key: &str) -> bool {
        let client = match reqwest::Client::builder()
            .connect_timeout(HTTP_TIMEOUT)
            .timeout(HTTP_TIMEOUT)
            .build()
        {
            Ok(c) => c,
            Err(e) => {
                warn!("building reqwest client for syncthing detect: {e}");
                return false;
            }
        };

        let url = format!("{}/rest/system/ping", address.trim_end_matches('/'));
        match client.get(&url).header("X-API-Key", api_key).send().await {
            Ok(resp) => resp.status().is_success(),
            Err(e) => {
                warn!("probing syncthing at {url}: {e}");
                false
            }
        }
    }

    /// Builds the backend, doing an up-front `/rest/config` fetch to
    /// discover the fixed folder list `sensors()` will report.
    pub async fn new(address: String, api_key: String) -> anyhow::Result<Self> {
        let client = reqwest::Client::builder()
            .connect_timeout(HTTP_TIMEOUT)
            .timeout(HTTP_TIMEOUT)
            .build()?;
        let folders = fetch_folders(&client, &address, &api_key).await?;
        Ok(Self {
            client,
            address,
            api_key,
            folders,
        })
    }

    fn folder_state_id(folder: &Folder) -> String {
        format!("syncthing_folder_{}_state", folder.slug)
    }

    fn folder_out_of_sync_id(folder: &Folder) -> String {
        format!("syncthing_folder_{}_out_of_sync", folder.slug)
    }
}

#[derive(Deserialize)]
struct ConfigResponse {
    folders: Vec<ConfigFolder>,
}

#[derive(Deserialize)]
struct ConfigFolder {
    id: String,
    #[serde(default)]
    label: String,
}

#[derive(Deserialize)]
struct DbStatusResponse {
    #[serde(default)]
    state: String,
    #[serde(default)]
    #[serde(rename = "needTotalItems")]
    need_total_items: u64,
}

#[derive(Deserialize)]
struct ConnectionsResponse {
    connections: std::collections::HashMap<String, ConnectionEntry>,
}

#[derive(Deserialize)]
struct ConnectionEntry {
    #[serde(default)]
    connected: bool,
}

fn folders_from_config(cfg: ConfigResponse) -> Vec<Folder> {
    cfg.folders
        .into_iter()
        .map(|f| {
            let label = if f.label.is_empty() {
                f.id.clone()
            } else {
                f.label
            };
            Folder {
                slug: sanitize(&f.id),
                id: f.id,
                label,
            }
        })
        .collect()
}

fn count_connected(conns: &ConnectionsResponse) -> u64 {
    conns.connections.values().filter(|c| c.connected).count() as u64
}

fn folder_states(folder: &Folder, status: &DbStatusResponse) -> Vec<SensorState> {
    let out_of_sync = status.state != "idle" || status.need_total_items > 0;
    vec![
        SensorState::new(
            SyncthingBackend::folder_state_id(folder),
            status.state.clone(),
        ),
        SensorState::binary(
            SyncthingBackend::folder_out_of_sync_id(folder),
            out_of_sync,
        ),
    ]
}

async fn get_json<T: serde::de::DeserializeOwned>(
    client: &reqwest::Client,
    address: &str,
    api_key: &str,
    path_and_query: &str,
) -> anyhow::Result<T> {
    let url = format!("{}{}", address.trim_end_matches('/'), path_and_query);
    let resp = client
        .get(&url)
        .header("X-API-Key", api_key)
        .send()
        .await?
        .error_for_status()?;
    Ok(resp.json::<T>().await?)
}

async fn fetch_folders(
    client: &reqwest::Client,
    address: &str,
    api_key: &str,
) -> anyhow::Result<Vec<Folder>> {
    let cfg: ConfigResponse = get_json(client, address, api_key, "/rest/config").await?;
    Ok(folders_from_config(cfg))
}

#[async_trait]
impl SensorBackend for SyncthingBackend {
    fn id(&self) -> &str {
        "syncthing"
    }

    fn sensors(&self) -> Vec<SensorDescriptor> {
        let mut out = vec![SensorDescriptor::sensor(
            "syncthing_connections",
            "Syncthing Connected Devices",
        )
        .with_state_class("measurement")
        .with_icon("mdi:sync")];

        for folder in &self.folders {
            out.push(
                SensorDescriptor::sensor(
                    Self::folder_state_id(folder),
                    format!("Syncthing {} Folder State", folder.label),
                )
                .with_icon("mdi:folder-sync"),
            );
            out.push(
                SensorDescriptor::binary_sensor(
                    Self::folder_out_of_sync_id(folder),
                    format!("Syncthing {} Out Of Sync", folder.label),
                )
                .with_device_class("problem")
                .with_icon("mdi:folder-alert"),
            );
        }

        out
    }

    async fn poll(&self) -> Vec<SensorState> {
        let mut out = Vec::new();

        match get_json::<ConnectionsResponse>(
            &self.client,
            &self.address,
            &self.api_key,
            "/rest/system/connections",
        )
        .await
        {
            Ok(conns) => {
                out.push(SensorState::new(
                    "syncthing_connections",
                    count_connected(&conns),
                ));
            }
            Err(e) => warn!("fetching syncthing connections: {e}"),
        }

        for folder in &self.folders {
            let path = format!("/rest/db/status?folder={}", folder.id);
            match get_json::<DbStatusResponse>(&self.client, &self.address, &self.api_key, &path)
                .await
            {
                Ok(status) => {
                    out.extend(folder_states(folder, &status));
                }
                Err(e) => warn!(
                    "fetching syncthing db status for folder {}: {e}",
                    folder.id
                ),
            }
        }

        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ha_agent_core::model::Component;
    use serde_json::json;

    #[test]
    fn sanitize_and_config_parsing_fallback_label_to_id() {
        assert_eq!(sanitize("ABCDE-fghij"), "abcde_fghij");

        let cfg: ConfigResponse = serde_json::from_value(json!({
            "folders": [
                { "id": "docs-main", "label": "Documents" },
                { "id": "raw-123" }
            ]
        }))
        .unwrap();
        let folders = folders_from_config(cfg);
        assert_eq!(
            folders,
            vec![
                Folder {
                    id: "docs-main".into(),
                    slug: "docs_main".into(),
                    label: "Documents".into(),
                },
                Folder {
                    id: "raw-123".into(),
                    slug: "raw_123".into(),
                    label: "raw-123".into(),
                },
            ]
        );
    }

    #[test]
    fn count_connected_and_folder_states_compute_out_of_sync() {
        let conns: ConnectionsResponse = serde_json::from_value(json!({
            "connections": {
                "DEV-A": { "connected": true },
                "DEV-B": { "connected": false },
                "DEV-C": { "connected": true }
            }
        }))
        .unwrap();
        assert_eq!(count_connected(&conns), 2);

        let folder = Folder {
            id: "abc-def".into(),
            slug: "abc_def".into(),
            label: "Notes".into(),
        };

        let idle_ok: DbStatusResponse =
            serde_json::from_value(json!({ "state": "idle", "needTotalItems": 0 })).unwrap();
        let states = folder_states(&folder, &idle_ok);
        assert_eq!(states[0].id, "syncthing_folder_abc_def_state");
        assert_eq!(states[0].value, json!("idle"));
        assert_eq!(states[1].id, "syncthing_folder_abc_def_out_of_sync");
        assert_eq!(states[1].value, json!("OFF"));

        let idle_need: DbStatusResponse =
            serde_json::from_value(json!({ "state": "idle", "needTotalItems": 3 })).unwrap();
        assert_eq!(folder_states(&folder, &idle_need)[1].value, json!("ON"));

        let syncing: DbStatusResponse =
            serde_json::from_value(json!({ "state": "syncing", "needTotalItems": 0 })).unwrap();
        assert_eq!(folder_states(&folder, &syncing)[1].value, json!("ON"));
    }

    #[test]
    fn sensors_descriptors_include_connections_and_per_folder_entities() {
        let backend = SyncthingBackend {
            client: reqwest::Client::new(),
            address: "http://127.0.0.1:8384".into(),
            api_key: "test".into(),
            folders: vec![Folder {
                id: "abc-def".into(),
                slug: "abc_def".into(),
                label: "Notes".into(),
            }],
        };
        assert_eq!(backend.id(), "syncthing");
        let sensors = backend.sensors();
        assert_eq!(sensors.len(), 3);
        assert_eq!(sensors[0].id, "syncthing_connections");
        assert_eq!(sensors[0].state_class.as_deref(), Some("measurement"));
        assert_eq!(sensors[1].id, "syncthing_folder_abc_def_state");
        assert_eq!(sensors[2].id, "syncthing_folder_abc_def_out_of_sync");
        assert_eq!(sensors[2].component, Component::BinarySensor);
        assert_eq!(sensors[2].device_class.as_deref(), Some("problem"));
    }
}
