//! Hardware-safe Intel CPU voltage, power limit, thermal, and telemetry core library.

pub mod backend;
pub mod bench;
pub mod config;
pub mod error;
pub mod fivr;
pub mod hwp;
pub mod telemetry;
pub mod thermal;
pub mod throttlestop;
pub mod tpl;

pub use config::{apply_resolved_profile, ApplyReport};

/// Returns the crate version string.
pub fn crate_version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crate_version_is_non_empty() {
        assert!(!crate_version().is_empty());
    }
}
