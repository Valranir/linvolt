//! CLI frontend for `linvolt-core` and `linvoltd` (`org.linvolt.Daemon1`).

use std::collections::BTreeMap;
use std::error::Error;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use clap::{Args, Parser, Subcommand, ValueEnum};
use linvolt_core::backend::linux::LinuxBackend;
use linvolt_core::backend::mock::MockBackend;
use linvolt_core::backend::{AccessMode, HardwareBackend, MsrAccess};
use linvolt_core::bench::{run_benchmark, BenchConfig, BenchPreset};
use linvolt_core::config::{Config, HardwareBaseline, Profile};
use linvolt_core::error::LinvoltError;
use linvolt_core::fivr::{read_plane, PlaneReading, VoltagePlane};
use linvolt_core::hwp::{read_hwp, HwpConfig, HwpState};
use linvolt_core::telemetry::{PowerMeter, TelemetrySnapshot};
use linvolt_core::thermal::{read_thermal, ThermalConfig, ThermalState};
use linvolt_core::throttlestop::{
    parse_throttlestop_ini_file, select_imported_profile, ThrottleStopImportReport,
};
use linvolt_core::tpl::{
    read_tpl, PowerLimit, TplConfig, TplState, MAX_POWER_WATTS, MIN_POWER_WATTS,
};
use linvolt_core::{apply_resolved_profile, ApplyReport};
use serde::Deserialize;

const DAEMON_BUS_NAME: &str = "org.linvolt.Daemon1";

#[zbus::proxy(
    interface = "org.linvolt.Daemon1",
    default_service = "org.linvolt.Daemon1",
    default_path = "/org/linvolt/Daemon1",
    gen_async = false,
    gen_blocking = true
)]
trait Daemon1 {
    fn get_status_json(&self) -> zbus::Result<String>;
    fn list_profiles(&self) -> zbus::Result<Vec<String>>;
    fn get_active_profile(&self) -> zbus::Result<String>;
    fn get_safe_mode(&self) -> zbus::Result<bool>;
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

#[derive(Debug, Parser)]
#[command(
    name = "linvolt-cli",
    version,
    about = "Hardware-safe Intel CPU tuning CLI"
)]
struct Cli {
    /// Use the in-memory mock hardware backend (for development/testing).
    #[arg(long, global = true, hide = true)]
    mock: bool,

    /// Access real Linux MSR and sysfs hardware directly (requires root).
    #[arg(long, global = true, conflicts_with = "mock")]
    direct: bool,

    /// Connect to the user session D-Bus instead of the system bus.
    #[arg(long, global = true)]
    session_bus: bool,

    /// Force strict read-only backend mode (rejects all writes).
    #[arg(long, global = true)]
    read_only: bool,

    /// Plan all writes without mutating hardware registers or sysfs.
    #[arg(long, global = true)]
    dry_run: bool,

    /// Output machine-readable JSON.
    #[arg(long, global = true)]
    json: bool,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Read current FIVR, TPL, thermal, HWP, and telemetry status.
    Status,

    /// Set individual voltage, power limit, thermal, or HWP parameters directly.
    Set(SetArgs),

    /// Apply a named tuning profile from configuration.
    Apply {
        /// Profile name to apply (e.g., Default, Balanced, Performance, Battery).
        #[arg(long)]
        profile: String,

        /// Path to TOML configuration file (defaults to built-in or daemon config).
        #[arg(long)]
        config: Option<PathBuf>,

        /// Opt in to setting hardware lock bits (e.g., MSR 0x610 bit 63).
        #[arg(long)]
        allow_lock: bool,

        /// Skip the daemon rollback watchdog when applying a custom profile via D-Bus.
        #[arg(long)]
        no_confirm: bool,
    },

    /// Manage tuning profiles via linvoltd (or built-in profiles in --mock/--direct mode).
    Profile {
        #[command(subcommand)]
        action: ProfileAction,
    },

    /// Inspect or clear crash-guard Safe Mode in linvoltd.
    SafeMode {
        #[command(subcommand)]
        action: SafeModeAction,
    },

    /// Confirm a pending transient apply on linvoltd before the watchdog reverts.
    Confirm,

    /// Persist the active transient profile to linvoltd's configuration file.
    Save,

    /// Revert linvoltd to the previous profile state.
    Revert,

    /// Run deterministic multi-threaded CPU stability benchmark (TS Bench).
    Bench {
        /// Number of worker threads (defaults to available hardware parallelism).
        #[arg(long)]
        threads: Option<usize>,

        /// Benchmark duration preset.
        #[arg(long, value_enum, default_value_t = CliBenchPreset::Standard)]
        preset: CliBenchPreset,
    },

    /// Import voltage, power limit, thermal, and EPP settings from a Windows ThrottleStop.ini file.
    ImportThrottlestop {
        /// Path to ThrottleStop.ini.
        path: PathBuf,

        /// Specific ThrottleStop profile name to apply (defaults to active profile in INI).
        #[arg(long)]
        profile: Option<String>,

        /// Apply the selected imported profile immediately (default is safe preview only).
        #[arg(long)]
        apply: bool,

        /// Skip the daemon 15s rollback watchdog when applying via linvoltd.
        #[arg(long)]
        no_confirm: bool,
    },
}

#[derive(Debug, Clone, Args)]
struct SetArgs {
    /// CPU Core voltage offset in mV (e.g., --core -50, range [-250, 0]).
    #[arg(long, allow_hyphen_values = true, value_name = "MV")]
    core: Option<f64>,

    /// Intel GPU voltage offset in mV (range [-250, 0]).
    #[arg(long, allow_hyphen_values = true, value_name = "MV")]
    gpu: Option<f64>,

    /// CPU Cache / Ring voltage offset in mV (range [-250, 0]).
    #[arg(long, allow_hyphen_values = true, value_name = "MV")]
    cache: Option<f64>,

    /// System Agent / Uncore voltage offset in mV (range [-250, 0]).
    #[arg(long, allow_hyphen_values = true, value_name = "MV")]
    uncore: Option<f64>,

    /// Analog I/O voltage offset in mV (range [-250, 0]).
    #[arg(long, allow_hyphen_values = true, value_name = "MV")]
    analog_io: Option<f64>,

    /// Sustained package power limit PL1 in watts (5..300 W).
    #[arg(long, value_name = "WATTS")]
    pl1: Option<f64>,

    /// PL1 averaging time window tau in seconds.
    #[arg(long, value_name = "SECS")]
    pl1_tau: Option<f64>,

    /// Enable or disable PL1 (true/false).
    #[arg(long, value_name = "BOOL")]
    pl1_enable: Option<bool>,

    /// Enable or disable PL1 clamping below requested P-state (true/false).
    #[arg(long, value_name = "BOOL")]
    pl1_clamp: Option<bool>,

    /// Short-burst package power limit PL2 in watts (5..300 W).
    #[arg(long, value_name = "WATTS")]
    pl2: Option<f64>,

    /// PL2 averaging time window tau in seconds.
    #[arg(long, value_name = "SECS")]
    pl2_tau: Option<f64>,

    /// Enable or disable PL2 (true/false).
    #[arg(long, value_name = "BOOL")]
    pl2_enable: Option<bool>,

    /// Enable or disable PL2 clamping (true/false).
    #[arg(long, value_name = "BOOL")]
    pl2_clamp: Option<bool>,

    /// Mirror PL1/PL2 limits to intel-rapl-mmio sysfs (true/false).
    #[arg(long, value_name = "BOOL")]
    sync_mmio: Option<bool>,

    /// Enable or disable BD PROCHOT (true/false).
    #[arg(long, value_name = "BOOL")]
    bd_prochot: Option<bool>,

    /// PROCHOT offset below factory TjMax in C (0..63).
    #[arg(long, value_name = "CELSIUS")]
    prochot_offset: Option<u8>,

    /// Disable Intel Turbo Boost (true/false).
    #[arg(long, value_name = "BOOL")]
    disable_turbo: Option<bool>,

    /// Speed Shift Energy Performance Preference (e.g., performance, balance_performance, balance_power, power, or 0..255).
    #[arg(long, value_name = "VALUE")]
    epp: Option<String>,

    /// Opt in to setting hardware lock bits (e.g., MSR 0x610 bit 63).
    #[arg(long)]
    allow_lock: bool,

    /// Skip the daemon 15s rollback watchdog when applying via linvoltd.
    #[arg(long)]
    no_confirm: bool,
}

impl SetArgs {
    fn has_any_setting(&self) -> bool {
        self.has_fivr() || self.has_tpl() || self.has_thermal() || self.epp.is_some()
    }

    fn has_fivr(&self) -> bool {
        self.core.is_some()
            || self.gpu.is_some()
            || self.cache.is_some()
            || self.uncore.is_some()
            || self.analog_io.is_some()
    }

    fn has_tpl(&self) -> bool {
        self.pl1.is_some()
            || self.pl1_tau.is_some()
            || self.pl1_enable.is_some()
            || self.pl1_clamp.is_some()
            || self.pl2.is_some()
            || self.pl2_tau.is_some()
            || self.pl2_enable.is_some()
            || self.pl2_clamp.is_some()
            || self.sync_mmio.is_some()
    }

    fn has_thermal(&self) -> bool {
        self.bd_prochot.is_some() || self.prochot_offset.is_some() || self.disable_turbo.is_some()
    }
}

#[derive(Debug, Subcommand)]
enum ProfileAction {
    /// List available tuning profiles.
    List,

    /// Activate a named profile on linvoltd (or apply in --mock/--direct mode).
    Set {
        /// Profile name to activate.
        name: String,

        /// Opt in to setting hardware lock bits (e.g., MSR 0x610 bit 63).
        #[arg(long)]
        allow_lock: bool,
    },
}

#[derive(Debug, Subcommand)]
enum SafeModeAction {
    /// Query whether crash-guard Safe Mode is currently active.
    Status,

    /// Clear crash-guard Safe Mode without applying hardware changes.
    Clear,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum CliBenchPreset {
    Quick,
    Standard,
    Extended,
}

impl From<CliBenchPreset> for BenchPreset {
    fn from(value: CliBenchPreset) -> Self {
        match value {
            CliBenchPreset::Quick => Self::Quick,
            CliBenchPreset::Standard => Self::Standard,
            CliBenchPreset::Extended => Self::Extended,
        }
    }
}

fn resolve_access_mode(cli: &Cli) -> AccessMode {
    if cli.read_only {
        AccessMode::ReadOnly
    } else if cli.dry_run {
        AccessMode::DryRun
    } else {
        AccessMode::ReadWrite
    }
}

fn build_backend(cli: &Cli) -> Option<Box<dyn HardwareBackend>> {
    let mode = resolve_access_mode(cli);
    if cli.mock {
        Some(Box::new(MockBackend::new_i5_13450hx(mode)))
    } else if cli.direct {
        Some(Box::new(LinuxBackend::new(mode)))
    } else {
        None
    }
}

/// Refuses `--direct` hardware writes when `linvoltd` owns `org.linvolt.Daemon1` on system D-Bus.
fn check_direct_write_guard<F>(
    read_only: bool,
    dry_run: bool,
    daemon_running_check: F,
) -> Result<(), Box<dyn Error>>
where
    F: FnOnce() -> Result<bool, Box<dyn Error>>,
{
    if read_only || dry_run {
        return Ok(());
    }
    if daemon_running_check()? {
        return Err(format!(
            "refusing --direct write while linvoltd is active on system D-Bus ({DAEMON_BUS_NAME}); omit --direct to use D-Bus mode or stop linvoltd first"
        )
        .into());
    }
    Ok(())
}

fn is_daemon_running_on_system_bus() -> Result<bool, Box<dyn Error>> {
    let Ok(conn) = zbus::blocking::Connection::system() else {
        return Ok(false);
    };
    let Ok(proxy) = zbus::blocking::fdo::DBusProxy::new(&conn) else {
        return Ok(false);
    };
    let name: zbus::names::BusName<'_> = DAEMON_BUS_NAME.try_into()?;
    Ok(proxy.name_has_owner(name).unwrap_or(false))
}

fn enforce_direct_write_guard_if_needed(cli: &Cli) -> Result<(), Box<dyn Error>> {
    if cli.direct {
        check_direct_write_guard(cli.read_only, cli.dry_run, is_daemon_running_on_system_bus)?;
    }
    Ok(())
}

trait DaemonClient {
    fn get_status_json(&self) -> Result<String, Box<dyn Error>>;
    fn list_profiles(&self) -> Result<Vec<String>, Box<dyn Error>>;
    fn get_active_profile(&self) -> Result<String, Box<dyn Error>>;
    fn get_safe_mode(&self) -> Result<bool, Box<dyn Error>>;
    fn set_profile(&self, name: &str, allow_lock: bool) -> Result<String, Box<dyn Error>>;
    fn apply_profile_json(
        &self,
        profile_json: &str,
        allow_lock: bool,
        with_watchdog: bool,
    ) -> Result<String, Box<dyn Error>>;
    fn confirm_apply(&self) -> Result<(), Box<dyn Error>>;
    fn save_active_profile(&self) -> Result<(), Box<dyn Error>>;
    fn revert(&self) -> Result<(), Box<dyn Error>>;
    fn clear_safe_mode(&self) -> Result<(), Box<dyn Error>>;
}

impl DaemonClient for Daemon1Proxy<'static> {
    fn get_status_json(&self) -> Result<String, Box<dyn Error>> {
        Daemon1Proxy::get_status_json(self).map_err(|err| wrap_dbus_err("GetStatusJson", err))
    }

    fn list_profiles(&self) -> Result<Vec<String>, Box<dyn Error>> {
        Daemon1Proxy::list_profiles(self).map_err(|err| wrap_dbus_err("ListProfiles", err))
    }

    fn get_active_profile(&self) -> Result<String, Box<dyn Error>> {
        Daemon1Proxy::get_active_profile(self).map_err(|err| wrap_dbus_err("GetActiveProfile", err))
    }

    fn get_safe_mode(&self) -> Result<bool, Box<dyn Error>> {
        Daemon1Proxy::get_safe_mode(self).map_err(|err| wrap_dbus_err("GetSafeMode", err))
    }

    fn set_profile(&self, name: &str, allow_lock: bool) -> Result<String, Box<dyn Error>> {
        Daemon1Proxy::set_profile(self, name, allow_lock)
            .map_err(|err| wrap_dbus_err("SetProfile", err))
    }

    fn apply_profile_json(
        &self,
        profile_json: &str,
        allow_lock: bool,
        with_watchdog: bool,
    ) -> Result<String, Box<dyn Error>> {
        Daemon1Proxy::apply_profile_json(self, profile_json, allow_lock, with_watchdog)
            .map_err(|err| wrap_dbus_err("ApplyProfileJson", err))
    }

    fn confirm_apply(&self) -> Result<(), Box<dyn Error>> {
        Daemon1Proxy::confirm_apply(self).map_err(|err| wrap_dbus_err("ConfirmApply", err))
    }

    fn save_active_profile(&self) -> Result<(), Box<dyn Error>> {
        Daemon1Proxy::save_active_profile(self)
            .map_err(|err| wrap_dbus_err("SaveActiveProfile", err))
    }

    fn revert(&self) -> Result<(), Box<dyn Error>> {
        Daemon1Proxy::revert(self).map_err(|err| wrap_dbus_err("Revert", err))
    }

    fn clear_safe_mode(&self) -> Result<(), Box<dyn Error>> {
        Daemon1Proxy::clear_safe_mode(self).map_err(|err| wrap_dbus_err("ClearSafeMode", err))
    }
}

fn connect_daemon(session_bus: bool) -> Result<Daemon1Proxy<'static>, Box<dyn Error>> {
    let bus_label = if session_bus { "session" } else { "system" };
    let conn = if session_bus {
        zbus::blocking::Connection::session()
    } else {
        zbus::blocking::Connection::system()
    }
    .map_err(|err| format!("failed to connect to {bus_label} D-Bus for linvoltd: {err}"))?;

    Daemon1Proxy::new(&conn)
        .map_err(|err| format!("failed to create {DAEMON_BUS_NAME} proxy: {err}").into())
}

fn wrap_dbus_err(action: &str, err: zbus::Error) -> Box<dyn Error> {
    format!("linvoltd D-Bus {action} failed (is linvoltd running?): {err}").into()
}

fn run_status(backend: &dyn HardwareBackend, json: bool) -> Result<(), Box<dyn Error>> {
    let mut notes = Vec::new();

    let mut fivr_readings = Vec::with_capacity(VoltagePlane::ALL.len());
    let mut fivr_available = true;
    for plane in VoltagePlane::ALL {
        match read_plane(backend, plane) {
            Ok(reading) => fivr_readings.push(reading),
            Err(LinvoltError::ReadOnlyMode) => {
                notes.push(
                    "FIVR readback skipped in --read-only/--dry-run mode (OC mailbox 0x150 requires live read-command write)"
                        .to_string(),
                );
                fivr_available = false;
                break;
            }
            Err(LinvoltError::MsrUnavailable(access)) => {
                notes.push(format!("FIVR offsets unavailable: MSR access {access}"));
                fivr_available = false;
                break;
            }
            Err(err) => return Err(Box::new(err)),
        }
    }
    let fivr = if fivr_available {
        Some(fivr_readings)
    } else {
        None
    };

    let tpl = match read_tpl(backend) {
        Ok(state) => Some(state),
        Err(LinvoltError::MsrUnavailable(access)) => {
            notes.push(format!("TPL limits unavailable: MSR access {access}"));
            None
        }
        Err(err) => return Err(Box::new(err)),
    };

    let thermal = match read_thermal(backend) {
        Ok(state) => Some(state),
        Err(LinvoltError::MsrUnavailable(access)) => {
            notes.push(format!("Thermal state unavailable: MSR access {access}"));
            None
        }
        Err(err) => return Err(Box::new(err)),
    };

    let hwp = match read_hwp(backend) {
        Ok(state) => Some(state),
        Err(LinvoltError::Io { .. } | LinvoltError::Parse(_)) => {
            notes.push("HWP cpufreq state unavailable".to_string());
            None
        }
        Err(err) => return Err(Box::new(err)),
    };

    let mut power_meter = PowerMeter::new();
    let telemetry = TelemetrySnapshot::capture(backend, &mut power_meter);

    if json {
        let payload = serde_json::json!({
            "access_mode": backend.access_mode(),
            "msr_access": backend.msr_access(),
            "fivr": fivr,
            "tpl": tpl,
            "thermal": thermal,
            "hwp": hwp,
            "telemetry": telemetry,
            "notes": notes,
        });
        println!("{}", serde_json::to_string_pretty(&payload)?);
    } else {
        println!(
            "linvolt {} (mode: {}, msr: {})",
            linvolt_core::crate_version(),
            backend.access_mode(),
            backend.msr_access()
        );
        print_hardware_sections_human(&fivr, &tpl, &thermal, &hwp, &telemetry, &notes);
    }

    Ok(())
}

fn run_dbus_status(client: &dyn DaemonClient, json: bool) -> Result<(), Box<dyn Error>> {
    let raw = client.get_status_json()?;

    if json {
        let parsed: serde_json::Value = serde_json::from_str(&raw)?;
        println!("{}", serde_json::to_string_pretty(&parsed)?);
        return Ok(());
    }

    let status: DaemonStatusView = serde_json::from_str(&raw)?;
    let watchdog_desc = if status.watchdog.active {
        format!("active ({}s left)", status.watchdog.remaining_secs)
    } else {
        "inactive".to_string()
    };
    println!(
        "linvolt {} (daemon, profile: {}, safe_mode: {}, dirty: {}, watchdog: {}, mode: {}, msr: {})",
        linvolt_core::crate_version(),
        status.active_profile,
        status.safe_mode,
        status.dirty,
        watchdog_desc,
        status.hardware.access_mode,
        status.hardware.msr_access
    );
    print_hardware_sections_human(
        &status.hardware.fivr,
        &status.hardware.tpl,
        &status.hardware.thermal,
        &status.hardware.hwp,
        &status.hardware.telemetry,
        &status.hardware.notes,
    );
    Ok(())
}

fn print_hardware_sections_human(
    fivr: &Option<Vec<PlaneReading>>,
    tpl: &Option<TplState>,
    thermal: &Option<ThermalState>,
    hwp: &Option<HwpState>,
    telemetry: &TelemetrySnapshot,
    notes: &[String],
) {
    println!("\nFIVR Voltage Offsets:");
    match fivr {
        Some(readings) => {
            for r in readings {
                println!("  {:<10}: {:+.2} mV", r.plane.to_string(), r.offset_mv);
            }
        }
        None => println!("  unavailable"),
    }

    println!("\nTurbo Power Limits (TPL):");
    match tpl {
        Some(state) => {
            println!(
                "  PL1: {:.1} W (tau {:.3} s, enabled={}, clamped={})",
                state.pl1.watts, state.pl1.tau_secs, state.pl1.enabled, state.pl1.clamped
            );
            println!(
                "  PL2: {:.1} W (tau {:.5} s, enabled={}, clamped={})",
                state.pl2.watts, state.pl2.tau_secs, state.pl2.enabled, state.pl2.clamped
            );
            println!("  Locked: {}", state.locked);
            if let (Some(p1), Some(p2)) = (state.mmio_pl1_w, state.mmio_pl2_w) {
                println!("  MMIO: PL1={p1:.1} W, PL2={p2:.1} W");
            }
        }
        None => println!("  unavailable"),
    }

    println!("\nThermal:");
    match thermal {
        Some(state) => {
            println!(
                "  TjMax: {} C, PROCHOT offset: {} C, BD PROCHOT: {}, Turbo disabled: {}",
                state.tjmax_c,
                state.prochot_offset_c,
                state.bd_prochot_enabled,
                state.turbo_disabled
            );
        }
        None => println!("  unavailable"),
    }

    println!("\nHWP / CPUFreq:");
    match hwp {
        Some(state) => {
            println!("  Hybrid topology: {}", state.is_hybrid);
            for d in &state.domains {
                println!(
                    "  {:?} (policies={}): {}-{} MHz (hw {}-{} MHz), EPP={}",
                    d.domain,
                    d.policies.len(),
                    d.scaling_min_mhz,
                    d.scaling_max_mhz,
                    d.hw_min_mhz,
                    d.hw_max_mhz,
                    d.epp.as_deref().unwrap_or("none")
                );
            }
        }
        None => println!("  unavailable"),
    }

    println!("\nTelemetry:");
    if let Some(pkg_temp) = telemetry.package_temp_c {
        println!("  Package Temp: {pkg_temp:.1} C");
    }
    if !telemetry.core_temps_c.is_empty() {
        let max_core = telemetry
            .core_temps_c
            .iter()
            .copied()
            .fold(f64::NEG_INFINITY, f64::max);
        println!(
            "  Core Temps ({} cores): max {max_core:.1} C",
            telemetry.core_temps_c.len()
        );
    }
    if !telemetry.core_freqs_mhz.is_empty() {
        let max_freq = telemetry.core_freqs_mhz.iter().copied().max().unwrap_or(0);
        println!(
            "  Core Freqs ({} threads): peak {max_freq} MHz",
            telemetry.core_freqs_mhz.len()
        );
    }
    if let Some(lr) = telemetry.limit_reasons {
        println!(
            "  Limit Reasons (active/latched): thermal={}/{}, prochot={}/{}, pl1={}/{}, pl2={}/{}, edp={}/{}, vr={}/{}",
            lr.thermal.active,
            lr.thermal.latched,
            lr.prochot.active,
            lr.prochot.latched,
            lr.pl1.active,
            lr.pl1.latched,
            lr.pl2.active,
            lr.pl2.latched,
            lr.edp_other.active,
            lr.edp_other.latched,
            lr.vr_thermal.active,
            lr.vr_thermal.latched,
        );
    }

    if !notes.is_empty() {
        println!("\nNotes:");
        for note in notes {
            println!("  - {note}");
        }
    }
}

fn load_config(path: Option<PathBuf>) -> Result<Config, Box<dyn Error>> {
    match path {
        Some(path) => {
            let raw = std::fs::read_to_string(&path)
                .map_err(|err| format!("failed to read config '{}': {err}", path.display()))?;
            let parsed: Config = toml::from_str(&raw)
                .map_err(|err| format!("failed to parse config '{}': {err}", path.display()))?;
            parsed.validate()?;
            Ok(parsed)
        }
        None => Ok(Config::default_builtin()),
    }
}

fn print_apply_output(
    mode: AccessMode,
    profile_name: &str,
    report: &ApplyReport,
    json: bool,
) -> Result<(), Box<dyn Error>> {
    if json {
        println!("{}", serde_json::to_string_pretty(report)?);
    } else {
        print_apply_human(mode, profile_name, report);
    }
    Ok(())
}

fn clamp_hw_power_limit(mut limit: PowerLimit) -> PowerLimit {
    if !limit.watts.is_finite() {
        limit.watts = MIN_POWER_WATTS;
    } else {
        limit.watts = limit.watts.clamp(MIN_POWER_WATTS, MAX_POWER_WATTS);
    }
    if !limit.tau_secs.is_finite() || limit.tau_secs <= 0.0 {
        limit.tau_secs = 1.0;
    }
    limit
}

fn build_profile_from_set_args(
    args: &SetArgs,
    current_fivr: Option<&[PlaneReading]>,
    current_tpl: Option<&TplState>,
    current_thermal: Option<&ThermalState>,
) -> Result<Profile, Box<dyn Error>> {
    if !args.has_any_setting() {
        return Err(
            "no settings specified; run 'linvolt-cli set --help' to see available options".into(),
        );
    }

    let mut fivr = BTreeMap::new();
    if let Some(readings) = current_fivr {
        for r in readings {
            if r.offset_mv.is_finite() {
                fivr.insert(r.plane, r.offset_mv.clamp(-250.0, 0.0));
            }
        }
    }
    for (plane, val) in [
        (VoltagePlane::Core, args.core),
        (VoltagePlane::Gpu, args.gpu),
        (VoltagePlane::Cache, args.cache),
        (VoltagePlane::Uncore, args.uncore),
        (VoltagePlane::AnalogIo, args.analog_io),
    ] {
        if let Some(mv) = val {
            fivr.insert(plane, mv);
        }
    }

    let tpl = if args.has_tpl() {
        let base_pl1 = current_tpl
            .map(|t| clamp_hw_power_limit(t.pl1.clone()))
            .unwrap_or(PowerLimit {
                watts: 45.0,
                tau_secs: 28.0,
                enabled: true,
                clamped: true,
            });
        let base_pl2 = current_tpl
            .map(|t| clamp_hw_power_limit(t.pl2.clone()))
            .unwrap_or(PowerLimit {
                watts: 90.0,
                tau_secs: 0.00244,
                enabled: true,
                clamped: false,
            });
        let base_sync_mmio = current_tpl.is_some_and(linvolt_core::tpl::mmio_matches_msr);

        Some(TplConfig {
            pl1: Some(PowerLimit {
                watts: args.pl1.unwrap_or(base_pl1.watts),
                tau_secs: args.pl1_tau.unwrap_or(base_pl1.tau_secs),
                enabled: args.pl1_enable.unwrap_or(base_pl1.enabled),
                clamped: args.pl1_clamp.unwrap_or(base_pl1.clamped),
            }),
            pl2: Some(PowerLimit {
                watts: args.pl2.unwrap_or(base_pl2.watts),
                tau_secs: args.pl2_tau.unwrap_or(base_pl2.tau_secs),
                enabled: args.pl2_enable.unwrap_or(base_pl2.enabled),
                clamped: args.pl2_clamp.unwrap_or(base_pl2.clamped),
            }),
            sync_mmio: args.sync_mmio.unwrap_or(base_sync_mmio),
            allow_lock: args.allow_lock,
        })
    } else {
        None
    };

    let thermal = if args.has_thermal() {
        Some(ThermalConfig {
            bd_prochot_enabled: args
                .bd_prochot
                .or_else(|| current_thermal.map(|t| t.bd_prochot_enabled)),
            prochot_offset_c: args
                .prochot_offset
                .or_else(|| current_thermal.map(|t| t.prochot_offset_c)),
            turbo_disabled: args
                .disable_turbo
                .or_else(|| current_thermal.map(|t| t.turbo_disabled)),
        })
    } else {
        None
    };

    let hwp = args.epp.as_ref().map(|epp| HwpConfig {
        epp: Some(epp.clone()),
        p_core_freq: None,
        e_core_freq: None,
        global_freq: None,
    });

    Ok(Profile {
        fivr,
        tpl,
        thermal,
        hwp,
    })
}

fn run_set(
    backend: &dyn HardwareBackend,
    args: &SetArgs,
    json: bool,
) -> Result<(), Box<dyn Error>> {
    if !args.has_any_setting() {
        return Err(
            "no settings specified; run 'linvolt-cli set --help' to see available options".into(),
        );
    }

    let mut current_fivr = Vec::new();
    for plane in VoltagePlane::ALL {
        match read_plane(backend, plane) {
            Ok(reading) => current_fivr.push(reading),
            Err(LinvoltError::ReadOnlyMode | LinvoltError::MsrUnavailable(_)) => break,
            Err(err) => return Err(Box::new(err)),
        }
    }
    let current_tpl = read_tpl(backend).ok();
    let current_thermal = read_thermal(backend).ok();

    let profile = build_profile_from_set_args(
        args,
        (!current_fivr.is_empty()).then_some(current_fivr.as_slice()),
        current_tpl.as_ref(),
        current_thermal.as_ref(),
    )?;

    let baseline = HardwareBaseline::capture(backend)?;
    let resolved = profile.resolve_with_baseline(&baseline);
    let report = apply_resolved_profile(backend, &resolved, args.allow_lock)?;
    print_apply_output(backend.access_mode(), "custom (set)", &report, json)
}

fn run_dbus_set(
    client: &dyn DaemonClient,
    args: &SetArgs,
    json: bool,
) -> Result<(), Box<dyn Error>> {
    if !args.has_any_setting() {
        return Err(
            "no settings specified; run 'linvolt-cli set --help' to see available options".into(),
        );
    }

    let status: DaemonStatusView = serde_json::from_str(&client.get_status_json()?)?;
    let profile = build_profile_from_set_args(
        args,
        status.hardware.fivr.as_deref(),
        status.hardware.tpl.as_ref(),
        status.hardware.thermal.as_ref(),
    )?;
    let profile_json = serde_json::to_string(&profile)?;
    let with_watchdog = !args.no_confirm;
    let report_json = client.apply_profile_json(&profile_json, args.allow_lock, with_watchdog)?;
    let report: ApplyReport = serde_json::from_str(&report_json)?;
    print_apply_output(AccessMode::ReadWrite, &status.active_profile, &report, json)?;
    if with_watchdog && !json {
        println!(
            "\nWatchdog active: run `linvolt-cli confirm` to keep changes, `linvolt-cli save` to persist, or `linvolt-cli revert` to roll back."
        );
    }
    Ok(())
}

fn run_apply(
    backend: &dyn HardwareBackend,
    profile_name: &str,
    config_path: Option<PathBuf>,
    allow_lock: bool,
    json: bool,
) -> Result<(), Box<dyn Error>> {
    let cfg = load_config(config_path)?;
    let profile = cfg.profiles.get(profile_name).ok_or_else(|| {
        let available: Vec<&str> = cfg.profiles.keys().map(String::as_str).collect();
        format!(
            "profile '{profile_name}' not found (available: {})",
            available.join(", ")
        )
    })?;

    let baseline = HardwareBaseline::capture(backend)?;
    let resolved = profile.resolve_with_baseline(&baseline);
    let report = apply_resolved_profile(backend, &resolved, allow_lock)?;

    print_apply_output(backend.access_mode(), profile_name, &report, json)
}

fn run_dbus_apply(
    client: &dyn DaemonClient,
    profile_name: &str,
    config_path: Option<PathBuf>,
    allow_lock: bool,
    no_confirm: bool,
    json: bool,
) -> Result<(), Box<dyn Error>> {
    let with_watchdog = !no_confirm;

    let (report_json, used_watchdog) = if let Some(path) = config_path {
        let cfg = load_config(Some(path))?;
        let profile = cfg.profiles.get(profile_name).ok_or_else(|| {
            let available: Vec<&str> = cfg.profiles.keys().map(String::as_str).collect();
            format!(
                "profile '{profile_name}' not found (available: {})",
                available.join(", ")
            )
        })?;
        let profile_json = serde_json::to_string(profile)?;
        let report = client.apply_profile_json(&profile_json, allow_lock, with_watchdog)?;
        (report, with_watchdog)
    } else {
        let report = client.set_profile(profile_name, allow_lock)?;
        (report, false)
    };

    let report: ApplyReport = serde_json::from_str(&report_json)?;
    print_apply_output(AccessMode::ReadWrite, profile_name, &report, json)?;
    if used_watchdog && !json {
        println!(
            "\nWatchdog active: run `linvolt-cli confirm` to keep changes or `linvolt-cli revert` to roll back."
        );
    }
    Ok(())
}

fn run_dbus_profile_set(
    client: &dyn DaemonClient,
    profile_name: &str,
    allow_lock: bool,
    json: bool,
) -> Result<(), Box<dyn Error>> {
    let report_json = client.set_profile(profile_name, allow_lock)?;
    let report: ApplyReport = serde_json::from_str(&report_json)?;
    print_apply_output(AccessMode::ReadWrite, profile_name, &report, json)
}

fn run_profile_list_local(json: bool) -> Result<(), Box<dyn Error>> {
    let cfg = Config::default_builtin();
    let profiles: Vec<String> = cfg.profiles.keys().cloned().collect();
    if json {
        let payload = serde_json::json!({
            "active_profile": serde_json::Value::Null,
            "profiles": profiles,
        });
        println!("{}", serde_json::to_string_pretty(&payload)?);
    } else {
        println!("Built-in profiles:");
        for name in profiles {
            println!("  {name}");
        }
    }
    Ok(())
}

fn run_dbus_profile_list(client: &dyn DaemonClient, json: bool) -> Result<(), Box<dyn Error>> {
    let profiles = client.list_profiles()?;
    let active = client.get_active_profile()?;

    if json {
        let payload = serde_json::json!({
            "active_profile": active,
            "profiles": profiles,
        });
        println!("{}", serde_json::to_string_pretty(&payload)?);
    } else {
        println!("Profiles:");
        for name in profiles {
            if name == active {
                println!("* {name} (active)");
            } else {
                println!("  {name}");
            }
        }
    }
    Ok(())
}

fn mutating_dbus_command_name(cmd: &Commands) -> Option<&'static str> {
    match cmd {
        Commands::Set(_) => Some("set"),
        Commands::Apply { .. } => Some("apply"),
        Commands::Profile {
            action: ProfileAction::Set { .. },
        } => Some("profile set"),
        Commands::SafeMode {
            action: SafeModeAction::Clear,
        } => Some("safe-mode clear"),
        Commands::Confirm => Some("confirm"),
        Commands::Save => Some("save"),
        Commands::Revert => Some("revert"),
        Commands::ImportThrottlestop { apply: true, .. } => Some("import-throttlestop"),
        Commands::ImportThrottlestop { apply: false, .. }
        | Commands::Status
        | Commands::Profile {
            action: ProfileAction::List,
        }
        | Commands::SafeMode {
            action: SafeModeAction::Status,
        }
        | Commands::Bench { .. } => None,
    }
}

fn reject_read_only_or_dry_run_for_dbus(
    cli: &Cli,
    command_name: &str,
) -> Result<(), Box<dyn Error>> {
    if cli.read_only || cli.dry_run {
        let flag = if cli.read_only {
            "--read-only"
        } else {
            "--dry-run"
        };
        return Err(format!(
            "'{command_name}' cannot run with {flag} in D-Bus mode because linvoltd only performs live operations over D-Bus; pass --mock or --direct --dry-run / --read-only instead"
        )
        .into());
    }
    Ok(())
}

fn run_dbus_command(cli: &Cli, client: &dyn DaemonClient) -> Result<(), Box<dyn Error>> {
    if let Some(cmd_name) = mutating_dbus_command_name(&cli.command) {
        reject_read_only_or_dry_run_for_dbus(cli, cmd_name)?;
    }

    match &cli.command {
        Commands::Status => run_dbus_status(client, cli.json),
        Commands::Set(args) => run_dbus_set(client, args, cli.json),
        Commands::Apply {
            profile,
            config,
            allow_lock,
            no_confirm,
        } => run_dbus_apply(
            client,
            profile,
            config.clone(),
            *allow_lock,
            *no_confirm,
            cli.json,
        ),
        Commands::Profile { action } => match action {
            ProfileAction::List => run_dbus_profile_list(client, cli.json),
            ProfileAction::Set { name, allow_lock } => {
                run_dbus_profile_set(client, name, *allow_lock, cli.json)
            }
        },
        Commands::SafeMode { action } => match action {
            SafeModeAction::Status => {
                let active = client.get_safe_mode()?;
                if cli.json {
                    let payload = serde_json::json!({ "safe_mode": active });
                    println!("{}", serde_json::to_string_pretty(&payload)?);
                } else {
                    println!("Safe Mode: {}", if active { "ACTIVE" } else { "inactive" });
                }
                Ok(())
            }
            SafeModeAction::Clear => {
                client.clear_safe_mode()?;
                if cli.json {
                    let payload = serde_json::json!({
                        "status": "ok",
                        "safe_mode": false,
                    });
                    println!("{}", serde_json::to_string_pretty(&payload)?);
                } else {
                    println!("Safe Mode cleared.");
                }
                Ok(())
            }
        },
        Commands::Confirm => {
            client.confirm_apply()?;
            print_action_ok("confirm", "Pending profile apply confirmed.", cli.json)
        }
        Commands::Save => {
            client.save_active_profile()?;
            print_action_ok("save", "Active profile saved to configuration.", cli.json)
        }
        Commands::Revert => {
            client.revert()?;
            print_action_ok("revert", "Reverted to previous profile.", cli.json)
        }
        Commands::ImportThrottlestop {
            path,
            profile,
            no_confirm,
            ..
        } => run_dbus_import_throttlestop(client, path, profile.as_deref(), *no_confirm, cli.json),
        Commands::Bench { .. } => unreachable!("bench is dispatched before D-Bus routing"),
    }
}

fn require_daemon_mode(cli: &Cli, command_name: &str) -> Result<(), Box<dyn Error>> {
    if cli.mock || cli.direct {
        return Err(format!(
            "'{command_name}' requires the linvoltd daemon; omit --mock and --direct"
        )
        .into());
    }
    Ok(())
}

fn print_action_ok(action: &str, human_msg: &str, json: bool) -> Result<(), Box<dyn Error>> {
    if json {
        let payload = serde_json::json!({
            "status": "ok",
            "action": action,
        });
        println!("{}", serde_json::to_string_pretty(&payload)?);
    } else {
        println!("{human_msg}");
    }
    Ok(())
}

fn print_apply_human(mode: AccessMode, profile_name: &str, report: &ApplyReport) {
    println!("Profile '{profile_name}' ({mode}):");

    for res in &report.fivr {
        let lock_note = if res.bios_locked {
            " [BIOS LOCKED]"
        } else {
            ""
        };
        println!(
            "  FIVR {:<10}: requested {:+.2} mV, readback {:+.2} mV{lock_note}",
            res.plane.to_string(),
            res.requested_mv,
            res.readback_mv
        );
    }

    if !report.msr_plans.is_empty() {
        println!("\nPlanned MSR Writes:");
        for plan in &report.msr_plans {
            println!(
                "  MSR 0x{:03X} [cpu {}]: 0x{:016X} -> 0x{:016X} ({})",
                plan.register, plan.cpu, plan.old_value, plan.new_value, plan.description
            );
        }
    }

    if !report.sysfs_plans.is_empty() {
        println!("\nPlanned Sysfs Writes:");
        for plan in &report.sysfs_plans {
            println!(
                "  SYSFS {}: '{}' -> '{}'",
                plan.path, plan.old_value, plan.new_value
            );
        }
    }
}

fn run_bench(
    threads: Option<usize>,
    preset: CliBenchPreset,
    json: bool,
) -> Result<(), Box<dyn Error>> {
    let threads = threads
        .unwrap_or_else(|| {
            std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(1)
        })
        .max(1);

    let cancel = Arc::new(AtomicBool::new(false));
    let result = run_benchmark(
        BenchConfig {
            threads,
            preset: preset.into(),
        },
        cancel,
        move |progress| {
            if !json {
                eprint!("\rBenchmark progress: {:5.1}%", progress * 100.0);
                let _ = std::io::stderr().flush();
            }
        },
    );

    if !json {
        eprintln!();
        println!(
            "TS Bench completed: threads={}, elapsed={:.3} s, checksum=0x{:016X}, errors={}, cancelled={}",
            result.threads, result.elapsed_secs, result.checksum, result.errors, result.cancelled
        );
    } else {
        println!("{}", serde_json::to_string_pretty(&result)?);
    }

    Ok(())
}

fn print_throttlestop_preview_human(report: &ThrottleStopImportReport) {
    println!(
        "ThrottleStop.ini import preview (active profile: '{}'):",
        report.active_profile_name
    );
    for (name, profile) in &report.profiles {
        let marker = if name == &report.active_profile_name {
            " [active]"
        } else {
            ""
        };
        println!("\nProfile '{name}'{marker}:");
        println!(
            "  FIVR: Core={:+.1} mV, GPU={:+.1} mV, Cache={:+.1} mV, Uncore={:+.1} mV, AnalogIO={:+.1} mV",
            profile.fivr.get(&VoltagePlane::Core).copied().unwrap_or(0.0),
            profile.fivr.get(&VoltagePlane::Gpu).copied().unwrap_or(0.0),
            profile.fivr.get(&VoltagePlane::Cache).copied().unwrap_or(0.0),
            profile.fivr.get(&VoltagePlane::Uncore).copied().unwrap_or(0.0),
            profile.fivr.get(&VoltagePlane::AnalogIo).copied().unwrap_or(0.0),
        );
        if let Some(ref tpl) = profile.tpl {
            if let Some(ref pl1) = tpl.pl1 {
                println!(
                    "  PL1 : {:.1} W (tau {:.3} s, enabled={}, clamped={})",
                    pl1.watts, pl1.tau_secs, pl1.enabled, pl1.clamped
                );
            }
            if let Some(ref pl2) = tpl.pl2 {
                println!(
                    "  PL2 : {:.1} W (tau {:.5} s, enabled={}, clamped={})",
                    pl2.watts, pl2.tau_secs, pl2.enabled, pl2.clamped
                );
            }
        }
        if let Some(ref th) = profile.thermal {
            println!(
                "  Thermal: BD PROCHOT={:?}, PROCHOT offset={:?} C, Disable Turbo={:?}",
                th.bd_prochot_enabled, th.prochot_offset_c, th.turbo_disabled
            );
        }
        if let Some(ref hwp) = profile.hwp {
            if let Some(ref epp) = hwp.epp {
                println!("  HWP EPP: {epp}");
            }
        }
    }
    if !report.warnings.is_empty() {
        println!("\nSafety Notes:");
        for w in &report.warnings {
            println!("  - {w}");
        }
    }
}

fn run_import_throttlestop_preview(path: &Path, json: bool) -> Result<(), Box<dyn Error>> {
    let report = parse_throttlestop_ini_file(path)?;
    if json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        print_throttlestop_preview_human(&report);
        println!("\nPreview only (no hardware writes). Pass --apply to apply the active profile.");
    }
    Ok(())
}

fn run_import_throttlestop_local(
    backend: &dyn HardwareBackend,
    path: &Path,
    profile_name: Option<&str>,
    json: bool,
) -> Result<(), Box<dyn Error>> {
    let report = parse_throttlestop_ini_file(path)?;
    let (selected_name, profile) = select_imported_profile(&report, profile_name)?;
    let baseline = HardwareBaseline::capture(backend)?;
    let resolved = profile.resolve_with_baseline(&baseline);
    let apply_report = apply_resolved_profile(backend, &resolved, false)?;

    if json {
        let payload = serde_json::json!({
            "profile": selected_name,
            "warnings": report.warnings,
            "report": apply_report,
        });
        println!("{}", serde_json::to_string_pretty(&payload)?);
    } else {
        for w in &report.warnings {
            eprintln!("note: {w}");
        }
        print_apply_human(backend.access_mode(), selected_name, &apply_report);
    }
    Ok(())
}

fn run_dbus_import_throttlestop(
    client: &dyn DaemonClient,
    path: &Path,
    profile_name: Option<&str>,
    no_confirm: bool,
    json: bool,
) -> Result<(), Box<dyn Error>> {
    let report = parse_throttlestop_ini_file(path)?;
    let (selected_name, profile) = select_imported_profile(&report, profile_name)?;
    let profile_json = serde_json::to_string(profile)?;
    let raw_report = client.apply_profile_json(&profile_json, false, !no_confirm)?;
    let apply_report: ApplyReport = serde_json::from_str(&raw_report)?;

    if json {
        let payload = serde_json::json!({
            "profile": selected_name,
            "warnings": report.warnings,
            "report": apply_report,
        });
        println!("{}", serde_json::to_string_pretty(&payload)?);
    } else {
        for w in &report.warnings {
            eprintln!("note: {w}");
        }
        print_apply_human(AccessMode::ReadWrite, selected_name, &apply_report);
        if !no_confirm {
            println!(
                "\nWatchdog active: run `linvolt-cli confirm` within 15s to keep these settings."
            );
        }
    }
    Ok(())
}

fn run(cli: &Cli) -> Result<(), Box<dyn Error>> {
    if let Commands::Bench { threads, preset } = &cli.command {
        return run_bench(*threads, *preset, cli.json);
    }
    if let Commands::ImportThrottlestop {
        path, apply: false, ..
    } = &cli.command
    {
        return run_import_throttlestop_preview(path, cli.json);
    }

    if let Some(backend) = build_backend(cli) {
        return match &cli.command {
            Commands::Status => run_status(&*backend, cli.json),
            Commands::Set(args) => {
                enforce_direct_write_guard_if_needed(cli)?;
                run_set(&*backend, args, cli.json)
            }
            Commands::Apply {
                profile,
                config,
                allow_lock,
                ..
            } => {
                enforce_direct_write_guard_if_needed(cli)?;
                run_apply(&*backend, profile, config.clone(), *allow_lock, cli.json)
            }
            Commands::Profile { action } => match action {
                ProfileAction::List => run_profile_list_local(cli.json),
                ProfileAction::Set { name, allow_lock } => {
                    enforce_direct_write_guard_if_needed(cli)?;
                    run_apply(&*backend, name, None, *allow_lock, cli.json)
                }
            },
            Commands::ImportThrottlestop { path, profile, .. } => {
                enforce_direct_write_guard_if_needed(cli)?;
                run_import_throttlestop_local(&*backend, path, profile.as_deref(), cli.json)
            }
            Commands::SafeMode { .. } => require_daemon_mode(cli, "safe-mode"),
            Commands::Confirm => require_daemon_mode(cli, "confirm"),
            Commands::Save => require_daemon_mode(cli, "save"),
            Commands::Revert => require_daemon_mode(cli, "revert"),
            Commands::Bench { .. } => unreachable!(),
        };
    }

    if let Some(cmd_name) = mutating_dbus_command_name(&cli.command) {
        reject_read_only_or_dry_run_for_dbus(cli, cmd_name)?;
    }
    let proxy = connect_daemon(cli.session_bus)?;
    run_dbus_command(cli, &proxy)
}

fn main() {
    let cli = Cli::parse();
    if let Err(err) = run(&cli) {
        if cli.json {
            let payload = serde_json::json!({
                "status": "error",
                "error": err.to_string(),
            });
            println!("{payload}");
        } else {
            eprintln!("error: {err}");
        }
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;

    use super::*;

    struct MockDaemonClient {
        calls: Mutex<Vec<String>>,
        safe_mode: bool,
        active_profile: String,
        profiles: Vec<String>,
    }

    impl MockDaemonClient {
        fn new() -> Self {
            Self {
                calls: Mutex::new(Vec::new()),
                safe_mode: true,
                active_profile: "Balanced".to_string(),
                profiles: vec![
                    "Balanced".to_string(),
                    "Battery".to_string(),
                    "Default".to_string(),
                    "Performance".to_string(),
                ],
            }
        }

        fn calls(&self) -> Vec<String> {
            self.calls.lock().expect("mock calls lock").clone()
        }

        fn record(&self, call: impl Into<String>) {
            self.calls
                .lock()
                .expect("mock calls lock")
                .push(call.into());
        }

        fn sample_apply_report_json() -> String {
            serde_json::to_string(&ApplyReport {
                fivr: Vec::new(),
                msr_plans: Vec::new(),
                sysfs_plans: Vec::new(),
            })
            .expect("serialize sample ApplyReport")
        }

        fn sample_status_json(&self) -> String {
            let mock = MockBackend::new_i5_13450hx(AccessMode::ReadWrite);
            let mut meter = PowerMeter::new();
            let telemetry = TelemetrySnapshot::capture(&mock, &mut meter);
            serde_json::json!({
                "safe_mode": self.safe_mode,
                "active_profile": self.active_profile,
                "dirty": false,
                "watchdog": {
                    "active": false,
                    "remaining_secs": 0
                },
                "hardware": {
                    "access_mode": AccessMode::ReadWrite,
                    "msr_access": MsrAccess::Available,
                    "fivr": [],
                    "tpl": serde_json::Value::Null,
                    "thermal": serde_json::Value::Null,
                    "hwp": serde_json::Value::Null,
                    "telemetry": telemetry,
                    "notes": []
                }
            })
            .to_string()
        }
    }

    impl DaemonClient for MockDaemonClient {
        fn get_status_json(&self) -> Result<String, Box<dyn Error>> {
            self.record("get_status_json");
            Ok(self.sample_status_json())
        }

        fn list_profiles(&self) -> Result<Vec<String>, Box<dyn Error>> {
            self.record("list_profiles");
            Ok(self.profiles.clone())
        }

        fn get_active_profile(&self) -> Result<String, Box<dyn Error>> {
            self.record("get_active_profile");
            Ok(self.active_profile.clone())
        }

        fn get_safe_mode(&self) -> Result<bool, Box<dyn Error>> {
            self.record("get_safe_mode");
            Ok(self.safe_mode)
        }

        fn set_profile(&self, name: &str, allow_lock: bool) -> Result<String, Box<dyn Error>> {
            self.record(format!("set_profile:{name}:allow_lock={allow_lock}"));
            Ok(Self::sample_apply_report_json())
        }

        fn apply_profile_json(
            &self,
            _profile_json: &str,
            allow_lock: bool,
            with_watchdog: bool,
        ) -> Result<String, Box<dyn Error>> {
            self.record(format!(
                "apply_profile_json:allow_lock={allow_lock}:with_watchdog={with_watchdog}"
            ));
            Ok(Self::sample_apply_report_json())
        }

        fn confirm_apply(&self) -> Result<(), Box<dyn Error>> {
            self.record("confirm_apply");
            Ok(())
        }

        fn save_active_profile(&self) -> Result<(), Box<dyn Error>> {
            self.record("save_active_profile");
            Ok(())
        }

        fn revert(&self) -> Result<(), Box<dyn Error>> {
            self.record("revert");
            Ok(())
        }

        fn clear_safe_mode(&self) -> Result<(), Box<dyn Error>> {
            self.record("clear_safe_mode");
            Ok(())
        }
    }

    fn parse_cli(args: &[&str]) -> Cli {
        let mut full = Vec::with_capacity(args.len() + 1);
        full.push("linvolt-cli");
        full.extend_from_slice(args);
        Cli::try_parse_from(full).expect("valid test CLI args")
    }

    #[test]
    fn direct_write_guard_skips_dbus_check_for_read_only_and_dry_run() {
        let calls = AtomicUsize::new(0);
        let check = || {
            calls.fetch_add(1, Ordering::SeqCst);
            Ok(true)
        };

        assert!(check_direct_write_guard(true, false, check).is_ok());
        assert!(check_direct_write_guard(false, true, check).is_ok());
        assert!(check_direct_write_guard(true, true, check).is_ok());
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn direct_write_guard_allows_when_daemon_is_not_running() {
        let calls = AtomicUsize::new(0);
        let res = check_direct_write_guard(false, false, || {
            calls.fetch_add(1, Ordering::SeqCst);
            Ok(false)
        });
        assert!(res.is_ok());
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn direct_write_guard_refuses_when_daemon_is_active_on_dbus() {
        let err = check_direct_write_guard(false, false, || Ok(true))
            .expect_err("expected refusal when linvoltd is active");
        let msg = err.to_string();
        assert!(msg.contains("linvoltd"), "msg: {msg}");
        assert!(msg.contains(DAEMON_BUS_NAME), "msg: {msg}");
        assert!(msg.contains("--direct"), "msg: {msg}");
    }

    #[test]
    fn direct_write_guard_propagates_check_error() {
        let err = check_direct_write_guard(false, false, || Err("bus error".into()))
            .expect_err("expected error propagation");
        assert!(err.to_string().contains("bus error"));
    }

    #[test]
    fn daemon_status_view_deserializes_linvoltd_json_shape() {
        let mock_client = MockDaemonClient::new();
        let raw = mock_client.sample_status_json();
        let parsed: DaemonStatusView = serde_json::from_str(&raw).unwrap();
        assert!(parsed.safe_mode);
        assert_eq!(parsed.active_profile, "Balanced");
        assert!(!parsed.dirty);
        assert!(!parsed.watchdog.active);
        assert_eq!(parsed.watchdog.remaining_secs, 0);
    }

    #[test]
    fn dbus_mode_rejects_read_only_and_dry_run_on_mutating_commands_with_zero_rpcs() {
        let mutating_invocations: [&[&str]; 7] = [
            &["set", "--pl1", "65"],
            &["apply", "--profile", "Performance"],
            &["profile", "set", "Performance"],
            &["safe-mode", "clear"],
            &["confirm"],
            &["save"],
            &["revert"],
        ];

        for flag in ["--read-only", "--dry-run"] {
            for cmd in mutating_invocations {
                let mut args = vec![flag];
                args.extend_from_slice(cmd);
                let cli = parse_cli(&args);
                let client = MockDaemonClient::new();
                let err = run_dbus_command(&cli, &client)
                    .expect_err("expected rejection of read-only/dry-run in D-Bus mode");
                let msg = err.to_string();
                assert!(msg.contains(flag), "expected {flag} in '{msg}'");
                assert!(msg.contains("linvoltd"), "expected linvoltd in '{msg}'");
                assert!(msg.contains("--mock"), "expected --mock in '{msg}'");
                assert!(msg.contains("--direct"), "expected --direct in '{msg}'");
                assert!(
                    client.calls().is_empty(),
                    "expected zero RPC calls for {args:?}, got {:?}",
                    client.calls()
                );
            }
        }
    }

    #[test]
    fn dbus_client_success_paths_invoke_expected_rpcs() {
        let client = MockDaemonClient::new();

        run_dbus_command(&parse_cli(&["status"]), &client).unwrap();
        run_dbus_command(&parse_cli(&["--json", "status"]), &client).unwrap();
        run_dbus_command(&parse_cli(&["profile", "list"]), &client).unwrap();
        run_dbus_command(&parse_cli(&["--json", "profile", "list"]), &client).unwrap();
        run_dbus_command(
            &parse_cli(&["profile", "set", "Performance", "--allow-lock"]),
            &client,
        )
        .unwrap();
        run_dbus_command(&parse_cli(&["safe-mode", "status"]), &client).unwrap();
        run_dbus_command(&parse_cli(&["--json", "safe-mode", "clear"]), &client).unwrap();
        run_dbus_command(&parse_cli(&["confirm"]), &client).unwrap();
        run_dbus_command(&parse_cli(&["save"]), &client).unwrap();
        run_dbus_command(&parse_cli(&["revert"]), &client).unwrap();
        run_dbus_command(&parse_cli(&["apply", "--profile", "Battery"]), &client).unwrap();

        let cfg_path = std::env::temp_dir().join(format!(
            "linvolt_cli_dbus_apply_{}.toml",
            std::process::id()
        ));
        let cfg = Config::default_builtin();
        std::fs::write(&cfg_path, toml::to_string_pretty(&cfg).unwrap()).unwrap();
        let cfg_str = cfg_path.to_string_lossy().into_owned();

        run_dbus_command(
            &parse_cli(&["apply", "--profile", "Balanced", "--config", &cfg_str]),
            &client,
        )
        .unwrap();
        run_dbus_command(
            &parse_cli(&[
                "--json",
                "apply",
                "--profile",
                "Balanced",
                "--config",
                &cfg_str,
                "--allow-lock",
                "--no-confirm",
            ]),
            &client,
        )
        .unwrap();
        let _ = std::fs::remove_file(&cfg_path);

        assert_eq!(
            client.calls(),
            vec![
                "get_status_json",
                "get_status_json",
                "list_profiles",
                "get_active_profile",
                "list_profiles",
                "get_active_profile",
                "set_profile:Performance:allow_lock=true",
                "get_safe_mode",
                "clear_safe_mode",
                "confirm_apply",
                "save_active_profile",
                "revert",
                "set_profile:Battery:allow_lock=false",
                "apply_profile_json:allow_lock=false:with_watchdog=true",
                "apply_profile_json:allow_lock=true:with_watchdog=false",
            ]
        );
    }

    #[test]
    fn dbus_set_preserves_existing_fivr_and_applies_merged_profile() {
        let client = MockDaemonClient::new();
        let err = run_dbus_command(&parse_cli(&["set"]), &client)
            .expect_err("expected empty set to fail");
        assert!(err.to_string().contains("no settings specified"));

        run_dbus_command(
            &parse_cli(&[
                "set",
                "--pl1",
                "65",
                "--pl1-clamp",
                "true",
                "--sync-mmio",
                "true",
                "--core",
                "-50",
            ]),
            &client,
        )
        .unwrap();

        assert_eq!(
            client.calls(),
            vec![
                "get_status_json",
                "apply_profile_json:allow_lock=false:with_watchdog=true",
            ]
        );
    }
}
