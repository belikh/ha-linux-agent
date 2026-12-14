//! Lutris auto-discovered per-game launch buttons.
//!
//! Discovery and launch both shell out to Lutris's own CLI:
//! - `lutris --list-games --json`
//! - `lutris lutris:rungameid/<id>`

use async_trait::async_trait;
use ha_agent_core::model::CommandDescriptor;
use ha_agent_core::util::which_in_path;
use ha_agent_core::CommandBackend;
use tokio::process::Command;
use tracing::warn;

/// One discovered Lutris game: its numeric (or, in the fallback path,
/// possibly non-numeric) id and display name.
#[derive(Debug, Clone, PartialEq, Eq)]
struct LutrisGame {
    id: String,
    name: String,
}

/// Lutris per-game launch buttons, auto-discovered at startup from
/// `lutris --list-games --json`.
pub struct LutrisBackend {
    games: Vec<LutrisGame>,
}

impl LutrisBackend {
    /// Cheap PATH scan for the `lutris` binary — no subprocess call.
    pub fn detect() -> bool {
        which_in_path("lutris").is_some()
    }

    /// Runs `lutris --list-games --json` once to discover the installed
    /// game catalogue.
    pub async fn new() -> anyhow::Result<Self> {
        let mut cmd = Command::new("lutris");
        cmd.arg("--list-games").arg("--json");

        let out = cmd
            .output()
            .await
            .map_err(|e| anyhow::anyhow!("running lutris --list-games --json: {e}"))?;

        if !out.status.success() {
            return Err(anyhow::anyhow!(
                "lutris --list-games --json failed: {}",
                String::from_utf8_lossy(&out.stderr)
            ));
        }

        let games = parse_games_json(&out.stdout)?;
        Ok(Self { games })
    }
}

fn parse_games_json(bytes: &[u8]) -> anyhow::Result<Vec<LutrisGame>> {
    let value: serde_json::Value = serde_json::from_slice(bytes)
        .map_err(|e| anyhow::anyhow!("parsing lutris --list-games --json output: {e}"))?;

    let entries = value
        .as_array()
        .ok_or_else(|| anyhow::anyhow!("lutris --list-games --json did not return a JSON array"))?;

    let mut games = Vec::new();
    for entry in entries {
        let id = entry
            .get("id")
            .or_else(|| entry.get("slug"))
            .and_then(value_as_id_string);
        let name = entry
            .get("name")
            .or_else(|| entry.get("title"))
            .and_then(|v| v.as_str())
            .map(str::to_string);

        match (id, name) {
            (Some(id), Some(name)) => games.push(LutrisGame { id, name }),
            _ => {
                warn!("skipping lutris game entry missing id/name field: {entry}");
            }
        }
    }

    Ok(games)
}

/// Accepts either a JSON number or string for the id field.
fn value_as_id_string(v: &serde_json::Value) -> Option<String> {
    if let Some(n) = v.as_u64() {
        return Some(n.to_string());
    }
    if let Some(n) = v.as_i64() {
        return Some(n.to_string());
    }
    v.as_str().map(str::to_string)
}

/// Strips any non-alphanumeric characters from a raw id before embedding it
/// in an MQTT-safe entity id.
fn sanitize_id(raw: &str) -> String {
    raw.chars().filter(|c| c.is_ascii_alphanumeric()).collect()
}

fn command_id_for(id: &str) -> String {
    format!("lutris_launch_{}", sanitize_id(id))
}

#[async_trait]
impl CommandBackend for LutrisBackend {
    fn id(&self) -> &str {
        "lutris"
    }

    fn commands(&self) -> Vec<CommandDescriptor> {
        self.games
            .iter()
            .map(|game| {
                CommandDescriptor::button(command_id_for(&game.id), format!("Launch {}", game.name))
                    .with_icon("mdi:controller-classic")
            })
            .collect()
    }

    async fn handle(&self, command_id: &str, _payload: &str) -> anyhow::Result<()> {
        let raw_id = command_id
            .strip_prefix("lutris_launch_")
            .ok_or_else(|| anyhow::anyhow!("unknown lutris command: {command_id}"))?;

        let game = self
            .games
            .iter()
            .find(|g| sanitize_id(&g.id) == raw_id)
            .ok_or_else(|| anyhow::anyhow!("unknown lutris game: {command_id}"))?;

        let mut cmd = Command::new("lutris");
        cmd.arg(format!("lutris:rungameid/{}", game.id));

        cmd.spawn()
            .map_err(|e| anyhow::anyhow!("spawning lutris to launch game {}: {e}", game.id))?;

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ha_agent_core::model::Component;

    #[test]
    fn parse_games_json_handles_standard_fallback_and_malformed_entries() {
        let raw = br#"[
            {"id": 42, "name": "Hades"},
            {"slug": "hollow-knight", "title": "Hollow Knight"},
            {"id": "7", "name": "Celeste"},
            {"id": 99},
            {"name": "Missing Id"}
        ]"#;
        let games = parse_games_json(raw).unwrap();
        assert_eq!(
            games,
            vec![
                LutrisGame {
                    id: "42".into(),
                    name: "Hades".into(),
                },
                LutrisGame {
                    id: "hollow-knight".into(),
                    name: "Hollow Knight".into(),
                },
                LutrisGame {
                    id: "7".into(),
                    name: "Celeste".into(),
                },
            ]
        );

        assert!(parse_games_json(b"{}").is_err());
        assert!(parse_games_json(b"not-json").is_err());
    }

    #[test]
    fn commands_descriptors_sanitise_ids() {
        let backend = LutrisBackend {
            games: vec![
                LutrisGame {
                    id: "42".into(),
                    name: "Hades".into(),
                },
                LutrisGame {
                    id: "hollow-knight".into(),
                    name: "Hollow Knight".into(),
                },
            ],
        };
        assert_eq!(backend.id(), "lutris");
        let cmds = backend.commands();
        assert_eq!(cmds.len(), 2);
        assert_eq!(cmds[0].id, "lutris_launch_42");
        assert_eq!(cmds[0].name, "Launch Hades");
        assert_eq!(cmds[0].component, Component::Button);
        assert_eq!(cmds[1].id, "lutris_launch_hollowknight");
    }

    #[tokio::test]
    async fn handle_rejects_unknown_command_and_unknown_game() {
        let backend = LutrisBackend {
            games: vec![LutrisGame {
                id: "42".into(),
                name: "Hades".into(),
            }],
        };
        backend.handle("other_cmd", "").await.unwrap_err();
        backend.handle("lutris_launch_999", "").await.unwrap_err();
    }
}
