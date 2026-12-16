use std::process::{Command, Output};

use serde_json::Value;

fn run_cli(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_linvolt-cli"))
        .args(args)
        .output()
        .expect("failed to execute linvolt-cli")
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

#[test]
fn status_without_backend_flag_exits_cleanly_with_helpful_message() {
    let out = run_cli(&["status"]);
    assert!(
        out.status.success(),
        "expected clean exit, stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        combined.contains("--direct") && combined.contains("--mock"),
        "expected helpful message noting --direct and --mock, got:\n{combined}"
    );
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
fn status_and_apply_without_backend_emit_valid_json_when_json_flag_set() {
    for args in [
        vec!["--json", "status"],
        vec!["--json", "apply", "--profile", "Performance"],
    ] {
        let out = run_cli(&args);
        assert!(
            out.status.success(),
            "expected clean exit for {args:?}, stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let json: Value = serde_json::from_slice(&out.stdout).expect("stdout must be valid JSON");
        assert_eq!(json["status"], "unimplemented");
        assert!(json["message"]
            .as_str()
            .is_some_and(|m| m.contains("--mock") && m.contains("--direct")));
    }
}
