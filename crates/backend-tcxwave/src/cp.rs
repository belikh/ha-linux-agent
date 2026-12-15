//! ATmega168P front control panel driver over Intel PCH `i801_smbus` (7-bit
//! address `0x20`, Toshiba TCxWave 6140-E45, firmware v3.22).
//!
//! Safety invariants:
//! - Hard-blocks `0x0F` (AVR bootloader), `0xB7`/`0xB8` (wipes Power-On Hours),
//!   and `0xEE 0xFF` (flips `EEARH` upper EEPROM page).
//! - Enforces the mandatory 40 ms stall after every SMBus write command.

use anyhow::{anyhow, bail, Result};
use std::ffi::CString;
use std::fs;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::Path;
use std::sync::Mutex;
use std::thread;
use std::time::Duration;

pub const CP_ADDR: u8 = 0x20;
pub const DEFAULT_STALL: Duration = Duration::from_millis(40);

const I2C_SLAVE: u64 = 0x0703;
const I2C_SMBUS: u64 = 0x0720;
const I2C_SMBUS_WRITE: u8 = 0;
const I2C_SMBUS_READ: u8 = 1;
const I2C_SMBUS_BYTE: u32 = 1;
const I2C_SMBUS_BYTE_DATA: u32 = 2;
const I2C_SMBUS_WORD_DATA: u32 = 3;

#[repr(C)]
union I2cSmbusData {
    byte: u8,
    word: u16,
    block: [u8; 34],
}

#[repr(C)]
struct I2cSmbusIoctlData {
    read_write: u8,
    command: u8,
    size: u32,
    data: *mut I2cSmbusData,
}

/// Low-level SMBus transport for the ATmega168P at `0x20`.
pub trait SmbusTransport: Send + Sync {
    fn write_byte_data(&self, command: u8, value: u8) -> Result<()>;
    fn write_word_data(&self, command: u8, value: u16) -> Result<()>;
    fn read_byte(&self) -> Result<u8>;
}

/// Linux `/dev/i2c-<bus>` ioctl implementation.
pub struct LinuxI2cDev {
    fd: Mutex<OwnedFd>,
}

impl LinuxI2cDev {
    pub fn open(bus: u32) -> Result<Self> {
        let path = format!("/dev/i2c-{bus}");
        let cpath = CString::new(path.as_str())?;
        // SAFETY: `cpath` is a valid NUL-terminated path; return value is checked.
        let raw_fd = unsafe { libc::open(cpath.as_ptr(), libc::O_RDWR | libc::O_CLOEXEC) };
        if raw_fd < 0 {
            let err = std::io::Error::last_os_error();
            return Err(anyhow!("opening {path}: {err}"));
        }
        // SAFETY: `raw_fd` is a newly opened, valid file descriptor.
        let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };
        // SAFETY: `I2C_SLAVE` sets the 7-bit target address on this i2c-dev fd.
        let rc = unsafe { libc::ioctl(fd.as_raw_fd(), I2C_SLAVE as _, CP_ADDR as libc::c_ulong) };
        if rc < 0 {
            let err = std::io::Error::last_os_error();
            return Err(anyhow!("I2C_SLAVE 0x{CP_ADDR:02x} on {path}: {err}"));
        }
        Ok(Self { fd: Mutex::new(fd) })
    }

    fn smbus_ioctl(&self, read_write: u8, command: u8, size: u32, data: &mut I2cSmbusData) -> Result<()> {
        let guard = self.fd.lock().unwrap_or_else(|e| e.into_inner());
        let mut args = I2cSmbusIoctlData {
            read_write,
            command,
            size,
            data: data as *mut I2cSmbusData,
        };
        // SAFETY: `args` and `data` remain live and aligned for the duration of the ioctl.
        let rc = unsafe { libc::ioctl(guard.as_raw_fd(), I2C_SMBUS as _, &mut args) };
        if rc < 0 {
            let err = std::io::Error::last_os_error();
            return Err(anyhow!("I2C_SMBUS ioctl failed: {err}"));
        }
        Ok(())
    }
}

impl SmbusTransport for LinuxI2cDev {
    fn write_byte_data(&self, command: u8, value: u8) -> Result<()> {
        let mut data = I2cSmbusData { byte: value };
        self.smbus_ioctl(I2C_SMBUS_WRITE, command, I2C_SMBUS_BYTE_DATA, &mut data)
    }

    fn write_word_data(&self, command: u8, value: u16) -> Result<()> {
        let mut data = I2cSmbusData { word: value };
        self.smbus_ioctl(I2C_SMBUS_WRITE, command, I2C_SMBUS_WORD_DATA, &mut data)
    }

    fn read_byte(&self) -> Result<u8> {
        let mut data = I2cSmbusData { byte: 0 };
        self.smbus_ioctl(I2C_SMBUS_READ, 0x00, I2C_SMBUS_BYTE, &mut data)?;
        // SAFETY: `I2C_SMBUS_BYTE` read populates `data.byte`.
        Ok(unsafe { data.byte })
    }
}

/// Scans `<sysfs_root>/bus/i2c/devices/i2c-*` for the Intel PCH `i801_smbus`
/// adapter (`SMBus I801 adapter...`) and returns its bus index.
pub fn discover_i801_bus(sysfs_root: &Path) -> Option<u32> {
    let entries = fs::read_dir(sysfs_root.join("bus/i2c/devices")).ok()?;
    let mut candidates: Vec<(u32, std::path::PathBuf)> = entries
        .flatten()
        .filter_map(|e| {
            let fname = e.file_name().to_string_lossy().into_owned();
            let bus = fname.strip_prefix("i2c-")?.parse::<u32>().ok()?;
            Some((bus, e.path()))
        })
        .collect();
    candidates.sort_by_key(|(bus, _)| *bus);

    for (bus, path) in candidates {
        if let Ok(name) = fs::read_to_string(path.join("name")) {
            if name.trim().starts_with("SMBus I801 adapter") {
                return Some(bus);
            }
        }
    }
    None
}

/// Hard safety gate for ATmega168P opcodes.
pub fn validate_cp_command(opcode: u8, arg: Option<u8>) -> Result<()> {
    match opcode {
        0x0F => bail!("blocked unsafe ATmega168P opcode 0x0F (AVR bootloader entry)"),
        0xB7 | 0xB8 => bail!("blocked unsafe ATmega168P opcode 0x{opcode:02X} (wipes Power-On Hours)"),
        0xEE => match arg {
            None => bail!("ATmega168P EEPROM read opcode 0xEE requires an address argument"),
            Some(0xFF) => bail!("blocked unsafe ATmega168P command 0xEE 0xFF (flips EEARH page)"),
            Some(_) => Ok(()),
        },
        _ => Ok(()),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LedChannel {
    Power,
    BrightPlus,
    BrightMinus,
    Diag,
    Activity,
}

impl LedChannel {
    pub fn hi_nibble(self) -> u8 {
        match self {
            LedChannel::Power => 0x10,
            LedChannel::BrightPlus => 0x20,
            LedChannel::BrightMinus => 0x30,
            LedChannel::Diag => 0x40,
            LedChannel::Activity => 0x50,
        }
    }

    pub fn duty_query_opcode(self) -> u8 {
        match self {
            LedChannel::Power => 0xF1,
            LedChannel::BrightPlus => 0xF2,
            LedChannel::BrightMinus => 0xF3,
            LedChannel::Diag => 0xF4,
            LedChannel::Activity => 0xF5,
        }
    }

    pub fn mask_bit(self) -> u8 {
        match self {
            LedChannel::Power => 0,
            LedChannel::BrightPlus => 1,
            LedChannel::BrightMinus => 2,
            LedChannel::Diag => 3,
            LedChannel::Activity => 4,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LedMode {
    On,
    Off,
    Auto,
}

impl LedMode {
    pub fn as_str(self) -> &'static str {
        match self {
            LedMode::On => "On",
            LedMode::Off => "Off",
            LedMode::Auto => "Auto",
        }
    }

    pub fn parse(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "on" => Ok(LedMode::On),
            "off" => Ok(LedMode::Off),
            "auto" => Ok(LedMode::Auto),
            other => bail!("unsupported LED mode {other:?} (expected On, Off, or Auto)"),
        }
    }

    pub fn lo_nibble(self) -> u8 {
        match self {
            LedMode::On => 0x0B,
            LedMode::Off => 0x0C,
            LedMode::Auto => 0x0E,
        }
    }

    /// Decodes a channel's mode from `EE[0x16]` (auto mask) and `EE[0x18]`
    /// (off/auto override mask: bit=0 -> Always ON; bit=1 -> Auto if EE[0x16] bit=1 else OFF).
    pub fn decode(ee16_auto: u8, ee18_override: u8, bit: u8) -> Self {
        let mask = 1u8 << bit;
        if ee18_override & mask == 0 {
            LedMode::On
        } else if ee16_auto & mask != 0 {
            LedMode::Auto
        } else {
            LedMode::Off
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TouchButton {
    Power,
    BrightPlus,
    BrightMinus,
    Pad3,
}

impl TouchButton {
    pub fn enable_opcode(self, enabled: bool) -> u8 {
        match (self, enabled) {
            (TouchButton::Power, true) => 0xA1,
            (TouchButton::Power, false) => 0xA2,
            (TouchButton::BrightPlus, true) => 0xB1,
            (TouchButton::BrightPlus, false) => 0xB2,
            (TouchButton::BrightMinus, true) => 0xC1,
            (TouchButton::BrightMinus, false) => 0xC2,
            (TouchButton::Pad3, true) => 0xD1,
            (TouchButton::Pad3, false) => 0xD2,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct PohReading {
    pub hours: u32,
    pub minutes: u8,
    pub total_hours: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CpSnapshot {
    pub poh: PohReading,
    pub power_mode: LedMode,
    pub power_brightness_pct: u8,
    pub bright_mode: LedMode,
    pub bright_brightness_pct: u8,
    pub activity_mode: LedMode,
    pub s5_power_brightness_pct: u8,
    pub btn_power_enabled: bool,
    pub btn_brightness_enabled: bool,
}

/// Converts a percentage (`10..=100`) to an ATmega168P brightness step (`1..=10`).
pub fn pct_to_step(pct: f64) -> u8 {
    if !pct.is_finite() {
        return 10;
    }
    ((pct / 10.0).round() as i32).clamp(1, 10) as u8
}

/// Converts a raw ATmega168P EEPROM PWM byte (`25..=250`, step 25) to `10..=100`%.
pub fn pwm_to_pct(pwm: u8) -> u8 {
    (((pwm as f64 / 25.0).round() as i32).clamp(1, 10) as u8) * 10
}

pub struct ControlPanel<T: SmbusTransport> {
    transport: T,
    stall: Duration,
    op_lock: Mutex<()>,
}

impl<T: SmbusTransport> ControlPanel<T> {
    pub fn new(transport: T) -> Self {
        Self::with_stall(transport, DEFAULT_STALL)
    }

    pub fn with_stall(transport: T, stall: Duration) -> Self {
        Self {
            transport,
            stall,
            op_lock: Mutex::new(()),
        }
    }

    fn send_cmd_locked(&self, opcode: u8, arg: Option<u8>) -> Result<()> {
        validate_cp_command(opcode, arg)?;
        match arg {
            None => self.transport.write_byte_data(0x00, opcode)?,
            Some(a) => {
                let word = ((a as u16) << 8) | (opcode as u16);
                self.transport.write_word_data(0x00, word)?;
            }
        }
        if !self.stall.is_zero() {
            thread::sleep(self.stall);
        }
        Ok(())
    }

    fn query_locked(&self, opcode: u8, arg: Option<u8>) -> Result<u8> {
        self.send_cmd_locked(opcode, arg)?;
        self.transport.read_byte()
    }

    pub fn send_cmd(&self, opcode: u8, arg: Option<u8>) -> Result<()> {
        let _guard = self.op_lock.lock().unwrap_or_else(|e| e.into_inner());
        self.send_cmd_locked(opcode, arg)
    }

    pub fn query(&self, opcode: u8, arg: Option<u8>) -> Result<u8> {
        let _guard = self.op_lock.lock().unwrap_or_else(|e| e.into_inner());
        self.query_locked(opcode, arg)
    }

    pub fn ping(&self) -> Result<bool> {
        Ok(self.query(0x00, None)? == 0x00)
    }

    pub fn firmware_version(&self) -> Result<String> {
        let _guard = self.op_lock.lock().unwrap_or_else(|e| e.into_inner());
        let major = self.query_locked(0x08, None)?;
        let minor_bcd = self.query_locked(0x05, None)?;
        Ok(format!("{major}.{:02x}", minor_bcd))
    }

    pub fn read_poh(&self) -> Result<PohReading> {
        let _guard = self.op_lock.lock().unwrap_or_else(|e| e.into_inner());
        self.read_poh_locked()
    }

    fn read_poh_locked(&self) -> Result<PohReading> {
        let bank = self.query_locked(0xBF, None)?;
        let (op_hi, op_mid, op_lo, op_min) = if bank == 0x3C {
            // Mirror bank
            (0xBA, 0xBB, 0xBC, 0xBD)
        } else {
            // Primary bank (0x33 or default)
            (0xB3, 0xB4, 0xB5, 0xB9)
        };
        let hi = self.query_locked(op_hi, None)? as u32;
        let mid = self.query_locked(op_mid, None)? as u32;
        let lo = self.query_locked(op_lo, None)? as u32;
        let minutes = self.query_locked(op_min, None)?.min(59);
        let hours = (hi << 16) | (mid << 8) | lo;
        let total_hours = ((hours as f64 + minutes as f64 / 60.0) * 100.0).round() / 100.0;
        Ok(PohReading {
            hours,
            minutes,
            total_hours,
        })
    }

    pub fn read_snapshot(&self) -> Result<CpSnapshot> {
        let _guard = self.op_lock.lock().unwrap_or_else(|e| e.into_inner());
        let poh = self.read_poh_locked()?;
        let ee16 = self.query_locked(0xEE, Some(0x16))?;
        let ee17 = self.query_locked(0xEE, Some(0x17))?;
        let ee18 = self.query_locked(0xEE, Some(0x18))?;
        let ee20 = self.query_locked(0xEE, Some(0x20))?;
        let power_pwm = self.query_locked(LedChannel::Power.duty_query_opcode(), None)?;
        let bright_pwm = self.query_locked(LedChannel::BrightPlus.duty_query_opcode(), None)?;

        Ok(CpSnapshot {
            poh,
            power_mode: LedMode::decode(ee16, ee18, LedChannel::Power.mask_bit()),
            power_brightness_pct: pwm_to_pct(power_pwm),
            bright_mode: LedMode::decode(ee16, ee18, LedChannel::BrightPlus.mask_bit()),
            bright_brightness_pct: pwm_to_pct(bright_pwm),
            activity_mode: LedMode::decode(ee16, ee18, LedChannel::Activity.mask_bit()),
            s5_power_brightness_pct: pwm_to_pct(ee20),
            btn_power_enabled: (ee17 & 0x01) != 0,
            btn_brightness_enabled: (ee17 & 0x06) != 0,
        })
    }

    pub fn set_led_mode(&self, ch: LedChannel, mode: LedMode) -> Result<()> {
        self.send_cmd(ch.hi_nibble() | mode.lo_nibble(), None)
    }

    pub fn set_led_brightness(&self, ch: LedChannel, pct: f64) -> Result<()> {
        let step = pct_to_step(pct);
        self.send_cmd(ch.hi_nibble() | step, None)
    }

    pub fn set_s5_power_led_brightness(&self, pct: f64) -> Result<()> {
        let step = pct_to_step(pct);
        self.send_cmd(0x80 | step, None)
    }

    pub fn set_button_enabled(&self, btn: TouchButton, enabled: bool) -> Result<()> {
        self.send_cmd(btn.enable_opcode(enabled), None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;

    struct MockSmbus {
        writes: Mutex<Vec<(u8, Option<u8>)>>,
        replies: Mutex<VecDeque<u8>>,
    }

    impl MockSmbus {
        fn with_replies(replies: &[u8]) -> Self {
            Self {
                writes: Mutex::new(Vec::new()),
                replies: Mutex::new(replies.iter().copied().collect()),
            }
        }

        fn recorded(&self) -> Vec<(u8, Option<u8>)> {
            self.writes.lock().unwrap().clone()
        }
    }

    impl SmbusTransport for MockSmbus {
        fn write_byte_data(&self, _command: u8, value: u8) -> Result<()> {
            self.writes.lock().unwrap().push((value, None));
            Ok(())
        }

        fn write_word_data(&self, _command: u8, value: u16) -> Result<()> {
            let opcode = (value & 0xFF) as u8;
            let arg = (value >> 8) as u8;
            self.writes.lock().unwrap().push((opcode, Some(arg)));
            Ok(())
        }

        fn read_byte(&self) -> Result<u8> {
            self.replies
                .lock()
                .unwrap()
                .pop_front()
                .ok_or_else(|| anyhow!("mock SMBus reply queue empty"))
        }
    }

    #[test]
    fn hard_safety_blocks_dangerous_opcodes() {
        assert!(validate_cp_command(0x0F, None).is_err());
        assert!(validate_cp_command(0xB7, None).is_err());
        assert!(validate_cp_command(0xB8, None).is_err());
        assert!(validate_cp_command(0xEE, Some(0xFF)).is_err());
        assert!(validate_cp_command(0xEE, None).is_err());
        assert!(validate_cp_command(0xEE, Some(0x16)).is_ok());
        assert!(validate_cp_command(0x00, None).is_ok());
    }

    #[test]
    fn firmware_version_and_poh_primary_and_mirror_decode() {
        // Firmware 3.22 -> major 0x03, minor BCD 0x22
        let cp = ControlPanel::with_stall(MockSmbus::with_replies(&[0x03, 0x22]), Duration::ZERO);
        assert_eq!(cp.firmware_version().unwrap(), "3.22");

        // Primary bank (0x33): hours = 0x00_12_34 = 4660, minutes = 30 -> 4660.5 h
        let cp = ControlPanel::with_stall(
            MockSmbus::with_replies(&[0x33, 0x00, 0x12, 0x34, 30]),
            Duration::ZERO,
        );
        let poh = cp.read_poh().unwrap();
        assert_eq!(poh.hours, 4660);
        assert_eq!(poh.minutes, 30);
        assert_eq!(poh.total_hours, 4660.5);

        // Mirror bank (0x3C): hours = 0x00_01_00 = 256, minutes = 15 -> 256.25 h
        let cp = ControlPanel::with_stall(
            MockSmbus::with_replies(&[0x3C, 0x00, 0x01, 0x00, 15]),
            Duration::ZERO,
        );
        let poh = cp.read_poh().unwrap();
        assert_eq!(poh.hours, 256);
        assert_eq!(poh.total_hours, 256.25);
        assert_eq!(
            cp.transport.recorded(),
            vec![
                (0xBF, None),
                (0xBA, None),
                (0xBB, None),
                (0xBC, None),
                (0xBD, None),
            ]
        );
    }

    #[test]
    fn led_mode_decode_and_control_opcodes() {
        // bit 0 (Power): override=0 -> On
        // bit 1 (Bright+): override=1, auto=1 -> Auto
        // bit 4 (Activity): override=1, auto=0 -> Off
        let ee16_auto = 0b0000_0010;
        let ee18_override = 0b0001_0010;
        assert_eq!(LedMode::decode(ee16_auto, ee18_override, 0), LedMode::On);
        assert_eq!(LedMode::decode(ee16_auto, ee18_override, 1), LedMode::Auto);
        assert_eq!(LedMode::decode(ee16_auto, ee18_override, 4), LedMode::Off);

        let cp = ControlPanel::with_stall(MockSmbus::with_replies(&[]), Duration::ZERO);
        cp.set_led_mode(LedChannel::Power, LedMode::Auto).unwrap();
        cp.set_led_brightness(LedChannel::BrightPlus, 60.0).unwrap();
        cp.set_s5_power_led_brightness(30.0).unwrap();
        cp.set_button_enabled(TouchButton::Power, false).unwrap();
        cp.set_button_enabled(TouchButton::BrightMinus, true).unwrap();

        assert_eq!(
            cp.transport.recorded(),
            vec![
                (0x1E, None),
                (0x26, None),
                (0x83, None),
                (0xA2, None),
                (0xC1, None),
            ]
        );
    }

    #[test]
    fn discover_i801_bus_matches_only_i801_adapter() {
        let dir = tempfile::tempdir().unwrap();
        let i2c0 = dir.path().join("bus/i2c/devices/i2c-0");
        let i2c1 = dir.path().join("bus/i2c/devices/i2c-1");
        fs::create_dir_all(&i2c0).unwrap();
        fs::create_dir_all(&i2c1).unwrap();
        fs::write(i2c0.join("name"), "i915 gmbus dpb\n").unwrap();
        fs::write(i2c1.join("name"), "SMBus I801 adapter at f040\n").unwrap();

        assert_eq!(discover_i801_bus(dir.path()), Some(1));
    }
}
