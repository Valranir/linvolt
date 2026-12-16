//! Hybrid P-core/E-core CPU topology detection and Speed Shift (HWP EPP / frequency bounds).

use std::io;

use serde::{Deserialize, Serialize};

use crate::backend::HardwareBackend;
use crate::error::LinvoltError;

const CPUFREQ_DIR: &str = "devices/system/cpu/cpufreq";

/// Core domain classification for hybrid or uniform Intel topologies.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CoreDomain {
    /// Performance cores (highest `cpuinfo_max_freq` on hybrid CPUs).
    PCore,
    /// Efficiency cores (lower `cpuinfo_max_freq` on hybrid CPUs).
    ECore,
    /// Uniform topology (all cores share the same `cpuinfo_max_freq`).
    Unified,
}

/// Requested minimum and maximum CPU frequency bounds in MHz.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct FreqBounds {
    pub min_mhz: u32,
    pub max_mhz: u32,
}

/// Current cpufreq / HWP state for a single [`CoreDomain`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DomainState {
    pub domain: CoreDomain,
    pub policies: Vec<u32>,
    pub hw_min_mhz: u32,
    pub hw_max_mhz: u32,
    pub scaling_min_mhz: u32,
    pub scaling_max_mhz: u32,
    pub epp: Option<String>,
    pub available_epp: Vec<String>,
}

/// Detected CPU core topology and current HWP state across all domains.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HwpState {
    pub is_hybrid: bool,
    pub domains: Vec<DomainState>,
}

/// Desired HWP EPP and frequency bound configuration (`None` fields are left unchanged).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct HwpConfig {
    #[serde(default)]
    pub epp: Option<String>,
    #[serde(default)]
    pub p_core_freq: Option<FreqBounds>,
    #[serde(default)]
    pub e_core_freq: Option<FreqBounds>,
    #[serde(default)]
    pub global_freq: Option<FreqBounds>,
}

#[derive(Debug)]
struct PolicyInfo {
    id: u32,
    hw_min_khz: u32,
    hw_max_khz: u32,
    scaling_min_khz: u32,
    scaling_max_khz: u32,
    epp: Option<String>,
    available_epp: Vec<String>,
}

/// Detects hybrid vs. uniform core domains from `cpufreq/policy*` and reads current HWP state.
pub fn read_hwp(backend: &dyn HardwareBackend) -> Result<HwpState, LinvoltError> {
    let entries = backend.list_dir(CPUFREQ_DIR)?;
    let mut policy_ids: Vec<u32> = entries
        .iter()
        .filter_map(|entry| entry.strip_prefix("policy")?.parse::<u32>().ok())
        .collect();
    policy_ids.sort_unstable();

    if policy_ids.is_empty() {
        return Err(LinvoltError::Parse(format!(
            "no cpufreq policy directories found under {CPUFREQ_DIR}"
        )));
    }

    let mut policies = Vec::with_capacity(policy_ids.len());
    for id in policy_ids {
        policies.push(read_policy(backend, id)?);
    }

    let max_khz = policies.iter().map(|p| p.hw_max_khz).max().unwrap_or(0);
    let min_khz = policies.iter().map(|p| p.hw_max_khz).min().unwrap_or(0);
    let is_hybrid = max_khz != min_khz;

    let domains = if is_hybrid {
        let (p_cores, e_cores): (Vec<&PolicyInfo>, Vec<&PolicyInfo>) =
            policies.iter().partition(|p| p.hw_max_khz == max_khz);
        vec![
            build_domain_state(CoreDomain::PCore, &p_cores),
            build_domain_state(CoreDomain::ECore, &e_cores),
        ]
    } else {
        let all: Vec<&PolicyInfo> = policies.iter().collect();
        vec![build_domain_state(CoreDomain::Unified, &all)]
    };

    Ok(HwpState { is_hybrid, domains })
}

/// Validates and applies EPP and frequency bounds across detected core domains.
pub fn apply_hwp(backend: &dyn HardwareBackend, cfg: &HwpConfig) -> Result<(), LinvoltError> {
    for (label, bounds_opt) in [
        ("p_core_freq", cfg.p_core_freq),
        ("e_core_freq", cfg.e_core_freq),
        ("global_freq", cfg.global_freq),
    ] {
        if let Some(bounds) = bounds_opt {
            if bounds.min_mhz > bounds.max_mhz {
                return Err(LinvoltError::SafetyViolation(format!(
                    "{label}: min_mhz ({}) exceeds max_mhz ({})",
                    bounds.min_mhz, bounds.max_mhz
                )));
            }
        }
    }

    let epp_trimmed = match &cfg.epp {
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Err(LinvoltError::InvalidConfig(
                    "EPP value cannot be blank".to_string(),
                ));
            }
            Some(trimmed)
        }
        None => None,
    };

    let state = read_hwp(backend)?;

    if let Some(epp) = epp_trimmed {
        for domain in &state.domains {
            if !domain.available_epp.is_empty()
                && !domain.available_epp.iter().any(|avail| avail == epp)
                && epp.parse::<u8>().is_err()
            {
                return Err(LinvoltError::InvalidConfig(format!(
                    "EPP '{epp}' is not supported by {:?} domain (available: {:?}, or numeric 0..=255)",
                    domain.domain, domain.available_epp
                )));
            }
        }
    }

    for domain in &state.domains {
        let bounds_opt = match domain.domain {
            CoreDomain::PCore => cfg.p_core_freq.or(cfg.global_freq),
            CoreDomain::ECore => cfg.e_core_freq.or(cfg.global_freq),
            CoreDomain::Unified => cfg.global_freq,
        };

        if let Some(bounds) = bounds_opt {
            let min_mhz = bounds.min_mhz.clamp(domain.hw_min_mhz, domain.hw_max_mhz);
            let max_mhz = bounds.max_mhz.clamp(domain.hw_min_mhz, domain.hw_max_mhz);
            let min_khz_u32 = min_mhz.saturating_mul(1000);
            let min_khz = min_khz_u32.to_string();
            let max_khz = max_mhz.saturating_mul(1000).to_string();

            for &policy in &domain.policies {
                let min_path = format!("{CPUFREQ_DIR}/policy{policy}/scaling_min_freq");
                let max_path = format!("{CPUFREQ_DIR}/policy{policy}/scaling_max_freq");
                let current_max_khz = read_khz(backend, &max_path).unwrap_or(0);
                let raise_max_first = min_khz_u32 > current_max_khz;
                if raise_max_first {
                    let _ = backend.write_sysfs(&max_path, &max_khz)?;
                    let _ = backend.write_sysfs(&min_path, &min_khz)?;
                } else {
                    let _ = backend.write_sysfs(&min_path, &min_khz)?;
                    let _ = backend.write_sysfs(&max_path, &max_khz)?;
                }
            }
        }

        if let Some(epp) = epp_trimmed {
            for &policy in &domain.policies {
                let epp_path =
                    format!("{CPUFREQ_DIR}/policy{policy}/energy_performance_preference");
                let _ = backend.write_sysfs(&epp_path, epp)?;
            }
        }
    }

    Ok(())
}

fn read_policy(backend: &dyn HardwareBackend, id: u32) -> Result<PolicyInfo, LinvoltError> {
    let base = format!("{CPUFREQ_DIR}/policy{id}");
    let hw_min_khz = read_khz(backend, &format!("{base}/cpuinfo_min_freq"))?;
    let hw_max_khz = read_khz(backend, &format!("{base}/cpuinfo_max_freq"))?;
    let scaling_min_khz = read_khz(backend, &format!("{base}/scaling_min_freq"))?;
    let scaling_max_khz = read_khz(backend, &format!("{base}/scaling_max_freq"))?;
    let epp = read_optional_sysfs(backend, &format!("{base}/energy_performance_preference"))?
        .and_then(|s| {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            }
        });
    let available_epp = read_optional_sysfs(
        backend,
        &format!("{base}/energy_performance_available_preferences"),
    )?
    .map(|s| s.split_whitespace().map(str::to_string).collect())
    .unwrap_or_default();

    Ok(PolicyInfo {
        id,
        hw_min_khz,
        hw_max_khz,
        scaling_min_khz,
        scaling_max_khz,
        epp,
        available_epp,
    })
}

fn build_domain_state(domain: CoreDomain, group: &[&PolicyInfo]) -> DomainState {
    let policies = group.iter().map(|p| p.id).collect();
    let hw_min_mhz = group.iter().map(|p| p.hw_min_khz / 1000).min().unwrap_or(0);
    let hw_max_mhz = group.iter().map(|p| p.hw_max_khz / 1000).max().unwrap_or(0);
    let scaling_min_mhz = group[0].scaling_min_khz / 1000;
    let scaling_max_mhz = group[0].scaling_max_khz / 1000;
    let epp = group[0].epp.clone();
    let available_epp = group[0].available_epp.clone();

    DomainState {
        domain,
        policies,
        hw_min_mhz,
        hw_max_mhz,
        scaling_min_mhz,
        scaling_max_mhz,
        epp,
        available_epp,
    }
}

fn read_khz(backend: &dyn HardwareBackend, rel_path: &str) -> Result<u32, LinvoltError> {
    let raw = backend.read_sysfs(rel_path)?;
    raw.trim()
        .parse::<u32>()
        .map_err(|e| LinvoltError::Parse(format!("{rel_path}: {e}")))
}

fn read_optional_sysfs(
    backend: &dyn HardwareBackend,
    rel_path: &str,
) -> Result<Option<String>, LinvoltError> {
    match backend.read_sysfs(rel_path) {
        Ok(raw) => Ok(Some(raw)),
        Err(LinvoltError::Io { source, .. }) if source.kind() == io::ErrorKind::NotFound => {
            Ok(None)
        }
        Err(err) => Err(err),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::mock::MockBackend;
    use crate::backend::AccessMode;

    #[test]
    fn detects_hybrid_p_and_e_domains_on_13450hx_and_unified_on_uniform_cpu() {
        let hybrid = MockBackend::new_i5_13450hx(AccessMode::ReadWrite);
        let st = read_hwp(&hybrid).unwrap();
        assert!(st.is_hybrid);
        assert_eq!(st.domains.len(), 2);
        assert_eq!(st.domains[0].domain, CoreDomain::PCore);
        assert_eq!(st.domains[1].domain, CoreDomain::ECore);
        assert_eq!(st.domains[0].policies, (0..12).collect::<Vec<_>>());
        assert_eq!(st.domains[0].hw_max_mhz, 4600);
        assert_eq!(st.domains[1].policies, (12..16).collect::<Vec<_>>());
        assert_eq!(st.domains[1].hw_max_mhz, 3400);

        let uniform = MockBackend::new_uniform_8t(AccessMode::ReadWrite);
        let st2 = read_hwp(&uniform).unwrap();
        assert!(!st2.is_hybrid);
        assert_eq!(st2.domains.len(), 1);
        assert_eq!(st2.domains[0].domain, CoreDomain::Unified);
        assert_eq!(st2.domains[0].policies, (0..8).collect::<Vec<_>>());
        assert_eq!(st2.domains[0].hw_max_mhz, 4200);
    }

    #[test]
    fn applies_epp_and_clamps_domain_frequencies_within_hw_bounds() {
        let mock = MockBackend::new_i5_13450hx(AccessMode::ReadWrite);
        apply_hwp(
            &mock,
            &HwpConfig {
                epp: Some("performance".to_string()),
                p_core_freq: Some(FreqBounds {
                    min_mhz: 400,
                    max_mhz: 5000,
                }),
                e_core_freq: Some(FreqBounds {
                    min_mhz: 1000,
                    max_mhz: 2800,
                }),
                global_freq: None,
            },
        )
        .unwrap();

        let st = read_hwp(&mock).unwrap();
        assert_eq!(st.domains[0].scaling_min_mhz, 800);
        assert_eq!(st.domains[0].scaling_max_mhz, 4600);
        assert_eq!(st.domains[0].epp.as_deref(), Some("performance"));
        assert_eq!(st.domains[1].scaling_min_mhz, 1000);
        assert_eq!(st.domains[1].scaling_max_mhz, 2800);
        assert_eq!(st.domains[1].epp.as_deref(), Some("performance"));
    }

    #[test]
    fn rejects_min_above_max_and_invalid_epp_before_writes() {
        let mock = MockBackend::new_i5_13450hx(AccessMode::ReadWrite);

        let bad_bounds = apply_hwp(
            &mock,
            &HwpConfig {
                epp: Some("performance".to_string()),
                p_core_freq: Some(FreqBounds {
                    min_mhz: 3000,
                    max_mhz: 2500,
                }),
                e_core_freq: None,
                global_freq: None,
            },
        );
        assert!(matches!(bad_bounds, Err(LinvoltError::SafetyViolation(_))));
        assert_eq!(
            read_hwp(&mock).unwrap().domains[0].epp.as_deref(),
            Some("balance_performance")
        );

        let blank_epp = apply_hwp(
            &mock,
            &HwpConfig {
                epp: Some("   ".to_string()),
                p_core_freq: None,
                e_core_freq: None,
                global_freq: None,
            },
        );
        assert!(matches!(blank_epp, Err(LinvoltError::InvalidConfig(_))));

        let bad_epp = apply_hwp(
            &mock,
            &HwpConfig {
                epp: Some("unknown_epp".to_string()),
                p_core_freq: None,
                e_core_freq: None,
                global_freq: Some(FreqBounds {
                    min_mhz: 1200,
                    max_mhz: 3000,
                }),
            },
        );
        assert!(matches!(bad_epp, Err(LinvoltError::InvalidConfig(_))));
        assert_eq!(read_hwp(&mock).unwrap().domains[0].scaling_min_mhz, 800);

        apply_hwp(
            &mock,
            &HwpConfig {
                epp: Some("128".to_string()),
                p_core_freq: None,
                e_core_freq: None,
                global_freq: None,
            },
        )
        .unwrap();
        assert_eq!(
            read_hwp(&mock).unwrap().domains[0].epp.as_deref(),
            Some("128")
        );
    }

    #[test]
    fn global_freq_applies_to_uniform_and_dry_run_records_plans() {
        let uniform = MockBackend::new_uniform_8t(AccessMode::ReadWrite);
        apply_hwp(
            &uniform,
            &HwpConfig {
                epp: None,
                p_core_freq: None,
                e_core_freq: None,
                global_freq: Some(FreqBounds {
                    min_mhz: 1200,
                    max_mhz: 3800,
                }),
            },
        )
        .unwrap();
        let st = read_hwp(&uniform).unwrap();
        assert_eq!(st.domains[0].scaling_min_mhz, 1200);
        assert_eq!(st.domains[0].scaling_max_mhz, 3800);

        let dry = MockBackend::new_uniform_8t(AccessMode::DryRun);
        apply_hwp(
            &dry,
            &HwpConfig {
                epp: Some("power".to_string()),
                p_core_freq: None,
                e_core_freq: None,
                global_freq: Some(FreqBounds {
                    min_mhz: 1000,
                    max_mhz: 3000,
                }),
            },
        )
        .unwrap();
        let (msr_plans, sysfs_plans) = dry.drain_dry_run_plans();
        assert!(msr_plans.is_empty());
        assert_eq!(sysfs_plans.len(), 24);
        let st_dry = read_hwp(&dry).unwrap();
        assert_eq!(st_dry.domains[0].scaling_min_mhz, 800);
        assert_eq!(
            st_dry.domains[0].epp.as_deref(),
            Some("balance_performance")
        );
    }

    #[test]
    fn raise_max_first_is_evaluated_per_policy() {
        let rw = MockBackend::new_uniform_8t(AccessMode::ReadWrite);
        // Set policy1's scaling_max_freq lower than target min_mhz (3000 MHz), while policy0 stays at 4200 MHz.
        rw.write_sysfs(
            "devices/system/cpu/cpufreq/policy1/scaling_max_freq",
            "2000000",
        )
        .unwrap();

        apply_hwp(
            &rw,
            &HwpConfig {
                epp: None,
                p_core_freq: None,
                e_core_freq: None,
                global_freq: Some(FreqBounds {
                    min_mhz: 3000,
                    max_mhz: 4000,
                }),
            },
        )
        .unwrap();

        // Check via DryRun on a backend with policy1 scaling_max_freq = 2000 MHz vs policy0 = 4200 MHz.
        let tmp = std::env::temp_dir().join("linvolt_test_hwp_per_policy_order");
        let _ = std::fs::remove_dir_all(&tmp);
        for (id, max_khz) in [(0u32, "4200000"), (1u32, "2000000")] {
            let dir = tmp.join(format!("devices/system/cpu/cpufreq/policy{id}"));
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("cpuinfo_min_freq"), "800000").unwrap();
            std::fs::write(dir.join("cpuinfo_max_freq"), "4200000").unwrap();
            std::fs::write(dir.join("scaling_min_freq"), "800000").unwrap();
            std::fs::write(dir.join("scaling_max_freq"), max_khz).unwrap();
        }
        let dry = crate::backend::linux::LinuxBackend::with_roots(
            tmp.clone(),
            tmp.join("no_dev_cpu"),
            AccessMode::DryRun,
        );
        apply_hwp(
            &dry,
            &HwpConfig {
                epp: None,
                p_core_freq: None,
                e_core_freq: None,
                global_freq: Some(FreqBounds {
                    min_mhz: 3000,
                    max_mhz: 4000,
                }),
            },
        )
        .unwrap();
        let (_, sysfs_plans) = dry.drain_dry_run_plans();
        let _ = std::fs::remove_dir_all(&tmp);

        assert_eq!(sysfs_plans.len(), 4);
        // policy0: 3000 <= 4200 -> min first, then max
        assert_eq!(
            sysfs_plans[0].path,
            "devices/system/cpu/cpufreq/policy0/scaling_min_freq"
        );
        assert_eq!(
            sysfs_plans[1].path,
            "devices/system/cpu/cpufreq/policy0/scaling_max_freq"
        );
        // policy1: 3000 > 2000 -> max first, then min
        assert_eq!(
            sysfs_plans[2].path,
            "devices/system/cpu/cpufreq/policy1/scaling_max_freq"
        );
        assert_eq!(
            sysfs_plans[3].path,
            "devices/system/cpu/cpufreq/policy1/scaling_min_freq"
        );
    }
}
