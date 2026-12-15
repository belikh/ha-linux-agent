//! Read-only Magnetic Stripe Reader status probe (`0f66:4500` Interface 01,
//! `Usage Page 0xFF45`, `Usage 0x1600`).
//!
//! Safety invariants:
//! - Hard-blocks `0x00 0x40 0x00` (STM32 `NVIC_SystemReset`).
//! - Hard-blocks `0x01 ...` (track/mode switch) so Interface 00 keyboard-wedge
//!   mode stays undisturbed for existing evdev MSR consumers.

use crate::display::open_hidraw_nonblock;
use anyhow::{anyhow, bail, Result};
use std::os::fd::{AsRawFd, OwnedFd};
use std::path::PathBuf;
use std::sync::Mutex;

const MSR_TIMEOUT_MS: i32 = 500;

/// Hard safety gate for 3-byte MSR Output Report `0x1601` payloads.
pub fn validate_msr_payload(p: &[u8; 3]) -> Result<()> {
    if p == &[0x00, 0x40, 0x00] {
        bail!("blocked unsafe MSR payload 0x00 0x40 0x00 (STM32 NVIC_SystemReset)");
    }
    if p[0] == 0x01 {
        bail!("blocked MSR mode-switch opcode 0x01 (MSR probe is strictly read-only)");
    }
    Ok(())
}

/// Decodes the 2-byte MSR Interrupt IN status report (`in[0..1]`).
pub fn decode_msr_status(in_bytes: [u8; 2]) -> String {
    let status = in_bytes[0];
    if status & 0x80 != 0 {
        return "error".to_string();
    }
    let mut tracks = Vec::new();
    if status & 0x04 != 0 {
        tracks.push("T1");
    }
    if status & 0x08 != 0 {
        tracks.push("T2");
    }
    if status & 0x10 != 0 {
        tracks.push("T3");
    }
    if tracks.is_empty() {
        "idle".to_string()
    } else {
        format!("ready ({})", tracks.join("/"))
    }
}

pub trait MsrTransport: Send + Sync {
    fn query_status(&self) -> Result<[u8; 2]>;
}

pub struct LinuxHidrawMsr {
    path: PathBuf,
    fd: Mutex<Option<OwnedFd>>,
}

impl LinuxHidrawMsr {
    pub fn open(path: PathBuf) -> Result<Self> {
        let fd = open_hidraw_nonblock(&path)?;
        Ok(Self {
            path,
            fd: Mutex::new(Some(fd)),
        })
    }

    fn query_once(fd: &OwnedFd) -> Result<[u8; 2]> {
        let payload = [0x00u8, 0x20, 0x00];
        validate_msr_payload(&payload)?;
        let report = [0x00u8, payload[0], payload[1], payload[2]];

        // Drain stale bytes.
        let mut drain = [0u8; 64];
        loop {
            // SAFETY: valid fd and buffer.
            let n = unsafe { libc::read(fd.as_raw_fd(), drain.as_mut_ptr().cast(), drain.len()) };
            if n <= 0 {
                break;
            }
        }

        // SAFETY: valid fd and 4-byte output report.
        let written =
            unsafe { libc::write(fd.as_raw_fd(), report.as_ptr().cast(), report.len()) };
        if written != report.len() as isize {
            let err = std::io::Error::last_os_error();
            return Err(anyhow!("MSR hidraw write failed ({written}): {err}"));
        }

        let mut pfd = libc::pollfd {
            fd: fd.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: valid pollfd pointer.
        let ready = unsafe { libc::poll(&mut pfd, 1, MSR_TIMEOUT_MS) };
        if ready <= 0 {
            return Err(anyhow!("timed out waiting for MSR status reply"));
        }

        let mut reply = [0u8; 2];
        // SAFETY: valid fd and 2-byte buffer.
        let n = unsafe { libc::read(fd.as_raw_fd(), reply.as_mut_ptr().cast(), reply.len()) };
        if n < 2 {
            let err = std::io::Error::last_os_error();
            return Err(anyhow!("reading MSR status failed ({n}): {err}"));
        }
        Ok(reply)
    }
}

impl MsrTransport for LinuxHidrawMsr {
    fn query_status(&self) -> Result<[u8; 2]> {
        let mut guard = self.fd.lock().unwrap_or_else(|e| e.into_inner());
        if guard.is_none() {
            *guard = Some(open_hidraw_nonblock(&self.path)?);
        }
        let first = Self::query_once(guard.as_ref().unwrap());
        if first.is_ok() {
            return first;
        }
        *guard = None;
        let reopened = open_hidraw_nonblock(&self.path)?;
        let res = Self::query_once(&reopened);
        if res.is_ok() {
            *guard = Some(reopened);
        }
        res
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn msr_safety_blocks_reset_and_mode_switch() {
        assert!(validate_msr_payload(&[0x00, 0x40, 0x00]).is_err());
        assert!(validate_msr_payload(&[0x01, 0x17, 0x00]).is_err());
        assert!(validate_msr_payload(&[0x00, 0x20, 0x00]).is_ok());
    }

    #[test]
    fn decode_msr_status_handles_tracks_and_errors() {
        assert_eq!(decode_msr_status([0x1C, 0x00]), "ready (T1/T2/T3)");
        assert_eq!(decode_msr_status([0x0C, 0x00]), "ready (T1/T2)");
        assert_eq!(decode_msr_status([0x00, 0x00]), "idle");
        assert_eq!(decode_msr_status([0x80, 0x00]), "error");
    }
}
