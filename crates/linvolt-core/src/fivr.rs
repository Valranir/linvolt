//! Intel FIVR Overclocking Mailbox (`MSR 0x150`) voltage offset encoding and control.

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::backend::{AccessMode, HardwareBackend};
use crate::error::LinvoltError;

/// Intel Overclocking Mailbox MSR address.
pub const MSR_OC_MAILBOX: u32 = 0x150;

/// Minimum allowed FIVR voltage offset in millivolts.
pub const MIN_OFFSET_MV: f64 = -250.0;

/// Maximum allowed FIVR voltage offset in millivolts (strict no-overvolt policy).
pub const MAX_OFFSET_MV: f64 = 0.0;

const OC_MAILBOX_RUN_BUSY: u64 = 1 << 63;
const OC_CMD_READ_VOLTAGE: u64 = 0x10;
const OC_CMD_WRITE_VOLTAGE: u64 = 0x11;
const FIVR_STEPS_PER_MV: f64 = 1.024;

/// Intel FIVR voltage domain indices for `MSR 0x150`.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum VoltagePlane {
    /// IA Core voltage plane (`0`).
    Core = 0,
    /// Integrated GPU (GT) voltage plane (`1`).
    Gpu = 1,
    /// Ring / LLC Cache voltage plane (`2`).
    Cache = 2,
    /// System Agent / Uncore voltage plane (`3`).
    Uncore = 3,
    /// Analog I/O voltage plane (`4`).
    AnalogIo = 4,
}

impl VoltagePlane {
    /// All supported FIVR voltage planes in mailbox index order.
    pub const ALL: [Self; 5] = [
        Self::Core,
        Self::Gpu,
        Self::Cache,
        Self::Uncore,
        Self::AnalogIo,
    ];
}

impl fmt::Display for VoltagePlane {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Core => f.write_str("Core"),
            Self::Gpu => f.write_str("GPU"),
            Self::Cache => f.write_str("Cache"),
            Self::Uncore => f.write_str("Uncore"),
            Self::AnalogIo => f.write_str("Analog I/O"),
        }
    }
}

/// Voltage offset read back from a FIVR plane.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlaneReading {
    pub plane: VoltagePlane,
    pub offset_mv: f64,
}

/// Outcome of applying a voltage offset to a FIVR plane.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ApplyPlaneResult {
    pub plane: VoltagePlane,
    pub requested_mv: f64,
    pub readback_mv: f64,
    pub bios_locked: bool,
}

/// Validates and encodes a FIVR voltage offset in millivolts into the 32-bit mailbox data payload.
///
/// Enforces the strict no-overvolt range `[-250.0, 0.0]` mV and finite values only.
pub fn encode_offset_mv(mv: f64) -> Result<u32, LinvoltError> {
    if !mv.is_finite() || !(MIN_OFFSET_MV..=MAX_OFFSET_MV).contains(&mv) {
        return Err(LinvoltError::SafetyViolation(format!(
            "FIVR offset {mv} mV outside allowed range [{MIN_OFFSET_MV}, {MAX_OFFSET_MV}] mV"
        )));
    }

    let steps = (mv * FIVR_STEPS_PER_MV).round() as i32;
    Ok(((steps as u32) & 0x7FF) << 21)
}

/// Decodes a 32-bit FIVR mailbox data payload into a voltage offset in millivolts.
pub fn decode_offset_mv(raw_low32: u32) -> f64 {
    let steps = (raw_low32 as i32) >> 21;
    f64::from(steps) / FIVR_STEPS_PER_MV
}

/// Builds the 64-bit `MSR 0x150` command to latch a plane's current voltage offset for reading.
pub fn build_read_cmd(plane: VoltagePlane) -> u64 {
    OC_MAILBOX_RUN_BUSY | ((plane as u64) << 40) | (OC_CMD_READ_VOLTAGE << 32)
}

/// Validates `mv` and builds the 64-bit `MSR 0x150` command to write a plane's voltage offset.
pub fn build_write_cmd(plane: VoltagePlane, mv: f64) -> Result<u64, LinvoltError> {
    let encoded = encode_offset_mv(mv)?;
    Ok(OC_MAILBOX_RUN_BUSY
        | ((plane as u64) << 40)
        | (OC_CMD_WRITE_VOLTAGE << 32)
        | u64::from(encoded))
}

/// Reads the current voltage offset of `plane` via the `MSR 0x150` mailbox.
pub fn read_plane(
    backend: &dyn HardwareBackend,
    plane: VoltagePlane,
) -> Result<PlaneReading, LinvoltError> {
    if backend.access_mode() == AccessMode::DryRun {
        return Err(LinvoltError::ReadOnlyMode);
    }
    let cmd = build_read_cmd(plane);
    let _ = backend.write_msr(0, MSR_OC_MAILBOX, cmd, &format!("FIVR read {plane}"))?;
    let raw = backend.read_msr(0, MSR_OC_MAILBOX)?;
    Ok(PlaneReading {
        plane,
        offset_mv: decode_offset_mv(raw as u32),
    })
}

/// Applies a voltage offset `mv` to `plane` and verifies readback when in read-write mode.
///
/// Rejects out-of-range or non-finite offsets with [`LinvoltError::SafetyViolation`] before
/// issuing any backend write.
pub fn apply_plane(
    backend: &dyn HardwareBackend,
    plane: VoltagePlane,
    mv: f64,
) -> Result<ApplyPlaneResult, LinvoltError> {
    let cmd = build_write_cmd(plane, mv)?;
    let _ = backend.write_msr(
        0,
        MSR_OC_MAILBOX,
        cmd,
        &format!("FIVR write {plane} {mv:.2} mV"),
    )?;

    if backend.access_mode() == AccessMode::DryRun {
        return Ok(ApplyPlaneResult {
            plane,
            requested_mv: mv,
            readback_mv: mv,
            bios_locked: false,
        });
    }

    let reading = read_plane(backend, plane)?;
    let bios_locked = mv <= -2.0 && reading.offset_mv.abs() < 0.5;
    Ok(ApplyPlaneResult {
        plane,
        requested_mv: mv,
        readback_mv: reading.offset_mv,
        bios_locked,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::mock::MockBackend;

    #[test]
    fn rejects_positive_out_of_range_and_non_finite_offsets() {
        for bad in [
            0.001,
            1.0,
            50.0,
            -250.1,
            f64::NAN,
            f64::INFINITY,
            f64::NEG_INFINITY,
        ] {
            assert!(
                matches!(encode_offset_mv(bad), Err(LinvoltError::SafetyViolation(_))),
                "expected error for {bad}"
            );
        }
    }

    #[test]
    fn encodes_and_decodes_known_reference_vectors() {
        assert_eq!(encode_offset_mv(0.0).unwrap(), 0x0000_0000);
        // -100 mV -> round(-102.4) = -102 = 0x79A (11-bit) -> << 21 = 0xF340_0000
        assert_eq!(encode_offset_mv(-100.0).unwrap(), 0xF340_0000);
        assert!((decode_offset_mv(0xF340_0000) - (-99.609375)).abs() < 0.01);
        assert_eq!(
            build_write_cmd(VoltagePlane::Core, -100.0).unwrap(),
            0x8000_0011_F340_0000
        );
        assert_eq!(
            build_write_cmd(VoltagePlane::Cache, -50.0).unwrap(),
            0x8000_0211_F9A0_0000
        );
    }

    #[test]
    fn detects_bios_lock_when_readback_stays_zero() {
        let mock = MockBackend::new_i5_13450hx(AccessMode::ReadWrite);
        mock.set_fivr_bios_locked(true);
        let res = apply_plane(&mock, VoltagePlane::Core, -80.0).unwrap();
        assert!(res.bios_locked);
        assert!((res.readback_mv - 0.0).abs() < 0.01);
    }

    #[test]
    fn applies_and_reads_back_undervolt_when_unlocked() {
        let mock = MockBackend::new_i5_13450hx(AccessMode::ReadWrite);
        let res = apply_plane(&mock, VoltagePlane::Core, -80.0).unwrap();
        assert!(!res.bios_locked);
        assert!((res.readback_mv - (-80.0)).abs() < 1.0);
    }

    #[test]
    fn apply_plane_rejects_bad_offsets_before_backend_write() {
        let ro = MockBackend::new_i5_13450hx(AccessMode::ReadOnly);
        let dry = MockBackend::new_i5_13450hx(AccessMode::DryRun);

        for bad in [0.1, -250.1, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert!(matches!(
                apply_plane(&ro, VoltagePlane::Core, bad),
                Err(LinvoltError::SafetyViolation(_))
            ));
            assert!(matches!(
                apply_plane(&dry, VoltagePlane::Core, bad),
                Err(LinvoltError::SafetyViolation(_))
            ));
        }

        let (msr_plans, sysfs_plans) = dry.drain_dry_run_plans();
        assert!(msr_plans.is_empty());
        assert!(sysfs_plans.is_empty());
    }

    #[test]
    fn apply_plane_in_read_only_mode_returns_read_only_error() {
        let ro = MockBackend::new_i5_13450hx(AccessMode::ReadOnly);
        assert!(matches!(
            apply_plane(&ro, VoltagePlane::Core, -50.0),
            Err(LinvoltError::ReadOnlyMode)
        ));
    }

    #[test]
    fn apply_plane_in_dry_run_records_plan_and_skips_readback() {
        let dry = MockBackend::new_i5_13450hx(AccessMode::DryRun);
        let res = apply_plane(&dry, VoltagePlane::Cache, -50.0).unwrap();
        assert_eq!(res.plane, VoltagePlane::Cache);
        assert_eq!(res.requested_mv, -50.0);
        assert_eq!(res.readback_mv, -50.0);
        assert!(!res.bios_locked);

        let (msr_plans, sysfs_plans) = dry.drain_dry_run_plans();
        assert!(sysfs_plans.is_empty());
        assert_eq!(msr_plans.len(), 1);
        assert_eq!(msr_plans[0].register, MSR_OC_MAILBOX);
        assert_eq!(msr_plans[0].new_value, 0x8000_0211_F9A0_0000);
    }

    #[test]
    fn all_planes_encode_read_and_apply_independently() {
        assert_eq!(VoltagePlane::ALL.len(), 5);
        assert_eq!(build_read_cmd(VoltagePlane::Core), 0x8000_0010_0000_0000);
        assert_eq!(
            build_read_cmd(VoltagePlane::AnalogIo),
            0x8000_0410_0000_0000
        );

        let mock = MockBackend::new_i5_13450hx(AccessMode::ReadWrite);
        let offsets = [-125.0, -25.0, -75.0, -40.0, -10.0];
        for (plane, mv) in VoltagePlane::ALL.into_iter().zip(offsets) {
            let res = apply_plane(&mock, plane, mv).unwrap();
            assert!(!res.bios_locked);
            assert!((res.readback_mv - mv).abs() < 1.0);
        }

        for (plane, mv) in VoltagePlane::ALL.into_iter().zip(offsets) {
            let reading = read_plane(&mock, plane).unwrap();
            assert_eq!(reading.plane, plane);
            assert!((reading.offset_mv - mv).abs() < 1.0);
        }
    }

    #[test]
    fn read_plane_in_dry_run_mode_returns_read_only_error_without_planning_writes() {
        let dry = MockBackend::new_i5_13450hx(AccessMode::DryRun);
        assert!(matches!(
            read_plane(&dry, VoltagePlane::Core),
            Err(LinvoltError::ReadOnlyMode)
        ));
        let (msr_plans, sysfs_plans) = dry.drain_dry_run_plans();
        assert!(msr_plans.is_empty());
        assert!(sysfs_plans.is_empty());
    }

    #[test]
    fn boundary_offsets_encode_and_decode() {
        assert_eq!(encode_offset_mv(-0.0).unwrap(), 0x0000_0000);
        assert_eq!(decode_offset_mv(0x0000_0000), 0.0);

        let min_encoded = encode_offset_mv(MIN_OFFSET_MV).unwrap();
        assert!((decode_offset_mv(min_encoded) - (-250.0)).abs() < 0.01);
    }
}
