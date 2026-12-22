//! D-Bus service interface (`org.linvolt.Daemon1`) for `linvoltd`.

use std::sync::Arc;
use std::time::Instant;

use linvolt_core::backend::HardwareBackend;
use linvolt_core::config::Profile;
use linvolt_core::error::LinvoltError;
use tokio::sync::Mutex;
use zbus::message::Header;

use crate::controller::DaemonController;
use crate::polkit::{Authorizer, ACTION_APPLY, ACTION_CONFIGURE};

/// D-Bus service object exposed at `/org/linvolt/Daemon1` implementing `org.linvolt.Daemon1`.
pub struct DaemonService<B: HardwareBackend, A: Authorizer> {
    controller: Arc<Mutex<DaemonController<B>>>,
    authorizer: Arc<A>,
}

impl<B: HardwareBackend, A: Authorizer> DaemonService<B, A> {
    /// Creates a new D-Bus service wrapping `controller` and `authorizer`.
    pub fn new(controller: Arc<Mutex<DaemonController<B>>>, authorizer: Arc<A>) -> Self {
        Self {
            controller,
            authorizer,
        }
    }

    async fn authorize_sender(&self, hdr: &Header<'_>, action_id: &str) -> zbus::fdo::Result<()> {
        let sender = hdr.sender().map(|s| s.as_str());
        self.authorizer
            .authorize(sender, action_id)
            .await
            .map_err(map_auth_err)
    }
}

fn map_auth_err(err: LinvoltError) -> zbus::fdo::Error {
    zbus::fdo::Error::AccessDenied(err.to_string())
}

fn map_op_err(err: LinvoltError) -> zbus::fdo::Error {
    zbus::fdo::Error::Failed(err.to_string())
}

#[zbus::interface(name = "org.linvolt.Daemon1")]
impl<B: HardwareBackend + 'static, A: Authorizer + 'static> DaemonService<B, A> {
    async fn get_status_json(&self) -> zbus::fdo::Result<String> {
        let mut ctrl = self.controller.lock().await;
        ctrl.status_json().map_err(map_op_err)
    }

    async fn get_config_json(&self) -> zbus::fdo::Result<String> {
        let ctrl = self.controller.lock().await;
        ctrl.config_json().map_err(map_op_err)
    }

    async fn update_config_json(
        &self,
        #[zbus(header)] hdr: Header<'_>,
        config_json: &str,
    ) -> zbus::fdo::Result<()> {
        self.authorize_sender(&hdr, ACTION_CONFIGURE).await?;
        let new_config: linvolt_core::config::Config = serde_json::from_str(config_json)
            .map_err(|e| zbus::fdo::Error::Failed(format!("invalid config JSON: {e}")))?;
        let mut ctrl = self.controller.lock().await;
        ctrl.update_config(new_config).map_err(map_op_err)
    }

    async fn list_profiles(&self) -> zbus::fdo::Result<Vec<String>> {
        let ctrl = self.controller.lock().await;
        Ok(ctrl.config().profiles.keys().cloned().collect())
    }

    async fn get_active_profile(&self) -> zbus::fdo::Result<String> {
        let ctrl = self.controller.lock().await;
        Ok(ctrl.active_profile_name().to_string())
    }

    async fn get_safe_mode(&self) -> zbus::fdo::Result<bool> {
        let ctrl = self.controller.lock().await;
        Ok(ctrl.is_safe_mode())
    }

    async fn set_profile(
        &self,
        #[zbus(header)] hdr: Header<'_>,
        name: &str,
        allow_lock: bool,
    ) -> zbus::fdo::Result<String> {
        self.authorize_sender(&hdr, ACTION_APPLY).await?;
        let mut ctrl = self.controller.lock().await;
        let report = ctrl.set_profile(name, allow_lock).map_err(map_op_err)?;
        serde_json::to_string(&report)
            .map_err(|e| zbus::fdo::Error::Failed(format!("failed to serialize apply report: {e}")))
    }

    async fn apply_profile_json(
        &self,
        #[zbus(header)] hdr: Header<'_>,
        profile_json: &str,
        allow_lock: bool,
        with_watchdog: bool,
    ) -> zbus::fdo::Result<String> {
        self.authorize_sender(&hdr, ACTION_APPLY).await?;
        let profile: Profile = serde_json::from_str(profile_json)
            .map_err(|e| zbus::fdo::Error::Failed(format!("invalid profile JSON: {e}")))?;
        let mut ctrl = self.controller.lock().await;
        let report = ctrl
            .apply_profile(profile, allow_lock, with_watchdog, Instant::now())
            .map_err(map_op_err)?;
        serde_json::to_string(&report)
            .map_err(|e| zbus::fdo::Error::Failed(format!("failed to serialize apply report: {e}")))
    }

    async fn confirm_apply(&self, #[zbus(header)] hdr: Header<'_>) -> zbus::fdo::Result<()> {
        self.authorize_sender(&hdr, ACTION_APPLY).await?;
        let mut ctrl = self.controller.lock().await;
        ctrl.confirm_pending().map_err(map_op_err)
    }

    async fn save_active_profile(&self, #[zbus(header)] hdr: Header<'_>) -> zbus::fdo::Result<()> {
        self.authorize_sender(&hdr, ACTION_CONFIGURE).await?;
        let mut ctrl = self.controller.lock().await;
        ctrl.save_active_profile().map_err(map_op_err)
    }

    async fn revert(&self, #[zbus(header)] hdr: Header<'_>) -> zbus::fdo::Result<()> {
        self.authorize_sender(&hdr, ACTION_APPLY).await?;
        let mut ctrl = self.controller.lock().await;
        ctrl.revert().map(|_| ()).map_err(map_op_err)
    }

    async fn clear_safe_mode(&self, #[zbus(header)] hdr: Header<'_>) -> zbus::fdo::Result<()> {
        self.authorize_sender(&hdr, ACTION_CONFIGURE).await?;
        let mut ctrl = self.controller.lock().await;
        ctrl.clear_safe_mode().map_err(map_op_err)
    }

    async fn clear_limit_reasons(&self, #[zbus(header)] hdr: Header<'_>) -> zbus::fdo::Result<()> {
        self.authorize_sender(&hdr, ACTION_APPLY).await?;
        let mut ctrl = self.controller.lock().await;
        ctrl.clear_limit_reasons().map_err(map_op_err)
    }
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    use linvolt_core::backend::mock::MockBackend;
    use linvolt_core::backend::AccessMode;
    use linvolt_core::config::{ApplyReport, Profile};
    use linvolt_core::error::LinvoltError;
    use linvolt_core::fivr::{read_plane, VoltagePlane};
    use linvolt_core::tpl::read_tpl;
    use zbus::Message;

    use crate::controller::DaemonStatus;
    use crate::polkit::{MockAuthorizer, ACTION_APPLY, ACTION_CONFIGURE};
    use crate::state::{load_or_init_config, write_pending_apply_synced, DaemonPaths};

    use super::*;

    static NEXT_ID: AtomicU64 = AtomicU64::new(0);

    struct TempDirGuard {
        path: PathBuf,
    }

    impl TempDirGuard {
        fn new(label: &str) -> Self {
            let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "linvoltd-dbus-test-{label}-{}-{id}",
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

    fn fake_call_message(member: &str) -> Message {
        Message::method_call("/org/linvolt/Daemon1", member)
            .expect("valid path/member")
            .sender(":1.42")
            .expect("valid unique name")
            .build(&())
            .expect("build message")
    }

    #[tokio::test]
    async fn unauthorized_deny_all_blocks_mutating_methods_without_mutating_controller() {
        let dir = TempDirGuard::new("deny-all");
        let paths = DaemonPaths::in_temp_dir(dir.path());
        write_pending_apply_synced(&paths, "Balanced").unwrap();

        let mock = Arc::new(MockBackend::new_i5_13450hx(AccessMode::ReadWrite));
        let ctrl = Arc::new(Mutex::new(
            DaemonController::bootstrap(Arc::clone(&mock), paths, false).unwrap(),
        ));
        let auth = Arc::new(MockAuthorizer::deny_all());
        let service = DaemonService::new(Arc::clone(&ctrl), Arc::clone(&auth));

        // Read-only methods require no Polkit prompt and succeed even under deny_all.
        assert!(service.get_safe_mode().await.unwrap());
        assert_eq!(service.get_active_profile().await.unwrap(), "Balanced");
        assert_eq!(
            service.list_profiles().await.unwrap(),
            vec!["Balanced", "Battery", "Default", "Performance"]
        );
        let status: DaemonStatus =
            serde_json::from_str(&service.get_status_json().await.unwrap()).unwrap();
        assert!(status.safe_mode);
        assert!(auth.calls().is_empty());

        let m_set = fake_call_message("SetProfile");
        let err = service
            .set_profile(m_set.header(), "Performance", false)
            .await
            .unwrap_err();
        assert!(matches!(err, zbus::fdo::Error::AccessDenied(_)));

        let mut edited = Profile::default();
        edited.fivr.insert(VoltagePlane::Core, -50.0);
        let profile_json = serde_json::to_string(&edited).unwrap();
        let m_apply = fake_call_message("ApplyProfileJson");
        let err = service
            .apply_profile_json(m_apply.header(), &profile_json, false, true)
            .await
            .unwrap_err();
        assert!(matches!(err, zbus::fdo::Error::AccessDenied(_)));

        let m_clear_safe = fake_call_message("ClearSafeMode");
        let err = service
            .clear_safe_mode(m_clear_safe.header())
            .await
            .unwrap_err();
        assert!(matches!(err, zbus::fdo::Error::AccessDenied(_)));

        // Controller & hardware must remain completely untouched.
        let guard = ctrl.lock().await;
        assert!(guard.is_safe_mode());
        assert_eq!(guard.active_profile_name(), "Balanced");
        assert!(!guard.is_dirty());
        assert_eq!(
            read_plane(mock.as_ref(), VoltagePlane::Core)
                .unwrap()
                .offset_mv,
            0.0
        );
        assert_eq!(
            auth.calls(),
            vec![
                (Some(":1.42".to_string()), ACTION_APPLY.to_string()),
                (Some(":1.42".to_string()), ACTION_APPLY.to_string()),
                (Some(":1.42".to_string()), ACTION_CONFIGURE.to_string()),
            ]
        );
    }

    #[tokio::test]
    async fn authorized_allow_all_completes_full_lifecycle() {
        let dir = TempDirGuard::new("allow-all");
        let paths = DaemonPaths::in_temp_dir(dir.path());
        let mock = Arc::new(MockBackend::new_i5_13450hx(AccessMode::ReadWrite));
        let ctrl = Arc::new(Mutex::new(
            DaemonController::bootstrap(Arc::clone(&mock), paths.clone(), false).unwrap(),
        ));
        let auth = Arc::new(MockAuthorizer::allow_all());
        let service = DaemonService::new(Arc::clone(&ctrl), Arc::clone(&auth));

        assert!(!service.get_safe_mode().await.unwrap());
        assert_eq!(service.get_active_profile().await.unwrap(), "Balanced");

        let m_set = fake_call_message("SetProfile");
        let report_json = service
            .set_profile(m_set.header(), "Performance", false)
            .await
            .unwrap();
        let _report: ApplyReport = serde_json::from_str(&report_json).unwrap();
        assert_eq!(service.get_active_profile().await.unwrap(), "Performance");
        assert!(
            (read_plane(mock.as_ref(), VoltagePlane::Core)
                .unwrap()
                .offset_mv
                - (-50.0))
                .abs()
                < 1.0
        );

        let mut edited = {
            let guard = ctrl.lock().await;
            guard.config().profiles["Performance"].clone()
        };
        edited.fivr.insert(VoltagePlane::Core, -70.0);
        let edited_json = serde_json::to_string(&edited).unwrap();
        let m_apply = fake_call_message("ApplyProfileJson");
        let _apply_report: ApplyReport = serde_json::from_str(
            &service
                .apply_profile_json(m_apply.header(), &edited_json, false, true)
                .await
                .unwrap(),
        )
        .unwrap();
        assert!(
            (read_plane(mock.as_ref(), VoltagePlane::Core)
                .unwrap()
                .offset_mv
                - (-70.0))
                .abs()
                < 1.0
        );

        let m_confirm = fake_call_message("ConfirmApply");
        service.confirm_apply(m_confirm.header()).await.unwrap();
        let status: DaemonStatus =
            serde_json::from_str(&service.get_status_json().await.unwrap()).unwrap();
        assert!(status.dirty);
        assert!(!status.watchdog.active);

        let m_revert = fake_call_message("Revert");
        service.revert(m_revert.header()).await.unwrap();
        assert!(
            (read_plane(mock.as_ref(), VoltagePlane::Core)
                .unwrap()
                .offset_mv
                - (-50.0))
                .abs()
                < 1.0
        );

        let m_apply2 = fake_call_message("ApplyProfileJson");
        service
            .apply_profile_json(m_apply2.header(), &edited_json, false, false)
            .await
            .unwrap();
        let m_save = fake_call_message("SaveActiveProfile");
        service.save_active_profile(m_save.header()).await.unwrap();
        let reloaded = load_or_init_config(&paths).unwrap();
        assert_eq!(
            reloaded.profiles["Performance"].fivr[&VoltagePlane::Core],
            -70.0
        );

        let m_clear_reasons = fake_call_message("ClearLimitReasons");
        service
            .clear_limit_reasons(m_clear_reasons.header())
            .await
            .unwrap();

        // ClearSafeMode test from Safe Mode state
        {
            let dir_safe = TempDirGuard::new("clear-safe");
            let paths_safe = DaemonPaths::in_temp_dir(dir_safe.path());
            write_pending_apply_synced(&paths_safe, "Balanced").unwrap();
            let mock_safe = Arc::new(MockBackend::new_i5_13450hx(AccessMode::ReadWrite));
            let ctrl_safe = Arc::new(Mutex::new(
                DaemonController::bootstrap(Arc::clone(&mock_safe), paths_safe, false).unwrap(),
            ));
            let svc_safe = DaemonService::new(ctrl_safe, Arc::new(MockAuthorizer::allow_all()));
            assert!(svc_safe.get_safe_mode().await.unwrap());
            let m_clear = fake_call_message("ClearSafeMode");
            svc_safe.clear_safe_mode(m_clear.header()).await.unwrap();
            assert!(!svc_safe.get_safe_mode().await.unwrap());
            assert!((read_tpl(mock_safe.as_ref()).unwrap().pl1.watts - 55.0).abs() < 0.5);
        }
    }

    #[tokio::test]
    async fn authorizer_runs_without_holding_controller_mutex() {
        struct TryLockCheckingAuthorizer {
            controller: Arc<Mutex<DaemonController<MockBackend>>>,
        }

        impl Authorizer for TryLockCheckingAuthorizer {
            async fn authorize(
                &self,
                _sender: Option<&str>,
                _action_id: &str,
            ) -> Result<(), LinvoltError> {
                let _guard = self
                    .controller
                    .try_lock()
                    .expect("controller mutex must NOT be held across Authorizer::authorize await");
                Ok(())
            }
        }

        let dir = TempDirGuard::new("lock-order");
        let paths = DaemonPaths::in_temp_dir(dir.path());
        let mock = Arc::new(MockBackend::new_i5_13450hx(AccessMode::ReadWrite));
        let ctrl = Arc::new(Mutex::new(
            DaemonController::bootstrap(mock, paths, false).unwrap(),
        ));
        let auth = Arc::new(TryLockCheckingAuthorizer {
            controller: Arc::clone(&ctrl),
        });
        let service = DaemonService::new(ctrl, auth);
        let msg = fake_call_message("SetProfile");
        service
            .set_profile(msg.header(), "Performance", false)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn config_json_get_and_polkit_gated_update_work() {
        let dir = TempDirGuard::new("dbus-config-update");
        let paths = DaemonPaths::in_temp_dir(dir.path());
        let mock = Arc::new(MockBackend::new_i5_13450hx(AccessMode::ReadWrite));
        let ctrl = Arc::new(Mutex::new(
            DaemonController::bootstrap(mock, paths, false).unwrap(),
        ));

        let denied = DaemonService::new(Arc::clone(&ctrl), Arc::new(MockAuthorizer::deny_all()));
        let cfg_raw = denied.get_config_json().await.unwrap();
        let mut cfg: linvolt_core::config::Config = serde_json::from_str(&cfg_raw).unwrap();
        cfg.profiles
            .insert("Studio".to_string(), cfg.profiles["Balanced"].clone());
        let updated_json = serde_json::to_string(&cfg).unwrap();

        let m_upd = fake_call_message("UpdateConfigJson");
        assert!(denied
            .update_config_json(m_upd.header(), &updated_json)
            .await
            .is_err());

        let allowed = DaemonService::new(ctrl, Arc::new(MockAuthorizer::allow_all()));
        allowed
            .update_config_json(m_upd.header(), &updated_json)
            .await
            .unwrap();
        let after_raw = allowed.get_config_json().await.unwrap();
        let after: linvolt_core::config::Config = serde_json::from_str(&after_raw).unwrap();
        assert!(after.profiles.contains_key("Studio"));
    }
}
