//! Hardware-safe Windows `ThrottleStop.ini` importer for `linvolt`.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::config::Profile;
use crate::error::LinvoltError;
use crate::fivr::{decode_offset_mv, VoltagePlane, MAX_OFFSET_MV, MIN_OFFSET_MV};
use crate::hwp::HwpConfig;
use crate::thermal::{ThermalConfig, MAX_PROCHOT_OFFSET_C};
use crate::tpl::{decode_tau, PowerLimit, TplConfig, MAX_POWER_WATTS, MIN_POWER_WATTS};

const DEFAULT_PROFILE_NAMES: [&str; 4] = ["Performance", "Game", "Internet", "Battery"];
const INTEL_DEFAULT_POWER_UNIT_W: f64 = 0.125;
const INTEL_DEFAULT_TIME_UNIT_S: f64 = 1.0 / 1024.0;

/// Parsed profiles and safety warnings produced from a Windows `ThrottleStop.ini` file.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ThrottleStopImportReport {
    pub active_profile_index: usize,
    pub active_profile_name: String,
    pub profiles: BTreeMap<String, Profile>,
    pub warnings: Vec<String>,
}

/// Reads and parses a `ThrottleStop.ini` file from disk.
pub fn parse_throttlestop_ini_file(path: &Path) -> Result<ThrottleStopImportReport, LinvoltError> {
    let raw = fs::read_to_string(path).map_err(|source| LinvoltError::Io {
        path: path.display().to_string(),
        source,
    })?;
    parse_throttlestop_ini(&raw)
}

/// Parses `ThrottleStop.ini` text into hardware-safe `linvolt` [`Profile`] definitions.
///
/// Safety guarantees:
/// - Positive FIVR voltage offsets are always clamped to `0.0 mV` (no-overvolt policy).
/// - Offsets below `-250.0 mV` are clamped to `-250.0 mV`.
/// - Hardware lock bit 63 (`POWERLIMITEDX` bit 31) is stripped (`allow_lock = false`).
/// - `sync_mmio` defaults to `false` so OEM MMIO limits are never overwritten silently.
pub fn parse_throttlestop_ini(contents: &str) -> Result<ThrottleStopImportReport, LinvoltError> {
    let stripped = contents.strip_prefix('\u{FEFF}').unwrap_or(contents);
    let mut kv: HashMap<String, String> = HashMap::new();

    for raw_line in stripped.lines() {
        let line = raw_line.trim();
        if line.is_empty()
            || line.starts_with(';')
            || line.starts_with('#')
            || (line.starts_with('[') && line.ends_with(']'))
        {
            continue;
        }
        if let Some((k, v)) = line.split_once('=') {
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim().to_string();
            if !key.is_empty() {
                kv.insert(key, val);
            }
        }
    }

    let mut warnings = Vec::new();
    let mut recognized_keys = 0usize;

    // 1. Profile names (ThrottleStop stores 4 profiles: 0..=3, or occasionally 1..=4).
    let mut profile_names: [String; 4] = DEFAULT_PROFILE_NAMES.map(str::to_string);
    for (idx, slot) in profile_names.iter_mut().enumerate() {
        let key0 = format!("profilename{idx}");
        let key1 = format!("profilename{}", idx + 1);
        let found = kv.get(&key0).or_else(|| {
            if !kv.contains_key("profilename0") {
                kv.get(&key1)
            } else {
                None
            }
        });
        if let Some(name) = found {
            recognized_keys += 1;
            let trimmed = name.trim();
            if !trimmed.is_empty() {
                *slot = trimmed.to_string();
            }
        }
    }
    deduplicate_profile_names(&mut profile_names);

    let active_profile_index = kv
        .get("activeprofile")
        .or_else(|| kv.get("profile"))
        .and_then(|v| parse_u64_flexible(v).ok())
        .map(|n| {
            recognized_keys += 1;
            (n as usize).min(3)
        })
        .unwrap_or(0);

    // 2. Global TPL (POWERLIMITEAX / POWERLIMITEDX), skipped when NoSetPL=1.
    let no_set_pl = kv
        .get("nosetpl")
        .and_then(|v| parse_u64_flexible(v).ok())
        .is_some_and(|n| {
            recognized_keys += 1;
            n != 0
        });

    let shared_tpl = if no_set_pl {
        warnings.push(
            "NoSetPL is enabled in ThrottleStop.ini; skipped importing PL1/PL2 limits.".to_string(),
        );
        None
    } else {
        parse_shared_tpl(&kv, &mut recognized_keys, &mut warnings)
    };

    // 3. Global thermal flags (BDPROCHOT, PROCHOTOffset, global DisableTurbo).
    let global_bd_prochot = parse_bool_key(&kv, "bdprochot", &mut recognized_keys);
    let global_prochot_offset = parse_prochot_offset(&kv, &mut recognized_keys, &mut warnings);
    let global_disable_turbo = parse_bool_key(&kv, "disableturbo", &mut recognized_keys);
    let global_epp = parse_epp_key(&kv, "epp", &mut recognized_keys, &mut warnings);

    // 4. Build the 4 profiles.
    let mut profiles = BTreeMap::new();
    for (p_idx, name) in profile_names.iter().enumerate() {
        let mut fivr = BTreeMap::new();
        for (plane_idx, plane) in VoltagePlane::ALL.into_iter().enumerate() {
            let volt_key = format!("fivrvoltage{p_idx}{plane_idx}");
            let unlock_key = format!("unlockvoltage{p_idx}{plane_idx}");

            let unlocked_explicit = parse_bool_key(&kv, &unlock_key, &mut recognized_keys);
            let raw_val = kv.get(&volt_key).map(String::as_str);

            let mv = if let Some(raw) = raw_val {
                recognized_keys += 1;
                if unlocked_explicit == Some(false) {
                    0.0
                } else {
                    match parse_fivr_offset_mv(raw) {
                        Ok(decoded) => clamp_imported_offset(decoded, name, plane, &mut warnings),
                        Err(reason) => {
                            warnings.push(format!(
                                "Profile '{name}' {plane}: ignored invalid FIVR value '{raw}' ({reason})."
                            ));
                            0.0
                        }
                    }
                }
            } else {
                0.0
            };
            fivr.insert(plane, mv);
        }

        let per_profile_disable_turbo =
            parse_bool_key(&kv, &format!("disableturbo{p_idx}"), &mut recognized_keys)
                .or(global_disable_turbo);

        let thermal = if global_bd_prochot.is_some()
            || global_prochot_offset.is_some()
            || per_profile_disable_turbo.is_some()
        {
            Some(ThermalConfig {
                bd_prochot_enabled: global_bd_prochot,
                prochot_offset_c: global_prochot_offset,
                turbo_disabled: per_profile_disable_turbo,
            })
        } else {
            None
        };

        let epp = parse_epp_key(
            &kv,
            &format!("epp{p_idx}"),
            &mut recognized_keys,
            &mut warnings,
        )
        .or_else(|| global_epp.clone());
        let hwp = epp.map(|val| HwpConfig {
            epp: Some(val),
            p_core_freq: None,
            e_core_freq: None,
            global_freq: None,
        });

        profiles.insert(
            name.clone(),
            Profile {
                fivr,
                tpl: shared_tpl.clone(),
                thermal,
                hwp,
            },
        );
    }

    if recognized_keys == 0 {
        return Err(LinvoltError::InvalidConfig(
            "no recognized ThrottleStop.ini keys found (expected keys such as FIVRVoltage00, POWERLIMITEAX, BDPROCHOT, PROCHOTOffset, EPP0, or DisableTurbo)".to_string(),
        ));
    }

    let active_profile_name = profile_names[active_profile_index].clone();

    Ok(ThrottleStopImportReport {
        active_profile_index,
        active_profile_name,
        profiles,
        warnings,
    })
}

/// Selects a single profile from a [`ThrottleStopImportReport`] by optional case-insensitive name,
/// defaulting to the imported active profile.
pub fn select_imported_profile<'a>(
    report: &'a ThrottleStopImportReport,
    requested_name: Option<&str>,
) -> Result<(&'a str, &'a Profile), LinvoltError> {
    if let Some(req) = requested_name.map(str::trim).filter(|s| !s.is_empty()) {
        if let Some((k, v)) = report
            .profiles
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case(req))
        {
            return Ok((k.as_str(), v));
        }
        let available: Vec<&str> = report.profiles.keys().map(String::as_str).collect();
        return Err(LinvoltError::InvalidConfig(format!(
            "profile '{req}' not found in ThrottleStop.ini (available: {})",
            available.join(", ")
        )));
    }

    report
        .profiles
        .get_key_value(&report.active_profile_name)
        .map(|(k, v)| (k.as_str(), v))
        .ok_or_else(|| {
            LinvoltError::InvalidConfig(format!(
                "active profile '{}' missing from parsed ThrottleStop.ini report",
                report.active_profile_name
            ))
        })
}

fn deduplicate_profile_names(names: &mut [String; 4]) {
    let mut seen: Vec<String> = Vec::with_capacity(4);
    for (idx, name) in names.iter_mut().enumerate() {
        let candidate = name.clone();
        if seen.iter().any(|s| s.eq_ignore_ascii_case(&candidate)) {
            *name = format!("{candidate} ({})", idx + 1);
        }
        seen.push(name.clone());
    }
}

fn parse_u64_flexible(raw: &str) -> Result<u64, String> {
    let s = raw.trim();
    if let Some(hex) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        u64::from_str_radix(hex, 16).map_err(|e| e.to_string())
    } else {
        s.parse::<u64>().map_err(|e| e.to_string())
    }
}

fn parse_bool_key(
    kv: &HashMap<String, String>,
    key: &str,
    recognized_keys: &mut usize,
) -> Option<bool> {
    let raw = kv.get(key)?;
    *recognized_keys += 1;
    let val = parse_u64_flexible(raw).ok()?;
    Some(val != 0)
}

fn parse_prochot_offset(
    kv: &HashMap<String, String>,
    recognized_keys: &mut usize,
    warnings: &mut Vec<String>,
) -> Option<u8> {
    let raw = kv.get("prochotoffset")?;
    *recognized_keys += 1;
    match parse_u64_flexible(raw) {
        Ok(val) if val <= u64::from(MAX_PROCHOT_OFFSET_C) => Some(val as u8),
        Ok(val) => {
            warnings.push(format!(
                "PROCHOTOffset={val} exceeds safe range 0..={MAX_PROCHOT_OFFSET_C}; clamped to {MAX_PROCHOT_OFFSET_C} C."
            ));
            Some(MAX_PROCHOT_OFFSET_C)
        }
        Err(err) => {
            warnings.push(format!("Ignored invalid PROCHOTOffset '{raw}' ({err})."));
            None
        }
    }
}

fn map_epp_numeric_to_name(epp: u8) -> &'static str {
    match epp {
        0 => "performance",
        1..=85 => "balance_performance",
        86..=170 => "balance_power",
        171..=255 => "power",
    }
}

fn parse_epp_key(
    kv: &HashMap<String, String>,
    key: &str,
    recognized_keys: &mut usize,
    warnings: &mut Vec<String>,
) -> Option<String> {
    let raw = kv.get(key)?;
    *recognized_keys += 1;
    match parse_u64_flexible(raw) {
        Ok(val) if val <= 255 => Some(map_epp_numeric_to_name(val as u8).to_string()),
        Ok(val) => {
            warnings.push(format!(
                "Ignored out-of-range {key}={val} (expected 0..=255)."
            ));
            None
        }
        Err(_) => {
            let trimmed = raw.trim();
            if matches!(
                trimmed,
                "default" | "performance" | "balance_performance" | "balance_power" | "power"
            ) {
                Some(trimmed.to_string())
            } else {
                warnings.push(format!("Ignored invalid {key}='{raw}'."));
                None
            }
        }
    }
}

fn parse_fivr_offset_mv(raw: &str) -> Result<f64, String> {
    let s = raw.trim();
    if let Some(hex) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        let raw_u32 = u32::from_str_radix(hex, 16).map_err(|e| e.to_string())?;
        Ok(decode_offset_mv(raw_u32))
    } else {
        let mv = s.parse::<f64>().map_err(|e| e.to_string())?;
        if !mv.is_finite() {
            return Err("non-finite value".to_string());
        }
        Ok(mv)
    }
}

fn clamp_imported_offset(
    mv: f64,
    profile_name: &str,
    plane: VoltagePlane,
    warnings: &mut Vec<String>,
) -> f64 {
    if mv > MAX_OFFSET_MV {
        warnings.push(format!(
            "Profile '{profile_name}' {plane}: clamped positive offset {mv:+.2} mV to 0.0 mV (overvolting is blocked)."
        ));
        MAX_OFFSET_MV
    } else if mv < MIN_OFFSET_MV {
        warnings.push(format!(
            "Profile '{profile_name}' {plane}: clamped offset {mv:.2} mV to {MIN_OFFSET_MV:.1} mV safety limit."
        ));
        MIN_OFFSET_MV
    } else {
        (mv * 10.0).round() / 10.0
    }
}

fn decode_tpl_half(raw_u32: u32, label: &str, warnings: &mut Vec<String>) -> Option<PowerLimit> {
    if raw_u32 == 0 {
        return None;
    }
    let raw_watts = f64::from(raw_u32 & 0x7FFF) * INTEL_DEFAULT_POWER_UNIT_W;
    let enabled = ((raw_u32 >> 15) & 1) == 1;
    let clamped = ((raw_u32 >> 16) & 1) == 1;
    let tau_bits = ((raw_u32 >> 17) & 0x7F) as u8;
    let tau_secs = decode_tau(tau_bits, INTEL_DEFAULT_TIME_UNIT_S);

    let watts = if raw_watts < MIN_POWER_WATTS {
        warnings.push(format!(
            "{label}: clamped {raw_watts:.1} W to minimum {MIN_POWER_WATTS:.1} W."
        ));
        MIN_POWER_WATTS
    } else if raw_watts > MAX_POWER_WATTS {
        warnings.push(format!(
            "{label}: clamped {raw_watts:.1} W to maximum {MAX_POWER_WATTS:.1} W."
        ));
        MAX_POWER_WATTS
    } else {
        raw_watts
    };

    Some(PowerLimit {
        watts,
        tau_secs,
        enabled,
        clamped,
    })
}

fn parse_shared_tpl(
    kv: &HashMap<String, String>,
    recognized_keys: &mut usize,
    warnings: &mut Vec<String>,
) -> Option<TplConfig> {
    let pl1 = kv.get("powerlimiteax").and_then(|raw| {
        *recognized_keys += 1;
        match parse_u64_flexible(raw) {
            Ok(val) if val <= u64::from(u32::MAX) => decode_tpl_half(val as u32, "PL1", warnings),
            Ok(_) => {
                warnings.push(format!("Ignored oversized POWERLIMITEAX='{raw}'."));
                None
            }
            Err(err) => {
                warnings.push(format!("Ignored invalid POWERLIMITEAX='{raw}' ({err})."));
                None
            }
        }
    });

    let pl2 = kv.get("powerlimitedx").and_then(|raw| {
        *recognized_keys += 1;
        match parse_u64_flexible(raw) {
            Ok(val) if val <= u64::from(u32::MAX) => {
                let raw_u32 = val as u32;
                if (raw_u32 & (1 << 31)) != 0 {
                    warnings.push(
                        "Stripped hardware MSR 0x610 lock bit (bit 63) from POWERLIMITEDX for safety."
                            .to_string(),
                    );
                }
                decode_tpl_half(raw_u32 & !(1 << 31), "PL2", warnings)
            }
            Ok(_) => {
                warnings.push(format!("Ignored oversized POWERLIMITEDX='{raw}'."));
                None
            }
            Err(err) => {
                warnings.push(format!("Ignored invalid POWERLIMITEDX='{raw}' ({err})."));
                None
            }
        }
    });

    if pl1.is_none() && pl2.is_none() {
        None
    } else {
        Some(TplConfig {
            pl1,
            pl2,
            sync_mmio: false,
            allow_lock: false,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_real_throttlestop_ini_hex_fivr_tpl_thermal_and_epp() {
        // 0xECC00000 -> -150.39 mV (rounded to -150.4 mV)
        // 0xF9A00000 -> -49.80 mV (rounded to -49.8 mV)
        // POWERLIMITEAX: 50W (400 = 0x190), enable=1, clamp=1, tau=56s (0x76 << 17) -> 0x00ED_8190
        // POWERLIMITEDX: 75W (600 = 0x258), enable=1, clamp=0, tau=0.00244s (0x21 << 17), lock bit 31 SET -> 0x8042_8258
        let ini = "\u{FEFF}[ThrottleStop]\r\n\
            ProfileName0=Gaming\r\n\
            ProfileName1=Quiet\r\n\
            Profile=0\r\n\
            UnlockVoltage00=1\r\n\
            FIVRVoltage00=0xECC00000\r\n\
            UnlockVoltage01=0\r\n\
            FIVRVoltage01=0xF9A00000\r\n\
            UnlockVoltage02=1\r\n\
            FIVRVoltage02=0xF9A00000\r\n\
            POWERLIMITEAX=0x00ED8190\r\n\
            POWERLIMITEDX=0x80428258\r\n\
            BDPROCHOT=1\r\n\
            PROCHOTOffset=5\r\n\
            DisableTurbo0=0\r\n\
            DisableTurbo1=1\r\n\
            EPP0=0\r\n\
            EPP1=128\r\n";

        let report = parse_throttlestop_ini(ini).expect("valid ThrottleStop.ini");
        assert_eq!(report.active_profile_index, 0);
        assert_eq!(report.active_profile_name, "Gaming");
        assert!(report.warnings.iter().any(|w| w.contains("lock bit")));

        let gaming = &report.profiles["Gaming"];
        assert!((gaming.fivr[&VoltagePlane::Core] - (-150.4)).abs() < 0.05);
        // Plane 1 had UnlockVoltage01=0, so it must stay 0.0 mV.
        assert_eq!(gaming.fivr[&VoltagePlane::Gpu], 0.0);
        assert!((gaming.fivr[&VoltagePlane::Cache] - (-49.8)).abs() < 0.05);

        let tpl = gaming.tpl.as_ref().expect("TPL parsed");
        assert!(!tpl.sync_mmio);
        assert!(!tpl.allow_lock);
        assert!((tpl.pl1.as_ref().unwrap().watts - 50.0).abs() < 0.25);
        assert!(tpl.pl1.as_ref().unwrap().clamped);
        assert!((tpl.pl2.as_ref().unwrap().watts - 75.0).abs() < 0.25);
        assert!(!tpl.pl2.as_ref().unwrap().clamped);

        let thermal = gaming.thermal.as_ref().expect("thermal parsed");
        assert_eq!(thermal.bd_prochot_enabled, Some(true));
        assert_eq!(thermal.prochot_offset_c, Some(5));
        assert_eq!(thermal.turbo_disabled, Some(false));
        assert_eq!(
            gaming.hwp.as_ref().and_then(|h| h.epp.as_deref()),
            Some("performance")
        );

        let quiet = &report.profiles["Quiet"];
        assert_eq!(
            quiet.thermal.as_ref().and_then(|t| t.turbo_disabled),
            Some(true)
        );
        assert_eq!(
            quiet.hwp.as_ref().and_then(|h| h.epp.as_deref()),
            Some("balance_power")
        );

        let (selected_name, _) = select_imported_profile(&report, Some("quiet")).unwrap();
        assert_eq!(selected_name, "Quiet");
    }

    #[test]
    fn clamps_positive_and_extreme_voltages_and_respects_nosetpl() {
        // 0x06600000 -> +50.0 mV (positive -> must clamp to 0.0 mV)
        let ini = "
[ThrottleStop]
FIVRVoltage00=0x06600000
FIVRVoltage02=-350.0
NoSetPL=1
POWERLIMITEAX=0x00ED8190
PROCHOTOffset=99
";
        let report = parse_throttlestop_ini(ini).unwrap();
        let perf = &report.profiles["Performance"];
        assert_eq!(perf.fivr[&VoltagePlane::Core], 0.0);
        assert_eq!(perf.fivr[&VoltagePlane::Cache], MIN_OFFSET_MV);
        assert!(perf.tpl.is_none());
        assert_eq!(
            perf.thermal.as_ref().and_then(|t| t.prochot_offset_c),
            Some(MAX_PROCHOT_OFFSET_C)
        );
        assert!(report.warnings.len() >= 4);
    }

    #[test]
    fn rejects_unrecognized_non_throttlestop_file() {
        let err = parse_throttlestop_ini("hello = world\nfoo = bar\n").unwrap_err();
        assert!(matches!(err, LinvoltError::InvalidConfig(_)));
    }
}
