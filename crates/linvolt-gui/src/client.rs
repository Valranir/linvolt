//! GUI backend client abstraction (`MockGuiClient` and `DbusGuiClient`).

use std::collections::BTreeSet;
use std::sync::Mutex;
use std::time::Instant;

use linvolt_core::apply_resolved_profile;
use linvolt_core::backend::mock::MockBackend;
use linvolt_core::backend::{AccessMode, HardwareBackend, MsrAccess};
use linvolt_core::config::{ApplyReport, Config, HardwareBaseline, Profile};
use linvolt_core::fivr::{
    encode_offset_mv, read_plane, PlaneReading, VoltagePlane, MAX_OFFSET_MV, MIN_OFFSET_MV,
};
use linvolt_core::hwp::{read_hwp, CoreDomain, FreqBounds, HwpConfig, HwpState};
use linvolt_core::telemetry::{clear_latched_limit_reasons, PowerMeter, TelemetrySnapshot};
use linvolt_core::thermal::{read_thermal, ThermalConfig, ThermalState, MAX_PROCHOT_OFFSET_C};
use linvolt_core::tpl::{
    read_tpl, PowerLimit, TplConfig, TplState, MAX_POWER_WATTS, MIN_POWER_WATTS,
};
use serde::{Deserialize, Serialize};

/// Complete UI state snapshot matching `linvoltd` status plus profile configuration.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GuiSnapshot {
    pub safe_mode: bool,
    pub active_profile: String,
    pub dirty: bool,
    pub watchdog_active: bool,
    pub watchdog_remaining_secs: u64,
    pub profiles: Vec<String>,
    pub config: Config,
    pub fivr: Option<Vec<PlaneReading>>,
    pub fivr_locked_planes: BTreeSet<VoltagePlane>,
    pub fivr_note: Option<String>,
    pub tpl: Option<TplState>,
    pub thermal: Option<ThermalState>,
    pub hwp: Option<HwpState>,
    pub telemetry: TelemetrySnapshot,
    pub msr_access: MsrAccess,
    pub is_mock: bool,
    #[serde(default)]
    pub cpu_model: String,
}

/// Extracts and cleans the Intel CPU brand string from `/proc/cpuinfo` text.
pub fn parse_cpu_model_name(cpuinfo: &str) -> Option<String> {
    let line = cpuinfo
        .lines()
        .find(|line| line.trim_start().starts_with("model name"))?;
    let (_, raw) = line.split_once(':')?;
    let stripped = raw.replace("(R)", "").replace("(TM)", "");
    let cleaned = stripped.split_whitespace().collect::<Vec<_>>().join(" ");
    if cleaned.is_empty() {
        None
    } else {
        Some(cleaned)
    }
}

fn detect_local_cpu_model() -> String {
    std::fs::read_to_string("/proc/cpuinfo")
        .ok()
        .and_then(|text| parse_cpu_model_name(&text))
        .unwrap_or_else(|| "Intel CPU".to_string())
}

/// Abstract client interface shared by `MockGuiClient` and `DbusGuiClient`.
pub trait GuiClient: Send + Sync {
    fn fetch_snapshot(&self) -> Result<GuiSnapshot, String>;
    fn set_profile(&self, name: &str, allow_lock: bool) -> Result<ApplyReport, String>;
    fn apply_profile(
        &self,
        profile: &Profile,
        allow_lock: bool,
        with_watchdog: bool,
    ) -> Result<ApplyReport, String>;
    fn confirm_apply(&self) -> Result<(), String>;
    fn save_active_profile(&self) -> Result<(), String>;
    fn revert(&self) -> Result<(), String>;
    fn clear_safe_mode(&self) -> Result<(), String>;
    fn clear_limit_reasons(&self) -> Result<(), String>;
    fn tick(&self) -> Result<(), String>;
    fn supports_config_edit(&self) -> bool;
    fn update_config(&self, cfg: Config) -> Result<(), String>;
    fn is_mock(&self) -> bool;
}

#[derive(Debug, Clone)]
struct MockWatchdog {
    remaining_secs: u64,
    prev_profile: Profile,
    prev_allow_lock: bool,
    prev_dirty: bool,
}

struct MockGuiState {
    backend: MockBackend,
    baseline: HardwareBaseline,
    config: Config,
    active_profile: String,
    current_profile: Profile,
    current_allow_lock: bool,
    dirty: bool,
    safe_mode: bool,
    watchdog: Option<MockWatchdog>,
    fivr_locked_planes: BTreeSet<VoltagePlane>,
    power_meter: PowerMeter,
    last_energy_advance: Instant,
    energy_counter_uj: u64,
    sample_step: u64,
}

/// In-memory mock GUI client backed by `MockBackend`.
pub struct MockGuiClient {
    state: Mutex<MockGuiState>,
}

impl MockGuiClient {
    /// Creates a mock client preloaded with an i5-13450HX simulation and built-in profiles.
    pub fn new() -> Self {
        Self::build(false)
    }

    /// Creates a mock client starting in crash-guard Safe Mode.
    pub fn new_safe_mode() -> Self {
        Self::build(true)
    }

    fn build(safe_mode: bool) -> Self {
        let backend = MockBackend::new_i5_13450hx(AccessMode::ReadWrite);
        let baseline =
            HardwareBaseline::capture(&backend).expect("mock baseline capture must succeed");
        let config = Config::default_builtin();
        let active_profile = config.ac_profile.clone();
        let current_profile = config.profiles[&active_profile].clone();

        if !safe_mode {
            let resolved = current_profile.resolve_with_baseline(&baseline);
            let _ = apply_resolved_profile(&backend, &resolved, false)
                .expect("initial mock profile apply must succeed");
        }

        let mut power_meter = PowerMeter::new();
        let _ = power_meter.sample(&backend);

        Self {
            state: Mutex::new(MockGuiState {
                backend,
                baseline,
                config,
                active_profile,
                current_profile,
                current_allow_lock: false,
                dirty: false,
                safe_mode,
                watchdog: None,
                fivr_locked_planes: BTreeSet::new(),
                power_meter,
                last_energy_advance: Instant::now(),
                energy_counter_uj: 123_456_789,
                sample_step: 0,
            }),
        }
    }

    /// Toggles simulated BIOS FIVR undervolt lock on the underlying `MockBackend`.
    pub fn set_fivr_bios_locked(&self, locked: bool) {
        let state = self.state.lock().expect("mock gui mutex poisoned");
        state.backend.set_fivr_bios_locked(locked);
    }
}

impl Default for MockGuiClient {
    fn default() -> Self {
        Self::new()
    }
}

fn locked_planes_from_report(report: &ApplyReport) -> BTreeSet<VoltagePlane> {
    report
        .fivr
        .iter()
        .filter(|r| r.bios_locked)
        .map(|r| r.plane)
        .collect()
}

fn advance_mock_energy(state: &mut MockGuiState) {
    let now = Instant::now();
    let elapsed = now
        .saturating_duration_since(state.last_energy_advance)
        .as_secs_f64();
    state.last_energy_advance = now;
    if elapsed <= 0.0 {
        return;
    }

    let pl1_w = state
        .current_profile
        .tpl
        .as_ref()
        .and_then(|t| t.pl1.as_ref())
        .map(|p| p.watts)
        .unwrap_or(state.baseline.tpl.pl1.watts);
    let step = state.sample_step as f64;
    let wave = (step * 0.27).sin() * 6.5 + (step * 0.11).cos() * 3.5;
    let sim_watts = (pl1_w * 0.55 + wave).clamp(8.0, pl1_w.max(12.0));
    state.sample_step = state.sample_step.wrapping_add(1);

    let delta_uj = (sim_watts * elapsed * 1_000_000.0).round() as u64;
    state.energy_counter_uj = state.energy_counter_uj.wrapping_add(delta_uj.max(1));
    let _ = state.backend.write_sysfs(
        "class/powercap/intel-rapl:0/energy_uj",
        &state.energy_counter_uj.to_string(),
    );

    // Correlate simulated package & per-core temperatures gently with power draw.
    let pkg_temp_c = (40.0 + sim_watts * 0.34 + (step * 0.18).sin() * 1.4).clamp(35.0, 92.0);
    let _ = state.backend.write_sysfs(
        "class/hwmon/hwmon0/temp1_input",
        &((pkg_temp_c * 1000.0).round() as u64).to_string(),
    );
    for core_idx in 0..10u64 {
        let delta = ((core_idx as f64 * 0.9 + step * 0.22).sin() * 2.5) - 1.5;
        let core_c = (pkg_temp_c + delta).clamp(34.0, 91.0);
        let _ = state.backend.write_sysfs(
            &format!("class/hwmon/hwmon0/temp{}_input", core_idx + 2),
            &((core_c * 1000.0).round() as u64).to_string(),
        );
    }

    // Subtle live clock variation respecting each policy's scaling_min/max_freq.
    let turbo_disabled = state
        .backend
        .read_sysfs("devices/system/cpu/intel_pstate/no_turbo")
        .ok()
        .is_some_and(|v| v.trim() == "1");
    let load_ratio =
        ((sim_watts / pl1_w.max(15.0)) * 0.85 + (step * 0.19).cos() * 0.08 + 0.15).clamp(0.15, 1.0);
    for policy_id in 0..16u64 {
        let min_khz = state
            .backend
            .read_sysfs(&format!(
                "devices/system/cpu/cpufreq/policy{policy_id}/scaling_min_freq"
            ))
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok())
            .unwrap_or(800_000);
        let max_khz = state
            .backend
            .read_sysfs(&format!(
                "devices/system/cpu/cpufreq/policy{policy_id}/scaling_max_freq"
            ))
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok())
            .unwrap_or(if policy_id < 12 { 4_600_000 } else { 3_400_000 });
        let effective_max = if turbo_disabled {
            max_khz.min(2_500_000)
        } else {
            max_khz
        }
        .max(min_khz);
        let jitter = ((policy_id as f64 * 0.7 + step * 0.31).sin() * 0.04).clamp(-0.04, 0.04);
        let frac = (load_ratio + jitter).clamp(0.05, 1.0);
        let cur_khz = (min_khz as f64 + (effective_max - min_khz) as f64 * frac).round() as u64;
        let _ = state.backend.write_sysfs(
            &format!("devices/system/cpu/cpufreq/policy{policy_id}/scaling_cur_freq"),
            &cur_khz.to_string(),
        );
    }
}

impl GuiClient for MockGuiClient {
    fn fetch_snapshot(&self) -> Result<GuiSnapshot, String> {
        let mut guard = self.state.lock().map_err(|e| e.to_string())?;
        let state = &mut *guard;
        advance_mock_energy(state);

        let mut fivr_readings = Vec::with_capacity(VoltagePlane::ALL.len());
        for plane in VoltagePlane::ALL {
            let reading = read_plane(&state.backend, plane).map_err(|e| e.to_string())?;
            fivr_readings.push(reading);
        }

        let tpl = read_tpl(&state.backend).map_err(|e| e.to_string())?;
        let thermal = read_thermal(&state.backend).map_err(|e| e.to_string())?;
        let hwp = read_hwp(&state.backend).map_err(|e| e.to_string())?;
        let telemetry = TelemetrySnapshot::capture(&state.backend, &mut state.power_meter);
        let profiles: Vec<String> = state.config.profiles.keys().cloned().collect();

        let (watchdog_active, watchdog_remaining_secs) = match &state.watchdog {
            Some(w) => (true, w.remaining_secs),
            None => (false, 0),
        };

        Ok(GuiSnapshot {
            safe_mode: state.safe_mode,
            active_profile: state.active_profile.clone(),
            dirty: state.dirty,
            watchdog_active,
            watchdog_remaining_secs,
            profiles,
            config: state.config.clone(),
            fivr: Some(fivr_readings),
            fivr_locked_planes: state.fivr_locked_planes.clone(),
            fivr_note: None,
            tpl: Some(tpl),
            thermal: Some(thermal),
            hwp: Some(hwp),
            telemetry,
            msr_access: state.backend.msr_access(),
            is_mock: true,
            cpu_model: "13th Gen Intel Core i5-13450HX".to_string(),
        })
    }

    fn set_profile(&self, name: &str, allow_lock: bool) -> Result<ApplyReport, String> {
        let mut state = self.state.lock().map_err(|e| e.to_string())?;
        if state.safe_mode {
            return Err("daemon is in Safe Mode; clear Safe Mode first".to_string());
        }

        let profile = state
            .config
            .profiles
            .get(name)
            .cloned()
            .ok_or_else(|| format!("unknown profile '{name}'"))?;

        let resolved = profile.resolve_with_baseline(&state.baseline);
        let report = apply_resolved_profile(&state.backend, &resolved, allow_lock)
            .map_err(|e| e.to_string())?;

        state.fivr_locked_planes = locked_planes_from_report(&report);
        state.watchdog = None;
        state.active_profile = name.to_string();
        state.current_profile = profile;
        state.current_allow_lock = allow_lock;
        state.dirty = false;

        Ok(report)
    }

    fn apply_profile(
        &self,
        profile: &Profile,
        allow_lock: bool,
        with_watchdog: bool,
    ) -> Result<ApplyReport, String> {
        let mut state = self.state.lock().map_err(|e| e.to_string())?;
        if state.safe_mode {
            return Err("daemon is in Safe Mode; clear Safe Mode first".to_string());
        }

        let (prev_profile, prev_allow_lock, prev_dirty) = match &state.watchdog {
            Some(existing) => (
                existing.prev_profile.clone(),
                existing.prev_allow_lock,
                existing.prev_dirty,
            ),
            None => (
                state.current_profile.clone(),
                state.current_allow_lock,
                state.dirty,
            ),
        };

        let resolved = profile.resolve_with_baseline(&state.baseline);
        let report = apply_resolved_profile(&state.backend, &resolved, allow_lock)
            .map_err(|e| e.to_string())?;

        state.fivr_locked_planes = locked_planes_from_report(&report);
        state.current_profile = profile.clone();
        state.current_allow_lock = allow_lock;
        state.dirty = true;

        if with_watchdog && state.config.confirm_timeout_secs > 0 {
            state.watchdog = Some(MockWatchdog {
                remaining_secs: state.config.confirm_timeout_secs,
                prev_profile,
                prev_allow_lock,
                prev_dirty,
            });
        } else {
            state.watchdog = None;
        }

        Ok(report)
    }

    fn confirm_apply(&self) -> Result<(), String> {
        let mut state = self.state.lock().map_err(|e| e.to_string())?;
        state.watchdog = None;
        Ok(())
    }

    fn save_active_profile(&self) -> Result<(), String> {
        let mut state = self.state.lock().map_err(|e| e.to_string())?;
        if state.safe_mode {
            return Err("daemon is in Safe Mode; clear Safe Mode first".to_string());
        }
        let active = state.active_profile.clone();
        let current = state.current_profile.clone();
        state.config.profiles.insert(active, current);
        state.watchdog = None;
        state.dirty = false;
        Ok(())
    }

    fn revert(&self) -> Result<(), String> {
        let mut state = self.state.lock().map_err(|e| e.to_string())?;
        if state.safe_mode {
            return Err("daemon is in Safe Mode; clear Safe Mode first".to_string());
        }
        let saved = state
            .config
            .profiles
            .get(&state.active_profile)
            .cloned()
            .ok_or_else(|| format!("active profile '{}' not found", state.active_profile))?;

        let resolved = saved.resolve_with_baseline(&state.baseline);
        let report =
            apply_resolved_profile(&state.backend, &resolved, false).map_err(|e| e.to_string())?;

        state.fivr_locked_planes = locked_planes_from_report(&report);
        state.watchdog = None;
        state.current_profile = saved;
        state.current_allow_lock = false;
        state.dirty = false;
        Ok(())
    }

    fn clear_safe_mode(&self) -> Result<(), String> {
        let mut state = self.state.lock().map_err(|e| e.to_string())?;
        state.safe_mode = false;
        Ok(())
    }

    fn clear_limit_reasons(&self) -> Result<(), String> {
        let state = self.state.lock().map_err(|e| e.to_string())?;
        if state.safe_mode {
            return Err("daemon is in Safe Mode; clear Safe Mode first".to_string());
        }
        clear_latched_limit_reasons(&state.backend).map_err(|e| e.to_string())
    }

    fn tick(&self) -> Result<(), String> {
        let mut state = self.state.lock().map_err(|e| e.to_string())?;
        let Some(ref mut wd) = state.watchdog else {
            return Ok(());
        };

        if wd.remaining_secs > 1 {
            wd.remaining_secs -= 1;
            return Ok(());
        }

        let expired = state.watchdog.take().expect("watchdog verified present");
        let resolved = expired.prev_profile.resolve_with_baseline(&state.baseline);
        let report = apply_resolved_profile(&state.backend, &resolved, expired.prev_allow_lock)
            .map_err(|e| e.to_string())?;

        state.fivr_locked_planes = locked_planes_from_report(&report);
        state.current_profile = expired.prev_profile;
        state.current_allow_lock = expired.prev_allow_lock;
        state.dirty = expired.prev_dirty;
        Ok(())
    }

    fn supports_config_edit(&self) -> bool {
        true
    }

    fn update_config(&self, cfg: Config) -> Result<(), String> {
        cfg.validate().map_err(|e| e.to_string())?;
        let mut state = self.state.lock().map_err(|e| e.to_string())?;
        if !cfg.profiles.contains_key(&state.active_profile) {
            state.active_profile = cfg.ac_profile.clone();
            state.current_profile = cfg.profiles[&state.active_profile].clone();
            state.dirty = false;
        }
        state.config = cfg;
        Ok(())
    }

    fn is_mock(&self) -> bool {
        true
    }
}

#[zbus::proxy(
    interface = "org.linvolt.Daemon1",
    default_service = "org.linvolt.Daemon1",
    default_path = "/org/linvolt/Daemon1",
    gen_async = false,
    gen_blocking = true
)]
trait Daemon1 {
    fn get_status_json(&self) -> zbus::Result<String>;
    fn get_config_json(&self) -> zbus::Result<String>;
    fn update_config_json(&self, config_json: &str) -> zbus::Result<()>;
    fn list_profiles(&self) -> zbus::Result<Vec<String>>;
    fn set_profile(&self, name: &str, allow_lock: bool) -> zbus::Result<String>;
    fn apply_profile_json(
        &self,
        profile_json: &str,
        allow_lock: bool,
        with_watchdog: bool,
    ) -> zbus::Result<String>;
    fn confirm_apply(&self) -> zbus::Result<()>;
    fn save_active_profile(&self) -> zbus::Result<()>;
    fn revert(&self) -> zbus::Result<()>;
    fn clear_safe_mode(&self) -> zbus::Result<()>;
    fn clear_limit_reasons(&self) -> zbus::Result<()>;
}

#[derive(Debug, Deserialize)]
struct WatchdogStatusView {
    active: bool,
    remaining_secs: u64,
}

#[derive(Debug, Deserialize)]
struct HardwareStatusView {
    #[allow(dead_code)]
    access_mode: AccessMode,
    msr_access: MsrAccess,
    fivr: Option<Vec<PlaneReading>>,
    tpl: Option<TplState>,
    thermal: Option<ThermalState>,
    hwp: Option<HwpState>,
    telemetry: TelemetrySnapshot,
    notes: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct DaemonStatusView {
    safe_mode: bool,
    active_profile: String,
    dirty: bool,
    watchdog: WatchdogStatusView,
    hardware: HardwareStatusView,
}

/// Blocking D-Bus client connecting to `org.linvolt.Daemon1`.
pub struct DbusGuiClient {
    proxy: Daemon1Proxy<'static>,
    locked_planes: Mutex<BTreeSet<VoltagePlane>>,
    cpu_model: String,
}

impl DbusGuiClient {
    /// Connects to `org.linvolt.Daemon1` on the system bus (or session bus when `session_bus` is `true`).
    pub fn connect(session_bus: bool) -> Result<Self, String> {
        let bus_label = if session_bus { "session" } else { "system" };
        let conn = if session_bus {
            zbus::blocking::Connection::session()
        } else {
            zbus::blocking::Connection::system()
        }
        .map_err(|e| format!("failed to connect to {bus_label} D-Bus: {e}"))?;

        let proxy = Daemon1Proxy::new(&conn)
            .map_err(|e| format!("failed to create org.linvolt.Daemon1 proxy: {e}"))?;

        Ok(Self {
            proxy,
            locked_planes: Mutex::new(BTreeSet::new()),
            cpu_model: detect_local_cpu_model(),
        })
    }

    /// Connects to `org.linvolt.Daemon1` on the system D-Bus.
    pub fn connect_system() -> Result<Self, String> {
        Self::connect(false)
    }

    /// Connects to `org.linvolt.Daemon1` on the session D-Bus.
    pub fn connect_session() -> Result<Self, String> {
        Self::connect(true)
    }

    fn record_locked_planes(&self, report: &ApplyReport) {
        if let Ok(mut guard) = self.locked_planes.lock() {
            *guard = locked_planes_from_report(report);
        }
    }
}

fn wrap_dbus_err(action: &str, err: zbus::Error) -> String {
    format!("linvoltd D-Bus {action} failed: {err}")
}

fn clamp_fivr_mv(mv: f64) -> f64 {
    if !mv.is_finite() {
        return MAX_OFFSET_MV;
    }
    let clamped = mv.clamp(MIN_OFFSET_MV, MAX_OFFSET_MV);
    if clamped == 0.0 {
        0.0
    } else {
        clamped
    }
}

fn clamp_power_limit(limit: &PowerLimit) -> PowerLimit {
    PowerLimit {
        watts: if limit.watts.is_finite() {
            limit.watts.clamp(MIN_POWER_WATTS, MAX_POWER_WATTS)
        } else {
            MIN_POWER_WATTS
        },
        tau_secs: if limit.tau_secs.is_finite() && limit.tau_secs > 0.0 {
            limit.tau_secs
        } else {
            1.0
        },
        enabled: limit.enabled,
        clamped: limit.clamped,
    }
}

fn hydrate_active_profile_from_status(status: &DaemonStatusView, profiles: &[String]) -> Config {
    let mut config = Config::default_builtin();
    config.profiles.retain(|k, _| profiles.contains(k));
    for name in profiles {
        config.profiles.entry(name.clone()).or_default();
    }

    let mut hydrated = Profile::default();

    if let Some(ref readings) = status.hardware.fivr {
        for reading in readings {
            hydrated
                .fivr
                .insert(reading.plane, clamp_fivr_mv(reading.offset_mv));
        }
    }

    if let Some(ref tpl) = status.hardware.tpl {
        hydrated.tpl = Some(TplConfig {
            pl1: Some(clamp_power_limit(&tpl.pl1)),
            pl2: Some(clamp_power_limit(&tpl.pl2)),
            sync_mmio: linvolt_core::tpl::mmio_matches_msr(tpl),
            allow_lock: false,
        });
    }

    if let Some(ref thermal) = status.hardware.thermal {
        hydrated.thermal = Some(ThermalConfig {
            bd_prochot_enabled: Some(thermal.bd_prochot_enabled),
            prochot_offset_c: Some(thermal.prochot_offset_c.min(MAX_PROCHOT_OFFSET_C)),
            turbo_disabled: Some(thermal.turbo_disabled),
        });
    }

    if let Some(ref hwp) = status.hardware.hwp {
        let epp = hwp.domains.first().and_then(|d| d.epp.clone());
        let domain_bounds = |target: CoreDomain| -> Option<FreqBounds> {
            let dom = hwp
                .domains
                .iter()
                .find(|d| d.domain == target)
                .or_else(|| {
                    if target == CoreDomain::Unified {
                        hwp.domains.first()
                    } else {
                        None
                    }
                })?;
            let lo = dom.hw_min_mhz.min(dom.hw_max_mhz);
            let hi = dom.hw_min_mhz.max(dom.hw_max_mhz);
            let min_mhz = dom.scaling_min_mhz.clamp(lo, hi);
            let max_mhz = dom.scaling_max_mhz.clamp(lo, hi).max(min_mhz);
            Some(FreqBounds { min_mhz, max_mhz })
        };

        hydrated.hwp = Some(if hwp.is_hybrid {
            HwpConfig {
                epp,
                p_core_freq: domain_bounds(CoreDomain::PCore),
                e_core_freq: domain_bounds(CoreDomain::ECore),
                global_freq: None,
            }
        } else {
            HwpConfig {
                epp,
                p_core_freq: None,
                e_core_freq: None,
                global_freq: domain_bounds(CoreDomain::Unified),
            }
        });
    }

    config
        .profiles
        .insert(status.active_profile.clone(), hydrated);
    config
}

fn validate_profile_before_dbus(profile: &Profile) -> Result<(), String> {
    for (&plane, &mv) in &profile.fivr {
        encode_offset_mv(mv).map_err(|e| format!("invalid FIVR offset for {plane}: {e}"))?;
    }
    Ok(())
}

impl GuiClient for DbusGuiClient {
    fn fetch_snapshot(&self) -> Result<GuiSnapshot, String> {
        let status_raw = self
            .proxy
            .get_status_json()
            .map_err(|e| wrap_dbus_err("GetStatusJson", e))?;
        let status: DaemonStatusView = serde_json::from_str(&status_raw)
            .map_err(|e| format!("failed to parse DaemonStatus JSON: {e}"))?;

        let mut profiles = self
            .proxy
            .list_profiles()
            .map_err(|e| wrap_dbus_err("ListProfiles", e))?;
        profiles.sort();

        let config = match self
            .proxy
            .get_config_json()
            .ok()
            .and_then(|raw| serde_json::from_str::<Config>(&raw).ok())
        {
            Some(mut cfg) => {
                if status.dirty {
                    let hydrated = hydrate_active_profile_from_status(&status, &profiles);
                    if let Some(active) = hydrated.profiles.get(&status.active_profile).cloned() {
                        cfg.profiles.insert(status.active_profile.clone(), active);
                    }
                }
                cfg
            }
            None => hydrate_active_profile_from_status(&status, &profiles),
        };

        let fivr_note = if status.hardware.notes.is_empty() {
            None
        } else {
            Some(status.hardware.notes.join(" · "))
        };

        let fivr_locked_planes = self
            .locked_planes
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default();

        Ok(GuiSnapshot {
            safe_mode: status.safe_mode,
            active_profile: status.active_profile,
            dirty: status.dirty,
            watchdog_active: status.watchdog.active,
            watchdog_remaining_secs: status.watchdog.remaining_secs,
            profiles,
            config,
            fivr: status.hardware.fivr,
            fivr_locked_planes,
            fivr_note,
            tpl: status.hardware.tpl,
            thermal: status.hardware.thermal,
            hwp: status.hardware.hwp,
            telemetry: status.hardware.telemetry,
            msr_access: status.hardware.msr_access,
            is_mock: false,
            cpu_model: self.cpu_model.clone(),
        })
    }

    fn set_profile(&self, name: &str, allow_lock: bool) -> Result<ApplyReport, String> {
        let report_raw = self
            .proxy
            .set_profile(name, allow_lock)
            .map_err(|e| wrap_dbus_err("SetProfile", e))?;
        let report: ApplyReport = serde_json::from_str(&report_raw)
            .map_err(|e| format!("failed to parse ApplyReport JSON: {e}"))?;
        self.record_locked_planes(&report);
        Ok(report)
    }

    fn apply_profile(
        &self,
        profile: &Profile,
        allow_lock: bool,
        with_watchdog: bool,
    ) -> Result<ApplyReport, String> {
        validate_profile_before_dbus(profile)?;
        let profile_json = serde_json::to_string(profile)
            .map_err(|e| format!("failed to serialize Profile JSON: {e}"))?;
        let report_raw = self
            .proxy
            .apply_profile_json(&profile_json, allow_lock, with_watchdog)
            .map_err(|e| wrap_dbus_err("ApplyProfileJson", e))?;
        let report: ApplyReport = serde_json::from_str(&report_raw)
            .map_err(|e| format!("failed to parse ApplyReport JSON: {e}"))?;
        self.record_locked_planes(&report);
        Ok(report)
    }

    fn confirm_apply(&self) -> Result<(), String> {
        self.proxy
            .confirm_apply()
            .map_err(|e| wrap_dbus_err("ConfirmApply", e))
    }

    fn save_active_profile(&self) -> Result<(), String> {
        self.proxy
            .save_active_profile()
            .map_err(|e| wrap_dbus_err("SaveActiveProfile", e))
    }

    fn revert(&self) -> Result<(), String> {
        self.proxy
            .revert()
            .map_err(|e| wrap_dbus_err("Revert", e))?;
        if let Ok(mut guard) = self.locked_planes.lock() {
            guard.clear();
        }
        Ok(())
    }

    fn clear_safe_mode(&self) -> Result<(), String> {
        self.proxy
            .clear_safe_mode()
            .map_err(|e| wrap_dbus_err("ClearSafeMode", e))
    }

    fn clear_limit_reasons(&self) -> Result<(), String> {
        self.proxy
            .clear_limit_reasons()
            .map_err(|e| wrap_dbus_err("ClearLimitReasons", e))
    }

    fn tick(&self) -> Result<(), String> {
        Ok(())
    }

    fn supports_config_edit(&self) -> bool {
        true
    }

    fn update_config(&self, cfg: Config) -> Result<(), String> {
        cfg.validate().map_err(|e| e.to_string())?;
        let config_json = serde_json::to_string(&cfg)
            .map_err(|e| format!("failed to serialize Config JSON: {e}"))?;
        self.proxy
            .update_config_json(&config_json)
            .map_err(|e| wrap_dbus_err("UpdateConfigJson", e))
    }

    fn is_mock(&self) -> bool {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mock_client_rejects_positive_fivr_offset() {
        let client = MockGuiClient::new();
        let snap = client.fetch_snapshot().unwrap();
        let mut edited = snap.config.profiles[&snap.active_profile].clone();
        edited.fivr.insert(VoltagePlane::Core, 15.0);

        let err = client.apply_profile(&edited, false, true).unwrap_err();
        assert!(
            err.to_lowercase().contains("fivr") || err.to_lowercase().contains("safety"),
            "unexpected error: {err}"
        );

        let after = client.fetch_snapshot().unwrap();
        let core_reading = after
            .fivr
            .unwrap()
            .into_iter()
            .find(|r| r.plane == VoltagePlane::Core)
            .unwrap();
        assert!((core_reading.offset_mv - 0.0).abs() < 0.5);
    }

    #[test]
    fn mock_client_apply_confirm_save_and_revert_lifecycle() {
        let client = MockGuiClient::new();
        let snap0 = client.fetch_snapshot().unwrap();
        assert!(snap0.is_mock);
        assert!(!snap0.dirty);
        assert!(!snap0.watchdog_active);
        assert_eq!(snap0.active_profile, "Balanced");

        // Switch to Performance
        client.set_profile("Performance", false).unwrap();
        let snap1 = client.fetch_snapshot().unwrap();
        assert_eq!(snap1.active_profile, "Performance");
        assert!(!snap1.dirty);

        // Apply transient edit with watchdog
        let mut edited = snap1.config.profiles["Performance"].clone();
        edited.fivr.insert(VoltagePlane::Core, -75.0);
        client.apply_profile(&edited, false, true).unwrap();

        let snap2 = client.fetch_snapshot().unwrap();
        assert!(snap2.dirty);
        assert!(snap2.watchdog_active);
        assert_eq!(snap2.watchdog_remaining_secs, 15);
        let core_mv = snap2
            .fivr
            .as_ref()
            .unwrap()
            .iter()
            .find(|r| r.plane == VoltagePlane::Core)
            .unwrap()
            .offset_mv;
        assert!((core_mv - (-75.0)).abs() < 1.0);

        // Confirm cancels watchdog but keeps dirty
        client.confirm_apply().unwrap();
        let snap3 = client.fetch_snapshot().unwrap();
        assert!(snap3.dirty);
        assert!(!snap3.watchdog_active);

        // Revert restores saved Performance (-50 mV)
        client.revert().unwrap();
        let snap4 = client.fetch_snapshot().unwrap();
        assert!(!snap4.dirty);
        let core_mv_reverted = snap4
            .fivr
            .as_ref()
            .unwrap()
            .iter()
            .find(|r| r.plane == VoltagePlane::Core)
            .unwrap()
            .offset_mv;
        assert!((core_mv_reverted - (-50.0)).abs() < 1.0);

        // Apply and save persists to active profile
        client.apply_profile(&edited, false, false).unwrap();
        client.save_active_profile().unwrap();
        let snap5 = client.fetch_snapshot().unwrap();
        assert!(!snap5.dirty);
        assert_eq!(
            snap5.config.profiles["Performance"].fivr[&VoltagePlane::Core],
            -75.0
        );
    }

    #[test]
    fn mock_client_watchdog_reverts_on_tick_expiration() {
        let client = MockGuiClient::new();
        let snap0 = client.fetch_snapshot().unwrap();
        let mut edited = snap0.config.profiles["Balanced"].clone();
        edited.fivr.insert(VoltagePlane::Core, -80.0);

        client.apply_profile(&edited, false, true).unwrap();
        let timeout = snap0.config.confirm_timeout_secs;
        assert!(timeout > 0);

        for _ in 0..(timeout - 1) {
            client.tick().unwrap();
            let s = client.fetch_snapshot().unwrap();
            assert!(s.watchdog_active);
        }

        // Final tick expires watchdog and reverts to Balanced (0 mV)
        client.tick().unwrap();
        let after = client.fetch_snapshot().unwrap();
        assert!(!after.watchdog_active);
        assert!(!after.dirty);
        let core_mv = after
            .fivr
            .unwrap()
            .into_iter()
            .find(|r| r.plane == VoltagePlane::Core)
            .unwrap()
            .offset_mv;
        assert!((core_mv - 0.0).abs() < 0.5);
    }

    #[test]
    fn mock_client_safe_mode_blocks_mutations_until_cleared_and_tracks_bios_lock() {
        let client = MockGuiClient::new_safe_mode();
        let snap = client.fetch_snapshot().unwrap();
        assert!(snap.safe_mode);
        assert!(client.set_profile("Performance", false).is_err());
        assert!(client.revert().is_err());
        assert!(client.clear_limit_reasons().is_err());

        client.clear_safe_mode().unwrap();
        assert!(!client.fetch_snapshot().unwrap().safe_mode);

        client.set_fivr_bios_locked(true);
        let report = client.set_profile("Performance", false).unwrap();
        assert!(report.fivr.iter().any(|r| r.bios_locked));
        let snap_locked = client.fetch_snapshot().unwrap();
        assert!(snap_locked.fivr_locked_planes.contains(&VoltagePlane::Core));
    }

    #[test]
    fn mock_client_supports_config_edit_and_validates() {
        let client = MockGuiClient::new();
        assert!(client.supports_config_edit());

        let mut cfg = client.fetch_snapshot().unwrap().config;
        cfg.ac_profile = "MissingProfile".to_string();
        assert!(client.update_config(cfg.clone()).is_err());

        cfg.ac_profile = "Performance".to_string();
        cfg.enforce_interval_secs = 10;
        client.update_config(cfg).unwrap();

        let snap = client.fetch_snapshot().unwrap();
        assert_eq!(snap.config.ac_profile, "Performance");
        assert_eq!(snap.config.enforce_interval_secs, 10);
    }

    #[test]
    fn daemon_status_view_deserializes_linvoltd_json_schema() {
        let json = r#"{
            "safe_mode": false,
            "active_profile": "Performance",
            "dirty": true,
            "watchdog": { "active": true, "remaining_secs": 12 },
            "hardware": {
                "access_mode": "ReadWrite",
                "msr_access": "Available",
                "fivr": [{ "plane": "Core", "offset_mv": -50.0 }],
                "tpl": null,
                "thermal": null,
                "hwp": null,
                "telemetry": {
                    "package_power_w": 42.5,
                    "package_temp_c": 65.0,
                    "core_temps_c": [60.0, 62.0],
                    "core_freqs_mhz": [3600, 3500],
                    "limit_reasons": null
                },
                "notes": ["FIVR nominal"]
            }
        }"#;
        let parsed: DaemonStatusView = serde_json::from_str(json).unwrap();
        assert!(!parsed.safe_mode);
        assert_eq!(parsed.active_profile, "Performance");
        assert!(parsed.dirty);
        assert!(parsed.watchdog.active);
        assert_eq!(parsed.watchdog.remaining_secs, 12);
        assert_eq!(parsed.hardware.msr_access, MsrAccess::Available);
        assert_eq!(parsed.hardware.telemetry.package_power_w, Some(42.5));
        assert_eq!(parsed.hardware.notes, vec!["FIVR nominal".to_string()]);
    }

    #[test]
    fn hydrate_active_profile_from_status_populates_custom_and_edited_profiles_and_drops_deleted() {
        use linvolt_core::hwp::DomainState;

        let make_status = |active_profile: &str, core_mv: f64, pl1_w: f64| DaemonStatusView {
            safe_mode: false,
            active_profile: active_profile.to_string(),
            dirty: true,
            watchdog: WatchdogStatusView {
                active: false,
                remaining_secs: 0,
            },
            hardware: HardwareStatusView {
                access_mode: AccessMode::ReadWrite,
                msr_access: MsrAccess::Available,
                fivr: Some(vec![
                    PlaneReading {
                        plane: VoltagePlane::Core,
                        offset_mv: core_mv,
                    },
                    PlaneReading {
                        plane: VoltagePlane::Cache,
                        offset_mv: -45.0,
                    },
                    PlaneReading {
                        plane: VoltagePlane::Gpu,
                        offset_mv: 12.0, // clamped to 0.0
                    },
                ]),
                tpl: Some(TplState {
                    pl1: PowerLimit {
                        watts: pl1_w,
                        tau_secs: 28.0,
                        enabled: true,
                        clamped: true,
                    },
                    pl2: PowerLimit {
                        watts: 450.0, // clamped to MAX_POWER_WATTS (300.0)
                        tau_secs: 0.00244,
                        enabled: true,
                        clamped: false,
                    },
                    locked: true,
                    mmio_pl1_w: Some(55.0),
                    mmio_pl2_w: None,
                }),
                thermal: Some(ThermalState {
                    bd_prochot_enabled: false,
                    tjmax_c: 100,
                    prochot_offset_c: 8,
                    turbo_disabled: true,
                }),
                hwp: Some(HwpState {
                    is_hybrid: true,
                    domains: vec![
                        DomainState {
                            domain: CoreDomain::PCore,
                            policies: vec![0, 1],
                            hw_min_mhz: 800,
                            hw_max_mhz: 4600,
                            scaling_min_mhz: 1200,
                            scaling_max_mhz: 4200,
                            epp: Some("performance".to_string()),
                            available_epp: vec![
                                "performance".to_string(),
                                "balance_performance".to_string(),
                            ],
                        },
                        DomainState {
                            domain: CoreDomain::ECore,
                            policies: vec![2, 3],
                            hw_min_mhz: 800,
                            hw_max_mhz: 3400,
                            scaling_min_mhz: 800,
                            scaling_max_mhz: 3000,
                            epp: Some("performance".to_string()),
                            available_epp: vec![
                                "performance".to_string(),
                                "balance_performance".to_string(),
                            ],
                        },
                    ],
                }),
                telemetry: TelemetrySnapshot {
                    package_power_w: Some(42.0),
                    package_temp_c: Some(64.0),
                    core_temps_c: vec![60.0],
                    core_freqs_mhz: vec![3600],
                    limit_reasons: None,
                },
                notes: vec![],
            },
        };

        // 1. Custom profile ("CustomGaming") with built-in "Battery" deleted from list_profiles()
        let profiles = vec![
            "CustomGaming".to_string(),
            "Default".to_string(),
            "Performance".to_string(),
        ];
        let cfg1 = hydrate_active_profile_from_status(
            &make_status("CustomGaming", -85.0, 95.0),
            &profiles,
        );
        assert!(!cfg1.profiles.contains_key("Battery"));
        assert!(!cfg1.profiles.contains_key("Balanced"));
        assert!(cfg1.profiles.contains_key("Default"));

        let custom = &cfg1.profiles["CustomGaming"];
        assert_eq!(custom.fivr.get(&VoltagePlane::Core).copied(), Some(-85.0));
        assert_eq!(custom.fivr.get(&VoltagePlane::Cache).copied(), Some(-45.0));
        assert_eq!(custom.fivr.get(&VoltagePlane::Gpu).copied(), Some(0.0));

        let tpl = custom.tpl.as_ref().unwrap();
        assert_eq!(tpl.pl1.as_ref().unwrap().watts, 95.0);
        assert_eq!(tpl.pl2.as_ref().unwrap().watts, MAX_POWER_WATTS);
        // MSR PL1 (95 W) != MMIO PL1 (55 W), so sync_mmio must hydrate as false
        // to avoid overwriting the OEM 55 W MMIO limit on unrelated edits.
        assert!(!tpl.sync_mmio);
        assert!(!tpl.allow_lock);

        // When MSR and MMIO match (both 55 W), sync_mmio hydrates as true.
        let cfg_matched = hydrate_active_profile_from_status(
            &make_status("CustomGaming", -85.0, 55.0),
            &profiles,
        );
        assert!(
            cfg_matched.profiles["CustomGaming"]
                .tpl
                .as_ref()
                .unwrap()
                .sync_mmio
        );

        let thermal = custom.thermal.as_ref().unwrap();
        assert_eq!(thermal.bd_prochot_enabled, Some(false));
        assert_eq!(thermal.prochot_offset_c, Some(8));
        assert_eq!(thermal.turbo_disabled, Some(true));

        let hwp = custom.hwp.as_ref().unwrap();
        assert_eq!(hwp.epp.as_deref(), Some("performance"));
        assert_eq!(
            hwp.p_core_freq,
            Some(FreqBounds {
                min_mhz: 1200,
                max_mhz: 4200
            })
        );
        assert_eq!(
            hwp.e_core_freq,
            Some(FreqBounds {
                min_mhz: 800,
                max_mhz: 3000
            })
        );
        assert_eq!(hwp.global_freq, None);

        // 2. Edited built-in "Performance" profile reflects live hardware instead of static defaults
        let cfg2 =
            hydrate_active_profile_from_status(&make_status("Performance", -90.0, 2.0), &profiles);
        let perf = &cfg2.profiles["Performance"];
        assert_eq!(perf.fivr.get(&VoltagePlane::Core).copied(), Some(-90.0));
        assert_eq!(
            perf.tpl.as_ref().unwrap().pl1.as_ref().unwrap().watts,
            MIN_POWER_WATTS
        );
    }

    #[test]
    fn dbus_client_validation_rejects_positive_fivr_offset_before_serialization() {
        let mut profile = Profile::default();
        profile.fivr.insert(VoltagePlane::Core, 10.0);
        let err = validate_profile_before_dbus(&profile).unwrap_err();
        assert!(
            err.to_lowercase().contains("fivr") || err.to_lowercase().contains("safety"),
            "unexpected validation error: {err}"
        );

        let mut valid = Profile::default();
        valid.fivr.insert(VoltagePlane::Core, -50.0);
        valid.fivr.insert(VoltagePlane::Gpu, 0.0);
        assert!(validate_profile_before_dbus(&valid).is_ok());
    }

    #[test]
    fn parse_cpu_model_name_cleans_intel_brand_string() {
        let sample = "processor\t: 0\nvendor_id\t: GenuineIntel\nmodel name\t: 13th Gen Intel(R) Core(TM) i5-13450HX\n";
        assert_eq!(
            parse_cpu_model_name(sample).as_deref(),
            Some("13th Gen Intel Core i5-13450HX")
        );
        assert_eq!(parse_cpu_model_name("processor : 0\n"), None);
    }
}
