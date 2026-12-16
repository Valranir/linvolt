//! CLI frontend for `linvolt-core`.

use std::error::Error;
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use clap::{Parser, Subcommand, ValueEnum};
use linvolt_core::backend::linux::LinuxBackend;
use linvolt_core::backend::mock::MockBackend;
use linvolt_core::backend::{AccessMode, HardwareBackend};
use linvolt_core::bench::{run_benchmark, BenchConfig, BenchPreset};
use linvolt_core::config::{Config, HardwareBaseline};
use linvolt_core::error::LinvoltError;
use linvolt_core::fivr::{read_plane, PlaneReading, VoltagePlane};
use linvolt_core::hwp::{read_hwp, HwpState};
use linvolt_core::telemetry::{PowerMeter, TelemetrySnapshot};
use linvolt_core::thermal::{read_thermal, ThermalState};
use linvolt_core::tpl::{read_tpl, TplState};
use linvolt_core::{apply_resolved_profile, ApplyReport};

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

        /// Path to TOML configuration file (defaults to built-in config).
        #[arg(long)]
        config: Option<PathBuf>,

        /// Opt in to setting hardware lock bits (e.g., MSR 0x610 bit 63).
        #[arg(long)]
        allow_lock: bool,
    },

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

fn require_backend_or_notice(
    cli: &Cli,
) -> Result<Option<Box<dyn HardwareBackend>>, Box<dyn Error>> {
    let backend = build_backend(cli);
    if backend.is_none() {
        let msg = "linvoltd D-Bus daemon is not yet implemented (Phase 2). Pass --mock for simulated hardware or --direct (as root) for direct Linux access.";
        if cli.json {
            let payload = serde_json::json!({
                "status": "unimplemented",
                "message": msg,
            });
            println!("{}", serde_json::to_string_pretty(&payload)?);
        } else {
            println!("{msg}");
        }
    }
    Ok(backend)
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
        print_status_human(backend, &fivr, &tpl, &thermal, &hwp, &telemetry, &notes);
    }

    Ok(())
}

fn print_status_human(
    backend: &dyn HardwareBackend,
    fivr: &Option<Vec<PlaneReading>>,
    tpl: &Option<TplState>,
    thermal: &Option<ThermalState>,
    hwp: &Option<HwpState>,
    telemetry: &TelemetrySnapshot,
    notes: &[String],
) {
    println!(
        "linvolt {} (mode: {}, msr: {})",
        linvolt_core::crate_version(),
        backend.access_mode(),
        backend.msr_access()
    );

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

    if json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        print_apply_human(backend.access_mode(), profile_name, &report);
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

fn run() -> Result<(), Box<dyn Error>> {
    let cli = Cli::parse();

    match &cli.command {
        Commands::Status => {
            let Some(backend) = require_backend_or_notice(&cli)? else {
                return Ok(());
            };
            run_status(&*backend, cli.json)
        }
        Commands::Apply {
            profile,
            config,
            allow_lock,
        } => {
            let Some(backend) = require_backend_or_notice(&cli)? else {
                return Ok(());
            };
            run_apply(&*backend, profile, config.clone(), *allow_lock, cli.json)
        }
        Commands::Bench { threads, preset } => run_bench(*threads, *preset, cli.json),
    }
}

fn main() {
    if let Err(err) = run() {
        eprintln!("error: {err}");
        std::process::exit(1);
    }
}
