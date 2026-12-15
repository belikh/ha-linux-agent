use async_trait::async_trait;
use ha_agent_core::config::HardwareBackendConfig;
use ha_agent_core::model::{CommandDescriptor, SensorDescriptor, SensorState};
use ha_agent_core::{CommandBackend, SensorBackend};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Instant;
use tracing::{info, warn};

const GPU_HWMON_DRIVERS: &[&str] = &["amdgpu", "i915", "xe"];

#[derive(Debug, Clone)]
struct FanSensor {
    id: String,
    name: String,
    input_path: PathBuf,
}

#[derive(Debug, Clone)]
struct GpuCard {
    card_name: String,
    busy_path: Option<PathBuf>,
    temp_path: Option<PathBuf>,
    power_path: Option<PathBuf>,
}

#[derive(Debug, Clone)]
struct NvmeTempSensor {
    id: String,
    name: String,
    temp_path: PathBuf,
}

#[derive(Debug, Clone)]
struct PsiSensor {
    id: &'static str,
    name: &'static str,
    path: PathBuf,
}

#[derive(Debug, Clone)]
struct RaplDomain {
    energy_path: Option<PathBuf>,
    max_energy_range_uj: Option<u64>,
    pl1_path: Option<PathBuf>,
    pl2_path: Option<PathBuf>,
    pl1_max_w: f64,
    pl2_max_w: f64,
}

pub struct HardwareBackend {
    config: HardwareBackendConfig,
    /// Root of the sysfs tree this backend reads — `/sys` in production,
    /// a synthetic tempfile tree in tests (std::fs is a module, not a
    /// mockable trait, so path injection is the canonical seam).
    sysfs_root: PathBuf,
    backlight_path: Option<PathBuf>,
    temp_input_path: Option<PathBuf>,
    available_governors: Vec<String>,
    available_epps: Vec<String>,
    /// `(cpuinfo_min_freq, cpuinfo_max_freq)` in MHz, cpu0's hardware bounds —
    /// used as the `cpu_min_freq`/`cpu_max_freq` number entities' min/max.
    cpu_freq_bounds: Option<(f64, f64)>,
    psi_sensors: Vec<PsiSensor>,
    fan_sensors: Vec<FanSensor>,
    gpu_cards: Vec<GpuCard>,
    nvme_temps: Vec<NvmeTempSensor>,
    rapl: Option<RaplDomain>,
    rapl_prev: Mutex<Option<(u64, Instant)>>,
}

impl HardwareBackend {
    /// True if at least one supported hardware sensor or control exists on
    /// the host under `/sys` or `/proc`.
    pub fn detect() -> bool {
        Self::detect_in(Path::new("/sys"), Path::new("/proc"))
    }

    /// Testable variant of [`Self::detect`] with injectable sysfs/procfs roots.
    pub fn detect_in(sysfs: &Path, procfs: &Path) -> bool {
        let has_backlight = fs::read_dir(sysfs.join("class/backlight"))
            .ok()
            .and_then(|mut it| it.next())
            .is_some();
        if has_backlight {
            return true;
        }
        if detect_cpu_temp(sysfs).is_some() {
            return true;
        }
        let cpufreq = sysfs.join("devices/system/cpu/cpu0/cpufreq");
        if cpufreq.join("scaling_governor").exists()
            || cpufreq.join("energy_performance_preference").exists()
            || (cpufreq.join("cpuinfo_min_freq").exists()
                && cpufreq.join("cpuinfo_max_freq").exists())
        {
            return true;
        }
        if !discover_psi(procfs).is_empty() {
            return true;
        }
        if !discover_fans(sysfs).is_empty() {
            return true;
        }
        if !discover_gpus(sysfs).is_empty() {
            return true;
        }
        if !discover_nvme_temps(sysfs).is_empty() {
            return true;
        }
        discover_rapl(sysfs).is_some()
    }

    pub fn new(config: HardwareBackendConfig) -> Self {
        Self::with_roots(config, PathBuf::from("/sys"), PathBuf::from("/proc"))
    }

    /// Constructor with an explicit sysfs root — the test seam. Procfs
    /// defaults to `<root>/proc` so an empty synthetic directory yields no
    /// host procfs leakage.
    pub fn with_root(config: HardwareBackendConfig, root: PathBuf) -> Self {
        let procfs = root.join("proc");
        Self::with_roots(config, root, procfs)
    }

    /// Constructor with explicit sysfs and procfs roots. Every path the
    /// backend touches derives from these roots, so synthetic trees exercise
    /// the exact production discovery and parsing logic.
    pub fn with_roots(
        config: HardwareBackendConfig,
        sysfs_root: PathBuf,
        procfs_root: PathBuf,
    ) -> Self {
        // 1. Detect backlight device
        let backlight_path = if let Some(ref dev) = config.backlight_device {
            let p = sysfs_root.join("class/backlight").join(dev);
            if p.exists() {
                Some(p)
            } else {
                warn!("configured backlight device '{}' not found", dev);
                None
            }
        } else {
            // Auto-detect first entry in <root>/class/backlight (sorted for determinism)
            let mut entries: Vec<PathBuf> = fs::read_dir(sysfs_root.join("class/backlight"))
                .ok()
                .map(|rd| rd.flatten().map(|e| e.path()).collect())
                .unwrap_or_default();
            entries.sort();
            entries.into_iter().next()
        };

        if let Some(ref path) = backlight_path {
            info!("hardware backend: detected backlight device at {:?}", path);
        }

        // 2. Detect CPU temperature sensor (coretemp/k10temp hwmon or thermal_zone0)
        let temp_input_path = detect_cpu_temp(&sysfs_root);
        if let Some(ref path) = temp_input_path {
            info!("hardware backend: detected temperature input at {:?}", path);
        }

        // 3. Detect available scaling governors
        let available_governors = fs::read_to_string(
            sysfs_root.join("devices/system/cpu/cpu0/cpufreq/scaling_available_governors"),
        )
        .map(|s| s.split_whitespace().map(|x| x.to_string()).collect())
        .unwrap_or_else(|_| vec!["powersave".to_string(), "performance".to_string()]);

        // 4. Detect available EPP values
        let available_epps = fs::read_to_string(
            sysfs_root
                .join("devices/system/cpu/cpu0/cpufreq/energy_performance_available_preferences"),
        )
        .map(|s| s.split_whitespace().map(|x| x.to_string()).collect())
        .unwrap_or_else(|_| {
            vec![
                "default".to_string(),
                "performance".to_string(),
                "balance_performance".to_string(),
                "balance_power".to_string(),
                "power".to_string(),
            ]
        });

        // 5. Detect cpu0's hardware frequency bounds (kHz -> MHz)
        let cpu_freq_bounds = (|| {
            let min = fs::read_to_string(
                sysfs_root.join("devices/system/cpu/cpu0/cpufreq/cpuinfo_min_freq"),
            )
            .ok()?
            .trim()
            .parse::<f64>()
            .ok()?;
            let max = fs::read_to_string(
                sysfs_root.join("devices/system/cpu/cpu0/cpufreq/cpuinfo_max_freq"),
            )
            .ok()?
            .trim()
            .parse::<f64>()
            .ok()?;
            Some((min / 1000.0, max / 1000.0))
        })();

        // 6. Linux PSI (/proc/pressure/{cpu,memory,io})
        let psi_sensors = if config.psi {
            discover_psi(&procfs_root)
        } else {
            Vec::new()
        };

        // 7. Hwmon fans
        let fan_sensors = if config.fans {
            discover_fans(&sysfs_root)
        } else {
            Vec::new()
        };

        // 8. AMD/Intel DRM GPU telemetry
        let gpu_cards = if config.gpu {
            discover_gpus(&sysfs_root)
        } else {
            Vec::new()
        };

        // 9. NVMe temperatures
        let nvme_temps = if config.nvme_temp {
            discover_nvme_temps(&sysfs_root)
        } else {
            Vec::new()
        };

        // 10. Intel/AMD RAPL package power & PL1/PL2 limits
        let rapl = if config.rapl {
            discover_rapl(&sysfs_root)
        } else {
            None
        };
        if rapl.is_some() {
            info!("hardware backend: detected RAPL package domain");
        }

        Self {
            config,
            sysfs_root,
            backlight_path,
            temp_input_path,
            available_governors,
            available_epps,
            cpu_freq_bounds,
            psi_sensors,
            fan_sensors,
            gpu_cards,
            nvme_temps,
            rapl,
            rapl_prev: Mutex::new(None),
        }
    }

    /// True if this backend has neither sensors nor commands to expose.
    pub fn is_empty(&self) -> bool {
        self.sensors().is_empty() && self.commands().is_empty()
    }

    /// Path helper for the cpu0 cpufreq node the capability checks and reads share.
    fn cpufreq_path(&self, leaf: &str) -> PathBuf {
        self.sysfs_root
            .join("devices/system/cpu/cpu0/cpufreq")
            .join(leaf)
    }

    fn read_sys_file(&self, path: &Path) -> anyhow::Result<String> {
        let content = fs::read_to_string(path)?;
        Ok(content.trim().to_string())
    }

    fn write_sys_file(&self, path: &Path, val: &str) -> anyhow::Result<()> {
        fs::write(path, val)?;
        Ok(())
    }

    /// Writes `val` to `cpufreq/<filename>` under every `cpuN`. Errors on
    /// individual cores are logged and skipped (a partially-applied write
    /// across cores is still useful), but if *every* attempted core failed
    /// (e.g. running without root) the whole call fails, so HA surfaces a
    /// real error instead of showing an accepted value that silently reverts.
    fn write_cpu_files(&self, filename: &str, val: &str) -> anyhow::Result<()> {
        let cpus = fs::read_dir(self.sysfs_root.join("devices/system/cpu"))?;
        let mut attempted = 0;
        let mut succeeded = 0;
        for entry in cpus.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with("cpu") && name.chars().nth(3).is_some_and(|c| c.is_ascii_digit()) {
                let target = entry.path().join("cpufreq").join(filename);
                if target.exists() {
                    attempted += 1;
                    match self.write_sys_file(&target, val) {
                        Ok(()) => succeeded += 1,
                        Err(e) => warn!("failed to write {} to {:?}: {}", val, target, e),
                    }
                }
            }
        }
        if attempted > 0 && succeeded == 0 {
            return Err(anyhow::anyhow!(
                "writing {filename}={val} failed on all {attempted} core(s) — likely missing root/CAP_SYS_ADMIN"
            ));
        }
        Ok(())
    }

    /// Current `cpufreq/<filename>` value on cpu0, in MHz.
    fn read_cpu0_freq_mhz(&self, filename: &str) -> Option<f64> {
        let path = self.cpufreq_path(filename);
        let khz: f64 = self.read_sys_file(&path).ok()?.parse().ok()?;
        Some(khz / 1000.0)
    }
}

fn sanitize_id_part(raw: &str) -> String {
    let mapped: String = raw
        .to_ascii_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    let trimmed = mapped.trim_matches('_');
    if trimmed.is_empty() {
        "hw".to_string()
    } else {
        trimmed.to_string()
    }
}

fn detect_cpu_temp(sysfs: &Path) -> Option<PathBuf> {
    if let Ok(entries) = fs::read_dir(sysfs.join("class/hwmon")) {
        let mut dirs: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
        dirs.sort();
        for path in dirs {
            if let Ok(name) = fs::read_to_string(path.join("name")) {
                if matches!(name.trim(), "coretemp" | "k10temp" | "zenpower") {
                    let t1 = path.join("temp1_input");
                    if t1.exists() {
                        return Some(t1);
                    }
                }
            }
        }
    }
    let tz = sysfs.join("class/thermal/thermal_zone0/temp");
    tz.exists().then_some(tz)
}

fn discover_psi(procfs: &Path) -> Vec<PsiSensor> {
    let candidates = [
        ("cpu", "psi_cpu_some_10s", "CPU Pressure (10s)"),
        ("memory", "psi_memory_some_10s", "Memory Pressure (10s)"),
        ("io", "psi_io_some_10s", "I/O Pressure (10s)"),
    ];
    let mut out = Vec::new();
    for (file, id, name) in candidates {
        let path = procfs.join("pressure").join(file);
        if path.is_file() {
            out.push(PsiSensor { id, name, path });
        }
    }
    out
}

fn discover_fans(sysfs: &Path) -> Vec<FanSensor> {
    let Ok(entries) = fs::read_dir(sysfs.join("class/hwmon")) else {
        return Vec::new();
    };
    let mut hwmon_dirs: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    hwmon_dirs.sort();

    let mut name_counts: HashMap<String, usize> = HashMap::new();
    let mut out = Vec::new();

    for hwmon_dir in hwmon_dirs {
        let raw_driver = fs::read_to_string(hwmon_dir.join("name"))
            .map(|s| s.trim().to_string())
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| {
                hwmon_dir
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("hwmon")
                    .to_string()
            });

        let Ok(files) = fs::read_dir(&hwmon_dir) else {
            continue;
        };
        let mut fan_indices: Vec<(u32, PathBuf)> = Vec::new();
        for file in files.flatten() {
            let fname = file.file_name().to_string_lossy().into_owned();
            if let Some(rest) = fname
                .strip_prefix("fan")
                .and_then(|s| s.strip_suffix("_input"))
            {
                if let Ok(idx) = rest.parse::<u32>() {
                    fan_indices.push((idx, file.path()));
                }
            }
        }
        if fan_indices.is_empty() {
            continue;
        }
        fan_indices.sort_by_key(|(idx, _)| *idx);

        let driver_slug = sanitize_id_part(&raw_driver);
        let occurrence = name_counts.entry(driver_slug.clone()).or_insert(0);
        *occurrence += 1;
        let prefix = if *occurrence == 1 {
            driver_slug
        } else {
            format!("{driver_slug}_{occurrence}")
        };

        for (idx, input_path) in fan_indices {
            let label = fs::read_to_string(hwmon_dir.join(format!("fan{idx}_label")))
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            let name = match label {
                Some(l) if l.to_ascii_lowercase().contains("fan") => format!("{l} Speed"),
                Some(l) => format!("{l} Fan Speed"),
                None => format!("{raw_driver} Fan {idx}"),
            };
            out.push(FanSensor {
                id: format!("fan_{prefix}_{idx}"),
                name,
                input_path,
            });
        }
    }

    out
}

fn discover_gpus(sysfs: &Path) -> Vec<GpuCard> {
    let Ok(entries) = fs::read_dir(sysfs.join("class/drm")) else {
        return Vec::new();
    };
    let mut cards: Vec<(String, PathBuf)> = entries
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            let suffix = name.strip_prefix("card")?;
            if !suffix.is_empty() && suffix.chars().all(|c| c.is_ascii_digit()) {
                Some((name, e.path()))
            } else {
                None
            }
        })
        .collect();
    cards.sort_by(|a, b| a.0.cmp(&b.0));

    let mut out = Vec::new();
    for (card_name, card_path) in cards {
        let device_dir = card_path.join("device");
        let busy_path = {
            let p = device_dir.join("gpu_busy_percent");
            p.is_file().then_some(p)
        };

        let mut temp_path = None;
        let mut power_path = None;
        if let Ok(hwmons) = fs::read_dir(device_dir.join("hwmon")) {
            let mut hwmon_dirs: Vec<PathBuf> = hwmons.flatten().map(|e| e.path()).collect();
            hwmon_dirs.sort();
            for hwmon in hwmon_dirs {
                let driver = fs::read_to_string(hwmon.join("name"))
                    .map(|s| s.trim().to_string())
                    .unwrap_or_default();
                if GPU_HWMON_DRIVERS.contains(&driver.as_str()) {
                    let t = hwmon.join("temp1_input");
                    if t.is_file() && temp_path.is_none() {
                        temp_path = Some(t);
                    }
                    let p = hwmon.join("power1_average");
                    if p.is_file() && power_path.is_none() {
                        power_path = Some(p);
                    }
                }
            }
        }

        if busy_path.is_some() || temp_path.is_some() || power_path.is_some() {
            out.push(GpuCard {
                card_name,
                busy_path,
                temp_path,
                power_path,
            });
        }
    }

    out
}

fn discover_nvme_temps(sysfs: &Path) -> Vec<NvmeTempSensor> {
    let Ok(entries) = fs::read_dir(sysfs.join("class/nvme")) else {
        return Vec::new();
    };
    let mut devs: Vec<(String, PathBuf)> = entries
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            name.starts_with("nvme").then_some((name, e.path()))
        })
        .collect();
    devs.sort_by(|a, b| a.0.cmp(&b.0));

    let mut out = Vec::new();
    for (dev_name, dev_path) in devs {
        let mut temp_path = None;

        // Direct `/sys/class/nvme/nvme*/hwmon*/temp1_input`
        if let Ok(children) = fs::read_dir(&dev_path) {
            let mut hwmon_dirs: Vec<PathBuf> = children
                .flatten()
                .filter_map(|e| {
                    let n = e.file_name().to_string_lossy().into_owned();
                    n.starts_with("hwmon").then_some(e.path())
                })
                .collect();
            hwmon_dirs.sort();
            for h in hwmon_dirs {
                let direct = h.join("temp1_input");
                if direct.is_file() {
                    temp_path = Some(direct);
                    break;
                }
                // Also handle nested `hwmon/hwmon*/temp1_input`
                if let Ok(nested) = fs::read_dir(&h) {
                    let mut nested_dirs: Vec<PathBuf> =
                        nested.flatten().map(|e| e.path()).collect();
                    nested_dirs.sort();
                    for nh in nested_dirs {
                        let candidate = nh.join("temp1_input");
                        if candidate.is_file() {
                            temp_path = Some(candidate);
                            break;
                        }
                    }
                }
                if temp_path.is_some() {
                    break;
                }
            }
        }

        if let Some(temp_path) = temp_path {
            let slug = sanitize_id_part(&dev_name);
            let upper = dev_name.to_ascii_uppercase();
            out.push(NvmeTempSensor {
                id: format!("{slug}_temperature"),
                name: format!("{upper} Temperature"),
                temp_path,
            });
        }
    }

    out
}

fn discover_rapl(sysfs: &Path) -> Option<RaplDomain> {
    let dir = sysfs.join("class/powercap/intel-rapl:0");
    if !dir.is_dir() {
        return None;
    }

    let energy_path = {
        let p = dir.join("energy_uj");
        fs::read_to_string(&p)
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok())
            .map(|_| p)
    };
    let max_energy_range_uj = fs::read_to_string(dir.join("max_energy_range_uj"))
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .filter(|&v| v > 0);

    let pl1_path = {
        let p = dir.join("constraint_0_power_limit_uw");
        fs::read_to_string(&p)
            .ok()
            .and_then(|s| parse_rapl_limit_watts(&s))
            .map(|_| p)
    };
    let pl2_path = {
        let p = dir.join("constraint_1_power_limit_uw");
        fs::read_to_string(&p)
            .ok()
            .and_then(|s| parse_rapl_limit_watts(&s))
            .map(|_| p)
    };

    if energy_path.is_none() && pl1_path.is_none() && pl2_path.is_none() {
        return None;
    }

    let pl1_max_w = fs::read_to_string(dir.join("constraint_0_max_power_uw"))
        .ok()
        .and_then(|s| parse_rapl_limit_watts(&s))
        .filter(|&w| w > 0.0)
        .unwrap_or(65.0)
        .clamp(15.0, 250.0);

    let default_pl2_max = (pl1_max_w * 2.0).clamp(25.0, 300.0);
    let pl2_max_w = fs::read_to_string(dir.join("constraint_1_max_power_uw"))
        .ok()
        .and_then(|s| parse_rapl_limit_watts(&s))
        .filter(|&w| w > 0.0)
        .map(|w| w.max(default_pl2_max).clamp(25.0, 300.0))
        .unwrap_or(default_pl2_max);

    Some(RaplDomain {
        energy_path,
        max_energy_range_uj,
        pl1_path,
        pl2_path,
        pl1_max_w,
        pl2_max_w,
    })
}

/// Pure parser for RAPL `constraint_*_power_limit_uw` (microwatts -> Watts, 1 decimal).
pub fn parse_rapl_limit_watts(raw: &str) -> Option<f64> {
    parse_microwatts_to_watts(raw)
}

/// Computes average package power in Watts from two monotonic `energy_uj` samples,
/// handling counter wrap-around at `max_energy_range_uj`. Rounded to 1 decimal place.
pub fn compute_rapl_watts(
    prev_uj: u64,
    curr_uj: u64,
    max_range_uj: Option<u64>,
    dt_secs: f64,
) -> Option<f64> {
    if !dt_secs.is_finite() || dt_secs <= 0.0 {
        return None;
    }
    let delta_uj = if curr_uj >= prev_uj {
        curr_uj - prev_uj
    } else {
        let max_range = max_range_uj?;
        if max_range > prev_uj {
            (max_range - prev_uj).saturating_add(curr_uj)
        } else {
            return None;
        }
    };
    let watts = (delta_uj as f64) / (dt_secs * 1_000_000.0);
    if !watts.is_finite() || !(0.0..=1000.0).contains(&watts) {
        return None;
    }
    Some((watts * 10.0).round() / 10.0)
}

/// Pure parser for Linux PSI files (`/proc/pressure/{cpu,memory,io}`).
/// Extracts `some avg10=<f64>` and rounds to 2 decimal places.
pub fn parse_psi_some_avg10(content: &str) -> Option<f64> {
    for line in content.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("some ") {
            for token in rest.split_whitespace() {
                if let Some(val) = token.strip_prefix("avg10=") {
                    let parsed = val.parse::<f64>().ok()?;
                    if parsed.is_finite() {
                        return Some((parsed * 100.0).round() / 100.0);
                    }
                }
            }
        }
    }
    None
}

/// Pure parser for Linux hwmon/thermal temperatures (millidegrees °C when
/// `> 1000`, otherwise raw °C), rounded to 1 decimal place.
pub fn parse_temp_celsius(raw: &str) -> Option<f64> {
    let temp_raw = raw.trim().parse::<f64>().ok()?;
    if !temp_raw.is_finite() {
        return None;
    }
    let temp = if temp_raw > 1000.0 {
        temp_raw / 1000.0
    } else {
        temp_raw
    };
    Some((temp * 10.0).round() / 10.0)
}

/// Pure parser for DRM `power1_average` (microwatts -> Watts, 1 decimal place).
pub fn parse_microwatts_to_watts(raw: &str) -> Option<f64> {
    let uw = raw.trim().parse::<f64>().ok()?;
    if !uw.is_finite() || uw < 0.0 {
        return None;
    }
    Some(((uw / 1_000_000.0) * 10.0).round() / 10.0)
}

/// Pure parser for DRM `gpu_busy_percent` (0..=100).
pub fn parse_gpu_busy_percent(raw: &str) -> Option<f64> {
    let pct = raw.trim().parse::<f64>().ok()?;
    if !pct.is_finite() || !(0.0..=100.0).contains(&pct) {
        return None;
    }
    Some(pct.round())
}

#[async_trait]
impl SensorBackend for HardwareBackend {
    fn id(&self) -> &str {
        "hardware"
    }

    fn sensors(&self) -> Vec<SensorDescriptor> {
        let mut sensors = Vec::new();

        if self.temp_input_path.is_some() {
            sensors.push(
                SensorDescriptor::sensor("cpu_temperature", "CPU Temperature")
                    .with_unit("°C")
                    .with_device_class("temperature")
                    .with_state_class("measurement")
                    .with_suggested_display_precision(1)
                    .with_icon("mdi:thermometer"),
            );
        }

        // Note: backlight_brightness, cpu_governor, cpu_energy_performance_preference,
        // cpu_min_freq, and cpu_max_freq are NOT re-declared as standalone sensors
        // here because each has a number/select command entity below that
        // self-reports its state via the shared state topic (poll() still publishes
        // these keys). A paired sensor with the same id would collide on unique_id.

        for psi in &self.psi_sensors {
            sensors.push(
                SensorDescriptor::sensor(psi.id, psi.name)
                    .with_unit("%")
                    .with_state_class("measurement")
                    .with_entity_category("diagnostic")
                    .with_suggested_display_precision(2)
                    .with_icon("mdi:gauge"),
            );
        }

        for fan in &self.fan_sensors {
            sensors.push(
                SensorDescriptor::sensor(&fan.id, &fan.name)
                    .with_unit("RPM")
                    .with_state_class("measurement")
                    .with_entity_category("diagnostic")
                    .with_suggested_display_precision(0)
                    .with_icon("mdi:fan"),
            );
        }

        for gpu in &self.gpu_cards {
            let label = gpu.card_name.to_ascii_uppercase();
            if gpu.busy_path.is_some() {
                sensors.push(
                    SensorDescriptor::sensor(
                        format!("gpu_{}_busy_percent", gpu.card_name),
                        format!("GPU {label} Utilisation"),
                    )
                    .with_unit("%")
                    .with_state_class("measurement")
                    .with_entity_category("diagnostic")
                    .with_suggested_display_precision(0)
                    .with_icon("mdi:expansion-card"),
                );
            }
            if gpu.temp_path.is_some() {
                sensors.push(
                    SensorDescriptor::sensor(
                        format!("gpu_{}_temperature", gpu.card_name),
                        format!("GPU {label} Temperature"),
                    )
                    .with_unit("°C")
                    .with_device_class("temperature")
                    .with_state_class("measurement")
                    .with_entity_category("diagnostic")
                    .with_suggested_display_precision(1)
                    .with_icon("mdi:thermometer"),
                );
            }
            if gpu.power_path.is_some() {
                sensors.push(
                    SensorDescriptor::sensor(
                        format!("gpu_{}_power", gpu.card_name),
                        format!("GPU {label} Power"),
                    )
                    .with_unit("W")
                    .with_device_class("power")
                    .with_state_class("measurement")
                    .with_entity_category("diagnostic")
                    .with_suggested_display_precision(1)
                    .with_icon("mdi:flash"),
                );
            }
        }

        for nvme in &self.nvme_temps {
            sensors.push(
                SensorDescriptor::sensor(&nvme.id, &nvme.name)
                    .with_unit("°C")
                    .with_device_class("temperature")
                    .with_state_class("measurement")
                    .with_entity_category("diagnostic")
                    .with_suggested_display_precision(1)
                    .with_icon("mdi:harddisk"),
            );
        }

        if self.config.rapl {
            if let Some(ref rapl) = self.rapl {
                if rapl.energy_path.is_some() {
                    sensors.push(
                        SensorDescriptor::sensor("cpu_package_power", "CPU Package Power")
                            .with_unit("W")
                            .with_device_class("power")
                            .with_state_class("measurement")
                            .with_entity_category("diagnostic")
                            .with_suggested_display_precision(1)
                            .with_icon("mdi:flash"),
                    );
                }
                // When `rapl_control` is true, PL1/PL2 are declared as self-reporting
                // number entities in `commands()` instead to avoid unique_id collision.
                if !self.config.rapl_control {
                    if rapl.pl1_path.is_some() {
                        sensors.push(
                            SensorDescriptor::sensor(
                                "cpu_power_limit_pl1",
                                "CPU Power Limit (PL1)",
                            )
                            .with_unit("W")
                            .with_device_class("power")
                            .with_state_class("measurement")
                            .with_entity_category("diagnostic")
                            .with_suggested_display_precision(1)
                            .with_icon("mdi:lightning-bolt"),
                        );
                    }
                    if rapl.pl2_path.is_some() {
                        sensors.push(
                            SensorDescriptor::sensor(
                                "cpu_power_limit_pl2",
                                "CPU Power Limit (PL2)",
                            )
                            .with_unit("W")
                            .with_device_class("power")
                            .with_state_class("measurement")
                            .with_entity_category("diagnostic")
                            .with_suggested_display_precision(1)
                            .with_icon("mdi:flash-alert"),
                        );
                    }
                }
            }
        }

        sensors
    }

    async fn poll(&self) -> Vec<SensorState> {
        let mut states = Vec::new();

        if let Some(ref path) = self.temp_input_path {
            if let Ok(raw) = self.read_sys_file(path) {
                if let Some(temp) = parse_temp_celsius(&raw) {
                    states.push(SensorState::new("cpu_temperature", temp));
                }
            }
        }

        if self.config.backlight {
            if let Some(ref path) = self.backlight_path {
                let bright_file = path.join("brightness");
                let max_file = path.join("max_brightness");
                if let (Ok(bright_str), Ok(max_str)) = (
                    self.read_sys_file(&bright_file),
                    self.read_sys_file(&max_file),
                ) {
                    if let (Ok(bright), Ok(max)) =
                        (bright_str.parse::<f64>(), max_str.parse::<f64>())
                    {
                        if max > 0.0 {
                            let pct = (bright * 100.0 / max).round();
                            states.push(SensorState::new("backlight_brightness", pct));
                        }
                    }
                }
            }
        }

        if self.config.cpu_governor {
            let path = self.cpufreq_path("scaling_governor");
            if let Ok(gov) = self.read_sys_file(&path) {
                states.push(SensorState::new("cpu_governor", gov));
            }
        }

        if self.config.cpu_epp {
            let path = self.cpufreq_path("energy_performance_preference");
            if let Ok(epp) = self.read_sys_file(&path) {
                states.push(SensorState::new("cpu_energy_performance_preference", epp));
            }
        }

        if self.config.cpu_freq && self.cpu_freq_bounds.is_some() {
            if let Some(mhz) = self.read_cpu0_freq_mhz("scaling_min_freq") {
                states.push(SensorState::new("cpu_min_freq", mhz));
            }
            if let Some(mhz) = self.read_cpu0_freq_mhz("scaling_max_freq") {
                states.push(SensorState::new("cpu_max_freq", mhz));
            }
        }

        for psi in &self.psi_sensors {
            if let Ok(content) = fs::read_to_string(&psi.path) {
                if let Some(val) = parse_psi_some_avg10(&content) {
                    states.push(SensorState::new(psi.id, val));
                }
            }
        }

        for fan in &self.fan_sensors {
            if let Ok(raw) = self.read_sys_file(&fan.input_path) {
                if let Ok(rpm) = raw.parse::<u64>() {
                    states.push(SensorState::new(&fan.id, rpm));
                }
            }
        }

        for gpu in &self.gpu_cards {
            if let Some(ref path) = gpu.busy_path {
                if let Ok(raw) = self.read_sys_file(path) {
                    if let Some(pct) = parse_gpu_busy_percent(&raw) {
                        states.push(SensorState::new(
                            format!("gpu_{}_busy_percent", gpu.card_name),
                            pct,
                        ));
                    }
                }
            }
            if let Some(ref path) = gpu.temp_path {
                if let Ok(raw) = self.read_sys_file(path) {
                    if let Some(temp) = parse_temp_celsius(&raw) {
                        states.push(SensorState::new(
                            format!("gpu_{}_temperature", gpu.card_name),
                            temp,
                        ));
                    }
                }
            }
            if let Some(ref path) = gpu.power_path {
                if let Ok(raw) = self.read_sys_file(path) {
                    if let Some(watts) = parse_microwatts_to_watts(&raw) {
                        states.push(SensorState::new(
                            format!("gpu_{}_power", gpu.card_name),
                            watts,
                        ));
                    }
                }
            }
        }

        for nvme in &self.nvme_temps {
            if let Ok(raw) = self.read_sys_file(&nvme.temp_path) {
                if let Some(temp) = parse_temp_celsius(&raw) {
                    states.push(SensorState::new(&nvme.id, temp));
                }
            }
        }

        if self.config.rapl {
            if let Some(ref rapl) = self.rapl {
                if let Some(ref energy_path) = rapl.energy_path {
                    if let Ok(raw) = self.read_sys_file(energy_path) {
                        if let Ok(curr_uj) = raw.parse::<u64>() {
                            let now = Instant::now();
                            let prev = {
                                let mut guard = self
                                    .rapl_prev
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner());
                                let old = *guard;
                                *guard = Some((curr_uj, now));
                                old
                            };
                            if let Some((prev_uj, prev_time)) = prev {
                                let dt = now.saturating_duration_since(prev_time).as_secs_f64();
                                if let Some(watts) = compute_rapl_watts(
                                    prev_uj,
                                    curr_uj,
                                    rapl.max_energy_range_uj,
                                    dt,
                                ) {
                                    states.push(SensorState::new("cpu_package_power", watts));
                                }
                            }
                        }
                    }
                }
                if let Some(ref pl1_path) = rapl.pl1_path {
                    if let Ok(raw) = self.read_sys_file(pl1_path) {
                        if let Some(w) = parse_rapl_limit_watts(&raw) {
                            states.push(SensorState::new("cpu_power_limit_pl1", w));
                        }
                    }
                }
                if let Some(ref pl2_path) = rapl.pl2_path {
                    if let Ok(raw) = self.read_sys_file(pl2_path) {
                        if let Some(w) = parse_rapl_limit_watts(&raw) {
                            states.push(SensorState::new("cpu_power_limit_pl2", w));
                        }
                    }
                }
            }
        }

        states
    }
}

#[async_trait]
impl CommandBackend for HardwareBackend {
    fn id(&self) -> &str {
        "hardware"
    }

    /// The four CPU power-tuning knobs carry `entity_category: config`.
    /// `backlight_brightness` stays uncategorised on purpose: it IS a primary control.
    fn commands(&self) -> Vec<CommandDescriptor> {
        let mut cmds = Vec::new();

        if self.config.backlight && self.backlight_path.is_some() {
            cmds.push(
                CommandDescriptor::number(
                    "backlight_brightness",
                    "Set Display Brightness",
                    0.0,
                    100.0,
                )
                .with_unit("%")
                .with_icon("mdi:brightness-6"),
            );
        }

        if self.config.cpu_governor && self.cpufreq_path("scaling_governor").exists() {
            cmds.push(
                CommandDescriptor::select(
                    "cpu_governor",
                    "Set CPU Governor",
                    self.available_governors.clone(),
                )
                .with_entity_category("config")
                .with_icon("mdi:speedometer"),
            );
        }

        if self.config.cpu_epp && self.cpufreq_path("energy_performance_preference").exists() {
            cmds.push(
                CommandDescriptor::select(
                    "cpu_energy_performance_preference",
                    "Set CPU Energy Preference",
                    self.available_epps.clone(),
                )
                .with_entity_category("config")
                .with_icon("mdi:leaf"),
            );
        }

        if self.config.cpu_freq {
            if let Some((min_mhz, max_mhz)) = self.cpu_freq_bounds {
                cmds.push(
                    CommandDescriptor::number(
                        "cpu_min_freq",
                        "Set CPU Min Frequency",
                        min_mhz,
                        max_mhz,
                    )
                    .with_unit("MHz")
                    .with_step(100.0)
                    .with_entity_category("config")
                    .with_icon("mdi:speedometer-slow"),
                );
                cmds.push(
                    CommandDescriptor::number(
                        "cpu_max_freq",
                        "Set CPU Max Frequency",
                        min_mhz,
                        max_mhz,
                    )
                    .with_unit("MHz")
                    .with_step(100.0)
                    .with_entity_category("config")
                    .with_icon("mdi:speedometer"),
                );
            }
        }

        if self.config.rapl && self.config.rapl_control {
            if let Some(ref rapl) = self.rapl {
                if rapl.pl1_path.is_some() {
                    cmds.push(
                        CommandDescriptor::number(
                            "cpu_power_limit_pl1",
                            "CPU Power Limit (PL1)",
                            3.0,
                            rapl.pl1_max_w,
                        )
                        .with_unit("W")
                        .with_step(0.5)
                        .with_entity_category("config")
                        .with_icon("mdi:lightning-bolt"),
                    );
                }
                if rapl.pl2_path.is_some() {
                    cmds.push(
                        CommandDescriptor::number(
                            "cpu_power_limit_pl2",
                            "CPU Power Limit (PL2)",
                            5.0,
                            rapl.pl2_max_w,
                        )
                        .with_unit("W")
                        .with_step(0.5)
                        .with_entity_category("config")
                        .with_icon("mdi:flash-alert"),
                    );
                }
            }
        }

        cmds
    }

    async fn handle(&self, command_id: &str, payload: &str) -> anyhow::Result<()> {
        match command_id {
            "backlight_brightness" => {
                let backlight_path = self
                    .backlight_path
                    .as_ref()
                    .ok_or_else(|| anyhow::anyhow!("no backlight device detected"))?;

                let pct = payload.trim().parse::<f64>()?;
                let max_str = self.read_sys_file(&backlight_path.join("max_brightness"))?;
                let max = max_str.parse::<f64>()?;

                let raw_val = ((pct * max) / 100.0).round() as u64;
                self.write_sys_file(&backlight_path.join("brightness"), &raw_val.to_string())?;
                Ok(())
            }
            "cpu_governor" => {
                let gov = payload.trim().to_string();
                if !self.available_governors.contains(&gov) {
                    return Err(anyhow::anyhow!("unsupported governor: {}", gov));
                }
                self.write_cpu_files("scaling_governor", &gov)?;
                Ok(())
            }
            "cpu_energy_performance_preference" => {
                let epp = payload.trim().to_string();
                if !self.available_epps.contains(&epp) {
                    return Err(anyhow::anyhow!("unsupported EPP: {}", epp));
                }
                self.write_cpu_files("energy_performance_preference", &epp)?;
                Ok(())
            }
            "cpu_min_freq" => {
                let (min_mhz, max_mhz) = self
                    .cpu_freq_bounds
                    .ok_or_else(|| anyhow::anyhow!("no cpu frequency bounds detected"))?;
                let mhz = payload.trim().parse::<f64>()?;
                if !(min_mhz..=max_mhz).contains(&mhz) {
                    return Err(anyhow::anyhow!(
                        "cpu_min_freq {mhz} MHz outside detected bounds {min_mhz}-{max_mhz} MHz"
                    ));
                }
                if let Some(current_max) = self.read_cpu0_freq_mhz("scaling_max_freq") {
                    if mhz > current_max {
                        return Err(anyhow::anyhow!(
                            "cpu_min_freq {mhz} MHz would exceed the current cpu_max_freq {current_max} MHz — lower cpu_max_freq first"
                        ));
                    }
                }
                let khz = (mhz * 1000.0).round() as u64;
                self.write_cpu_files("scaling_min_freq", &khz.to_string())?;
                Ok(())
            }
            "cpu_max_freq" => {
                let (min_mhz, max_mhz) = self
                    .cpu_freq_bounds
                    .ok_or_else(|| anyhow::anyhow!("no cpu frequency bounds detected"))?;
                let mhz = payload.trim().parse::<f64>()?;
                if !(min_mhz..=max_mhz).contains(&mhz) {
                    return Err(anyhow::anyhow!(
                        "cpu_max_freq {mhz} MHz outside detected bounds {min_mhz}-{max_mhz} MHz"
                    ));
                }
                if let Some(current_min) = self.read_cpu0_freq_mhz("scaling_min_freq") {
                    if mhz < current_min {
                        return Err(anyhow::anyhow!(
                            "cpu_max_freq {mhz} MHz would go below the current cpu_min_freq {current_min} MHz — raise cpu_min_freq first"
                        ));
                    }
                }
                let khz = (mhz * 1000.0).round() as u64;
                self.write_cpu_files("scaling_max_freq", &khz.to_string())?;
                Ok(())
            }
            "cpu_power_limit_pl1" => {
                if !self.config.rapl_control {
                    return Err(anyhow::anyhow!("RAPL control is disabled in config"));
                }
                let rapl = self
                    .rapl
                    .as_ref()
                    .ok_or_else(|| anyhow::anyhow!("no RAPL package domain detected"))?;
                let pl1_path = rapl
                    .pl1_path
                    .as_ref()
                    .ok_or_else(|| anyhow::anyhow!("no RAPL PL1 limit file detected"))?;
                let watts = payload.trim().parse::<f64>()?;
                if !watts.is_finite() || !(3.0..=rapl.pl1_max_w).contains(&watts) {
                    return Err(anyhow::anyhow!(
                        "cpu_power_limit_pl1 {watts} W outside allowed bounds 3.0-{} W",
                        rapl.pl1_max_w
                    ));
                }
                if let Some(ref pl2_path) = rapl.pl2_path {
                    if let Ok(raw) = self.read_sys_file(pl2_path) {
                        if let Some(current_pl2) = parse_rapl_limit_watts(&raw) {
                            if watts > current_pl2 {
                                return Err(anyhow::anyhow!(
                                    "cpu_power_limit_pl1 {watts} W exceeds current PL2 {current_pl2} W — raise PL2 first"
                                ));
                            }
                        }
                    }
                }
                let uw = (watts * 1_000_000.0).round() as u64;
                self.write_sys_file(pl1_path, &uw.to_string())?;
                Ok(())
            }
            "cpu_power_limit_pl2" => {
                if !self.config.rapl_control {
                    return Err(anyhow::anyhow!("RAPL control is disabled in config"));
                }
                let rapl = self
                    .rapl
                    .as_ref()
                    .ok_or_else(|| anyhow::anyhow!("no RAPL package domain detected"))?;
                let pl2_path = rapl
                    .pl2_path
                    .as_ref()
                    .ok_or_else(|| anyhow::anyhow!("no RAPL PL2 limit file detected"))?;
                let watts = payload.trim().parse::<f64>()?;
                if !watts.is_finite() || !(5.0..=rapl.pl2_max_w).contains(&watts) {
                    return Err(anyhow::anyhow!(
                        "cpu_power_limit_pl2 {watts} W outside allowed bounds 5.0-{} W",
                        rapl.pl2_max_w
                    ));
                }
                if let Some(ref pl1_path) = rapl.pl1_path {
                    if let Ok(raw) = self.read_sys_file(pl1_path) {
                        if let Some(current_pl1) = parse_rapl_limit_watts(&raw) {
                            if watts < current_pl1 {
                                return Err(anyhow::anyhow!(
                                    "cpu_power_limit_pl2 {watts} W is below current PL1 {current_pl1} W — lower PL1 first"
                                ));
                            }
                        }
                    }
                }
                let uw = (watts * 1_000_000.0).round() as u64;
                self.write_sys_file(pl2_path, &uw.to_string())?;
                Ok(())
            }
            other => Err(anyhow::anyhow!("unknown hardware command: {other}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ha_agent_core::config::HardwareBackendConfig;
    use std::collections::HashSet;
    use std::fs;

    /// Build a synthetic sysfs + procfs tree exercising every surface the
    /// backend probes: backlight, coretemp hwmon, cpu0 cpufreq (including
    /// frequency bounds), PSI, hwmon fans, AMD DRM GPU, and NVMe temperature.
    fn synthetic_tree() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let dir = tempfile::tempdir().expect("tempdir");
        let sys = dir.path().join("sys");
        let proc = dir.path().join("proc");

        // Backlight
        let bl = sys.join("class/backlight/intel_backlight");
        fs::create_dir_all(&bl).unwrap();
        fs::write(bl.join("brightness"), "500").unwrap();
        fs::write(bl.join("max_brightness"), "1000").unwrap();

        // CPU temp hwmon
        let hwmon0 = sys.join("class/hwmon/hwmon0");
        fs::create_dir_all(&hwmon0).unwrap();
        fs::write(hwmon0.join("name"), "coretemp\n").unwrap();
        fs::write(hwmon0.join("temp1_input"), "45230\n").unwrap();

        // Fan hwmon
        let hwmon1 = sys.join("class/hwmon/hwmon1");
        fs::create_dir_all(&hwmon1).unwrap();
        fs::write(hwmon1.join("name"), "thinkpad\n").unwrap();
        fs::write(hwmon1.join("fan1_input"), "2450\n").unwrap();
        fs::write(hwmon1.join("fan1_label"), "CPU Fan\n").unwrap();
        fs::write(hwmon1.join("fan2_input"), "1800\n").unwrap();

        // CPU frequency / governor / EPP
        let cpufreq = sys.join("devices/system/cpu/cpu0/cpufreq");
        fs::create_dir_all(&cpufreq).unwrap();
        fs::write(
            cpufreq.join("scaling_available_governors"),
            "powersave performance\n",
        )
        .unwrap();
        fs::write(
            cpufreq.join("energy_performance_available_preferences"),
            "default performance balance_performance balance_power power\n",
        )
        .unwrap();
        fs::write(cpufreq.join("scaling_governor"), "performance\n").unwrap();
        fs::write(cpufreq.join("energy_performance_preference"), "performance\n").unwrap();
        fs::write(cpufreq.join("cpuinfo_min_freq"), "400000\n").unwrap();
        fs::write(cpufreq.join("cpuinfo_max_freq"), "4200000\n").unwrap();
        fs::write(cpufreq.join("scaling_min_freq"), "800000\n").unwrap();
        fs::write(cpufreq.join("scaling_max_freq"), "3600000\n").unwrap();
        // Non-cpu dir proving write_cpu_files' cpu<N> filter skips it.
        fs::create_dir_all(sys.join("devices/system/cpu/cpuidle")).unwrap();

        // PSI
        let pressure = proc.join("pressure");
        fs::create_dir_all(&pressure).unwrap();
        fs::write(
            pressure.join("cpu"),
            "some avg10=1.234 avg60=0.50 avg300=0.10 total=999\n",
        )
        .unwrap();
        fs::write(
            pressure.join("memory"),
            "some avg10=0.45 avg60=0.20 avg300=0.10 total=100\nfull avg10=0.05 avg60=0.01 avg300=0.00 total=10\n",
        )
        .unwrap();
        fs::write(
            pressure.join("io"),
            "some avg10=2.50 avg60=1.00 avg300=0.50 total=200\nfull avg10=0.10 avg60=0.05 avg300=0.01 total=20\n",
        )
        .unwrap();

        // AMD GPU DRM
        let gpu_dev = sys.join("class/drm/card0/device");
        let gpu_hwmon = gpu_dev.join("hwmon/hwmon2");
        fs::create_dir_all(&gpu_hwmon).unwrap();
        fs::write(gpu_dev.join("gpu_busy_percent"), "67\n").unwrap();
        fs::write(gpu_hwmon.join("name"), "amdgpu\n").unwrap();
        fs::write(gpu_hwmon.join("temp1_input"), "58400\n").unwrap();
        fs::write(gpu_hwmon.join("power1_average"), "34560000\n").unwrap();
        // Connector entry that must be ignored.
        fs::create_dir_all(sys.join("class/drm/card0-DP-1")).unwrap();

        // NVMe temperature
        let nvme_hwmon = sys.join("class/nvme/nvme0/hwmon3");
        fs::create_dir_all(&nvme_hwmon).unwrap();
        fs::write(nvme_hwmon.join("temp1_input"), "39150\n").unwrap();

        // Intel RAPL package domain
        let rapl_dir = sys.join("class/powercap/intel-rapl:0");
        fs::create_dir_all(&rapl_dir).unwrap();
        fs::write(rapl_dir.join("energy_uj"), "100000000\n").unwrap();
        fs::write(rapl_dir.join("max_energy_range_uj"), "262143328850\n").unwrap();
        fs::write(rapl_dir.join("constraint_0_power_limit_uw"), "15000000\n").unwrap();
        fs::write(rapl_dir.join("constraint_0_max_power_uw"), "25000000\n").unwrap();
        fs::write(rapl_dir.join("constraint_1_power_limit_uw"), "25000000\n").unwrap();

        (dir, sys, proc)
    }

    fn all_enabled_config() -> HardwareBackendConfig {
        HardwareBackendConfig {
            enable: true,
            backlight_device: None,
            backlight: true,
            cpu_governor: true,
            cpu_epp: true,
            cpu_freq: true,
            psi: true,
            fans: true,
            gpu: true,
            nvme_temp: true,
            rapl: true,
            rapl_control: true,
        }
    }

    #[test]
    fn synthetic_tree_yields_all_sensors_and_commands_without_collisions() {
        let (_dir, sys, proc) = synthetic_tree();
        assert!(HardwareBackend::detect_in(&sys, &proc));

        let backend = HardwareBackend::with_roots(all_enabled_config(), sys, proc);
        assert!(!backend.is_empty());

        let sensor_ids: HashSet<String> = backend.sensors().into_iter().map(|s| s.id).collect();
        for expected in [
            "cpu_temperature",
            "psi_cpu_some_10s",
            "psi_memory_some_10s",
            "psi_io_some_10s",
            "fan_thinkpad_1",
            "fan_thinkpad_2",
            "gpu_card0_busy_percent",
            "gpu_card0_temperature",
            "gpu_card0_power",
            "nvme0_temperature",
            "cpu_package_power",
        ] {
            assert!(
                sensor_ids.contains(expected),
                "missing sensor {expected} in {sensor_ids:?}"
            );
        }

        let cmd_ids: HashSet<String> = backend.commands().into_iter().map(|c| c.id).collect();
        for expected in [
            "backlight_brightness",
            "cpu_governor",
            "cpu_energy_performance_preference",
            "cpu_min_freq",
            "cpu_max_freq",
            "cpu_power_limit_pl1",
            "cpu_power_limit_pl2",
        ] {
            assert!(
                cmd_ids.contains(expected),
                "missing command {expected} in {cmd_ids:?}"
            );
            assert!(
                !sensor_ids.contains(expected),
                "command {expected} collides with a sensor id"
            );
        }
    }

    #[test]
    fn cpu_tuning_controls_are_categorised_as_config() {
        let (_dir, sys, proc) = synthetic_tree();
        let backend = HardwareBackend::with_roots(all_enabled_config(), sys, proc);
        for cmd in backend.commands() {
            let expected = match cmd.id.as_str() {
                "cpu_governor"
                | "cpu_energy_performance_preference"
                | "cpu_min_freq"
                | "cpu_max_freq"
                | "cpu_power_limit_pl1"
                | "cpu_power_limit_pl2" => Some("config"),
                _ => None,
            };
            assert_eq!(
                cmd.entity_category.as_deref(),
                expected,
                "wrong entity_category on {}",
                cmd.id
            );
        }
    }

    #[test]
    fn options_are_sysfs_enumerated_not_hardcoded() {
        let (_dir, sys, proc) = synthetic_tree();
        let backend = HardwareBackend::with_roots(all_enabled_config(), sys, proc);
        let cmds = backend.commands();
        let governor = cmds
            .iter()
            .find(|c| c.id == "cpu_governor")
            .expect("governor select");
        assert_eq!(
            governor.options.as_ref().expect("options"),
            &vec!["powersave".to_string(), "performance".to_string()]
        );
    }

    #[tokio::test]
    async fn poll_parses_all_hardware_surfaces() {
        let (_dir, sys, proc) = synthetic_tree();
        let backend = HardwareBackend::with_roots(all_enabled_config(), sys, proc);
        let states: HashMap<String, serde_json::Value> = backend
            .poll()
            .await
            .into_iter()
            .map(|s| (s.id, s.value))
            .collect();

        assert_eq!(states.get("cpu_temperature"), Some(&serde_json::json!(45.2)));
        assert_eq!(
            states.get("backlight_brightness"),
            Some(&serde_json::json!(50.0))
        );
        assert_eq!(
            states.get("cpu_governor"),
            Some(&serde_json::json!("performance"))
        );
        assert_eq!(
            states.get("cpu_energy_performance_preference"),
            Some(&serde_json::json!("performance"))
        );
        assert_eq!(states.get("cpu_min_freq"), Some(&serde_json::json!(800.0)));
        assert_eq!(states.get("cpu_max_freq"), Some(&serde_json::json!(3600.0)));
        assert_eq!(
            states.get("psi_cpu_some_10s"),
            Some(&serde_json::json!(1.23))
        );
        assert_eq!(
            states.get("psi_memory_some_10s"),
            Some(&serde_json::json!(0.45))
        );
        assert_eq!(states.get("psi_io_some_10s"), Some(&serde_json::json!(2.5)));
        assert_eq!(states.get("fan_thinkpad_1"), Some(&serde_json::json!(2450)));
        assert_eq!(states.get("fan_thinkpad_2"), Some(&serde_json::json!(1800)));
        assert_eq!(
            states.get("gpu_card0_busy_percent"),
            Some(&serde_json::json!(67.0))
        );
        assert_eq!(
            states.get("gpu_card0_temperature"),
            Some(&serde_json::json!(58.4))
        );
        assert_eq!(states.get("gpu_card0_power"), Some(&serde_json::json!(34.6)));
        assert_eq!(
            states.get("nvme0_temperature"),
            Some(&serde_json::json!(39.2))
        );
    }

    #[tokio::test]
    async fn empty_tree_is_empty_and_not_detected() {
        let dir = tempfile::tempdir().unwrap();
        let sys = dir.path().join("sys");
        let proc = dir.path().join("proc");
        assert!(!HardwareBackend::detect_in(&sys, &proc));

        let backend = HardwareBackend::with_root(all_enabled_config(), dir.path().to_path_buf());
        assert!(backend.is_empty());
        assert!(backend.sensors().is_empty());
        assert!(backend.commands().is_empty());
        assert!(backend.poll().await.is_empty());

        let err = backend
            .handle("backlight_brightness", "42")
            .await
            .expect_err("no backlight");
        assert!(!err.to_string().is_empty());
    }

    #[tokio::test]
    async fn cpu_freq_controls_validate_bounds_and_write_khz() {
        let (_dir, sys, proc) = synthetic_tree();
        let cpufreq = sys.join("devices/system/cpu/cpu0/cpufreq");
        let backend = HardwareBackend::with_roots(all_enabled_config(), sys, proc);

        // Out of hardware bounds (400..=4200 MHz)
        backend.handle("cpu_min_freq", "200").await.unwrap_err();
        backend.handle("cpu_max_freq", "5000").await.unwrap_err();

        // Cross-check: min > current max (3600)
        backend.handle("cpu_min_freq", "3800").await.unwrap_err();
        // Cross-check: max < current min (800)
        backend.handle("cpu_max_freq", "600").await.unwrap_err();

        // Valid writes
        backend.handle("cpu_min_freq", "1200").await.unwrap();
        assert_eq!(
            fs::read_to_string(cpufreq.join("scaling_min_freq")).unwrap(),
            "1200000"
        );
        backend.handle("cpu_max_freq", "3200").await.unwrap();
        assert_eq!(
            fs::read_to_string(cpufreq.join("scaling_max_freq")).unwrap(),
            "3200000"
        );
    }

    #[tokio::test]
    async fn brightness_and_governor_writes() {
        let (_dir, sys, proc) = synthetic_tree();
        let bl = sys.join("class/backlight/intel_backlight");
        let backend = HardwareBackend::with_roots(all_enabled_config(), sys, proc);

        backend.handle("backlight_brightness", "100").await.unwrap();
        assert_eq!(fs::read_to_string(bl.join("brightness")).unwrap(), "1000");

        backend
            .handle("cpu_governor", "turbo-ultra")
            .await
            .expect_err("unknown governor rejected");
    }

    #[test]
    fn pure_parsers_handle_valid_and_invalid_inputs() {
        assert_eq!(
            parse_psi_some_avg10("some avg10=12.345 avg60=1.00 avg300=0.50 total=1\n"),
            Some(12.35)
        );
        assert_eq!(parse_psi_some_avg10("full avg10=1.00 total=1\n"), None);
        assert_eq!(parse_psi_some_avg10("garbage"), None);

        assert_eq!(parse_temp_celsius("45230\n"), Some(45.2));
        assert_eq!(parse_temp_celsius("42.5"), Some(42.5));
        assert_eq!(parse_temp_celsius("not-a-number"), None);

        assert_eq!(parse_microwatts_to_watts("34560000"), Some(34.6));
        assert_eq!(parse_microwatts_to_watts("-100"), None);
        assert_eq!(parse_microwatts_to_watts("bad"), None);

        assert_eq!(parse_gpu_busy_percent("85\n"), Some(85.0));
        assert_eq!(parse_gpu_busy_percent("150"), None);
        assert_eq!(parse_gpu_busy_percent("-1"), None);
    }

    #[test]
    fn config_gates_disable_optional_surfaces() {
        let (_dir, sys, proc) = synthetic_tree();
        let cfg = HardwareBackendConfig {
            enable: true,
            backlight_device: None,
            backlight: false,
            cpu_governor: false,
            cpu_epp: false,
            cpu_freq: false,
            psi: false,
            fans: false,
            gpu: false,
            nvme_temp: false,
            rapl: false,
            rapl_control: false,
        };
        let backend = HardwareBackend::with_roots(cfg, sys, proc);
        let sensor_ids: Vec<String> = backend.sensors().into_iter().map(|s| s.id).collect();
        assert_eq!(sensor_ids, vec!["cpu_temperature"]);
        assert!(backend.commands().is_empty());
    }

    #[test]
    fn compute_rapl_watts_handles_normal_wrap_and_invalid_samples() {
        // 15 J over 1 s = 15.0 W
        assert_eq!(
            compute_rapl_watts(10_000_000, 25_000_000, Some(100_000_000), 1.0),
            Some(15.0)
        );
        // Counter wrap-around across 100_000_000: (100M - 95M) + 7M = 12M uJ over 2 s = 6.0 W
        assert_eq!(
            compute_rapl_watts(95_000_000, 7_000_000, Some(100_000_000), 2.0),
            Some(6.0)
        );
        // Wrap with no max_range_uj cannot be computed
        assert_eq!(compute_rapl_watts(95_000_000, 7_000_000, None, 1.0), None);
        // Zero / negative dt rejected
        assert_eq!(
            compute_rapl_watts(10_000_000, 20_000_000, Some(100_000_000), 0.0),
            None
        );
        assert_eq!(
            compute_rapl_watts(10_000_000, 20_000_000, Some(100_000_000), -1.0),
            None
        );
    }

    #[tokio::test]
    async fn rapl_readonly_vs_control_and_power_limit_writes() {
        let (_dir, sys, proc) = synthetic_tree();
        let rapl_dir = sys.join("class/powercap/intel-rapl:0");

        // Read-only mode: PL1/PL2 are sensors, not commands.
        let mut ro_cfg = all_enabled_config();
        ro_cfg.rapl_control = false;
        let ro_backend = HardwareBackend::with_roots(ro_cfg, sys.clone(), proc.clone());
        let ro_sensors: HashSet<String> = ro_backend.sensors().into_iter().map(|s| s.id).collect();
        let ro_cmds: HashSet<String> = ro_backend.commands().into_iter().map(|c| c.id).collect();
        assert!(ro_sensors.contains("cpu_package_power"));
        assert!(ro_sensors.contains("cpu_power_limit_pl1"));
        assert!(ro_sensors.contains("cpu_power_limit_pl2"));
        assert!(!ro_cmds.contains("cpu_power_limit_pl1"));
        assert!(!ro_cmds.contains("cpu_power_limit_pl2"));
        ro_backend
            .handle("cpu_power_limit_pl1", "12")
            .await
            .expect_err("rapl_control disabled");

        // Control mode: PL1/PL2 are commands and validate bounds + cross-ordering.
        let backend = HardwareBackend::with_roots(all_enabled_config(), sys, proc);
        // Baseline poll seeds rapl_prev; second poll after advancing energy_uj emits Watts.
        let first = backend.poll().await;
        assert!(!first.iter().any(|s| s.id == "cpu_package_power"));
        assert_eq!(
            first
                .iter()
                .find(|s| s.id == "cpu_power_limit_pl1")
                .map(|s| &s.value),
            Some(&serde_json::json!(15.0))
        );

        std::thread::sleep(std::time::Duration::from_millis(20));
        fs::write(rapl_dir.join("energy_uj"), "100250000\n").unwrap();
        let second = backend.poll().await;
        assert!(second.iter().any(|s| s.id == "cpu_package_power"));

        // Out-of-bounds and PL1 > PL2 rejected
        backend.handle("cpu_power_limit_pl1", "1.0").await.unwrap_err();
        backend.handle("cpu_power_limit_pl1", "30.0").await.unwrap_err();
        backend.handle("cpu_power_limit_pl2", "10.0").await.unwrap_err();

        // Valid writes
        backend.handle("cpu_power_limit_pl1", "12.5").await.unwrap();
        assert_eq!(
            fs::read_to_string(rapl_dir.join("constraint_0_power_limit_uw")).unwrap(),
            "12500000"
        );
        backend.handle("cpu_power_limit_pl2", "22.0").await.unwrap();
        assert_eq!(
            fs::read_to_string(rapl_dir.join("constraint_1_power_limit_uw")).unwrap(),
            "22000000"
        );
    }
}
