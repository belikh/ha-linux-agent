//! Pure-Rust parsers for Linux `/proc/net/*` and `/sys/class/net/*` files,
//! plus wrap-safe throughput rate math and primary interface selection.

use std::collections::HashMap;
use std::fs;
use std::net::Ipv4Addr;
use std::path::Path;
use std::time::Duration;

/// Byte counters for one network interface from `/proc/net/dev`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NetDevCounters {
    pub rx_bytes: u64,
    pub tx_bytes: u64,
}

/// Signal readings for one wireless interface from `/proc/net/wireless`.
#[derive(Debug, Clone, PartialEq)]
pub struct WirelessStats {
    pub interface: String,
    /// Link quality (typically 0..=70 on Linux cfg80211 drivers).
    pub link_quality: f64,
    /// Signal level in dBm (negative on modern drivers) or raw level.
    pub signal_level: f64,
}

impl WirelessStats {
    /// Converts `/proc/net/wireless` readings into a 0..=100 percentage.
    ///
    /// Prefers dBm mapping (`-100 dBm -> 0%`, `-50 dBm -> 100%`) when
    /// `signal_level` is negative; otherwise scales `link_quality` against the
    /// standard Linux `0..=70` ceiling.
    pub fn signal_percent(&self) -> u8 {
        let pct = if self.signal_level < 0.0 {
            ((self.signal_level + 100.0) * 2.0).clamp(0.0, 100.0)
        } else {
            ((self.link_quality / 70.0) * 100.0).clamp(0.0, 100.0)
        };
        pct.round() as u8
    }
}

/// Parses `/proc/net/dev` content into a map of `interface_name -> NetDevCounters`.
pub fn parse_proc_net_dev(contents: &str) -> HashMap<String, NetDevCounters> {
    let mut out = HashMap::new();
    for line in contents.lines().skip(2) {
        let Some((iface_raw, rest)) = line.split_once(':') else {
            continue;
        };
        let iface = iface_raw.trim();
        if iface.is_empty() {
            continue;
        }
        let mut fields = rest.split_whitespace();
        let Some(rx_str) = fields.next() else {
            continue;
        };
        // Fields 1..=7 are rx packets/errs/drop/fifo/frame/compressed/multicast;
        // field 8 (the 9th field, index 8) is tx_bytes.
        let Some(tx_str) = fields.nth(7) else {
            continue;
        };
        if let (Ok(rx_bytes), Ok(tx_bytes)) = (rx_str.parse::<u64>(), tx_str.parse::<u64>()) {
            out.insert(iface.to_string(), NetDevCounters { rx_bytes, tx_bytes });
        }
    }
    out
}

/// Parses `/proc/net/wireless` content into per-interface signal readings.
pub fn parse_proc_net_wireless(contents: &str) -> Vec<WirelessStats> {
    let mut out = Vec::new();
    for line in contents.lines().skip(2) {
        let Some((iface_raw, rest)) = line.split_once(':') else {
            continue;
        };
        let iface = iface_raw.trim();
        if iface.is_empty() {
            continue;
        }
        let fields: Vec<&str> = rest.split_whitespace().collect();
        // Format: status link level noise nwid crypt frag retry misc beacon
        if fields.len() < 3 {
            continue;
        }
        let link = fields[1].trim_end_matches('.').parse::<f64>();
        let level = fields[2].trim_end_matches('.').parse::<f64>();
        if let (Ok(link_quality), Ok(signal_level)) = (link, level) {
            out.push(WirelessStats {
                interface: iface.to_string(),
                link_quality,
                signal_level,
            });
        }
    }
    out
}

/// Computes the byte delta between two monotonic counter readings, handling
/// both 32-bit and 64-bit counter wrap-around.
pub fn counter_delta(prev: u64, curr: u64) -> u64 {
    if curr >= prev {
        curr - prev
    } else if prev <= u32::MAX as u64 {
        // 32-bit kernel interface counter wrap-around.
        (u32::MAX as u64 - prev) + 1 + curr
    } else {
        // 64-bit wrap-around.
        curr.wrapping_sub(prev)
    }
}

/// Computes throughput in SI `kB/s` (1000 bytes/sec), rounded to 1 decimal place.
/// Returns `None` if `elapsed` is zero.
pub fn compute_rate_kbps(prev_bytes: u64, curr_bytes: u64, elapsed: Duration) -> Option<f64> {
    let secs = elapsed.as_secs_f64();
    if secs <= 0.0 {
        return None;
    }
    let delta = counter_delta(prev_bytes, curr_bytes);
    let kbps = (delta as f64 / 1000.0) / secs;
    Some((kbps * 10.0).round() / 10.0)
}

/// Metadata for selecting a primary network interface.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InterfaceCandidate {
    pub name: String,
    pub operstate_up: bool,
    pub is_loopback: bool,
}

/// Returns `true` for well-known virtual/container/bridge interface prefixes
/// that should be deprioritised when a physical/host interface is UP.
fn is_virtual_interface(name: &str) -> bool {
    const PREFIXES: &[&str] = &[
        "docker", "veth", "br-", "virbr", "cni", "flannel", "podman", "tun", "tap", "tailscale",
        "wg", "dummy", "lo",
    ];
    PREFIXES.iter().any(|p| name.starts_with(p))
}

/// Selects the primary interface to monitor.
///
/// If `configured` is non-empty, picks the first configured interface that is
/// currently UP (or the first configured interface that exists in `candidates`).
/// Otherwise auto-detects the best non-loopback UP interface, preferring
/// physical interfaces over virtual/bridge interfaces.
pub fn select_primary_interface(
    configured: &[String],
    candidates: &[InterfaceCandidate],
) -> Option<String> {
    if !configured.is_empty() {
        for wanted in configured {
            if candidates
                .iter()
                .any(|c| c.name == *wanted && c.operstate_up)
            {
                return Some(wanted.clone());
            }
        }
        for wanted in configured {
            if candidates.iter().any(|c| c.name == *wanted) {
                return Some(wanted.clone());
            }
        }
        return None;
    }

    let mut non_loopback_up: Vec<&InterfaceCandidate> = candidates
        .iter()
        .filter(|c| !c.is_loopback && c.operstate_up)
        .collect();
    non_loopback_up.sort_by(|a, b| {
        let a_virt = is_virtual_interface(&a.name);
        let b_virt = is_virtual_interface(&b.name);
        a_virt.cmp(&b_virt).then_with(|| a.name.cmp(&b.name))
    });

    non_loopback_up.first().map(|c| c.name.clone())
}

/// Reads `/sys/class/net` to enumerate interface candidates with operstate.
pub fn read_sys_class_net() -> Vec<InterfaceCandidate> {
    let Ok(entries) = fs::read_dir("/sys/class/net") else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        let path = entry.path();
        let operstate = fs::read_to_string(path.join("operstate"))
            .map(|s| s.trim().eq_ignore_ascii_case("up"))
            .unwrap_or(false);
        let is_loopback = name == "lo"
            || fs::read_to_string(path.join("type"))
                .ok()
                .and_then(|s| s.trim().parse::<u32>().ok())
                == Some(772); // ARPHRD_LOOPBACK
        out.push(InterfaceCandidate {
            name,
            operstate_up: operstate,
            is_loopback,
        });
    }
    out
}

/// Returns `true` if any interface in `/sys/class/net` exposes a `wireless`
/// directory or `/proc/net/wireless` lists an interface.
pub fn detect_sysfs_wireless() -> bool {
    if let Ok(content) = fs::read_to_string("/proc/net/wireless") {
        if !parse_proc_net_wireless(&content).is_empty() {
            return true;
        }
    }
    let Ok(entries) = fs::read_dir("/sys/class/net") else {
        return false;
    };
    entries
        .flatten()
        .any(|e| Path::new(&e.path()).join("wireless").exists())
}

/// Parses `/proc/net/fib_trie` to extract local host IPv4 addresses
/// (`/32 host LOCAL`), skipping loopback (`127.0.0.0/8`) and link-local
/// (`169.254.0.0/16`) addresses.
pub fn parse_fib_trie_local_ipv4s(contents: &str) -> Vec<Ipv4Addr> {
    let mut results = Vec::new();
    let mut last_ip: Option<Ipv4Addr> = None;

    for line in contents.lines() {
        let trimmed = line.trim();
        if let Some(ip_str) = trimmed.strip_prefix("|-- ") {
            last_ip = ip_str.trim().parse::<Ipv4Addr>().ok();
        } else if trimmed.starts_with("/32 host LOCAL") {
            if let Some(ip) = last_ip {
                if !ip.is_loopback() && !ip.is_link_local() && !ip.is_unspecified() && !results.contains(&ip) {
                    results.push(ip);
                }
            }
        }
    }
    results
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_PROC_NET_DEV: &str = "\
Inter-|   Receive                                                |  Transmit
 face |bytes    packets errs drop fifo frame compressed multicast|bytes    packets errs drop fifo colls carrier compressed
    lo: 1234567   12345    0    0    0     0          0         0  1234567   12345    0    0    0     0       0          0
  eth0: 987654321  100000    0    0    0     0          0         0 123456789   50000    0    0    0     0       0          0
wlan0:    4096      40    0    0    0     0          0         0     8192      80    0    0    0     0       0          0
";

    #[test]
    fn parses_proc_net_dev() {
        let map = parse_proc_net_dev(SAMPLE_PROC_NET_DEV);
        assert_eq!(map.len(), 3);
        assert_eq!(
            map.get("eth0"),
            Some(&NetDevCounters {
                rx_bytes: 987_654_321,
                tx_bytes: 123_456_789,
            })
        );
        assert_eq!(
            map.get("wlan0"),
            Some(&NetDevCounters {
                rx_bytes: 4096,
                tx_bytes: 8192,
            })
        );
    }

    #[test]
    fn computes_rate_delta_and_handles_counter_wraps() {
        // Normal delta: 50_000 bytes over 2 seconds = 25.0 kB/s.
        assert_eq!(
            compute_rate_kbps(100_000, 150_000, Duration::from_secs(2)),
            Some(25.0)
        );
        // Zero elapsed returns None.
        assert_eq!(compute_rate_kbps(100, 200, Duration::ZERO), None);

        // 32-bit counter wrap: prev = u32::MAX - 999, curr = 1000 => delta = 2000 bytes / 1s = 2.0 kB/s.
        let prev32 = u32::MAX as u64 - 999;
        assert_eq!(counter_delta(prev32, 1000), 2000);
        assert_eq!(
            compute_rate_kbps(prev32, 1000, Duration::from_secs(1)),
            Some(2.0)
        );

        // 64-bit counter wrap: prev = u64::MAX - 499, curr = 500 => delta = 1000 bytes / 1s = 1.0 kB/s.
        let prev64 = u64::MAX - 499;
        assert_eq!(counter_delta(prev64, 500), 1000);
        assert_eq!(
            compute_rate_kbps(prev64, 500, Duration::from_secs(1)),
            Some(1.0)
        );
    }

    #[test]
    fn parses_proc_net_wireless_and_converts_signal() {
        let sample = "\
Inter-| sta-|   Quality        |   Discarded packets               | Missed | WE
 face | tus | link level noise |  nwid  crypt   frag  retry   misc | beacon | 22
 wlp2s0: 0000   56.  -54.  -256        0      0      0      0      0        0
 wlan1:  0000   35.   0.   -256        0      0      0      0      0        0
";
        let stats = parse_proc_net_wireless(sample);
        assert_eq!(stats.len(), 2);
        assert_eq!(stats[0].interface, "wlp2s0");
        assert_eq!(stats[0].link_quality, 56.0);
        assert_eq!(stats[0].signal_level, -54.0);
        // (-54 + 100) * 2 = 92%
        assert_eq!(stats[0].signal_percent(), 92);

        assert_eq!(stats[1].interface, "wlan1");
        // 35 / 70 * 100 = 50%
        assert_eq!(stats[1].signal_percent(), 50);
    }

    #[test]
    fn selects_primary_interface_preferring_physical_up() {
        let candidates = vec![
            InterfaceCandidate {
                name: "lo".into(),
                operstate_up: true,
                is_loopback: true,
            },
            InterfaceCandidate {
                name: "docker0".into(),
                operstate_up: true,
                is_loopback: false,
            },
            InterfaceCandidate {
                name: "enp0s31f6".into(),
                operstate_up: false,
                is_loopback: false,
            },
            InterfaceCandidate {
                name: "wlp2s0".into(),
                operstate_up: true,
                is_loopback: false,
            },
        ];

        // Auto-detect skips lo, down enp0s31f6, and deprioritises docker0 -> picks wlp2s0.
        assert_eq!(
            select_primary_interface(&[], &candidates).as_deref(),
            Some("wlp2s0")
        );

        // Explicit config overrides auto-detection.
        assert_eq!(
            select_primary_interface(&["docker0".into(), "wlp2s0".into()], &candidates).as_deref(),
            Some("docker0")
        );

        // Explicit config picks first UP interface if earlier ones are down.
        assert_eq!(
            select_primary_interface(&["enp0s31f6".into(), "wlp2s0".into()], &candidates)
                .as_deref(),
            Some("wlp2s0")
        );
    }

    #[test]
    fn parses_fib_trie_local_ipv4s_skipping_loopback() {
        let sample = "\
Main:
  +-- 0.0.0.0/0 3 0 5
     |-- 0.0.0.0
        /0 universe UNICAST
     +-- 10.1.1.0/24 2 0 2
        |-- 10.1.1.50
           /32 host LOCAL
     +-- 127.0.0.0/8 2 0 2
        |-- 127.0.0.1
           /32 host LOCAL
     +-- 169.254.0.0/16 2 0 2
        |-- 169.254.12.34
           /32 host LOCAL
";
        let ips = parse_fib_trie_local_ipv4s(sample);
        assert_eq!(ips, vec![Ipv4Addr::new(10, 1, 1, 50)]);
    }
}
