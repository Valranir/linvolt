//! Hardware abstraction layer for MSR and sysfs access.

pub mod linux;
pub mod mock;

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::error::LinvoltError;

/// Controls whether a [`HardwareBackend`] permits reads only, dry-run planning, or live writes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AccessMode {
    /// Rejects all MSR and sysfs writes with [`LinvoltError::ReadOnlyMode`].
    ReadOnly,
    /// Records planned MSR and sysfs writes without mutating underlying state.
    DryRun,
    /// Applies MSR and sysfs writes directly to the backend.
    ReadWrite,
}

impl fmt::Display for AccessMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ReadOnly => f.write_str("read-only"),
            Self::DryRun => f.write_str("dry-run"),
            Self::ReadWrite => f.write_str("read-write"),
        }
    }
}

/// Availability state of `/dev/cpu/*/msr` access.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MsrAccess {
    /// MSR device nodes are readable/writable.
    Available,
    /// The `msr` kernel module is not loaded (`/dev/cpu/0/msr` missing).
    MissingModule,
    /// Kernel lockdown (`integrity` or `confidentiality`) blocks raw MSR access.
    LockedDown,
    /// Insufficient privileges to open `/dev/cpu/*/msr`.
    PermissionDenied,
}

impl fmt::Display for MsrAccess {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Available => f.write_str("available"),
            Self::MissingModule => f.write_str("missing msr kernel module"),
            Self::LockedDown => f.write_str("kernel lockdown active"),
            Self::PermissionDenied => f.write_str("permission denied"),
        }
    }
}

/// Recorded plan for a single MSR write during [`AccessMode::DryRun`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MsrWritePlan {
    pub cpu: u32,
    pub register: u32,
    pub old_value: u64,
    pub new_value: u64,
    pub description: String,
}

/// Recorded plan for a single sysfs write during [`AccessMode::DryRun`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SysfsWritePlan {
    pub path: String,
    pub old_value: String,
    pub new_value: String,
}

/// Abstraction over all MSR and sysfs hardware reads and writes.
pub trait HardwareBackend: Send + Sync {
    /// Returns the active [`AccessMode`].
    fn access_mode(&self) -> AccessMode;

    /// Returns the detected [`MsrAccess`] capability.
    fn msr_access(&self) -> MsrAccess;

    /// Reads a 64-bit Model-Specific Register from `cpu`.
    fn read_msr(&self, cpu: u32, reg: u32) -> Result<u64, LinvoltError>;

    /// Writes a 64-bit Model-Specific Register on `cpu`.
    ///
    /// Returns `Ok(Some(plan))` in [`AccessMode::DryRun`], `Ok(None)` in [`AccessMode::ReadWrite`],
    /// and `Err(LinvoltError::ReadOnlyMode)` in [`AccessMode::ReadOnly`].
    fn write_msr(
        &self,
        cpu: u32,
        reg: u32,
        val: u64,
        desc: &str,
    ) -> Result<Option<MsrWritePlan>, LinvoltError>;

    /// Reads a sysfs attribute relative to `/sys/` (e.g. `class/hwmon/hwmon0/name`).
    fn read_sysfs(&self, rel_path: &str) -> Result<String, LinvoltError>;

    /// Writes a sysfs attribute relative to `/sys/`.
    ///
    /// Returns `Ok(Some(plan))` in [`AccessMode::DryRun`], `Ok(None)` in [`AccessMode::ReadWrite`],
    /// and `Err(LinvoltError::ReadOnlyMode)` in [`AccessMode::ReadOnly`].
    fn write_sysfs(
        &self,
        rel_path: &str,
        val: &str,
    ) -> Result<Option<SysfsWritePlan>, LinvoltError>;

    /// Lists entry names inside a sysfs directory relative to `/sys/`.
    fn list_dir(&self, rel_path: &str) -> Result<Vec<String>, LinvoltError>;

    /// Drains and returns all dry-run plans accumulated since the previous drain.
    fn drain_dry_run_plans(&self) -> (Vec<MsrWritePlan>, Vec<SysfsWritePlan>);
}
