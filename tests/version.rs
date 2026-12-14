use assert_cmd::Command;
use predicates::prelude::*;
use std::fs;

const EXECUTABLE_NAME: &str = if cfg!(target_os = "windows") {
    "scalable-cli.exe"
} else {
    "sc"
};

fn write_test_config(config_dir: &tempfile::TempDir) {
    let config = r#"[auth]
session_backend = "file"
signing_key_backend = "file"
"#;
    fs::write(config_dir.path().join("config.toml"), config).expect("write config");
}

#[test]
fn version_flag_prints_cli_version() {
    let config_dir = tempfile::tempdir().expect("tempdir");
    write_test_config(&config_dir);

    Command::new(env!("CARGO_BIN_EXE_sc"))
        .env("SC_CONFIG_DIR", config_dir.path())
        .arg("--version")
        .assert()
        .success()
        .stdout(predicate::str::contains(env!("CARGO_PKG_VERSION")))
        .stdout(predicate::str::starts_with(format!("{EXECUTABLE_NAME} ")));
}

#[test]
fn help_uses_the_platform_executable_name() {
    Command::new(env!("CARGO_BIN_EXE_sc"))
        .arg("--help")
        .assert()
        .success()
        .stdout(predicate::str::contains(format!(
            "Usage: {EXECUTABLE_NAME} <COMMAND>"
        )))
        .stdout(predicate::str::contains(format!(
            "  {EXECUTABLE_NAME} login"
        )));
}

#[test]
fn human_and_machine_session_errors_use_the_platform_login_command() {
    let config_dir = tempfile::tempdir().unwrap();
    write_test_config(&config_dir);

    Command::new(env!("CARGO_BIN_EXE_sc"))
        .env("SC_CONFIG_DIR", config_dir.path())
        .arg("whoami")
        .assert()
        .failure()
        .stderr(predicate::str::contains(format!(
            "Run '{EXECUTABLE_NAME} login'."
        )));

    let output = Command::new(env!("CARGO_BIN_EXE_sc"))
        .env("SC_CONFIG_DIR", config_dir.path())
        .args(["whoami", "--json"])
        .assert()
        .code(20);
    let value: serde_json::Value = serde_json::from_slice(&output.get_output().stdout).unwrap();
    assert_eq!(value["command"], "whoami");
    assert_eq!(value["error"]["code"], "no_session");
    assert_eq!(
        value["error"]["message"],
        format!("No active session. Run '{EXECUTABLE_NAME} login'.")
    );
    assert_eq!(
        value["hints"][0],
        format!("Run '{EXECUTABLE_NAME} login' first to create a session.")
    );
}
