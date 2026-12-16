//! Linux `/sys` and `/dev/cpu/*/msr` [`HardwareBackend`] implementation.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::FileExt;
use std::path::{Component, Path, PathBuf};
use std::sync::Mutex;

use crate::backend::{AccessMode, HardwareBackend, MsrAccess, MsrWritePlan, SysfsWritePlan};
use crate::error::LinvoltError;

/// Real Linux sysfs + `/dev/cpu/*/msr` backend (also testable against temporary fixture roots).
#[derive(Debug)]
pub struct LinuxBackend {
    sysfs_root: PathBuf,
    dev_cpu_root: PathBuf,
    mode: AccessMode,
    msr_access: MsrAccess,
    dry_run_plans: Mutex<(Vec<MsrWritePlan>, Vec<SysfsWritePlan>)>,
}

impl LinuxBackend {
    /// Creates a [`LinuxBackend`] rooted at `/sys` and `/dev/cpu`.
    pub fn new(mode: AccessMode) -> Self {
        Self::with_roots(PathBuf::from("/sys"), PathBuf::from("/dev/cpu"), mode)
    }

    /// Creates a [`LinuxBackend`] with custom sysfs and `/dev/cpu` root directories.
    pub fn with_roots(sysfs_root: PathBuf, dev_cpu_root: PathBuf, mode: AccessMode) -> Self {
        let msr_access = probe_msr_access(&sysfs_root, &dev_cpu_root, mode);
        Self {
            sysfs_root,
            dev_cpu_root,
            mode,
            msr_access,
            dry_run_plans: Mutex::new((Vec::new(), Vec::new())),
        }
    }

    fn msr_path(&self, cpu: u32) -> PathBuf {
        self.dev_cpu_root.join(cpu.to_string()).join("msr")
    }

    fn resolve_sysfs_path(&self, rel_path: &str) -> Result<PathBuf, LinvoltError> {
        let trimmed = rel_path.trim_start_matches('/');
        let mut resolved = self.sysfs_root.clone();
        for component in Path::new(trimmed).components() {
            match component {
                Component::Normal(part) => resolved.push(part),
                Component::CurDir => {}
                Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                    return Err(LinvoltError::SafetyViolation(format!(
                        "invalid sysfs relative path '{rel_path}': path traversal is not allowed"
                    )));
                }
            }
        }
        Ok(resolved)
    }
}

fn probe_msr_access(sysfs_root: &Path, dev_cpu_root: &Path, mode: AccessMode) -> MsrAccess {
    let lockdown_path = sysfs_root.join("kernel/security/lockdown");
    if let Ok(lockdown) = fs::read_to_string(lockdown_path) {
        if lockdown.contains("[integrity]") || lockdown.contains("[confidentiality]") {
            return MsrAccess::LockedDown;
        }
    }

    let msr0 = dev_cpu_root.join("0/msr");
    let mut opts = OpenOptions::new();
    opts.read(true);
    if mode == AccessMode::ReadWrite {
        opts.write(true);
    }

    match opts.open(msr0) {
        Ok(_) => MsrAccess::Available,
        Err(err) => match err.kind() {
            io::ErrorKind::NotFound => MsrAccess::MissingModule,
            io::ErrorKind::PermissionDenied => MsrAccess::PermissionDenied,
            _ => MsrAccess::MissingModule,
        },
    }
}

fn io_err(path: &Path, source: io::Error) -> LinvoltError {
    LinvoltError::Io {
        path: path.display().to_string(),
        source,
    }
}

impl HardwareBackend for LinuxBackend {
    fn access_mode(&self) -> AccessMode {
        self.mode
    }

    fn msr_access(&self) -> MsrAccess {
        self.msr_access
    }

    fn read_msr(&self, cpu: u32, reg: u32) -> Result<u64, LinvoltError> {
        if self.msr_access != MsrAccess::Available {
            return Err(LinvoltError::MsrUnavailable(self.msr_access));
        }

        let path = self.msr_path(cpu);
        let file = File::open(&path).map_err(|source| io_err(&path, source))?;
        let mut buf = [0u8; 8];
        file.read_exact_at(&mut buf, u64::from(reg))
            .map_err(|source| io_err(&path, source))?;
        Ok(u64::from_le_bytes(buf))
    }

    fn write_msr(
        &self,
        cpu: u32,
        reg: u32,
        val: u64,
        desc: &str,
    ) -> Result<Option<MsrWritePlan>, LinvoltError> {
        if self.mode == AccessMode::ReadOnly {
            return Err(LinvoltError::ReadOnlyMode);
        }
        if self.msr_access != MsrAccess::Available {
            return Err(LinvoltError::MsrUnavailable(self.msr_access));
        }

        if self.mode == AccessMode::DryRun {
            let old_value = self.read_msr(cpu, reg)?;
            let plan = MsrWritePlan {
                cpu,
                register: reg,
                old_value,
                new_value: val,
                description: desc.to_string(),
            };
            let mut plans = self
                .dry_run_plans
                .lock()
                .expect("dry-run plans mutex poisoned");
            plans.0.push(plan.clone());
            return Ok(Some(plan));
        }

        let path = self.msr_path(cpu);
        let file = OpenOptions::new()
            .write(true)
            .open(&path)
            .map_err(|source| io_err(&path, source))?;
        file.write_all_at(&val.to_le_bytes(), u64::from(reg))
            .map_err(|source| io_err(&path, source))?;
        Ok(None)
    }

    fn read_sysfs(&self, rel_path: &str) -> Result<String, LinvoltError> {
        let path = self.resolve_sysfs_path(rel_path)?;
        let raw = fs::read_to_string(&path).map_err(|source| io_err(&path, source))?;
        Ok(raw.trim_end_matches(&['\r', '\n'][..]).to_string())
    }

    fn write_sysfs(
        &self,
        rel_path: &str,
        val: &str,
    ) -> Result<Option<SysfsWritePlan>, LinvoltError> {
        if self.mode == AccessMode::ReadOnly {
            return Err(LinvoltError::ReadOnlyMode);
        }

        let path = self.resolve_sysfs_path(rel_path)?;

        if self.mode == AccessMode::DryRun {
            let old_value = self.read_sysfs(rel_path)?;
            let plan = SysfsWritePlan {
                path: rel_path.trim_start_matches('/').to_string(),
                old_value,
                new_value: val.to_string(),
            };
            let mut plans = self
                .dry_run_plans
                .lock()
                .expect("dry-run plans mutex poisoned");
            plans.1.push(plan.clone());
            return Ok(Some(plan));
        }

        let mut file = OpenOptions::new()
            .write(true)
            .truncate(true)
            .open(&path)
            .map_err(|source| io_err(&path, source))?;
        file.write_all(val.as_bytes())
            .map_err(|source| io_err(&path, source))?;
        Ok(None)
    }

    fn list_dir(&self, rel_path: &str) -> Result<Vec<String>, LinvoltError> {
        let path = self.resolve_sysfs_path(rel_path)?;
        let read_dir = fs::read_dir(&path).map_err(|source| io_err(&path, source))?;
        let mut entries = Vec::new();
        for entry_res in read_dir {
            let entry = entry_res.map_err(|source| io_err(&path, source))?;
            entries.push(entry.file_name().to_string_lossy().into_owned());
        }
        entries.sort();
        Ok(entries)
    }

    fn drain_dry_run_plans(&self) -> (Vec<MsrWritePlan>, Vec<SysfsWritePlan>) {
        let mut plans = self
            .dry_run_plans
            .lock()
            .expect("dry-run plans mutex poisoned");
        let msr_plans = std::mem::take(&mut plans.0);
        let sysfs_plans = std::mem::take(&mut plans.1);
        (msr_plans, sysfs_plans)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{FileExt, PermissionsExt};

    #[test]
    fn linux_backend_reports_missing_msr_module_gracefully() {
        let tmp = std::env::temp_dir().join("linvolt_test_missing_msr");
        let _ = std::fs::remove_dir_all(&tmp);
        let _ = std::fs::create_dir_all(&tmp);
        let backend =
            LinuxBackend::with_roots(tmp.clone(), tmp.join("no_dev_cpu"), AccessMode::ReadOnly);
        assert_eq!(backend.msr_access(), MsrAccess::MissingModule);
        assert!(matches!(
            backend.read_msr(0, 0x610),
            Err(LinvoltError::MsrUnavailable(MsrAccess::MissingModule))
        ));
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn linux_backend_detects_kernel_lockdown_from_sysfs_root() {
        let tmp = std::env::temp_dir().join("linvolt_test_lockdown");
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(tmp.join("sys/kernel/security")).unwrap();
        std::fs::create_dir_all(tmp.join("dev_cpu/0")).unwrap();
        std::fs::write(tmp.join("dev_cpu/0/msr"), vec![0u8; 4096]).unwrap();

        std::fs::write(
            tmp.join("sys/kernel/security/lockdown"),
            "none [integrity] confidentiality\n",
        )
        .unwrap();
        let backend =
            LinuxBackend::with_roots(tmp.join("sys"), tmp.join("dev_cpu"), AccessMode::ReadWrite);
        assert_eq!(backend.msr_access(), MsrAccess::LockedDown);
        assert!(matches!(
            backend.read_msr(0, 0x610),
            Err(LinvoltError::MsrUnavailable(MsrAccess::LockedDown))
        ));

        std::fs::write(
            tmp.join("sys/kernel/security/lockdown"),
            "[none] integrity confidentiality\n",
        )
        .unwrap();
        let unlocked =
            LinuxBackend::with_roots(tmp.join("sys"), tmp.join("dev_cpu"), AccessMode::ReadWrite);
        assert_eq!(unlocked.msr_access(), MsrAccess::Available);

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn linux_backend_detects_permission_denied_on_msr() {
        let tmp = std::env::temp_dir().join("linvolt_test_perm_denied");
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(tmp.join("sys")).unwrap();
        std::fs::create_dir_all(tmp.join("dev_cpu/0")).unwrap();
        let msr_path = tmp.join("dev_cpu/0/msr");
        std::fs::write(&msr_path, vec![0u8; 4096]).unwrap();
        std::fs::set_permissions(&msr_path, std::fs::Permissions::from_mode(0o000)).unwrap();

        let backend =
            LinuxBackend::with_roots(tmp.join("sys"), tmp.join("dev_cpu"), AccessMode::ReadOnly);
        assert_eq!(backend.msr_access(), MsrAccess::PermissionDenied);
        assert!(matches!(
            backend.read_msr(0, 0x610),
            Err(LinvoltError::MsrUnavailable(MsrAccess::PermissionDenied))
        ));

        let _ = std::fs::set_permissions(&msr_path, std::fs::Permissions::from_mode(0o600));
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn linux_backend_reads_and_writes_msr_with_fixture_file() {
        let tmp = std::env::temp_dir().join("linvolt_test_msr_rw");
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(tmp.join("sys")).unwrap();
        std::fs::create_dir_all(tmp.join("dev_cpu/0")).unwrap();
        let msr_path = tmp.join("dev_cpu/0/msr");
        let f = std::fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .read(true)
            .write(true)
            .open(&msr_path)
            .unwrap();
        f.set_len(4096).unwrap();
        let init_val: u64 = 0x0042_84E8_00DD_81B8;
        f.write_all_at(&init_val.to_le_bytes(), 0x610).unwrap();
        drop(f);

        let ro =
            LinuxBackend::with_roots(tmp.join("sys"), tmp.join("dev_cpu"), AccessMode::ReadOnly);
        assert_eq!(ro.read_msr(0, 0x610).unwrap(), init_val);
        assert!(matches!(
            ro.write_msr(0, 0x610, 0, "blocked"),
            Err(LinvoltError::ReadOnlyMode)
        ));
        assert_eq!(ro.read_msr(0, 0x610).unwrap(), init_val);

        let dry =
            LinuxBackend::with_roots(tmp.join("sys"), tmp.join("dev_cpu"), AccessMode::DryRun);
        let plan = dry
            .write_msr(0, 0x610, init_val ^ 1, "dry toggle")
            .unwrap()
            .unwrap();
        assert_eq!(plan.old_value, init_val);
        assert_eq!(plan.new_value, init_val ^ 1);
        assert_eq!(dry.read_msr(0, 0x610).unwrap(), init_val);
        let (msr_plans, sysfs_plans) = dry.drain_dry_run_plans();
        assert_eq!(msr_plans.len(), 1);
        assert!(sysfs_plans.is_empty());

        let rw =
            LinuxBackend::with_roots(tmp.join("sys"), tmp.join("dev_cpu"), AccessMode::ReadWrite);
        assert!(rw
            .write_msr(0, 0x610, init_val ^ 1, "live toggle")
            .unwrap()
            .is_none());
        assert_eq!(rw.read_msr(0, 0x610).unwrap(), init_val ^ 1);

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn linux_backend_sysfs_read_write_list_dir_and_rejects_traversal() {
        let tmp = std::env::temp_dir().join("linvolt_test_sysfs");
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(tmp.join("sys/class/hwmon/hwmon0")).unwrap();
        std::fs::write(tmp.join("sys/class/hwmon/hwmon0/name"), "coretemp\n").unwrap();
        std::fs::write(tmp.join("sys/class/hwmon/hwmon0/temp1_input"), "50000\n").unwrap();

        let dry =
            LinuxBackend::with_roots(tmp.join("sys"), tmp.join("no_dev_cpu"), AccessMode::DryRun);
        assert_eq!(
            dry.read_sysfs("/class/hwmon/hwmon0/name").unwrap(),
            "coretemp"
        );
        assert_eq!(
            dry.list_dir("class/hwmon/hwmon0").unwrap(),
            vec!["name".to_string(), "temp1_input".to_string()]
        );
        assert!(matches!(
            dry.read_sysfs("class/../../etc/passwd"),
            Err(LinvoltError::SafetyViolation(_))
        ));
        assert!(matches!(
            dry.write_sysfs("../escape", "1"),
            Err(LinvoltError::SafetyViolation(_))
        ));
        assert!(matches!(
            dry.list_dir("class/.."),
            Err(LinvoltError::SafetyViolation(_))
        ));

        let plan = dry
            .write_sysfs("class/hwmon/hwmon0/temp1_input", "60000")
            .unwrap()
            .unwrap();
        assert_eq!(plan.old_value, "50000");
        assert_eq!(plan.new_value, "60000");
        assert_eq!(
            dry.read_sysfs("class/hwmon/hwmon0/temp1_input").unwrap(),
            "50000"
        );
        let (_, sysfs_plans) = dry.drain_dry_run_plans();
        assert_eq!(sysfs_plans.len(), 1);

        let rw = LinuxBackend::with_roots(
            tmp.join("sys"),
            tmp.join("no_dev_cpu"),
            AccessMode::ReadWrite,
        );
        assert!(rw
            .write_sysfs("class/hwmon/hwmon0/temp1_input", "60000")
            .unwrap()
            .is_none());
        assert_eq!(
            rw.read_sysfs("class/hwmon/hwmon0/temp1_input").unwrap(),
            "60000"
        );
        assert!(matches!(
            rw.write_sysfs("class/hwmon/hwmon0/does_not_exist", "1"),
            Err(LinvoltError::Io { .. })
        ));

        let _ = std::fs::remove_dir_all(&tmp);
    }
}
