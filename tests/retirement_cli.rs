use assert_cmd::Command;
use predicates::prelude::*;
use serde_json::{Value, json};

fn command(config_dir: &std::path::Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_sc"));
    command.env("SC_CONFIG_DIR", config_dir);
    command
}

#[test]
fn help_and_capabilities_describe_the_read_only_overview() {
    let tmp = tempfile::tempdir().unwrap();
    command(tmp.path())
        .args(["retirement", "overview", "--help"])
        .assert()
        .success()
        .stdout(predicate::str::contains("--product-id").and(predicate::str::contains("--json")));
    let output = command(tmp.path())
        .args(["capabilities", "--json"])
        .assert()
        .success();
    let envelope: Value = serde_json::from_slice(&output.get_output().stdout).unwrap();
    let commands = envelope["data"]["commands"].as_array().unwrap();
    assert!(commands.contains(&json!("retirement.overview")));
    let metadata = &envelope["data"]["command_metadata"]["retirement.overview"];
    assert_eq!(metadata["read_only"], true);
    assert_eq!(metadata["json_supported"], true);
    assert_eq!(metadata["rate_units"], "fraction");
    assert_eq!(metadata["financial_values"], "decimal_strings_or_null");
}

#[test]
fn json_at_either_level_preserves_attribution_and_validates_id_before_login() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(
        tmp.path().join("config.toml"),
        "[auth]\nsession_backend = \"file\"\nsigning_key_backend = \"file\"\n",
    )
    .unwrap();
    for (args, code, exit) in [
        (vec!["retirement", "overview", "--json"], "no_session", 20),
        (
            vec![
                "retirement",
                "--json",
                "overview",
                "--product-id",
                "personal",
            ],
            "no_session",
            20,
        ),
        (
            vec!["retirement", "overview", "--product-id", " ", "--json"],
            "invalid_input",
            10,
        ),
        (
            vec!["retirement", "--json", "overview", "--product-id"],
            "invalid_input",
            10,
        ),
    ] {
        let output = command(tmp.path()).args(&args).assert().code(exit);
        let envelope: Value = serde_json::from_slice(&output.get_output().stdout).unwrap();
        assert_eq!(envelope["ok"], false, "{args:?}");
        assert_eq!(envelope["command"], "retirement.overview", "{args:?}");
        assert_eq!(envelope["error"]["code"], code, "{args:?}");
        assert!(output.get_output().stderr.is_empty(), "{args:?}");
    }
    command(tmp.path())
        .args(["retirement", "overview"])
        .assert()
        .failure()
        .stdout(predicate::str::is_empty())
        .stderr(predicate::str::is_empty().not());
}
