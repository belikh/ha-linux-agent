//! ZFS pool health sensors.
//!
//! Publishes, per configured (or auto-discovered) ZFS pool, a capacity
//! percentage sensor and a "problem" binary sensor derived from `zpool
//! list`'s health column. This is a read-only, sensor-only backend for v1 —
//! starting a scrub or otherwise mutating pool state needs root and is out
//! of scope here, so there's no `CommandBackend` impl.
//!
//! Note: this relies on `zpool list -H [-p] -o <fields>` output being stable,
//! tab-separated plain text across OpenZFS versions. If a future OpenZFS
//! release changes this format, `poll()` will simply fail to parse a line
//! and skip that pool (logged via `tracing::warn!`) rather than panicking.

use async_trait::async_trait;
use ha_agent_core::model::{SensorDescriptor, SensorState};
use ha_agent_core::util::which_in_path;
use ha_agent_core::SensorBackend;
use std::time::Duration;
use tokio::process::Command;
use tracing::warn;

/// Bounded so an unresponsive pool cannot stall agent startup indefinitely.
const ZPOOL_DISCOVERY_TIMEOUT: Duration = Duration::from_secs(10);

pub struct ZfsBackend {
    /// Resolved pool list. If the caller passed an empty `pools` to `new()` or
    /// `new_async()`, this is populated by auto-discovery (`zpool list -H -o
    /// name`) at construction time — `sensors()` is a sync trait method and
    /// needs the final list up front to publish discovery configs.
    pools: Vec<String>,
}

impl ZfsBackend {
    /// True if the `zpool` binary is on `$PATH`.
    pub fn detect() -> bool {
        which_in_path("zpool").is_some()
    }

    /// Construct a backend for the given pools asynchronously. If `pools` is
    /// empty, the pool list is auto-discovered via `zpool list -H -o name`
    /// with a [`ZPOOL_DISCOVERY_TIMEOUT`] bound so a wedged pool cannot stall
    /// startup indefinitely.
    pub async fn new_async(pools: Vec<String>) -> Self {
        let pools = if pools.is_empty() {
            discover_pools().await
        } else {
            pools
        };
        Self { pools }
    }

    /// Synchronous constructor retained for callers that have not yet migrated
    /// to [`Self::new_async`].
    pub fn new(pools: Vec<String>) -> Self {
        let pools = if pools.is_empty() {
            discover_pools_blocking()
        } else {
            pools
        };
        Self { pools }
    }
}

impl Default for ZfsBackend {
    fn default() -> Self {
        Self::new(Vec::new())
    }
}

/// Sanitise a pool name for use as (part of) an MQTT topic / entity id
/// segment: lowercase, alphanumeric-and-underscore only.
fn sanitize_pool_id(pool: &str) -> String {
    pool.to_ascii_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect()
}

fn parse_pool_names(stdout: &str) -> Vec<String> {
    stdout
        .lines()
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty())
        .collect()
}

fn parse_capacity_percent(line: &str) -> Option<f64> {
    let val = line.trim().parse::<f64>().ok()?;
    val.is_finite().then_some(val)
}

fn is_pool_problem(health: &str) -> bool {
    health.trim() != "ONLINE"
}

async fn discover_pools() -> Vec<String> {
    let run = Command::new("zpool")
        .args(["list", "-H", "-o", "name"])
        .output();
    match tokio::time::timeout(ZPOOL_DISCOVERY_TIMEOUT, run).await {
        Ok(Ok(out)) if out.status.success() => {
            parse_pool_names(&String::from_utf8_lossy(&out.stdout))
        }
        Ok(Ok(out)) => {
            warn!(
                "zpool list -H -o name failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            Vec::new()
        }
        Ok(Err(e)) => {
            warn!("running zpool list -H -o name: {e}");
            Vec::new()
        }
        Err(_) => {
            warn!(
                "zpool list -H -o name timed out after {ZPOOL_DISCOVERY_TIMEOUT:?} — no pools discovered"
            );
            Vec::new()
        }
    }
}

fn discover_pools_blocking() -> Vec<String> {
    match std::process::Command::new("zpool")
        .args(["list", "-H", "-o", "name"])
        .output()
    {
        Ok(out) if out.status.success() => parse_pool_names(&String::from_utf8_lossy(&out.stdout)),
        Ok(out) => {
            warn!(
                "zpool list -H -o name failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            Vec::new()
        }
        Err(e) => {
            warn!("running zpool list -H -o name: {e}");
            Vec::new()
        }
    }
}

async fn zpool_lines(args: &[&str]) -> Option<Vec<String>> {
    let mut cmd = Command::new("zpool");
    cmd.args(args);
    match cmd.output().await {
        Ok(out) if out.status.success() => Some(
            String::from_utf8_lossy(&out.stdout)
                .lines()
                .map(|l| l.to_string())
                .collect(),
        ),
        Ok(out) => {
            warn!(
                "zpool {} failed: {}",
                args.join(" "),
                String::from_utf8_lossy(&out.stderr)
            );
            None
        }
        Err(e) => {
            warn!("running zpool {}: {e}", args.join(" "));
            None
        }
    }
}

/// `zpool list -H -p -o cap <pool>` — one line, plain integer percent (no
/// `%` suffix thanks to `-p`).
async fn pool_capacity_percent(pool: &str) -> Option<f64> {
    let lines = zpool_lines(&["list", "-H", "-p", "-o", "cap", pool]).await?;
    parse_capacity_percent(lines.first()?)
}

/// `zpool list -H -o health <pool>` — one line, e.g. "ONLINE", "DEGRADED".
async fn pool_health(pool: &str) -> Option<String> {
    let lines = zpool_lines(&["list", "-H", "-o", "health", pool]).await?;
    lines.first().map(|l| l.trim().to_string())
}

#[async_trait]
impl SensorBackend for ZfsBackend {
    fn id(&self) -> &str {
        "zfs"
    }

    fn sensors(&self) -> Vec<SensorDescriptor> {
        self.pools
            .iter()
            .flat_map(|pool| {
                let sid = sanitize_pool_id(pool);
                vec![
                    SensorDescriptor::sensor(
                        format!("zfs_{sid}_capacity_percent"),
                        format!("ZFS Pool {pool} Capacity"),
                    )
                    .with_unit("%")
                    .with_state_class("measurement")
                    .with_icon("mdi:harddisk"),
                    SensorDescriptor::binary_sensor(
                        format!("zfs_{sid}_problem"),
                        format!("ZFS Pool {pool} Problem"),
                    )
                    .with_device_class("problem")
                    .with_icon("mdi:alert"),
                ]
            })
            .collect()
    }

    async fn poll(&self) -> Vec<SensorState> {
        let mut out = Vec::new();
        for pool in &self.pools {
            let sid = sanitize_pool_id(pool);

            if let Some(cap) = pool_capacity_percent(pool).await {
                out.push(SensorState::new(format!("zfs_{sid}_capacity_percent"), cap));
            }

            if let Some(health) = pool_health(pool).await {
                out.push(SensorState::binary(
                    format!("zfs_{sid}_problem"),
                    is_pool_problem(&health),
                ));
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ha_agent_core::model::Component;

    #[test]
    fn sanitize_pool_id_normalises_special_chars() {
        assert_eq!(sanitize_pool_id("rpool"), "rpool");
        assert_eq!(sanitize_pool_id("Tank-Main.01"), "tank_main_01");
        assert_eq!(sanitize_pool_id("my pool"), "my_pool");
    }

    #[test]
    fn parse_pool_names_trims_and_skips_blank_lines() {
        assert_eq!(
            parse_pool_names("rpool\n  tank-data  \n\nbackup\n"),
            vec!["rpool", "tank-data", "backup"]
        );
        assert!(parse_pool_names("   \n\n").is_empty());
    }

    #[test]
    fn parse_capacity_and_health_helpers() {
        assert_eq!(parse_capacity_percent("42\n"), Some(42.0));
        assert_eq!(parse_capacity_percent("  0 "), Some(0.0));
        assert_eq!(parse_capacity_percent("-"), None);
        assert_eq!(parse_capacity_percent(""), None);

        assert!(!is_pool_problem("ONLINE"));
        assert!(!is_pool_problem(" ONLINE \n"));
        assert!(is_pool_problem("DEGRADED"));
        assert!(is_pool_problem("FAULTED"));
        assert!(is_pool_problem("UNAVAIL"));
    }

    #[tokio::test]
    async fn sensors_descriptors_match_configured_pools() {
        let backend = ZfsBackend::new_async(vec!["rpool".into(), "Tank-1".into()]).await;
        assert_eq!(backend.id(), "zfs");
        let sensors = backend.sensors();
        assert_eq!(sensors.len(), 4);

        assert_eq!(sensors[0].id, "zfs_rpool_capacity_percent");
        assert_eq!(sensors[0].component, Component::Sensor);
        assert_eq!(sensors[0].unit.as_deref(), Some("%"));
        assert_eq!(sensors[0].state_class.as_deref(), Some("measurement"));

        assert_eq!(sensors[1].id, "zfs_rpool_problem");
        assert_eq!(sensors[1].component, Component::BinarySensor);
        assert_eq!(sensors[1].device_class.as_deref(), Some("problem"));

        assert_eq!(sensors[2].id, "zfs_tank_1_capacity_percent");
        assert_eq!(sensors[3].id, "zfs_tank_1_problem");
    }
}
