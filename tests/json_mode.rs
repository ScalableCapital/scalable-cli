use assert_cmd::Command;
use predicates::prelude::*;
use serde_json::{Value, json};
use std::fs;
use std::path::Path;

fn sc_command() -> Command {
    Command::new(env!("CARGO_BIN_EXE_sc"))
}

fn write_test_config(config_dir: &Path) {
    let config = r#"[auth]
session_backend = "file"
signing_key_backend = "file"
"#;
    fs::write(config_dir.join("config.toml"), config).expect("write config");
}

#[test]
fn capabilities_returns_machine_json_envelope() {
    let config_dir = tempfile::tempdir().expect("tempdir");
    write_test_config(config_dir.path());
    let assert = sc_command()
        .args(["capabilities", "--json"])
        .env("SC_CONFIG_DIR", config_dir.path())
        .assert()
        .success();

    let stdout = String::from_utf8(assert.get_output().stdout.clone()).expect("utf8 stdout");
    let envelope: Value = serde_json::from_str(&stdout).expect("machine json envelope");
    assert_eq!(stdout.lines().count(), 1, "stdout must be one JSON line");
    assert!(
        assert.get_output().stderr.is_empty(),
        "machine commands must not write to stderr"
    );
    let data = &envelope["data"];
    let commands = data["commands"]
        .as_array()
        .expect("capabilities commands array");
    let buy_workflow = &data["workflows"]["broker.trade.buy"];
    for (side, keys) in [
        (
            "buy",
            vec![
                "phase_1_command_template_json",
                "phase_2_command_template_json",
                "phase_1_command_template_json_shares",
                "phase_2_command_template_json_shares",
            ],
        ),
        (
            "sell",
            vec![
                "phase_1_command_template_json",
                "phase_2_command_template_json",
            ],
        ),
    ] {
        let workflow = &data["workflows"][format!("broker.trade.{side}")];
        assert!(
            workflow["phase_1_presentation_requirement"]["required_leaf_paths"]
                .as_array()
                .expect("required leaf paths")
                .contains(&json!("/result/regulatory_disclosures/market_data_notice"))
        );
        for key in keys {
            let template = workflow[key].as_str().expect("trade template");
            let order_types = if side == "sell" {
                "<market|limit|stop|stop-limit|trailing-stop>"
            } else {
                "<market|limit|stop|stop-limit>"
            };
            assert!(template.contains(order_types));
            if side == "sell" {
                assert!(template.contains("--trail-amount <EUR> | --trail-percent <PERCENT>"));
            }
            assert!(template.contains("--limit-price <LIMIT_PRICE>"));
            assert!(template.contains("--stop-price <STOP_PRICE>"));
        }
    }

    assert_eq!(envelope["ok"], json!(true));
    assert_eq!(envelope["command"], json!("capabilities"));
    assert!(commands.contains(&json!("login")));
    assert!(commands.contains(&json!("overnight")));
    assert!(commands.contains(&json!("broker.portfolios")));
    assert!(commands.contains(&json!("broker.overview")));
    assert!(commands.contains(&json!("broker.order-venues")));
    assert!(commands.contains(&json!("broker.watchlist.add")));
    assert!(commands.contains(&json!("broker.watchlist.remove")));
    assert!(commands.contains(&json!("broker.portfolio-groups")));
    assert!(commands.contains(&json!("broker.portfolio-groups.create")));
    assert!(commands.contains(&json!("broker.portfolio-groups.update")));
    assert!(commands.contains(&json!("broker.portfolio-groups.delete")));
    assert!(commands.contains(&json!("broker.portfolio-groups.assign")));
    assert!(commands.contains(&json!("broker.portfolio-groups.unassign")));
    assert!(commands.contains(&json!("broker.chart")));
    assert!(commands.contains(&json!("broker.performance-matrix")));
    assert!(commands.contains(&json!("broker.candlesticks")));
    assert!(commands.contains(&json!("broker.quote")));
    assert!(commands.contains(&json!("broker.price-alerts.update")));
    assert!(commands.contains(&json!("broker.price-alerts.remove")));
    assert!(commands.contains(&json!("broker.savings-plans.config")));
    assert!(commands.contains(&json!("broker.trade.buy")));
    assert!(commands.contains(&json!("broker.trade.sell")));
    assert!(commands.contains(&json!("broker.trade.cancel")));
    assert_eq!(
        data["command_metadata"]["broker.chart"],
        json!({"targets": ["security", "portfolio"], "historical_only": true})
    );
    assert_eq!(data["auth"]["modes"], json!(["device"]));
    assert_eq!(data["auth"]["non_interactive_modes"], json!([]));
    assert_eq!(
        data["command_metadata"]["login"],
        json!({
            "human_only": true,
            "json_supported": false
        })
    );
    assert_eq!(buy_workflow["preferred_output"], json!("json"));
    assert_eq!(
        buy_workflow["phase_1_presentation_requirement"]["must_present_all_information"],
        json!(true)
    );
    assert_eq!(
        buy_workflow["phase_1_presentation_requirement"]["requires_explicit_user_confirmation_between_phases"],
        json!(true)
    );
    assert_eq!(
        buy_workflow["phase_1_presentation_requirement"]["forbid_automatic_phase_2_execution"],
        json!(true)
    );
    assert_eq!(
        buy_workflow["phase_1_presentation_requirement"]["confirmation_must_be_separate_step"],
        json!(true)
    );
    let executable = if cfg!(target_os = "windows") {
        "scalable-cli.exe"
    } else {
        "sc"
    };
    for workflow in [
        "broker.trade.buy",
        "broker.trade.sell",
        "broker.savings-plans.add",
    ] {
        for key in [
            "phase_1_command_template_json",
            "phase_2_command_template_json",
        ] {
            let template = data["workflows"][workflow][key]
                .as_str()
                .expect("command template");
            assert!(
                template.starts_with(&format!("{executable} ")),
                "{template}"
            );
        }
    }
    assert!(
        buy_workflow["phase_1_command_template_json_shares"]
            .as_str()
            .expect("buy shares phase 1 template")
            .contains("--shares <SHARES>")
    );
    assert!(
        buy_workflow["phase_2_command_template_json"]
            .as_str()
            .expect("phase 2 template")
            .contains("--acknowledge-appropriateness-warning")
    );
    assert!(
        buy_workflow["phase_2_command_template_json_shares"]
            .as_str()
            .expect("buy shares phase 2 template")
            .contains("--shares <SHARES>")
    );

    let presentation = &buy_workflow["phase_1_presentation_requirement"];
    assert_eq!(
        presentation["must_present_all_information"],
        Value::Bool(true)
    );
    assert_eq!(
        presentation["requires_explicit_user_confirmation_between_phases"],
        Value::Bool(true)
    );
    assert_eq!(
        presentation["forbid_automatic_phase_2_execution"],
        Value::Bool(true)
    );
    assert_eq!(
        presentation["confirmation_must_be_separate_step"],
        Value::Bool(true)
    );
    assert_eq!(
        presentation["raw_json_only_on_user_request"],
        Value::Bool(true)
    );

    let section_order = presentation["section_order"]
        .as_array()
        .expect("section order");
    let price_warnings_idx = section_order
        .iter()
        .position(|item| item.as_str() == Some("price_warnings"))
        .expect("price warnings section");
    let ex_ante_idx = section_order
        .iter()
        .position(|item| item.as_str() == Some("ex_ante_costs"))
        .expect("ex ante section");
    let suitability_idx = section_order
        .iter()
        .position(|item| item.as_str() == Some("suitability"))
        .expect("suitability section");
    let disclosures_idx = section_order
        .iter()
        .position(|item| item.as_str() == Some("regulatory_disclosures"))
        .expect("regulatory disclosures section");
    let document_links_idx = section_order
        .iter()
        .position(|item| item.as_str() == Some("document_links"))
        .expect("document links section");
    let confirmation_idx = section_order
        .iter()
        .position(|item| item.as_str() == Some("confirmation"))
        .expect("confirmation section");
    assert_eq!(price_warnings_idx + 1, ex_ante_idx);
    assert_eq!(suitability_idx, ex_ante_idx + 1);
    assert_eq!(disclosures_idx, suitability_idx + 1);
    assert_eq!(document_links_idx, disclosures_idx + 1);
    assert_eq!(confirmation_idx, document_links_idx + 1);

    let required_leaf_paths = presentation["required_leaf_paths"]
        .as_array()
        .expect("required leaf paths");
    assert!(required_leaf_paths.iter().any(|item| {
        item.as_str() == Some("/result/ex_ante_costs/entryCosts/serviceCosts/amount")
    }));
    assert!(required_leaf_paths.iter().any(|item| {
        item.as_str() == Some("/result/ex_ante_costs/entryCosts/productCosts/amount")
    }));
    assert!(required_leaf_paths.iter().any(|item| {
        item.as_str() == Some("/result/ex_ante_costs/effectOnReturn/initialYearCosts/amount")
    }));
    assert!(required_leaf_paths.iter().any(|item| {
        item.as_str() == Some("/result/ex_ante_costs/effectOnReturn/followingYearsCosts/amount")
    }));
    assert!(
        required_leaf_paths
            .iter()
            .any(|item| item.as_str() == Some("/result/price_warnings/items"))
    );
    assert!(
        required_leaf_paths
            .iter()
            .any(|item| item.as_str() == Some("/result/suitability/source"))
    );
    assert!(
        required_leaf_paths
            .iter()
            .any(|item| item.as_str() == Some("/result/suitability/status"))
    );
    assert!(
        required_leaf_paths
            .iter()
            .any(|item| item.as_str() == Some("/result/suitability/questionnaire_required"))
    );
    assert!(
        !required_leaf_paths
            .iter()
            .any(|item| item.as_str() == Some("/result/intent/amount"))
    );
    assert!(
        !required_leaf_paths
            .iter()
            .any(|item| item.as_str() == Some("/result/intent/shares"))
    );
    assert!(
        !required_leaf_paths
            .iter()
            .any(|item| { item.as_str() == Some("/result/appropriateness/status") })
    );
    assert!(
        required_leaf_paths
            .iter()
            .any(|item| { item.as_str() == Some("/result/document_links/client_documents") })
    );
    assert!(required_leaf_paths.iter().any(|item| {
        item.as_str() == Some("/result/regulatory_disclosures/ex_ante_costs_notice")
    }));
    assert_eq!(
        buy_workflow["phase_1_presentation_requirement"]["raw_json_only_on_user_request"],
        json!(true)
    );
}

#[test]
fn parse_failure_with_json_returns_machine_envelope_for_missing_required_args() {
    let assert = sc_command()
        .args(["broker", "context", "select", "--json"])
        .assert()
        .failure()
        .code(10);

    let stdout = String::from_utf8(assert.get_output().stdout.clone()).expect("utf8 stdout");
    let envelope: Value = serde_json::from_str(&stdout).expect("machine json envelope");

    assert_eq!(envelope["ok"], json!(false));
    assert_eq!(envelope["command"], json!("broker.context.select"));
    assert_eq!(envelope["error"]["code"], json!("invalid_input"));
    assert_eq!(
        envelope["hints"],
        json!(["Check command arguments and input values."])
    );
    assert!(assert.get_output().stderr.is_empty());
    assert!(
        envelope["error"]["message"]
            .as_str()
            .expect("error message")
            .contains("required arguments")
    );
}

#[test]
fn parse_failure_with_json_returns_machine_envelope_for_invalid_subcommand() {
    let assert = sc_command()
        .args(["broker", "bogus", "--json"])
        .assert()
        .failure()
        .code(10);

    let stdout = String::from_utf8(assert.get_output().stdout.clone()).expect("utf8 stdout");
    let envelope: Value = serde_json::from_str(&stdout).expect("machine json envelope");

    assert_eq!(stdout.lines().count(), 1);
    let message = envelope["error"]["message"]
        .as_str()
        .expect("error message");
    assert!(message.contains('\n'));
    assert!(message.contains("Usage:"));
    assert_eq!(envelope["ok"], json!(false));
    assert_eq!(envelope["command"], json!("broker"));
    assert_eq!(envelope["error"]["code"], json!("invalid_input"));
    assert_eq!(
        envelope["hints"],
        json!(["Check command arguments and input values."])
    );
    assert!(assert.get_output().stderr.is_empty());
    assert!(
        envelope["error"]["message"]
            .as_str()
            .expect("error message")
            .contains("unrecognized subcommand")
    );
}

#[test]
fn parse_failure_with_invalid_value_preserves_leaf_command_name() {
    let assert = sc_command()
        .args([
            "broker",
            "chart",
            "--isin",
            "US0378331005",
            "--timeframe",
            "nope",
            "--json",
        ])
        .assert()
        .failure()
        .code(10);

    let stdout = String::from_utf8(assert.get_output().stdout.clone()).expect("utf8 stdout");
    let envelope: Value = serde_json::from_str(&stdout).expect("machine json envelope");

    assert_eq!(envelope["ok"], json!(false));
    assert_eq!(envelope["command"], json!("broker.chart"));
    assert_eq!(envelope["error"]["code"], json!("invalid_input"));
    assert_eq!(
        envelope["hints"],
        json!(["Check command arguments and input values."])
    );
    assert!(assert.get_output().stderr.is_empty());
}

#[test]
fn unsupported_json_flag_on_login_stays_human_facing() {
    sc_command()
        .args(["login", "--json"])
        .assert()
        .failure()
        .code(2)
        .stdout("")
        .stderr(predicate::str::contains("unexpected argument '--json'"));
}

#[test]
fn portfolio_chart_parse_errors_keep_machine_command_attribution() {
    for args in [
        vec!["broker", "chart", "--json"],
        vec!["broker", "chart", "--timeframe", "nope", "--json"],
        vec![
            "broker",
            "chart",
            "--json",
            "--timeframe",
            "1y",
            "--isin",
            "US0378331005",
            "--portfolio-id",
            "port-1",
        ],
    ] {
        let output = sc_command().args(args).assert().failure().code(10);
        let envelope: Value =
            serde_json::from_slice(&output.get_output().stdout).expect("envelope");
        assert_eq!(envelope["command"], "broker.chart");
        assert_eq!(envelope["error"]["code"], "invalid_input");
        assert!(output.get_output().stderr.is_empty());
    }
}
