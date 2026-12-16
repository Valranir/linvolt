//! UPower AC/battery and logind sleep/resume event automation for `linvoltd`.

use std::sync::Arc;

use futures_util::StreamExt;
use linvolt_core::backend::HardwareBackend;
use linvolt_core::error::LinvoltError;
use tokio::sync::Mutex;

use crate::controller::DaemonController;

#[zbus::proxy(
    interface = "org.freedesktop.UPower",
    default_service = "org.freedesktop.UPower",
    default_path = "/org/freedesktop/UPower"
)]
trait UPower {
    #[zbus(property)]
    fn on_battery(&self) -> zbus::Result<bool>;
}

#[zbus::proxy(
    interface = "org.freedesktop.login1.Manager",
    default_service = "org.freedesktop.login1",
    default_path = "/org/freedesktop/login1"
)]
trait Login1Manager {
    #[zbus(signal)]
    fn prepare_for_sleep(&self, start: bool) -> zbus::Result<()>;
}

/// Switches between configured `battery_profile` and `ac_profile` on power-source change (no-op in Safe Mode).
pub fn handle_power_source_change<B: HardwareBackend>(
    ctrl: &mut DaemonController<B>,
    on_battery: bool,
) -> Result<bool, LinvoltError> {
    if ctrl.is_safe_mode() {
        return Ok(false);
    }

    let target = if on_battery {
        ctrl.config().battery_profile.clone()
    } else {
        ctrl.config().ac_profile.clone()
    };

    if ctrl.active_profile_name() == target && !ctrl.is_dirty() {
        return Ok(false);
    }

    ctrl.set_profile(&target, false)?;
    Ok(true)
}

/// Re-applies the currently active profile after system resume from sleep (no-op in Safe Mode or before any profile is applied).
pub fn handle_resume<B: HardwareBackend>(
    ctrl: &mut DaemonController<B>,
) -> Result<bool, LinvoltError> {
    if ctrl.is_safe_mode() || !ctrl.is_profile_applied() {
        return Ok(false);
    }
    ctrl.reapply_active()?;
    Ok(true)
}

/// Queries UPower's initial `OnBattery` property, defaulting to `false` if unavailable.
pub async fn query_initial_on_battery(conn: &zbus::Connection) -> bool {
    match UPowerProxy::new(conn).await {
        Ok(proxy) => match proxy.on_battery().await {
            Ok(on_battery) => on_battery,
            Err(err) => {
                eprintln!(
                    "linvoltd: warning: failed to query UPower OnBattery ({err}); assuming AC"
                );
                false
            }
        },
        Err(err) => {
            eprintln!("linvoltd: warning: UPower proxy unavailable ({err}); assuming AC");
            false
        }
    }
}

/// Subscribes to `org.freedesktop.UPower` `OnBattery` property changes and updates the active profile.
pub async fn run_upower_listener<B: HardwareBackend + 'static>(
    conn: zbus::Connection,
    controller: Arc<Mutex<DaemonController<B>>>,
) {
    let proxy = match UPowerProxy::new(&conn).await {
        Ok(proxy) => proxy,
        Err(err) => {
            eprintln!("linvoltd: warning: UPower listener disabled ({err})");
            return;
        }
    };

    let mut stream = proxy.receive_on_battery_changed().await;
    while let Some(change) = stream.next().await {
        match change.get().await {
            Ok(on_battery) => {
                let mut ctrl = controller.lock().await;
                if let Err(err) = handle_power_source_change(&mut ctrl, on_battery) {
                    eprintln!("linvoltd: warning: power-source switch failed: {err}");
                }
            }
            Err(err) => {
                eprintln!("linvoltd: warning: failed reading UPower OnBattery change: {err}");
            }
        }
    }
}

/// Subscribes to `org.freedesktop.login1.Manager` `PrepareForSleep` and re-applies tuning on resume.
pub async fn run_logind_listener<B: HardwareBackend + 'static>(
    conn: zbus::Connection,
    controller: Arc<Mutex<DaemonController<B>>>,
) {
    let proxy = match Login1ManagerProxy::new(&conn).await {
        Ok(proxy) => proxy,
        Err(err) => {
            eprintln!("linvoltd: warning: logind listener disabled ({err})");
            return;
        }
    };

    let mut stream = match proxy.receive_prepare_for_sleep().await {
        Ok(stream) => stream,
        Err(err) => {
            eprintln!("linvoltd: warning: failed subscribing to PrepareForSleep ({err})");
            return;
        }
    };

    while let Some(signal) = stream.next().await {
        match signal.args() {
            Ok(args) if !args.start => {
                let mut ctrl = controller.lock().await;
                if let Err(err) = handle_resume(&mut ctrl) {
                    eprintln!("linvoltd: warning: resume re-apply failed: {err}");
                }
            }
            Ok(_) => {}
            Err(err) => {
                eprintln!("linvoltd: warning: failed decoding PrepareForSleep signal: {err}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    use linvolt_core::backend::mock::MockBackend;
    use linvolt_core::backend::AccessMode;
    use linvolt_core::fivr::{read_plane, VoltagePlane};
    use linvolt_core::tpl::{apply_tpl, read_tpl, PowerLimit, TplConfig};

    use crate::state::{write_pending_apply_synced, DaemonPaths};

    use super::*;

    static NEXT_ID: AtomicU64 = AtomicU64::new(0);

    struct TempDirGuard {
        path: PathBuf,
    }

    impl TempDirGuard {
        fn new(label: &str) -> Self {
            let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "linvoltd-events-test-{label}-{}-{id}",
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
    fn power_source_change_switches_between_battery_and_ac_profiles() {
        let dir = TempDirGuard::new("ac-battery");
        let paths = DaemonPaths::in_temp_dir(dir.path());
        let mock = Arc::new(MockBackend::new_i5_13450hx(AccessMode::ReadWrite));
        let mut ctrl = DaemonController::bootstrap(Arc::clone(&mock), paths, false).unwrap();

        assert_eq!(ctrl.active_profile_name(), "Balanced");

        assert!(handle_power_source_change(&mut ctrl, true).unwrap());
        assert_eq!(ctrl.active_profile_name(), "Battery");
        assert!((read_tpl(mock.as_ref()).unwrap().pl1.watts - 25.0).abs() < 0.5);

        // Duplicate notification while already on Battery and clean is a no-op.
        assert!(!handle_power_source_change(&mut ctrl, true).unwrap());

        assert!(handle_power_source_change(&mut ctrl, false).unwrap());
        assert_eq!(ctrl.active_profile_name(), "Balanced");
        assert!((read_tpl(mock.as_ref()).unwrap().pl1.watts - 55.0).abs() < 0.5);
    }

    #[test]
    fn resume_reapplies_active_profile_after_firmware_reset() {
        let dir = TempDirGuard::new("resume");
        let paths = DaemonPaths::in_temp_dir(dir.path());
        let mock = Arc::new(MockBackend::new_i5_13450hx(AccessMode::ReadWrite));
        let mut ctrl = DaemonController::bootstrap(Arc::clone(&mock), paths, false).unwrap();

        ctrl.set_profile("Performance", false).unwrap();
        assert!(
            (read_plane(mock.as_ref(), VoltagePlane::Core)
                .unwrap()
                .offset_mv
                - (-50.0))
                .abs()
                < 1.0
        );

        // Simulate firmware/BIOS resetting PL1 on S3/S0ix sleep-wake cycle.
        apply_tpl(
            mock.as_ref(),
            &TplConfig {
                pl1: Some(PowerLimit {
                    watts: 30.0,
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
        assert!((read_tpl(mock.as_ref()).unwrap().pl1.watts - 30.0).abs() < 0.5);

        assert!(handle_resume(&mut ctrl).unwrap());
        assert!((read_tpl(mock.as_ref()).unwrap().pl1.watts - 75.0).abs() < 0.5);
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
    fn power_source_change_and_resume_are_noops_in_safe_mode() {
        let dir = TempDirGuard::new("safe-mode-noop");
        let paths = DaemonPaths::in_temp_dir(dir.path());
        write_pending_apply_synced(&paths, "Performance").unwrap();

        let mock = Arc::new(MockBackend::new_i5_13450hx(AccessMode::ReadWrite));
        let mut ctrl = DaemonController::bootstrap(Arc::clone(&mock), paths, false).unwrap();
        assert!(ctrl.is_safe_mode());

        assert!(!handle_power_source_change(&mut ctrl, true).unwrap());
        assert!(!handle_resume(&mut ctrl).unwrap());
        assert_eq!(ctrl.active_profile_name(), "Balanced");
        assert!((read_tpl(mock.as_ref()).unwrap().pl1.watts - 55.0).abs() < 0.5);
    }
}
