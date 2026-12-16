//! CLI frontend for `linvolt-core` and `linvoltd` (`org.linvolt.Daemon1`).

use std::error::Error;
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use clap::{Parser, Subcommand, ValueEnum};
use linvolt_core::backend::linux::LinuxBackend;
use linvolt_core::backend::mock::MockBackend;
use linvolt_core::backend::{AccessMode, HardwareBackend, MsrAccess};
use linvolt_core::bench::{run_benchmark, BenchConfig, BenchPreset};
use linvolt_core::config::{Config, HardwareBaseline};
use linvolt_core::error::LinvoltError;
use linvolt_core::fivr::{read_plane, PlaneReading, VoltagePlane};
use linvolt_core::hwp::{read_hwp, HwpState};
use linvolt_core::telemetry::{PowerMeter, TelemetrySnapshot};
use linvolt_core::thermal::{read_thermal, ThermalState};
use linvolt_core::tpl::{read_tpl, TplState};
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
    /// Use the in-memory mock hardware backend instead of real hardware.
    #[arg(long, global = true)]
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

    /// Clear crash-guard Safe Mode and apply the startup profile.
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

fn run_dbus_status(session_bus: bool, json: bool) -> Result<(), Box<dyn Error>> {
    let proxy = connect_daemon(session_bus)?;
    let raw = proxy
        .get_status_json()
        .map_err(|err| wrap_dbus_err("GetStatusJson", err))?;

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
    session_bus: bool,
    profile_name: &str,
    config_path: Option<PathBuf>,
    allow_lock: bool,
    no_confirm: bool,
    json: bool,
) -> Result<(), Box<dyn Error>> {
    let proxy = connect_daemon(session_bus)?;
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
        let report = proxy
            .apply_profile_json(&profile_json, allow_lock, with_watchdog)
            .map_err(|err| wrap_dbus_err("ApplyProfileJson", err))?;
        (report, with_watchdog)
    } else {
        let report = proxy
            .set_profile(profile_name, allow_lock)
            .map_err(|err| wrap_dbus_err("SetProfile", err))?;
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
    session_bus: bool,
    profile_name: &str,
    allow_lock: bool,
    json: bool,
) -> Result<(), Box<dyn Error>> {
    let proxy = connect_daemon(session_bus)?;
    let report_json = proxy
        .set_profile(profile_name, allow_lock)
        .map_err(|err| wrap_dbus_err("SetProfile", err))?;
    let report: ApplyReport = serde_json::from_str(&report_json)?;
    print_apply_output(AccessMode::ReadWrite, profile_name, &report, json)
}

fn run_profile_list(cli: &Cli) -> Result<(), Box<dyn Error>> {
    if cli.mock || cli.direct {
        let cfg = Config::default_builtin();
        let profiles: Vec<String> = cfg.profiles.keys().cloned().collect();
        if cli.json {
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
        return Ok(());
    }

    let proxy = connect_daemon(cli.session_bus)?;
    let profiles = proxy
        .list_profiles()
        .map_err(|err| wrap_dbus_err("ListProfiles", err))?;
    let active = proxy
        .get_active_profile()
        .map_err(|err| wrap_dbus_err("GetActiveProfile", err))?;

    if cli.json {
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

fn run(cli: &Cli) -> Result<(), Box<dyn Error>> {
    match &cli.command {
        Commands::Status => match build_backend(cli) {
            Some(backend) => run_status(&*backend, cli.json),
            None => run_dbus_status(cli.session_bus, cli.json),
        },
        Commands::Apply {
            profile,
            config,
            allow_lock,
            no_confirm,
        } => match build_backend(cli) {
            Some(backend) => {
                enforce_direct_write_guard_if_needed(cli)?;
                run_apply(&*backend, profile, config.clone(), *allow_lock, cli.json)
            }
            None => run_dbus_apply(
                cli.session_bus,
                profile,
                config.clone(),
                *allow_lock,
                *no_confirm,
                cli.json,
            ),
        },
        Commands::Profile { action } => match action {
            ProfileAction::List => run_profile_list(cli),
            ProfileAction::Set { name, allow_lock } => match build_backend(cli) {
                Some(backend) => {
                    enforce_direct_write_guard_if_needed(cli)?;
                    run_apply(&*backend, name, None, *allow_lock, cli.json)
                }
                None => run_dbus_profile_set(cli.session_bus, name, *allow_lock, cli.json),
            },
        },
        Commands::SafeMode { action } => {
            require_daemon_mode(cli, "safe-mode")?;
            let proxy = connect_daemon(cli.session_bus)?;
            match action {
                SafeModeAction::Status => {
                    let active = proxy
                        .get_safe_mode()
                        .map_err(|err| wrap_dbus_err("GetSafeMode", err))?;
                    if cli.json {
                        let payload = serde_json::json!({ "safe_mode": active });
                        println!("{}", serde_json::to_string_pretty(&payload)?);
                    } else {
                        println!("Safe Mode: {}", if active { "ACTIVE" } else { "inactive" });
                    }
                    Ok(())
                }
                SafeModeAction::Clear => {
                    proxy
                        .clear_safe_mode()
                        .map_err(|err| wrap_dbus_err("ClearSafeMode", err))?;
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
            }
        }
        Commands::Confirm => {
            require_daemon_mode(cli, "confirm")?;
            let proxy = connect_daemon(cli.session_bus)?;
            proxy
                .confirm_apply()
                .map_err(|err| wrap_dbus_err("ConfirmApply", err))?;
            print_action_ok("confirm", "Pending profile apply confirmed.", cli.json)
        }
        Commands::Save => {
            require_daemon_mode(cli, "save")?;
            let proxy = connect_daemon(cli.session_bus)?;
            proxy
                .save_active_profile()
                .map_err(|err| wrap_dbus_err("SaveActiveProfile", err))?;
            print_action_ok("save", "Active profile saved to configuration.", cli.json)
        }
        Commands::Revert => {
            require_daemon_mode(cli, "revert")?;
            let proxy = connect_daemon(cli.session_bus)?;
            proxy.revert().map_err(|err| wrap_dbus_err("Revert", err))?;
            print_action_ok("revert", "Reverted to previous profile.", cli.json)
        }
        Commands::Bench { threads, preset } => run_bench(*threads, *preset, cli.json),
    }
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

    use super::*;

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
        let mock = MockBackend::new_i5_13450hx(AccessMode::ReadWrite);
        let mut meter = PowerMeter::new();
        let telemetry = TelemetrySnapshot::capture(&mock, &mut meter);
        let payload = serde_json::json!({
            "safe_mode": false,
            "active_profile": "Balanced",
            "dirty": true,
            "watchdog": {
                "active": true,
                "remaining_secs": 12
            },
            "hardware": {
                "access_mode": AccessMode::ReadWrite,
                "msr_access": MsrAccess::Available,
                "fivr": [],
                "tpl": serde_json::Value::Null,
                "thermal": serde_json::Value::Null,
                "hwp": serde_json::Value::Null,
                "telemetry": telemetry,
                "notes": ["sample note"]
            }
        });
        let raw = serde_json::to_string(&payload).unwrap();
        let parsed: DaemonStatusView = serde_json::from_str(&raw).unwrap();
        assert!(!parsed.safe_mode);
        assert_eq!(parsed.active_profile, "Balanced");
        assert!(parsed.dirty);
        assert!(parsed.watchdog.active);
        assert_eq!(parsed.watchdog.remaining_secs, 12);
        assert_eq!(parsed.hardware.notes, vec!["sample note"]);
    }
}
