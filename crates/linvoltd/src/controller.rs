//! State machine controller for `linvoltd`: Safe Mode, watchdog, transient apply, save, and revert.

use std::sync::Arc;
use std::time::{Duration, Instant};

use linvolt_core::apply_resolved_profile;
use linvolt_core::backend::{AccessMode, HardwareBackend, MsrAccess};
use linvolt_core::config::{ApplyReport, Config, HardwareBaseline, Profile, ResolvedProfile};
use linvolt_core::error::LinvoltError;
use linvolt_core::fivr::{read_plane, PlaneReading, VoltagePlane};
use linvolt_core::hwp::{read_hwp, HwpState};
use linvolt_core::telemetry::{clear_latched_limit_reasons, PowerMeter, TelemetrySnapshot};
use linvolt_core::thermal::{read_thermal, ThermalState};
use linvolt_core::tpl::{read_tpl, TplState};
use serde::{Deserialize, Serialize};

use crate::state::{
    check_stale_pending_apply, clear_pending_apply, load_or_capture_baseline, load_or_init_config,
    save_config_atomic, write_pending_apply_synced, DaemonPaths,
};

const BOOT_GUARD_MIN_UPTIME_SECS: u64 = 30;

/// Watchdog countdown status exposed in [`DaemonStatus`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WatchdogState {
    pub active: bool,
    pub remaining_secs: u64,
}

/// Live hardware snapshot embedded in [`DaemonStatus`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HardwareStatus {
    pub access_mode: AccessMode,
    pub msr_access: MsrAccess,
    pub fivr: Option<Vec<PlaneReading>>,
    pub tpl: Option<TplState>,
    pub thermal: Option<ThermalState>,
    pub hwp: Option<HwpState>,
    pub telemetry: TelemetrySnapshot,
    pub notes: Vec<String>,
}

/// Full daemon and hardware status serialized by `status_json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DaemonStatus {
    pub safe_mode: bool,
    pub active_profile: String,
    pub dirty: bool,
    pub watchdog: WatchdogState,
    pub hardware: HardwareStatus,
}

#[derive(Debug, Clone)]
struct WatchdogPending {
    deadline: Instant,
    prev_profile: Profile,
    prev_allow_lock: bool,
    prev_dirty: bool,
}

/// Coordinates configuration, crash-guard Safe Mode, transient tuning, watchdog rollback, and hardware writes.
pub struct DaemonController<B: HardwareBackend> {
    backend: Arc<B>,
    paths: DaemonPaths,
    baseline: HardwareBaseline,
    config: Config,
    active_profile: String,
    current_profile: Profile,
    current_resolved: ResolvedProfile,
    current_allow_lock: bool,
    dirty: bool,
    safe_mode: bool,
    watchdog: Option<WatchdogPending>,
    boot_guard_cleared: bool,
    power_meter: PowerMeter,
}

impl<B: HardwareBackend> DaemonController<B> {
    /// Captures or loads the boot baseline, loads config, checks the crash guard, and applies the startup profile unless in Safe Mode.
    pub fn bootstrap(
        backend: Arc<B>,
        paths: DaemonPaths,
        on_battery: bool,
    ) -> Result<Self, LinvoltError> {
        // Capture baseline first before any profile writes can alter hardware state.
        let baseline = load_or_capture_baseline(&paths, backend.as_ref())?;
        let config = load_or_init_config(&paths)?;

        let active_profile = if on_battery {
            config.battery_profile.clone()
        } else {
            config.ac_profile.clone()
        };

        let current_profile = config
            .profiles
            .get(&active_profile)
            .cloned()
            .ok_or_else(|| {
                LinvoltError::InvalidConfig(format!(
                    "configured startup profile '{active_profile}' does not exist"
                ))
            })?;
        let current_resolved = current_profile.resolve_with_baseline(&baseline);

        let stale_marker = check_stale_pending_apply(&paths)?;
        let safe_mode = if stale_marker.is_some() {
            // Leave hardware untouched and keep pending_apply on disk until explicit clear_safe_mode().
            true
        } else {
            write_pending_apply_synced(&paths, &active_profile)?;
            apply_resolved_profile(backend.as_ref(), &current_resolved, false)?;
            false
        };

        Ok(Self {
            backend,
            paths,
            baseline,
            config,
            active_profile,
            current_profile,
            current_resolved,
            current_allow_lock: false,
            dirty: false,
            safe_mode,
            watchdog: None,
            boot_guard_cleared: false,
            power_meter: PowerMeter::new(),
        })
    }

    /// Returns a reference to the underlying [`HardwareBackend`].
    pub fn backend(&self) -> &B {
        self.backend.as_ref()
    }

    /// Returns the filesystem paths managed by this controller.
    pub fn paths(&self) -> &DaemonPaths {
        &self.paths
    }

    /// Returns the currently active resolved profile.
    pub fn active_resolved(&self) -> &ResolvedProfile {
        &self.current_resolved
    }

    /// Returns `true` if the daemon entered crash-guard Safe Mode at startup.
    pub fn is_safe_mode(&self) -> bool {
        self.safe_mode
    }

    /// Returns `true` if a transient apply is awaiting confirmation before the watchdog expires.
    pub fn is_watchdog_active(&self) -> bool {
        self.watchdog.is_some()
    }

    /// Returns `true` if transient edits have been applied without saving to `config.toml`.
    pub fn is_dirty(&self) -> bool {
        self.dirty
    }

    /// Returns the configured periodic power-limit enforcement interval in seconds.
    pub fn enforce_interval_secs(&self) -> u64 {
        self.config.enforce_interval_secs
    }

    /// Returns the currently loaded [`Config`].
    pub fn config(&self) -> &Config {
        &self.config
    }

    /// Returns the name of the active profile.
    pub fn active_profile_name(&self) -> &str {
        &self.active_profile
    }

    fn ensure_not_safe_mode(&self) -> Result<(), LinvoltError> {
        if self.safe_mode {
            return Err(LinvoltError::HardwareLocked(
                "daemon is in Safe Mode; clear Safe Mode first".to_string(),
            ));
        }
        Ok(())
    }

    fn watchdog_state(&self, now: Instant) -> WatchdogState {
        match &self.watchdog {
            Some(pending) => {
                let rem = pending.deadline.saturating_duration_since(now);
                let remaining_secs = if rem.subsec_nanos() > 0 {
                    rem.as_secs() + 1
                } else {
                    rem.as_secs()
                };
                WatchdogState {
                    active: true,
                    remaining_secs,
                }
            }
            None => WatchdogState {
                active: false,
                remaining_secs: 0,
            },
        }
    }

    /// Applies `profile` transiently without modifying `config.toml`, optionally arming the confirmation watchdog.
    pub fn apply_profile(
        &mut self,
        profile: Profile,
        allow_lock: bool,
        with_watchdog: bool,
        now: Instant,
    ) -> Result<ApplyReport, LinvoltError> {
        self.ensure_not_safe_mode()?;

        // If a watchdog is already armed, keep its earlier snapshot so repeated tweaks still revert to the last confirmed state.
        let (prev_profile, prev_allow_lock, prev_dirty) = match &self.watchdog {
            Some(existing) => (
                existing.prev_profile.clone(),
                existing.prev_allow_lock,
                existing.prev_dirty,
            ),
            None => (
                self.current_profile.clone(),
                self.current_allow_lock,
                self.dirty,
            ),
        };

        let resolved = profile.resolve_with_baseline(&self.baseline);
        let report = apply_resolved_profile(self.backend.as_ref(), &resolved, allow_lock)?;

        self.current_profile = profile;
        self.current_resolved = resolved;
        self.current_allow_lock = allow_lock;
        self.dirty = true;

        if with_watchdog && self.config.confirm_timeout_secs > 0 {
            self.watchdog = Some(WatchdogPending {
                deadline: now + Duration::from_secs(self.config.confirm_timeout_secs),
                prev_profile,
                prev_allow_lock,
                prev_dirty,
            });
        } else {
            self.watchdog = None;
        }

        Ok(report)
    }

    /// Confirms the pending transient apply and cancels the rollback watchdog without saving to disk.
    pub fn confirm_pending(&mut self) -> Result<(), LinvoltError> {
        self.watchdog = None;
        Ok(())
    }

    /// Checks whether an armed watchdog has expired at `now`, reverting to the pre-watchdog profile if so.
    pub fn tick_watchdog(&mut self, now: Instant) -> Result<bool, LinvoltError> {
        let expired = self
            .watchdog
            .as_ref()
            .is_some_and(|pending| now >= pending.deadline);
        if !expired {
            return Ok(false);
        }

        let pending = self.watchdog.take().expect("watchdog verified present");
        let resolved = pending.prev_profile.resolve_with_baseline(&self.baseline);
        let _ = apply_resolved_profile(self.backend.as_ref(), &resolved, pending.prev_allow_lock)?;

        self.current_profile = pending.prev_profile;
        self.current_resolved = resolved;
        self.current_allow_lock = pending.prev_allow_lock;
        self.dirty = pending.prev_dirty;

        Ok(true)
    }

    /// Clears the boot crash-guard marker once `elapsed_uptime_secs >= 30`, unless in Safe Mode.
    pub fn tick_boot_guard_clear(
        &mut self,
        elapsed_uptime_secs: u64,
    ) -> Result<bool, LinvoltError> {
        if self.safe_mode
            || self.boot_guard_cleared
            || elapsed_uptime_secs < BOOT_GUARD_MIN_UPTIME_SECS
        {
            return Ok(false);
        }

        clear_pending_apply(&self.paths)?;
        self.boot_guard_cleared = true;
        Ok(true)
    }

    /// Persists the currently active (possibly edited) profile atomically to `config.toml` and confirms any pending watchdog.
    pub fn save_active_profile(&mut self) -> Result<(), LinvoltError> {
        self.ensure_not_safe_mode()?;

        let mut next_config = self.config.clone();
        next_config
            .profiles
            .insert(self.active_profile.clone(), self.current_profile.clone());
        save_config_atomic(&self.paths, &next_config)?;

        self.config = next_config;
        self.watchdog = None;
        self.dirty = false;
        Ok(())
    }

    /// Cancels any pending watchdog, discards transient edits, and re-applies the saved active profile.
    pub fn revert(&mut self) -> Result<ApplyReport, LinvoltError> {
        self.ensure_not_safe_mode()?;

        let saved = self
            .config
            .profiles
            .get(&self.active_profile)
            .cloned()
            .ok_or_else(|| {
                LinvoltError::InvalidConfig(format!(
                    "active profile '{}' not found in config",
                    self.active_profile
                ))
            })?;

        let resolved = saved.resolve_with_baseline(&self.baseline);
        let report = apply_resolved_profile(self.backend.as_ref(), &resolved, false)?;

        self.watchdog = None;
        self.current_profile = saved;
        self.current_resolved = resolved;
        self.current_allow_lock = false;
        self.dirty = false;

        Ok(report)
    }

    /// Switches to named profile `name`, resolves it against baseline, and applies it to hardware.
    pub fn set_profile(
        &mut self,
        name: &str,
        allow_lock: bool,
    ) -> Result<ApplyReport, LinvoltError> {
        self.ensure_not_safe_mode()?;

        let profile = self
            .config
            .profiles
            .get(name)
            .cloned()
            .ok_or_else(|| LinvoltError::InvalidConfig(format!("unknown profile '{name}'")))?;

        let resolved = profile.resolve_with_baseline(&self.baseline);
        let report = apply_resolved_profile(self.backend.as_ref(), &resolved, allow_lock)?;

        self.watchdog = None;
        self.active_profile = name.to_string();
        self.current_profile = profile;
        self.current_resolved = resolved;
        self.current_allow_lock = allow_lock;
        self.dirty = false;

        Ok(report)
    }

    /// Re-applies the currently active resolved profile (for example after resume from sleep).
    pub fn reapply_active(&mut self) -> Result<ApplyReport, LinvoltError> {
        self.ensure_not_safe_mode()?;
        apply_resolved_profile(
            self.backend.as_ref(),
            &self.current_resolved,
            self.current_allow_lock,
        )
    }

    /// Clears latched MSR limit-reason log bits when not in Safe Mode.
    pub fn clear_limit_reasons(&mut self) -> Result<(), LinvoltError> {
        self.ensure_not_safe_mode()?;
        clear_latched_limit_reasons(self.backend.as_ref())
    }

    /// Clears Safe Mode and removes the stale `pending_apply` marker without writing to hardware.
    pub fn clear_safe_mode(&mut self) -> Result<(), LinvoltError> {
        clear_pending_apply(&self.paths)?;
        self.safe_mode = false;
        self.boot_guard_cleared = true;
        Ok(())
    }

    /// Reads live hardware telemetry and serializes [`DaemonStatus`] as JSON.
    pub fn status_json(&mut self) -> Result<String, LinvoltError> {
        let hardware = read_hardware_status(self.backend.as_ref(), &mut self.power_meter)?;
        let status = DaemonStatus {
            safe_mode: self.safe_mode,
            active_profile: self.active_profile.clone(),
            dirty: self.dirty,
            watchdog: self.watchdog_state(Instant::now()),
            hardware,
        };
        serde_json::to_string(&status)
            .map_err(|e| LinvoltError::Parse(format!("failed to serialize daemon status: {e}")))
    }
}

fn read_hardware_status(
    backend: &dyn HardwareBackend,
    power_meter: &mut PowerMeter,
) -> Result<HardwareStatus, LinvoltError> {
    let mut notes = Vec::new();

    let mut fivr_readings = Vec::with_capacity(VoltagePlane::ALL.len());
    let mut fivr_available = true;
    for plane in VoltagePlane::ALL {
        match read_plane(backend, plane) {
            Ok(reading) => fivr_readings.push(reading),
            Err(LinvoltError::ReadOnlyMode) => {
                notes.push(
                    "FIVR readback skipped in read-only/dry-run mode (OC mailbox 0x150 requires live read-command write)"
                        .to_string(),
                );
                fivr_available = false;
                break;
            }
            Err(LinvoltError::MsrUnavailable(access)) => {
                notes.push(format!("FIVR offsets unavailable: MSR access {access}"));
                fivr_available = false;
                break;
            }
            Err(err) => return Err(err),
        }
    }

    let tpl = match read_tpl(backend) {
        Ok(state) => Some(state),
        Err(LinvoltError::MsrUnavailable(access)) => {
            notes.push(format!("TPL limits unavailable: MSR access {access}"));
            None
        }
        Err(err) => return Err(err),
    };

    let thermal = match read_thermal(backend) {
        Ok(state) => Some(state),
        Err(LinvoltError::MsrUnavailable(access)) => {
            notes.push(format!("Thermal state unavailable: MSR access {access}"));
            None
        }
        Err(err) => return Err(err),
    };

    let hwp = match read_hwp(backend) {
        Ok(state) => Some(state),
        Err(LinvoltError::Io { .. } | LinvoltError::Parse(_)) => {
            notes.push("HWP cpufreq state unavailable".to_string());
            None
        }
        Err(err) => return Err(err),
    };

    let telemetry = TelemetrySnapshot::capture(backend, power_meter);

    Ok(HardwareStatus {
        access_mode: backend.access_mode(),
        msr_access: backend.msr_access(),
        fivr: fivr_available.then_some(fivr_readings),
        tpl,
        thermal,
        hwp,
        telemetry,
        notes,
    })
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    use linvolt_core::backend::mock::MockBackend;
    use linvolt_core::telemetry::MSR_CORE_PERF_LIMIT_REASONS;
    use linvolt_core::tpl::{read_tpl, PowerLimit, TplConfig};

    use crate::state::{
        check_stale_pending_apply, load_or_init_config, save_config_atomic,
        write_pending_apply_synced,
    };

    use super::*;

    static NEXT_ID: AtomicU64 = AtomicU64::new(0);

    struct TempDirGuard {
        path: PathBuf,
    }

    impl TempDirGuard {
        fn new(label: &str) -> Self {
            let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "linvoltd-ctrl-test-{label}-{}-{id}",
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

    #[test]
    fn stale_pending_apply_enters_safe_mode_and_blocks_all_writes_until_cleared() {
        let dir = TempDirGuard::new("safe-mode");
        let paths = DaemonPaths::in_temp_dir(dir.path());
        write_pending_apply_synced(&paths, "Performance").unwrap();

        let mock = Arc::new(MockBackend::new_i5_13450hx(AccessMode::ReadWrite));
        let mut ctrl =
            DaemonController::bootstrap(Arc::clone(&mock), paths.clone(), false).unwrap();

        assert!(ctrl.is_safe_mode());
        // Crash guard marker must NOT be cleared automatically.
        assert!(check_stale_pending_apply(&paths).unwrap().is_some());
        // Hardware must remain untouched at mock BIOS defaults (0 mV, 55 W PL1).
        assert_eq!(
            read_plane(mock.as_ref(), VoltagePlane::Core)
                .unwrap()
                .offset_mv,
            0.0
        );
        assert!((read_tpl(mock.as_ref()).unwrap().pl1.watts - 55.0).abs() < 0.1);

        // Boot guard tick must NOT clear pending_apply while in Safe Mode.
        assert!(!ctrl.tick_boot_guard_clear(60).unwrap());
        assert!(check_stale_pending_apply(&paths).unwrap().is_some());

        // All mutating methods must return HardwareLocked while in Safe Mode.
        let edit = Profile::default();
        assert!(matches!(
            ctrl.apply_profile(edit, false, false, Instant::now()),
            Err(LinvoltError::HardwareLocked(_))
        ));
        assert!(matches!(
            ctrl.set_profile("Performance", false),
            Err(LinvoltError::HardwareLocked(_))
        ));
        assert!(matches!(
            ctrl.revert(),
            Err(LinvoltError::HardwareLocked(_))
        ));
        assert!(matches!(
            ctrl.reapply_active(),
            Err(LinvoltError::HardwareLocked(_))
        ));
        assert!(matches!(
            ctrl.clear_limit_reasons(),
            Err(LinvoltError::HardwareLocked(_))
        ));
        assert!(matches!(
            ctrl.save_active_profile(),
            Err(LinvoltError::HardwareLocked(_))
        ));

        // Status JSON succeeds in Safe Mode.
        let status: DaemonStatus = serde_json::from_str(&ctrl.status_json().unwrap()).unwrap();
        assert!(status.safe_mode);

        // Clearing Safe Mode removes the stale marker and unlocks operations, still leaving hardware at BIOS defaults.
        ctrl.clear_safe_mode().unwrap();
        assert!(!ctrl.is_safe_mode());
        assert_eq!(check_stale_pending_apply(&paths).unwrap(), None);
        assert_eq!(
            read_plane(mock.as_ref(), VoltagePlane::Core)
                .unwrap()
                .offset_mv,
            0.0
        );

        // Now set_profile works normally.
        ctrl.set_profile("Performance", false).unwrap();
        assert_eq!(ctrl.active_profile_name(), "Performance");
        assert!(
            (read_plane(mock.as_ref(), VoltagePlane::Core)
                .unwrap()
                .offset_mv
                - (-50.0))
                .abs()
                < 1.0
        );
    }

    #[test]
    fn transient_apply_with_watchdog_reverts_on_timeout_and_never_touches_config_toml() {
        let dir = TempDirGuard::new("watchdog-revert");
        let paths = DaemonPaths::in_temp_dir(dir.path());
        let mock = Arc::new(MockBackend::new_i5_13450hx(AccessMode::ReadWrite));

        let mut ctrl =
            DaemonController::bootstrap(Arc::clone(&mock), paths.clone(), false).unwrap();
        assert!(!ctrl.is_safe_mode());
        assert_eq!(ctrl.active_profile_name(), "Balanced");

        let original_toml = std::fs::read_to_string(&paths.config_path).unwrap();

        let mut edited = ctrl.config().profiles["Balanced"].clone();
        edited.fivr.insert(VoltagePlane::Core, -75.0);
        let t0 = Instant::now();
        ctrl.apply_profile(edited, false, true, t0).unwrap();

        assert!(ctrl.is_watchdog_active());
        assert!(
            (read_plane(mock.as_ref(), VoltagePlane::Core)
                .unwrap()
                .offset_mv
                - (-75.0))
                .abs()
                < 1.0
        );
        let status_mid: DaemonStatus = serde_json::from_str(&ctrl.status_json().unwrap()).unwrap();
        assert!(status_mid.dirty);
        assert!(status_mid.watchdog.active);
        assert_eq!(
            std::fs::read_to_string(&paths.config_path).unwrap(),
            original_toml
        );

        // Before 15s timeout -> no revert.
        assert!(!ctrl.tick_watchdog(t0 + Duration::from_secs(10)).unwrap());
        assert!(ctrl.is_watchdog_active());
        assert!(
            (read_plane(mock.as_ref(), VoltagePlane::Core)
                .unwrap()
                .offset_mv
                - (-75.0))
                .abs()
                < 1.0
        );

        // At/after 15s timeout -> reverts to Balanced (0.0 mV), clears dirty, never touches config.toml.
        assert!(ctrl.tick_watchdog(t0 + Duration::from_secs(15)).unwrap());
        assert!(!ctrl.is_watchdog_active());
        assert!(
            (read_plane(mock.as_ref(), VoltagePlane::Core)
                .unwrap()
                .offset_mv
                - 0.0)
                .abs()
                < 0.5
        );
        let status_after: DaemonStatus =
            serde_json::from_str(&ctrl.status_json().unwrap()).unwrap();
        assert!(!status_after.dirty);
        assert!(!status_after.watchdog.active);
        assert_eq!(
            std::fs::read_to_string(&paths.config_path).unwrap(),
            original_toml
        );
    }

    #[test]
    fn confirm_pending_cancels_revert_and_save_persists_atomically() {
        let dir = TempDirGuard::new("confirm-save");
        let paths = DaemonPaths::in_temp_dir(dir.path());
        let mock = Arc::new(MockBackend::new_i5_13450hx(AccessMode::ReadWrite));

        let mut ctrl =
            DaemonController::bootstrap(Arc::clone(&mock), paths.clone(), false).unwrap();
        let original_toml = std::fs::read_to_string(&paths.config_path).unwrap();

        let mut edited = ctrl.config().profiles["Balanced"].clone();
        edited.fivr.insert(VoltagePlane::Core, -65.0);
        let t0 = Instant::now();
        ctrl.apply_profile(edited, false, true, t0).unwrap();
        assert!(ctrl.is_watchdog_active());

        ctrl.confirm_pending().unwrap();
        assert!(!ctrl.is_watchdog_active());

        // Past timeout -> does NOT revert.
        assert!(!ctrl.tick_watchdog(t0 + Duration::from_secs(30)).unwrap());
        assert!(
            (read_plane(mock.as_ref(), VoltagePlane::Core)
                .unwrap()
                .offset_mv
                - (-65.0))
                .abs()
                < 1.0
        );

        // config.toml is still untouched until save_active_profile().
        let status_confirmed: DaemonStatus =
            serde_json::from_str(&ctrl.status_json().unwrap()).unwrap();
        assert!(status_confirmed.dirty);
        assert_eq!(
            std::fs::read_to_string(&paths.config_path).unwrap(),
            original_toml
        );

        // Save persists atomically and clears dirty.
        ctrl.save_active_profile().unwrap();
        let status_saved: DaemonStatus =
            serde_json::from_str(&ctrl.status_json().unwrap()).unwrap();
        assert!(!status_saved.dirty);

        let reloaded = load_or_init_config(&paths).unwrap();
        assert_eq!(
            reloaded.profiles["Balanced"].fivr[&VoltagePlane::Core],
            -65.0
        );
    }

    #[test]
    fn revert_discards_transient_edits_and_restores_saved_profile() {
        let dir = TempDirGuard::new("revert");
        let paths = DaemonPaths::in_temp_dir(dir.path());
        let mock = Arc::new(MockBackend::new_i5_13450hx(AccessMode::ReadWrite));

        let mut ctrl =
            DaemonController::bootstrap(Arc::clone(&mock), paths.clone(), false).unwrap();

        let mut edited = ctrl.config().profiles["Balanced"].clone();
        edited.fivr.insert(VoltagePlane::Core, -80.0);
        edited.tpl = Some(TplConfig {
            pl1: Some(PowerLimit {
                watts: 40.0,
                tau_secs: 28.0,
                enabled: true,
                clamped: true,
            }),
            pl2: None,
            sync_mmio: true,
            allow_lock: false,
        });
        ctrl.apply_profile(edited, false, true, Instant::now())
            .unwrap();
        assert!(ctrl.is_watchdog_active());
        assert!(
            (read_plane(mock.as_ref(), VoltagePlane::Core)
                .unwrap()
                .offset_mv
                - (-80.0))
                .abs()
                < 1.0
        );
        assert!((read_tpl(mock.as_ref()).unwrap().pl1.watts - 40.0).abs() < 0.5);

        ctrl.revert().unwrap();
        assert!(!ctrl.is_watchdog_active());
        let status: DaemonStatus = serde_json::from_str(&ctrl.status_json().unwrap()).unwrap();
        assert!(!status.dirty);
        assert!(
            (read_plane(mock.as_ref(), VoltagePlane::Core)
                .unwrap()
                .offset_mv
                - 0.0)
                .abs()
                < 0.5
        );
        assert!((read_tpl(mock.as_ref()).unwrap().pl1.watts - 55.0).abs() < 0.5);
    }

    #[test]
    fn bootstrap_selects_battery_profile_and_boot_guard_clears_after_30s() {
        let dir = TempDirGuard::new("battery-boot-guard");
        let paths = DaemonPaths::in_temp_dir(dir.path());
        let mut cfg = Config::default_builtin();
        cfg.enforce_interval_secs = 7;
        save_config_atomic(&paths, &cfg).unwrap();

        let mock = Arc::new(MockBackend::new_i5_13450hx(AccessMode::ReadWrite));
        let mut ctrl = DaemonController::bootstrap(Arc::clone(&mock), paths.clone(), true).unwrap();

        assert!(!ctrl.is_safe_mode());
        assert_eq!(ctrl.active_profile_name(), "Battery");
        assert_eq!(ctrl.enforce_interval_secs(), 7);
        assert!((read_tpl(mock.as_ref()).unwrap().pl1.watts - 25.0).abs() < 0.5);
        assert!(check_stale_pending_apply(&paths).unwrap().is_some());

        assert!(!ctrl.tick_boot_guard_clear(29).unwrap());
        assert!(check_stale_pending_apply(&paths).unwrap().is_some());

        assert!(ctrl.tick_boot_guard_clear(30).unwrap());
        assert_eq!(check_stale_pending_apply(&paths).unwrap(), None);
        // Subsequent ticks are no-ops.
        assert!(!ctrl.tick_boot_guard_clear(45).unwrap());
    }

    #[test]
    fn reapply_active_and_clear_limit_reasons_work_normally() {
        let dir = TempDirGuard::new("reapply-limits");
        let paths = DaemonPaths::in_temp_dir(dir.path());
        let mock = Arc::new(MockBackend::new_i5_13450hx(AccessMode::ReadWrite));

        let mut ctrl = DaemonController::bootstrap(Arc::clone(&mock), paths, false).unwrap();
        ctrl.set_profile("Performance", false).unwrap();

        // Simulate sleep/resume resetting hardware FIVR to 0 and setting latched limit reasons.
        linvolt_core::fivr::apply_plane(mock.as_ref(), VoltagePlane::Core, 0.0).unwrap();
        mock.set_msr(MSR_CORE_PERF_LIMIT_REASONS, (1u64 << 26) | (1u64 << 10));

        ctrl.reapply_active().unwrap();
        assert!(
            (read_plane(mock.as_ref(), VoltagePlane::Core)
                .unwrap()
                .offset_mv
                - (-50.0))
                .abs()
                < 1.0
        );

        ctrl.clear_limit_reasons().unwrap();
        assert_eq!(
            mock.read_msr(0, MSR_CORE_PERF_LIMIT_REASONS).unwrap(),
            1u64 << 10
        );
    }

    #[test]
    fn zero_confirm_timeout_disables_watchdog_even_when_requested() {
        let dir = TempDirGuard::new("zero-timeout");
        let paths = DaemonPaths::in_temp_dir(dir.path());
        let mut cfg = Config::default_builtin();
        cfg.confirm_timeout_secs = 0;
        save_config_atomic(&paths, &cfg).unwrap();

        let mock = Arc::new(MockBackend::new_i5_13450hx(AccessMode::ReadWrite));
        let mut ctrl = DaemonController::bootstrap(Arc::clone(&mock), paths, false).unwrap();

        let mut edited = ctrl.config().profiles["Balanced"].clone();
        edited.fivr.insert(VoltagePlane::Core, -30.0);
        let t0 = Instant::now();
        ctrl.apply_profile(edited, false, true, t0).unwrap();

        assert!(!ctrl.is_watchdog_active());
        assert!(!ctrl.tick_watchdog(t0 + Duration::from_secs(60)).unwrap());
        assert!(ctrl.is_dirty());
        assert!(
            (read_plane(mock.as_ref(), VoltagePlane::Core)
                .unwrap()
                .offset_mv
                - (-30.0))
                .abs()
                < 1.0
        );
    }
}
