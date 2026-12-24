// Release binaries deliberately ignore SC_CONFIG_DIR.
#![cfg(debug_assertions)]

use assert_cmd::Command;
use serde_json::{Value, json};
use std::path::Path;

fn command(config_dir: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_sc"));
    command.env("SC_CONFIG_DIR", config_dir);
    command
}

fn inspect(config_dir: &Path) -> Value {
    let output = command(config_dir)
        .args(["broker", "trade", "reset", "--json"])
        .assert()
        .success();
    assert!(output.get_output().stderr.is_empty());
    let envelope: Value = serde_json::from_slice(&output.get_output().stdout).unwrap();
    assert_eq!(envelope["ok"], true);
    assert_eq!(envelope["command"], "broker.trade.reset");
    envelope["data"].clone()
}

#[test]
fn reset_help_and_capabilities_describe_offline_recovery() {
    let tmp = tempfile::tempdir().unwrap();
    let output = command(tmp.path())
        .args(["broker", "trade", "reset", "--help"])
        .assert()
        .success();
    let help = String::from_utf8_lossy(&output.get_output().stdout);
    assert!(help.contains("--attempt"));
    assert!(help.contains("--json"));

    std::fs::write(
        tmp.path().join("config.toml"),
        "[auth]\nsession_backend = \"file\"\nsigning_key_backend = \"file\"\n",
    )
    .unwrap();
    let output = command(tmp.path())
        .args(["capabilities", "--json"])
        .assert()
        .success();
    let envelope: Value = serde_json::from_slice(&output.get_output().stdout).unwrap();
    assert!(
        envelope["data"]["commands"]
            .as_array()
            .unwrap()
            .contains(&json!("broker.trade.reset"))
    );
    assert_eq!(
        envelope["data"]["command_metadata"]["broker.trade.reset"]["offline"],
        true
    );
}

#[test]
fn reset_without_local_state_bypasses_configuration_and_sessions() {
    let tmp = tempfile::tempdir().unwrap();
    let config_path = tmp.path().join("config.toml");
    std::fs::write(&config_path, "invalid [").unwrap();
    assert_eq!(
        inspect(tmp.path()),
        json!({"status": "no_local_state", "reset": false})
    );
    let output = command(tmp.path())
        .args(["broker", "trade", "reset"])
        .assert()
        .success();
    assert!(output.get_output().stderr.is_empty());
    assert!(
        String::from_utf8_lossy(&output.get_output().stdout)
            .contains("No saved local trade confirmation")
    );
    let output = command(tmp.path())
        .args(["broker", "trade", "reset", "--attempt", "stale", "--json"])
        .assert()
        .success();
    let envelope: Value = serde_json::from_slice(&output.get_output().stdout).unwrap();
    assert_eq!(envelope["data"]["reset"], false);
    assert_eq!(std::fs::read_to_string(config_path).unwrap(), "invalid [");
}

#[test]
fn inspection_preserves_damaged_state_and_reset_targets_the_current_bytes() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(tmp.path().join("config.toml"), "invalid [").unwrap();
    let path = tmp.path().join("trade_confirmation_v2.json");
    let original = b"\xffprivate-damaged-trade-record";
    std::fs::write(&path, original).unwrap();
    let data = inspect(tmp.path());
    assert_eq!(data["status"], "inspection");
    assert_eq!(data["reset"], false);
    assert_eq!(data["record"]["state"], "damaged");
    assert!(data["record"]["scope"].is_null());
    assert_eq!(std::fs::read(&path).unwrap(), original);
    let reference = data["record"]["attempt"].as_str().unwrap();

    let output = command(tmp.path())
        .args(["broker", "trade", "reset"])
        .assert()
        .success();
    let text = String::from_utf8_lossy(&output.get_output().stdout);
    assert!(text.contains(reference));
    assert!(text.contains("damaged"));
    assert!(!text.contains("private-damaged-trade-record"));

    let replacement = b"a different damaged trade record";
    std::fs::write(&path, replacement).unwrap();
    let output = command(tmp.path())
        .args(["broker", "trade", "reset", "--attempt", reference, "--json"])
        .assert()
        .code(30);
    assert!(output.get_output().stderr.is_empty());
    let envelope: Value = serde_json::from_slice(&output.get_output().stdout).unwrap();
    assert_eq!(envelope["ok"], false);
    assert_eq!(envelope["command"], "broker.trade.reset");
    assert_eq!(envelope["error"]["code"], "trade_reset_stale");
    assert_eq!(std::fs::read(&path).unwrap(), replacement);

    let data = inspect(tmp.path());
    let current = data["record"]["attempt"].as_str().unwrap();
    assert_ne!(current, reference);
    let output = command(tmp.path())
        .args(["broker", "trade", "reset", "--attempt", current, "--json"])
        .assert()
        .success();
    assert!(output.get_output().stderr.is_empty());
    let envelope: Value = serde_json::from_slice(&output.get_output().stdout).unwrap();
    assert_eq!(envelope["command"], "broker.trade.reset");
    assert_eq!(envelope["data"]["status"], "reset");
    assert_eq!(envelope["data"]["reset"], true);
    assert_eq!(envelope["data"]["record"]["attempt"], current);
    assert!(!path.exists());
    assert!(tmp.path().join("trade_state.lock").exists());

    std::fs::write(&path, original).unwrap();
    let data = inspect(tmp.path());
    let reference = data["record"]["attempt"].as_str().unwrap();
    let output = command(tmp.path())
        .args(["broker", "trade", "reset", "--attempt", reference])
        .assert()
        .success();
    assert!(output.get_output().stderr.is_empty());
    assert!(
        String::from_utf8_lossy(&output.get_output().stdout)
            .contains("No order was placed or cancelled")
    );
    assert!(!path.exists());
}

#[test]
fn reset_errors_preserve_machine_and_human_contracts_before_configuration() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(tmp.path().join("config.toml"), "invalid [").unwrap();
    let output = command(tmp.path())
        .args(["broker", "trade", "reset", "--attempt", "--json"])
        .assert()
        .code(10);
    assert!(output.get_output().stderr.is_empty());
    let envelope: Value = serde_json::from_slice(&output.get_output().stdout).unwrap();
    assert_eq!(envelope["command"], "broker.trade.reset");
    assert_eq!(envelope["error"]["code"], "invalid_input");

    let path = tmp.path().join("trade_confirmation_v2.json");
    std::fs::write(&path, "damaged").unwrap();
    let output = command(tmp.path())
        .args(["broker", "trade", "reset", "--attempt", "stale"])
        .assert()
        .code(30);
    assert!(output.get_output().stdout.is_empty());
    let stderr = String::from_utf8_lossy(&output.get_output().stderr);
    assert!(stderr.contains("Nothing was reset"));
    assert!(stderr.contains("Hint:"));
    assert_eq!(std::fs::read_to_string(path).unwrap(), "damaged");
}

#[test]
#[cfg(any(unix, windows))]
fn reset_refuses_a_live_trade_without_changing_the_record() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(tmp.path().join("config.toml"), "invalid [").unwrap();
    let path = tmp.path().join("trade_confirmation_v2.json");
    std::fs::write(&path, "damaged").unwrap();
    let data = inspect(tmp.path());
    let reference = data["record"]["attempt"].as_str().unwrap();
    let lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(tmp.path().join("trade_state.lock"))
        .unwrap();
    lock.lock().unwrap();
    let output = command(tmp.path())
        .args(["broker", "trade", "reset", "--attempt", reference, "--json"])
        .timeout(std::time::Duration::from_secs(5))
        .assert()
        .code(30);
    assert!(output.get_output().stderr.is_empty());
    let envelope: Value = serde_json::from_slice(&output.get_output().stdout).unwrap();
    assert_eq!(envelope["error"]["code"], "trade_reset_busy");
    assert_eq!(std::fs::read_to_string(path).unwrap(), "damaged");
}
