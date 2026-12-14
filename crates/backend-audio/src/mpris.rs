use std::collections::HashMap;

use serde_json::json;
use zbus::fdo::DBusProxy;
use zbus::names::BusName;
use zbus::proxy;
use zbus::zvariant::OwnedValue;
use zbus::Connection;

const MPRIS_PREFIX: &str = "org.mpris.MediaPlayer2.";
const MPRIS_PATH: &str = "/org/mpris/MediaPlayer2";

#[proxy(
    interface = "org.mpris.MediaPlayer2.Player",
    default_path = "/org/mpris/MediaPlayer2"
)]
trait MprisPlayer {
    fn play_pause(&self) -> zbus::Result<()>;
    fn next(&self) -> zbus::Result<()>;
    fn previous(&self) -> zbus::Result<()>;

    #[zbus(property)]
    fn playback_status(&self) -> zbus::Result<String>;

    #[zbus(property)]
    fn metadata(&self) -> zbus::Result<HashMap<String, OwnedValue>>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaSnapshot {
    pub bus_name: String,
    pub player: String,
    pub state: String,
    pub title: Option<String>,
    pub artist: Option<String>,
    pub album: Option<String>,
}

impl MediaSnapshot {
    pub fn idle() -> Self {
        Self {
            bus_name: String::new(),
            player: String::new(),
            state: "Idle".to_string(),
            title: None,
            artist: None,
            album: None,
        }
    }

    pub fn attributes_json(&self) -> serde_json::Value {
        let player = (!self.player.is_empty()).then_some(self.player.as_str());
        json!({
            "title": self.title,
            "artist": self.artist,
            "album": self.album,
            "player": player,
        })
    }
}

/// Extract a friendly player name from an MPRIS bus name, e.g.
/// `org.mpris.MediaPlayer2.spotify` -> `spotify`,
/// `org.mpris.MediaPlayer2.firefox.instance_1_42` -> `firefox`.
pub fn player_name_from_bus(bus_name: &str) -> String {
    let rest = bus_name.strip_prefix(MPRIS_PREFIX).unwrap_or(bus_name);
    rest.split('.').next().unwrap_or(rest).to_string()
}

/// Choose the most relevant player snapshot: `Playing` > `Paused` > `Stopped`.
pub fn select_best_player(players: Vec<MediaSnapshot>) -> MediaSnapshot {
    let rank = |state: &str| match state {
        "Playing" => 0,
        "Paused" => 1,
        "Stopped" => 2,
        _ => 3,
    };
    players
        .into_iter()
        .min_by_key(|p| rank(&p.state))
        .unwrap_or_else(MediaSnapshot::idle)
}

/// Extract `title`, `artist`, and `album` from an MPRIS `Metadata` map.
pub fn parse_mpris_metadata(
    meta: &HashMap<String, OwnedValue>,
) -> (Option<String>, Option<String>, Option<String>) {
    let title = meta
        .get("xesam:title")
        .and_then(|v| <&str>::try_from(v).ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);

    let artist = meta.get("xesam:artist").and_then(|v| {
        if let Ok(arr) = <&zbus::zvariant::Array>::try_from(v) {
            let joined = arr
                .iter()
                .filter_map(|item| <&str>::try_from(item).ok())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join(", ");
            (!joined.is_empty()).then_some(joined)
        } else if let Ok(single) = <&str>::try_from(v) {
            let trimmed = single.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_string())
        } else {
            None
        }
    });

    let album = meta
        .get("xesam:album")
        .and_then(|v| <&str>::try_from(v).ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);

    (title, artist, album)
}

pub async fn discover_mpris_names(bus: &Connection) -> Vec<String> {
    let Ok(dbus) = DBusProxy::new(bus).await else {
        return Vec::new();
    };
    let Ok(names) = dbus.list_names().await else {
        return Vec::new();
    };
    names
        .into_iter()
        .map(|n| n.to_string())
        .filter(|n| n.starts_with(MPRIS_PREFIX))
        .collect()
}

pub async fn poll_mpris(bus: &Connection) -> MediaSnapshot {
    let names = discover_mpris_names(bus).await;
    let mut snapshots = Vec::new();

    for bus_name in names {
        let Ok(dest) = BusName::try_from(bus_name.clone()) else {
            continue;
        };
        let Ok(builder) = MprisPlayerProxy::builder(bus).destination(dest) else {
            continue;
        };
        let Ok(builder) = builder.path(MPRIS_PATH) else {
            continue;
        };
        let Ok(proxy) = builder.build().await else {
            continue;
        };
        let state = proxy
            .playback_status()
            .await
            .unwrap_or_else(|_| "Stopped".to_string());
        let (title, artist, album) = match proxy.metadata().await {
            Ok(meta) => parse_mpris_metadata(&meta),
            Err(_) => (None, None, None),
        };
        snapshots.push(MediaSnapshot {
            player: player_name_from_bus(&bus_name),
            bus_name,
            state,
            title,
            artist,
            album,
        });
    }

    select_best_player(snapshots)
}

#[derive(Debug, Clone, Copy)]
pub enum MprisAction {
    PlayPause,
    Next,
    Previous,
}

pub async fn send_mpris_action(bus: &Connection, action: MprisAction) -> anyhow::Result<()> {
    let active = poll_mpris(bus).await;
    if active.bus_name.is_empty() {
        anyhow::bail!("no active MPRIS media player found");
    }
    let dest = BusName::try_from(active.bus_name.clone())?;
    let proxy = MprisPlayerProxy::builder(bus)
        .destination(dest)?
        .path(MPRIS_PATH)?
        .build()
        .await?;
    match action {
        MprisAction::PlayPause => proxy.play_pause().await?,
        MprisAction::Next => proxy.next().await?,
        MprisAction::Previous => proxy.previous().await?,
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use zbus::zvariant::Value;

    #[test]
    fn player_name_strips_mpris_prefix_and_instance() {
        assert_eq!(
            player_name_from_bus("org.mpris.MediaPlayer2.spotify"),
            "spotify"
        );
        assert_eq!(
            player_name_from_bus("org.mpris.MediaPlayer2.firefox.instance_1_1234"),
            "firefox"
        );
    }

    #[test]
    fn select_best_player_prefers_playing_then_paused_then_stopped() {
        let stopped = MediaSnapshot {
            bus_name: "org.mpris.MediaPlayer2.vlc".into(),
            player: "vlc".into(),
            state: "Stopped".into(),
            title: None,
            artist: None,
            album: None,
        };
        let paused = MediaSnapshot {
            bus_name: "org.mpris.MediaPlayer2.firefox".into(),
            player: "firefox".into(),
            state: "Paused".into(),
            title: Some("Video".into()),
            artist: None,
            album: None,
        };
        let playing = MediaSnapshot {
            bus_name: "org.mpris.MediaPlayer2.spotify".into(),
            player: "spotify".into(),
            state: "Playing".into(),
            title: Some("Track".into()),
            artist: Some("Artist".into()),
            album: Some("Album".into()),
        };

        assert_eq!(
            select_best_player(vec![stopped.clone(), paused.clone(), playing.clone()]).player,
            "spotify"
        );
        assert_eq!(
            select_best_player(vec![stopped.clone(), paused.clone()]).player,
            "firefox"
        );
        assert_eq!(select_best_player(vec![]).state, "Idle");
    }

    #[test]
    fn parse_mpris_metadata_extracts_fields() {
        let mut meta = HashMap::new();
        meta.insert(
            "xesam:title".to_string(),
            OwnedValue::try_from(Value::from("Paranoid Android")).unwrap(),
        );
        meta.insert(
            "xesam:artist".to_string(),
            OwnedValue::try_from(Value::from(vec!["Radiohead".to_string()])).unwrap(),
        );
        meta.insert(
            "xesam:album".to_string(),
            OwnedValue::try_from(Value::from("OK Computer")).unwrap(),
        );

        let (title, artist, album) = parse_mpris_metadata(&meta);
        assert_eq!(title.as_deref(), Some("Paranoid Android"));
        assert_eq!(artist.as_deref(), Some("Radiohead"));
        assert_eq!(album.as_deref(), Some("OK Computer"));
    }

    #[test]
    fn idle_attributes_have_null_fields() {
        let attrs = MediaSnapshot::idle().attributes_json();
        assert_eq!(
            attrs,
            json!({
                "title": null,
                "artist": null,
                "album": null,
                "player": null,
            })
        );
    }
}
