//! Error types for `linvolt-core`.

use thiserror::Error;

use crate::backend::MsrAccess;

/// Top-level error type for hardware backend and safety validation operations.
#[derive(Debug, Error)]
pub enum LinvoltError {
    /// A hardware safety guardrail rejected the requested parameter.
    #[error("safety violation: {0}")]
    SafetyViolation(String),

    /// The target hardware register or mailbox is locked by BIOS/firmware.
    #[error("hardware is locked: {0}")]
    HardwareLocked(String),

    /// A caller failed privilege/Polkit authorization for a protected action.
    #[error("authorization denied: {0}")]
    AuthorizationDenied(String),

    /// A write was attempted while the backend is in [`AccessMode::ReadOnly`](crate::backend::AccessMode::ReadOnly).
    #[error("operation rejected: backend is in read-only mode")]
    ReadOnlyMode,

    /// MSR access is not available on this system.
    #[error("MSR access unavailable: {0}")]
    MsrUnavailable(MsrAccess),

    /// A configuration file or value is invalid.
    #[error("invalid configuration: {0}")]
    InvalidConfig(String),

    /// Underlying filesystem or device I/O failure.
    #[error("I/O error at {path}: {source}")]
    Io {
        path: String,
        #[source]
        source: std::io::Error,
    },

    /// Failed to parse a hardware or sysfs value.
    #[error("parse error: {0}")]
    Parse(String),
}
