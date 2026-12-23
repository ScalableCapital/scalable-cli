use super::confirmation::*;
use super::*;
use crate::broker::http_test_support::*;
use crate::cli::BrokerSavingsPlansArgs;
use crate::payload_fingerprint::checksum_for_payload;
use mockito::{Matcher, Server};
use std::sync::{Mutex, mpsc};
use std::time::Duration;

fn broker_input(include_year_to_date: bool) -> BrokerInput {
    BrokerInput::new("acc-1", "port-1", include_year_to_date).expect("input")
}

#[test]
fn broker_savings_plans_variables_map_input() {
    let vars = broker_savings_plans_variables(&broker_input(false)).expect("vars");
    assert_eq!(vars["accountId"], "acc-1");
    assert_eq!(vars["portfolioId"], "port-1");
}

#[test]
fn project_broker_savings_plans_flattens_and_filters() {
    let input = broker_input(false);
    let response = json!({
        "account": {
            "brokerPortfolio": {
                "totalSavingsPlanAmount": "260",
                "inventory": {
                    "items": [
                        {
                            "isin": "B",
                            "name": "Beta",
                            "type": "ETF",
                            "inventory": {
                                "savingsPlan": null
                            }
                        },
                        {
                            "isin": "A",
                            "name": "Alpha",
                            "type": "STOCK",
                            "inventory": {
                                "savingsPlan": {
                                    "amount": "100",
                                    "frequency": "MONTHLY",
                                    "dayOfTheMonth": 5,
                                    "dynamizationRate": "0",
                                    "paymentMethod": "REFERENCE_ACCOUNT",
                                    "nextExecutionDate": {
                                        "date": "2026-04-05",
                                        "epochDay": 20549
                                    }
                                }
                            }
                        }
                    ]
                },
                "crypto": {
                    "coins": [
                        {"ticker": "ETH", "name": "Ethereum", "savingsPlanAmount": "0"},
                        {"ticker": "BTC", "name": "Bitcoin", "savingsPlanAmount": "160"}
                    ]
                }
            }
        }
    });

    let projected = project_broker_savings_plans_response(&input, &response).expect("project");
    assert_eq!(projected["total_savings_plan_amount"], "260");
    assert_eq!(projected["count"], 2);
    assert_eq!(projected["non_crypto_count"], 1);
    assert_eq!(projected["crypto_count"], 1);
    assert_eq!(projected["items"][0]["kind"], "security");
    assert_eq!(projected["items"][0]["isin"], "A");
    assert_eq!(projected["items"][1]["kind"], "crypto");
    assert_eq!(projected["items"][1]["ticker"], "BTC");
}

#[test]
fn amount_validation_preserves_numeric_and_string_representations() {
    let number: Value = serde_json::from_str("1.600e2").expect("numeric amount");
    let response = json!({"account":{"brokerPortfolio":{
        "inventory":{"items":[
            {"isin":"A", "inventory":{"savingsPlan":{"amount":number}}}
        ]},
        "crypto":{"coins":[
            {"ticker":"BTC", "savingsPlanAmount":" 1.600e2 "},
            {"ticker":"ETH", "savingsPlanAmount":number}
        ]}
    }}});
    let result = project_broker_savings_plans_response(&broker_input(false), &response)
        .expect("valid decimal representations");
    assert_eq!(result["count"], 3);
    assert_eq!(result["items"][0]["amount"], number);
    assert_eq!(result["items"][1]["amount"], " 1.600e2 ");
    assert_eq!(result["items"][2]["amount"], number);
}

const EMPTY_LIST: &str = r#"{"data":{"account":{"brokerPortfolio":{
    "totalSavingsPlanAmount":"0","inventory":{"items":[]},"crypto":{"coins":[]}
}}}}"#;
const WAIT: Duration = Duration::from_secs(10);

fn confirmation(id: &str) -> SavingsPlanConfirmation {
    let snapshot = json!({"costs": {"entry": null}});
    SavingsPlanConfirmation {
        confirmation_id: id.to_string(),
        snapshot_checksum: checksum_for_payload(&snapshot),
        created_at_epoch: 100,
        expires_at_epoch: 1000,
        env: crate::channel::current_env().as_str().to_string(),
        account_id: "person-1".to_string(),
        portfolio_id: "portfolio-1".to_string(),
        isin: "US0378331005".to_string(),
        snapshot,
    }
}

fn start(id: &str) -> StartedSavingsPlanSubmission {
    let pending = confirmation(id);
    let checksum = pending.snapshot_checksum.clone();
    store_pending(pending).expect("pending");
    start_submission(id, &checksum, 200).expect("start submission")
}

fn unknown(id: &str) -> StartedSavingsPlanSubmission {
    let started = start(id);
    finalize_unknown(&started, 201).expect("unknown");
    started
}

fn assert_next_preview(allowed: bool) {
    assert_eq!(assert_preview_allowed().is_ok(), allowed);
    let result = store_pending(confirmation("scsp1_next"));
    if allowed {
        result.expect("next preview persists");
    } else {
        assert!(
            result
                .unwrap_err()
                .to_string()
                .starts_with("SAVINGS_PLAN_SUBMISSION_UNKNOWN:")
        );
    }
}

// The response cannot return until the worker has changed the real store.
// A returned submission guard remains alive until after list completion.
fn list_during_transition<T: Send, F>(
    before: impl FnOnce() -> T,
    during: F,
    response: &str,
    check: impl FnOnce(Result<Value>),
) where
    F: FnOnce(T) -> Option<StartedSavingsPlanSubmission> + Send,
{
    let temp = tempfile::tempdir().expect("config dir");
    let mut server = Server::new();
    let _channel_guard = TestChannelGuard::for_server(&server);
    let _config_guard = EnvGuard::set("SC_CONFIG_DIR", temp.path().to_string_lossy().into_owned());
    let config = sample_config();
    ensure_runtime_dpop_key(&config);
    let mut manager = SessionManager::new(&config).expect("session manager");
    manager
        .save_active(&sample_stored_session(crate::channel::current_env()))
        .expect("session");
    let initial = before();
    let (request_tx, request_rx) = mpsc::channel();
    let (response_tx, response_rx) = mpsc::channel();
    let response_rx = Mutex::new(response_rx);
    let (finished_tx, finished_rx) = mpsc::channel();
    let response = response.to_owned();
    let mock = server
        .mock("POST", "/")
        .match_header("authorization", expected_authorization_header())
        .match_body(Matcher::PartialJson(json!({
            "operation_name": "BrokerSavingsPlans",
            "variables": {"accountId":"person-1", "portfolioId":"portfolio-1"}
        })))
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_chunked_body(move |writer| {
            request_tx.send(()).expect("request reached server");
            response_rx
                .lock()
                .unwrap()
                .recv_timeout(WAIT)
                .expect("state transition completed");
            writer.write_all(response.as_bytes())
        })
        .expect(1)
        .create();
    std::thread::scope(|scope| {
        let worker = scope.spawn(move || {
            request_rx
                .recv_timeout(WAIT)
                .expect("list request dispatched");
            let _active_submission = during(initial);
            response_tx.send(()).expect("release response");
            // Disconnection also releases guards if a check panics.
            let _ = finished_rx.recv_timeout(WAIT);
        });
        let payload = execute_broker_savings_plans(
            BrokerSavingsPlansArgs {
                command: None,
                portfolio_id: Some("portfolio-1".to_string()),
                json: true,
            },
            &config,
            &mut manager,
        );
        check(payload);
        finished_tx.send(()).expect("list completed");
        worker.join().expect("transition worker");
    });
    mock.assert();
}

#[test]
fn list_started_before_submission_does_not_clear_later_unknown() {
    list_during_transition(
        || store_pending(confirmation("scsp1_earlier")).expect("pending preview"),
        |()| {
            let pending = load_pending("scsp1_earlier", 200).expect("pending");
            let started =
                start_submission(&pending.confirmation_id, &pending.snapshot_checksum, 200)
                    .expect("start");
            finalize_unknown(&started, 201).expect("unknown");
            None
        },
        EMPTY_LIST,
        |result| {
            let payload = result.expect("list");
            assert_eq!(payload["result"]["count"], 0);
            assert!(payload["result"].get("submission_inspection").is_none());
            assert_next_preview(false);
        },
    );
}

#[test]
fn list_started_during_submission_cannot_clear_after_writer_exits() {
    for already_unknown in [false, true] {
        list_during_transition(
            || {
                if already_unknown {
                    unknown("scsp1_live")
                } else {
                    start("scsp1_live")
                }
            },
            |started| {
                finalize_unknown(&started, 201).expect("unknown");
                drop(started);
                None
            },
            EMPTY_LIST,
            |result| {
                let payload = result.expect("list");
                assert_eq!(
                    payload["result"]["submission_inspection"]["cleared_unknown_submission_gate"],
                    false
                );
                assert_next_preview(false);
            },
        );
    }
}

#[test]
fn older_list_cannot_clear_same_second_replacement() {
    list_during_transition(
        || drop(unknown("scsp1_first")),
        |()| {
            begin_matching_inspection(
                crate::channel::current_env().as_str(),
                "person-1",
                "portfolio-1",
            )
            .expect("fresh inspection")
            .expect("candidate")
            .complete()
            .expect("clear old gate");
            drop(unknown("scsp1_replacement"));
            None
        },
        EMPTY_LIST,
        |result| {
            let payload = result.expect("list");
            let inspection = &payload["result"]["submission_inspection"];
            assert_eq!(inspection["timestamp_epoch"], 201);
            assert_eq!(inspection["cleared_unknown_submission_gate"], false);
            assert_next_preview(false);
        },
    );
}

#[test]
fn active_writer_at_list_completion_keeps_gate() {
    list_during_transition(
        || drop(unknown("scsp1_first")),
        |()| {
            begin_matching_inspection(
                crate::channel::current_env().as_str(),
                "person-1",
                "portfolio-1",
            )
            .expect("fresh inspection")
            .expect("candidate")
            .complete()
            .expect("clear old gate");
            Some(unknown("scsp1_contending"))
        },
        EMPTY_LIST,
        |result| {
            let payload = result.expect("list");
            assert_eq!(
                payload["result"]["submission_inspection"]["cleared_unknown_submission_gate"],
                false
            );
            assert_next_preview(false);
        },
    );
}

#[test]
fn fresh_empty_list_clears_unchanged_unknown_or_abandoned_started() {
    for abandoned_started in [false, true] {
        list_during_transition(
            || {
                if abandoned_started {
                    drop(start("scsp1_abandoned"));
                } else {
                    drop(unknown("scsp1_unknown"));
                }
                clear_on_logout().expect("logout preserves unresolved gate");
            },
            |()| None,
            EMPTY_LIST,
            |result| {
                let payload = result.expect("list");
                assert_eq!(payload["result"]["count"], 0);
                assert_eq!(
                    payload["result"]["submission_inspection"]["cleared_unknown_submission_gate"],
                    true
                );
                assert_next_preview(true);
            },
        );
    }
}

#[test]
fn failed_request_or_invalid_list_does_not_clear_gate() {
    for response in [
        r#"{"errors":[{"message":"server failed","extensions":{"code":"INTERNAL_SERVER_ERROR"}}]}"#,
        "not-json",
        r#"{"data":{"account":{"brokerPortfolio":{"inventory":{"items":null}}}}}"#,
        r#"{"data":{"account":{"brokerPortfolio":{"inventory":{"items":[null]}}}}}"#,
        r#"{"data":{"account":{"brokerPortfolio":{"inventory":{"items":[{}]}}}}}"#,
        r#"{"data":{"account":{"brokerPortfolio":{"inventory":{"items":[{"isin":"A","inventory":{"savingsPlan":"broken"}}]}}}}}"#,
        r#"{"data":{"account":{"brokerPortfolio":{"inventory":{"items":[]},"crypto":{"coins":{}}}}}}"#,
        r#"{"data":{"account":{"brokerPortfolio":{"inventory":{"items":[]},"crypto":{"coins":[null]}}}}}"#,
    ] {
        list_during_transition(
            || drop(unknown("scsp1_failed_read")),
            |()| None,
            response,
            |result| {
                assert!(result.is_err());
                assert_next_preview(false);
            },
        );
    }
}

#[test]
fn invalid_crypto_amounts_preserve_recovery() {
    assert_invalid_amounts_preserve_recovery(true);
}

#[test]
fn invalid_security_plan_amounts_preserve_recovery() {
    assert_invalid_amounts_preserve_recovery(false);
}

fn assert_invalid_amounts_preserve_recovery(crypto: bool) {
    for amount in [
        Some(json!("broken")),
        Some(json!("NaN")),
        Some(json!("Infinity")),
        Some(json!("")),
        Some(json!("-1")),
        Some(json!(-1)),
        Some(Value::Null),
        Some(json!(true)),
        None,
    ] {
        let mut response: Value = serde_json::from_str(EMPTY_LIST).expect("response");
        let portfolio = &mut response["data"]["account"]["brokerPortfolio"];
        let (mut item, amount_field) = if crypto {
            (json!({"ticker":"BTC"}), "savingsPlanAmount")
        } else {
            (json!({}), "amount")
        };
        if let Some(amount) = amount {
            item[amount_field] = amount;
        }
        if crypto {
            portfolio["crypto"]["coins"] = json!([item]);
        } else {
            portfolio["inventory"]["items"] =
                json!([{"isin":"A", "inventory":{"savingsPlan":item}}]);
        }
        let response = response.to_string();
        for abandoned_started in [false, true] {
            list_during_transition(
                || {
                    if abandoned_started {
                        drop(start("scsp1_invalid_amount"));
                    } else {
                        drop(unknown("scsp1_invalid_amount"));
                    }
                },
                |()| None,
                &response,
                |result| {
                    assert!(result.is_err(), "malformed list succeeded: {response}");
                    assert_next_preview(false);
                },
            );
        }
    }
}

#[test]
fn valid_zero_amounts_and_nullable_plans_allow_recovery() {
    list_during_transition(
        || drop(unknown("scsp1_valid_zero")),
        |()| None,
        r#"{"data":{"account":{"brokerPortfolio":{
            "inventory":{"items":[
                {"isin":"A","inventory":null},
                {"isin":"B","inventory":{"savingsPlan":null}}
            ]},
            "crypto":{"coins":[
                {"ticker":"BTC","savingsPlanAmount":"0e3"},
                {"ticker":"ETH","savingsPlanAmount":0}
            ]}
        }}}}"#,
        |result| {
            let payload = result.expect("valid empty inspection");
            assert_eq!(payload["result"]["count"], 0);
            assert_eq!(
                payload["result"]["submission_inspection"]["cleared_unknown_submission_gate"],
                true
            );
            assert_next_preview(true);
        },
    );
}

#[test]
fn nullable_inventory_and_savings_plan_remain_valid_list_items() {
    let response = json!({"account":{"brokerPortfolio":{
        "inventory":{"items":[
            {"isin":"A", "inventory":null},
            {"isin":"B", "inventory":{"savingsPlan":null}}
        ]},
        "crypto":null
    }}});
    let result = project_broker_savings_plans_response(&broker_input(false), &response)
        .expect("valid nullable fields");
    assert_eq!(result["count"], 0);
}

#[test]
fn denied_portfolio_list_keeps_recovery_gate_without_backend_requests() {
    let temp = tempfile::tempdir().expect("config dir");
    let mut server = Server::new();
    let _channel_guard = TestChannelGuard::for_server(&server);
    let _config_guard = EnvGuard::set("SC_CONFIG_DIR", temp.path().to_string_lossy().into_owned());
    let mut config = sample_config();
    config.access_controls = Some(crate::config::AccessControlsConfig {
        allowed_broker_portfolio_ids: Some(vec!["permitted-portfolio".to_string()]),
    });
    ensure_runtime_dpop_key(&config);
    let mut manager = SessionManager::new(&config).expect("session manager");
    manager
        .save_active(&sample_stored_session(crate::channel::current_env()))
        .expect("session");
    drop(unknown("scsp1_denied"));
    let no_requests = server.mock("POST", "/").expect(0).create();

    let error = execute_broker_savings_plans(
        BrokerSavingsPlansArgs {
            command: None,
            portfolio_id: Some("portfolio-1".to_string()),
            json: true,
        },
        &config,
        &mut manager,
    )
    .expect_err("local policy denies the list");

    assert_eq!(
        crate::machine::classify_error(&error).code,
        "broker_portfolio_not_allowed"
    );
    assert_next_preview(false);
    no_requests.assert();
}
