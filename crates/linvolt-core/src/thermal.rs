//! Intel thermal, PROCHOT (`MSR 0x1FC`, `MSR 0x1A2`), and turbo (`no_turbo`) controls.

use std::io;

use serde::{Deserialize, Serialize};

use crate::backend::HardwareBackend;
use crate::error::LinvoltError;

/// Intel `MSR_POWER_CTL` address (bit 0 = BD PROCHOT enable).
pub const MSR_POWER_CTL: u32 = 0x1FC;

/// Intel `MSR_TEMPERATURE_TARGET` address (bits 23:16 = TjMax °C, bits 29:24 = PROCHOT offset °C).
pub const MSR_TEMPERATURE_TARGET: u32 = 0x1A2;

/// Maximum allowed PROCHOT temperature offset below factory TjMax in °C.
pub const MAX_PROCHOT_OFFSET_C: u8 = 63;

const MSR_IA32_MISC_ENABLE: u32 = 0x1A0;
const NO_TURBO_PATH: &str = "devices/system/cpu/intel_pstate/no_turbo";
const PROCHOT_OFFSET_MASK: u64 = 0x3F << 24;

/// Current thermal and throttling state read from MSRs and sysfs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThermalState {
    pub bd_prochot_enabled: bool,
    pub tjmax_c: u8,
    pub prochot_offset_c: u8,
    pub turbo_disabled: bool,
}

/// Desired thermal and throttling configuration (`None` fields are left unchanged).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ThermalConfig {
    #[serde(default)]
    pub bd_prochot_enabled: Option<bool>,
    #[serde(default)]
    pub prochot_offset_c: Option<u8>,
    #[serde(default)]
    pub turbo_disabled: Option<bool>,
}

/// Reads the current thermal and throttling state (`MSR 0x1FC`, `MSR 0x1A2`, `no_turbo`).
pub fn read_thermal(backend: &dyn HardwareBackend) -> Result<ThermalState, LinvoltError> {
    let msr_1fc = backend.read_msr(0, MSR_POWER_CTL)?;
    let msr_1a2 = backend.read_msr(0, MSR_TEMPERATURE_TARGET)?;

    let bd_prochot_enabled = (msr_1fc & 1) == 1;
    let tjmax_c = ((msr_1a2 >> 16) & 0xFF) as u8;
    let prochot_offset_c = ((msr_1a2 >> 24) & 0x3F) as u8;
    let turbo_disabled = read_turbo_disabled(backend)?;

    Ok(ThermalState {
        bd_prochot_enabled,
        tjmax_c,
        prochot_offset_c,
        turbo_disabled,
    })
}

/// Validates and applies thermal and throttling settings via Read-Modify-Write MSR updates and sysfs.
pub fn apply_thermal(
    backend: &dyn HardwareBackend,
    cfg: &ThermalConfig,
) -> Result<(), LinvoltError> {
    if let Some(offset) = cfg.prochot_offset_c {
        if offset > MAX_PROCHOT_OFFSET_C {
            return Err(LinvoltError::SafetyViolation(format!(
                "PROCHOT offset {offset} °C exceeds maximum allowed {MAX_PROCHOT_OFFSET_C} °C"
            )));
        }
    }

    if let Some(bd_prochot_enabled) = cfg.bd_prochot_enabled {
        let current = backend.read_msr(0, MSR_POWER_CTL)?;
        let next = if bd_prochot_enabled {
            current | 1
        } else {
            current & !1
        };
        let _ = backend.write_msr(0, MSR_POWER_CTL, next, "BD PROCHOT MSR 0x1FC update")?;
    }

    if let Some(offset) = cfg.prochot_offset_c {
        let current = backend.read_msr(0, MSR_TEMPERATURE_TARGET)?;
        let next = (current & !PROCHOT_OFFSET_MASK) | (u64::from(offset) << 24);
        let _ = backend.write_msr(
            0,
            MSR_TEMPERATURE_TARGET,
            next,
            "PROCHOT offset MSR 0x1A2 update",
        )?;
    }

    if let Some(turbo_disabled) = cfg.turbo_disabled {
        let val = if turbo_disabled { "1" } else { "0" };
        match backend.write_sysfs(NO_TURBO_PATH, val) {
            Ok(_) => {}
            Err(LinvoltError::Io { source, .. }) if source.kind() == io::ErrorKind::NotFound => {
                if read_turbo_disabled(backend)? != turbo_disabled {
                    return Err(LinvoltError::Io {
                        path: NO_TURBO_PATH.to_string(),
                        source,
                    });
                }
            }
            Err(err) => return Err(err),
        }
    }

    Ok(())
}

fn read_turbo_disabled(backend: &dyn HardwareBackend) -> Result<bool, LinvoltError> {
    match backend.read_sysfs(NO_TURBO_PATH) {
        Ok(raw) => match raw.trim() {
            "0" => Ok(false),
            "1" => Ok(true),
            other => Err(LinvoltError::Parse(format!(
                "{NO_TURBO_PATH}: expected '0' or '1', got '{other}'"
            ))),
        },
        Err(LinvoltError::Io { source, .. }) if source.kind() == io::ErrorKind::NotFound => {
            let msr_1a0 = backend.read_msr(0, MSR_IA32_MISC_ENABLE)?;
            Ok(((msr_1a0 >> 38) & 1) == 1)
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
    fn thermal_rmw_preserves_other_bits_and_rejects_offset_above_63() {
        let mock = MockBackend::new_i5_13450hx(AccessMode::ReadWrite);
        mock.set_msr(MSR_POWER_CTL, 0x0000_0000_0004_005F);
        apply_thermal(
            &mock,
            &ThermalConfig {
                bd_prochot_enabled: Some(false),
                prochot_offset_c: Some(10),
                turbo_disabled: Some(true),
            },
        )
        .unwrap();
        assert_eq!(
            mock.read_msr(0, MSR_POWER_CTL).unwrap(),
            0x0000_0000_0004_005E
        );
        let st = read_thermal(&mock).unwrap();
        assert!(!st.bd_prochot_enabled);
        assert_eq!(st.tjmax_c, 100);
        assert_eq!(st.prochot_offset_c, 10);
        assert!(st.turbo_disabled);

        assert!(matches!(
            apply_thermal(
                &mock,
                &ThermalConfig {
                    bd_prochot_enabled: None,
                    prochot_offset_c: Some(64),
                    turbo_disabled: None,
                }
            ),
            Err(LinvoltError::SafetyViolation(_))
        ));
    }

    #[test]
    fn msr_1a2_rmw_preserves_tjmax_and_reserved_bits() {
        let mock = MockBackend::new_i5_13450hx(AccessMode::ReadWrite);
        let base_1a2: u64 = 0xDEAD_C064_BEEF;
        mock.set_msr(MSR_TEMPERATURE_TARGET, base_1a2);

        apply_thermal(
            &mock,
            &ThermalConfig {
                bd_prochot_enabled: None,
                prochot_offset_c: Some(15),
                turbo_disabled: None,
            },
        )
        .unwrap();

        let updated = mock.read_msr(0, MSR_TEMPERATURE_TARGET).unwrap();
        assert_eq!(
            updated & !PROCHOT_OFFSET_MASK,
            base_1a2 & !PROCHOT_OFFSET_MASK
        );
        let st = read_thermal(&mock).unwrap();
        assert_eq!(st.tjmax_c, 100);
        assert_eq!(st.prochot_offset_c, 15);
    }

    #[test]
    fn validation_rejects_invalid_offset_before_any_writes() {
        let mock = MockBackend::new_i5_13450hx(AccessMode::ReadWrite);
        let before_1fc = mock.read_msr(0, MSR_POWER_CTL).unwrap();
        let before_turbo = mock.read_sysfs(NO_TURBO_PATH).unwrap();

        let res = apply_thermal(
            &mock,
            &ThermalConfig {
                bd_prochot_enabled: Some(false),
                prochot_offset_c: Some(64),
                turbo_disabled: Some(true),
            },
        );
        assert!(matches!(res, Err(LinvoltError::SafetyViolation(_))));
        assert_eq!(mock.read_msr(0, MSR_POWER_CTL).unwrap(), before_1fc);
        assert_eq!(mock.read_sysfs(NO_TURBO_PATH).unwrap(), before_turbo);
    }

    #[test]
    fn dry_run_and_read_only_respect_access_modes() {
        let dry = MockBackend::new_i5_13450hx(AccessMode::DryRun);
        apply_thermal(
            &dry,
            &ThermalConfig {
                bd_prochot_enabled: Some(false),
                prochot_offset_c: Some(5),
                turbo_disabled: Some(true),
            },
        )
        .unwrap();
        let (msr_plans, sysfs_plans) = dry.drain_dry_run_plans();
        assert_eq!(msr_plans.len(), 2);
        assert_eq!(msr_plans[0].register, MSR_POWER_CTL);
        assert_eq!(msr_plans[1].register, MSR_TEMPERATURE_TARGET);
        assert_eq!(sysfs_plans.len(), 1);
        assert_eq!(sysfs_plans[0].path, NO_TURBO_PATH);

        let st = read_thermal(&dry).unwrap();
        assert!(st.bd_prochot_enabled);
        assert_eq!(st.prochot_offset_c, 0);
        assert!(!st.turbo_disabled);

        let ro = MockBackend::new_i5_13450hx(AccessMode::ReadOnly);
        assert!(matches!(
            apply_thermal(
                &ro,
                &ThermalConfig {
                    bd_prochot_enabled: Some(false),
                    prochot_offset_c: None,
                    turbo_disabled: None,
                }
            ),
            Err(LinvoltError::ReadOnlyMode)
        ));
    }
}
