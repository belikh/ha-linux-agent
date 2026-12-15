//! Toshiba TCxWave 6140-E45 POS hardware backend for `ha-linux-agent`.
//!
//! Exposes:
//! - ATmega168P front control panel (`i801_smbus` `0x20`): Power-On Hours,
//!   firmware version, front LED modes & brightness, S5 standby Power LED
//!   brightness, and capacitive touch button child-locks.
//! - Integrated 2x20 customer LCD (`0f66:4500` Interface 02): native HA
//!   `notify` entity, Line 1 / Line 2 `text` entities, and `clear` button.
//! - NCT6793D `pwm4` (Bank 8 Reg 0x09): dimmable 0-255 `light` entity for the
//!   2x20 customer display backlight.
//! - Read-only MSR status (`0f66:4500` Interface 01): diagnostic health sensor
//!   that leaves Interface 00 keyboard-wedge mode undisturbed.

pub mod cp;
pub mod display;
pub mod msr;

use async_trait::async_trait;
use cp::{
    discover_i801_bus, ControlPanel, CpSnapshot, LedChannel, LedMode, LinuxI2cDev, SmbusTransport,
    TouchButton,
};
use display::{
    discover_hidraw, discover_nct_pwm4, format_notify_lines, validate_hidraw_safety,
    CustomerDisplay, LcdPwmBacklight, LcdTransport, LinuxHidrawLcd, PID_TCXWAVE_IO, VID_TOSHIBA,
};
use ha_agent_core::config::TcxWaveBackendConfig;
use ha_agent_core::model::{CommandDescriptor, SensorDescriptor, SensorState};
use ha_agent_core::{CommandBackend, SensorBackend};
use msr::{decode_msr_status, LinuxHidrawMsr, MsrTransport};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use tracing::{info, warn};

const CP_POLL_MIN_INTERVAL: Duration = Duration::from_secs(30);
const MSR_POLL_MIN_INTERVAL: Duration = Duration::from_secs(60);

struct CpCache {
    last_read: Option<Instant>,
    snapshot: Option<CpSnapshot>,
}

struct MsrCache {
    last_read: Option<Instant>,
    status: Option<String>,
}

pub struct TcxWaveBackend<
    C: SmbusTransport = LinuxI2cDev,
    D: LcdTransport = LinuxHidrawLcd,
    M: MsrTransport = LinuxHidrawMsr,
> {
    cp: Option<ControlPanel<C>>,
    cp_firmware: Option<String>,
    cp_cache: Mutex<CpCache>,
    display: Option<CustomerDisplay<D>>,
    lcd_backlight: Option<LcdPwmBacklight>,
    msr: Option<M>,
    msr_cache: Mutex<MsrCache>,
}

impl TcxWaveBackend {
    /// Strict hardware auto-detection: returns `true` only on Toshiba TCxWave
    /// hosts (USB `0f66:4500`, `/dev/tcxwave-{lcd,msr}`, or Toshiba/6140 DMI
    /// with an Intel `i801_smbus` adapter). Zero overhead on non-TCxWave hosts.
    pub fn detect() -> bool {
        Self::detect_in(Path::new("/sys"), Path::new("/dev"))
    }

    pub fn detect_in(sysfs_root: &Path, dev_root: &Path) -> bool {
        if dev_root.join("tcxwave-lcd").exists() || dev_root.join("tcxwave-msr").exists() {
            return true;
        }
        if has_tcxwave_usb(sysfs_root) {
            return true;
        }
        is_tcxwave_dmi(sysfs_root) && discover_i801_bus(sysfs_root).is_some()
    }

    pub fn new(config: TcxWaveBackendConfig) -> Self {
        let sysfs = Path::new("/sys");
        let dev = Path::new("/dev");

        // 1. ATmega168P Front Control Panel (i801_smbus 0x20)
        let mut cp = None;
        let mut cp_firmware = None;
        if config.front_panel {
            if let Some(bus) = config.i2c_bus.or_else(|| discover_i801_bus(sysfs)) {
                match LinuxI2cDev::open(bus) {
                    Ok(i2c) => {
                        let panel = ControlPanel::new(i2c);
                        match panel.ping() {
                            Ok(true) => {
                                cp_firmware = panel.firmware_version().ok();
                                info!(
                                    "tcxwave backend: detected ATmega168P control panel on i2c-{bus} (fw={:?})",
                                    cp_firmware
                                );
                                cp = Some(panel);
                            }
                            Ok(false) => {
                                warn!("tcxwave backend: i2c-{bus} 0x20 ping returned non-zero");
                            }
                            Err(e) => {
                                warn!("tcxwave backend: ATmega168P ping on i2c-{bus} failed: {e}");
                            }
                        }
                    }
                    Err(e) => {
                        warn!(
                            "tcxwave backend: cannot open /dev/i2c-{bus} ({e}) — add agent user to i2c group"
                        );
                    }
                }
            }
        }

        // 2. 2x20 Customer LCD (0f66:4500 Interface 02)
        let mut display = None;
        if config.customer_display {
            let lcd_path = match &config.lcd_hidraw {
                Some(explicit) => {
                    let p = PathBuf::from(explicit);
                    let resolved = fs::canonicalize(&p).unwrap_or_else(|_| p.clone());
                    let valid = resolved
                        .file_name()
                        .and_then(|n| n.to_str())
                        .map(|n| validate_hidraw_safety(sysfs, n, "02"))
                        .unwrap_or_else(|| Err(anyhow::anyhow!("invalid lcd_hidraw path")));
                    match valid {
                        Ok(()) => Some(p),
                        Err(e) => {
                            warn!("tcxwave backend: rejecting lcd_hidraw {explicit}: {e}");
                            None
                        }
                    }
                }
                None => discover_hidraw(sysfs, dev, "tcxwave-lcd", "02"),
            };

            if let Some(path) = lcd_path {
                match LinuxHidrawLcd::open(path.clone()) {
                    Ok(transport) => {
                        info!(
                            "tcxwave backend: detected 2x20 customer LCD at {}",
                            path.display()
                        );
                        display = Some(CustomerDisplay::new(transport));
                    }
                    Err(e) => {
                        warn!(
                            "tcxwave backend: cannot open 2x20 LCD {} ({e}) — add agent user to plugdev group",
                            path.display()
                        );
                    }
                }
            }
        }

        // 3. NCT6793D pwm4 (2x20 customer display backlight)
        let lcd_backlight = if config.lcd_backlight_pwm {
            discover_nct_pwm4(sysfs).map(|p| {
                info!(
                    "tcxwave backend: detected NCT6793D 2x20 LCD backlight at {}",
                    p.display()
                );
                LcdPwmBacklight::new(p)
            })
        } else {
            None
        };

        // 4. Read-only MSR status (0f66:4500 Interface 01)
        let mut msr = None;
        if config.msr_status {
            let msr_path = match &config.msr_hidraw {
                Some(explicit) => {
                    let p = PathBuf::from(explicit);
                    let resolved = fs::canonicalize(&p).unwrap_or_else(|_| p.clone());
                    let valid = resolved
                        .file_name()
                        .and_then(|n| n.to_str())
                        .map(|n| validate_hidraw_safety(sysfs, n, "01"))
                        .unwrap_or_else(|| Err(anyhow::anyhow!("invalid msr_hidraw path")));
                    match valid {
                        Ok(()) => Some(p),
                        Err(e) => {
                            warn!("tcxwave backend: rejecting msr_hidraw {explicit}: {e}");
                            None
                        }
                    }
                }
                None => discover_hidraw(sysfs, dev, "tcxwave-msr", "01"),
            };

            if let Some(path) = msr_path {
                match LinuxHidrawMsr::open(path.clone()) {
                    Ok(transport) => {
                        info!(
                            "tcxwave backend: detected MSR status interface at {}",
                            path.display()
                        );
                        msr = Some(transport);
                    }
                    Err(e) => {
                        warn!(
                            "tcxwave backend: cannot open MSR {} ({e}) — add agent user to plugdev group",
                            path.display()
                        );
                    }
                }
            }
        }

        Self::from_parts(cp, cp_firmware, display, lcd_backlight, msr)
    }
}

impl<C: SmbusTransport + 'static, D: LcdTransport + 'static, M: MsrTransport + 'static>
    TcxWaveBackend<C, D, M>
{
    pub fn from_parts(
        cp: Option<ControlPanel<C>>,
        cp_firmware: Option<String>,
        display: Option<CustomerDisplay<D>>,
        lcd_backlight: Option<LcdPwmBacklight>,
        msr: Option<M>,
    ) -> Self {
        Self {
            cp,
            cp_firmware,
            cp_cache: Mutex::new(CpCache {
                last_read: None,
                snapshot: None,
            }),
            display,
            lcd_backlight,
            msr,
            msr_cache: Mutex::new(MsrCache {
                last_read: None,
                status: None,
            }),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.sensors().is_empty() && self.commands().is_empty()
    }

    fn invalidate_cp_cache(&self) {
        let mut cache = self.cp_cache.lock().unwrap_or_else(|e| e.into_inner());
        cache.last_read = None;
    }

    fn poll_cp_snapshot(&self) -> Option<CpSnapshot> {
        let panel = self.cp.as_ref()?;
        let now = Instant::now();
        {
            let cache = self.cp_cache.lock().unwrap_or_else(|e| e.into_inner());
            if let (Some(ts), Some(ref snap)) = (cache.last_read, &cache.snapshot) {
                if now.saturating_duration_since(ts) < CP_POLL_MIN_INTERVAL {
                    return Some(snap.clone());
                }
            }
        }
        match panel.read_snapshot() {
            Ok(snap) => {
                let mut cache = self.cp_cache.lock().unwrap_or_else(|e| e.into_inner());
                cache.last_read = Some(now);
                cache.snapshot = Some(snap.clone());
                Some(snap)
            }
            Err(e) => {
                warn!("tcxwave backend: failed to poll ATmega168P control panel: {e}");
                let cache = self.cp_cache.lock().unwrap_or_else(|e| e.into_inner());
                cache.snapshot.clone()
            }
        }
    }

    fn poll_msr_status(&self) -> Option<String> {
        let msr = self.msr.as_ref()?;
        let now = Instant::now();
        {
            let cache = self.msr_cache.lock().unwrap_or_else(|e| e.into_inner());
            if let (Some(ts), Some(ref status)) = (cache.last_read, &cache.status) {
                if now.saturating_duration_since(ts) < MSR_POLL_MIN_INTERVAL {
                    return Some(status.clone());
                }
            }
        }
        match msr.query_status() {
            Ok(reply) => {
                let decoded = decode_msr_status(reply);
                let mut cache = self.msr_cache.lock().unwrap_or_else(|e| e.into_inner());
                cache.last_read = Some(now);
                cache.status = Some(decoded.clone());
                Some(decoded)
            }
            Err(e) => {
                warn!("tcxwave backend: failed to query MSR status: {e}");
                let cache = self.msr_cache.lock().unwrap_or_else(|e| e.into_inner());
                cache.status.clone()
            }
        }
    }
}

fn has_tcxwave_usb(sysfs_root: &Path) -> bool {
    let Ok(entries) = fs::read_dir(sysfs_root.join("bus/usb/devices")) else {
        return false;
    };
    for entry in entries.flatten() {
        let dir = entry.path();
        let Ok(vid) = fs::read_to_string(dir.join("idVendor")) else {
            continue;
        };
        let Ok(pid) = fs::read_to_string(dir.join("idProduct")) else {
            continue;
        };
        if vid.trim().eq_ignore_ascii_case(VID_TOSHIBA)
            && pid.trim().eq_ignore_ascii_case(PID_TCXWAVE_IO)
        {
            return true;
        }
    }
    false
}

fn is_tcxwave_dmi(sysfs_root: &Path) -> bool {
    let dmi = sysfs_root.join("class/dmi/id");
    let vendor = fs::read_to_string(dmi.join("sys_vendor"))
        .unwrap_or_default()
        .to_ascii_lowercase();
    let product = fs::read_to_string(dmi.join("product_name"))
        .unwrap_or_default()
        .to_ascii_lowercase();
    product.contains("6140")
        || product.contains("tcxwave")
        || (vendor.contains("toshiba") && product.contains("wave"))
        || vendor.contains("tgcs")
}

#[async_trait]
impl<C, D, M> SensorBackend for TcxWaveBackend<C, D, M>
where
    C: SmbusTransport + 'static,
    D: LcdTransport + 'static,
    M: MsrTransport + 'static,
{
    fn id(&self) -> &str {
        "tcxwave"
    }

    fn sensors(&self) -> Vec<SensorDescriptor> {
        let mut sensors = Vec::new();
        if self.cp.is_some() {
            sensors.push(
                SensorDescriptor::sensor("tcxwave_poh_hours", "Power-On Hours")
                    .with_unit("h")
                    .with_device_class("duration")
                    .with_state_class("total_increasing")
                    .with_entity_category("diagnostic")
                    .with_suggested_display_precision(2)
                    .with_icon("mdi:clock-outline"),
            );
            if self.cp_firmware.is_some() {
                sensors.push(
                    SensorDescriptor::sensor("tcxwave_cp_firmware", "Control Panel Firmware")
                        .with_entity_category("diagnostic")
                        .without_expiry()
                        .with_icon("mdi:chip"),
                );
            }
        }
        if self.msr.is_some() {
            sensors.push(
                SensorDescriptor::sensor("tcxwave_msr_status", "MSR Status")
                    .with_entity_category("diagnostic")
                    .with_icon("mdi:credit-card-scan-outline"),
            );
        }
        sensors
    }

    async fn poll(&self) -> Vec<SensorState> {
        let mut states = Vec::new();

        if let Some(ref fw) = self.cp_firmware {
            states.push(SensorState::new("tcxwave_cp_firmware", fw.clone()));
        }
        if let Some(snap) = self.poll_cp_snapshot() {
            states.push(SensorState::new("tcxwave_poh_hours", snap.poh.total_hours));
            states.push(SensorState::new(
                "tcxwave_led_power_mode",
                snap.power_mode.as_str(),
            ));
            states.push(SensorState::new(
                "tcxwave_led_power_brightness",
                snap.power_brightness_pct,
            ));
            states.push(SensorState::new(
                "tcxwave_led_bright_mode",
                snap.bright_mode.as_str(),
            ));
            states.push(SensorState::new(
                "tcxwave_led_bright_brightness",
                snap.bright_brightness_pct,
            ));
            states.push(SensorState::new(
                "tcxwave_led_activity_mode",
                snap.activity_mode.as_str(),
            ));
            states.push(SensorState::new(
                "tcxwave_led_s5_power_brightness",
                snap.s5_power_brightness_pct,
            ));
            states.push(SensorState::binary(
                "tcxwave_btn_power_enabled",
                snap.btn_power_enabled,
            ));
            states.push(SensorState::binary(
                "tcxwave_btn_brightness_enabled",
                snap.btn_brightness_enabled,
            ));
        }

        if let Some(ref display) = self.display {
            let (l1, l2) = display.current_lines();
            states.push(SensorState::new("tcxwave_lcd_line1", l1));
            states.push(SensorState::new("tcxwave_lcd_line2", l2));
        }

        if let Some(ref bl) = self.lcd_backlight {
            if let Some(pwm) = bl.read_pwm() {
                states.push(SensorState::binary("tcxwave_lcd_backlight_active", pwm > 0));
                states.push(SensorState::new("tcxwave_lcd_backlight_brightness", pwm));
            }
        }

        if let Some(status) = self.poll_msr_status() {
            states.push(SensorState::new("tcxwave_msr_status", status));
        }

        states
    }
}

#[async_trait]
impl<C, D, M> CommandBackend for TcxWaveBackend<C, D, M>
where
    C: SmbusTransport + 'static,
    D: LcdTransport + 'static,
    M: MsrTransport + 'static,
{
    fn id(&self) -> &str {
        "tcxwave"
    }

    fn commands(&self) -> Vec<CommandDescriptor> {
        let mut cmds = Vec::new();
        let led_modes = vec!["On".to_string(), "Off".to_string(), "Auto".to_string()];

        if self.cp.is_some() {
            cmds.push(
                CommandDescriptor::select(
                    "tcxwave_led_power_mode",
                    "Power LED Mode",
                    led_modes.clone(),
                )
                .with_entity_category("config")
                .with_icon("mdi:led-on"),
            );
            cmds.push(
                CommandDescriptor::number(
                    "tcxwave_led_power_brightness",
                    "Power LED Brightness",
                    10.0,
                    100.0,
                )
                .with_unit("%")
                .with_step(10.0)
                .with_entity_category("config")
                .with_icon("mdi:brightness-6"),
            );
            cmds.push(
                CommandDescriptor::select(
                    "tcxwave_led_bright_mode",
                    "Brightness LEDs Mode",
                    led_modes.clone(),
                )
                .with_entity_category("config")
                .with_icon("mdi:led-on"),
            );
            cmds.push(
                CommandDescriptor::number(
                    "tcxwave_led_bright_brightness",
                    "Brightness LEDs Level",
                    10.0,
                    100.0,
                )
                .with_unit("%")
                .with_step(10.0)
                .with_entity_category("config")
                .with_icon("mdi:brightness-6"),
            );
            cmds.push(
                CommandDescriptor::select(
                    "tcxwave_led_activity_mode",
                    "Activity LED Mode",
                    led_modes,
                )
                .with_entity_category("config")
                .with_icon("mdi:led-on"),
            );
            cmds.push(
                CommandDescriptor::number(
                    "tcxwave_led_s5_power_brightness",
                    "Standby Power LED Brightness",
                    10.0,
                    100.0,
                )
                .with_unit("%")
                .with_step(10.0)
                .with_entity_category("config")
                .with_icon("mdi:power-standby"),
            );
            cmds.push(
                CommandDescriptor::switch(
                    "tcxwave_btn_power_enabled",
                    "Front Power Button Enabled",
                )
                .with_entity_category("config")
                .with_icon("mdi:power-settings"),
            );
            cmds.push(
                CommandDescriptor::switch(
                    "tcxwave_btn_brightness_enabled",
                    "Front Brightness Buttons Enabled",
                )
                .with_entity_category("config")
                .with_icon("mdi:brightness-6"),
            );
        }

        if self.display.is_some() {
            cmds.push(
                CommandDescriptor::notify("tcxwave_lcd_notify", "Customer Display Notify")
                    .with_icon("mdi:message-text-outline"),
            );
            cmds.push(
                CommandDescriptor::text("tcxwave_lcd_line1", "Customer Display Line 1")
                    .with_icon("mdi:format-text"),
            );
            cmds.push(
                CommandDescriptor::text("tcxwave_lcd_line2", "Customer Display Line 2")
                    .with_icon("mdi:format-text"),
            );
            cmds.push(
                CommandDescriptor::button("tcxwave_lcd_clear", "Customer Display Clear")
                    .with_icon("mdi:eraser"),
            );
        }

        if self.lcd_backlight.is_some() {
            cmds.push(
                CommandDescriptor::light("tcxwave_lcd_backlight", "Customer Display Backlight")
                    .with_icon("mdi:television-ambient-light"),
            );
            cmds.push(CommandDescriptor::light_brightness(
                "tcxwave_lcd_backlight_brightness",
            ));
        }

        cmds
    }

    async fn handle(&self, command_id: &str, payload: &str) -> anyhow::Result<()> {
        match command_id {
            "tcxwave_led_power_mode" => {
                let cp = self
                    .cp
                    .as_ref()
                    .ok_or_else(|| anyhow::anyhow!("control panel not available"))?;
                cp.set_led_mode(LedChannel::Power, LedMode::parse(payload)?)?;
                self.invalidate_cp_cache();
                Ok(())
            }
            "tcxwave_led_power_brightness" => {
                let cp = self
                    .cp
                    .as_ref()
                    .ok_or_else(|| anyhow::anyhow!("control panel not available"))?;
                let pct: f64 = payload.trim().parse()?;
                cp.set_led_brightness(LedChannel::Power, pct)?;
                self.invalidate_cp_cache();
                Ok(())
            }
            "tcxwave_led_bright_mode" => {
                let cp = self
                    .cp
                    .as_ref()
                    .ok_or_else(|| anyhow::anyhow!("control panel not available"))?;
                let mode = LedMode::parse(payload)?;
                cp.set_led_mode(LedChannel::BrightPlus, mode)?;
                cp.set_led_mode(LedChannel::BrightMinus, mode)?;
                self.invalidate_cp_cache();
                Ok(())
            }
            "tcxwave_led_bright_brightness" => {
                let cp = self
                    .cp
                    .as_ref()
                    .ok_or_else(|| anyhow::anyhow!("control panel not available"))?;
                let pct: f64 = payload.trim().parse()?;
                cp.set_led_brightness(LedChannel::BrightPlus, pct)?;
                cp.set_led_brightness(LedChannel::BrightMinus, pct)?;
                self.invalidate_cp_cache();
                Ok(())
            }
            "tcxwave_led_activity_mode" => {
                let cp = self
                    .cp
                    .as_ref()
                    .ok_or_else(|| anyhow::anyhow!("control panel not available"))?;
                cp.set_led_mode(LedChannel::Activity, LedMode::parse(payload)?)?;
                self.invalidate_cp_cache();
                Ok(())
            }
            "tcxwave_led_s5_power_brightness" => {
                let cp = self
                    .cp
                    .as_ref()
                    .ok_or_else(|| anyhow::anyhow!("control panel not available"))?;
                let pct: f64 = payload.trim().parse()?;
                cp.set_s5_power_led_brightness(pct)?;
                self.invalidate_cp_cache();
                Ok(())
            }
            "tcxwave_btn_power_enabled" => {
                let cp = self
                    .cp
                    .as_ref()
                    .ok_or_else(|| anyhow::anyhow!("control panel not available"))?;
                let on = parse_on_off(payload)?;
                cp.set_button_enabled(TouchButton::Power, on)?;
                self.invalidate_cp_cache();
                Ok(())
            }
            "tcxwave_btn_brightness_enabled" => {
                let cp = self
                    .cp
                    .as_ref()
                    .ok_or_else(|| anyhow::anyhow!("control panel not available"))?;
                let on = parse_on_off(payload)?;
                cp.set_button_enabled(TouchButton::BrightPlus, on)?;
                cp.set_button_enabled(TouchButton::BrightMinus, on)?;
                self.invalidate_cp_cache();
                Ok(())
            }
            "tcxwave_lcd_notify" => {
                let display = self
                    .display
                    .as_ref()
                    .ok_or_else(|| anyhow::anyhow!("2x20 LCD not available"))?;
                let (l1, l2) = format_notify_lines(payload);
                display.write_both(&l1, &l2)
            }
            "tcxwave_lcd_line1" => {
                let display = self
                    .display
                    .as_ref()
                    .ok_or_else(|| anyhow::anyhow!("2x20 LCD not available"))?;
                display.write_line(1, payload)
            }
            "tcxwave_lcd_line2" => {
                let display = self
                    .display
                    .as_ref()
                    .ok_or_else(|| anyhow::anyhow!("2x20 LCD not available"))?;
                display.write_line(2, payload)
            }
            "tcxwave_lcd_clear" => {
                let display = self
                    .display
                    .as_ref()
                    .ok_or_else(|| anyhow::anyhow!("2x20 LCD not available"))?;
                display.clear()
            }
            "tcxwave_lcd_backlight" => {
                let bl = self
                    .lcd_backlight
                    .as_ref()
                    .ok_or_else(|| anyhow::anyhow!("NCT6793D pwm4 backlight not available"))?;
                bl.set_power(parse_on_off(payload)?)
            }
            "tcxwave_lcd_backlight_brightness" => {
                let bl = self
                    .lcd_backlight
                    .as_ref()
                    .ok_or_else(|| anyhow::anyhow!("NCT6793D pwm4 backlight not available"))?;
                let val: f64 = payload.trim().parse()?;
                let pwm = val.round().clamp(0.0, 255.0) as u8;
                bl.set_pwm(pwm)
            }
            other => Err(anyhow::anyhow!("unknown tcxwave command: {other}")),
        }
    }
}

fn parse_on_off(payload: &str) -> anyhow::Result<bool> {
    match payload.trim().to_ascii_uppercase().as_str() {
        "ON" | "TRUE" | "1" => Ok(true),
        "OFF" | "FALSE" | "0" => Ok(false),
        other => Err(anyhow::anyhow!("expected ON or OFF, got {other:?}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ha_agent_core::discovery::device_discovery;
    use ha_agent_core::model::{DeviceInfo, Origin};
    use std::collections::{HashMap, HashSet, VecDeque};

    struct MockSmbus {
        replies: Mutex<VecDeque<u8>>,
        writes: Mutex<Vec<(u8, Option<u8>)>>,
    }

    impl SmbusTransport for MockSmbus {
        fn write_byte_data(&self, _command: u8, value: u8) -> anyhow::Result<()> {
            self.writes.lock().unwrap().push((value, None));
            Ok(())
        }

        fn write_word_data(&self, _command: u8, value: u16) -> anyhow::Result<()> {
            self.writes
                .lock()
                .unwrap()
                .push(((value & 0xFF) as u8, Some((value >> 8) as u8)));
            Ok(())
        }

        fn read_byte(&self) -> anyhow::Result<u8> {
            self.replies
                .lock()
                .unwrap()
                .pop_front()
                .ok_or_else(|| anyhow::anyhow!("mock empty"))
        }
    }

    struct MockLcd {
        reports: Mutex<Vec<[u8; 24]>>,
    }

    impl LcdTransport for MockLcd {
        fn send_report(&self, report: &[u8; 24]) -> anyhow::Result<[u8; 8]> {
            self.reports.lock().unwrap().push(*report);
            Ok([0x01, 0, 0, 0, 0, 0, 0, 0])
        }
    }

    struct MockMsr;

    impl MsrTransport for MockMsr {
        fn query_status(&self) -> anyhow::Result<[u8; 2]> {
            Ok([0x1C, 0x00])
        }
    }

    #[test]
    fn detect_in_false_on_empty_and_true_on_usb_0f66_4500() {
        let dir = tempfile::tempdir().unwrap();
        let sys = dir.path().join("sys");
        let dev = dir.path().join("dev");
        fs::create_dir_all(&sys).unwrap();
        fs::create_dir_all(&dev).unwrap();
        assert!(!TcxWaveBackend::detect_in(&sys, &dev));

        let usb = sys.join("bus/usb/devices/1-2");
        fs::create_dir_all(&usb).unwrap();
        fs::write(usb.join("idVendor"), "0f66\n").unwrap();
        fs::write(usb.join("idProduct"), "4500\n").unwrap();
        assert!(TcxWaveBackend::detect_in(&sys, &dev));
    }

    #[tokio::test]
    async fn full_backend_poll_handle_and_discovery_have_no_collisions() {
        let dir = tempfile::tempdir().unwrap();
        let pwm4 = dir.path().join("pwm4");
        fs::write(&pwm4, "200\n").unwrap();

        // Snapshot reply stream: bank=0x33, hi=0, mid=0x04, lo=0x00 (1024h), min=30,
        // ee16=0x02, ee17=0x07, ee18=0x12, ee20=50 (20%), f1=250 (100%), f2=150 (60%)
        let smbus = MockSmbus {
            replies: Mutex::new(VecDeque::from(vec![
                0x33, 0x00, 0x04, 0x00, 30, 0x02, 0x07, 0x12, 50, 250, 150,
            ])),
            writes: Mutex::new(Vec::new()),
        };
        let cp = ControlPanel::with_stall(smbus, Duration::ZERO);
        let lcd = CustomerDisplay::new(MockLcd {
            reports: Mutex::new(Vec::new()),
        });
        let bl = LcdPwmBacklight::new(pwm4.clone());
        let backend = TcxWaveBackend::from_parts(
            Some(cp),
            Some("3.22".to_string()),
            Some(lcd),
            Some(bl),
            Some(MockMsr),
        );

        assert!(!backend.is_empty());

        // Check zero unique_id collisions in HA device discovery
        let sensors = backend.sensors();
        let commands = backend.commands();
        let discoverable_cmds: Vec<_> = commands.iter().filter(|c| c.discoverable).collect();
        let expected_components = sensors.len() + discoverable_cmds.len();

        let dev_info = DeviceInfo {
            identifiers: vec!["thebe".into()],
            name: "thebe".into(),
            model: "TCxWave 6140-E45".into(),
            manufacturer: "Toshiba".into(),
            sw_version: "0.1.0".into(),
            configuration_url: None,
            hw_version: None,
            connections: None,
        };
        let (_topic, payload) = device_discovery(
            "homeassistant",
            &dev_info,
            &Origin::agent(),
            "thebe",
            90,
            &sensors,
            &commands,
            &[],
        );
        let components = payload["components"].as_object().unwrap();
        assert_eq!(
            components.len(),
            expected_components,
            "duplicate object_id collision detected in discovery"
        );

        let sensor_ids: HashSet<_> = sensors.iter().map(|s| s.id.as_str()).collect();
        for c in &discoverable_cmds {
            assert!(!sensor_ids.contains(c.id.as_str()));
        }

        // Poll and verify state keys
        let states: HashMap<String, serde_json::Value> = backend
            .poll()
            .await
            .into_iter()
            .map(|s| (s.id, s.value))
            .collect();
        assert_eq!(states.get("tcxwave_cp_firmware"), Some(&serde_json::json!("3.22")));
        assert_eq!(states.get("tcxwave_poh_hours"), Some(&serde_json::json!(1024.5)));
        assert_eq!(states.get("tcxwave_led_power_mode"), Some(&serde_json::json!("On")));
        assert_eq!(states.get("tcxwave_led_bright_mode"), Some(&serde_json::json!("Auto")));
        assert_eq!(states.get("tcxwave_led_activity_mode"), Some(&serde_json::json!("Off")));
        assert_eq!(states.get("tcxwave_led_power_brightness"), Some(&serde_json::json!(100)));
        assert_eq!(states.get("tcxwave_led_bright_brightness"), Some(&serde_json::json!(60)));
        assert_eq!(states.get("tcxwave_led_s5_power_brightness"), Some(&serde_json::json!(20)));
        assert_eq!(states.get("tcxwave_btn_power_enabled"), Some(&serde_json::json!("ON")));
        assert_eq!(states.get("tcxwave_btn_brightness_enabled"), Some(&serde_json::json!("ON")));
        assert_eq!(states.get("tcxwave_lcd_backlight_active"), Some(&serde_json::json!("ON")));
        assert_eq!(states.get("tcxwave_lcd_backlight_brightness"), Some(&serde_json::json!(200)));
        assert_eq!(
            states.get("tcxwave_msr_status"),
            Some(&serde_json::json!("ready (T1/T2/T3)"))
        );

        // Exercise commands
        backend.handle("tcxwave_lcd_notify", "Alert\nCheck door").await.unwrap();
        backend.handle("tcxwave_lcd_backlight", "OFF").await.unwrap();
        assert_eq!(fs::read_to_string(&pwm4).unwrap(), "0");
        backend.handle("tcxwave_lcd_backlight_brightness", "128").await.unwrap();
        assert_eq!(fs::read_to_string(&pwm4).unwrap(), "128");
        backend.handle("tcxwave_btn_power_enabled", "OFF").await.unwrap();
    }
}
