//! TOML profile configuration, hardware baseline capture, validation, and profile application.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::backend::{AccessMode, HardwareBackend, MsrWritePlan, SysfsWritePlan};
use crate::error::LinvoltError;
use crate::fivr::{apply_plane, encode_offset_mv, ApplyPlaneResult, VoltagePlane};
use crate::hwp::{apply_hwp, read_hwp, CoreDomain, FreqBounds, HwpConfig, HwpState};
use crate::thermal::{
    apply_thermal, read_thermal, ThermalConfig, ThermalState, MAX_PROCHOT_OFFSET_C,
};
use crate::tpl::{
    apply_mmio_limits, apply_msr_610_rmw, apply_tpl, read_tpl, PowerLimit, RaplUnits, TplConfig,
    TplState, MAX_POWER_WATTS, MIN_POWER_WATTS, MSR_PKG_POWER_LIMIT, MSR_RAPL_POWER_UNIT,
};

/// Current configuration schema version.
pub const CONFIG_SCHEMA_VERSION: u32 = 1;

/// Top-level `linvolt` TOML configuration.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub schema_version: u32,
    pub enforce_interval_secs: u64,
    pub confirm_timeout_secs: u64,
    pub ac_profile: String,
    pub battery_profile: String,
    pub profiles: BTreeMap<String, Profile>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            schema_version: CONFIG_SCHEMA_VERSION,
            enforce_interval_secs: 5,
            confirm_timeout_secs: 15,
            ac_profile: "Performance".to_string(),
            battery_profile: "Battery".to_string(),
            profiles: BTreeMap::new(),
        }
    }
}

/// Named hardware tuning profile (`None` fields fall back to [`HardwareBaseline`]).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct Profile {
    pub fivr: BTreeMap<VoltagePlane, f64>,
    pub tpl: Option<TplConfig>,
    pub thermal: Option<ThermalConfig>,
    pub hwp: Option<HwpConfig>,
}

/// Captured hardware baseline state used when resolving partial profiles.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HardwareBaseline {
    pub tpl: TplState,
    pub thermal: ThermalState,
    pub hwp: HwpState,
}

/// Fully resolved profile ready to be applied to a [`HardwareBackend`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ResolvedProfile {
    pub fivr: BTreeMap<VoltagePlane, f64>,
    pub tpl: TplConfig,
    pub thermal: ThermalConfig,
    pub hwp: HwpConfig,
    #[serde(default)]
    pub tpl_is_baseline: bool,
    #[serde(default)]
    pub thermal_is_baseline: bool,
    #[serde(default)]
    pub baseline_mmio_pl1_w: Option<f64>,
    #[serde(default)]
    pub baseline_mmio_pl2_w: Option<f64>,
}

/// Outcome of applying a [`ResolvedProfile`] to a [`HardwareBackend`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ApplyReport {
    pub fivr: Vec<ApplyPlaneResult>,
    pub msr_plans: Vec<MsrWritePlan>,
    pub sysfs_plans: Vec<SysfsWritePlan>,
}

fn zero_fivr_map() -> BTreeMap<VoltagePlane, f64> {
    VoltagePlane::ALL.into_iter().map(|p| (p, 0.0)).collect()
}

fn validate_power_limit(limit: &PowerLimit, label: &str) -> Result<(), LinvoltError> {
    if !limit.watts.is_finite() || !(MIN_POWER_WATTS..=MAX_POWER_WATTS).contains(&limit.watts) {
        return Err(LinvoltError::SafetyViolation(format!(
            "{label} power {} W outside allowed range [{MIN_POWER_WATTS}, {MAX_POWER_WATTS}] W",
            limit.watts
        )));
    }
    if !limit.tau_secs.is_finite() || limit.tau_secs <= 0.0 {
        return Err(LinvoltError::SafetyViolation(format!(
            "{label} time window {} s must be finite and > 0",
            limit.tau_secs
        )));
    }
    Ok(())
}

fn validate_freq_bounds(bounds: FreqBounds, label: &str) -> Result<(), LinvoltError> {
    if bounds.min_mhz > bounds.max_mhz {
        return Err(LinvoltError::SafetyViolation(format!(
            "{label}: min_mhz ({}) exceeds max_mhz ({})",
            bounds.min_mhz, bounds.max_mhz
        )));
    }
    Ok(())
}

fn validate_fivr_map(fivr: &BTreeMap<VoltagePlane, f64>) -> Result<(), LinvoltError> {
    for &mv in fivr.values() {
        let _ = encode_offset_mv(mv)?;
    }
    Ok(())
}

fn validate_tpl_config(tpl: &TplConfig, context: &str) -> Result<(), LinvoltError> {
    if let Some(pl1) = &tpl.pl1 {
        validate_power_limit(pl1, &format!("{context} PL1"))?;
    }
    if let Some(pl2) = &tpl.pl2 {
        validate_power_limit(pl2, &format!("{context} PL2"))?;
    }
    Ok(())
}

fn validate_thermal_config(thermal: &ThermalConfig, context: &str) -> Result<(), LinvoltError> {
    if let Some(offset) = thermal.prochot_offset_c {
        if offset > MAX_PROCHOT_OFFSET_C {
            return Err(LinvoltError::SafetyViolation(format!(
                "{context} PROCHOT offset {offset} °C exceeds maximum allowed {MAX_PROCHOT_OFFSET_C} °C"
            )));
        }
    }
    Ok(())
}

fn validate_hwp_config(hwp: &HwpConfig, context: &str) -> Result<(), LinvoltError> {
    if let Some(epp) = &hwp.epp {
        if epp.trim().is_empty() {
            return Err(LinvoltError::InvalidConfig(format!(
                "{context} EPP cannot be blank"
            )));
        }
    }
    if let Some(bounds) = hwp.p_core_freq {
        validate_freq_bounds(bounds, &format!("{context} p_core_freq"))?;
    }
    if let Some(bounds) = hwp.e_core_freq {
        validate_freq_bounds(bounds, &format!("{context} e_core_freq"))?;
    }
    if let Some(bounds) = hwp.global_freq {
        validate_freq_bounds(bounds, &format!("{context} global_freq"))?;
    }
    Ok(())
}

impl Config {
    /// Builds the default configuration containing `Default`, `Performance`, `Balanced`, and `Battery` profiles.
    pub fn default_builtin() -> Self {
        let mut profiles = BTreeMap::new();

        profiles.insert(
            "Default".to_string(),
            Profile {
                fivr: zero_fivr_map(),
                tpl: None,
                thermal: None,
                hwp: None,
            },
        );

        profiles.insert(
            "Balanced".to_string(),
            Profile {
                fivr: zero_fivr_map(),
                tpl: None,
                thermal: Some(ThermalConfig {
                    bd_prochot_enabled: Some(true),
                    prochot_offset_c: None,
                    turbo_disabled: Some(false),
                }),
                hwp: Some(HwpConfig {
                    epp: Some("balance_performance".to_string()),
                    p_core_freq: None,
                    e_core_freq: None,
                    global_freq: None,
                }),
            },
        );

        let mut perf_fivr = zero_fivr_map();
        perf_fivr.insert(VoltagePlane::Core, -50.0);
        perf_fivr.insert(VoltagePlane::Cache, -40.0);
        profiles.insert(
            "Performance".to_string(),
            Profile {
                fivr: perf_fivr,
                tpl: Some(TplConfig {
                    pl1: Some(PowerLimit {
                        watts: 75.0,
                        tau_secs: 28.0,
                        enabled: true,
                        clamped: true,
                    }),
                    pl2: Some(PowerLimit {
                        watts: 157.0,
                        tau_secs: 0.00244,
                        enabled: true,
                        clamped: false,
                    }),
                    sync_mmio: true,
                    allow_lock: false,
                }),
                thermal: Some(ThermalConfig {
                    bd_prochot_enabled: Some(true),
                    prochot_offset_c: None,
                    turbo_disabled: Some(false),
                }),
                hwp: Some(HwpConfig {
                    epp: Some("performance".to_string()),
                    p_core_freq: None,
                    e_core_freq: None,
                    global_freq: None,
                }),
            },
        );

        profiles.insert(
            "Battery".to_string(),
            Profile {
                fivr: zero_fivr_map(),
                tpl: Some(TplConfig {
                    pl1: Some(PowerLimit {
                        watts: 25.0,
                        tau_secs: 28.0,
                        enabled: true,
                        clamped: true,
                    }),
                    pl2: Some(PowerLimit {
                        watts: 45.0,
                        tau_secs: 0.00244,
                        enabled: true,
                        clamped: true,
                    }),
                    sync_mmio: true,
                    allow_lock: false,
                }),
                thermal: Some(ThermalConfig {
                    bd_prochot_enabled: Some(true),
                    prochot_offset_c: None,
                    turbo_disabled: Some(false),
                }),
                hwp: Some(HwpConfig {
                    epp: Some("balance_power".to_string()),
                    p_core_freq: None,
                    e_core_freq: None,
                    global_freq: None,
                }),
            },
        );

        Self {
            schema_version: CONFIG_SCHEMA_VERSION,
            enforce_interval_secs: 5,
            confirm_timeout_secs: 15,
            ac_profile: "Balanced".to_string(),
            battery_profile: "Battery".to_string(),
            profiles,
        }
    }

    /// Validates schema version, profile references, and all hardware safety bounds.
    pub fn validate(&self) -> Result<(), LinvoltError> {
        if self.schema_version != CONFIG_SCHEMA_VERSION {
            return Err(LinvoltError::InvalidConfig(format!(
                "unsupported schema_version {}; expected {CONFIG_SCHEMA_VERSION}",
                self.schema_version
            )));
        }

        if !self.profiles.contains_key(&self.ac_profile) {
            return Err(LinvoltError::InvalidConfig(format!(
                "ac_profile '{}' does not exist in profiles",
                self.ac_profile
            )));
        }

        if !self.profiles.contains_key(&self.battery_profile) {
            return Err(LinvoltError::InvalidConfig(format!(
                "battery_profile '{}' does not exist in profiles",
                self.battery_profile
            )));
        }

        for (name, profile) in &self.profiles {
            let context = format!("profile '{name}'");
            validate_fivr_map(&profile.fivr)?;
            if let Some(tpl) = &profile.tpl {
                validate_tpl_config(tpl, &context)?;
            }
            if let Some(thermal) = &profile.thermal {
                validate_thermal_config(thermal, &context)?;
            }
            if let Some(hwp) = &profile.hwp {
                validate_hwp_config(hwp, &context)?;
            }
        }

        Ok(())
    }
}

impl HardwareBaseline {
    /// Reads the current TPL, thermal, and HWP hardware state without performing any writes.
    pub fn capture(backend: &dyn HardwareBackend) -> Result<Self, LinvoltError> {
        Ok(Self {
            tpl: read_tpl(backend)?,
            thermal: read_thermal(backend)?,
            hwp: read_hwp(backend)?,
        })
    }
}

fn baseline_epp(baseline: &HardwareBaseline) -> Option<String> {
    baseline
        .hwp
        .domains
        .iter()
        .find_map(|domain| domain.epp.clone())
}

fn baseline_freq(baseline: &HardwareBaseline, target: CoreDomain) -> Option<FreqBounds> {
    baseline
        .hwp
        .domains
        .iter()
        .find(|domain| domain.domain == target)
        .map(|domain| FreqBounds {
            min_mhz: domain.scaling_min_mhz,
            max_mhz: domain.scaling_max_mhz,
        })
}

impl Profile {
    /// Resolves omitted profile fields against `baseline`.
    pub fn resolve_with_baseline(&self, baseline: &HardwareBaseline) -> ResolvedProfile {
        let (tpl, baseline_mmio_pl1_w, baseline_mmio_pl2_w) = match &self.tpl {
            Some(cfg) => (
                TplConfig {
                    pl1: cfg.pl1.clone().or_else(|| Some(baseline.tpl.pl1.clone())),
                    pl2: cfg.pl2.clone().or_else(|| Some(baseline.tpl.pl2.clone())),
                    sync_mmio: cfg.sync_mmio,
                    allow_lock: cfg.allow_lock,
                },
                None,
                None,
            ),
            None => (
                TplConfig {
                    pl1: Some(baseline.tpl.pl1.clone()),
                    pl2: Some(baseline.tpl.pl2.clone()),
                    // Never blindly mirror MSR limits into MMIO when restoring baseline;
                    // OEM EC/MMIO limits (e.g., 55 W vs 95 W MSR) are restored separately.
                    sync_mmio: false,
                    allow_lock: false,
                },
                baseline.tpl.mmio_pl1_w,
                baseline.tpl.mmio_pl2_w,
            ),
        };

        let thermal = match &self.thermal {
            Some(cfg) => ThermalConfig {
                bd_prochot_enabled: cfg
                    .bd_prochot_enabled
                    .or(Some(baseline.thermal.bd_prochot_enabled)),
                prochot_offset_c: cfg
                    .prochot_offset_c
                    .or(Some(baseline.thermal.prochot_offset_c)),
                turbo_disabled: cfg.turbo_disabled.or(Some(baseline.thermal.turbo_disabled)),
            },
            None => ThermalConfig {
                bd_prochot_enabled: Some(baseline.thermal.bd_prochot_enabled),
                prochot_offset_c: Some(baseline.thermal.prochot_offset_c),
                turbo_disabled: Some(baseline.thermal.turbo_disabled),
            },
        };

        let hwp = match &self.hwp {
            Some(cfg) => {
                let epp = cfg.epp.clone().or_else(|| baseline_epp(baseline));
                if cfg.global_freq.is_some() {
                    HwpConfig {
                        epp,
                        p_core_freq: cfg.p_core_freq,
                        e_core_freq: cfg.e_core_freq,
                        global_freq: cfg.global_freq,
                    }
                } else {
                    HwpConfig {
                        epp,
                        p_core_freq: cfg
                            .p_core_freq
                            .or_else(|| baseline_freq(baseline, CoreDomain::PCore)),
                        e_core_freq: cfg
                            .e_core_freq
                            .or_else(|| baseline_freq(baseline, CoreDomain::ECore)),
                        global_freq: if baseline.hwp.is_hybrid {
                            None
                        } else {
                            baseline_freq(baseline, CoreDomain::Unified)
                        },
                    }
                }
            }
            None => HwpConfig {
                epp: baseline_epp(baseline),
                p_core_freq: baseline_freq(baseline, CoreDomain::PCore),
                e_core_freq: baseline_freq(baseline, CoreDomain::ECore),
                global_freq: if baseline.hwp.is_hybrid {
                    None
                } else {
                    baseline_freq(baseline, CoreDomain::Unified)
                },
            },
        };

        let mut fivr = zero_fivr_map();
        for (&plane, &mv) in &self.fivr {
            fivr.insert(plane, mv);
        }

        ResolvedProfile {
            fivr,
            tpl,
            thermal,
            hwp,
            tpl_is_baseline: self.tpl.is_none(),
            thermal_is_baseline: self.thermal.is_none(),
            baseline_mmio_pl1_w,
            baseline_mmio_pl2_w,
        }
    }
}

fn is_valid_power_limit(limit: &PowerLimit) -> bool {
    limit.watts.is_finite()
        && (MIN_POWER_WATTS..=MAX_POWER_WATTS).contains(&limit.watts)
        && limit.tau_secs.is_finite()
        && limit.tau_secs > 0.0
}

fn power_limit_matches(a: &PowerLimit, b: &PowerLimit) -> bool {
    (a.watts - b.watts).abs() < 1e-6
        && (a.tau_secs - b.tau_secs).abs() < 1e-9
        && a.enabled == b.enabled
        && a.clamped == b.clamped
}

fn plan_tpl_apply(
    backend: &dyn HardwareBackend,
    resolved: &ResolvedProfile,
    allow_lock: bool,
) -> Result<Option<TplConfig>, LinvoltError> {
    if !resolved.tpl_is_baseline {
        let mut tpl_cfg = resolved.tpl.clone();
        tpl_cfg.allow_lock = allow_lock;
        return Ok(Some(tpl_cfg));
    }

    let current = read_tpl(backend)?;
    if current.locked {
        return Ok(None);
    }

    let pl1_matches = resolved
        .tpl
        .pl1
        .as_ref()
        .is_some_and(|target| power_limit_matches(&current.pl1, target));
    let pl2_matches = resolved
        .tpl
        .pl2
        .as_ref()
        .is_some_and(|target| power_limit_matches(&current.pl2, target));
    if pl1_matches && pl2_matches {
        return Ok(None);
    }

    let pl1 = resolved.tpl.pl1.clone().filter(is_valid_power_limit);
    let pl2 = resolved.tpl.pl2.clone().filter(is_valid_power_limit);
    if pl1.is_none() && pl2.is_none() {
        return Ok(None);
    }

    Ok(Some(TplConfig {
        pl1,
        pl2,
        sync_mmio: resolved.tpl.sync_mmio,
        allow_lock,
    }))
}

fn plan_baseline_mmio_restore(
    backend: &dyn HardwareBackend,
    resolved: &ResolvedProfile,
) -> Result<(Option<f64>, Option<f64>), LinvoltError> {
    if !resolved.tpl_is_baseline {
        return Ok((None, None));
    }

    let current = read_tpl(backend)?;
    let pick_restore = |curr: Option<f64>, target: Option<f64>| -> Option<f64> {
        let tgt = target?;
        if !tgt.is_finite() || !(MIN_POWER_WATTS..=MAX_POWER_WATTS).contains(&tgt) {
            return None;
        }
        match curr {
            Some(c) if (c - tgt).abs() > 0.25 => Some(tgt),
            _ => None,
        }
    };

    Ok((
        pick_restore(current.mmio_pl1_w, resolved.baseline_mmio_pl1_w),
        pick_restore(current.mmio_pl2_w, resolved.baseline_mmio_pl2_w),
    ))
}

fn should_apply_thermal(
    backend: &dyn HardwareBackend,
    resolved: &ResolvedProfile,
) -> Result<bool, LinvoltError> {
    if !resolved.thermal_is_baseline {
        return Ok(true);
    }

    let current = read_thermal(backend)?;
    let matches = resolved.thermal.bd_prochot_enabled == Some(current.bd_prochot_enabled)
        && resolved.thermal.prochot_offset_c == Some(current.prochot_offset_c)
        && resolved.thermal.turbo_disabled == Some(current.turbo_disabled);
    Ok(!matches)
}

fn prevalidate_resolved_profile(
    backend: &dyn HardwareBackend,
    resolved: &ResolvedProfile,
    tpl_cfg: Option<&TplConfig>,
    apply_thermal_needed: bool,
) -> Result<(), LinvoltError> {
    validate_fivr_map(&resolved.fivr)?;
    if let Some(cfg) = tpl_cfg {
        validate_tpl_config(cfg, "resolved profile")?;
    }
    if apply_thermal_needed {
        validate_thermal_config(&resolved.thermal, "resolved profile")?;
    }
    validate_hwp_config(&resolved.hwp, "resolved profile")?;

    if let Some(cfg) = tpl_cfg {
        let msr_606 = backend.read_msr(0, MSR_RAPL_POWER_UNIT)?;
        let msr_610 = backend.read_msr(0, MSR_PKG_POWER_LIMIT)?;
        let units = RaplUnits::decode(msr_606);
        let _ = apply_msr_610_rmw(msr_610, &units, cfg)?;
    }

    if let Some(epp) = resolved.hwp.epp.as_deref().map(str::trim) {
        let state = read_hwp(backend)?;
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

    Ok(())
}

/// Applies all domains of `resolved` to `backend`, keeping lock bits disabled unless `allow_lock` is `true`.
pub fn apply_resolved_profile(
    backend: &dyn HardwareBackend,
    resolved: &ResolvedProfile,
    allow_lock: bool,
) -> Result<ApplyReport, LinvoltError> {
    let tpl_cfg = plan_tpl_apply(backend, resolved, allow_lock)?;
    let (restore_mmio_pl1, restore_mmio_pl2) = plan_baseline_mmio_restore(backend, resolved)?;
    let apply_thermal_needed = should_apply_thermal(backend, resolved)?;

    prevalidate_resolved_profile(backend, resolved, tpl_cfg.as_ref(), apply_thermal_needed)?;

    let mut fivr = Vec::with_capacity(resolved.fivr.len());
    for (&plane, &mv) in &resolved.fivr {
        fivr.push(apply_plane(backend, plane, mv)?);
    }

    if let Some(cfg) = &tpl_cfg {
        apply_tpl(backend, cfg)?;
    }
    if restore_mmio_pl1.is_some() || restore_mmio_pl2.is_some() {
        apply_mmio_limits(backend, restore_mmio_pl1, restore_mmio_pl2)?;
    }
    if apply_thermal_needed {
        apply_thermal(backend, &resolved.thermal)?;
    }
    apply_hwp(backend, &resolved.hwp)?;

    let (msr_plans, sysfs_plans) = if backend.access_mode() == AccessMode::DryRun {
        backend.drain_dry_run_plans()
    } else {
        (Vec::new(), Vec::new())
    };

    Ok(ApplyReport {
        fivr,
        msr_plans,
        sysfs_plans,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::mock::MockBackend;

    #[test]
    fn toml_roundtrip_and_baseline_fallback() {
        let cfg = Config::default_builtin();
        cfg.validate().unwrap();
        let s = toml::to_string_pretty(&cfg).unwrap();
        let parsed: Config = toml::from_str(&s).unwrap();
        assert_eq!(parsed.schema_version, 1);
        assert!(parsed.profiles.contains_key("Default"));
        assert!(parsed.profiles.contains_key("Performance"));
        assert!(parsed.profiles.contains_key("Balanced"));
        assert!(parsed.profiles.contains_key("Battery"));

        let mock = MockBackend::new_i5_13450hx(AccessMode::ReadOnly);
        let baseline = HardwareBaseline::capture(&mock).unwrap();
        let resolved = parsed.profiles["Default"].resolve_with_baseline(&baseline);
        assert_eq!(resolved.fivr[&VoltagePlane::Core], 0.0);
        assert!((resolved.tpl.pl1.unwrap().watts - baseline.tpl.pl1.watts).abs() < 0.01);
    }

    #[test]
    fn validate_rejects_positive_fivr_and_missing_referenced_profiles() {
        let mut bad_fivr = Config::default_builtin();
        bad_fivr
            .profiles
            .get_mut("Default")
            .unwrap()
            .fivr
            .insert(VoltagePlane::Core, 10.0);
        assert!(matches!(
            bad_fivr.validate(),
            Err(LinvoltError::SafetyViolation(_))
        ));

        let mut missing_ac = Config::default_builtin();
        missing_ac.ac_profile = "NonExistent".to_string();
        assert!(matches!(
            missing_ac.validate(),
            Err(LinvoltError::InvalidConfig(_))
        ));

        let mut missing_bat = Config::default_builtin();
        missing_bat.battery_profile = "NonExistent".to_string();
        assert!(matches!(
            missing_bat.validate(),
            Err(LinvoltError::InvalidConfig(_))
        ));
    }

    #[test]
    fn apply_resolved_profile_handles_dry_run_and_read_only_and_lock_opt_in() {
        let cfg = Config::default_builtin();
        let ro = MockBackend::new_i5_13450hx(AccessMode::ReadOnly);
        let baseline = HardwareBaseline::capture(&ro).unwrap();
        let perf = cfg.profiles["Performance"].resolve_with_baseline(&baseline);

        assert!(matches!(
            apply_resolved_profile(&ro, &perf, false),
            Err(LinvoltError::ReadOnlyMode)
        ));

        let dry = MockBackend::new_i5_13450hx(AccessMode::DryRun);
        let report = apply_resolved_profile(&dry, &perf, false).unwrap();
        assert!(report.msr_plans.iter().any(|p| p.register == 0x150));
        assert!(report.msr_plans.iter().any(|p| p.register == 0x610));
        assert!(!report.sysfs_plans.is_empty());

        let rw = MockBackend::new_i5_13450hx(AccessMode::ReadWrite);
        let _ = apply_resolved_profile(&rw, &perf, false).unwrap();
        let msr_610 = rw.read_msr(0, crate::tpl::MSR_PKG_POWER_LIMIT).unwrap();
        assert_eq!(msr_610 & (1 << 63), 0);

        let _ = apply_resolved_profile(&rw, &perf, true).unwrap();
        let msr_610_locked = rw.read_msr(0, crate::tpl::MSR_PKG_POWER_LIMIT).unwrap();
        assert_ne!(msr_610_locked & (1 << 63), 0);
    }

    #[test]
    fn partial_profile_preserves_global_freq_and_falls_back_missing_tpl_half() {
        let mock = MockBackend::new_i5_13450hx(AccessMode::DryRun);
        let baseline = HardwareBaseline::capture(&mock).unwrap();

        let partial = Profile {
            fivr: BTreeMap::new(),
            tpl: Some(TplConfig {
                pl1: Some(PowerLimit {
                    watts: 45.0,
                    tau_secs: 28.0,
                    enabled: true,
                    clamped: true,
                }),
                pl2: None,
                sync_mmio: true,
                allow_lock: false,
            }),
            thermal: None,
            hwp: Some(HwpConfig {
                epp: None,
                p_core_freq: None,
                e_core_freq: None,
                global_freq: Some(FreqBounds {
                    min_mhz: 800,
                    max_mhz: 3200,
                }),
            }),
        };

        let resolved = partial.resolve_with_baseline(&baseline);
        assert!((resolved.tpl.pl1.as_ref().unwrap().watts - 45.0).abs() < 0.01);
        assert!((resolved.tpl.pl2.as_ref().unwrap().watts - baseline.tpl.pl2.watts).abs() < 0.01);
        assert!(resolved.hwp.p_core_freq.is_none());
        assert!(resolved.hwp.e_core_freq.is_none());
        assert_eq!(
            resolved.hwp.global_freq,
            Some(FreqBounds {
                min_mhz: 800,
                max_mhz: 3200,
            })
        );
    }

    #[test]
    fn allow_lock_false_overrides_toml_tpl_allow_lock_true() {
        let rw = MockBackend::new_i5_13450hx(AccessMode::ReadWrite);
        let baseline = HardwareBaseline::capture(&rw).unwrap();
        let mut resolved =
            Config::default_builtin().profiles["Performance"].resolve_with_baseline(&baseline);
        resolved.tpl.allow_lock = true;

        let _ = apply_resolved_profile(&rw, &resolved, false).unwrap();
        let msr_610 = rw.read_msr(0, MSR_PKG_POWER_LIMIT).unwrap();
        assert_eq!(msr_610 & (1 << 63), 0);
    }

    #[test]
    fn apply_resolved_profile_prevalidates_all_domains_before_any_hardware_write() {
        let rw = MockBackend::new_i5_13450hx(AccessMode::ReadWrite);
        let baseline = HardwareBaseline::capture(&rw).unwrap();

        let mut bad_thermal =
            Config::default_builtin().profiles["Performance"].resolve_with_baseline(&baseline);
        bad_thermal.thermal.prochot_offset_c = Some(100);
        assert!(matches!(
            apply_resolved_profile(&rw, &bad_thermal, false),
            Err(LinvoltError::SafetyViolation(_))
        ));
        assert_eq!(
            crate::fivr::read_plane(&rw, VoltagePlane::Core)
                .unwrap()
                .offset_mv,
            0.0
        );

        let mut bad_fivr =
            Config::default_builtin().profiles["Performance"].resolve_with_baseline(&baseline);
        bad_fivr.fivr.insert(VoltagePlane::Uncore, 10.0);
        assert!(matches!(
            apply_resolved_profile(&rw, &bad_fivr, false),
            Err(LinvoltError::SafetyViolation(_))
        ));
        assert_eq!(
            crate::fivr::read_plane(&rw, VoltagePlane::Core)
                .unwrap()
                .offset_mv,
            0.0
        );

        let mut bad_epp =
            Config::default_builtin().profiles["Performance"].resolve_with_baseline(&baseline);
        bad_epp.hwp.epp = Some("invalid_epp_value".to_string());
        assert!(matches!(
            apply_resolved_profile(&rw, &bad_epp, false),
            Err(LinvoltError::InvalidConfig(_))
        ));
        assert_eq!(
            crate::fivr::read_plane(&rw, VoltagePlane::Core)
                .unwrap()
                .offset_mv,
            0.0
        );
    }

    #[test]
    fn omitted_fivr_planes_reset_to_zero_on_resolve() {
        let rw = MockBackend::new_i5_13450hx(AccessMode::ReadWrite);
        let baseline = HardwareBaseline::capture(&rw).unwrap();

        let mut fivr = BTreeMap::new();
        fivr.insert(VoltagePlane::Core, -60.0);
        let partial = Profile {
            fivr,
            ..Profile::default()
        };

        let resolved = partial.resolve_with_baseline(&baseline);
        assert_eq!(resolved.fivr[&VoltagePlane::Core], -60.0);
        assert_eq!(resolved.fivr[&VoltagePlane::Gpu], 0.0);
        assert_eq!(resolved.fivr[&VoltagePlane::Cache], 0.0);
        assert_eq!(resolved.fivr[&VoltagePlane::Uncore], 0.0);
        assert_eq!(resolved.fivr[&VoltagePlane::AnalogIo], 0.0);
    }

    #[test]
    fn minimal_handwritten_toml_parses_with_defaults() {
        let raw = r#"
[profiles.MyProfile.tpl.pl1]
watts = 55.0
tau_secs = 28.0
enabled = true
clamped = true
"#;
        let parsed: Config = toml::from_str(raw).unwrap();
        assert_eq!(parsed.schema_version, 1);
        assert_eq!(parsed.enforce_interval_secs, 5);
        assert_eq!(parsed.confirm_timeout_secs, 15);
        assert_eq!(parsed.ac_profile, "Performance");
        assert_eq!(parsed.battery_profile, "Battery");

        let tpl = parsed.profiles["MyProfile"].tpl.as_ref().unwrap();
        assert!(!tpl.sync_mmio);
        assert!(!tpl.allow_lock);
        assert!((tpl.pl1.as_ref().unwrap().watts - 55.0).abs() < 1e-6);
        assert!(tpl.pl2.is_none());
    }

    #[test]
    fn default_profile_applies_and_resets_fivr_when_factory_610_is_locked_or_out_of_bounds() {
        let cfg = Config::default_builtin();

        // Case 1: Factory MSR 0x610 locked (bit 63 = 1)
        let locked_rw = MockBackend::new_i5_13450hx(AccessMode::ReadWrite);
        let orig_610 = locked_rw.read_msr(0, MSR_PKG_POWER_LIMIT).unwrap();
        locked_rw.set_msr(MSR_PKG_POWER_LIMIT, orig_610 | (1u64 << 63));
        crate::fivr::apply_plane(&locked_rw, VoltagePlane::Core, -50.0).unwrap();

        let locked_baseline = HardwareBaseline::capture(&locked_rw).unwrap();
        let default_resolved = cfg.profiles["Default"].resolve_with_baseline(&locked_baseline);
        apply_resolved_profile(&locked_rw, &default_resolved, false).unwrap();
        assert_eq!(
            crate::fivr::read_plane(&locked_rw, VoltagePlane::Core)
                .unwrap()
                .offset_mv,
            0.0
        );

        // Case 2: Factory MSR 0x610 PL2 > 300 W (4095 W: 4095 / 0.125 = 32760 = 0x7FF8)
        let oob_rw = MockBackend::new_i5_13450hx(AccessMode::ReadWrite);
        let oob_pl2_half: u64 = 0x7FF8 | (1 << 15) | (0x21 << 17);
        let oob_610 = (orig_610 & 0xFFFF_FFFF) | (oob_pl2_half << 32);
        oob_rw.set_msr(MSR_PKG_POWER_LIMIT, oob_610);
        crate::fivr::apply_plane(&oob_rw, VoltagePlane::Cache, -40.0).unwrap();

        let oob_baseline = HardwareBaseline::capture(&oob_rw).unwrap();
        assert!(oob_baseline.tpl.pl2.watts > MAX_POWER_WATTS);
        let oob_default = cfg.profiles["Default"].resolve_with_baseline(&oob_baseline);
        apply_resolved_profile(&oob_rw, &oob_default, false).unwrap();
        assert_eq!(
            crate::fivr::read_plane(&oob_rw, VoltagePlane::Cache)
                .unwrap()
                .offset_mv,
            0.0
        );
    }

    #[test]
    fn switching_from_custom_tpl_back_to_default_restores_unlocked_baseline() {
        let rw = MockBackend::new_i5_13450hx(AccessMode::ReadWrite);
        let baseline = HardwareBaseline::capture(&rw).unwrap();
        let cfg = Config::default_builtin();

        let perf_resolved = cfg.profiles["Performance"].resolve_with_baseline(&baseline);
        apply_resolved_profile(&rw, &perf_resolved, false).unwrap();
        assert!((read_tpl(&rw).unwrap().pl1.watts - 75.0).abs() < 0.2);

        let default_resolved = cfg.profiles["Default"].resolve_with_baseline(&baseline);
        apply_resolved_profile(&rw, &default_resolved, false).unwrap();
        assert!((read_tpl(&rw).unwrap().pl1.watts - baseline.tpl.pl1.watts).abs() < 0.2);
        assert!((read_tpl(&rw).unwrap().pl2.watts - baseline.tpl.pl2.watts).abs() < 0.2);
    }

    #[test]
    fn default_and_balanced_succeed_when_no_turbo_sysfs_is_absent() {
        let rw = MockBackend::new_i5_13450hx(AccessMode::ReadWrite);
        rw.remove_sysfs("devices/system/cpu/intel_pstate/no_turbo");

        let baseline = HardwareBaseline::capture(&rw).unwrap();
        let cfg = Config::default_builtin();

        let default_resolved = cfg.profiles["Default"].resolve_with_baseline(&baseline);
        apply_resolved_profile(&rw, &default_resolved, false).unwrap();

        let balanced_resolved = cfg.profiles["Balanced"].resolve_with_baseline(&baseline);
        apply_resolved_profile(&rw, &balanced_resolved, false).unwrap();
    }

    #[test]
    fn validate_checks_schema_version_tpl_thermal_and_hwp_bounds() {
        let mut bad_schema = Config::default_builtin();
        bad_schema.schema_version = 99;
        assert!(matches!(
            bad_schema.validate(),
            Err(LinvoltError::InvalidConfig(_))
        ));

        for bad_watts in [4.9, 300.1, f64::NAN] {
            let mut bad_tpl_watts = Config::default_builtin();
            bad_tpl_watts
                .profiles
                .get_mut("Performance")
                .unwrap()
                .tpl
                .as_mut()
                .unwrap()
                .pl1
                .as_mut()
                .unwrap()
                .watts = bad_watts;
            assert!(matches!(
                bad_tpl_watts.validate(),
                Err(LinvoltError::SafetyViolation(_))
            ));
        }

        for bad_tau in [0.0, -1.0, f64::INFINITY] {
            let mut bad_tpl_tau = Config::default_builtin();
            bad_tpl_tau
                .profiles
                .get_mut("Performance")
                .unwrap()
                .tpl
                .as_mut()
                .unwrap()
                .pl2
                .as_mut()
                .unwrap()
                .tau_secs = bad_tau;
            assert!(matches!(
                bad_tpl_tau.validate(),
                Err(LinvoltError::SafetyViolation(_))
            ));
        }

        let mut bad_prochot = Config::default_builtin();
        bad_prochot
            .profiles
            .get_mut("Balanced")
            .unwrap()
            .thermal
            .as_mut()
            .unwrap()
            .prochot_offset_c = Some(64);
        assert!(matches!(
            bad_prochot.validate(),
            Err(LinvoltError::SafetyViolation(_))
        ));

        let mut blank_epp = Config::default_builtin();
        blank_epp
            .profiles
            .get_mut("Balanced")
            .unwrap()
            .hwp
            .as_mut()
            .unwrap()
            .epp = Some("   ".to_string());
        assert!(matches!(
            blank_epp.validate(),
            Err(LinvoltError::InvalidConfig(_))
        ));

        let mut bad_freq = Config::default_builtin();
        bad_freq
            .profiles
            .get_mut("Balanced")
            .unwrap()
            .hwp
            .as_mut()
            .unwrap()
            .p_core_freq = Some(FreqBounds {
            min_mhz: 3500,
            max_mhz: 2000,
        });
        assert!(matches!(
            bad_freq.validate(),
            Err(LinvoltError::SafetyViolation(_))
        ));
    }

    #[test]
    fn default_restore_preserves_factory_mmio_and_builtin_profiles_preserve_prochot_offset() {
        let rw = MockBackend::new_i5_13450hx(AccessMode::ReadWrite);
        // Simulate OEM laptop firmware state where MSR PL1 = 95 W, MMIO PL1 = 55 W,
        // and factory PROCHOT offset = 3 C (effective TjMax 97 C).
        apply_tpl(
            &rw,
            &TplConfig {
                pl1: Some(PowerLimit {
                    watts: 95.0,
                    tau_secs: 56.0,
                    enabled: true,
                    clamped: true,
                }),
                pl2: None,
                sync_mmio: false,
                allow_lock: false,
            },
        )
        .unwrap();
        apply_thermal(
            &rw,
            &ThermalConfig {
                bd_prochot_enabled: Some(true),
                prochot_offset_c: Some(3),
                turbo_disabled: Some(false),
            },
        )
        .unwrap();

        let baseline = HardwareBaseline::capture(&rw).unwrap();
        assert!((baseline.tpl.pl1.watts - 95.0).abs() < 0.25);
        assert_eq!(baseline.tpl.mmio_pl1_w, Some(55.0));
        assert_eq!(baseline.thermal.prochot_offset_c, 3);

        // Apply custom TPL with sync_mmio=true lowering both MSR and MMIO PL1 to 50 W.
        let custom = Profile {
            fivr: BTreeMap::from([(VoltagePlane::Core, -50.0)]),
            tpl: Some(TplConfig {
                pl1: Some(PowerLimit {
                    watts: 50.0,
                    tau_secs: 56.0,
                    enabled: true,
                    clamped: true,
                }),
                pl2: Some(PowerLimit {
                    watts: 60.0,
                    tau_secs: 0.00244,
                    enabled: true,
                    clamped: false,
                }),
                sync_mmio: true,
                allow_lock: false,
            }),
            thermal: None,
            hwp: None,
        };
        let custom_resolved = custom.resolve_with_baseline(&baseline);
        apply_resolved_profile(&rw, &custom_resolved, false).unwrap();

        let after_custom = read_tpl(&rw).unwrap();
        assert!((after_custom.pl1.watts - 50.0).abs() < 0.25);
        assert!((after_custom.mmio_pl1_w.unwrap() - 50.0).abs() < 0.01);

        // Switching back to Default must restore MSR PL1 to 95 W and MMIO PL1 to 55 W (NEVER 95 W),
        // and keep the factory PROCHOT offset (3 C).
        let cfg = Config::default_builtin();
        let default_resolved = cfg.profiles["Default"].resolve_with_baseline(&baseline);
        assert!(!default_resolved.tpl.sync_mmio);
        apply_resolved_profile(&rw, &default_resolved, false).unwrap();

        let after_default = read_tpl(&rw).unwrap();
        assert!((after_default.pl1.watts - 95.0).abs() < 0.25);
        assert!(
            (after_default.mmio_pl1_w.unwrap() - 55.0).abs() < 0.01,
            "expected factory MMIO PL1 55.0 W, got {:?}",
            after_default.mmio_pl1_w
        );
        assert_eq!(read_thermal(&rw).unwrap().prochot_offset_c, 3);

        // Built-in Balanced, Performance, and Battery must preserve factory PROCHOT offset (3 C).
        for name in ["Balanced", "Performance", "Battery"] {
            let resolved = cfg.profiles[name].resolve_with_baseline(&baseline);
            assert_eq!(
                resolved.thermal.prochot_offset_c,
                Some(3),
                "{name} must preserve factory PROCHOT offset"
            );
        }
    }
}
