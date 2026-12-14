//! Remote control of systemd units as HA entities, with mutual-exclusion
//! groups — implements ROADMAP.md's "Layer 1 — session switch".
//!
//! **Three shapes, depending on the profile:**
//! - A plain ungrouped profile (no `group`, no `backlight`) is one
//!   self-reporting `switch` — its live state is read back from the shared
//!   state topic via `value_template`, so there's no separate `binary_sensor`
//!   duplicating the same concept.
//! - Profiles sharing a `group` (they occupy the same physical resource,
//!   e.g. the display: kiosk vs. gaming mode) collapse into ONE `select`
//!   entity per group, whose options are the member profiles' names plus
//!   `GROUP_NONE_OPTION` (`"None"`), and whose state is whichever one is
//!   actually active. Picking an option best-effort-stops every other member
//!   of the group, then starts the chosen unit.
//! - A profile with `backlight` set (a `/sys/class/backlight/<device>`
//!   name, or `""` to auto-detect) is exposed as a dimmable `light` instead
//!   of a plain switch: on/off still goes through the profile's own unit
//!   (start/stop), brightness reads/writes sysfs directly, scaled from HA's
//!   0-255 with proper rounding and blanking/restore on OFF/ON.

use async_trait::async_trait;
use ha_agent_core::model::{CommandDescriptor, SensorDescriptor, SensorState};
use ha_agent_core::{CommandBackend, SensorBackend};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use tokio::process::Command;
use tracing::warn;

/// The group `select`'s option for "no member of this group is running".
///
/// Must be a real, listed option rather than an empty payload: HA's MQTT
/// `select` ignores empty payloads, which previously left the entity stuck
/// displaying the previous session during transitions or when all units were
/// stopped.
pub const GROUP_NONE_OPTION: &str = "None";

/// Whether a profile's unit is a user unit (`systemctl --user ...`) or a
/// system unit (plain `systemctl ...`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum UnitScope {
    User,
    System,
}

/// One configured "app profile" — a named systemd unit this backend can
/// start/stop/poll on HA's behalf.
#[derive(Debug, Clone, serde::Deserialize)]
pub struct LauncherProfile {
    /// Stable id, used to derive the MQTT entity/command ids. This is also
    /// the allowlist: only ids present in config are ever passed to
    /// `systemctl`, so no free-form unit name can arrive over MQTT.
    pub id: String,
    /// HA-facing display name.
    pub name: String,
    /// systemd unit name, e.g. "gamescope-session.service".
    pub unit: String,
    /// User or System scope — picks `systemctl --user` vs plain `systemctl`.
    pub scope: UnitScope,
    /// Profiles sharing a group are mutually exclusive: picking one first
    /// best-effort-stops every other member of the same group.
    pub group: Option<String>,
    /// Optional mdi icon override; defaults to "mdi:application" when unset.
    pub icon: Option<String>,
    /// When set, this profile is exposed as a dimmable `light` instead of a
    /// plain `switch`. Empty string auto-detects the first backlight device.
    pub backlight: Option<String>,
}

impl LauncherProfile {
    fn switch_id(&self) -> String {
        format!("launcher_{}", self.id)
    }

    fn sensor_id(&self) -> String {
        format!("launcher_{}_active", self.id)
    }

    fn light_brightness_id(&self) -> String {
        format!("{}_brightness", self.switch_id())
    }

    fn backlight_path(&self) -> Option<PathBuf> {
        let device = self.backlight.as_ref()?;
        if device.is_empty() {
            fs::read_dir("/sys/class/backlight")
                .ok()?
                .find_map(|e| e.ok().map(|e| e.path()))
        } else {
            let p = PathBuf::from("/sys/class/backlight").join(device);
            p.exists().then_some(p)
        }
    }

    fn read_backlight(path: &Path) -> Option<(u32, u32)> {
        let cur = fs::read_to_string(path.join("brightness"))
            .ok()?
            .trim()
            .parse()
            .ok()?;
        let max = fs::read_to_string(path.join("max_brightness"))
            .ok()?
            .trim()
            .parse()
            .ok()?;
        Some((cur, max))
    }

    /// Scales a raw sysfs brightness up to HA's 0-255 range, rounding rather
    /// than truncating so slider round-trips do not drift downward.
    fn scale_to_255(raw: u32, max: u32) -> u32 {
        if max == 0 {
            return 0;
        }
        ((raw as u64 * 255 + max as u64 / 2) / max as u64) as u32
    }

    /// Inverse of `scale_to_255`, with rounding.
    fn scale_from_255(b255: u64, max: u32) -> u32 {
        ((b255.min(255) * max as u64 + 127) / 255) as u32
    }

    /// Writes a raw (unscaled) brightness value. Deliberately brightness
    /// only, never `bl_power` (which cuts power to shared touch-digitiser
    /// rails on some kiosk panels).
    fn write_backlight_raw(path: &Path, raw: u32) -> anyhow::Result<()> {
        fs::write(path.join("brightness"), raw.to_string())?;
        Ok(())
    }

    fn icon(&self) -> String {
        self.icon
            .clone()
            .unwrap_or_else(|| "mdi:application".to_string())
    }

    fn scope_flag(&self) -> Option<&'static str> {
        match self.scope {
            UnitScope::User => Some("--user"),
            UnitScope::System => None,
        }
    }

    fn systemctl(&self) -> Command {
        let mut cmd = Command::new("systemctl");
        if let Some(flag) = self.scope_flag() {
            cmd.arg(flag);
        }
        cmd
    }

    async fn is_active(&self) -> bool {
        let mut cmd = self.systemctl();
        cmd.arg("is-active").arg(&self.unit);
        match cmd.output().await {
            Ok(output) => String::from_utf8_lossy(&output.stdout).trim() == "active",
            Err(e) => {
                warn!(
                    "launcher: querying is-active for '{}' ({}): {e}",
                    self.id, self.unit
                );
                false
            }
        }
    }

    async fn start(&self) -> anyhow::Result<()> {
        self.run_systemctl_verb("start").await
    }

    async fn stop(&self) -> anyhow::Result<()> {
        self.run_systemctl_verb("stop").await
    }

    async fn run_systemctl_verb(&self, verb: &str) -> anyhow::Result<()> {
        let mut cmd = self.systemctl();
        cmd.arg(verb).arg(&self.unit);
        let output = cmd.output().await.map_err(|e| {
            anyhow::anyhow!(
                "launcher: spawning 'systemctl {verb} {}' for profile '{}': {e}",
                self.unit,
                self.id
            )
        })?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(anyhow::anyhow!(
                "launcher: 'systemctl {verb} {}' for profile '{}' failed ({}): {}",
                self.unit,
                self.id,
                output.status,
                stderr.trim()
            ));
        }
        Ok(())
    }

    async fn stop_best_effort(&self) {
        if let Err(e) = self.stop().await {
            warn!(
                "launcher: best-effort stop of group-mate '{}' failed: {e}",
                self.id
            );
        }
    }
}

/// Backend implementing both `SensorBackend` and `CommandBackend` over a
/// fixed, config-supplied list of `LauncherProfile`s.
pub struct LauncherBackend {
    profiles: Vec<LauncherProfile>,
    /// Last non-zero raw brightness seen per light profile, keyed by profile
    /// id, so switching ON after an OFF blank restores the previous level.
    last_nonzero_brightness: Mutex<HashMap<String, u32>>,
}

impl LauncherBackend {
    pub fn new(profiles: Vec<LauncherProfile>) -> Self {
        Self {
            profiles,
            last_nonzero_brightness: Mutex::new(HashMap::new()),
        }
    }

    fn remember_brightness(&self, profile_id: &str, raw: u32) {
        if raw == 0 {
            return;
        }
        if let Ok(mut map) = self.last_nonzero_brightness.lock() {
            map.insert(profile_id.to_string(), raw);
        }
    }

    fn restore_brightness(&self, profile_id: &str, max: u32) -> u32 {
        self.last_nonzero_brightness
            .lock()
            .ok()
            .and_then(|m| m.get(profile_id).copied())
            .unwrap_or(max)
    }

    pub fn detect(profiles: &[LauncherProfile]) -> bool {
        !profiles.is_empty()
    }

    fn group_names(&self) -> Vec<String> {
        let mut names = Vec::new();
        for p in &self.profiles {
            if let Some(g) = &p.group {
                if !names.contains(g) {
                    names.push(g.clone());
                }
            }
        }
        names
    }

    fn profiles_in_group<'a>(&'a self, group: &str) -> Vec<&'a LauncherProfile> {
        self.profiles
            .iter()
            .filter(|p| p.group.as_deref() == Some(group))
            .collect()
    }

    fn ungrouped_profiles(&self) -> Vec<&LauncherProfile> {
        self.profiles.iter().filter(|p| p.group.is_none()).collect()
    }

    fn plain_switch_profiles(&self) -> Vec<&LauncherProfile> {
        self.ungrouped_profiles()
            .into_iter()
            .filter(|p| p.backlight.is_none())
            .collect()
    }

    fn light_profiles(&self) -> Vec<&LauncherProfile> {
        self.ungrouped_profiles()
            .into_iter()
            .filter(|p| p.backlight.is_some())
            .collect()
    }

    fn group_select_id(group: &str) -> String {
        format!("launcher_group_{group}")
    }
}

#[async_trait]
impl SensorBackend for LauncherBackend {
    fn id(&self) -> &str {
        "launcher"
    }

    /// No separate discovery sensors: every profile shape is a single
    /// self-reporting command entity whose `value_template` reads the keys
    /// `poll()` publishes into the shared state payload.
    fn sensors(&self) -> Vec<SensorDescriptor> {
        Vec::new()
    }

    async fn poll(&self) -> Vec<SensorState> {
        let mut states = Vec::new();

        for profile in self.plain_switch_profiles() {
            let active = profile.is_active().await;
            states.push(SensorState::binary(profile.sensor_id(), active));
        }

        for profile in self.light_profiles() {
            let unit_active = profile.is_active().await;
            let mut brightness = None;
            if let Some(path) = profile.backlight_path() {
                if let Some((cur, max)) = LauncherProfile::read_backlight(&path) {
                    self.remember_brightness(&profile.id, cur);
                    brightness = Some(LauncherProfile::scale_to_255(cur, max));
                }
            }
            let active = unit_active && brightness.is_none_or(|b| b > 0);
            states.push(SensorState::binary(profile.sensor_id(), active));
            if let Some(b) = brightness {
                states.push(SensorState::new(profile.light_brightness_id(), b));
            }
        }

        for group in self.group_names() {
            let members = self.profiles_in_group(&group);
            let mut active: Vec<&LauncherProfile> = Vec::new();
            for p in &members {
                if p.is_active().await {
                    active.push(p);
                }
            }
            let current = match active.as_slice() {
                [] => GROUP_NONE_OPTION.to_string(),
                [one] => one.name.clone(),
                many => {
                    warn!(
                        "launcher: group '{group}' has {} members active at once ({}) — reporting '{GROUP_NONE_OPTION}'",
                        many.len(),
                        many.iter()
                            .map(|p| p.id.as_str())
                            .collect::<Vec<_>>()
                            .join(", ")
                    );
                    GROUP_NONE_OPTION.to_string()
                }
            };
            states.push(SensorState::new(Self::group_select_id(&group), current));
        }

        states
    }
}

#[async_trait]
impl CommandBackend for LauncherBackend {
    fn id(&self) -> &str {
        "launcher"
    }

    fn commands(&self) -> Vec<CommandDescriptor> {
        let mut out: Vec<CommandDescriptor> = self
            .plain_switch_profiles()
            .iter()
            .map(|p| {
                CommandDescriptor::switch(p.switch_id(), p.name.clone())
                    .with_state_key(p.sensor_id())
                    .with_icon(p.icon())
            })
            .collect();

        for p in self.light_profiles() {
            out.push(
                CommandDescriptor::light(p.switch_id(), p.name.clone())
                    .with_state_key(p.sensor_id())
                    .with_icon(p.icon()),
            );
            out.push(CommandDescriptor::light_brightness(p.light_brightness_id()));
        }

        for group in self.group_names() {
            let members = self.profiles_in_group(&group);
            let mut options: Vec<String> = members.iter().map(|p| p.name.clone()).collect();
            options.push(GROUP_NONE_OPTION.to_string());
            let icon = members
                .first()
                .map(|p| p.icon())
                .unwrap_or_else(|| "mdi:swap-horizontal".to_string());
            out.push(
                CommandDescriptor::select(Self::group_select_id(&group), group.clone(), options)
                    .with_icon(icon),
            );
        }

        out
    }

    async fn handle(&self, command_id: &str, payload: &str) -> anyhow::Result<()> {
        if let Some(profile) = self
            .light_profiles()
            .into_iter()
            .find(|p| p.switch_id() == command_id)
        {
            return self.handle_light_power(profile, payload).await;
        }
        if let Some(profile) = self
            .light_profiles()
            .into_iter()
            .find(|p| p.light_brightness_id() == command_id)
        {
            return self.handle_light_brightness(profile, payload).await;
        }

        for group in self.group_names() {
            if Self::group_select_id(&group) != command_id {
                continue;
            }
            let members = self.profiles_in_group(&group);
            if payload == GROUP_NONE_OPTION {
                for member in &members {
                    member.stop_best_effort().await;
                }
                return Ok(());
            }
            let target = members
                .iter()
                .find(|p| p.name == payload)
                .ok_or_else(|| anyhow::anyhow!("unknown option '{payload}' for group '{group}'"))?;
            for mate in members.iter().filter(|p| p.id != target.id) {
                mate.stop_best_effort().await;
            }
            return target.start().await;
        }

        let profile = self
            .plain_switch_profiles()
            .into_iter()
            .find(|p| p.switch_id() == command_id)
            .ok_or_else(|| anyhow::anyhow!("unknown launcher profile: {command_id}"))?;

        match payload.to_ascii_lowercase().as_str() {
            "on" => profile.start().await,
            "off" => profile.stop().await,
            other => Err(anyhow::anyhow!("unrecognised launcher payload: {other}")),
        }
    }
}

impl LauncherBackend {
    async fn handle_light_power(
        &self,
        profile: &LauncherProfile,
        payload: &str,
    ) -> anyhow::Result<()> {
        match payload.trim().to_ascii_uppercase().as_str() {
            "ON" => {
                profile.start().await?;
                if let Some(path) = profile.backlight_path() {
                    if let Some((cur, max)) = LauncherProfile::read_backlight(&path) {
                        if cur == 0 {
                            let restore =
                                self.restore_brightness(&profile.id, max).clamp(1, max.max(1));
                            LauncherProfile::write_backlight_raw(&path, restore)?;
                        }
                    }
                }
                Ok(())
            }
            "OFF" => {
                if let Some(path) = profile.backlight_path() {
                    if let Some((cur, _)) = LauncherProfile::read_backlight(&path) {
                        self.remember_brightness(&profile.id, cur);
                    }
                    if let Err(e) = LauncherProfile::write_backlight_raw(&path, 0) {
                        warn!("launcher: blanking backlight for '{}': {e}", profile.id);
                    }
                }
                profile.stop().await
            }
            other => Err(anyhow::anyhow!("unrecognised light payload: {other}")),
        }
    }

    async fn handle_light_brightness(
        &self,
        profile: &LauncherProfile,
        payload: &str,
    ) -> anyhow::Result<()> {
        let b255: u64 = payload.trim().parse().map_err(|e| {
            anyhow::anyhow!(
                "light brightness command for '{}': invalid integer payload {payload:?}: {e}",
                profile.id
            )
        })?;

        let path = profile
            .backlight_path()
            .ok_or_else(|| anyhow::anyhow!("light '{}': no backlight device found", profile.id))?;
        let (_, max) = LauncherProfile::read_backlight(&path)
            .ok_or_else(|| anyhow::anyhow!("light '{}': failed reading backlight state", profile.id))?;
        let raw = LauncherProfile::scale_from_255(b255, max);
        self.remember_brightness(&profile.id, raw);
        LauncherProfile::write_backlight_raw(&path, raw)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ha_agent_core::model::Component;

    fn profile(id: &str, name: &str, group: Option<&str>) -> LauncherProfile {
        LauncherProfile {
            id: id.to_string(),
            name: name.to_string(),
            unit: format!("{id}.service"),
            scope: UnitScope::System,
            group: group.map(str::to_string),
            icon: None,
            backlight: None,
        }
    }

    fn light_profile(id: &str, name: &str) -> LauncherProfile {
        LauncherProfile {
            backlight: Some(String::new()),
            ..profile(id, name, None)
        }
    }

    #[test]
    fn no_paired_binary_sensor_for_switch() {
        let backend = LauncherBackend::new(vec![profile("gaming-mode", "Gaming Mode", None)]);
        assert!(backend.sensors().is_empty());
        let cmds = backend.commands();
        assert_eq!(cmds.len(), 1);
        assert_eq!(cmds[0].id, "launcher_gaming-mode");
        assert_eq!(
            cmds[0].state_key.as_deref(),
            Some("launcher_gaming-mode_active")
        );
    }

    #[test]
    fn grouped_profiles_become_one_select_with_none_option() {
        let backend = LauncherBackend::new(vec![
            profile("dashboard", "amalthea dashboard", Some("session")),
            profile("gaming", "amalthea gaming", Some("session")),
        ]);

        let commands = backend.commands();
        assert_eq!(commands.len(), 1);
        let select = &commands[0];
        assert_eq!(select.component, Component::Select);
        assert_eq!(select.id, "launcher_group_session");
        assert_eq!(
            select.options.as_deref(),
            Some(
                [
                    "amalthea dashboard".to_string(),
                    "amalthea gaming".to_string(),
                    GROUP_NONE_OPTION.to_string(),
                ]
                .as_slice()
            )
        );
        assert!(backend.sensors().is_empty());
    }

    #[tokio::test]
    async fn group_reports_a_listed_none_option_when_nothing_is_active() {
        let backend = LauncherBackend::new(vec![
            profile("dashboard", "Dashboard", Some("session")),
            profile("gaming", "Gaming", Some("session")),
        ]);

        let states = backend.poll().await;
        let group = states
            .iter()
            .find(|s| s.id == "launcher_group_session")
            .expect("group select must publish a state key");
        assert_eq!(group.value.as_str(), Some(GROUP_NONE_OPTION));

        let options = backend.commands()[0].options.clone().unwrap();
        assert!(options.contains(&GROUP_NONE_OPTION.to_string()));
    }

    #[test]
    fn brightness_round_trip_is_stable_under_rounding() {
        for max in [10_u32, 100, 255, 937, 4095] {
            for b255 in [1_u32, 7, 64, 128, 200, 254, 255] {
                let raw = LauncherProfile::scale_from_255(b255 as u64, max);
                let back = LauncherProfile::scale_to_255(raw, max);
                let step = (255_f64 / max as f64).ceil() as u32;
                assert!(
                    back.abs_diff(b255) <= step,
                    "max={max} b255={b255} -> raw={raw} -> {back} (step {step})"
                );
            }
        }
        assert_eq!(LauncherProfile::scale_to_255(0, 0), 0);
    }

    #[test]
    fn backlight_profile_becomes_a_light_not_a_switch() {
        let backend = LauncherBackend::new(vec![light_profile("screen-power", "amalthea screen")]);

        let commands = backend.commands();
        assert_eq!(commands.len(), 2);
        let discoverable: Vec<_> = commands.iter().filter(|c| c.discoverable).collect();
        assert_eq!(discoverable.len(), 1);
        assert_eq!(discoverable[0].component, Component::Light);
        assert_eq!(discoverable[0].id, "launcher_screen-power");

        let hidden = commands.iter().find(|c| !c.discoverable).unwrap();
        assert_eq!(hidden.id, "launcher_screen-power_brightness");
        assert!(backend.sensors().is_empty());
    }

    #[test]
    fn switches_groups_and_lights_all_coexist_without_cross_contamination() {
        let backend = LauncherBackend::new(vec![
            profile("dashboard", "amalthea dashboard", Some("session")),
            profile("gaming", "amalthea gaming", Some("session")),
            light_profile("screen", "amalthea screen"),
            profile("other-switch", "amalthea other", None),
        ]);

        let commands = backend.commands();
        let discoverable: Vec<_> = commands.iter().filter(|c| c.discoverable).collect();
        assert_eq!(discoverable.len(), 3);
        assert!(discoverable.iter().any(|c| c.component == Component::Select));
        assert!(discoverable
            .iter()
            .any(|c| c.component == Component::Light && c.id == "launcher_screen"));
        assert!(discoverable
            .iter()
            .any(|c| c.component == Component::Switch && c.id == "launcher_other-switch"));
        assert_eq!(commands.iter().filter(|c| !c.discoverable).count(), 1);
        assert!(backend.sensors().is_empty());
    }
}
