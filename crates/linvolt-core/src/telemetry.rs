//! Live CPU telemetry, RAPL power meter, and Intel Limit Reasons (`0x64F` / `0x19C` / `0x1B1`).

use std::time::Instant;

use serde::{Deserialize, Serialize};

use crate::backend::{AccessMode, HardwareBackend};
use crate::error::LinvoltError;

/// Intel `MSR_CORE_PERF_LIMIT_REASONS` address.
pub const MSR_CORE_PERF_LIMIT_REASONS: u32 = 0x64F;

/// Intel `IA32_THERM_STATUS` address.
pub const MSR_IA32_THERM_STATUS: u32 = 0x19C;

/// Intel `IA32_PACKAGE_THERM_STATUS` address.
pub const MSR_IA32_PACKAGE_THERM_STATUS: u32 = 0x1B1;

const RAPL_ENERGY_PATH: &str = "class/powercap/intel-rapl:0/energy_uj";
const RAPL_MAX_ENERGY_RANGE_PATH: &str = "class/powercap/intel-rapl:0/max_energy_range_uj";
const HWMON_DIR: &str = "class/hwmon";
const CPUFREQ_DIR: &str = "devices/system/cpu/cpufreq";

const MSR_64F_LOG_MASK: u64 = 0xFFFF_0000;
const MSR_1B1_LOG_MASK: u64 = (1 << 1) | (1 << 3) | (1 << 5) | (1 << 7);
const MSR_19C_LOG_MASK: u64 = (1 << 1) | (1 << 3) | (1 << 5) | (1 << 7) | (1 << 9) | (1 << 11);

/// Active and latched (logged) status for a single throttling/limit reason.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct LimitReasonFlag {
    pub active: bool,
    pub latched: bool,
}

/// Decoded Intel throttling and power/thermal limit reasons.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct LimitReasons {
    pub thermal: LimitReasonFlag,
    pub prochot: LimitReasonFlag,
    pub pl1: LimitReasonFlag,
    pub pl2: LimitReasonFlag,
    pub edp_other: LimitReasonFlag,
    pub vr_thermal: LimitReasonFlag,
}

/// Decodes active and latched limit reasons from `MSR 0x64F` and `MSR 0x1B1`.
pub fn decode_limit_reasons(msr_64f: u64, msr_1b1: u64) -> LimitReasons {
    LimitReasons {
        thermal: LimitReasonFlag {
            active: bit(msr_64f, 1) || bit(msr_1b1, 0),
            latched: bit(msr_64f, 17) || bit(msr_1b1, 1),
        },
        prochot: LimitReasonFlag {
            active: bit(msr_64f, 0) || bit(msr_1b1, 2),
            latched: bit(msr_64f, 16) || bit(msr_1b1, 3),
        },
        pl1: LimitReasonFlag {
            active: bit(msr_64f, 10),
            latched: bit(msr_64f, 26),
        },
        pl2: LimitReasonFlag {
            active: bit(msr_64f, 11),
            latched: bit(msr_64f, 27),
        },
        edp_other: LimitReasonFlag {
            active: bit(msr_64f, 8) || bit(msr_64f, 13),
            latched: bit(msr_64f, 24) || bit(msr_64f, 29),
        },
        vr_thermal: LimitReasonFlag {
            active: bit(msr_64f, 6),
            latched: bit(msr_64f, 22),
        },
    }
}

/// Clears latched limit-reason log bits in `0x64F`, `0x1B1`, and `0x19C` via Read-Modify-Write.
pub fn clear_latched_limit_reasons(backend: &dyn HardwareBackend) -> Result<(), LinvoltError> {
    if backend.access_mode() == AccessMode::ReadOnly {
        return Err(LinvoltError::ReadOnlyMode);
    }

    clear_msr_bits(
        backend,
        MSR_CORE_PERF_LIMIT_REASONS,
        MSR_64F_LOG_MASK,
        "clear latched MSR 0x64F limit reasons",
    )?;
    clear_msr_bits(
        backend,
        MSR_IA32_PACKAGE_THERM_STATUS,
        MSR_1B1_LOG_MASK,
        "clear latched MSR 0x1B1 package thermal log bits",
    )?;
    clear_msr_bits(
        backend,
        MSR_IA32_THERM_STATUS,
        MSR_19C_LOG_MASK,
        "clear latched MSR 0x19C core thermal log bits",
    )?;

    Ok(())
}

/// Computes package power in watts from RAPL `energy_uj` counter deltas.
#[derive(Debug, Default)]
pub struct PowerMeter {
    prev_sample: Option<(u64, Instant)>,
    max_range_uj: Option<u64>,
}

impl PowerMeter {
    /// Creates a new [`PowerMeter`] with no prior sample.
    pub fn new() -> Self {
        Self::default()
    }

    /// Computes average power in watts between two `energy_uj` readings, handling wraparound.
    pub fn compute_watts(
        prev_uj: u64,
        curr_uj: u64,
        max_range_uj: u64,
        elapsed_secs: f64,
    ) -> Option<f64> {
        if elapsed_secs <= 0.0 || !elapsed_secs.is_finite() {
            return None;
        }
        let delta_uj = if curr_uj >= prev_uj {
            curr_uj - prev_uj
        } else if prev_uj <= max_range_uj {
            (max_range_uj - prev_uj).checked_add(curr_uj)?
        } else {
            return None;
        };

        let watts = (delta_uj as f64) / (elapsed_secs * 1_000_000.0);
        if watts.is_finite() {
            Some(watts)
        } else {
            None
        }
    }

    /// Reads `intel-rapl:0/energy_uj` and returns average watts since the previous sample.
    pub fn sample(&mut self, backend: &dyn HardwareBackend) -> Option<f64> {
        let curr_uj = read_u64_sysfs(backend, RAPL_ENERGY_PATH)?;
        let max_range_uj = match self.max_range_uj {
            Some(v) => v,
            None => {
                let v = read_u64_sysfs(backend, RAPL_MAX_ENERGY_RANGE_PATH)?;
                self.max_range_uj = Some(v);
                v
            }
        };

        let now = Instant::now();
        let prev = self.prev_sample.replace((curr_uj, now));
        let (prev_uj, prev_time) = prev?;
        let elapsed_secs = now.duration_since(prev_time).as_secs_f64();
        Self::compute_watts(prev_uj, curr_uj, max_range_uj, elapsed_secs)
    }
}

/// Point-in-time CPU telemetry snapshot (power, temperatures, frequencies, limit reasons).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TelemetrySnapshot {
    pub package_power_w: Option<f64>,
    pub package_temp_c: Option<f64>,
    pub core_temps_c: Vec<f64>,
    pub core_freqs_mhz: Vec<u32>,
    pub limit_reasons: Option<LimitReasons>,
}

impl TelemetrySnapshot {
    /// Captures a live [`TelemetrySnapshot`] from `backend` and updates `power_meter`.
    pub fn capture(backend: &dyn HardwareBackend, power_meter: &mut PowerMeter) -> Self {
        read_telemetry(backend, power_meter)
    }
}

/// Reads live power, coretemp temperatures, cpufreq clocks, and limit reasons from `backend`.
pub fn read_telemetry(
    backend: &dyn HardwareBackend,
    power_meter: &mut PowerMeter,
) -> TelemetrySnapshot {
    let package_power_w = power_meter.sample(backend);
    let (package_temp_c, core_temps_c) = read_coretemp_temps(backend);
    let core_freqs_mhz = read_core_freqs_mhz(backend);
    let limit_reasons = match backend.read_msr(0, MSR_CORE_PERF_LIMIT_REASONS) {
        Ok(msr_64f) => {
            let msr_1b1 = backend
                .read_msr(0, MSR_IA32_PACKAGE_THERM_STATUS)
                .unwrap_or(0);
            Some(decode_limit_reasons(msr_64f, msr_1b1))
        }
        Err(_) => None,
    };

    TelemetrySnapshot {
        package_power_w,
        package_temp_c,
        core_temps_c,
        core_freqs_mhz,
        limit_reasons,
    }
}

fn bit(val: u64, idx: u8) -> bool {
    ((val >> idx) & 1) == 1
}

fn clear_msr_bits(
    backend: &dyn HardwareBackend,
    reg: u32,
    mask: u64,
    desc: &str,
) -> Result<(), LinvoltError> {
    let current = backend.read_msr(0, reg)?;
    let next = current & !mask;
    let _ = backend.write_msr(0, reg, next, desc)?;
    Ok(())
}

fn read_u64_sysfs(backend: &dyn HardwareBackend, rel_path: &str) -> Option<u64> {
    backend
        .read_sysfs(rel_path)
        .ok()?
        .trim()
        .parse::<u64>()
        .ok()
}

fn read_coretemp_temps(backend: &dyn HardwareBackend) -> (Option<f64>, Vec<f64>) {
    let Ok(mut hwmon_dirs) = backend.list_dir(HWMON_DIR) else {
        return (None, Vec::new());
    };
    hwmon_dirs.sort();

    let Some(coretemp_dir) = hwmon_dirs.into_iter().find(|dir| {
        backend
            .read_sysfs(&format!("{HWMON_DIR}/{dir}/name"))
            .map(|name| name.trim() == "coretemp")
            .unwrap_or(false)
    }) else {
        return (None, Vec::new());
    };

    let base = format!("{HWMON_DIR}/{coretemp_dir}");
    let package_temp_c = read_temp_c(backend, &format!("{base}/temp1_input"));

    let Ok(entries) = backend.list_dir(&base) else {
        return (package_temp_c, Vec::new());
    };

    let mut core_inputs: Vec<(u32, String)> = entries
        .into_iter()
        .filter_map(|entry| {
            let idx = entry
                .strip_prefix("temp")?
                .strip_suffix("_input")?
                .parse::<u32>()
                .ok()?;
            if idx >= 2 {
                Some((idx, entry))
            } else {
                None
            }
        })
        .collect();
    core_inputs.sort_by_key(|(idx, _)| *idx);

    let core_temps_c = core_inputs
        .into_iter()
        .filter_map(|(_, file)| read_temp_c(backend, &format!("{base}/{file}")))
        .collect();

    (package_temp_c, core_temps_c)
}

fn read_temp_c(backend: &dyn HardwareBackend, rel_path: &str) -> Option<f64> {
    let millideg = backend
        .read_sysfs(rel_path)
        .ok()?
        .trim()
        .parse::<f64>()
        .ok()?;
    Some(millideg / 1000.0)
}

fn read_core_freqs_mhz(backend: &dyn HardwareBackend) -> Vec<u32> {
    let Ok(entries) = backend.list_dir(CPUFREQ_DIR) else {
        return Vec::new();
    };
    let mut policy_ids: Vec<u32> = entries
        .into_iter()
        .filter_map(|entry| entry.strip_prefix("policy")?.parse::<u32>().ok())
        .collect();
    policy_ids.sort_unstable();

    policy_ids
        .into_iter()
        .filter_map(|id| {
            let khz = backend
                .read_sysfs(&format!("{CPUFREQ_DIR}/policy{id}/scaling_cur_freq"))
                .ok()?
                .trim()
                .parse::<u32>()
                .ok()?;
            Some(khz / 1000)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::linux::LinuxBackend;
    use crate::backend::mock::MockBackend;
    use crate::backend::AccessMode;

    #[test]
    fn power_meter_handles_energy_uj_wraparound() {
        let max_range = 262_143_288_509u64;
        let prev = max_range - 10_000_000; // 10 J before wrap
        let curr = 35_000_000; // 35 J after wrap -> 45 J in 1.0 s = 45 W
        let watts = PowerMeter::compute_watts(prev, curr, max_range, 1.0).unwrap();
        assert!((watts - 45.0).abs() < 0.01);

        assert!(PowerMeter::compute_watts(100, 200, max_range, 0.0).is_none());
        assert!(PowerMeter::compute_watts(100, 200, max_range, -1.0).is_none());
        assert!(PowerMeter::compute_watts(100, 200, max_range, f64::NAN).is_none());
        assert!(PowerMeter::compute_watts(100, 200, max_range, f64::INFINITY).is_none());
        assert!(PowerMeter::compute_watts(max_range + 1, 10, max_range, 1.0).is_none());
    }

    #[test]
    fn decodes_active_and_latched_limit_reasons() {
        // 0x64F: bit 0=PROCHOT active, bit 1=Thermal active, bit 10=PL1 active, bit 11=PL2 active,
        // bit 16=PROCHOT log, bit 17=Thermal log, bit 26=PL1 log, bit 27=PL2 log, bit 13=EDP active, bit 29=EDP log
        let raw = (1u64 << 10) | (1u64 << 26) | (1u64 << 17);
        let lr = decode_limit_reasons(raw, 0);
        assert!(lr.pl1.active && lr.pl1.latched);
        assert!(!lr.thermal.active && lr.thermal.latched);
        assert!(!lr.pl2.active && !lr.pl2.latched);

        let full_64f = (1u64 << 0)
            | (1u64 << 16)
            | (1u64 << 6)
            | (1u64 << 22)
            | (1u64 << 11)
            | (1u64 << 27)
            | (1u64 << 13)
            | (1u64 << 29);
        let lr2 = decode_limit_reasons(full_64f, 0);
        assert!(lr2.prochot.active && lr2.prochot.latched);
        assert!(lr2.vr_thermal.active && lr2.vr_thermal.latched);
        assert!(lr2.pl2.active && lr2.pl2.latched);
        assert!(lr2.edp_other.active && lr2.edp_other.latched);

        // 0x1B1 package thermal/prochot bits also contribute
        let lr_pkg = decode_limit_reasons(0, (1u64 << 0) | (1u64 << 3));
        assert!(lr_pkg.thermal.active && !lr_pkg.thermal.latched);
        assert!(!lr_pkg.prochot.active && lr_pkg.prochot.latched);
    }

    #[test]
    fn clear_latched_limit_reasons_clears_log_bits_and_preserves_other_bits() {
        let mock = MockBackend::new_i5_13450hx(AccessMode::ReadWrite);
        // Set active PL1 (bit 10) + latched PL1 (bit 26) + latched thermal (bit 17) + reserved upper bit (bit 40)
        let init_64f = (1u64 << 10) | (1u64 << 26) | (1u64 << 17) | (1u64 << 40);
        mock.set_msr(MSR_CORE_PERF_LIMIT_REASONS, init_64f);
        mock.set_msr(
            MSR_IA32_PACKAGE_THERM_STATUS,
            (1u64 << 0) | (1u64 << 1) | (1u64 << 3),
        );
        mock.set_msr(MSR_IA32_THERM_STATUS, (1u64 << 0) | (1u64 << 1));

        clear_latched_limit_reasons(&mock).unwrap();

        let after_64f = mock.read_msr(0, MSR_CORE_PERF_LIMIT_REASONS).unwrap();
        assert_eq!(after_64f, (1u64 << 10) | (1u64 << 40));
        assert_eq!(
            mock.read_msr(0, MSR_IA32_PACKAGE_THERM_STATUS).unwrap(),
            1u64 << 0
        );
        assert_eq!(mock.read_msr(0, MSR_IA32_THERM_STATUS).unwrap(), 1u64 << 0);

        let ro = MockBackend::new_i5_13450hx(AccessMode::ReadOnly);
        assert!(matches!(
            clear_latched_limit_reasons(&ro),
            Err(LinvoltError::ReadOnlyMode)
        ));
    }

    #[test]
    fn read_telemetry_reads_mock_temps_freqs_power_and_limits() {
        let mock = MockBackend::new_i5_13450hx(AccessMode::ReadWrite);
        mock.set_msr(MSR_CORE_PERF_LIMIT_REASONS, (1u64 << 11) | (1u64 << 26));
        let mut meter = PowerMeter::new();

        let snap1 = read_telemetry(&mock, &mut meter);
        assert!(snap1.package_power_w.is_none());
        assert_eq!(snap1.package_temp_c, Some(52.0));
        assert_eq!(snap1.core_temps_c.len(), 10);
        assert_eq!(snap1.core_temps_c[0], 48.0);
        assert_eq!(snap1.core_freqs_mhz.len(), 16);
        assert_eq!(snap1.core_freqs_mhz[0], 2400);
        assert_eq!(snap1.core_freqs_mhz[12], 1800);
        let lr = snap1.limit_reasons.unwrap();
        assert!(lr.pl2.active);
        assert!(lr.pl1.latched);

        let snap2 = TelemetrySnapshot::capture(&mock, &mut meter);
        assert!(snap2.package_power_w.is_some());
    }

    #[test]
    fn read_telemetry_degrades_gracefully_without_msr() {
        let tmp = std::env::temp_dir().join("linvolt_test_telemetry_no_msr");
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(tmp.join("class/hwmon/hwmon0")).unwrap();
        std::fs::write(tmp.join("class/hwmon/hwmon0/name"), "coretemp\n").unwrap();
        std::fs::write(tmp.join("class/hwmon/hwmon0/temp1_input"), "55000\n").unwrap();
        std::fs::write(tmp.join("class/hwmon/hwmon0/temp2_input"), "51000\n").unwrap();
        std::fs::create_dir_all(tmp.join("devices/system/cpu/cpufreq/policy0")).unwrap();
        std::fs::write(
            tmp.join("devices/system/cpu/cpufreq/policy0/scaling_cur_freq"),
            "3200000\n",
        )
        .unwrap();

        let backend =
            LinuxBackend::with_roots(tmp.clone(), tmp.join("no_dev_cpu"), AccessMode::ReadOnly);
        let mut meter = PowerMeter::new();
        let snap = read_telemetry(&backend, &mut meter);
        assert_eq!(snap.package_temp_c, Some(55.0));
        assert_eq!(snap.core_temps_c, vec![51.0]);
        assert_eq!(snap.core_freqs_mhz, vec![3200]);
        assert!(snap.limit_reasons.is_none());

        let _ = std::fs::remove_dir_all(&tmp);
    }
}
