//! `linvolt-gui` desktop application entrypoint with strict unprivileged execution guard.

use std::process::ExitCode;
use std::sync::Arc;

use clap::Parser;
use gtk4::glib;
use gtk4::prelude::*;
use libadwaita as adw;
use linvolt_gui::client::{DbusGuiClient, GuiClient, MockGuiClient};
use linvolt_gui::window::build_main_window;
use linvolt_gui::STYLE_CSS;

const APPLICATION_ID: &str = "org.linvolt.Linvolt";

#[derive(Debug, Parser)]
#[command(
    name = "linvolt-gui",
    version,
    about = "Hardware-safe Intel CPU voltage, power, thermal, and telemetry GUI"
)]
struct Cli {
    /// Use the in-memory mock hardware backend instead of connecting to linvoltd.
    #[arg(long)]
    mock: bool,

    /// Connect to linvoltd on the session D-Bus instead of the system bus.
    #[arg(long, conflicts_with = "mock")]
    session_bus: bool,
}

/// Refuses execution when effective UID is `0` (`root`).
pub fn ensure_unprivileged_gui(euid: u32) -> Result<(), String> {
    if euid == 0 {
        return Err(
            "linvolt-gui must not run as root (euid == 0); run as an unprivileged user and let linvoltd manage privileged hardware writes via Polkit"
                .to_string(),
        );
    }
    Ok(())
}

/// Parses the effective UID (column 2 of the `Uid:` line) from `/proc/self/status` text.
pub fn parse_effective_uid_from_proc_status(status: &str) -> Result<u32, String> {
    let uid_line = status
        .lines()
        .find(|line| line.starts_with("Uid:"))
        .ok_or_else(|| "missing Uid: line in /proc/self/status".to_string())?;
    let euid_str = uid_line
        .split_whitespace()
        .nth(2)
        .ok_or_else(|| "malformed Uid: line in /proc/self/status".to_string())?;
    euid_str
        .parse::<u32>()
        .map_err(|e| format!("invalid effective UID '{euid_str}' in /proc/self/status: {e}"))
}

/// Reads the current process effective UID from `/proc/self/status` without `unsafe` code.
pub fn read_effective_uid() -> Result<u32, String> {
    let status = std::fs::read_to_string("/proc/self/status")
        .map_err(|e| format!("failed to read /proc/self/status: {e}"))?;
    parse_effective_uid_from_proc_status(&status)
}

fn run() -> Result<ExitCode, String> {
    // Enforce unprivileged execution before initializing GTK/Libadwaita or parsing GUI state.
    ensure_unprivileged_gui(read_effective_uid()?)?;

    let cli = Cli::parse();
    let client: Arc<dyn GuiClient> = if cli.mock {
        Arc::new(MockGuiClient::new())
    } else {
        Arc::new(DbusGuiClient::connect(cli.session_bus)?)
    };

    let app = adw::Application::builder()
        .application_id(APPLICATION_ID)
        .build();

    app.connect_startup(|_| {
        adw::StyleManager::default().set_color_scheme(adw::ColorScheme::PreferDark);
        if let Some(display) = gtk4::gdk::Display::default() {
            let provider = gtk4::CssProvider::new();
            provider.load_from_string(STYLE_CSS);
            gtk4::style_context_add_provider_for_display(
                &display,
                &provider,
                gtk4::STYLE_PROVIDER_PRIORITY_APPLICATION,
            );
        }
    });

    app.connect_activate(move |app| {
        if let Some(window) = app.active_window() {
            window.present();
            return;
        }
        let window = build_main_window(app, Arc::clone(&client));
        window.present();
    });

    let code = app.run_with_args::<&str>(&[]);
    if code == glib::ExitCode::SUCCESS {
        Ok(ExitCode::SUCCESS)
    } else {
        Ok(ExitCode::from(code.value().clamp(1, 255) as u8))
    }
}

fn main() -> ExitCode {
    match run() {
        Ok(code) => code,
        Err(err) => {
            eprintln!("error: {err}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn ensure_unprivileged_gui_rejects_root_and_allows_user() {
        let err = ensure_unprivileged_gui(0).unwrap_err();
        assert!(
            err.to_lowercase().contains("root"),
            "expected root refusal message, got: {err}"
        );
        assert!(ensure_unprivileged_gui(1000).is_ok());
    }

    #[test]
    fn parse_effective_uid_extracts_column_two() {
        let sample = "Name:\tlinvolt-gui\nState:\tR (running)\nUid:\t1000\t1001\t1000\t1000\nGid:\t100\t100\t100\t100\n";
        assert_eq!(parse_effective_uid_from_proc_status(sample).unwrap(), 1001);

        let root_sample = "Uid:\t0\t0\t0\t0\n";
        assert_eq!(
            parse_effective_uid_from_proc_status(root_sample).unwrap(),
            0
        );
        assert!(parse_effective_uid_from_proc_status("Name:\tfoo\n").is_err());
    }

    #[test]
    fn cli_flags_reject_mock_with_session_bus() {
        Cli::command().debug_assert();
        assert!(Cli::try_parse_from(["linvolt-gui", "--mock"]).is_ok());
        assert!(Cli::try_parse_from(["linvolt-gui", "--session-bus"]).is_ok());
        assert!(Cli::try_parse_from(["linvolt-gui", "--mock", "--session-bus"]).is_err());
    }
}
