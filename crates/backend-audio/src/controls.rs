use std::path::PathBuf;
use tokio::process::Command;

#[derive(Debug, Clone)]
pub enum AudioTool {
    Wpctl(PathBuf),
    Pactl(PathBuf),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioSink {
    /// Backend-specific identifier (`wpctl` numeric node ID or `pactl` sink name).
    pub id: String,
    /// Human-readable option shown in Home Assistant's `select` entity.
    pub name: String,
    pub is_default: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VolumeState {
    pub percent: u8,
    pub muted: bool,
}

/// Parse `wpctl get-volume @DEFAULT_AUDIO_SINK@` output, e.g.:
/// `Volume: 0.45` or `Volume: 0.45 [MUTED]`.
pub fn parse_wpctl_volume(stdout: &str) -> Option<VolumeState> {
    let trimmed = stdout.trim();
    let rest = trimmed.strip_prefix("Volume:")?.trim();
    let muted = rest.contains("[MUTED]");
    let num_str = rest.split_whitespace().next()?;
    let raw: f64 = num_str.parse().ok()?;
    let percent = (raw * 100.0).round().clamp(0.0, 100.0) as u8;
    Some(VolumeState { percent, muted })
}

/// Parse `wpctl status` output and extract audio sinks under `Audio` -> `Sinks:`.
pub fn parse_wpctl_sinks(stdout: &str) -> Vec<AudioSink> {
    let mut sinks = Vec::new();
    let mut in_audio = false;
    let mut in_sinks = false;

    for raw_line in stdout.lines() {
        let trimmed = raw_line.trim();
        if trimmed == "Audio" {
            in_audio = true;
            in_sinks = false;
            continue;
        }
        if in_audio && (trimmed == "Video" || trimmed == "Settings") {
            break;
        }
        if !in_audio {
            continue;
        }

        // Strip box-drawing prefixes (`├`, `│`, `└`, `─`).
        let cleaned = raw_line
            .trim_start_matches(|c: char| {
                c.is_whitespace() || matches!(c, '│' | '├' | '└' | '─')
            })
            .trim();

        if cleaned.starts_with("Sinks:") {
            in_sinks = true;
            continue;
        }
        if in_sinks {
            if cleaned.is_empty() || cleaned.ends_with(':') {
                in_sinks = false;
                continue;
            }
            let (is_default, after_star) = match cleaned.strip_prefix('*') {
                Some(rest) => (true, rest.trim()),
                None => (false, cleaned),
            };
            let Some((id_part, rest)) = after_star.split_once('.') else {
                continue;
            };
            let id = id_part.trim();
            if id.is_empty() || !id.chars().all(|c| c.is_ascii_digit()) {
                continue;
            }
            // Strip trailing `[vol: 0.45]` metadata if present.
            let name = match rest.find("[vol:") {
                Some(idx) => rest[..idx].trim(),
                None => rest.trim(),
            };
            if !name.is_empty() {
                sinks.push(AudioSink {
                    id: id.to_string(),
                    name: name.to_string(),
                    is_default,
                });
            }
        }
    }

    sinks
}

/// Parse `pactl get-sink-volume @DEFAULT_SINK@` output, e.g.:
/// `Volume: front-left: 32768 /  50% / -18.06 dB,   front-right: 32768 /  50% / -18.06 dB`.
pub fn parse_pactl_volume(stdout: &str) -> Option<u8> {
    for token in stdout.split_whitespace() {
        if let Some(num) = token.strip_suffix('%') {
            if let Ok(pct) = num.parse::<u32>() {
                return Some(pct.min(100) as u8);
            }
        }
    }
    None
}

/// Parse `pactl get-sink-mute @DEFAULT_SINK@` output, e.g. `Mute: yes`.
pub fn parse_pactl_mute(stdout: &str) -> Option<bool> {
    let trimmed = stdout.trim();
    let val = trimmed.strip_prefix("Mute:")?.trim();
    match val {
        "yes" => Some(true),
        "no" => Some(false),
        _ => None,
    }
}

/// Parse `pactl list short sinks` output combined with the default sink name.
pub fn parse_pactl_sinks(stdout: &str, default_sink: Option<&str>) -> Vec<AudioSink> {
    let mut sinks = Vec::new();
    for line in stdout.lines() {
        let mut cols = line.split('\t');
        let Some(_idx) = cols.next() else {
            continue;
        };
        let Some(name) = cols.next() else {
            continue;
        };
        let name = name.trim();
        if name.is_empty() {
            continue;
        }
        sinks.push(AudioSink {
            id: name.to_string(),
            name: name.to_string(),
            is_default: default_sink.is_some_and(|d| d == name),
        });
    }
    sinks
}

impl AudioTool {
    pub async fn get_volume(&self) -> Option<VolumeState> {
        match self {
            AudioTool::Wpctl(bin) => {
                let out = Command::new(bin)
                    .args(["get-volume", "@DEFAULT_AUDIO_SINK@"])
                    .output()
                    .await
                    .ok()?;
                if !out.status.success() {
                    return None;
                }
                parse_wpctl_volume(&String::from_utf8_lossy(&out.stdout))
            }
            AudioTool::Pactl(bin) => {
                let vol_out = Command::new(bin)
                    .args(["get-sink-volume", "@DEFAULT_SINK@"])
                    .output()
                    .await
                    .ok()?;
                let mute_out = Command::new(bin)
                    .args(["get-sink-mute", "@DEFAULT_SINK@"])
                    .output()
                    .await
                    .ok()?;
                if !vol_out.status.success() || !mute_out.status.success() {
                    return None;
                }
                let percent = parse_pactl_volume(&String::from_utf8_lossy(&vol_out.stdout))?;
                let muted = parse_pactl_mute(&String::from_utf8_lossy(&mute_out.stdout))?;
                Some(VolumeState { percent, muted })
            }
        }
    }

    pub async fn list_sinks(&self) -> Vec<AudioSink> {
        match self {
            AudioTool::Wpctl(bin) => {
                let Ok(out) = Command::new(bin).arg("status").output().await else {
                    return Vec::new();
                };
                if !out.status.success() {
                    return Vec::new();
                }
                parse_wpctl_sinks(&String::from_utf8_lossy(&out.stdout))
            }
            AudioTool::Pactl(bin) => {
                let Ok(sinks_out) = Command::new(bin)
                    .args(["list", "short", "sinks"])
                    .output()
                    .await
                else {
                    return Vec::new();
                };
                if !sinks_out.status.success() {
                    return Vec::new();
                }
                let default_name = Command::new(bin)
                    .arg("get-default-sink")
                    .output()
                    .await
                    .ok()
                    .filter(|o| o.status.success())
                    .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string());
                parse_pactl_sinks(
                    &String::from_utf8_lossy(&sinks_out.stdout),
                    default_name.as_deref(),
                )
            }
        }
    }

    pub async fn set_volume(&self, percent: u8) -> anyhow::Result<()> {
        let clamped = percent.min(100);
        let pct_arg = format!("{clamped}%");
        let status = match self {
            AudioTool::Wpctl(bin) => {
                Command::new(bin)
                    .args(["set-volume", "@DEFAULT_AUDIO_SINK@", &pct_arg])
                    .status()
                    .await?
            }
            AudioTool::Pactl(bin) => {
                Command::new(bin)
                    .args(["set-sink-volume", "@DEFAULT_SINK@", &pct_arg])
                    .status()
                    .await?
            }
        };
        if !status.success() {
            anyhow::bail!("setting audio volume to {pct_arg} failed with {status}");
        }
        Ok(())
    }

    pub async fn set_muted(&self, muted: bool) -> anyhow::Result<()> {
        let arg = if muted { "1" } else { "0" };
        let status = match self {
            AudioTool::Wpctl(bin) => {
                Command::new(bin)
                    .args(["set-mute", "@DEFAULT_AUDIO_SINK@", arg])
                    .status()
                    .await?
            }
            AudioTool::Pactl(bin) => {
                Command::new(bin)
                    .args(["set-sink-mute", "@DEFAULT_SINK@", arg])
                    .status()
                    .await?
            }
        };
        if !status.success() {
            anyhow::bail!("setting audio mute to {muted} failed with {status}");
        }
        Ok(())
    }

    pub async fn set_default_sink(&self, sink_name: &str) -> anyhow::Result<()> {
        let sinks = self.list_sinks().await;
        let sink = sinks
            .iter()
            .find(|s| s.name == sink_name || s.id == sink_name)
            .ok_or_else(|| anyhow::anyhow!("audio sink not found: {sink_name:?}"))?;

        let status = match self {
            AudioTool::Wpctl(bin) => {
                Command::new(bin)
                    .args(["set-default", &sink.id])
                    .status()
                    .await?
            }
            AudioTool::Pactl(bin) => {
                Command::new(bin)
                    .args(["set-default-sink", &sink.id])
                    .status()
                    .await?
            }
        };
        if !status.success() {
            anyhow::bail!("setting default audio sink to {sink_name:?} failed with {status}");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_wpctl_volume_handles_normal_and_muted() {
        assert_eq!(
            parse_wpctl_volume("Volume: 0.45\n"),
            Some(VolumeState {
                percent: 45,
                muted: false
            })
        );
        assert_eq!(
            parse_wpctl_volume("Volume: 0.00 [MUTED]\n"),
            Some(VolumeState {
                percent: 0,
                muted: true
            })
        );
        assert_eq!(
            parse_wpctl_volume("Volume: 1.25\n"),
            Some(VolumeState {
                percent: 100,
                muted: false
            })
        );
        assert_eq!(parse_wpctl_volume("not a volume line"), None);
    }

    #[test]
    fn parse_wpctl_sinks_extracts_default_and_names() {
        let sample = "\
PipeWire 'pipewire-0' [1.2.0]
 └─ Clients:
        32. WirePlumber

Audio
 ├─ Devices:
 │      44. Built-in Audio
 ├─ Sinks:
 │  *   47. Built-in Audio Analog Stereo        [vol: 0.45]
 │      52. USB-C Dock Headphones               [vol: 0.80 MUTED]
 ├─ Sources:
 │  *   48. Built-in Audio Microphone           [vol: 1.00]

Video
 ├─ Sinks:
 │      99. Virtual Camera
";
        let sinks = parse_wpctl_sinks(sample);
        assert_eq!(
            sinks,
            vec![
                AudioSink {
                    id: "47".to_string(),
                    name: "Built-in Audio Analog Stereo".to_string(),
                    is_default: true,
                },
                AudioSink {
                    id: "52".to_string(),
                    name: "USB-C Dock Headphones".to_string(),
                    is_default: false,
                },
            ]
        );
    }

    #[test]
    fn parse_pactl_volume_and_mute() {
        assert_eq!(
            parse_pactl_volume(
                "Volume: front-left: 32768 /  50% / -18.06 dB,   front-right: 32768 /  50% / -18.06 dB\n"
            ),
            Some(50)
        );
        assert_eq!(parse_pactl_volume("Volume: mono: 98304 / 150%"), Some(100));
        assert_eq!(parse_pactl_mute("Mute: yes\n"), Some(true));
        assert_eq!(parse_pactl_mute("Mute: no\n"), Some(false));
        assert_eq!(parse_pactl_mute("Mute: maybe"), None);
    }

    #[test]
    fn parse_pactl_sinks_marks_default() {
        let sample = "47\talsa_output.pci-0000_00_1f.3.analog-stereo\tPipeWire\tfloat32le\tRUNNING\n\
                      52\talsa_output.usb-dock.analog-stereo\tPipeWire\tfloat32le\tSUSPENDED\n";
        let sinks = parse_pactl_sinks(
            sample,
            Some("alsa_output.usb-dock.analog-stereo"),
        );
        assert_eq!(sinks.len(), 2);
        assert!(!sinks[0].is_default);
        assert!(sinks[1].is_default);
        assert_eq!(sinks[1].name, "alsa_output.usb-dock.analog-stereo");
    }
}
