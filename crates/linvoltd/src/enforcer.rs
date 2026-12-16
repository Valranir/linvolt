//! Periodic read-first EC/DPTF power-limit enforcement loop for `linvoltd`.

use linvolt_core::backend::{AccessMode, HardwareBackend};
use linvolt_core::error::LinvoltError;
use linvolt_core::tpl::{
    apply_tpl, decode_tau, encode_tau, read_tpl, PowerLimit, RaplUnits, TplConfig,
    MSR_RAPL_POWER_UNIT,
};

use crate::controller::DaemonController;

const POWER_TOLERANCE_WATTS: f64 = 0.25;
const TAU_RELATIVE_TOLERANCE: f64 = 0.15;

/// Outcome of a single [`reconcile_power_limits_once`] pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnforceOutcome {
    SkippedSafeMode,
    SkippedDisabled,
    SkippedWatchdogActive,
    SkippedLocked,
    InSync,
    ReappliedLimits,
}

fn quantized_tau_secs(target_tau: f64, units: Option<&RaplUnits>) -> Option<f64> {
    let u = units?;
    let bits = encode_tau(target_tau, u.time_unit_s).ok()?;
    Some(decode_tau(bits, u.time_unit_s))
}

fn limit_in_sync(current: &PowerLimit, target: &PowerLimit, units: Option<&RaplUnits>) -> bool {
    let watts_ok = (current.watts - target.watts).abs() <= POWER_TOLERANCE_WATTS;
    let tau_ok = match quantized_tau_secs(target.tau_secs, units) {
        Some(expected_tau) => {
            let tol = (expected_tau.abs() * 1e-6).max(1e-9);
            (current.tau_secs - expected_tau).abs() <= tol
        }
        None => {
            let tau_tol = target.tau_secs.abs() * TAU_RELATIVE_TOLERANCE;
            (current.tau_secs - target.tau_secs).abs() <= tau_tol
        }
    };
    watts_ok && tau_ok && current.enabled == target.enabled && current.clamped == target.clamped
}

fn mmio_in_sync(current_mmio_w: Option<f64>, target: Option<&PowerLimit>, sync_mmio: bool) -> bool {
    if !sync_mmio {
        return true;
    }
    match (current_mmio_w, target) {
        (Some(actual_w), Some(target_limit)) => {
            (actual_w - target_limit.watts).abs() <= POWER_TOLERANCE_WATTS
        }
        (None, _) | (_, None) => true,
    }
}

/// Reads current TPL/MMIO power limits and re-applies only TPL if EC/DPTF drifted from the active profile.
pub fn reconcile_power_limits_once<B: HardwareBackend>(
    ctrl: &DaemonController<B>,
) -> Result<EnforceOutcome, LinvoltError> {
    if ctrl.is_safe_mode() {
        return Ok(EnforceOutcome::SkippedSafeMode);
    }
    if ctrl.backend().access_mode() != AccessMode::ReadWrite
        || !ctrl.is_profile_applied()
        || ctrl.is_msr_degraded()
        || ctrl.enforce_interval_secs() == 0
    {
        return Ok(EnforceOutcome::SkippedDisabled);
    }
    if ctrl.is_watchdog_active() {
        return Ok(EnforceOutcome::SkippedWatchdogActive);
    }

    let resolved = ctrl.active_resolved();
    if resolved.tpl_is_baseline {
        return Ok(EnforceOutcome::SkippedDisabled);
    }

    let current = read_tpl(ctrl.backend())?;
    if current.locked {
        return Ok(EnforceOutcome::SkippedLocked);
    }

    let units = ctrl
        .backend()
        .read_msr(0, MSR_RAPL_POWER_UNIT)
        .ok()
        .map(RaplUnits::decode);

    let tpl_cfg = &resolved.tpl;
    let pl1_ok = tpl_cfg
        .pl1
        .as_ref()
        .is_none_or(|target| limit_in_sync(&current.pl1, target, units.as_ref()));
    let pl2_ok = tpl_cfg
        .pl2
        .as_ref()
        .is_none_or(|target| limit_in_sync(&current.pl2, target, units.as_ref()));
    let mmio_pl1_ok = mmio_in_sync(current.mmio_pl1_w, tpl_cfg.pl1.as_ref(), tpl_cfg.sync_mmio);
    let mmio_pl2_ok = mmio_in_sync(current.mmio_pl2_w, tpl_cfg.pl2.as_ref(), tpl_cfg.sync_mmio);

    if pl1_ok && pl2_ok && mmio_pl1_ok && mmio_pl2_ok {
        return Ok(EnforceOutcome::InSync);
    }

    apply_tpl(
        ctrl.backend(),
        &TplConfig {
            allow_lock: false,
            ..tpl_cfg.clone()
        },
    )?;

    Ok(EnforceOutcome::ReappliedLimits)
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Instant;

    use linvolt_core::backend::mock::MockBackend;
    use linvolt_core::backend::{AccessMode, MsrAccess, MsrWritePlan, SysfsWritePlan};
    use linvolt_core::config::Config;
    use linvolt_core::fivr::{read_plane, VoltagePlane};
    use linvolt_core::tpl::{apply_tpl, read_tpl, PowerLimit, TplConfig, MSR_PKG_POWER_LIMIT};

    use crate::state::{save_config_atomic, write_pending_apply_synced, DaemonPaths};

    use super::*;

    const MSR_IA32_OC_MAILBOX: u32 = 0x150;
    const MMIO_PL1_PATH: &str = "class/powercap/intel-rapl-mmio:0/constraint_0_power_limit_uw";

    static NEXT_ID: AtomicU64 = AtomicU64::new(0);

    struct TempDirGuard {
        path: PathBuf,
    }

    impl TempDirGuard {
        fn new(label: &str) -> Self {
            let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "linvoltd-enforcer-test-{label}-{}-{id}",
                std::process::id()
            ));
            std::fs::create_dir_all(&path).expect("create temp test dir");
            Self { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    struct CountingBackend {
        inner: MockBackend,
        msr_writes: Mutex<Vec<(u32, u32, u64)>>,
        sysfs_writes: Mutex<Vec<(String, String)>>,
    }

    impl CountingBackend {
        fn new(inner: MockBackend) -> Self {
            Self {
                inner,
                msr_writes: Mutex::new(Vec::new()),
                sysfs_writes: Mutex::new(Vec::new()),
            }
        }

        fn reset_counts(&self) {
            self.msr_writes.lock().unwrap().clear();
            self.sysfs_writes.lock().unwrap().clear();
        }

        fn msr_writes(&self) -> Vec<(u32, u32, u64)> {
            self.msr_writes.lock().unwrap().clone()
        }

        fn sysfs_writes(&self) -> Vec<(String, String)> {
            self.sysfs_writes.lock().unwrap().clone()
        }
    }

    impl HardwareBackend for CountingBackend {
        fn access_mode(&self) -> AccessMode {
            self.inner.access_mode()
        }

        fn msr_access(&self) -> MsrAccess {
            self.inner.msr_access()
        }

        fn read_msr(&self, cpu: u32, reg: u32) -> Result<u64, LinvoltError> {
            self.inner.read_msr(cpu, reg)
        }

        fn write_msr(
            &self,
            cpu: u32,
            reg: u32,
            val: u64,
            desc: &str,
        ) -> Result<Option<MsrWritePlan>, LinvoltError> {
            let res = self.inner.write_msr(cpu, reg, val, desc)?;
            self.msr_writes.lock().unwrap().push((cpu, reg, val));
            Ok(res)
        }

        fn read_sysfs(&self, rel_path: &str) -> Result<String, LinvoltError> {
            self.inner.read_sysfs(rel_path)
        }

        fn write_sysfs(
            &self,
            rel_path: &str,
            val: &str,
        ) -> Result<Option<SysfsWritePlan>, LinvoltError> {
            let res = self.inner.write_sysfs(rel_path, val)?;
            self.sysfs_writes
                .lock()
                .unwrap()
                .push((rel_path.to_string(), val.to_string()));
            Ok(res)
        }

        fn list_dir(&self, rel_path: &str) -> Result<Vec<String>, LinvoltError> {
            self.inner.list_dir(rel_path)
        }

        fn drain_dry_run_plans(&self) -> (Vec<MsrWritePlan>, Vec<SysfsWritePlan>) {
            self.inner.drain_dry_run_plans()
        }
    }

    fn setup_performance_config(paths: &DaemonPaths, enforce_interval_secs: u64) {
        let mut cfg = Config::default_builtin();
        cfg.ac_profile = "Performance".to_string();
        cfg.enforce_interval_secs = enforce_interval_secs;
        save_config_atomic(paths, &cfg).unwrap();
    }

    #[test]
    fn in_sync_hardware_performs_zero_msr_or_sysfs_writes() {
        let dir = TempDirGuard::new("in-sync");
        let paths = DaemonPaths::in_temp_dir(dir.path());
        setup_performance_config(&paths, 5);

        let backend = Arc::new(CountingBackend::new(MockBackend::new_i5_13450hx(
            AccessMode::ReadWrite,
        )));
        let ctrl = DaemonController::bootstrap(Arc::clone(&backend), paths, false).unwrap();

        backend.reset_counts();
        let outcome = reconcile_power_limits_once(&ctrl).unwrap();
        assert_eq!(outcome, EnforceOutcome::InSync);
        assert!(
            backend.msr_writes().is_empty(),
            "expected zero MSR writes when in sync, got {:?}",
            backend.msr_writes()
        );
        assert!(
            backend.sysfs_writes().is_empty(),
            "expected zero sysfs writes when in sync, got {:?}",
            backend.sysfs_writes()
        );
    }

    #[test]
    fn ec_drift_on_mmio_or_msr_reapplies_only_tpl_without_touching_fivr() {
        let dir = TempDirGuard::new("ec-drift");
        let paths = DaemonPaths::in_temp_dir(dir.path());
        setup_performance_config(&paths, 5);

        let backend = Arc::new(CountingBackend::new(MockBackend::new_i5_13450hx(
            AccessMode::ReadWrite,
        )));
        let ctrl = DaemonController::bootstrap(Arc::clone(&backend), paths, false).unwrap();

        // 1. Simulate EC/DPTF throttling MMIO PL1 down to 28 W while MSR 0x610 stays at 75 W.
        backend.write_sysfs(MMIO_PL1_PATH, "28000000").unwrap();
        backend.reset_counts();

        let outcome = reconcile_power_limits_once(&ctrl).unwrap();
        assert_eq!(outcome, EnforceOutcome::ReappliedLimits);

        let msr_writes = backend.msr_writes();
        assert!(!msr_writes.is_empty());
        assert!(
            msr_writes
                .iter()
                .all(|&(_, reg, _)| reg == MSR_PKG_POWER_LIMIT),
            "expected only MSR 0x610 writes, got {msr_writes:?}"
        );
        assert!(
            msr_writes
                .iter()
                .all(|&(_, reg, _)| reg != MSR_IA32_OC_MAILBOX),
            "must never write FIVR 0x150 during TPL enforcement"
        );
        assert!(!backend.sysfs_writes().is_empty());

        let state = read_tpl(backend.as_ref()).unwrap();
        assert!((state.pl1.watts - 75.0).abs() <= 0.25);
        assert!((state.mmio_pl1_w.unwrap() - 75.0).abs() <= 0.25);
        assert!(!state.locked);

        // 2. Simulate EC/DPTF overwriting MSR 0x610 PL1 down to 35 W.
        apply_tpl(
            backend.as_ref(),
            &TplConfig {
                pl1: Some(PowerLimit {
                    watts: 35.0,
                    tau_secs: 28.0,
                    enabled: true,
                    clamped: true,
                }),
                pl2: None,
                sync_mmio: false,
                allow_lock: false,
            },
        )
        .unwrap();
        backend.reset_counts();

        let outcome = reconcile_power_limits_once(&ctrl).unwrap();
        assert_eq!(outcome, EnforceOutcome::ReappliedLimits);

        let msr_writes = backend.msr_writes();
        assert_eq!(msr_writes.len(), 1);
        assert_eq!(msr_writes[0].1, MSR_PKG_POWER_LIMIT);
        assert_eq!(msr_writes[0].2 & (1u64 << 63), 0);

        let state = read_tpl(backend.as_ref()).unwrap();
        assert!((state.pl1.watts - 75.0).abs() <= 0.25);
        assert!((state.pl2.watts - 157.0).abs() <= 0.25);
        assert!(
            (read_plane(backend.as_ref(), VoltagePlane::Core)
                .unwrap()
                .offset_mv
                - (-50.0))
                .abs()
                < 1.0
        );
    }

    #[test]
    fn skips_enforcement_during_safe_mode_or_active_watchdog_or_zero_interval() {
        // 1. Safe Mode
        {
            let dir = TempDirGuard::new("skip-safe-mode");
            let paths = DaemonPaths::in_temp_dir(dir.path());
            setup_performance_config(&paths, 5);
            write_pending_apply_synced(&paths, "Performance").unwrap();

            let backend = Arc::new(CountingBackend::new(MockBackend::new_i5_13450hx(
                AccessMode::ReadWrite,
            )));
            let ctrl = DaemonController::bootstrap(Arc::clone(&backend), paths, false).unwrap();
            assert!(ctrl.is_safe_mode());

            backend.reset_counts();
            assert_eq!(
                reconcile_power_limits_once(&ctrl).unwrap(),
                EnforceOutcome::SkippedSafeMode
            );
            assert!(backend.msr_writes().is_empty());
            assert!(backend.sysfs_writes().is_empty());
        }

        // 2. Zero interval (disabled)
        {
            let dir = TempDirGuard::new("skip-zero-interval");
            let paths = DaemonPaths::in_temp_dir(dir.path());
            setup_performance_config(&paths, 0);

            let backend = Arc::new(CountingBackend::new(MockBackend::new_i5_13450hx(
                AccessMode::ReadWrite,
            )));
            let ctrl = DaemonController::bootstrap(Arc::clone(&backend), paths, false).unwrap();

            backend.write_sysfs(MMIO_PL1_PATH, "28000000").unwrap();
            backend.reset_counts();
            assert_eq!(
                reconcile_power_limits_once(&ctrl).unwrap(),
                EnforceOutcome::SkippedDisabled
            );
            assert!(backend.msr_writes().is_empty());
            assert!(backend.sysfs_writes().is_empty());
        }

        // 3. Active watchdog
        {
            let dir = TempDirGuard::new("skip-watchdog");
            let paths = DaemonPaths::in_temp_dir(dir.path());
            setup_performance_config(&paths, 5);

            let backend = Arc::new(CountingBackend::new(MockBackend::new_i5_13450hx(
                AccessMode::ReadWrite,
            )));
            let mut ctrl = DaemonController::bootstrap(Arc::clone(&backend), paths, false).unwrap();

            let mut edited = ctrl.config().profiles["Performance"].clone();
            edited.fivr.insert(VoltagePlane::Core, -60.0);
            ctrl.apply_profile(edited, false, true, Instant::now())
                .unwrap();
            assert!(ctrl.is_watchdog_active());

            backend.write_sysfs(MMIO_PL1_PATH, "28000000").unwrap();
            backend.reset_counts();
            assert_eq!(
                reconcile_power_limits_once(&ctrl).unwrap(),
                EnforceOutcome::SkippedWatchdogActive
            );
            assert!(backend.msr_writes().is_empty());
            assert!(backend.sysfs_writes().is_empty());
        }

        // 4. Hardware locked (MSR 0x610 bit 63)
        {
            let dir = TempDirGuard::new("skip-locked");
            let paths = DaemonPaths::in_temp_dir(dir.path());
            setup_performance_config(&paths, 5);

            let backend = Arc::new(CountingBackend::new(MockBackend::new_i5_13450hx(
                AccessMode::ReadWrite,
            )));
            let ctrl = DaemonController::bootstrap(Arc::clone(&backend), paths, false).unwrap();

            let current_610 = backend.read_msr(0, MSR_PKG_POWER_LIMIT).unwrap();
            backend
                .write_msr(0, MSR_PKG_POWER_LIMIT, current_610 | (1u64 << 63), "lock")
                .unwrap();
            backend.reset_counts();
            assert_eq!(
                reconcile_power_limits_once(&ctrl).unwrap(),
                EnforceOutcome::SkippedLocked
            );
            assert!(backend.msr_writes().is_empty());
            assert!(backend.sysfs_writes().is_empty());
        }

        // 5. Baseline-only TPL profile (e.g. Balanced with tpl = None)
        {
            let dir = TempDirGuard::new("skip-baseline-tpl");
            let paths = DaemonPaths::in_temp_dir(dir.path());

            let backend = Arc::new(CountingBackend::new(MockBackend::new_i5_13450hx(
                AccessMode::ReadWrite,
            )));
            let ctrl = DaemonController::bootstrap(Arc::clone(&backend), paths, false).unwrap();
            assert!(ctrl.active_resolved().tpl_is_baseline);

            backend.write_sysfs(MMIO_PL1_PATH, "28000000").unwrap();
            backend.reset_counts();
            assert_eq!(
                reconcile_power_limits_once(&ctrl).unwrap(),
                EnforceOutcome::SkippedDisabled
            );
            assert!(backend.msr_writes().is_empty());
            assert!(backend.sysfs_writes().is_empty());
        }
    }

    #[test]
    fn midpoint_tau_quantization_remains_in_sync_without_repeated_rewrites() {
        let dir = TempDirGuard::new("midpoint-tau");
        let paths = DaemonPaths::in_temp_dir(dir.path());
        let mut cfg = Config::default_builtin();
        cfg.ac_profile = "Performance".to_string();
        cfg.enforce_interval_secs = 5;
        cfg.profiles
            .get_mut("Performance")
            .unwrap()
            .tpl
            .as_mut()
            .unwrap()
            .pl1
            .as_mut()
            .unwrap()
            .tau_secs = 1.125;
        save_config_atomic(&paths, &cfg).unwrap();

        let backend = Arc::new(CountingBackend::new(MockBackend::new_i5_13450hx(
            AccessMode::ReadWrite,
        )));
        let ctrl = DaemonController::bootstrap(Arc::clone(&backend), paths, false).unwrap();

        backend.reset_counts();
        assert_eq!(
            reconcile_power_limits_once(&ctrl).unwrap(),
            EnforceOutcome::InSync
        );
        assert!(backend.msr_writes().is_empty());
        assert!(backend.sysfs_writes().is_empty());
    }
}
