//! Intel RAPL / Turbo Power Limit (`MSR 0x606` / `0x610` + `intel-rapl-mmio`) control.

use std::io;

use serde::{Deserialize, Serialize};

use crate::backend::HardwareBackend;
use crate::error::LinvoltError;

/// Intel RAPL Power Unit MSR address (`MSR_RAPL_POWER_UNIT`).
pub const MSR_RAPL_POWER_UNIT: u32 = 0x606;

/// Intel Package Power Limit MSR address (`MSR_PKG_POWER_LIMIT`).
pub const MSR_PKG_POWER_LIMIT: u32 = 0x610;

/// Minimum allowed package power limit in watts.
pub const MIN_POWER_WATTS: f64 = 5.0;

/// Maximum allowed package power limit in watts.
pub const MAX_POWER_WATTS: f64 = 300.0;

const MSR_610_LOCK_BIT: u64 = 1 << 63;
const LIMIT_FIELD_MASK: u64 = 0x00FF_FFFF;
const MMIO_PL1_PATH: &str = "class/powercap/intel-rapl-mmio:0/constraint_0_power_limit_uw";
const MMIO_PL2_PATH: &str = "class/powercap/intel-rapl-mmio:0/constraint_1_power_limit_uw";

/// Decoded scaling units from `MSR 0x606` (`MSR_RAPL_POWER_UNIT`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RaplUnits {
    pub power_unit_w: f64,
    pub energy_unit_j: f64,
    pub time_unit_s: f64,
}

impl RaplUnits {
    /// Decodes `MSR 0x606` into physical power (W), energy (J), and time (s) units.
    pub fn decode(msr_606: u64) -> Self {
        let power_exp = msr_606 & 0xF;
        let energy_exp = (msr_606 >> 8) & 0x1F;
        let time_exp = (msr_606 >> 16) & 0xF;

        Self {
            power_unit_w: 1.0 / ((1u64 << power_exp) as f64),
            energy_unit_j: 1.0 / ((1u64 << energy_exp) as f64),
            time_unit_s: 1.0 / ((1u64 << time_exp) as f64),
        }
    }
}

/// A single RAPL package power limit (PL1 or PL2).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PowerLimit {
    pub watts: f64,
    pub tau_secs: f64,
    pub enabled: bool,
    pub clamped: bool,
}

/// Current TPL state read from `MSR 0x610` and optional `intel-rapl-mmio` sysfs nodes.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TplState {
    pub pl1: PowerLimit,
    pub pl2: PowerLimit,
    pub locked: bool,
    pub mmio_pl1_w: Option<f64>,
    pub mmio_pl2_w: Option<f64>,
}

/// Desired TPL configuration to apply via `MSR 0x610` and optional `intel-rapl-mmio` sync.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct TplConfig {
    #[serde(default)]
    pub pl1: Option<PowerLimit>,
    #[serde(default)]
    pub pl2: Option<PowerLimit>,
    #[serde(default)]
    pub sync_mmio: bool,
    #[serde(default)]
    pub allow_lock: bool,
}

/// Encodes a RAPL time window `tau_secs` into the 7-bit `(z << 5) | y` representation.
pub fn encode_tau(tau_secs: f64, time_unit_s: f64) -> Result<u8, LinvoltError> {
    if !tau_secs.is_finite() || tau_secs <= 0.0 {
        return Err(LinvoltError::SafetyViolation(format!(
            "RAPL time window {tau_secs} s must be finite and > 0"
        )));
    }
    if !time_unit_s.is_finite() || time_unit_s <= 0.0 {
        return Err(LinvoltError::SafetyViolation(format!(
            "RAPL time unit {time_unit_s} s must be finite and > 0"
        )));
    }

    let mut best_bits: u8 = 0;
    let mut best_err = f64::INFINITY;

    for y in 0u8..=31 {
        let base = (1u64 << y) as f64;
        for z in 0u8..=3 {
            let candidate = base * (1.0 + f64::from(z) / 4.0) * time_unit_s;
            let err = (candidate - tau_secs).abs();
            if err < best_err {
                best_err = err;
                best_bits = (z << 5) | y;
            }
        }
    }

    Ok(best_bits)
}

/// Decodes a 7-bit RAPL time window field into seconds.
pub fn decode_tau(bits: u8, time_unit_s: f64) -> f64 {
    let y = bits & 0x1F;
    let z = (bits >> 5) & 0x03;
    ((1u64 << y) as f64) * (1.0 + f64::from(z) / 4.0) * time_unit_s
}

/// Computes the next 64-bit `MSR 0x610` value via Read-Modify-Write while preserving reserved bits.
pub fn apply_msr_610_rmw(
    current: u64,
    units: &RaplUnits,
    cfg: &TplConfig,
) -> Result<u64, LinvoltError> {
    if (current & MSR_610_LOCK_BIT) != 0 {
        return Err(LinvoltError::HardwareLocked(
            "MSR 0x610 lock bit (bit 63) is already set".to_string(),
        ));
    }

    let mut next = current;

    if let Some(pl1) = &cfg.pl1 {
        let encoded = encode_limit_half(pl1, units, "PL1")?;
        next = (next & !LIMIT_FIELD_MASK) | encoded;
    }

    if let Some(pl2) = &cfg.pl2 {
        let encoded = encode_limit_half(pl2, units, "PL2")?;
        next = (next & !(LIMIT_FIELD_MASK << 32)) | (encoded << 32);
    }

    if cfg.allow_lock {
        next |= MSR_610_LOCK_BIT;
    } else {
        next &= !MSR_610_LOCK_BIT;
    }

    Ok(next)
}

/// Reads the current TPL limits (`MSR 0x606` / `0x610`) and optional `intel-rapl-mmio` sysfs limits.
pub fn read_tpl(backend: &dyn HardwareBackend) -> Result<TplState, LinvoltError> {
    let msr_606 = backend.read_msr(0, MSR_RAPL_POWER_UNIT)?;
    let msr_610 = backend.read_msr(0, MSR_PKG_POWER_LIMIT)?;
    let units = RaplUnits::decode(msr_606);

    let pl1 = decode_limit_half(msr_610 as u32, &units);
    let pl2 = decode_limit_half((msr_610 >> 32) as u32, &units);
    let locked = (msr_610 & MSR_610_LOCK_BIT) != 0;

    let mmio_pl1_w = read_mmio_limit_w(backend, MMIO_PL1_PATH)?;
    let mmio_pl2_w = read_mmio_limit_w(backend, MMIO_PL2_PATH)?;

    Ok(TplState {
        pl1,
        pl2,
        locked,
        mmio_pl1_w,
        mmio_pl2_w,
    })
}

/// Applies `cfg` to `MSR 0x610` via RMW and optionally syncs `intel-rapl-mmio` power limits.
pub fn apply_tpl(backend: &dyn HardwareBackend, cfg: &TplConfig) -> Result<(), LinvoltError> {
    let msr_606 = backend.read_msr(0, MSR_RAPL_POWER_UNIT)?;
    let current = backend.read_msr(0, MSR_PKG_POWER_LIMIT)?;
    let units = RaplUnits::decode(msr_606);

    let next = apply_msr_610_rmw(current, &units, cfg)?;
    let _ = backend.write_msr(0, MSR_PKG_POWER_LIMIT, next, "TPL MSR 0x610 update")?;

    if cfg.sync_mmio {
        apply_mmio_limits(
            backend,
            cfg.pl1.as_ref().map(|l| l.watts),
            cfg.pl2.as_ref().map(|l| l.watts),
        )?;
    }

    Ok(())
}

/// Returns `true` when MMIO power limits are present and agree with their MSR counterparts within `1.0 W`.
pub fn mmio_matches_msr(state: &TplState) -> bool {
    if state.mmio_pl1_w.is_none() && state.mmio_pl2_w.is_none() {
        return false;
    }
    let pl1_ok = state
        .mmio_pl1_w
        .is_none_or(|m| m.is_finite() && (m - state.pl1.watts).abs() <= 1.0);
    let pl2_ok = state
        .mmio_pl2_w
        .is_none_or(|m| m.is_finite() && (m - state.pl2.watts).abs() <= 1.0);
    pl1_ok && pl2_ok
}

/// Validates and writes raw watt limits directly to `intel-rapl-mmio` sysfs without touching `MSR 0x610`.
pub fn apply_mmio_limits(
    backend: &dyn HardwareBackend,
    mmio_pl1_w: Option<f64>,
    mmio_pl2_w: Option<f64>,
) -> Result<(), LinvoltError> {
    for (watts_opt, label, path) in [
        (mmio_pl1_w, "MMIO PL1", MMIO_PL1_PATH),
        (mmio_pl2_w, "MMIO PL2", MMIO_PL2_PATH),
    ] {
        if let Some(watts) = watts_opt {
            if !watts.is_finite() || !(MIN_POWER_WATTS..=MAX_POWER_WATTS).contains(&watts) {
                return Err(LinvoltError::SafetyViolation(format!(
                    "{label} power {watts} W outside allowed range [{MIN_POWER_WATTS}, {MAX_POWER_WATTS}] W"
                )));
            }
            let uw = (watts * 1_000_000.0).round() as u64;
            match backend.write_sysfs(path, &uw.to_string()) {
                Ok(_) => {}
                Err(LinvoltError::Io { source, .. })
                    if source.kind() == io::ErrorKind::NotFound => {}
                Err(err) => return Err(err),
            }
        }
    }
    Ok(())
}

fn encode_limit_half(
    limit: &PowerLimit,
    units: &RaplUnits,
    label: &str,
) -> Result<u64, LinvoltError> {
    if !limit.watts.is_finite() || !(MIN_POWER_WATTS..=MAX_POWER_WATTS).contains(&limit.watts) {
        return Err(LinvoltError::SafetyViolation(format!(
            "{label} power {} W outside allowed range [{MIN_POWER_WATTS}, {MAX_POWER_WATTS}] W",
            limit.watts
        )));
    }
    if !units.power_unit_w.is_finite() || units.power_unit_w <= 0.0 {
        return Err(LinvoltError::SafetyViolation(format!(
            "RAPL power unit {} W must be finite and > 0",
            units.power_unit_w
        )));
    }

    let tau_bits = encode_tau(limit.tau_secs, units.time_unit_s)?;
    let power_raw = ((limit.watts / units.power_unit_w).round() as u64).min(0x7FFF);

    let mut val = power_raw;
    if limit.enabled {
        val |= 1 << 15;
    }
    if limit.clamped {
        val |= 1 << 16;
    }
    val |= u64::from(tau_bits & 0x7F) << 17;
    Ok(val)
}

fn decode_limit_half(half: u32, units: &RaplUnits) -> PowerLimit {
    let watts = f64::from(half & 0x7FFF) * units.power_unit_w;
    let enabled = ((half >> 15) & 1) == 1;
    let clamped = ((half >> 16) & 1) == 1;
    let tau_bits = ((half >> 17) & 0x7F) as u8;
    let tau_secs = decode_tau(tau_bits, units.time_unit_s);

    PowerLimit {
        watts,
        tau_secs,
        enabled,
        clamped,
    }
}

fn read_mmio_limit_w(
    backend: &dyn HardwareBackend,
    rel_path: &str,
) -> Result<Option<f64>, LinvoltError> {
    match backend.read_sysfs(rel_path) {
        Ok(raw) => {
            let uw: u64 = raw
                .trim()
                .parse()
                .map_err(|e| LinvoltError::Parse(format!("{rel_path}: {e}")))?;
            Ok(Some((uw as f64) / 1_000_000.0))
        }
        Err(LinvoltError::Io { source, .. }) if source.kind() == io::ErrorKind::NotFound => {
            Ok(None)
        }
        Err(err) => Err(err),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::mock::MockBackend;
    use crate::backend::AccessMode;

    #[test]
    fn decodes_rapl_units_and_roundtrips_tau() {
        let units = RaplUnits::decode(0x000A_0E03);
        assert!((units.power_unit_w - 0.125).abs() < 1e-6);
        assert!((units.energy_unit_j - (1.0 / 16384.0)).abs() < 1e-9);
        assert!((units.time_unit_s - (1.0 / 1024.0)).abs() < 1e-6);
        for target in [0.00244, 1.0, 28.0, 56.0] {
            let bits = encode_tau(target, units.time_unit_s).unwrap();
            let decoded = decode_tau(bits, units.time_unit_s);
            assert!(
                (decoded - target).abs() / target < 0.25,
                "target={target}, decoded={decoded}"
            );
        }
    }

    #[test]
    fn rmw_preserves_reserved_bits_and_toggles_clamp_independently() {
        let units = RaplUnits::decode(0x000A_0E03);
        let reserved_pattern: u64 = (0xA5u64 << 24) | (0x5Au64 << 56);
        let cfg = TplConfig {
            pl1: Some(PowerLimit {
                watts: 65.0,
                tau_secs: 28.0,
                enabled: true,
                clamped: false,
            }),
            pl2: Some(PowerLimit {
                watts: 115.0,
                tau_secs: 0.00244,
                enabled: true,
                clamped: true,
            }),
            sync_mmio: false,
            allow_lock: false,
        };
        let next = apply_msr_610_rmw(reserved_pattern, &units, &cfg).unwrap();
        assert_eq!(next & (0xFFu64 << 24), 0xA5u64 << 24);
        assert_eq!(next & (0x7Fu64 << 56), 0x5Au64 << 56);
        assert_eq!((next >> 15) & 1, 1); // PL1 enable
        assert_eq!((next >> 16) & 1, 0); // PL1 clamp OFF
        assert_eq!((next >> 47) & 1, 1); // PL2 enable
        assert_eq!((next >> 48) & 1, 1); // PL2 clamp ON
        assert_eq!((next >> 63) & 1, 0); // Lock bit NEVER set
    }

    #[test]
    fn rejects_write_when_msr_610_already_locked_or_power_out_of_bounds() {
        let units = RaplUnits::decode(0x000A_0E03);
        let locked_msr = 1u64 << 63;
        let cfg = TplConfig {
            pl1: Some(PowerLimit {
                watts: 45.0,
                tau_secs: 28.0,
                enabled: true,
                clamped: true,
            }),
            pl2: None,
            sync_mmio: false,
            allow_lock: false,
        };
        assert!(matches!(
            apply_msr_610_rmw(locked_msr, &units, &cfg),
            Err(LinvoltError::HardwareLocked(_))
        ));

        for bad_watts in [2.0, 301.0, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let bad = TplConfig {
                pl1: Some(PowerLimit {
                    watts: bad_watts,
                    tau_secs: 28.0,
                    enabled: true,
                    clamped: true,
                }),
                pl2: None,
                sync_mmio: false,
                allow_lock: false,
            };
            assert!(
                matches!(
                    apply_msr_610_rmw(0, &units, &bad),
                    Err(LinvoltError::SafetyViolation(_))
                ),
                "expected SafetyViolation for watts={bad_watts}"
            );
        }

        for bad_tau in [0.0, -1.0, f64::NAN, f64::INFINITY] {
            let bad = TplConfig {
                pl1: None,
                pl2: Some(PowerLimit {
                    watts: 90.0,
                    tau_secs: bad_tau,
                    enabled: true,
                    clamped: false,
                }),
                sync_mmio: false,
                allow_lock: false,
            };
            assert!(
                matches!(
                    apply_msr_610_rmw(0, &units, &bad),
                    Err(LinvoltError::SafetyViolation(_))
                ),
                "expected SafetyViolation for tau={bad_tau}"
            );
        }
    }

    #[test]
    fn syncs_mmio_when_enabled() {
        let mock = MockBackend::new_i5_13450hx(AccessMode::ReadWrite);
        let cfg = TplConfig {
            pl1: Some(PowerLimit {
                watts: 75.0,
                tau_secs: 28.0,
                enabled: true,
                clamped: true,
            }),
            pl2: Some(PowerLimit {
                watts: 120.0,
                tau_secs: 0.00244,
                enabled: true,
                clamped: false,
            }),
            sync_mmio: true,
            allow_lock: false,
        };
        apply_tpl(&mock, &cfg).unwrap();
        let state = read_tpl(&mock).unwrap();
        assert!((state.pl1.watts - 75.0).abs() < 0.2);
        assert!((state.pl2.watts - 120.0).abs() < 0.2);
        assert!((state.mmio_pl1_w.unwrap() - 75.0).abs() < 0.1);
        assert!((state.mmio_pl2_w.unwrap() - 120.0).abs() < 0.1);
    }

    #[test]
    fn rmw_preserves_unmodified_half_and_respects_allow_lock() {
        let units = RaplUnits::decode(0x000A_0E03);
        let initial: u64 = 0x0042_84E8_00DD_81B8;

        let pl1_only = TplConfig {
            pl1: Some(PowerLimit {
                watts: 45.0,
                tau_secs: 28.0,
                enabled: true,
                clamped: false,
            }),
            pl2: None,
            sync_mmio: false,
            allow_lock: false,
        };
        let next = apply_msr_610_rmw(initial, &units, &pl1_only).unwrap();
        assert_eq!(next >> 32, initial >> 32);
        assert_eq!((next >> 63) & 1, 0);

        let with_lock = TplConfig {
            pl1: None,
            pl2: None,
            sync_mmio: false,
            allow_lock: true,
        };
        let locked = apply_msr_610_rmw(initial, &units, &with_lock).unwrap();
        assert_eq!(locked & !(1u64 << 63), initial);
        assert_eq!((locked >> 63) & 1, 1);
    }

    #[test]
    fn apply_tpl_respects_read_only_and_dry_run_modes() {
        let ro = MockBackend::new_i5_13450hx(AccessMode::ReadOnly);
        let cfg = TplConfig {
            pl1: Some(PowerLimit {
                watts: 65.0,
                tau_secs: 28.0,
                enabled: true,
                clamped: true,
            }),
            pl2: Some(PowerLimit {
                watts: 110.0,
                tau_secs: 0.00244,
                enabled: true,
                clamped: false,
            }),
            sync_mmio: true,
            allow_lock: false,
        };
        assert!(matches!(
            apply_tpl(&ro, &cfg),
            Err(LinvoltError::ReadOnlyMode)
        ));

        let dry = MockBackend::new_i5_13450hx(AccessMode::DryRun);
        apply_tpl(&dry, &cfg).unwrap();
        let (msr_plans, sysfs_plans) = dry.drain_dry_run_plans();
        assert_eq!(msr_plans.len(), 1);
        assert_eq!(msr_plans[0].register, MSR_PKG_POWER_LIMIT);
        assert_eq!(sysfs_plans.len(), 2);
        assert_eq!(sysfs_plans[0].path, MMIO_PL1_PATH);
        assert_eq!(sysfs_plans[0].new_value, "65000000");
        assert_eq!(sysfs_plans[1].path, MMIO_PL2_PATH);
        assert_eq!(sysfs_plans[1].new_value, "110000000");

        let state_after_dry = read_tpl(&dry).unwrap();
        assert!((state_after_dry.pl1.watts - 55.0).abs() < 0.01);
        assert!((state_after_dry.mmio_pl1_w.unwrap() - 55.0).abs() < 0.01);
    }

    #[test]
    fn missing_mmio_sysfs_nodes_are_ignored_gracefully() {
        struct NoMmioBackend(MockBackend);
        impl HardwareBackend for NoMmioBackend {
            fn access_mode(&self) -> AccessMode {
                self.0.access_mode()
            }
            fn msr_access(&self) -> crate::backend::MsrAccess {
                self.0.msr_access()
            }
            fn read_msr(&self, cpu: u32, reg: u32) -> Result<u64, LinvoltError> {
                self.0.read_msr(cpu, reg)
            }
            fn write_msr(
                &self,
                cpu: u32,
                reg: u32,
                val: u64,
                desc: &str,
            ) -> Result<Option<crate::backend::MsrWritePlan>, LinvoltError> {
                self.0.write_msr(cpu, reg, val, desc)
            }
            fn read_sysfs(&self, rel_path: &str) -> Result<String, LinvoltError> {
                if rel_path.contains("intel-rapl-mmio") {
                    return Err(LinvoltError::Io {
                        path: rel_path.to_string(),
                        source: io::Error::new(io::ErrorKind::NotFound, "missing"),
                    });
                }
                self.0.read_sysfs(rel_path)
            }
            fn write_sysfs(
                &self,
                rel_path: &str,
                val: &str,
            ) -> Result<Option<crate::backend::SysfsWritePlan>, LinvoltError> {
                if rel_path.contains("intel-rapl-mmio") {
                    return Err(LinvoltError::Io {
                        path: rel_path.to_string(),
                        source: io::Error::new(io::ErrorKind::NotFound, "missing"),
                    });
                }
                self.0.write_sysfs(rel_path, val)
            }
            fn list_dir(&self, rel_path: &str) -> Result<Vec<String>, LinvoltError> {
                self.0.list_dir(rel_path)
            }
            fn drain_dry_run_plans(
                &self,
            ) -> (
                Vec<crate::backend::MsrWritePlan>,
                Vec<crate::backend::SysfsWritePlan>,
            ) {
                self.0.drain_dry_run_plans()
            }
        }

        let backend = NoMmioBackend(MockBackend::new_i5_13450hx(AccessMode::ReadWrite));
        let cfg = TplConfig {
            pl1: Some(PowerLimit {
                watts: 60.0,
                tau_secs: 28.0,
                enabled: true,
                clamped: true,
            }),
            pl2: Some(PowerLimit {
                watts: 115.0,
                tau_secs: 0.00244,
                enabled: true,
                clamped: false,
            }),
            sync_mmio: true,
            allow_lock: false,
        };
        apply_tpl(&backend, &cfg).unwrap();
        let state = read_tpl(&backend).unwrap();
        assert!((state.pl1.watts - 60.0).abs() < 0.2);
        assert!((state.pl2.watts - 115.0).abs() < 0.2);
        assert_eq!(state.mmio_pl1_w, None);
        assert_eq!(state.mmio_pl2_w, None);
    }

    #[test]
    fn mmio_matches_msr_and_apply_mmio_limits_behave_safely() {
        let make_state = |pl1_w, pl2_w, mmio_pl1_w, mmio_pl2_w| TplState {
            pl1: PowerLimit {
                watts: pl1_w,
                tau_secs: 28.0,
                enabled: true,
                clamped: true,
            },
            pl2: PowerLimit {
                watts: pl2_w,
                tau_secs: 0.00244,
                enabled: true,
                clamped: false,
            },
            locked: false,
            mmio_pl1_w,
            mmio_pl2_w,
        };

        assert!(!mmio_matches_msr(&make_state(95.0, 162.0, None, None)));
        assert!(!mmio_matches_msr(&make_state(
            95.0,
            162.0,
            Some(55.0),
            Some(162.0)
        )));
        assert!(mmio_matches_msr(&make_state(
            55.0,
            162.0,
            Some(55.0),
            Some(162.0)
        )));

        let backend = MockBackend::new_i5_13450hx(AccessMode::ReadWrite);
        assert!(matches!(
            apply_mmio_limits(&backend, Some(999.0), None),
            Err(LinvoltError::SafetyViolation(_))
        ));
        apply_mmio_limits(&backend, Some(50.0), Some(60.0)).unwrap();
        let after = read_tpl(&backend).unwrap();
        assert!((after.mmio_pl1_w.unwrap() - 50.0).abs() < 0.01);
        assert!((after.mmio_pl2_w.unwrap() - 60.0).abs() < 0.01);
        assert!((after.pl1.watts - 55.0).abs() < 0.25);
    }
}
