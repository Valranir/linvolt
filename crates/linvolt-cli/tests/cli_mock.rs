use std::process::{Command, Output};

use serde_json::Value;

fn run_cli_with_env(args: &[&str], envs: &[(&str, &str)]) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_linvolt-cli"));
    cmd.args(args);
    for (k, v) in envs {
        cmd.env(k, v);
    }
    cmd.output().expect("failed to execute linvolt-cli")
}

#[test]
fn mock_status_json_contains_expected_sections() {
    let out = run_cli(&["--mock", "--json", "status"]);
    assert!(
        out.status.success(),
        "expected success, stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let json: Value = serde_json::from_slice(&out.stdout).expect("stdout must be valid JSON");
    for key in ["fivr", "tpl", "thermal", "hwp", "telemetry"] {
        assert!(
            json.get(key).is_some(),
            "missing JSON key '{key}' in {json}"
        );
    }
    assert!(json["fivr"].is_array(), "expected fivr array in {json}");
}

#[test]
fn mock_status_read_only_json_degrades_fivr_gracefully() {
    let out = run_cli(&["status", "--mock", "--read-only", "--json"]);
    assert!(
        out.status.success(),
        "expected read-only status to succeed, stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let json: Value = serde_json::from_slice(&out.stdout).expect("stdout must be valid JSON");
    for key in ["fivr", "tpl", "thermal", "hwp", "telemetry"] {
        assert!(
            json.get(key).is_some(),
            "missing JSON key '{key}' in {json}"
        );
    }
    assert!(
        json["fivr"].is_null(),
        "expected fivr: null in strict read-only mode, got {}",
        json["fivr"]
    );
    assert!(json["tpl"].is_object());
    assert!(json["thermal"].is_object());
    assert!(json["hwp"].is_object());
    assert!(json["telemetry"].is_object());
}

#[test]
fn mock_apply_dry_run_prints_hex_msr_plans() {
    let out = run_cli(&["--mock", "--dry-run", "apply", "--profile", "Performance"]);
    assert!(
        out.status.success(),
        "expected success, stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("MSR 0x150"),
        "expected MSR 0x150 plan in stdout:\n{stdout}"
    );
    assert!(
        stdout.contains("MSR 0x610"),
        "expected MSR 0x610 plan in stdout:\n{stdout}"
    );
}

#[test]
fn mock_apply_dry_run_json_outputs_apply_report() {
    let out = run_cli(&[
        "apply",
        "--mock",
        "--dry-run",
        "--json",
        "--profile",
        "Performance",
    ]);
    assert!(
        out.status.success(),
        "expected success, stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let json: Value = serde_json::from_slice(&out.stdout).expect("stdout must be valid JSON");
    let msr_plans = json["msr_plans"]
        .as_array()
        .expect("msr_plans must be an array");
    assert!(
        msr_plans.iter().any(|p| p["register"] == 0x150),
        "expected 0x150 in msr_plans"
    );
    assert!(
        msr_plans.iter().any(|p| p["register"] == 0x610),
        "expected 0x610 in msr_plans"
    );
}

#[test]
fn mock_apply_read_only_fails_with_read_only_error() {
    let out = run_cli(&["--mock", "--read-only", "apply", "--profile", "Performance"]);
    assert!(
        !out.status.success(),
        "expected non-zero exit for --read-only apply"
    );

    let stderr = String::from_utf8_lossy(&out.stderr);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let combined = format!("{stdout}\n{stderr}").to_lowercase();
    assert!(
        combined.contains("read-only") || combined.contains("readonly"),
        "expected clear ReadOnlyMode error message, got:\n{combined}"
    );
}

#[test]
fn bench_json_runs_and_reports_zero_errors() {
    let out = run_cli(&["--json", "bench", "--threads", "2", "--preset", "quick"]);
    assert!(
        out.status.success(),
        "expected success, stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let json: Value = serde_json::from_slice(&out.stdout).expect("stdout must be valid JSON");
    assert_eq!(json["threads"], 2);
    assert_eq!(json["errors"], 0);
    assert_eq!(json["cancelled"], false);
    let elapsed = json["elapsed_secs"]
        .as_f64()
        .expect("elapsed_secs must be a number");
    assert!(elapsed > 0.0, "expected elapsed_secs > 0.0, got {elapsed}");
}

fn run_cli(args: &[&str]) -> Output {
    run_cli_with_env(args, &[])
}

#[test]
fn mock_and_direct_flags_conflict() {
    let out = run_cli(&["--mock", "--direct", "status"]);
    assert!(!out.status.success(), "expected --mock --direct conflict");
}

#[test]
fn read_only_takes_precedence_over_dry_run() {
    let out = run_cli(&[
        "--mock",
        "--read-only",
        "--dry-run",
        "apply",
        "--profile",
        "Performance",
    ]);
    assert!(!out.status.success(), "expected ReadOnlyMode failure");
    let combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
    .to_lowercase();
    assert!(combined.contains("read-only"));
}

#[test]
fn apply_unknown_profile_exits_nonzero() {
    let out = run_cli(&["--mock", "--dry-run", "apply", "--profile", "NoSuchProfile"]);
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("NoSuchProfile"), "stderr: {stderr}");
}

#[test]
fn apply_custom_config_file_works_in_mock_dry_run() {
    let path = std::env::temp_dir().join("linvolt_cli_test_config.toml");
    let cfg = linvolt_core::config::Config::default_builtin();
    let toml_str = toml::to_string_pretty(&cfg).expect("serialize default config");
    std::fs::write(&path, toml_str).expect("write temp config");

    let path_str = path.to_string_lossy().into_owned();
    let out = run_cli(&[
        "--mock",
        "--dry-run",
        "apply",
        "--profile",
        "Balanced",
        "--config",
        &path_str,
    ]);
    let _ = std::fs::remove_file(&path);

    assert!(
        out.status.success(),
        "expected success with --config, stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn mock_status_dry_run_json_skips_fivr_readback_with_note() {
    let out = run_cli(&["--mock", "--dry-run", "--json", "status"]);
    assert!(
        out.status.success(),
        "expected dry-run status to succeed, stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let json: Value = serde_json::from_slice(&out.stdout).expect("stdout must be valid JSON");
    assert!(
        json["fivr"].is_null(),
        "expected fivr: null in dry-run mode, got {}",
        json["fivr"]
    );
    let notes = json["notes"].as_array().expect("notes must be an array");
    assert!(
        notes.iter().any(|n| n
            .as_str()
            .is_some_and(|s| s.contains("FIVR readback skipped"))),
        "expected dry-run FIVR note in {notes:?}"
    );
}

#[test]
fn mock_profile_list_json_outputs_builtin_profiles() {
    let out = run_cli(&["--mock", "--json", "profile", "list"]);
    assert!(
        out.status.success(),
        "expected success, stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let json: Value = serde_json::from_slice(&out.stdout).expect("stdout must be valid JSON");
    assert!(json["active_profile"].is_null());
    let profiles = json["profiles"]
        .as_array()
        .expect("profiles must be an array");
    for expected in ["Default", "Balanced", "Performance", "Battery"] {
        assert!(
            profiles.iter().any(|p| p == expected),
            "expected '{expected}' in {profiles:?}"
        );
    }
}

#[test]
fn mock_profile_set_dry_run_json_outputs_apply_report() {
    let out = run_cli(&[
        "--mock",
        "--dry-run",
        "--json",
        "profile",
        "set",
        "Performance",
    ]);
    assert!(
        out.status.success(),
        "expected success, stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let json: Value = serde_json::from_slice(&out.stdout).expect("stdout must be valid JSON");
    let msr_plans = json["msr_plans"]
        .as_array()
        .expect("msr_plans must be an array");
    assert!(msr_plans.iter().any(|p| p["register"] == 0x150));
    assert!(msr_plans.iter().any(|p| p["register"] == 0x610));
}

#[test]
fn new_subcommands_and_flags_parse_help_cleanly() {
    for args in [
        vec!["--help"],
        vec!["set", "--help"],
        vec!["apply", "--help"],
        vec!["profile", "--help"],
        vec!["profile", "list", "--help"],
        vec!["profile", "set", "--help"],
        vec!["safe-mode", "--help"],
        vec!["safe-mode", "clear", "--help"],
        vec!["safe-mode", "status", "--help"],
        vec!["confirm", "--help"],
        vec!["save", "--help"],
        vec!["revert", "--help"],
    ] {
        let out = run_cli(&args);
        assert!(
            out.status.success(),
            "expected help success for {args:?}, stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    let root_help = String::from_utf8_lossy(&run_cli(&["--help"]).stdout).into_owned();
    assert!(root_help.contains("--session-bus"), "{root_help}");
    assert!(root_help.contains("set"), "{root_help}");
    let set_help = String::from_utf8_lossy(&run_cli(&["set", "--help"]).stdout).into_owned();
    assert!(set_help.contains("--core"), "{set_help}");
    assert!(set_help.contains("--pl1"), "{set_help}");
    assert!(set_help.contains("--pl1-clamp"), "{set_help}");
    assert!(set_help.contains("--sync-mmio"), "{set_help}");
    let apply_help = String::from_utf8_lossy(&run_cli(&["apply", "--help"]).stdout).into_owned();
    assert!(apply_help.contains("--no-confirm"), "{apply_help}");
}

#[test]
fn mock_set_dry_run_tunes_fivr_and_tpl_and_rejects_overvolt() {
    let out = run_cli(&[
        "--mock",
        "--dry-run",
        "--json",
        "set",
        "--core",
        "-50",
        "--pl1",
        "65",
        "--pl1-clamp",
        "true",
        "--sync-mmio",
        "true",
    ]);
    assert!(
        out.status.success(),
        "expected success, stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let json: Value = serde_json::from_slice(&out.stdout).expect("stdout must be valid JSON");
    let msr_plans = json["msr_plans"].as_array().expect("msr_plans array");
    assert!(msr_plans.iter().any(|p| p["register"] == 0x150));
    assert!(msr_plans.iter().any(|p| p["register"] == 0x610));

    let bad = run_cli(&["--mock", "set", "--core", "10"]);
    assert!(!bad.status.success());
    let stderr = String::from_utf8_lossy(&bad.stderr);
    assert!(
        stderr.contains("safety") || stderr.contains("Safety"),
        "expected safety rejection for positive voltage, got: {stderr}"
    );
}

#[test]
fn daemon_only_commands_reject_mock_mode() {
    for args in [
        vec!["--mock", "safe-mode", "clear"],
        vec!["--mock", "safe-mode", "status"],
        vec!["--mock", "confirm"],
        vec!["--mock", "save"],
        vec!["--mock", "revert"],
    ] {
        let out = run_cli(&args);
        assert!(
            !out.status.success(),
            "expected non-zero exit for {args:?} under --mock"
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("linvoltd"),
            "expected message mentioning linvoltd for {args:?}, got: {stderr}"
        );
    }
}

#[test]
fn offline_dbus_emits_clear_error_and_valid_json_when_json_flag_set() {
    let env = [(
        "DBUS_SESSION_BUS_ADDRESS",
        "unix:path=/nonexistent-linvolt-test-bus",
    )];

    let human_out = run_cli_with_env(&["--session-bus", "status"], &env);
    assert!(!human_out.status.success());
    let stderr = String::from_utf8_lossy(&human_out.stderr);
    assert!(
        stderr.contains("D-Bus") || stderr.contains("linvoltd"),
        "expected clear D-Bus error, got: {stderr}"
    );

    for args in [
        vec!["--session-bus", "--json", "status"],
        vec!["--session-bus", "--json", "profile", "list"],
        vec!["--session-bus", "--json", "profile", "set", "Balanced"],
        vec!["--session-bus", "--json", "safe-mode", "status"],
        vec!["--session-bus", "--json", "safe-mode", "clear"],
        vec!["--session-bus", "--json", "confirm"],
        vec!["--session-bus", "--json", "save"],
        vec!["--session-bus", "--json", "revert"],
        vec![
            "--session-bus",
            "--json",
            "apply",
            "--profile",
            "Performance",
        ],
    ] {
        let out = run_cli_with_env(&args, &env);
        assert!(
            !out.status.success(),
            "expected non-zero exit for offline D-Bus {args:?}"
        );
        let json: Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
            panic!(
                "stdout must be valid JSON for {args:?} ({e}):\nstdout: {}\nstderr: {}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            )
        });
        assert_eq!(json["status"], "error", "got {json} for {args:?}");
        assert!(
            json["error"].as_str().is_some_and(|s| !s.is_empty()),
            "expected non-empty error string in {json} for {args:?}"
        );
    }
}

#[test]
fn dbus_mode_rejects_read_only_and_dry_run_before_connecting() {
    let env = [(
        "DBUS_SESSION_BUS_ADDRESS",
        "unix:path=/nonexistent-linvolt-test-bus",
    )];

    let mutating_cmds: [&[&str]; 6] = [
        &["apply", "--profile", "Performance"],
        &["profile", "set", "Performance"],
        &["safe-mode", "clear"],
        &["confirm"],
        &["save"],
        &["revert"],
    ];

    for flag in ["--read-only", "--dry-run"] {
        for cmd in mutating_cmds {
            let mut args = vec!["--session-bus", "--json", flag];
            args.extend_from_slice(cmd);
            let out = run_cli_with_env(&args, &env);
            assert!(!out.status.success(), "expected non-zero exit for {args:?}");
            let json: Value =
                serde_json::from_slice(&out.stdout).expect("stdout must be valid JSON error");
            assert_eq!(json["status"], "error");
            let err = json["error"].as_str().unwrap_or("");
            assert!(
                err.contains(flag) && err.contains("--mock") && err.contains("--direct"),
                "expected clear read-only/dry-run rejection for {args:?}, got: {err}"
            );
        }
    }
}

#[test]
fn import_throttlestop_preview_and_mock_dry_run_apply() {
    let path =
        std::env::temp_dir().join(format!("linvolt_cli_ts_import_{}.ini", std::process::id()));
    let ini = "[ThrottleStop]\n\
        ProfileName0=Gaming\n\
        Profile=0\n\
        UnlockVoltage00=1\n\
        FIVRVoltage00=0xF9A00000\n\
        POWERLIMITEAX=0x00ED8190\n\
        BDPROCHOT=1\n\
        PROCHOTOffset=5\n\
        EPP0=0\n";
    std::fs::write(&path, ini).expect("write temp ThrottleStop.ini");
    let path_str = path.to_string_lossy().into_owned();

    // 1. Safe preview without --apply (no daemon or --mock needed)
    let preview = run_cli(&["--json", "import-throttlestop", &path_str]);
    assert!(
        preview.status.success(),
        "preview failed: {}",
        String::from_utf8_lossy(&preview.stderr)
    );
    let pjson: Value = serde_json::from_slice(&preview.stdout).expect("valid preview JSON");
    assert_eq!(pjson["active_profile_name"], "Gaming");
    assert!(
        pjson["profiles"]["Gaming"]["fivr"]["Core"]
            .as_f64()
            .unwrap()
            < -49.0
    );

    // 2. Apply via --mock --dry-run
    let applied = run_cli(&[
        "--mock",
        "--dry-run",
        "--json",
        "import-throttlestop",
        &path_str,
        "--apply",
    ]);
    let _ = std::fs::remove_file(&path);
    assert!(
        applied.status.success(),
        "mock dry-run apply failed: {}",
        String::from_utf8_lossy(&applied.stderr)
    );
    let ajson: Value = serde_json::from_slice(&applied.stdout).expect("valid apply JSON");
    assert_eq!(ajson["profile"], "Gaming");
    assert!(!ajson["report"]["msr_plans"].as_array().unwrap().is_empty());
}
