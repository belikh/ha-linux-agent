pub mod controls;
pub mod mpris;
pub mod privacy;

use std::path::PathBuf;

use async_trait::async_trait;
use controls::AudioTool;
use ha_agent_core::config::AudioBackendConfig;
use ha_agent_core::model::{CommandDescriptor, SensorDescriptor, SensorState};
use ha_agent_core::util::which_in_path;
use ha_agent_core::{CommandBackend, SensorBackend};
use mpris::{poll_mpris, send_mpris_action, MprisAction};
use privacy::{poll_microphone_in_use, poll_webcam_in_use};
use tracing::warn;
use zbus::Connection;

/// Desktop audio, privacy (webcam/microphone), and native D-Bus MPRIS backend.
pub struct AudioBackend {
    config: AudioBackendConfig,
    audio_tool: Option<AudioTool>,
    pactl_bin: Option<PathBuf>,
    pw_dump_bin: Option<PathBuf>,
    initial_sinks: Vec<String>,
    session_bus: Option<Connection>,
}

impl AudioBackend {
    /// Quick synchronous availability check: true if any audio/PipeWire CLI or
    /// session D-Bus is present.
    pub fn detect() -> bool {
        which_in_path("wpctl").is_some()
            || which_in_path("pactl").is_some()
            || which_in_path("pw-dump").is_some()
            || std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_some()
    }

    pub async fn new(config: AudioBackendConfig) -> Self {
        let wpctl_bin = which_in_path("wpctl");
        let pactl_bin = which_in_path("pactl");
        let pw_dump_bin = which_in_path("pw-dump");

        let audio_tool = if let Some(wpctl) = wpctl_bin {
            Some(AudioTool::Wpctl(wpctl))
        } else {
            pactl_bin.clone().map(AudioTool::Pactl)
        };

        let initial_sinks = if config.controls {
            match &audio_tool {
                Some(tool) => tool
                    .list_sinks()
                    .await
                    .into_iter()
                    .map(|s| s.name)
                    .collect(),
                None => Vec::new(),
            }
        } else {
            Vec::new()
        };

        let session_bus = if config.mpris {
            match Connection::session().await {
                Ok(c) => Some(c),
                Err(e) => {
                    warn!("audio backend: no session bus, MPRIS disabled: {e}");
                    None
                }
            }
        } else {
            None
        };

        Self {
            config,
            audio_tool,
            pactl_bin,
            pw_dump_bin,
            initial_sinks,
            session_bus,
        }
    }

    /// Returns `true` if this backend has at least one sensor or command to
    /// expose.
    pub fn is_available(&self) -> bool {
        !self.sensors().is_empty() || !self.commands().is_empty()
    }
}

#[async_trait]
impl SensorBackend for AudioBackend {
    fn id(&self) -> &str {
        "audio"
    }

    fn sensors(&self) -> Vec<SensorDescriptor> {
        let mut sensors = Vec::new();
        if self.config.privacy {
            sensors.push(
                SensorDescriptor::binary_sensor("webcam_in_use", "Webcam In Use")
                    .with_icon("mdi:webcam"),
            );
            sensors.push(
                SensorDescriptor::binary_sensor("microphone_in_use", "Microphone In Use")
                    .with_icon("mdi:microphone"),
            );
        }
        if self.config.mpris && self.session_bus.is_some() {
            sensors.push(
                SensorDescriptor::sensor("media_state", "Media State")
                    .with_icon("mdi:play-pause")
                    .with_json_attributes_key("media_attributes"),
            );
            sensors.push(
                SensorDescriptor::sensor("media_title", "Media Title")
                    .with_entity_category("diagnostic")
                    .with_icon("mdi:music-note"),
            );
        }
        sensors
    }

    async fn poll(&self) -> Vec<SensorState> {
        let mut out = Vec::new();

        if self.config.privacy {
            let webcam = poll_webcam_in_use(self.pw_dump_bin.as_ref()).await;
            let mic =
                poll_microphone_in_use(self.pactl_bin.as_ref(), self.pw_dump_bin.as_ref()).await;
            out.push(SensorState::binary("webcam_in_use", webcam));
            out.push(SensorState::binary("microphone_in_use", mic));
        }

        if self.config.controls {
            if let Some(tool) = &self.audio_tool {
                if let Some(vol) = tool.get_volume().await {
                    out.push(SensorState::new("audio_volume", vol.percent));
                    out.push(SensorState::binary("audio_muted", vol.muted));
                }
                if !self.initial_sinks.is_empty() {
                    let sinks = tool.list_sinks().await;
                    if let Some(active) = sinks.into_iter().find(|s| s.is_default) {
                        out.push(SensorState::new("audio_output", active.name));
                    }
                }
            }
        }

        if self.config.mpris {
            if let Some(bus) = &self.session_bus {
                let snap = poll_mpris(bus).await;
                out.push(SensorState::new("media_state", snap.state.clone()));
                out.push(SensorState::new(
                    "media_title",
                    snap.title.clone().unwrap_or_default(),
                ));
                out.push(SensorState::new("media_attributes", snap.attributes_json()));
            }
        }

        out
    }
}

#[async_trait]
impl CommandBackend for AudioBackend {
    fn id(&self) -> &str {
        "audio"
    }

    fn commands(&self) -> Vec<CommandDescriptor> {
        let mut cmds = Vec::new();
        if self.config.controls && self.audio_tool.is_some() {
            cmds.push(
                CommandDescriptor::number("audio_volume", "Audio Volume", 0.0, 100.0)
                    .with_step(1.0)
                    .with_unit("%")
                    .with_icon("mdi:volume-high"),
            );
            cmds.push(
                CommandDescriptor::switch("audio_muted", "Audio Muted").with_icon("mdi:volume-mute"),
            );
            if !self.initial_sinks.is_empty() {
                cmds.push(
                    CommandDescriptor::select(
                        "audio_output",
                        "Audio Output",
                        self.initial_sinks.clone(),
                    )
                    .with_icon("mdi:audio-video"),
                );
            }
        }
        if self.config.mpris && self.session_bus.is_some() {
            cmds.push(
                CommandDescriptor::button("media_play_pause", "Media Play/Pause")
                    .with_icon("mdi:play-pause"),
            );
            cmds.push(
                CommandDescriptor::button("media_next", "Media Next").with_icon("mdi:skip-next"),
            );
            cmds.push(
                CommandDescriptor::button("media_previous", "Media Previous")
                    .with_icon("mdi:skip-previous"),
            );
        }
        cmds
    }

    async fn handle(&self, command_id: &str, payload: &str) -> anyhow::Result<()> {
        match command_id {
            "audio_volume" => {
                let tool = self
                    .audio_tool
                    .as_ref()
                    .ok_or_else(|| anyhow::anyhow!("no audio control tool available"))?;
                let val: f64 = payload
                    .trim()
                    .parse()
                    .map_err(|e| anyhow::anyhow!("invalid audio_volume payload {payload:?}: {e}"))?;
                let pct = val.round().clamp(0.0, 100.0) as u8;
                tool.set_volume(pct).await
            }
            "audio_muted" => {
                let tool = self
                    .audio_tool
                    .as_ref()
                    .ok_or_else(|| anyhow::anyhow!("no audio control tool available"))?;
                let muted = parse_bool_payload(payload)
                    .ok_or_else(|| anyhow::anyhow!("invalid audio_muted payload: {payload:?}"))?;
                tool.set_muted(muted).await
            }
            "audio_output" => {
                let tool = self
                    .audio_tool
                    .as_ref()
                    .ok_or_else(|| anyhow::anyhow!("no audio control tool available"))?;
                tool.set_default_sink(payload.trim()).await
            }
            "media_play_pause" => {
                let bus = self
                    .session_bus
                    .as_ref()
                    .ok_or_else(|| anyhow::anyhow!("no session bus available for MPRIS"))?;
                send_mpris_action(bus, MprisAction::PlayPause).await
            }
            "media_next" => {
                let bus = self
                    .session_bus
                    .as_ref()
                    .ok_or_else(|| anyhow::anyhow!("no session bus available for MPRIS"))?;
                send_mpris_action(bus, MprisAction::Next).await
            }
            "media_previous" => {
                let bus = self
                    .session_bus
                    .as_ref()
                    .ok_or_else(|| anyhow::anyhow!("no session bus available for MPRIS"))?;
                send_mpris_action(bus, MprisAction::Previous).await
            }
            other => Err(anyhow::anyhow!("unknown audio command: {other}")),
        }
    }
}

fn parse_bool_payload(payload: &str) -> Option<bool> {
    match payload.trim().to_ascii_lowercase().as_str() {
        "on" | "true" | "1" => Some(true),
        "off" | "false" | "0" => Some(false),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn disabled_sections_expose_no_entities() {
        let backend = AudioBackend::new(AudioBackendConfig {
            enable: true,
            privacy: false,
            controls: false,
            mpris: false,
        })
        .await;
        assert!(backend.sensors().is_empty());
        assert!(backend.commands().is_empty());
        assert!(!backend.is_available());
    }

    #[tokio::test]
    async fn privacy_sensors_have_expected_ids_and_icons() {
        let backend = AudioBackend::new(AudioBackendConfig {
            enable: true,
            privacy: true,
            controls: false,
            mpris: false,
        })
        .await;
        let sensors = backend.sensors();
        let webcam = sensors.iter().find(|s| s.id == "webcam_in_use").unwrap();
        assert_eq!(webcam.icon.as_deref(), Some("mdi:webcam"));
        let mic = sensors.iter().find(|s| s.id == "microphone_in_use").unwrap();
        assert_eq!(mic.icon.as_deref(), Some("mdi:microphone"));
    }

    #[tokio::test]
    async fn no_id_collisions_between_sensors_and_commands() {
        let backend = AudioBackend::new(AudioBackendConfig::default()).await;
        let sensor_ids: std::collections::HashSet<_> =
            backend.sensors().into_iter().map(|s| s.id).collect();
        for cmd in backend.commands() {
            assert!(
                !sensor_ids.contains(&cmd.id),
                "command id {} collides with a sensor id",
                cmd.id
            );
        }
    }
}
