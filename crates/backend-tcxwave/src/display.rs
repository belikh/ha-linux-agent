//! 2x20 Customer LCD (`0f66:4500` Interface 02, `Usage Page 0xFF45`,
//! `Usage 0x2600`) and NCT6793D `pwm4` (Bank 8 Reg 0x09) backlight control.
//!
//! Safety invariants:
//! - Hard-refuses to open Interface 03 (`/dev/hidraw3`) or any hidraw whose
//!   report descriptor contains `[0x0a, 0x00, 0xa0]` (`Usage 0xA000` FW upgrade).
//! - Hard-blocks `0x00 0x40` (STM32 `NVIC_SystemReset`), `0xA8`, and CGRAM `slot > 7`.

use anyhow::{anyhow, bail, Result};
use std::ffi::CString;
use std::fs;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::Mutex;

pub const VID_TOSHIBA: &str = "0f66";
pub const PID_TCXWAVE_IO: &str = "4500";
/// HID report descriptor byte sequence for Usage `0xA000` (Firmware Upgrade).
pub const USAGE_FW_UPGRADE_PATTERN: &[u8] = &[0x0a, 0x00, 0xa0];

const HID_ACK_TIMEOUT_MS: i32 = 500;

/// Verifies via sysfs that `hidraw_name` belongs to Toshiba `0f66:4500` on
/// `expected_iface` (`"01"` or `"02"`) and is strictly NOT Interface 03 or
/// Usage `0xA000` (firmware upgrade).
pub fn validate_hidraw_safety(
    sysfs_root: &Path,
    hidraw_name: &str,
    expected_iface: &str,
) -> Result<()> {
    if expected_iface == "03" {
        bail!("refusing to target TCxWave firmware upgrade interface 03");
    }
    let dev_dir = sysfs_root.join("class/hidraw").join(hidraw_name).join("device");
    if !dev_dir.exists() {
        bail!("sysfs device path {} does not exist", dev_dir.display());
    }

    // 1. Check report_descriptor for Usage 0xA000 (firmware upgrade).
    let rdesc_path = dev_dir.join("report_descriptor");
    if let Ok(rdesc) = fs::read(&rdesc_path) {
        if rdesc
            .windows(USAGE_FW_UPGRADE_PATTERN.len())
            .any(|w| w == USAGE_FW_UPGRADE_PATTERN)
        {
            bail!(
                "refusing to open {hidraw_name}: report descriptor contains Usage 0xA000 (firmware upgrade)"
            );
        }
    }

    // 2. Walk up to 5 ancestor directories to locate USB interface & device descriptors.
    let canonical = fs::canonicalize(&dev_dir).unwrap_or(dev_dir);
    let mut iface_num: Option<String> = None;
    let mut vid: Option<String> = None;
    let mut pid: Option<String> = None;

    let mut cursor: Option<&Path> = Some(canonical.as_path());
    for _ in 0..6 {
        let Some(dir) = cursor else { break };
        if iface_num.is_none() {
            if let Ok(v) = fs::read_to_string(dir.join("bInterfaceNumber")) {
                iface_num = Some(v.trim().to_ascii_lowercase());
            }
        }
        if vid.is_none() {
            if let Ok(v) = fs::read_to_string(dir.join("idVendor")) {
                vid = Some(v.trim().to_ascii_lowercase());
            }
        }
        if pid.is_none() {
            if let Ok(v) = fs::read_to_string(dir.join("idProduct")) {
                pid = Some(v.trim().to_ascii_lowercase());
            }
        }
        if iface_num.is_some() && vid.is_some() && pid.is_some() {
            break;
        }
        cursor = dir.parent();
    }

    if iface_num.as_deref() == Some("03") {
        bail!("refusing to open {hidraw_name}: bInterfaceNumber is 03 (firmware upgrade)");
    }
    if vid.as_deref() != Some(VID_TOSHIBA) || pid.as_deref() != Some(PID_TCXWAVE_IO) {
        bail!(
            "{hidraw_name} is not Toshiba {VID_TOSHIBA}:{PID_TCXWAVE_IO} (found {:?}:{:?})",
            vid,
            pid
        );
    }
    if iface_num.as_deref() != Some(expected_iface) {
        bail!(
            "{hidraw_name} interface {:?} does not match expected {expected_iface}",
            iface_num
        );
    }
    Ok(())
}

/// Discovers a validated hidraw node for `0f66:4500` on `expected_iface`,
/// preferring `/dev/<preferred_symlink>` (from `99-toshiba-tcxwave.rules`).
pub fn discover_hidraw(
    sysfs_root: &Path,
    dev_root: &Path,
    preferred_symlink: &str,
    expected_iface: &str,
) -> Option<PathBuf> {
    let preferred = dev_root.join(preferred_symlink);
    if preferred.exists() {
        let resolved = fs::canonicalize(&preferred).unwrap_or_else(|_| preferred.clone());
        if let Some(name) = resolved.file_name().and_then(|n| n.to_str()) {
            if validate_hidraw_safety(sysfs_root, name, expected_iface).is_ok() {
                return Some(preferred);
            }
        }
    }

    let entries = fs::read_dir(sysfs_root.join("class/hidraw")).ok()?;
    let mut names: Vec<String> = entries
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with("hidraw"))
        .collect();
    names.sort();

    for name in names {
        if validate_hidraw_safety(sysfs_root, &name, expected_iface).is_ok() {
            let dev_path = dev_root.join(&name);
            if dev_path.exists() {
                return Some(dev_path);
            }
        }
    }
    None
}

/// Hard safety gate for 23-byte 2x20 LCD payloads (before Report ID 0 prefix).
pub fn validate_lcd_payload(p: &[u8; 23]) -> Result<()> {
    if p[0] == 0x00 && p[1] == 0x40 {
        bail!("blocked unsafe LCD payload 0x00 0x40 (STM32 NVIC_SystemReset)");
    }
    if p[0] == 0xA8 {
        bail!("blocked unsafe LCD payload opcode 0xA8");
    }
    if p[0] == 0x40 && p[1] > 7 {
        bail!(
            "blocked out-of-range CGRAM slot {} (valid range is 0..=7)",
            p[1]
        );
    }
    Ok(())
}

pub fn xor_checksum(bytes: &[u8]) -> u8 {
    bytes.iter().fold(0u8, |acc, &b| acc ^ b)
}

/// Encodes UTF-8 text into a 20-byte Windows-1252 line, padded with spaces.
pub fn encode_cp1252_20(text: &str) -> [u8; 20] {
    let mut out = [b' '; 20];
    let mut idx = 0usize;
    for ch in text.chars() {
        if idx >= 20 {
            break;
        }
        let byte = match ch {
            '\r' | '\n' | '\t' => b' ',
            c if c.is_control() => continue,
            '\u{2018}' | '\u{2019}' => b'\'',
            '\u{201C}' | '\u{201D}' => b'"',
            '\u{2013}' | '\u{2014}' => b'-',
            '\u{2026}' => b'.',
            '\u{20AC}' => 0x80, // Euro sign in CP1252
            c if (0x20..=0x7E).contains(&(c as u32)) => c as u8,
            c if (0xA0..=0xFF).contains(&(c as u32)) => c as u8,
            _ => b'?',
        };
        out[idx] = byte;
        idx += 1;
    }
    out
}

/// Builds the 24-byte HID report selecting CP1252 codepage (`0x41 0x22`).
pub fn build_codepage_cp1252_report() -> [u8; 24] {
    let mut report = [0u8; 24];
    report[0] = 0x00; // Report ID 0
    report[1] = 0x41;
    report[2] = 0x22;
    report
}

/// Builds the 24-byte HID report to clear line 1 or line 2 (cursor hidden).
pub fn build_clear_line_report(line: u8) -> Result<[u8; 24]> {
    if line != 1 && line != 2 {
        bail!("invalid LCD line {line} (must be 1 or 2)");
    }
    let mut payload = [0u8; 23];
    payload[0] = line;
    payload[1] = 0x28; // hide cursor
    validate_lcd_payload(&payload)?;
    let mut report = [0u8; 24];
    report[0] = 0x00;
    report[1..].copy_from_slice(&payload);
    Ok(report)
}

/// Builds the 24-byte HID report to write 20 CP1252 characters to line 1 or 2.
pub fn build_write_line_report(line: u8, text: &str) -> Result<[u8; 24]> {
    if line != 1 && line != 2 {
        bail!("invalid LCD line {line} (must be 1 or 2)");
    }
    let mut payload = [0u8; 23];
    payload[0] = 0x80 + line;
    payload[1] = 0x28; // hide cursor
    let encoded = encode_cp1252_20(text);
    payload[2..22].copy_from_slice(&encoded);
    payload[22] = xor_checksum(&payload[0..22]);
    validate_lcd_payload(&payload)?;

    let mut report = [0u8; 24];
    report[0] = 0x00;
    report[1..].copy_from_slice(&payload);
    Ok(report)
}

/// Formats an HA `notify` payload (either plain text or JSON `{"title","message"}`)
/// into two 20-character lines for the 2x20 LCD.
pub fn format_notify_lines(payload: &str) -> (String, String) {
    let trimmed = payload.trim();
    if let Ok(serde_json::Value::Object(map)) = serde_json::from_str::<serde_json::Value>(trimmed) {
        let title = map
            .get("title")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim();
        let message = map
            .get("message")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim();
        if !title.is_empty() {
            return (title.to_string(), message.to_string());
        }
        return wrap_two_lines(message);
    }
    wrap_two_lines(trimmed)
}

fn wrap_two_lines(text: &str) -> (String, String) {
    if let Some((l1, l2)) = text.split_once('\n') {
        return (l1.trim().to_string(), l2.trim().to_string());
    }
    if text.chars().count() <= 20 {
        return (text.to_string(), String::new());
    }
    // Word-wrap at or before 20 characters.
    let mut line1 = String::new();
    let mut line2 = String::new();
    let mut on_second = false;
    for word in text.split_whitespace() {
        if !on_second {
            let needed = if line1.is_empty() {
                word.chars().count()
            } else {
                line1.chars().count() + 1 + word.chars().count()
            };
            if needed <= 20 {
                if !line1.is_empty() {
                    line1.push(' ');
                }
                line1.push_str(word);
                continue;
            }
            if line1.is_empty() {
                let first: String = word.chars().take(20).collect();
                let rest: String = word.chars().skip(20).take(20).collect();
                return (first, rest);
            }
            on_second = true;
        }
        if !line2.is_empty() {
            line2.push(' ');
        }
        line2.push_str(word);
    }
    (line1, line2)
}

/// Low-level HID transport for the 2x20 Customer Display.
pub trait LcdTransport: Send + Sync {
    fn send_report(&self, report: &[u8; 24]) -> Result<[u8; 8]>;
}

/// Linux `/dev/hidraw*` transport with automatic reopen on transient I/O errors.
pub struct LinuxHidrawLcd {
    path: PathBuf,
    fd: Mutex<Option<OwnedFd>>,
}

impl LinuxHidrawLcd {
    pub fn open(path: PathBuf) -> Result<Self> {
        let fd = open_hidraw_nonblock(&path)?;
        Ok(Self {
            path,
            fd: Mutex::new(Some(fd)),
        })
    }

    fn send_once(fd: &OwnedFd, report: &[u8; 24]) -> Result<[u8; 8]> {
        // Drain any stale input reports before sending.
        let mut drain = [0u8; 64];
        loop {
            // SAFETY: valid fd and buffer.
            let n = unsafe { libc::read(fd.as_raw_fd(), drain.as_mut_ptr().cast(), drain.len()) };
            if n <= 0 {
                break;
            }
        }

        // SAFETY: valid fd and 24-byte report buffer.
        let written =
            unsafe { libc::write(fd.as_raw_fd(), report.as_ptr().cast(), report.len()) };
        if written != report.len() as isize {
            let err = std::io::Error::last_os_error();
            return Err(anyhow!("hidraw write failed ({written}): {err}"));
        }

        let mut pfd = libc::pollfd {
            fd: fd.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: valid pollfd pointer.
        let ready = unsafe { libc::poll(&mut pfd, 1, HID_ACK_TIMEOUT_MS) };
        if ready <= 0 {
            return Err(anyhow!("timed out waiting for 2x20 LCD ACK"));
        }

        let mut ack = [0u8; 8];
        // SAFETY: valid fd and 8-byte buffer.
        let n = unsafe { libc::read(fd.as_raw_fd(), ack.as_mut_ptr().cast(), ack.len()) };
        if n < 1 {
            let err = std::io::Error::last_os_error();
            return Err(anyhow!("reading 2x20 LCD ACK failed: {err}"));
        }
        if ack[0] & 0x80 != 0 {
            bail!("2x20 LCD returned NAK (0x{:02X})", ack[0]);
        }
        if ack[0] & 0x01 == 0 {
            bail!("2x20 LCD returned unexpected status 0x{:02X}", ack[0]);
        }
        Ok(ack)
    }
}

impl LcdTransport for LinuxHidrawLcd {
    fn send_report(&self, report: &[u8; 24]) -> Result<[u8; 8]> {
        let mut guard = self.fd.lock().unwrap_or_else(|e| e.into_inner());
        if guard.is_none() {
            *guard = Some(open_hidraw_nonblock(&self.path)?);
        }
        let first = Self::send_once(guard.as_ref().unwrap(), report);
        if first.is_ok() {
            return first;
        }
        // Reopen once in case of USB reset/re-enumeration.
        *guard = None;
        let reopened = open_hidraw_nonblock(&self.path)?;
        let res = Self::send_once(&reopened, report);
        if res.is_ok() {
            *guard = Some(reopened);
        }
        res
    }
}

pub(crate) fn open_hidraw_nonblock(path: &Path) -> Result<OwnedFd> {
    let cpath = CString::new(path.to_string_lossy().as_bytes())?;
    // SAFETY: valid NUL-terminated path; return value is checked.
    let raw_fd = unsafe {
        libc::open(
            cpath.as_ptr(),
            libc::O_RDWR | libc::O_NONBLOCK | libc::O_CLOEXEC,
        )
    };
    if raw_fd < 0 {
        let err = std::io::Error::last_os_error();
        return Err(anyhow!("opening {}: {err}", path.display()));
    }
    // SAFETY: newly opened valid file descriptor.
    Ok(unsafe { OwnedFd::from_raw_fd(raw_fd) })
}

pub struct CustomerDisplay<T: LcdTransport> {
    transport: T,
    codepage_ready: AtomicBool,
    lines: Mutex<(String, String)>,
}

impl<T: LcdTransport> CustomerDisplay<T> {
    pub fn new(transport: T) -> Self {
        Self {
            transport,
            codepage_ready: AtomicBool::new(false),
            lines: Mutex::new((String::new(), String::new())),
        }
    }

    fn ensure_codepage(&self) -> Result<()> {
        if !self.codepage_ready.load(Ordering::Acquire) {
            self.transport.send_report(&build_codepage_cp1252_report())?;
            self.codepage_ready.store(true, Ordering::Release);
        }
        Ok(())
    }

    pub fn write_line(&self, line: u8, text: &str) -> Result<()> {
        self.ensure_codepage()?;
        let report = build_write_line_report(line, text)?;
        self.transport.send_report(&report)?;
        let mut guard = self.lines.lock().unwrap_or_else(|e| e.into_inner());
        let clipped: String = text.chars().take(20).collect();
        if line == 1 {
            guard.0 = clipped;
        } else {
            guard.1 = clipped;
        }
        Ok(())
    }

    pub fn write_both(&self, line1: &str, line2: &str) -> Result<()> {
        self.write_line(1, line1)?;
        self.write_line(2, line2)?;
        Ok(())
    }

    pub fn clear(&self) -> Result<()> {
        self.transport.send_report(&build_clear_line_report(1)?)?;
        self.transport.send_report(&build_clear_line_report(2)?)?;
        let mut guard = self.lines.lock().unwrap_or_else(|e| e.into_inner());
        guard.0.clear();
        guard.1.clear();
        Ok(())
    }

    pub fn current_lines(&self) -> (String, String) {
        self.lines.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

/// Discovers NCT6793D hwmon `pwm4` (2x20 customer LCD backlight, 0..=255).
pub fn discover_nct_pwm4(sysfs_root: &Path) -> Option<PathBuf> {
    let entries = fs::read_dir(sysfs_root.join("class/hwmon")).ok()?;
    let mut dirs: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    dirs.sort();
    for dir in dirs {
        if let Ok(name) = fs::read_to_string(dir.join("name")) {
            let trimmed = name.trim();
            if trimmed.starts_with("nct6793") || trimmed == "nct6775" {
                let pwm4 = dir.join("pwm4");
                if pwm4.is_file() {
                    return Some(pwm4);
                }
            }
        }
    }
    None
}

/// Backlight controller over NCT6793D hwmon `pwm4` (0..=255).
pub struct LcdPwmBacklight {
    pwm_path: PathBuf,
    last_nonzero: AtomicU8,
}

impl LcdPwmBacklight {
    pub fn new(pwm_path: PathBuf) -> Self {
        let initial = fs::read_to_string(&pwm_path)
            .ok()
            .and_then(|s| s.trim().parse::<u8>().ok())
            .filter(|&v| v > 0)
            .unwrap_or(255);
        Self {
            pwm_path,
            last_nonzero: AtomicU8::new(initial),
        }
    }

    pub fn path(&self) -> &Path {
        &self.pwm_path
    }

    pub fn read_pwm(&self) -> Option<u8> {
        let val = fs::read_to_string(&self.pwm_path)
            .ok()?
            .trim()
            .parse::<u8>()
            .ok()?;
        if val > 0 {
            self.last_nonzero.store(val, Ordering::Relaxed);
        }
        Some(val)
    }

    pub fn set_pwm(&self, val: u8) -> Result<()> {
        if val > 0 {
            self.last_nonzero.store(val, Ordering::Relaxed);
        }
        fs::write(&self.pwm_path, val.to_string())
            .map_err(|e| anyhow!("writing {} to {}: {e}", val, self.pwm_path.display()))
    }

    pub fn set_power(&self, on: bool) -> Result<()> {
        if on {
            let target = self.last_nonzero.load(Ordering::Relaxed).max(1);
            self.set_pwm(target)
        } else {
            // Remember current non-zero value before turning off.
            let _ = self.read_pwm();
            self.set_pwm(0)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct MockLcd {
        reports: Mutex<Vec<[u8; 24]>>,
    }

    impl MockLcd {
        fn new() -> Self {
            Self {
                reports: Mutex::new(Vec::new()),
            }
        }

        fn recorded(&self) -> Vec<[u8; 24]> {
            self.reports.lock().unwrap().clone()
        }
    }

    impl LcdTransport for MockLcd {
        fn send_report(&self, report: &[u8; 24]) -> Result<[u8; 8]> {
            self.reports.lock().unwrap().push(*report);
            Ok([0x01, 0, 0, 0, 0, 0, 0, 0])
        }
    }

    #[test]
    fn hard_safety_blocks_dangerous_lcd_payloads() {
        let mut reset = [0u8; 23];
        reset[0] = 0x00;
        reset[1] = 0x40;
        assert!(validate_lcd_payload(&reset).is_err());

        let mut a8 = [0u8; 23];
        a8[0] = 0xA8;
        assert!(validate_lcd_payload(&a8).is_err());

        let mut bad_cgram = [0u8; 23];
        bad_cgram[0] = 0x40;
        bad_cgram[1] = 8;
        assert!(validate_lcd_payload(&bad_cgram).is_err());

        let mut ok_cgram = [0u8; 23];
        ok_cgram[0] = 0x40;
        ok_cgram[1] = 7;
        assert!(validate_lcd_payload(&ok_cgram).is_ok());
    }

    #[test]
    fn validate_hidraw_safety_rejects_interface_03_and_usage_a000() {
        let dir = tempfile::tempdir().unwrap();
        let sys = dir.path();

        // Build USB device -> Interface 02 (valid LCD) and Interface 03 (FW upgrade)
        let usb_dev = sys.join("devices/usb1/1-1");
        fs::create_dir_all(&usb_dev).unwrap();
        fs::write(usb_dev.join("idVendor"), "0f66\n").unwrap();
        fs::write(usb_dev.join("idProduct"), "4500\n").unwrap();

        let if2 = usb_dev.join("1-1:1.2/hid0");
        fs::create_dir_all(&if2).unwrap();
        fs::write(usb_dev.join("1-1:1.2/bInterfaceNumber"), "02\n").unwrap();
        fs::write(if2.join("report_descriptor"), [0x06, 0x45, 0xff, 0x0a, 0x00, 0x26]).unwrap();

        let if3 = usb_dev.join("1-1:1.3/hid1");
        fs::create_dir_all(&if3).unwrap();
        fs::write(usb_dev.join("1-1:1.3/bInterfaceNumber"), "03\n").unwrap();
        fs::write(if3.join("report_descriptor"), [0x06, 0x45, 0xff, 0x0a, 0x00, 0xa0]).unwrap();

        fs::create_dir_all(sys.join("class/hidraw/hidraw2")).unwrap();
        fs::create_dir_all(sys.join("class/hidraw/hidraw3")).unwrap();
        std::os::unix::fs::symlink(&if2, sys.join("class/hidraw/hidraw2/device")).unwrap();
        std::os::unix::fs::symlink(&if3, sys.join("class/hidraw/hidraw3/device")).unwrap();

        assert!(validate_hidraw_safety(sys, "hidraw2", "02").is_ok());
        assert!(validate_hidraw_safety(sys, "hidraw2", "01").is_err());
        assert!(validate_hidraw_safety(sys, "hidraw3", "02").is_err());
        assert!(validate_hidraw_safety(sys, "hidraw3", "03").is_err());
    }

    #[test]
    fn cp1252_encoding_checksum_and_notify_wrapping() {
        let encoded = encode_cp1252_20("22.5°C — OK");
        assert_eq!(&encoded[..11], b"22.5\xb0C - OK");
        assert_eq!(&encoded[11..], b"         ");

        let report = build_write_line_report(1, "HELLO").unwrap();
        assert_eq!(report[0], 0x00);
        assert_eq!(report[1], 0x81);
        assert_eq!(report[2], 0x28);
        assert_eq!(&report[3..8], b"HELLO");
        assert_eq!(report[23], xor_checksum(&report[1..23]));

        assert_eq!(
            format_notify_lines(r#"{"title":"Doorbell","message":"Front door"}"#),
            ("Doorbell".to_string(), "Front door".to_string())
        );
        assert_eq!(
            format_notify_lines("Washing machine finished cycle"),
            ("Washing machine".to_string(), "finished cycle".to_string())
        );
    }

    #[test]
    fn customer_display_initialises_codepage_once_and_tracks_lines() {
        let lcd = CustomerDisplay::new(MockLcd::new());
        lcd.write_both("Kitchen", "22.5°C").unwrap();
        assert_eq!(
            lcd.current_lines(),
            ("Kitchen".to_string(), "22.5°C".to_string())
        );
        let reports = lcd.transport.recorded();
        assert_eq!(reports.len(), 3); // CP1252 init + line1 + line2
        assert_eq!(reports[0][1], 0x41);
        assert_eq!(reports[0][2], 0x22);
        assert_eq!(reports[1][1], 0x81);
        assert_eq!(reports[2][1], 0x82);

        lcd.clear().unwrap();
        assert_eq!(lcd.current_lines(), (String::new(), String::new()));
    }

    #[test]
    fn nct_pwm4_backlight_persists_last_nonzero_across_off_on() {
        let dir = tempfile::tempdir().unwrap();
        let hwmon = dir.path().join("class/hwmon/hwmon4");
        fs::create_dir_all(&hwmon).unwrap();
        fs::write(hwmon.join("name"), "nct6793\n").unwrap();
        fs::write(hwmon.join("pwm4"), "180\n").unwrap();

        let pwm_path = discover_nct_pwm4(dir.path()).expect("pwm4 found");
        let bl = LcdPwmBacklight::new(pwm_path.clone());
        assert_eq!(bl.read_pwm(), Some(180));

        bl.set_power(false).unwrap();
        assert_eq!(fs::read_to_string(&pwm_path).unwrap(), "0");

        bl.set_power(true).unwrap();
        assert_eq!(fs::read_to_string(&pwm_path).unwrap(), "180");

        bl.set_pwm(96).unwrap();
        assert_eq!(fs::read_to_string(&pwm_path).unwrap(), "96");
    }
}
