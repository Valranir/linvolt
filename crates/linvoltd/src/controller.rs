//! State machine controller for `linvoltd`: Safe Mode, watchdog, transient apply, save, and revert.

use std::sync::Arc;
use std::time::{Duration, Instant};

use linvolt_core::apply_resolved_profile;
use linvolt_core::backend::{AccessMode, HardwareBackend, MsrAccess};
use linvolt_core::config::{ApplyReport, Config, HardwareBaseline, Profile, ResolvedProfile};
use linvolt_core::error::LinvoltError;
use linvolt_core::fivr::{read_plane, PlaneReading, VoltagePlane};
use linvolt_core::hwp::{apply_hwp, read_hwp, HwpState};
use linvolt_core::telemetry::{clear_latched_limit_reasons, PowerMeter, TelemetrySnapshot};
use linvolt_core::thermal::{read_thermal, ThermalState};
use linvolt_core::tpl::{read_tpl, TplState};
use serde::{Deserialize, Serialize};

use crate::state::{
    check_stale_pending_apply, clear_pending_apply, load_or_capture_baseline_for_daemon,
    load_or_init_config_with_persist, save_config_atomic, write_pending_apply_synced, DaemonPaths,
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
    profile_applied: bool,
    msr_degraded: bool,
    startup_report: Option<ApplyReport>,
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
        let mode = backend.access_mode();
        let persist = mode == AccessMode::ReadWrite;

        // Capture baseline first before any profile writes can alter hardware state.
        let baseline_load = load_or_capture_baseline_for_daemon(&paths, backend.as_ref(), persist)?;
        let baseline = baseline_load.baseline;
        let msr_degraded = baseline_load.msr_degraded;
        let config = load_or_init_config_with_persist(&paths, persist)?;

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
        let (safe_mode, profile_applied, startup_report) = if stale_marker.is_some() {
            // Leave hardware untouched and keep pending_apply on disk until explicit clear_safe_mode().
            (true, false, None)
        } else {
            match mode {
                AccessMode::ReadOnly => (false, false, None),
                AccessMode::DryRun => {
                    let report = apply_profile_inner(
                        backend.as_ref(),
                        &current_resolved,
                        false,
                        msr_degraded,
                    )?;
                    (false, true, Some(report))
                }
                AccessMode::ReadWrite => {
                    write_pending_apply_synced(&paths, &active_profile)?;
                    match apply_profile_inner(
                        backend.as_ref(),
                        &current_resolved,
                        false,
                        msr_degraded,
                    ) {
                        Ok(report) => (false, true, Some(report)),
                        Err(err) => {
                            let _ = clear_pending_apply(&paths);
                            return Err(err);
                        }
                    }
                }
            }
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
            profile_applied,
            msr_degraded,
            startup_report,
            watchdog: None,
            boot_guard_cleared: mode != AccessMode::ReadWrite,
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

    /// Returns `true` if a profile has been actively applied during this daemon lifecycle.
    pub fn is_profile_applied(&self) -> bool {
        self.profile_applied
    }

    /// Returns `true` if MSR access is unavailable and the daemon is running in sysfs-only degraded mode.
    pub fn is_msr_degraded(&self) -> bool {
        self.msr_degraded
    }

    /// Returns the startup [`ApplyReport`] if a profile was applied/planned at bootstrap.
    pub fn startup_report(&self) -> Option<&ApplyReport> {
        self.startup_report.as_ref()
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
        let report = apply_profile_inner(
            self.backend.as_ref(),
            &resolved,
            allow_lock,
            self.msr_degraded,
        )?;

        self.current_profile = profile;
        self.current_resolved = resolved;
        self.current_allow_lock = allow_lock;
        self.dirty = true;
        self.profile_applied = true;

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
        let _ = apply_profile_inner(
            self.backend.as_ref(),
            &resolved,
            pending.prev_allow_lock,
            self.msr_degraded,
        )?;

        self.current_profile = pending.prev_profile;
        self.current_resolved = resolved;
        self.current_allow_lock = pending.prev_allow_lock;
        self.dirty = pending.prev_dirty;
        self.profile_applied = true;

        Ok(true)
    }

    /// Clears the boot crash-guard marker once `elapsed_uptime_secs >= 30`, unless in Safe Mode.
    pub fn tick_boot_guard_clear(
        &mut self,
        elapsed_uptime_secs: u64,
    ) -> Result<bool, LinvoltError> {
        if self.safe_mode
            || self.boot_guard_cleared
            || self.backend.access_mode() != AccessMode::ReadWrite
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
        let report =
            apply_profile_inner(self.backend.as_ref(), &resolved, false, self.msr_degraded)?;

        self.watchdog = None;
        self.current_profile = saved;
        self.current_resolved = resolved;
        self.current_allow_lock = false;
        self.dirty = false;
        self.profile_applied = true;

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
        let report = apply_profile_inner(
            self.backend.as_ref(),
            &resolved,
            allow_lock,
            self.msr_degraded,
        )?;

        self.watchdog = None;
        self.active_profile = name.to_string();
        self.current_profile = profile;
        self.current_resolved = resolved;
        self.current_allow_lock = allow_lock;
        self.dirty = false;
        self.profile_applied = true;

        Ok(report)
    }

    /// Re-applies the currently active resolved profile (for example after resume from sleep).
    pub fn reapply_active(&mut self) -> Result<ApplyReport, LinvoltError> {
        self.ensure_not_safe_mode()?;
        if !self.profile_applied {
            return Ok(ApplyReport {
                fivr: Vec::new(),
                msr_plans: Vec::new(),
                sysfs_plans: Vec::new(),
            });
        }
        apply_profile_inner(
            self.backend.as_ref(),
            &self.current_resolved,
            self.current_allow_lock,
            self.msr_degraded,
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

    /// Serializes the active daemon [`Config`] to JSON for GUI/CLI clients.
    pub fn config_json(&self) -> Result<String, LinvoltError> {
        serde_json::to_string(&self.config)
            .map_err(|e| LinvoltError::Parse(format!("failed to serialize daemon config: {e}")))
    }

    /// Validates and persists a full daemon [`Config`] update (profile creation/deletion, AC/Battery auto-switch, intervals).
    pub fn update_config(&mut self, new_config: Config) -> Result<(), LinvoltError> {
        if self.backend.access_mode() == AccessMode::ReadOnly {
            return Err(LinvoltError::ReadOnlyMode);
        }
        new_config.validate()?;
        if !new_config.profiles.contains_key("Default") {
            return Err(LinvoltError::InvalidConfig(
                "cannot remove built-in 'Default' profile".to_string(),
            ));
        }
        if !new_config.profiles.contains_key(&self.active_profile) {
            return Err(LinvoltError::InvalidConfig(format!(
                "cannot remove active profile '{}'; switch profiles first",
                self.active_profile
            )));
        }

        if self.backend.access_mode() == AccessMode::ReadWrite {
            save_config_atomic(&self.paths, &new_config)?;
        }

        if !self.dirty {
            if let Some(updated_active) = new_config.profiles.get(&self.active_profile).cloned() {
                self.current_resolved = updated_active.resolve_with_baseline(&self.baseline);
                self.current_profile = updated_active;
            }
        }
        self.config = new_config;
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

fn apply_profile_inner(
    backend: &dyn HardwareBackend,
    resolved: &ResolvedProfile,
    allow_lock: bool,
    msr_degraded: bool,
) -> Result<ApplyReport, LinvoltError> {
    if !msr_degraded {
        return apply_resolved_profile(backend, resolved, allow_lock);
    }

    // Sysfs-only degraded mode: apply HWP and optional no_turbo without touching MSRs.
    apply_hwp(backend, &resolved.hwp)?;

    if let Some(turbo_disabled) = resolved.thermal.turbo_disabled {
        let should_write = if resolved.thermal_is_baseline {
            match backend.read_sysfs("devices/system/cpu/intel_pstate/no_turbo") {
                Ok(raw) => (raw.trim() == "1") != turbo_disabled,
                Err(_) => false,
            }
        } else {
            true
        };
        if should_write {
            let val = if turbo_disabled { "1" } else { "0" };
            match backend.write_sysfs("devices/system/cpu/intel_pstate/no_turbo", val) {
                Ok(_) => {}
                Err(LinvoltError::Io { source, .. })
                    if source.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => return Err(err),
            }
        }
    }

    let (msr_plans, sysfs_plans) = if backend.access_mode() == AccessMode::DryRun {
        backend.drain_dry_run_plans()
    } else {
        (Vec::new(), Vec::new())
    };

    Ok(ApplyReport {
        fivr: Vec::new(),
        msr_plans,
        sysfs_plans,
    })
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

    #[test]
    fn clear_safe_mode_does_not_arm_unapplied_profile_for_enforcer_or_resume() {
        use linvolt_core::backend::{MsrWritePlan, SysfsWritePlan};
        use linvolt_core::hwp::HwpConfig;
        use std::sync::Mutex;

        struct WriteTrackingBackend {
            inner: MockBackend,
            msr_writes: Mutex<Vec<(u32, u32, u64)>>,
            sysfs_writes: Mutex<Vec<(String, String)>>,
        }

        impl WriteTrackingBackend {
            fn new(inner: MockBackend) -> Self {
                Self {
                    inner,
                    msr_writes: Mutex::new(Vec::new()),
                    sysfs_writes: Mutex::new(Vec::new()),
                }
            }

            fn reset(&self) {
                self.msr_writes.lock().unwrap().clear();
                self.sysfs_writes.lock().unwrap().clear();
            }

            fn total_writes(&self) -> usize {
                self.msr_writes.lock().unwrap().len() + self.sysfs_writes.lock().unwrap().len()
            }
        }

        impl HardwareBackend for WriteTrackingBackend {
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

        let dir = TempDirGuard::new("clear-safe-no-arm");
        let paths = DaemonPaths::in_temp_dir(dir.path());
        let mut cfg = Config::default_builtin();
        cfg.ac_profile = "Performance".to_string();
        cfg.enforce_interval_secs = 5;
        save_config_atomic(&paths, &cfg).unwrap();
        write_pending_apply_synced(&paths, "Performance").unwrap();

        let backend = Arc::new(WriteTrackingBackend::new(MockBackend::new_i5_13450hx(
            AccessMode::ReadWrite,
        )));
        let mut ctrl = DaemonController::bootstrap(Arc::clone(&backend), paths, false).unwrap();
        assert!(ctrl.is_safe_mode());
        assert!(!ctrl.is_profile_applied());

        ctrl.clear_safe_mode().unwrap();
        assert!(!ctrl.is_safe_mode());
        assert!(!ctrl.is_profile_applied());
        backend.reset();

        // Simulate power drift/BIOS defaults — neither enforcer nor handle_resume may touch hardware!
        assert_eq!(
            crate::enforcer::reconcile_power_limits_once(&ctrl).unwrap(),
            crate::enforcer::EnforceOutcome::SkippedDisabled
        );
        assert!(!crate::events::handle_resume(&mut ctrl).unwrap());
        assert_eq!(backend.total_writes(), 0);
        assert_eq!(
            read_plane(backend.as_ref(), VoltagePlane::Core)
                .unwrap()
                .offset_mv,
            0.0
        );
        assert!((read_tpl(backend.as_ref()).unwrap().pl1.watts - 55.0).abs() < 0.1);

        // Once the user explicitly activates a profile (even a HWP-only edit, or set_profile), it becomes armed.
        let mut hwp_only = ctrl.config().profiles["Balanced"].clone();
        hwp_only.hwp = Some(HwpConfig {
            epp: Some("balance_performance".to_string()),
            p_core_freq: None,
            e_core_freq: None,
            global_freq: None,
        });
        ctrl.set_profile("Performance", false).unwrap();
        assert!(ctrl.is_profile_applied());
        assert!(crate::events::handle_resume(&mut ctrl).unwrap());
        assert_eq!(
            crate::enforcer::reconcile_power_limits_once(&ctrl).unwrap(),
            crate::enforcer::EnforceOutcome::InSync
        );
    }

    #[test]
    fn read_only_and_dry_run_bootstrap_never_strand_pending_apply_and_skip_enforcer() {
        // 1. ReadOnly: succeeds with empty temp dir, creates no files on disk, profile_applied = false.
        {
            let dir = TempDirGuard::new("bootstrap-ro");
            let paths = DaemonPaths::in_temp_dir(dir.path());
            let mock = Arc::new(MockBackend::new_i5_13450hx(AccessMode::ReadOnly));

            let mut ctrl =
                DaemonController::bootstrap(Arc::clone(&mock), paths.clone(), false).unwrap();
            assert!(!ctrl.is_safe_mode());
            assert!(!ctrl.is_profile_applied());
            assert!(!paths.config_path.exists());
            assert!(!paths.baseline_path.exists());
            assert!(!paths.pending_apply_path.exists());
            assert_eq!(
                crate::enforcer::reconcile_power_limits_once(&ctrl).unwrap(),
                crate::enforcer::EnforceOutcome::SkippedDisabled
            );
            assert!(!crate::events::handle_resume(&mut ctrl).unwrap());
        }

        // 2. DryRun: succeeds without pending_apply, captures startup MsrWritePlans, enforcer skips (zero leaked plans).
        {
            let dir = TempDirGuard::new("bootstrap-dry");
            let paths = DaemonPaths::in_temp_dir(dir.path());
            let mut cfg = Config::default_builtin();
            cfg.ac_profile = "Performance".to_string();
            save_config_atomic(&paths, &cfg).unwrap();

            let mock = Arc::new(MockBackend::new_i5_13450hx(AccessMode::DryRun));
            let ctrl =
                DaemonController::bootstrap(Arc::clone(&mock), paths.clone(), false).unwrap();
            assert!(!ctrl.is_safe_mode());
            assert!(!paths.pending_apply_path.exists());
            let report = ctrl
                .startup_report()
                .expect("dry-run bootstrap should retain startup ApplyReport");
            assert!(!report.msr_plans.is_empty());
            assert!(report.msr_plans.iter().any(|p| p.register == 0x150));
            assert!(report.msr_plans.iter().any(|p| p.register == 0x610));

            // Drain any leftover plans, then call enforcer -> must skip and leave queue empty.
            let _ = mock.drain_dry_run_plans();
            assert_eq!(
                crate::enforcer::reconcile_power_limits_once(&ctrl).unwrap(),
                crate::enforcer::EnforceOutcome::SkippedDisabled
            );
            let (msr_after, sysfs_after) = mock.drain_dry_run_plans();
            assert!(msr_after.is_empty());
            assert!(sysfs_after.is_empty());
        }

        // 3. ReadWrite prevalidation failure cleans up pending_apply before returning Err.
        {
            let dir = TempDirGuard::new("bootstrap-preval-err");
            let paths = DaemonPaths::in_temp_dir(dir.path());
            let mut cfg = Config::default_builtin();
            cfg.profiles
                .get_mut("Balanced")
                .unwrap()
                .hwp
                .as_mut()
                .unwrap()
                .epp = Some("nonexistent_epp_mode".to_string());
            save_config_atomic(&paths, &cfg).unwrap();

            let mock = Arc::new(MockBackend::new_i5_13450hx(AccessMode::ReadWrite));
            let err = match DaemonController::bootstrap(Arc::clone(&mock), paths.clone(), false) {
                Ok(_) => panic!("invalid EPP should fail prevalidation"),
                Err(err) => err,
            };
            assert!(matches!(err, LinvoltError::InvalidConfig(_)));
            assert!(
                !paths.pending_apply_path.exists(),
                "pending_apply must be cleared on clean prevalidation Err"
            );
        }
    }

    #[test]
    fn msr_unavailable_degraded_mode_boots_cleanly_and_populates_hwp_and_telemetry() {
        use linvolt_core::backend::{MsrWritePlan, SysfsWritePlan};

        struct MsrUnavailableBackend(MockBackend);

        impl HardwareBackend for MsrUnavailableBackend {
            fn access_mode(&self) -> AccessMode {
                self.0.access_mode()
            }
            fn msr_access(&self) -> MsrAccess {
                MsrAccess::MissingModule
            }
            fn read_msr(&self, _cpu: u32, _reg: u32) -> Result<u64, LinvoltError> {
                Err(LinvoltError::MsrUnavailable(MsrAccess::MissingModule))
            }
            fn write_msr(
                &self,
                _cpu: u32,
                _reg: u32,
                _val: u64,
                _desc: &str,
            ) -> Result<Option<MsrWritePlan>, LinvoltError> {
                Err(LinvoltError::MsrUnavailable(MsrAccess::MissingModule))
            }
            fn read_sysfs(&self, rel_path: &str) -> Result<String, LinvoltError> {
                self.0.read_sysfs(rel_path)
            }
            fn write_sysfs(
                &self,
                rel_path: &str,
                val: &str,
            ) -> Result<Option<SysfsWritePlan>, LinvoltError> {
                self.0.write_sysfs(rel_path, val)
            }
            fn list_dir(&self, rel_path: &str) -> Result<Vec<String>, LinvoltError> {
                self.0.list_dir(rel_path)
            }
            fn drain_dry_run_plans(&self) -> (Vec<MsrWritePlan>, Vec<SysfsWritePlan>) {
                self.0.drain_dry_run_plans()
            }
        }

        let dir = TempDirGuard::new("msr-degraded");
        let paths = DaemonPaths::in_temp_dir(dir.path());
        let backend = Arc::new(MsrUnavailableBackend(MockBackend::new_i5_13450hx(
            AccessMode::ReadWrite,
        )));

        let mut ctrl =
            DaemonController::bootstrap(Arc::clone(&backend), paths.clone(), false).unwrap();
        assert!(!ctrl.is_safe_mode());
        assert!(ctrl.is_msr_degraded());
        assert!(ctrl.is_profile_applied());
        assert!(
            !paths.baseline_path.exists(),
            "degraded mode must not persist a fake baseline.json"
        );

        // Switching to Performance (which has FIVR + TPL + HWP) succeeds via sysfs-only degraded mode.
        ctrl.set_profile("Performance", false).unwrap();
        assert_eq!(ctrl.active_profile_name(), "Performance");

        // Enforcer skips cleanly in degraded mode.
        assert_eq!(
            crate::enforcer::reconcile_power_limits_once(&ctrl).unwrap(),
            crate::enforcer::EnforceOutcome::SkippedDisabled
        );

        let status: DaemonStatus = serde_json::from_str(&ctrl.status_json().unwrap()).unwrap();
        assert_eq!(status.hardware.msr_access, MsrAccess::MissingModule);
        assert!(status.hardware.fivr.is_none());
        assert!(status.hardware.tpl.is_none());
        assert!(status.hardware.thermal.is_none());
        let hwp = status
            .hardware
            .hwp
            .expect("HWP must be populated in degraded mode");
        assert!(hwp.is_hybrid);
        assert_eq!(hwp.domains[0].epp.as_deref(), Some("performance"));
        assert!(!status.hardware.telemetry.core_temps_c.is_empty());
        assert!(!status.hardware.telemetry.core_freqs_mhz.is_empty());
    }

    #[test]
    fn bootstrap_enters_safe_mode_when_pending_apply_is_corrupted_or_empty() {
        let dir = TempDirGuard::new("corrupted-pending-bootstrap");
        let paths = DaemonPaths::in_temp_dir(dir.path());
        std::fs::create_dir_all(paths.pending_apply_path.parent().unwrap()).unwrap();
        std::fs::write(&paths.pending_apply_path, b"").unwrap();

        let mock = Arc::new(MockBackend::new_i5_13450hx(AccessMode::ReadWrite));
        let ctrl = DaemonController::bootstrap(Arc::clone(&mock), paths, false).unwrap();
        assert!(ctrl.is_safe_mode());
        assert!(!ctrl.is_profile_applied());
    }

    #[test]
    fn update_config_persists_new_profiles_and_protects_default_and_active() {
        let dir = TempDirGuard::new("update-config");
        let paths = DaemonPaths::in_temp_dir(dir.path());
        let mock = Arc::new(MockBackend::new_i5_13450hx(AccessMode::ReadWrite));
        let mut ctrl =
            DaemonController::bootstrap(Arc::clone(&mock), paths.clone(), false).unwrap();

        let mut cfg: Config = serde_json::from_str(&ctrl.config_json().unwrap()).unwrap();
        cfg.profiles
            .insert("Gaming".to_string(), cfg.profiles["Balanced"].clone());
        cfg.enforce_interval_secs = 10;
        ctrl.update_config(cfg.clone()).unwrap();

        let reloaded = crate::state::load_or_init_config(&paths).unwrap();
        assert!(reloaded.profiles.contains_key("Gaming"));
        assert_eq!(reloaded.enforce_interval_secs, 10);

        // Removing active profile ("Balanced") must fail
        let mut bad_active = cfg.clone();
        bad_active.ac_profile = "Gaming".to_string();
        bad_active.profiles.remove("Balanced");
        assert!(matches!(
            ctrl.update_config(bad_active),
            Err(LinvoltError::InvalidConfig(_))
        ));

        // Removing Default must fail
        let mut bad_default = cfg;
        bad_default.profiles.remove("Default");
        assert!(matches!(
            ctrl.update_config(bad_default),
            Err(LinvoltError::InvalidConfig(_))
        ));
    }
}
