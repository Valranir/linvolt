//! Filesystem state management for `linvoltd`: config, boot baseline, and crash guard.

use std::fs::OpenOptions;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use linvolt_core::backend::{HardwareBackend, MsrAccess};
use linvolt_core::config::{Config, HardwareBaseline};
use linvolt_core::error::LinvoltError;
use linvolt_core::hwp::read_hwp;
use linvolt_core::thermal::ThermalState;
use linvolt_core::tpl::{PowerLimit, TplState};
use serde::{Deserialize, Serialize};

static TMP_FILE_SEQ: AtomicU64 = AtomicU64::new(0);

/// Filesystem paths used by `linvoltd`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DaemonPaths {
    pub config_path: PathBuf,
    pub baseline_path: PathBuf,
    pub pending_apply_path: PathBuf,
}

impl DaemonPaths {
    /// Returns the production FHS paths under `/etc/linvolt`, `/run/linvolt`, and `/var/lib/linvolt`.
    pub fn system_defaults() -> Self {
        Self {
            config_path: PathBuf::from("/etc/linvolt/config.toml"),
            baseline_path: PathBuf::from("/run/linvolt/baseline.json"),
            pending_apply_path: PathBuf::from("/var/lib/linvolt/pending_apply"),
        }
    }

    /// Returns isolated daemon paths rooted under `root` for testing.
    pub fn in_temp_dir(root: &Path) -> Self {
        Self {
            config_path: root.join("etc/linvolt/config.toml"),
            baseline_path: root.join("run/linvolt/baseline.json"),
            pending_apply_path: root.join("var/lib/linvolt/pending_apply"),
        }
    }
}

/// Crash-guard marker written and fsynced before applying a profile at boot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingApplyMarker {
    pub profile: String,
    pub timestamp_unix: u64,
}

fn io_err(path: &Path, source: std::io::Error) -> LinvoltError {
    LinvoltError::Io {
        path: path.display().to_string(),
        source,
    }
}

fn sync_parent_dir(dir: &Path) -> Result<(), LinvoltError> {
    let sync_dir = if dir.as_os_str().is_empty() {
        Path::new(".")
    } else {
        dir
    };
    let dir_file = std::fs::File::open(sync_dir).map_err(|e| io_err(sync_dir, e))?;
    match dir_file.sync_all() {
        Ok(()) => Ok(()),
        // Some filesystems do not support fsync on directories (EINVAL).
        Err(e) if e.kind() == ErrorKind::InvalidInput => Ok(()),
        Err(e) => Err(io_err(sync_dir, e)),
    }
}

fn write_atomic_synced(target: &Path, bytes: &[u8]) -> Result<(), LinvoltError> {
    let parent = target.parent().ok_or_else(|| {
        LinvoltError::InvalidConfig(format!(
            "target path '{}' has no parent directory",
            target.display()
        ))
    })?;
    if !parent.as_os_str().is_empty() {
        std::fs::create_dir_all(parent).map_err(|e| io_err(parent, e))?;
    }

    let file_name = target.file_name().and_then(|n| n.to_str()).ok_or_else(|| {
        LinvoltError::InvalidConfig(format!("invalid target path '{}'", target.display()))
    })?;
    let seq = TMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = parent.join(format!("{file_name}.tmp.{}.{seq}", std::process::id()));

    let result = (|| -> Result<(), LinvoltError> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)
            .map_err(|e| io_err(&tmp_path, e))?;
        file.write_all(bytes).map_err(|e| io_err(&tmp_path, e))?;
        file.sync_all().map_err(|e| io_err(&tmp_path, e))?;
        drop(file);
        std::fs::rename(&tmp_path, target).map_err(|e| io_err(target, e))?;
        sync_parent_dir(parent)?;
        Ok(())
    })();

    if result.is_err() {
        let _ = std::fs::remove_file(&tmp_path);
    }
    result
}

/// Result of loading or capturing a boot-time [`HardwareBaseline`].
#[derive(Debug, Clone, PartialEq)]
pub struct BaselineLoad {
    pub baseline: HardwareBaseline,
    pub msr_degraded: bool,
}

/// Loads and validates `paths.config_path`, or initializes it with [`Config::default_builtin`].
pub fn load_or_init_config(paths: &DaemonPaths) -> Result<Config, LinvoltError> {
    load_or_init_config_with_persist(paths, true)
}

/// Loads and validates `paths.config_path`, initializing [`Config::default_builtin`] in memory or persisting if `persist` is `true`.
pub fn load_or_init_config_with_persist(
    paths: &DaemonPaths,
    persist: bool,
) -> Result<Config, LinvoltError> {
    match std::fs::read_to_string(&paths.config_path) {
        Ok(raw) => {
            let cfg: Config = toml::from_str(&raw).map_err(|e| {
                LinvoltError::Parse(format!(
                    "failed to parse config at {}: {e}",
                    paths.config_path.display()
                ))
            })?;
            cfg.validate()?;
            Ok(cfg)
        }
        Err(e) if e.kind() == ErrorKind::NotFound => {
            let cfg = Config::default_builtin();
            if persist {
                save_config_atomic(paths, &cfg)?;
            }
            Ok(cfg)
        }
        Err(e) => Err(io_err(&paths.config_path, e)),
    }
}

/// Validates `cfg` and writes it atomically (temp file + `sync_all` + `rename`) to `paths.config_path`.
pub fn save_config_atomic(paths: &DaemonPaths, cfg: &Config) -> Result<(), LinvoltError> {
    cfg.validate()?;
    let serialized = toml::to_string_pretty(cfg)
        .map_err(|e| LinvoltError::Parse(format!("failed to serialize config: {e}")))?;
    write_atomic_synced(&paths.config_path, serialized.as_bytes())
}

fn capture_degraded_baseline(
    backend: &dyn HardwareBackend,
) -> Result<HardwareBaseline, LinvoltError> {
    let hwp = read_hwp(backend)?;
    let turbo_disabled = match backend.read_sysfs("devices/system/cpu/intel_pstate/no_turbo") {
        Ok(raw) => raw.trim() == "1",
        Err(LinvoltError::Io { source, .. }) if source.kind() == ErrorKind::NotFound => false,
        Err(err) => return Err(err),
    };

    Ok(HardwareBaseline {
        tpl: TplState {
            pl1: PowerLimit {
                watts: 0.0,
                tau_secs: 1.0,
                enabled: false,
                clamped: false,
            },
            pl2: PowerLimit {
                watts: 0.0,
                tau_secs: 1.0,
                enabled: false,
                clamped: false,
            },
            locked: false,
            mmio_pl1_w: None,
            mmio_pl2_w: None,
        },
        thermal: ThermalState {
            bd_prochot_enabled: true,
            tjmax_c: 0,
            prochot_offset_c: 0,
            turbo_disabled,
        },
        hwp,
    })
}

/// Loads the boot-time [`HardwareBaseline`] from `paths.baseline_path`, or captures and persists it once.
pub fn load_or_capture_baseline(
    paths: &DaemonPaths,
    backend: &dyn HardwareBackend,
) -> Result<HardwareBaseline, LinvoltError> {
    load_or_capture_baseline_for_daemon(paths, backend, true).map(|load| load.baseline)
}

/// Loads or captures [`HardwareBaseline`], falling back to sysfs-only degraded mode without writing a fake baseline when MSRs are unavailable.
pub fn load_or_capture_baseline_for_daemon(
    paths: &DaemonPaths,
    backend: &dyn HardwareBackend,
    persist: bool,
) -> Result<BaselineLoad, LinvoltError> {
    let msr_unavailable = backend.msr_access() != MsrAccess::Available;
    match std::fs::read_to_string(&paths.baseline_path) {
        Ok(raw) => {
            let baseline = serde_json::from_str(&raw).map_err(|e| {
                LinvoltError::Parse(format!(
                    "failed to parse baseline at {}: {e}",
                    paths.baseline_path.display()
                ))
            })?;
            Ok(BaselineLoad {
                baseline,
                msr_degraded: msr_unavailable,
            })
        }
        Err(e) if e.kind() == ErrorKind::NotFound => {
            if msr_unavailable {
                let baseline = capture_degraded_baseline(backend)?;
                return Ok(BaselineLoad {
                    baseline,
                    msr_degraded: true,
                });
            }

            match HardwareBaseline::capture(backend) {
                Ok(baseline) => {
                    if persist {
                        let serialized = serde_json::to_string_pretty(&baseline).map_err(|e| {
                            LinvoltError::Parse(format!("failed to serialize baseline: {e}"))
                        })?;
                        write_atomic_synced(&paths.baseline_path, serialized.as_bytes())?;
                    }
                    Ok(BaselineLoad {
                        baseline,
                        msr_degraded: false,
                    })
                }
                Err(LinvoltError::MsrUnavailable(_)) => {
                    let baseline = capture_degraded_baseline(backend)?;
                    Ok(BaselineLoad {
                        baseline,
                        msr_degraded: true,
                    })
                }
                Err(err) => Err(err),
            }
        }
        Err(e) => Err(io_err(&paths.baseline_path, e)),
    }
}

/// Returns `Some(PendingApplyMarker)` if a previous boot left an uncleared crash-guard marker.
pub fn check_stale_pending_apply(
    paths: &DaemonPaths,
) -> Result<Option<PendingApplyMarker>, LinvoltError> {
    match std::fs::read(&paths.pending_apply_path) {
        Ok(raw) => match serde_json::from_slice::<PendingApplyMarker>(&raw) {
            Ok(marker) => Ok(Some(marker)),
            Err(err) => {
                eprintln!(
                    "linvoltd: warning: failed to parse pending_apply marker at {} ({err}); entering Safe Mode",
                    paths.pending_apply_path.display()
                );
                Ok(Some(PendingApplyMarker {
                    profile: "<corrupted>".to_string(),
                    timestamp_unix: 0,
                }))
            }
        },
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(io_err(&paths.pending_apply_path, e)),
    }
}

/// Writes and fsyncs the crash-guard marker before applying `profile`.
pub fn write_pending_apply_synced(paths: &DaemonPaths, profile: &str) -> Result<(), LinvoltError> {
    let timestamp_unix = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let marker = PendingApplyMarker {
        profile: profile.to_string(),
        timestamp_unix,
    };
    let serialized = serde_json::to_string_pretty(&marker).map_err(|e| {
        LinvoltError::Parse(format!("failed to serialize pending_apply marker: {e}"))
    })?;
    write_atomic_synced(&paths.pending_apply_path, serialized.as_bytes())
}

/// Removes the crash-guard marker, ignoring `NotFound`.
pub fn clear_pending_apply(paths: &DaemonPaths) -> Result<(), LinvoltError> {
    match std::fs::remove_file(&paths.pending_apply_path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        Err(e) => Err(io_err(&paths.pending_apply_path, e)),
    }
}

#[cfg(test)]
mod tests {
    use linvolt_core::backend::mock::MockBackend;
    use linvolt_core::backend::AccessMode;
    use linvolt_core::fivr::VoltagePlane;
    use linvolt_core::tpl::{apply_tpl, PowerLimit, TplConfig};

    use super::*;

    static NEXT_ID: AtomicU64 = AtomicU64::new(0);

    struct TempDirGuard {
        path: PathBuf,
    }

    impl TempDirGuard {
        fn new(label: &str) -> Self {
            let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "linvoltd-state-test-{label}-{}-{id}",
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
    fn baseline_is_captured_once_and_reused_across_restarts_in_same_boot() {
        let dir = TempDirGuard::new("baseline");
        let paths = DaemonPaths::in_temp_dir(dir.path());
        let mock = MockBackend::new_i5_13450hx(AccessMode::ReadWrite);

        let first = load_or_capture_baseline(&paths, &mock).unwrap();
        assert!(paths.baseline_path.exists());

        // Mutate live hardware after initial baseline capture to simulate a restart in the same boot.
        apply_tpl(
            &mock,
            &TplConfig {
                pl1: Some(PowerLimit {
                    watts: 33.0,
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

        let second = load_or_capture_baseline(&paths, &mock).unwrap();
        assert_eq!(first, second);
        assert!((second.tpl.pl1.watts - 33.0).abs() > 1.0);
    }

    #[test]
    fn stale_pending_apply_marker_is_detected_and_cleared() {
        let dir = TempDirGuard::new("pending");
        let paths = DaemonPaths::in_temp_dir(dir.path());

        assert_eq!(check_stale_pending_apply(&paths).unwrap(), None);
        // Clearing when absent must succeed without error.
        clear_pending_apply(&paths).unwrap();

        write_pending_apply_synced(&paths, "Performance").unwrap();
        assert!(paths.pending_apply_path.exists());

        let marker = check_stale_pending_apply(&paths)
            .unwrap()
            .expect("marker should exist");
        assert_eq!(marker.profile, "Performance");
        assert!(marker.timestamp_unix > 0);

        clear_pending_apply(&paths).unwrap();
        assert_eq!(check_stale_pending_apply(&paths).unwrap(), None);
        assert!(!paths.pending_apply_path.exists());
    }

    #[test]
    fn save_config_atomic_validates_and_roundtrips() {
        let dir = TempDirGuard::new("config");
        let paths = DaemonPaths::in_temp_dir(dir.path());

        let initial = load_or_init_config(&paths).unwrap();
        assert_eq!(initial, Config::default_builtin());
        assert!(paths.config_path.exists());

        // Invalid config (positive FIVR offset) must be rejected without clobbering existing file.
        let mut invalid = initial.clone();
        invalid
            .profiles
            .get_mut("Default")
            .unwrap()
            .fivr
            .insert(VoltagePlane::Core, 15.0);
        let err = save_config_atomic(&paths, &invalid).unwrap_err();
        assert!(matches!(err, LinvoltError::SafetyViolation(_)));
        assert_eq!(load_or_init_config(&paths).unwrap(), initial);

        // Valid modification persists cleanly and leaves no leftover temp files.
        let mut updated = initial;
        updated.ac_profile = "Performance".to_string();
        save_config_atomic(&paths, &updated).unwrap();
        assert_eq!(load_or_init_config(&paths).unwrap(), updated);

        let config_dir = paths.config_path.parent().unwrap();
        let entries: Vec<_> = std::fs::read_dir(config_dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec!["config.toml".to_string()]);
    }

    #[test]
    fn system_defaults_use_expected_fhs_paths() {
        let defaults = DaemonPaths::system_defaults();
        assert_eq!(defaults.config_path, Path::new("/etc/linvolt/config.toml"));
        assert_eq!(
            defaults.baseline_path,
            Path::new("/run/linvolt/baseline.json")
        );
        assert_eq!(
            defaults.pending_apply_path,
            Path::new("/var/lib/linvolt/pending_apply")
        );
    }

    #[test]
    fn write_atomic_synced_syncs_parent_dir_and_overwrites_cleanly() {
        let dir = TempDirGuard::new("atomic-sync");
        let target = dir.path().join("nested/state.json");

        write_atomic_synced(&target, b"first").unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"first");

        write_atomic_synced(&target, b"second").unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"second");

        let entries: Vec<_> = std::fs::read_dir(target.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec!["state.json".to_string()]);

        // Empty parent path resolves to "." when syncing parent directory.
        sync_parent_dir(Path::new("")).unwrap();
    }

    #[test]
    fn corrupted_or_empty_pending_apply_returns_corrupted_marker_for_safe_mode() {
        let dir = TempDirGuard::new("corrupted-pending");
        let paths = DaemonPaths::in_temp_dir(dir.path());
        std::fs::create_dir_all(paths.pending_apply_path.parent().unwrap()).unwrap();

        // Empty file (e.g. `touch pending_apply` or truncated crash)
        std::fs::write(&paths.pending_apply_path, b"").unwrap();
        let empty_marker = check_stale_pending_apply(&paths)
            .unwrap()
            .expect("empty pending_apply must trigger Safe Mode");
        assert_eq!(empty_marker.profile, "<corrupted>");
        assert_eq!(empty_marker.timestamp_unix, 0);

        // Non-UTF-8 / garbage bytes
        std::fs::write(&paths.pending_apply_path, b"\xff\xfe{not json").unwrap();
        let garbage_marker = check_stale_pending_apply(&paths)
            .unwrap()
            .expect("garbage pending_apply must trigger Safe Mode");
        assert_eq!(garbage_marker.profile, "<corrupted>");
        assert_eq!(garbage_marker.timestamp_unix, 0);
    }
}
