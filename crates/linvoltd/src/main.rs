//! Privileged hardware-tuning daemon binary (`linvoltd`).

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use clap::Parser;
use linvolt_core::backend::linux::LinuxBackend;
use linvolt_core::backend::mock::MockBackend;
use linvolt_core::backend::{AccessMode, HardwareBackend};
use linvolt_core::ApplyReport;
use linvoltd::controller::DaemonController;
use linvoltd::dbus::DaemonService;
use linvoltd::enforcer::reconcile_power_limits_once;
use linvoltd::events::{query_initial_on_battery, run_logind_listener, run_upower_listener};
use linvoltd::polkit::{Authorizer, MockAuthorizer, PolkitAuthorizer};
use linvoltd::state::{clear_pending_apply, DaemonPaths};
use tokio::sync::Mutex;
use zbus::connection::Builder;

const DBUS_BUS_NAME: &str = "org.linvolt.Daemon1";
const DBUS_OBJECT_PATH: &str = "/org/linvolt/Daemon1";

#[derive(Debug, Parser)]
#[command(
    name = "linvoltd",
    version,
    about = "Hardware-safe Intel CPU tuning daemon"
)]
struct Cli {
    /// Use the in-memory mock hardware backend instead of real hardware.
    #[arg(long)]
    mock: bool,

    /// Force strict read-only backend mode (rejects all hardware writes).
    #[arg(long)]
    read_only: bool,

    /// Plan writes without mutating hardware registers or sysfs.
    #[arg(long)]
    dry_run: bool,

    /// Expose org.linvolt.Daemon1 on the user session bus instead of the system bus.
    #[arg(long)]
    session_bus: bool,

    /// Override configuration TOML path.
    #[arg(long, value_name = "PATH")]
    config: Option<PathBuf>,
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

fn resolve_paths(cli: &Cli) -> (DaemonPaths, Option<PathBuf>) {
    let (mut paths, mock_root) = if cli.mock {
        let root = std::env::temp_dir().join(format!("linvoltd-mock-{}", std::process::id()));
        (DaemonPaths::in_temp_dir(&root), Some(root))
    } else {
        (DaemonPaths::system_defaults(), None)
    };

    if let Some(config_path) = &cli.config {
        paths.config_path = config_path.clone();
    }

    (paths, mock_root)
}

async fn build_bus_connection<B, A>(
    session_bus: bool,
    service: DaemonService<B, A>,
) -> Result<zbus::Connection, zbus::Error>
where
    B: HardwareBackend + 'static,
    A: Authorizer + 'static,
{
    let builder = if session_bus {
        Builder::session()?
    } else {
        Builder::system()?
    };

    builder
        .name(DBUS_BUS_NAME)?
        .serve_at(DBUS_OBJECT_PATH, service)?
        .build()
        .await
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };

    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut sigterm) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            sigterm.recv().await;
        } else {
            std::future::pending::<()>().await;
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {}
        _ = terminate => {}
    }
}

fn log_dry_run_report(profile: &str, report: &ApplyReport) {
    eprintln!(
        "linvoltd: dry-run startup profile '{profile}' ({} MSR write(s), {} sysfs write(s))",
        report.msr_plans.len(),
        report.sysfs_plans.len()
    );
    for plan in &report.msr_plans {
        eprintln!(
            "linvoltd:   [dry-run] MSR 0x{:03X} [cpu {}]: 0x{:016X} -> 0x{:016X} ({})",
            plan.register, plan.cpu, plan.old_value, plan.new_value, plan.description
        );
    }
    for plan in &report.sysfs_plans {
        eprintln!(
            "linvoltd:   [dry-run] SYSFS {}: '{}' -> '{}'",
            plan.path, plan.old_value, plan.new_value
        );
    }
}

async fn run_with_backend<B: HardwareBackend + 'static>(
    cli: &Cli,
    backend: Arc<B>,
    paths: DaemonPaths,
) -> Result<(), Box<dyn std::error::Error>> {
    let system_conn = if !cli.mock && !cli.session_bus {
        Some(zbus::Connection::system().await?)
    } else {
        None
    };

    let on_battery = match &system_conn {
        Some(conn) => query_initial_on_battery(conn).await,
        None => false,
    };

    let ctrl = DaemonController::bootstrap(backend, paths.clone(), on_battery)?;
    if ctrl.backend().access_mode() == AccessMode::DryRun {
        if let Some(report) = ctrl.startup_report() {
            log_dry_run_report(ctrl.active_profile_name(), report);
        }
    }
    let controller = Arc::new(Mutex::new(ctrl));

    let _service_conn = if cli.mock || cli.session_bus {
        eprintln!(
            "linvoltd: running with MockAuthorizer (allow_all) because --mock/--session-bus is enabled"
        );
        let service = DaemonService::new(
            Arc::clone(&controller),
            Arc::new(MockAuthorizer::allow_all()),
        );
        build_bus_connection(cli.session_bus, service).await?
    } else {
        let auth_conn = system_conn
            .clone()
            .expect("system connection initialized for production mode");
        let service = DaemonService::new(
            Arc::clone(&controller),
            Arc::new(PolkitAuthorizer::new(auth_conn)),
        );
        build_bus_connection(false, service).await?
    };

    let listener_tasks = if let Some(conn) = system_conn {
        let upower = tokio::spawn(run_upower_listener(conn.clone(), Arc::clone(&controller)));
        let logind = tokio::spawn(run_logind_listener(conn, Arc::clone(&controller)));
        vec![upower, logind]
    } else {
        Vec::new()
    };

    let started_at = Instant::now();
    let mut last_enforce = Instant::now();
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    let shutdown = shutdown_signal();
    tokio::pin!(shutdown);

    loop {
        tokio::select! {
            _ = &mut shutdown => {
                break;
            }
            _ = tick.tick() => {
                let mut ctrl = controller.lock().await;
                if let Err(err) = ctrl.tick_watchdog(Instant::now()) {
                    eprintln!("linvoltd: warning: watchdog revert failed: {err}");
                }
                if let Err(err) = ctrl.tick_boot_guard_clear(started_at.elapsed().as_secs()) {
                    eprintln!("linvoltd: warning: boot guard clear failed: {err}");
                }
                let enforce_secs = ctrl.enforce_interval_secs();
                if enforce_secs > 0 && last_enforce.elapsed() >= Duration::from_secs(enforce_secs) {
                    if let Err(err) = reconcile_power_limits_once(&ctrl) {
                        eprintln!("linvoltd: warning: power-limit enforcement failed: {err}");
                    }
                    last_enforce = Instant::now();
                }
            }
        }
    }

    for handle in listener_tasks {
        handle.abort();
    }

    let ctrl = controller.lock().await;
    if !ctrl.is_safe_mode() && ctrl.backend().access_mode() == AccessMode::ReadWrite {
        clear_pending_apply(&paths)?;
    }

    Ok(())
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let cli = Cli::parse();
    let mode = resolve_access_mode(&cli);
    let (paths, mock_root) = resolve_paths(&cli);

    let result = if cli.mock {
        run_with_backend(&cli, Arc::new(MockBackend::new_i5_13450hx(mode)), paths).await
    } else {
        run_with_backend(&cli, Arc::new(LinuxBackend::new(mode)), paths).await
    };

    if let Some(root) = mock_root {
        let _ = std::fs::remove_dir_all(root);
    }

    result
}
