//! In-memory mock [`HardwareBackend`] simulating Intel CPUs for zero-hardware tests and UI dev.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io;
use std::sync::Mutex;

use crate::backend::{AccessMode, HardwareBackend, MsrAccess, MsrWritePlan, SysfsWritePlan};
use crate::error::LinvoltError;

const MSR_OC_MAILBOX: u32 = 0x150;
const MSR_IA32_THERM_STATUS: u32 = 0x19C;
const MSR_TEMPERATURE_TARGET: u32 = 0x1A2;
const MSR_IA32_PACKAGE_THERM_STATUS: u32 = 0x1B1;
const MSR_POWER_CTL: u32 = 0x1FC;
const MSR_RAPL_POWER_UNIT: u32 = 0x606;
const MSR_PKG_POWER_LIMIT: u32 = 0x610;
const MSR_CORE_PERF_LIMIT_REASONS: u32 = 0x64F;

const OC_CMD_READ_VOLTAGE: u64 = 0x10;
const OC_CMD_WRITE_VOLTAGE: u64 = 0x11;

#[derive(Debug)]
struct MockState {
    num_cpus: u32,
    msrs: HashMap<(u32, u32), u64>,
    sysfs: BTreeMap<String, String>,
    fivr_offsets: HashMap<u8, u32>,
    fivr_latched_read: u64,
    fivr_bios_locked: bool,
    dry_run_msr_plans: Vec<MsrWritePlan>,
    dry_run_sysfs_plans: Vec<SysfsWritePlan>,
}

/// Thread-safe in-memory [`HardwareBackend`] simulating Intel MSRs, FIVR mailbox, RAPL, hwmon, and cpufreq.
#[derive(Debug)]
pub struct MockBackend {
    mode: AccessMode,
    state: Mutex<MockState>,
}

impl MockBackend {
    /// Creates a mock simulating an Intel Core i5-13450HX (12 P-core threads + 4 E-core threads).
    ///
    /// Initial state:
    /// - `MSR 0x606 = 0x000A_0E03` (0.125 W power unit, 1/16384 J energy unit, 1/1024 s time unit)
    /// - `MSR 0x610`: PL1 = 55 W enabled + clamped (tau = 28 s), PL2 = 157 W enabled (tau = 0.00244 s), unlocked
    /// - `MSR 0x1A2`: TjMax = 100 °C, offset = 0
    /// - `MSR 0x1FC`: BD PROCHOT enabled (bit 0 = 1)
    /// - `MSR 0x64F`: 0 (no active or latched limit reasons)
    pub fn new_i5_13450hx(mode: AccessMode) -> Self {
        let mut state = base_mock_state(16, 10);

        for policy in 0..12 {
            insert_cpufreq_policy(&mut state.sysfs, policy, 800_000, 4_600_000, 2_400_000);
        }
        for policy in 12..16 {
            insert_cpufreq_policy(&mut state.sysfs, policy, 800_000, 3_400_000, 1_800_000);
        }

        Self {
            mode,
            state: Mutex::new(state),
        }
    }

    /// Creates a mock simulating a uniform (non-hybrid) 8-thread Intel CPU.
    pub fn new_uniform_8t(mode: AccessMode) -> Self {
        let mut state = base_mock_state(8, 4);

        for policy in 0..8 {
            insert_cpufreq_policy(&mut state.sysfs, policy, 800_000, 4_200_000, 2_200_000);
        }

        Self {
            mode,
            state: Mutex::new(state),
        }
    }

    /// Simulates BIOS FIVR undervolt lock (when `true`, `0x150` write commands are silently ignored).
    pub fn set_fivr_bios_locked(&self, locked: bool) {
        let mut state = self.state.lock().expect("mock state mutex poisoned");
        state.fivr_bios_locked = locked;
    }

    /// Directly sets a mock MSR value regardless of [`AccessMode`], for test fixture setup.
    pub fn set_msr(&self, reg: u32, val: u64) {
        let mut state = self.state.lock().expect("mock state mutex poisoned");
        state.msrs.retain(|&(_, r), _| r != reg);
        state.msrs.insert((0, reg), val);
    }

    /// Removes a mock sysfs node regardless of [`AccessMode`], for test fixture setup.
    pub fn remove_sysfs(&self, rel_path: &str) {
        let norm = normalize_rel_path(rel_path);
        let mut state = self.state.lock().expect("mock state mutex poisoned");
        state.sysfs.remove(norm);
    }
}

fn base_mock_state(num_cpus: u32, num_physical_cores: usize) -> MockState {
    let mut msrs = HashMap::new();
    msrs.insert((0, MSR_RAPL_POWER_UNIT), 0x000A_0E03);
    // PL1: 55W (440 = 0x1B8), enable=1, clamp=1, tau=28s (0x6E << 17) -> 0x00DD_81B8
    // PL2: 157W (1256 = 0x4E8), enable=1, clamp=0, tau=0.00244s (0x21 << 17) -> 0x0042_84E8
    msrs.insert((0, MSR_PKG_POWER_LIMIT), 0x0042_84E8_00DD_81B8);
    msrs.insert((0, 0x1A0), 0);
    msrs.insert((0, MSR_TEMPERATURE_TARGET), 100 << 16);
    msrs.insert((0, MSR_POWER_CTL), 0x1);
    msrs.insert((0, MSR_CORE_PERF_LIMIT_REASONS), 0);
    msrs.insert((0, MSR_IA32_THERM_STATUS), 0);
    msrs.insert((0, MSR_IA32_PACKAGE_THERM_STATUS), 0);

    let mut sysfs = BTreeMap::new();
    sysfs.insert(
        "devices/system/cpu/intel_pstate/no_turbo".to_string(),
        "0".to_string(),
    );

    sysfs.insert(
        "class/powercap/intel-rapl:0/energy_uj".to_string(),
        "123456789".to_string(),
    );
    sysfs.insert(
        "class/powercap/intel-rapl:0/max_energy_range_uj".to_string(),
        "262143288509".to_string(),
    );
    sysfs.insert(
        "class/powercap/intel-rapl:0/constraint_0_power_limit_uw".to_string(),
        "55000000".to_string(),
    );
    sysfs.insert(
        "class/powercap/intel-rapl:0/constraint_1_power_limit_uw".to_string(),
        "157000000".to_string(),
    );

    sysfs.insert(
        "class/powercap/intel-rapl-mmio:0/constraint_0_power_limit_uw".to_string(),
        "55000000".to_string(),
    );
    sysfs.insert(
        "class/powercap/intel-rapl-mmio:0/constraint_1_power_limit_uw".to_string(),
        "157000000".to_string(),
    );

    sysfs.insert(
        "class/hwmon/hwmon0/name".to_string(),
        "coretemp".to_string(),
    );
    sysfs.insert(
        "class/hwmon/hwmon0/temp1_input".to_string(),
        "52000".to_string(),
    );
    for core_idx in 0..num_physical_cores {
        let temp_idx = core_idx + 2;
        let temp_mc = 48_000 + (core_idx as u32) * 500;
        sysfs.insert(
            format!("class/hwmon/hwmon0/temp{temp_idx}_input"),
            temp_mc.to_string(),
        );
    }

    MockState {
        num_cpus,
        msrs,
        sysfs,
        fivr_offsets: HashMap::new(),
        fivr_latched_read: 0,
        fivr_bios_locked: false,
        dry_run_msr_plans: Vec::new(),
        dry_run_sysfs_plans: Vec::new(),
    }
}

fn insert_cpufreq_policy(
    sysfs: &mut BTreeMap<String, String>,
    policy: u32,
    min_khz: u32,
    max_khz: u32,
    cur_khz: u32,
) {
    let base = format!("devices/system/cpu/cpufreq/policy{policy}");
    sysfs.insert(format!("{base}/cpuinfo_min_freq"), min_khz.to_string());
    sysfs.insert(format!("{base}/cpuinfo_max_freq"), max_khz.to_string());
    sysfs.insert(format!("{base}/scaling_min_freq"), min_khz.to_string());
    sysfs.insert(format!("{base}/scaling_max_freq"), max_khz.to_string());
    sysfs.insert(format!("{base}/scaling_cur_freq"), cur_khz.to_string());
    sysfs.insert(
        format!("{base}/energy_performance_preference"),
        "balance_performance".to_string(),
    );
    sysfs.insert(
        format!("{base}/energy_performance_available_preferences"),
        "default performance balance_performance balance_power power".to_string(),
    );
}

fn normalize_rel_path(rel_path: &str) -> &str {
    rel_path.trim_matches('/')
}

fn not_found(path: impl Into<String>, msg: &str) -> LinvoltError {
    LinvoltError::Io {
        path: path.into(),
        source: io::Error::new(io::ErrorKind::NotFound, msg),
    }
}

fn lookup_msr(state: &MockState, cpu: u32, reg: u32) -> Option<u64> {
    state
        .msrs
        .get(&(cpu, reg))
        .or_else(|| state.msrs.get(&(0, reg)))
        .copied()
}

impl HardwareBackend for MockBackend {
    fn access_mode(&self) -> AccessMode {
        self.mode
    }

    fn msr_access(&self) -> MsrAccess {
        MsrAccess::Available
    }

    fn read_msr(&self, cpu: u32, reg: u32) -> Result<u64, LinvoltError> {
        let state = self.state.lock().expect("mock state mutex poisoned");
        if cpu >= state.num_cpus {
            return Err(not_found(
                format!("/dev/cpu/{cpu}/msr"),
                "mock cpu does not exist",
            ));
        }

        if reg == MSR_OC_MAILBOX {
            return Ok(state.fivr_latched_read);
        }

        lookup_msr(&state, cpu, reg).ok_or_else(|| {
            not_found(
                format!("/dev/cpu/{cpu}/msr#{reg:#x}"),
                "MSR not present in mock",
            )
        })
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

        let mut state = self.state.lock().expect("mock state mutex poisoned");
        if cpu >= state.num_cpus {
            return Err(not_found(
                format!("/dev/cpu/{cpu}/msr"),
                "mock cpu does not exist",
            ));
        }

        let old_value = if reg == MSR_OC_MAILBOX {
            state.fivr_latched_read
        } else {
            lookup_msr(&state, cpu, reg).unwrap_or(0)
        };

        if self.mode == AccessMode::DryRun {
            let plan = MsrWritePlan {
                cpu,
                register: reg,
                old_value,
                new_value: val,
                description: desc.to_string(),
            };
            state.dry_run_msr_plans.push(plan.clone());
            return Ok(Some(plan));
        }

        if reg == MSR_OC_MAILBOX {
            let cmd = (val >> 32) & 0xFF;
            let plane = ((val >> 40) & 0xFF) as u8;
            match cmd {
                OC_CMD_WRITE_VOLTAGE => {
                    if !state.fivr_bios_locked {
                        state.fivr_offsets.insert(plane, val as u32);
                    }
                }
                OC_CMD_READ_VOLTAGE => {
                    let encoded = state.fivr_offsets.get(&plane).copied().unwrap_or(0);
                    state.fivr_latched_read = u64::from(encoded);
                }
                _ => {}
            }
            return Ok(None);
        }

        state.msrs.insert((cpu, reg), val);
        Ok(None)
    }

    fn read_sysfs(&self, rel_path: &str) -> Result<String, LinvoltError> {
        let norm = normalize_rel_path(rel_path);
        let state = self.state.lock().expect("mock state mutex poisoned");
        state
            .sysfs
            .get(norm)
            .cloned()
            .ok_or_else(|| not_found(norm, "mock sysfs node not found"))
    }

    fn write_sysfs(
        &self,
        rel_path: &str,
        val: &str,
    ) -> Result<Option<SysfsWritePlan>, LinvoltError> {
        if self.mode == AccessMode::ReadOnly {
            return Err(LinvoltError::ReadOnlyMode);
        }

        let norm = normalize_rel_path(rel_path);
        let mut state = self.state.lock().expect("mock state mutex poisoned");
        let old_value = state
            .sysfs
            .get(norm)
            .cloned()
            .ok_or_else(|| not_found(norm, "mock sysfs node not found"))?;

        if self.mode == AccessMode::DryRun {
            let plan = SysfsWritePlan {
                path: norm.to_string(),
                old_value,
                new_value: val.to_string(),
            };
            state.dry_run_sysfs_plans.push(plan.clone());
            return Ok(Some(plan));
        }

        state.sysfs.insert(norm.to_string(), val.to_string());
        Ok(None)
    }

    fn list_dir(&self, rel_path: &str) -> Result<Vec<String>, LinvoltError> {
        let norm = normalize_rel_path(rel_path);
        let prefix = if norm.is_empty() {
            String::new()
        } else {
            format!("{norm}/")
        };

        let state = self.state.lock().expect("mock state mutex poisoned");
        let mut entries = BTreeSet::new();
        for key in state.sysfs.keys() {
            if let Some(rest) = key.strip_prefix(&prefix) {
                if let Some((first, _)) = rest.split_once('/') {
                    entries.insert(first.to_string());
                } else if !rest.is_empty() {
                    entries.insert(rest.to_string());
                }
            }
        }

        if entries.is_empty() {
            return Err(not_found(norm, "mock sysfs directory not found"));
        }

        Ok(entries.into_iter().collect())
    }

    fn drain_dry_run_plans(&self) -> (Vec<MsrWritePlan>, Vec<SysfsWritePlan>) {
        let mut state = self.state.lock().expect("mock state mutex poisoned");
        let msr_plans = std::mem::take(&mut state.dry_run_msr_plans);
        let sysfs_plans = std::mem::take(&mut state.dry_run_sysfs_plans);
        (msr_plans, sysfs_plans)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_only_mode_blocks_msr_and_sysfs_writes() {
        let mock = MockBackend::new_i5_13450hx(AccessMode::ReadOnly);
        assert!(matches!(
            mock.write_msr(0, 0x610, 0, "test"),
            Err(LinvoltError::ReadOnlyMode)
        ));
        assert!(matches!(
            mock.write_sysfs("devices/system/cpu/intel_pstate/no_turbo", "1"),
            Err(LinvoltError::ReadOnlyMode)
        ));
    }

    #[test]
    fn dry_run_records_plan_without_mutating_register() {
        let mock = MockBackend::new_i5_13450hx(AccessMode::DryRun);
        let before = mock.read_msr(0, 0x610).unwrap();
        let plan = mock
            .write_msr(0, 0x610, before ^ 0x1, "test toggle")
            .unwrap()
            .unwrap();
        assert_eq!(plan.old_value, before);
        assert_eq!(plan.new_value, before ^ 0x1);
        assert_eq!(mock.read_msr(0, 0x610).unwrap(), before);
    }

    #[test]
    fn dry_run_records_sysfs_plan_and_drains_plans() {
        let mock = MockBackend::new_i5_13450hx(AccessMode::DryRun);
        let before = mock
            .read_sysfs("devices/system/cpu/intel_pstate/no_turbo")
            .unwrap();
        let plan = mock
            .write_sysfs("devices/system/cpu/intel_pstate/no_turbo", "1")
            .unwrap()
            .unwrap();
        assert_eq!(plan.old_value, before);
        assert_eq!(plan.new_value, "1");
        assert_eq!(
            mock.read_sysfs("devices/system/cpu/intel_pstate/no_turbo")
                .unwrap(),
            before
        );

        let (msr_plans, sysfs_plans) = mock.drain_dry_run_plans();
        assert!(msr_plans.is_empty());
        assert_eq!(sysfs_plans.len(), 1);
        let (msr_plans2, sysfs_plans2) = mock.drain_dry_run_plans();
        assert!(msr_plans2.is_empty());
        assert!(sysfs_plans2.is_empty());
    }

    #[test]
    fn read_write_mutates_msr_and_sysfs_and_lists_dirs() {
        let mock = MockBackend::new_i5_13450hx(AccessMode::ReadWrite);
        assert_eq!(mock.access_mode(), AccessMode::ReadWrite);
        assert_eq!(mock.msr_access(), MsrAccess::Available);

        let write_res = mock.write_msr(0, 0x1FC, 0, "disable bd prochot").unwrap();
        assert!(write_res.is_none());
        assert_eq!(mock.read_msr(0, 0x1FC).unwrap(), 0);

        let sys_res = mock
            .write_sysfs("devices/system/cpu/intel_pstate/no_turbo", "1")
            .unwrap();
        assert!(sys_res.is_none());
        assert_eq!(
            mock.read_sysfs("devices/system/cpu/intel_pstate/no_turbo")
                .unwrap(),
            "1"
        );

        let policies = mock.list_dir("devices/system/cpu/cpufreq").unwrap();
        assert_eq!(policies.len(), 16);
    }

    #[test]
    fn fivr_mailbox_handles_writes_reads_and_bios_lock() {
        let mock = MockBackend::new_i5_13450hx(AccessMode::ReadWrite);
        // Write -100 mV (0xF340_0000) to plane 0 (Core): cmd 0x11
        mock.write_msr(0, 0x150, 0x8000_0011_F340_0000, "fivr write")
            .unwrap();
        // Latch read for plane 0: cmd 0x10
        mock.write_msr(0, 0x150, 0x8000_0010_0000_0000, "fivr read")
            .unwrap();
        assert_eq!(mock.read_msr(0, 0x150).unwrap(), 0xF340_0000);

        // Lock BIOS FIVR and attempt write to plane 2 (Cache)
        mock.set_fivr_bios_locked(true);
        mock.write_msr(0, 0x150, 0x8000_0211_F9A0_0000, "fivr locked write")
            .unwrap();
        mock.write_msr(0, 0x150, 0x8000_0210_0000_0000, "fivr locked read")
            .unwrap();
        assert_eq!(mock.read_msr(0, 0x150).unwrap(), 0);
    }

    #[test]
    fn i5_13450hx_and_uniform_8t_expose_expected_layout() {
        let hx = MockBackend::new_i5_13450hx(AccessMode::ReadOnly);
        assert_eq!(hx.read_msr(0, 0x606).unwrap(), 0x000A_0E03);
        assert_eq!(hx.read_msr(0, 0x1A2).unwrap(), 100 << 16);
        assert_eq!(hx.read_msr(0, 0x1FC).unwrap() & 1, 1);
        assert_eq!(hx.read_msr(0, 0x64F).unwrap(), 0);
        assert_eq!(
            hx.read_sysfs("devices/system/cpu/cpufreq/policy0/cpuinfo_max_freq")
                .unwrap(),
            "4600000"
        );
        assert_eq!(
            hx.read_sysfs("devices/system/cpu/cpufreq/policy12/cpuinfo_max_freq")
                .unwrap(),
            "3400000"
        );
        assert_eq!(
            hx.read_sysfs("class/hwmon/hwmon0/name").unwrap(),
            "coretemp"
        );
        assert!(hx
            .read_sysfs("class/powercap/intel-rapl:0/energy_uj")
            .is_ok());
        assert!(hx
            .read_sysfs("class/powercap/intel-rapl-mmio:0/constraint_0_power_limit_uw")
            .is_ok());

        let uniform = MockBackend::new_uniform_8t(AccessMode::ReadOnly);
        assert_eq!(
            uniform
                .list_dir("devices/system/cpu/cpufreq")
                .unwrap()
                .len(),
            8
        );
        assert_eq!(
            uniform
                .read_sysfs("devices/system/cpu/cpufreq/policy0/cpuinfo_max_freq")
                .unwrap(),
            uniform
                .read_sysfs("devices/system/cpu/cpufreq/policy7/cpuinfo_max_freq")
                .unwrap()
        );
    }

    #[test]
    fn missing_sysfs_and_out_of_range_cpu_return_io_not_found() {
        let mock = MockBackend::new_i5_13450hx(AccessMode::ReadWrite);
        assert!(matches!(
            mock.read_sysfs("does/not/exist"),
            Err(LinvoltError::Io { .. })
        ));
        assert!(matches!(
            mock.write_sysfs("does/not/exist", "1"),
            Err(LinvoltError::Io { .. })
        ));
        assert!(matches!(
            mock.list_dir("does/not/exist"),
            Err(LinvoltError::Io { .. })
        ));
        assert!(matches!(
            mock.read_msr(99, 0x610),
            Err(LinvoltError::Io { .. })
        ));
        assert!(matches!(
            mock.read_msr(0, 0xDEAD_BEEF),
            Err(LinvoltError::Io { .. })
        ));
    }
}
