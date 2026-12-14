use std::path::{Path, PathBuf};
use tokio::process::Command;

/// Scan `<proc_root>/<pid>/fd/*` symlinks for open `/dev/video*` handles,
/// ignoring `self_pid`. Pure filesystem helper so unit tests can exercise it
/// against a fake `/proc` tree in a tempdir.
pub fn scan_proc_for_video_fds(proc_root: &Path, self_pid: u32) -> bool {
    let Ok(entries) = std::fs::read_dir(proc_root) else {
        return false;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        let Ok(pid) = name_str.parse::<u32>() else {
            continue;
        };
        if pid == self_pid {
            continue;
        }
        let fd_dir = entry.path().join("fd");
        let Ok(fds) = std::fs::read_dir(fd_dir) else {
            continue;
        };
        for fd in fds.flatten() {
            if let Ok(target) = std::fs::read_link(fd.path()) {
                if let Some(target_str) = target.to_str() {
                    if target_str.starts_with("/dev/video") {
                        return true;
                    }
                }
            }
        }
    }
    false
}

/// Parse `pactl list short source-outputs` stdout and return `true` if any
/// active audio capture stream is present.
pub fn parse_pactl_source_outputs(stdout: &str) -> bool {
    stdout.lines().any(|line| {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return false;
        }
        // Standard `pactl list short source-outputs` format:
        // `<id>\t<source>\t<client>\t<driver>\t<sample-spec>`
        trimmed.split_whitespace().count() >= 2
    })
}

/// Parse `pw-dump` JSON output and return `true` if any PipeWire audio input
/// stream (`Stream/Input/Audio`) is currently in the `"running"` state.
pub fn parse_pw_dump_mic_in_use(json: &str) -> bool {
    parse_pw_dump_running_media_class(json, |class| class == "Stream/Input/Audio")
}

/// Parse `pw-dump` JSON output and return `true` if any PipeWire video capture
/// stream or camera source (`Stream/Input/Video` or `Video/Source`) is in the
/// `"running"` state.
pub fn parse_pw_dump_video_in_use(json: &str) -> bool {
    parse_pw_dump_running_media_class(json, |class| {
        class == "Stream/Input/Video" || class == "Video/Source"
    })
}

fn parse_pw_dump_running_media_class<F>(json: &str, matches_class: F) -> bool
where
    F: Fn(&str) -> bool,
{
    let Ok(val) = serde_json::from_str::<serde_json::Value>(json) else {
        return false;
    };
    let Some(items) = val.as_array() else {
        return false;
    };
    items.iter().any(|item| {
        if item.get("type").and_then(|t| t.as_str()) != Some("PipeWire:Interface:Node") {
            return false;
        }
        let Some(info) = item.get("info") else {
            return false;
        };
        let running = info
            .get("state")
            .and_then(|s| s.as_str())
            .is_some_and(|s| s.eq_ignore_ascii_case("running"));
        if !running {
            return false;
        }
        info.get("props")
            .and_then(|p| p.get("media.class"))
            .and_then(|c| c.as_str())
            .is_some_and(&matches_class)
    })
}

/// Poll whether a webcam is currently in use via `/proc/*/fd` and (if
/// available) `pw-dump`.
pub async fn poll_webcam_in_use(pw_dump_bin: Option<&PathBuf>) -> bool {
    let self_pid = std::process::id();
    let proc_hit = tokio::task::spawn_blocking(move || {
        scan_proc_for_video_fds(Path::new("/proc"), self_pid)
    })
    .await
    .unwrap_or(false);
    if proc_hit {
        return true;
    }
    if let Some(bin) = pw_dump_bin {
        if let Ok(out) = Command::new(bin).output().await {
            if out.status.success() {
                let text = String::from_utf8_lossy(&out.stdout);
                if parse_pw_dump_video_in_use(&text) {
                    return true;
                }
            }
        }
    }
    false
}

/// Poll whether a microphone is currently in use via `pactl` or `pw-dump`.
pub async fn poll_microphone_in_use(
    pactl_bin: Option<&PathBuf>,
    pw_dump_bin: Option<&PathBuf>,
) -> bool {
    if let Some(bin) = pactl_bin {
        if let Ok(out) = Command::new(bin)
            .args(["list", "short", "source-outputs"])
            .output()
            .await
        {
            if out.status.success() {
                let text = String::from_utf8_lossy(&out.stdout);
                return parse_pactl_source_outputs(&text);
            }
        }
    }
    if let Some(bin) = pw_dump_bin {
        if let Ok(out) = Command::new(bin).output().await {
            if out.status.success() {
                let text = String::from_utf8_lossy(&out.stdout);
                return parse_pw_dump_mic_in_use(&text);
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn scan_proc_detects_video_fd_and_ignores_self_pid() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        // Own PID holds /dev/video0 -> must be ignored.
        let self_fd = dir.path().join("1000/fd");
        std::fs::create_dir_all(&self_fd).unwrap();
        symlink("/dev/video0", self_fd.join("3")).unwrap();
        assert!(!scan_proc_for_video_fds(dir.path(), 1000));

        // Another PID holds /dev/null -> still false.
        let other_fd = dir.path().join("2000/fd");
        std::fs::create_dir_all(&other_fd).unwrap();
        symlink("/dev/null", other_fd.join("0")).unwrap();
        assert!(!scan_proc_for_video_fds(dir.path(), 1000));

        // Another PID opens /dev/video2 -> true.
        symlink("/dev/video2", other_fd.join("7")).unwrap();
        assert!(scan_proc_for_video_fds(dir.path(), 1000));
    }

    #[test]
    fn parse_pactl_source_outputs_handles_empty_and_active() {
        assert!(!parse_pactl_source_outputs(""));
        assert!(!parse_pactl_source_outputs("   \n\n"));
        assert!(parse_pactl_source_outputs(
            "42\t1\t39\tPipeWire\tfloat32le 2ch 48000Hz\n"
        ));
    }

    #[test]
    fn parse_pw_dump_detects_running_mic_and_video() {
        let sample = r#"[
            {
                "id": 51,
                "type": "PipeWire:Interface:Node",
                "info": {
                    "state": "idle",
                    "props": { "media.class": "Stream/Input/Audio" }
                }
            },
            {
                "id": 52,
                "type": "PipeWire:Interface:Node",
                "info": {
                    "state": "running",
                    "props": { "media.class": "Stream/Input/Audio" }
                }
            },
            {
                "id": 60,
                "type": "PipeWire:Interface:Node",
                "info": {
                    "state": "running",
                    "props": { "media.class": "Video/Source" }
                }
            }
        ]"#;
        assert!(parse_pw_dump_mic_in_use(sample));
        assert!(parse_pw_dump_video_in_use(sample));

        let idle_only = r#"[
            {
                "id": 51,
                "type": "PipeWire:Interface:Node",
                "info": {
                    "state": "suspended",
                    "props": { "media.class": "Stream/Input/Audio" }
                }
            }
        ]"#;
        assert!(!parse_pw_dump_mic_in_use(idle_only));
        assert!(!parse_pw_dump_video_in_use(idle_only));
    }
}
