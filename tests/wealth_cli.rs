use assert_cmd::Command;
use predicates::prelude::*;
use serde_json::{Value, json};

fn command(config_dir: &std::path::Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_sc"));
    command.env("SC_CONFIG_DIR", config_dir);
    command
}

#[test]
fn help_and_capabilities_describe_wealth_reads_and_units() {
    let tmp = tempfile::tempdir().unwrap();
    command(tmp.path())
        .args(["wealth", "--help"])
        .assert()
        .success()
        .stdout(predicate::str::contains("portfolios").and(predicate::str::contains("overview")));
    command(tmp.path())
        .args(["wealth", "overview", "--help"])
        .assert()
        .success()
        .stdout(predicate::str::contains("--portfolio-id").and(predicate::str::contains("--json")));
    command(tmp.path())
        .args(["wealth", "--json", "overview", "--help"])
        .assert()
        .success()
        .stdout(predicate::str::contains(format!(
            "Usage: {} wealth overview",
            if cfg!(target_os = "windows") {
                "scalable-cli.exe"
            } else {
                "sc"
            }
        )));
    let output = command(tmp.path())
        .args(["capabilities", "--json"])
        .assert()
        .success();
    let envelope: Value = serde_json::from_slice(&output.get_output().stdout).unwrap();
    let commands = envelope["data"]["commands"].as_array().unwrap();
    assert!(commands.contains(&json!("wealth.portfolios")));
    assert!(commands.contains(&json!("wealth.overview")));
    assert_eq!(
        envelope["data"]["command_metadata"]["wealth.portfolios"]["currency"],
        "EUR"
    );
    let metadata = &envelope["data"]["command_metadata"]["wealth.overview"];
    assert_eq!(metadata["read_only"], true);
    assert_eq!(metadata["rate_units"], "fraction");
    assert_eq!(metadata["amount_units"], "unscaled_currency_amount");
    assert_eq!(metadata["currency"], "EUR");
    assert_eq!(metadata["financial_values"], "decimal_strings_or_null");
    assert_eq!(
        metadata["valuation_status"],
        json!(["available", "unavailable"])
    );
    assert_eq!(metadata["unavailable_valuation"], "null_snapshot");
    assert_eq!(
        metadata["timestamp_formats"],
        json!(["iso_local_datetime", "rfc3339"])
    );
    assert_eq!(
        metadata["timestamps"],
        "preserved_without_timezone_inference"
    );
}

#[test]
fn json_flags_and_failures_keep_root_attribution_streams_and_exits() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(
        tmp.path().join("config.toml"),
        "[auth]\nsession_backend = \"file\"\nsigning_key_backend = \"file\"\n",
    )
    .unwrap();
    for (args, attribution, code, exit) in [
        (
            vec!["wealth", "portfolios", "--json"],
            "wealth.portfolios",
            "no_session",
            20,
        ),
        (
            vec!["wealth", "--json", "portfolios"],
            "wealth.portfolios",
            "no_session",
            20,
        ),
        (
            vec!["wealth", "overview", "--json"],
            "wealth.overview",
            "no_session",
            20,
        ),
        (
            vec!["wealth", "--json", "overview"],
            "wealth.overview",
            "no_session",
            20,
        ),
        (
            vec![
                "wealth",
                "--json",
                "overview",
                "--portfolio-id",
                "wealth-1",
                "--json",
            ],
            "wealth.overview",
            "no_session",
            20,
        ),
        (
            vec!["wealth", "overview", "--portfolio-id", " ", "--json"],
            "wealth.overview",
            "invalid_input",
            10,
        ),
        (
            vec!["wealth", "--json", "overview", "--portfolio-id", ""],
            "wealth.overview",
            "invalid_input",
            10,
        ),
        (
            vec!["wealth", "overview", "--portfolio-id", "--json"],
            "wealth.overview",
            "invalid_input",
            10,
        ),
        (
            vec!["wealth", "overview", "--unknown", "--json"],
            "wealth.overview",
            "invalid_input",
            10,
        ),
        (
            vec!["wealth", "--json", "unknown"],
            "wealth",
            "invalid_input",
            10,
        ),
        (vec!["wealth", "--json"], "wealth", "invalid_input", 10),
    ] {
        let output = command(tmp.path()).args(&args).assert().code(exit);
        let envelope: Value = serde_json::from_slice(&output.get_output().stdout).unwrap();
        assert_eq!(envelope["ok"], false, "{args:?}");
        assert_eq!(envelope["command"], attribution, "{args:?}");
        assert_eq!(envelope["error"]["code"], code, "{args:?}");
        assert!(output.get_output().stderr.is_empty(), "{args:?}");
    }
    let output = command(tmp.path())
        .args(["wealth", "overview"])
        .assert()
        .failure();
    assert!(output.get_output().stdout.is_empty());
    assert!(!output.get_output().stderr.is_empty());
    let output = command(tmp.path())
        .args(["wealth", "overview", "--", "--json"])
        .assert()
        .failure();
    assert!(output.get_output().stdout.is_empty());
    assert!(!output.get_output().stderr.is_empty());
}
