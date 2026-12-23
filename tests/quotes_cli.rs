use assert_cmd::Command;
use serde_json::{Value, json};

fn command(dir: &std::path::Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_sc"));
    command.env("SC_CONFIG_DIR", dir);
    command
}

#[test]
fn quotes_help_and_capabilities_describe_batch_lookup() {
    let dir = tempfile::tempdir().unwrap();
    let help = command(dir.path())
        .args(["quotes", "--help"])
        .assert()
        .success();
    let help = String::from_utf8_lossy(&help.get_output().stdout);
    assert!(help.contains("--quote-source"));
    assert!(help.contains("default: consolidated"));
    let output = command(dir.path())
        .args(["capabilities", "--json"])
        .assert()
        .success();
    let envelope: Value = serde_json::from_slice(&output.get_output().stdout).unwrap();
    assert!(
        envelope["data"]["commands"]
            .as_array()
            .unwrap()
            .contains(&json!("quotes"))
    );
    assert_eq!(
        envelope["data"]["command_metadata"]["quotes"],
        json!({
            "requires_login": true, "requires_portfolio": false, "max_isins": 100,
            "result_collection": true,
            "quote_source": {
                "flag": "--quote-source", "scope": "batch", "case_insensitive": true,
                "default": "CONSOLIDATED", "values": ["CONSOLIDATED", "MUNC", "SEIX", "XVES"],
                "aliases": {"gettex": "MUNC", "eix": "SEIX", "vestima": "XVES"}
            },
            "item_statuses": ["ok", "not_found", "quote_unavailable"]
        })
    );
}

#[test]
fn quotes_errors_preserve_attribution_and_validate_before_configuration() {
    let dir = tempfile::tempdir().unwrap();
    // Invalid config must never obscure parser or semantic input errors.
    std::fs::write(dir.path().join("config.toml"), "invalid [").unwrap();
    for args in [
        vec!["quotes", "--json"],
        vec!["quotes", "--isin", "bad", "--json"],
        vec!["quotes", "--isin", "ZZ1000000006,", "--json"],
        vec!["quotes", "--isin", ",ZZ1000000006", "--json"],
        vec!["quotes", "--isin", "ZZ1000000006", "--unknown", "--json"],
        vec![
            "quotes",
            "--isin",
            "ZZ1000000006",
            "--quote-source",
            "XETR",
            "--json",
        ],
        vec!["quotes", "--json", "--isin"],
    ] {
        let output = command(dir.path()).args(args).assert().code(10);
        let envelope: Value = serde_json::from_slice(&output.get_output().stdout).unwrap();
        assert_eq!(envelope["command"], "quotes");
        assert_eq!(envelope["error"]["code"], "invalid_input");
        assert!(output.get_output().stderr.is_empty());
    }
    std::fs::write(
        dir.path().join("config.toml"),
        "[auth]\nsession_backend = \"file\"\nsigning_key_backend = \"file\"\n",
    )
    .unwrap();
    for args in [
        vec!["quotes", "--isin", "ZZ1000000006", "--json"],
        vec!["quotes", "--json", "--isin", "ZZ1000000006,ZZ2000000004"],
        vec![
            "quotes",
            "--isin",
            "ZZ1000000006",
            "--isin",
            "ZZ2000000004",
            "--json",
        ],
    ] {
        let output = command(dir.path()).args(args).assert().code(20);
        let envelope: Value = serde_json::from_slice(&output.get_output().stdout).unwrap();
        assert_eq!(envelope["command"], "quotes");
        assert_eq!(envelope["error"]["code"], "no_session");
        assert!(output.get_output().stderr.is_empty());
    }
}

#[test]
fn human_typed_diagnostics_preserve_exit_status_and_recovery() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("config.toml"), "invalid [").unwrap();
    let output = command(dir.path())
        .args(["quotes", "--isin", "bad"])
        .assert()
        .code(10);
    assert!(output.get_output().stdout.is_empty());
    let stderr = String::from_utf8(output.get_output().stderr.clone()).unwrap();
    assert!(stderr.contains("Error: Each --isin element must be"));
    assert!(stderr.contains("Hint: Use --isin ISIN or repeat --isin"));

    std::fs::write(
        dir.path().join("config.toml"),
        "[auth]\nsession_backend = \"file\"\nsigning_key_backend = \"file\"\n",
    )
    .unwrap();
    let legacy = command(dir.path()).args(["whoami"]).assert().code(1);
    assert!(legacy.get_output().stdout.is_empty());
    assert!(String::from_utf8_lossy(&legacy.get_output().stderr).contains("No active session"));
}

#[test]
fn quotes_distinct_limit_is_enforced_before_configuration() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("config.toml"), "invalid [").unwrap();
    let values = (0..101)
        .map(|i| {
            let prefix = format!("ZZ{i:09}");
            (0..10)
                .map(|n| format!("{prefix}{n}"))
                .find(|isin| {
                    let expanded = isin
                        .bytes()
                        .flat_map(|b| {
                            if b.is_ascii_alphabetic() {
                                (u16::from(b - b'A') + 10).to_string()
                            } else {
                                char::from(b).to_string()
                            }
                            .into_bytes()
                        })
                        .collect::<Vec<_>>();
                    expanded
                        .iter()
                        .rev()
                        .enumerate()
                        .map(|(i, b)| {
                            let n = u32::from(b - b'0') * if i % 2 == 1 { 2 } else { 1 };
                            n / 10 + n % 10
                        })
                        .sum::<u32>()
                        .is_multiple_of(10)
                })
                .unwrap()
        })
        .collect::<Vec<_>>()
        .join(",");
    let output = command(dir.path())
        .args(["quotes", "--isin", &values, "--json"])
        .assert()
        .code(10);
    let envelope: Value = serde_json::from_slice(&output.get_output().stdout).unwrap();
    assert_eq!(envelope["error"]["code"], "invalid_input");
    assert!(
        envelope["error"]["message"]
            .as_str()
            .unwrap()
            .contains("101")
    );
    assert!(output.get_output().stderr.is_empty());
}
