// Parsed-command coverage uses the legacy preparation fixtures until that
// workflow migrates. Placement and persistence tests stay with their owner.
use crate::broker::trade::confirmation::FAIL_WRITE;
use std::collections::BTreeMap as Map;
use std::sync::{Arc, Mutex};

type Placements = Arc<Mutex<Vec<(String, Vec<u8>)>>>;

struct Flow {
    tmp: tempfile::TempDir,
    server: mockito::ServerGuard,
    // Fields drop in declaration order: restore the environment before unlock.
    _config: EnvGuard,
    _channel: TestChannelGuard,
    config: AppConfig,
    manager: SessionManager,
    _mocks: Vec<mockito::Mock>,
    quote: Arc<Mutex<f64>>,
    response: Arc<Mutex<String>>,
    placements: Placements,
    orders: Arc<Mutex<Map<String, String>>>,
}

impl Flow {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let mut server = Server::new();
        let channel = TestChannelGuard::for_server(&server);
        let config_guard = EnvGuard::set("SC_CONFIG_DIR", tmp.path().to_string_lossy().into());
        let config = sample_config();
        ensure_runtime_dpop_key(&config);
        let mut manager = SessionManager::new(&config).unwrap();
        manager
            .save_active(&sample_stored_session(crate::channel::current_env()))
            .unwrap();
        let mut mocks = Vec::new();
        for (op, response) in [
            ("ResolveBrokerIds", json!({"data":{"account":{"id":"person-1","brokerPortfolios":[{"id":"portfolio-1", "configuration":"SINGLE"}]}}}).to_string()),
            ("getTradingTradability", trade_preparation_tradability_response("MUNC")),
            ("getSingleTradeExAnteCost", trade_preparation_ex_ante_response()),
        ] {
            mocks.push(server.mock("POST", "/")
                .match_body(Matcher::PartialJson(json!({"operation_name":op})))
                .match_header("x-sc-idempotency-id", Matcher::Missing)
                .with_header("content-type", "application/json").with_body(response)
                .expect_at_least(0).create());
        }
        let quote = Arc::new(Mutex::new(100.0));
        let tick = quote.clone();
        mocks.push(
            server
                .mock("POST", "/")
                .match_body(Matcher::PartialJson(
                    json!({"operation_name":"getSecurityTick"}),
                ))
                .with_header("content-type", "application/json")
                .with_body_from_request(move |_| {
                    trade_preparation_tick_response(*tick.lock().unwrap()).into_bytes()
                })
                .expect_at_least(0)
                .create(),
        );
        let placements: Placements = Arc::default();
        let orders: Arc<Mutex<Map<String, String>>> = Arc::default();
        let response = Arc::new(Mutex::new(String::new()));
        let captured = placements.clone();
        let created = orders.clone();
        let response_override = response.clone();
        mocks.push(server.mock("POST", "/")
            .match_body(Matcher::PartialJson(json!({"operation_name":"placeOrder"})))
            .with_header("content-type", "application/json")
            .with_body_from_request(move |request| {
                let key = request.header("x-sc-idempotency-id")[0].to_str().unwrap().to_owned();
                captured.lock().unwrap().push((key.clone(), request.body().unwrap().clone()));
                let mut orders = created.lock().unwrap();
                let next_id = format!("order-{}", orders.len() + 1);
                let id = orders.entry(key).or_insert(next_id).clone();
                let response = response_override.lock().unwrap();
                if !response.is_empty() { return response.as_bytes().to_vec(); }
                json!({"data":{"placeOrder":{"brokerPortfolio":{"id":"portfolio-1"},"orderData":{"orderId":id,"isMarketable":true}}}}).to_string().into_bytes()
            }).expect_at_least(0).create());
        Self {
            tmp,
            server,
            _channel: channel,
            _config: config_guard,
            config,
            manager,
            _mocks: mocks,
            quote,
            response,
            placements,
            orders,
        }
    }

    fn preview(&mut self, side: &str) -> Value {
        execute_test_trade_command(
            &Self::preview_command(side),
            &self.config,
            &mut self.manager,
        )
        .unwrap()
    }

    fn preview_command(side: &str) -> String {
        format!("sc broker trade {side} --isin DE0007100000 --shares 2 --venue gettex --json")
    }

    fn preview_with_prior_attempt(&mut self, side: &str, unresolved: bool) -> Value {
        let preview = self.preview(side);
        if unresolved {
            *self.response.lock().unwrap() = "{".into();
            let first = self.restart(Self::command(&preview), "");
            assert_eq!(first["code"], "order_submission_failed", "{first}");
            assert_eq!(self.count(), 1);
        }
        preview
    }

    fn unauthorized_placement(&mut self, replacement: Option<StoredSession>) -> mockito::Mock {
        let config = self.config.clone();
        let placements = self.placements.clone();
        self.server.mock("POST", "/")
            .match_body(Matcher::PartialJson(json!({"operation_name":"placeOrder"})))
            .with_status(401)
            .with_body_from_request(move |request| {
                placements.lock().unwrap().push((
                    request.header("x-sc-idempotency-id")[0].to_str().unwrap().into(),
                    request.body().unwrap().clone(),
                ));
                if let Some(session) = &replacement {
                    SessionManager::new(&config).unwrap().save_active(session).unwrap();
                }
                Vec::new()
            }).expect(1).create()
    }

    fn command(preview: &Value) -> &str {
        preview["confirmation"]["phase_2_command_template_json"]
            .as_str()
            .unwrap()
    }

    fn stored(&self, preview: &Value) -> TradeConfirmation {
        load_confirmation(preview["confirmation"]["id"].as_str().unwrap())
            .unwrap()
            .unwrap()
    }

    fn restart(&self, command: &str, fault: &str) -> Value {
        let result_path = self.tmp.path().join("worker-result.json");
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "trade_execution::tests::submission_flow::restart_worker",
                "--ignored",
                "--nocapture",
            ])
            .env("SC_CONFIG_DIR", self.tmp.path())
            .env("SC_TEST_TRADE_URL", self.server.url())
            .env(
                "SC_TEST_TRADE_CONFIG",
                serde_json::to_string(&self.config).unwrap(),
            )
            .env("SC_TEST_TRADE_COMMAND", command)
            .env("SC_TEST_TRADE_FAULT", fault)
            .env("SC_TEST_TRADE_AUTHORIZATION_TIME",
                crate::broker::trade::submission::AUTHORIZATION_TIME.with(|clock|
                    clock.get().map(|now| now.to_string()).unwrap_or_default()))
            .env("SC_TEST_TRADE_RESULT", &result_path)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let mut result: Value = serde_json::from_slice(&std::fs::read(result_path).unwrap()).unwrap();
        result["stderr"] = json!(String::from_utf8(output.stderr).unwrap());
        result["wire"] = String::from_utf8(output.stdout)
            .unwrap()
            .lines()
            .find_map(|line| {
                serde_json::from_str::<Value>(line)
                    .ok()
                    .filter(|value| value.get("command").is_some())
            })
            .expect("production JSON envelope on worker stdout");
        result
    }

    fn count(&self) -> usize {
        self.placements.lock().unwrap().len()
    }

    fn restart_at_authorization_time(&self, command: &str, now: i64) -> Value {
        crate::broker::trade::submission::AUTHORIZATION_TIME.with(|clock| {
            let previous = clock.replace(Some(now));
            let result = self.restart(command, "");
            clock.set(previous);
            result
        })
    }
}

#[test]
#[ignore = "subprocess worker for confirmation submission recovery tests"]
fn restart_worker() {
    use clap::Parser;
    let _channel = crate::channel::TestEnvConfigOverrideGuard::set(crate::config::EnvConfig {
        graphql_url: std::env::var("SC_TEST_TRADE_URL").unwrap(),
        auth: crate::config::AuthConfig {
            issuer: std::env::var("SC_TEST_TRADE_URL").unwrap(),
            audience: "https://audience.test".into(),
            client_id: "client-id".into(),
        },
    });
    let spec = std::env::var("SC_TEST_TRADE_FAULT").unwrap();
    let fault = (!spec.is_empty()).then(|| &*Box::leak(spec.into_boxed_str()));
    FAIL_WRITE.with(|slot| slot.set(fault));
    crate::broker::trade::submission::AUTHORIZATION_TIME.with(|clock|
        clock.set(std::env::var("SC_TEST_TRADE_AUTHORIZATION_TIME").unwrap().parse().ok()));
    let config: AppConfig =
        serde_json::from_str(&std::env::var("SC_TEST_TRADE_CONFIG").unwrap()).unwrap();
    let mut manager = SessionManager::new(&config).unwrap();
    let command = std::env::var("SC_TEST_TRADE_COMMAND").unwrap();
    let cli = crate::cli::Cli::try_parse_from(command.split_whitespace()).unwrap();
    let context = crate::execution_context::ExecutionContext::from_command(&cli.command);
    assert!(context.requests_machine_output());
    let result = match execute_test_trade_command(&command, &config, &mut manager) {
        Ok(value) => {
            let lines =
                if value.pointer("/result/intent/side").and_then(Value::as_str) == Some("sell") {
                    render_trade_sell_text(&value)
                } else {
                    render_trade_buy_text(&value)
                };
            println!();
            crate::machine::print_success(context.command_name, value.clone());
            json!({"ok": value, "human": lines})
        }
        Err(err) => {
            println!();
            let exit = crate::machine::print_error(context.command_name, &err);
            let classified = crate::machine::classify_error(&err);
            let mut result = json!({"error": format!("{err:#}"), "code": classified.code, "exit": exit, "hints": classified.hints});
            result["human_error"] = json!(crate::machine::human_error_message(&err));
            result["human_exit"] = json!(crate::machine::print_human_error(&crate::broker_human_error(err)));
            result
        }
    };
    std::fs::write(
        std::env::var("SC_TEST_TRADE_RESULT").unwrap(),
        result.to_string(),
    )
    .unwrap();
}

#[test]
fn expiry_is_rechecked_at_final_dispatch_authorization() {
    for side in ["buy", "sell"] {
        for unresolved in [false, true] {
            for offset in [-1, 0, 1] {
                let mut flow = Flow::new();
                let preview = flow.preview_with_prior_attempt(side, unresolved);
                flow.response.lock().unwrap().clear();
                let confirmation = flow.stored(&preview);
                let path = flow.tmp.path().join("trade_confirmation_v2.json");
                let before = std::fs::read(&path).unwrap();
                // The real entry clock is valid. Only final authorization advances,
                // modelling time spent in preparation and the last session load.
                assert!(current_epoch_seconds() < confirmation.expires_at_epoch);
                let prepared = flow.server.mock("POST", "/")
                    .match_body(Matcher::PartialJson(json!({"operation_name":"getSingleTradeExAnteCost"})))
                    .with_header("content-type", "application/json")
                    .with_body(trade_preparation_ex_ante_response()).expect(1).create();
                let result = flow.restart_at_authorization_time(
                    Flow::command(&preview), confirmation.expires_at_epoch + offset);
                prepared.assert();
                if offset > 0 {
                    let code = if unresolved { "trade_reconciliation_required" } else { "confirmation_expired" };
                    assert_eq!(result["wire"]["error"]["code"], code, "{result}");
                    assert_eq!(result["exit"], if unresolved { 30 } else { 10 }, "{result}");
                    assert_eq!(result["human_exit"], if unresolved { 30 } else { 1 }, "{result}");
                    if unresolved { assert_scoped_recovery(&result, &confirmation); }
                    assert_eq!(std::fs::read(path).unwrap(), before);
                    assert_eq!(flow.count(), usize::from(unresolved));
                } else {
                    let submission = &result["ok"]["result"]["order_submission"];
                    assert_eq!(submission["submitted"], true, "{result}");
                    assert_eq!(submission["idempotency_key"], confirmation.submission.idempotency_key);
                    assert_eq!(submission["idempotency_reused"], unresolved);
                    assert_eq!(flow.count(), 1 + usize::from(unresolved));
                }
            }
        }
    }
}

#[test]
fn final_session_checks_precede_expiry_authorization() {
    for side in ["buy", "sell"] {
        for unresolved in [false, true] {
            let mut flow = Flow::new();
            let preview = flow.preview_with_prior_attempt(side, unresolved);
            let confirmation = flow.stored(&preview);
            let path = flow.tmp.path().join("trade_confirmation_v2.json");
            let before = std::fs::read(&path).unwrap();
            let config = flow.config.clone();
            let prepared = flow.server.mock("POST", "/")
                .match_body(Matcher::PartialJson(json!({"operation_name":"getSingleTradeExAnteCost"})))
                .with_header("content-type", "application/json")
                .with_body_from_request(move |_| {
                    SessionManager::new(&config).unwrap().delete_active().unwrap();
                    trade_preparation_ex_ante_response().into_bytes()
                }).expect(1).create();
            let result = flow.restart_at_authorization_time(
                Flow::command(&preview), confirmation.expires_at_epoch + 1);
            prepared.assert();
            assert_eq!(result["wire"]["error"]["code"], "no_session", "{result}");
            if unresolved { assert_failed_retry(&result, &confirmation); }
            assert_eq!(std::fs::read(path).unwrap(), before);
            assert_eq!(flow.count(), usize::from(unresolved));
        }
    }
}

#[test]
fn same_confirmation_retains_identity_and_body_after_quote_refresh_and_restart() {
    for side in ["buy", "sell"] {
        for changed_quote in [false, true] {
            let mut flow = Flow::new();
            let preview = flow.preview(side);
            let key = flow.stored(&preview).submission.idempotency_key;
            *flow.response.lock().unwrap() = "{".into();
            let first = flow.restart(Flow::command(&preview), "");
            assert_eq!(first["code"], "order_submission_failed", "{first}");
            assert_eq!(flow.count(), 1);
            assert!(matches!(
                flow.stored(&preview).submission.state,
                SubmissionState::Retryable {}
            ));
            if changed_quote {
                *flow.quote.lock().unwrap() = 101.0;
            }
            flow.response.lock().unwrap().clear();
            let second = flow.restart(Flow::command(&preview), "");
            assert_eq!(
                second["ok"]["result"]["order_submission"]["order_id"], "order-1",
                "{second}"
            );
            assert_eq!(
                second["ok"]["result"]["order_submission"]["idempotency_reused"],
                true
            );
            let placements = flow.placements.lock().unwrap();
            assert_eq!(placements.len(), 2);
            assert_eq!(placements[0].0, key);
            assert_eq!(
                placements[0], placements[1],
                "same confirmation must preserve key and exact wire instructions"
            );
            assert_eq!(flow.orders.lock().unwrap().len(), 1);
        }
    }
}

#[test]
fn separately_confirmed_identical_orders_each_place_with_their_own_identity() {
    for side in ["buy", "sell"] {
        let mut flow = Flow::new();
        let first = flow.preview(side);
        let result = flow.restart(Flow::command(&first), "");
        assert_eq!(
            result["ok"]["result"]["order_submission"]["order_id"], "order-1",
            "{result}"
        );
        let second = flow.preview(side);
        assert_ne!(first["confirmation"]["id"], second["confirmation"]["id"]);
        let result = flow.restart(Flow::command(&second), "");
        assert_eq!(
            result["ok"]["result"]["order_submission"]["order_id"], "order-2",
            "{result}"
        );
        let placements = flow.placements.lock().unwrap();
        assert_eq!(placements.len(), 2);
        assert_ne!(placements[0].0, placements[1].0);
        assert_eq!(placements[0].1, placements[1].1);
        assert_eq!(flow.orders.lock().unwrap().len(), 2);
    }
}

#[test]
fn atomic_failure_matrix_matches_guidance_and_restart_placement_counts() {
    for side in ["buy", "sell"] {
        for point in ["before", "permissions", "parent_sync"] {
            let replaced = point != "before";
            for transition in ["ready", "in_flight", "retryable", "submitted", "consumed"] {
                let mut flow = Flow::new();
                let fault = format!("{transition}:{point}");
                if transition == "ready" {
                    let result = flow.restart(&Flow::preview_command(side), &fault);
                    assert!(result.get("error").is_some(), "{fault}: {result}");
                    assert_eq!(flow.count(), 0);
                    assert_eq!(flow.tmp.path().join("trade_confirmation_v2.json").exists(), replaced);
                    // Even a replaced preview has never dispatched and is replaceable.
                    let preview = flow.preview(side);
                    let result = flow.restart(Flow::command(&preview), "");
                    assert_eq!(result["ok"]["result"]["order_submission"]["order_id"], "order-1", "{result}");
                    assert_eq!(flow.count(), 1);
                    continue;
                }
                let preview = flow.preview(side);
                let key = flow.stored(&preview).submission.idempotency_key;
                if transition == "retryable" {
                    *flow.response.lock().unwrap() = "{".into();
                }
                let first = flow.restart(Flow::command(&preview), &fault);
                assert_eq!(flow.count(), usize::from(transition != "in_flight"), "{fault}: {first}");
                assert_eq!(flow.stored(&preview).submission.idempotency_key, key);
                if transition == "in_flight" {
                    assert_eq!(first["code"], "order_submission_failed", "{first}");
                    let hints = first["wire"]["hints"].to_string();
                    assert!(hints.contains("No placement request was sent in this call"), "{first}");
                    assert!(hints.contains(if replaced { "durability could not be confirmed" } else { "previous local state was retained" }), "{first}");
                    if replaced { assert!(hints.contains("blocked pending reconciliation"), "{first}"); }
                    for text in [first["human_error"].as_str().unwrap(), &hints] {
                        assert!(text.contains("injected atomic write failure at"), "{text}");
                    }
                    let stored = flow.stored(&preview);
                    for value in [&stored.confirmation_id, &stored.env, &stored.portfolio_id, &stored.side, &stored.fields.isin] {
                        assert!(first["human_error"].as_str().unwrap().contains(value), "{first}");
                        assert!(hints.contains(value), "{first}");
                    }
                }
                let expected_restart = match transition {
                    "in_flight" if !replaced => "success",
                    "in_flight" => "trade_reconciliation_required",
                    "retryable" => {
                        let message = first["error"].as_str().unwrap();
                        assert_eq!(first["code"], "order_submission_failed", "{first}");
                        assert_eq!(first["wire"]["error"]["code"], "order_submission_failed");
                        assert_eq!(first["exit"], 30);
                        assert_eq!(first["human_exit"], 1);
                        let hints = first["wire"]["hints"].to_string();
                        for text in [first["human_error"].as_str().unwrap(), &hints] {
                            assert!(text.contains("saving retryable state"), "{text}");
                            assert!(text.contains("injected atomic write failure at"), "{text}");
                        }
                        if replaced {
                            assert!(hints.contains("durability could not be confirmed"), "{first}");
                            assert!(message.contains("durability could not be confirmed"), "{message}");
                            assert!(!message.contains("further placement is blocked"), "{message}");
                            assert!(matches!(flow.stored(&preview).submission.state, SubmissionState::Retryable {}));
                            flow.response.lock().unwrap().clear();
                            "success"
                        } else {
                            assert!(hints.contains("further placement is blocked"), "{first}");
                            assert!(message.contains("further placement is blocked"), "{message}");
                            assert!(!message.contains("intentionally retry the exact"), "{message}");
                            "trade_reconciliation_required"
                        }
                    }
                    "submitted" | "consumed" => {
                        let submission = &first["ok"]["result"]["order_submission"];
                        assert_eq!(submission["submitted"], true, "{fault}: {first}");
                        assert_eq!(submission["order_id"], "order-1");
                        assert!(submission["persistence_warning"].as_str().unwrap().contains("Do not submit again"));
                        let warning = submission["persistence_warning"].as_str().unwrap();
                        assert!(warning.contains(if transition == "submitted" { "saving submitted result" } else { "saving confirmation consumption" }), "{warning}");
                        assert!(warning.contains("injected atomic write failure at"), "{warning}");
                        assert_eq!(first["wire"]["ok"], true);
                        assert_eq!(
                            first["wire"]["data"]["result"]["order_submission"]["persistence_warning"],
                            submission["persistence_warning"]
                        );
                        assert!(first["human"].as_array().unwrap().iter().any(|line| line.as_str().unwrap().starts_with("warning: ")));
                        assert_eq!(first["ok"]["confirmation"]["consumed"], false);
                        if transition == "submitted" && !replaced {
                            "trade_reconciliation_required"
                        } else {
                            "confirmation_already_used"
                        }
                    }
                    _ => unreachable!(),
                };
                let retry = flow.restart(Flow::command(&preview), "");
                if expected_restart == "success" {
                    assert_eq!(retry["ok"]["result"]["order_submission"]["order_id"], "order-1", "{fault}: {retry}");
                    let placements = flow.placements.lock().unwrap();
                    assert_eq!(placements.len(), if transition == "retryable" { 2 } else { 1 });
                    assert!(placements.iter().all(|p| p.0 == key));
                    if transition == "retryable" {
                        assert_eq!(placements[0], placements[1], "retry retains exact wire instructions");
                    }
                    assert_eq!(flow.orders.lock().unwrap().len(), 1);
                } else {
                    assert_eq!(retry["code"], expected_restart, "{fault}: {retry}");
                    assert_eq!(flow.count(), usize::from(transition != "in_flight"));
                    if expected_restart == "confirmation_already_used" {
                        for message in [&retry["human_error"], &retry["wire"]["error"]["message"]] {
                            assert!(message.as_str().unwrap().contains("order-1"), "{fault}: {retry}");
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn retry_marker_failure_never_dispatches_and_preserves_the_original_identity() {
    for side in ["buy", "sell"] {
        for point in ["before", "permissions", "parent_sync"] {
            let mut flow = Flow::new();
            let preview = flow.preview(side);
            let key = flow.stored(&preview).submission.idempotency_key;
            *flow.response.lock().unwrap() = "{".into();
            assert_eq!(flow.restart(Flow::command(&preview), "")["code"], "order_submission_failed");
            flow.response.lock().unwrap().clear();
            let path = flow.tmp.path().join("trade_confirmation_v2.json");
            let before = std::fs::read(&path).unwrap();
            let result = flow.restart(Flow::command(&preview), &format!("in_flight:{point}"));
            assert!(result.get("error").is_some(), "{result}");
            assert_eq!(result["code"], "order_submission_failed", "{result}");
            assert_eq!(result["exit"], 30);
            assert_eq!(result["human_exit"], 1);
            assert_eq!(flow.count(), 1, "a failed dispatch marker sends no placement");
            assert_eq!(flow.stored(&preview).submission.idempotency_key, key);
            if point == "before" {
                assert_failed_retry(&result, &flow.stored(&preview));
                for text in [
                    result["stderr"].to_string(), result["wire"]["hints"].to_string(),
                    result["wire"]["error"]["message"].to_string(),
                ] {
                    assert!(text.contains("Do not retry or create a new preview if an order exists or the outcome is unclear"), "{result}");
                }
                assert_eq!(std::fs::read(&path).unwrap(), before);
            }
            let retry = flow.restart(Flow::command(&preview), "");
            if point == "before" {
                assert_eq!(retry["ok"]["result"]["order_submission"]["order_id"], "order-1", "{retry}");
                let placements = flow.placements.lock().unwrap();
                assert_eq!(placements.len(), 2);
                assert_eq!(placements[0], placements[1]);
            } else {
                assert_eq!(retry["code"], "trade_reconciliation_required", "{retry}");
                assert_eq!(flow.count(), 1);
            }
        }
    }
}

#[test]
fn explicit_portfolio_binding_survives_retry_and_default_portfolio_change() {
    for side in ["buy", "sell"] {
        let mut flow = Flow::new();
        let command = format!("{} --portfolio-id portfolio-1", Flow::preview_command(side));
        let preview =
            execute_test_trade_command(&command, &flow.config, &mut flow.manager).unwrap();
        let stored = flow.stored(&preview);
        assert_eq!(
            stored.phase1_input.portfolio_id.as_deref(),
            Some("portfolio-1")
        );
        let key = stored.submission.idempotency_key;
        *flow.response.lock().unwrap() = "{".into();
        let first = flow.restart(Flow::command(&preview), "");
        assert_eq!(first["code"], "order_submission_failed", "{first}");
        assert_eq!(flow.count(), 1);
        crate::broker_context::save_context(crate::broker_context::BrokerContext {
            account_id: "person-1".into(),
            portfolio_id: Some("portfolio-2".into()),
        })
        .unwrap();
        let context = std::fs::read(flow.tmp.path().join("broker_context.json")).unwrap();
        for changed in [
            Flow::command(&preview).replace(" --portfolio-id portfolio-1", ""),
            Flow::command(&preview)
                .replace("--portfolio-id portfolio-1", "--portfolio-id portfolio-2"),
        ] {
            let result = flow.restart(&changed, "");
            assert_eq!(result["code"], "confirmation_fields_mismatch", "{result}");
            assert_eq!(flow.count(), 1);
        }
        flow.response.lock().unwrap().clear();
        let retry = flow.restart(Flow::command(&preview), "");
        assert_eq!(retry["ok"]["portfolio_id"], "portfolio-1", "{retry}");
        assert_eq!(flow.count(), 2);
        let sent = flow.placements.lock().unwrap();
        assert_eq!(sent[0].0, key);
        assert_eq!(sent[0], sent[1]);
        assert_eq!(
            std::fs::read(flow.tmp.path().join("broker_context.json")).unwrap(),
            context
        );
    }
}

#[test]
fn upgrade_requires_fresh_confirmation_and_leaves_old_evidence_untouched() {
    for side in ["buy", "sell"] {
        for expired in [false, true] {
            let mut flow = Flow::new();
            let preview = flow.preview(side);
            let path = flow.tmp.path().join("trade_confirmation.json");
            let mut legacy = json!({"pending": flow.stored(&preview)});
            legacy["pending"].as_object_mut().unwrap().remove("submission");
            if expired {
                legacy["pending"]["expires_at_epoch"] = json!(1);
            }
            // Model the pre-upgrade directory, with no confirmation in the new store.
            let active = flow.tmp.path().join("trade_confirmation_v2.json");
            std::fs::remove_file(&active).unwrap();
            std::fs::write(&path, legacy.to_string()).unwrap();
            let before = std::fs::read(&path).unwrap();
            let attempts = flow.tmp.path().join("trade_attempt.json");
            let evidence = r#"{"prod":{"status":"failed"},"dev":{"status":"submit_in_flight"}}"#;
            std::fs::write(&attempts, evidence).unwrap();
            let retired = flow.restart(Flow::command(&preview), "");
            assert_eq!(retired["code"], "confirmation_not_found", "{retired}");
            assert_eq!(flow.count(), 0);
            let fresh = flow.restart(&Flow::preview_command(side), "")["ok"].clone();
            assert_ne!(fresh["confirmation"]["id"], preview["confirmation"]["id"]);
            assert_eq!(flow.count(), 0);
            let result = flow.restart(Flow::command(&fresh), "");
            assert_eq!(
                result["ok"]["result"]["order_submission"]["order_id"], "order-1",
                "{result}"
            );
            assert_eq!(flow.count(), 1);
            let repeat = flow.restart(Flow::command(&fresh), "");
            assert_eq!(repeat["code"], "confirmation_already_used", "{repeat}");
            assert_eq!(flow.count(), 1);
            crate::broker::trade::state::clear_on_logout().unwrap();
            assert!(!active.exists());
            assert_eq!(std::fs::read(path).unwrap(), before);
            assert_eq!(std::fs::read_to_string(attempts).unwrap(), evidence);
        }
    }
}

#[test]
fn expired_ready_preview_can_be_replaced_and_cleared() {
    for side in ["buy", "sell"] {
        let mut flow = Flow::new();
        let preview = flow.preview(side);
        let path = flow.tmp.path().join("trade_confirmation_v2.json");
        let mut record: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        let expired_at = current_epoch_seconds() - 1;
        record["pending"]["created_at_epoch"] = json!(expired_at - CONFIRMATION_TTL_SECONDS);
        record["pending"]["expires_at_epoch"] = json!(expired_at);
        std::fs::write(&path, record.to_string()).unwrap();
        let fresh = flow.preview(side);
        assert_ne!(fresh["confirmation"]["id"], preview["confirmation"]["id"]);
        assert_eq!(flow.count(), 0);
        std::fs::write(&path, record.to_string()).unwrap();
        crate::broker::trade::state::clear_on_logout().unwrap();
        assert!(!path.exists());
        assert_eq!(flow.count(), 0);
    }
}

#[test]
fn unresolved_identity_survives_preview_replacement_expiry_and_logout() {
    for side in ["buy", "sell"] {
        for recorded_failure in [false, true] {
            let mut flow = Flow::new();
            let preview = flow.preview(side);
            if recorded_failure {
                *flow.response.lock().unwrap() = "{".into();
                flow.restart(Flow::command(&preview), "");
            } else {
                // Crash after the durable marker but before dispatch.
                crate::broker::trade::confirmation::record_submission_state(
                    &TradeStateLock::acquire().unwrap(),
                    preview["confirmation"]["id"].as_str().unwrap(),
                    SubmissionState::InFlight {},
                )
                .unwrap();
            }
            let path = flow.tmp.path().join("trade_confirmation_v2.json");
            let mut store: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
            let expired_at = current_epoch_seconds() - 1;
            store["pending"]["created_at_epoch"] = json!(expired_at - CONFIRMATION_TTL_SECONDS);
            store["pending"]["expires_at_epoch"] = json!(expired_at);
            std::fs::write(&path, store.to_string()).unwrap();
            let before = std::fs::read(&path).unwrap();
            let replacement = flow.restart(&Flow::preview_command(side), "");
            assert_eq!(
                replacement["code"], "trade_reconciliation_required",
                "{replacement}"
            );
            assert!(crate::broker::trade::state::clear_on_logout().is_err());
            assert_eq!(std::fs::read(&path).unwrap(), before);
            assert_eq!(flow.count(), usize::from(recorded_failure));
            // After independent reconciliation, the caller can retire this exact
            // record offline. No production reset infers the remote outcome.
            let archived = flow.tmp.path().join("reconciled-confirmation.json");
            std::fs::rename(&path, &archived).unwrap();
            let retired = flow.restart(Flow::command(&preview), "");
            assert_eq!(retired["code"], "confirmation_not_found", "{retired}");
            assert_eq!(flow.count(), usize::from(recorded_failure));
            let fresh = flow.preview(side);
            assert_ne!(
                flow.stored(&fresh).submission.idempotency_key,
                serde_json::from_slice::<Value>(&before).unwrap()["pending"]["submission"]["idempotency_key"]
            );
            flow.response.lock().unwrap().clear();
            let result = flow.restart(Flow::command(&fresh), "");
            assert!(result.get("ok").is_some(), "{result}");
            assert_eq!(flow.count(), usize::from(recorded_failure) + 1);
            assert_eq!(std::fs::read(archived).unwrap(), before);
        }
    }
}

#[test]
fn identity_must_be_saved_with_preview_and_missing_or_damaged_state_cannot_submit() {
    for side in ["buy", "sell"] {
        let mut flow = Flow::new();
        let initial = flow.restart(&Flow::preview_command(side), "ready");
        assert!(initial.get("error").is_some());
        assert_eq!(flow.count(), 0);
        assert!(!flow.tmp.path().join("trade_confirmation_v2.json").exists());
        let preview = flow.preview(side);
        let path = flow.tmp.path().join("trade_confirmation_v2.json");
        let saved = std::fs::read(&path).unwrap();
        for damaged in [
            "missing_identity",
            "invalid_key",
            "invalid_json",
            "missing_file",
        ] {
            let mut value: Value = serde_json::from_slice(&saved).unwrap();
            match damaged {
                "missing_identity" => {
                    value["pending"]
                        .as_object_mut()
                        .unwrap()
                        .remove("submission");
                }
                "invalid_key" => {
                    value["pending"]["submission"]["idempotency_key"] = json!("invalid")
                }
                "invalid_json" => {}
                "missing_file" => {}
                _ => unreachable!(),
            }
            std::fs::write(
                &path,
                if damaged == "invalid_json" {
                    "{".into()
                } else {
                    value.to_string()
                },
            )
            .unwrap();
            if damaged == "missing_file" {
                std::fs::remove_file(&path).unwrap();
            }
            let result = flow.restart(Flow::command(&preview), "");
            assert!(result.get("error").is_some(), "{result}");
            assert_eq!(flow.count(), 0);
        }
    }
}

#[test]
fn confirmation_mismatches_and_expiry_preserve_submission_safeguards() {
    for (side, unresolved) in [("buy", false), ("buy", true), ("sell", false), ("sell", true)] {
        let mut flow = Flow::new();
        let preview = flow.preview_with_prior_attempt(side, unresolved);
        let path = flow.tmp.path().join("trade_confirmation_v2.json");
        let before = std::fs::read(&path).unwrap();
        let changed = Flow::command(&preview).replace("--shares 2", "--shares 3");
        let retry = flow.restart(&changed, "");
        assert_eq!(retry["code"], "confirmation_fields_mismatch", "{retry}");
        assert_eq!(retry["wire"]["error"]["code"], "confirmation_fields_mismatch");
        assert_eq!(retry["exit"], 10);
        assert_eq!(retry["human_exit"], 1);
        if unresolved {
            assert_failed_retry(&retry, &flow.stored(&preview));
            for text in [
                retry["stderr"].to_string(), retry["wire"]["hints"].to_string(),
                retry["wire"]["error"]["message"].to_string(),
            ] {
                assert!(text.contains("--shares does not match phase 1 input"), "{retry}");
                assert!(text.contains("Do not retry or create a new preview if an order exists or the outcome is unclear"), "{retry}");
            }
        }
        assert_eq!(flow.count(), usize::from(unresolved));
        assert_eq!(std::fs::read(&path).unwrap(), before);
        for (command, reason) in [
            (Flow::command(&preview).replace("--shares 2", "--shares 0"), "shares"),
            (Flow::command(&preview).replace("--order-type market", "--order-type limit"), "--limit-price is required"),
        ] {
            let invalid = flow.restart(&command, "");
            let code = if unresolved { "trade_reconciliation_required" } else { "trade_input_invalid" };
            assert_eq!(invalid["code"], code, "{invalid}");
            assert_eq!(invalid["wire"]["error"]["code"], code);
            assert_eq!(invalid["exit"], if unresolved { 30 } else { 10 });
            assert_eq!(invalid["human_exit"], if unresolved { 30 } else { 1 });
            if unresolved { assert_failed_retry(&invalid, &flow.stored(&preview)); }
            for text in [
                invalid["stderr"].to_string(), invalid["wire"]["hints"].to_string(),
                invalid["wire"]["error"]["message"].to_string(),
            ] {
                if unresolved {
                    assert!(text.contains(reason), "{invalid}");
                    assert!(text.contains("do not submit again or create a new preview if an order exists or the outcome is unclear"), "{invalid}");
                    assert!(!text.contains("Check trade arguments and retry"), "{invalid}");
                }
            }
            assert!(invalid["error"].as_str().unwrap().contains(reason), "{invalid}");
            assert_eq!(flow.count(), usize::from(unresolved));
            assert_eq!(std::fs::read(&path).unwrap(), before);
        }
        let mut expired: Value = serde_json::from_slice(&before).unwrap();
        let expired_at = current_epoch_seconds() - 1;
        expired["pending"]["created_at_epoch"] = json!(expired_at - CONFIRMATION_TTL_SECONDS);
        expired["pending"]["expires_at_epoch"] = json!(expired_at);
        std::fs::write(&path, expired.to_string()).unwrap();
        let retry = flow.restart(Flow::command(&preview), "");
        assert_eq!(retry["code"], if unresolved { "trade_reconciliation_required" } else { "confirmation_expired" }, "{retry}");
        let invalid = flow.restart(&Flow::command(&preview).replace("--shares 2", "--shares 0"), "");
        assert_eq!(invalid["code"], if unresolved { "trade_reconciliation_required" } else { "trade_input_invalid" }, "{invalid}");
        assert_eq!(flow.count(), usize::from(unresolved));
    }
}

#[test]
fn phase2_identity_errors_preserve_unresolved_recovery_after_restart() {
    for side in ["buy", "sell"] {
        let mut flow = Flow::new();
        let stale = flow.preview(side);
        let stale_id = stale["confirmation"]["id"].as_str().unwrap();
        let preview = flow.preview(side);
        let confirmation = flow.stored(&preview);
        assert_ne!(stale_id, confirmation.confirmation_id);
        let path = flow.tmp.path().join("trade_confirmation_v2.json");
        let original: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        for status in ["ready", "in_flight", "retryable", "submitted", "absent"] {
            let unresolved = matches!(status, "in_flight" | "retryable");
            let mut record = original.clone();
            record["pending"]["submission"]["state"] = if status == "submitted" {
                json!({"status": status, "order_id": "order-1"})
            } else {
                json!({"status": status})
            };
            let before = if status == "absent" {
                std::fs::remove_file(&path).unwrap();
                None
            } else {
                let bytes = serde_json::to_vec(&record).unwrap();
                std::fs::write(&path, &bytes).unwrap();
                Some(bytes)
            };
            for id in ["scb1_typo", stale_id, ""] {
                let command = Flow::command(&preview).replace(
                    &format!("--confirm {}", confirmation.confirmation_id),
                    &format!("--confirm={id}"),
                );
                for invalid_input in [false, true] {
                    let command = if invalid_input {
                        command.replace("--shares 2", "--shares 0")
                    } else {
                        command.clone()
                    };
                    let result = flow.restart(&command, "");
                    let code = if unresolved {
                        "trade_reconciliation_required"
                    } else if id.is_empty() {
                        "confirmation_required"
                    } else if invalid_input {
                        "trade_input_invalid"
                    } else {
                        "confirmation_not_found"
                    };
                    assert_eq!(result["code"], code, "{status}/{id}/{command}: {result}");
                    assert_eq!(result["wire"]["error"]["code"], code, "{result}");
                    assert_eq!(result["exit"], if unresolved { 30 } else { 10 }, "{result}");
                    assert_eq!(result["human_exit"], if unresolved { 30 } else { 1 }, "{result}");
                    if unresolved {
                        assert_scoped_recovery(&result, &confirmation);
                        for text in [result["stderr"].to_string(), result["wire"].to_string()] {
                            assert!(!text.contains("Run phase 1 first"), "{result}");
                            assert!(!text.contains("Check trade arguments and retry"), "{result}");
                        }
                    }
                    assert_eq!(std::fs::read(&path).ok(), before);
                    assert_eq!(flow.count(), 0);
                }
            }
        }
    }
}

#[test]
fn inconsistent_confirmation_binding_is_retained_after_restart_without_placement() {
    for side in ["buy", "sell"] {
        for status in ["ready", "in_flight", "retryable", "submitted"] {
            let mut flow = Flow::new();
            let preview = flow.preview_with_prior_attempt(side, status == "retryable");
            if status == "submitted" {
                let result = flow.restart(Flow::command(&preview), "");
                assert!(result.get("ok").is_some(), "{result}");
            } else if status == "in_flight" {
                crate::broker::trade::confirmation::record_submission_state(
                    &TradeStateLock::acquire().unwrap(),
                    preview["confirmation"]["id"].as_str().unwrap(),
                    SubmissionState::InFlight {},
                ).unwrap();
            }
            let path = flow.tmp.path().join("trade_confirmation_v2.json");
            let original: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
            assert_eq!(original["pending"]["submission"]["state"]["status"], status);
            let initial_sends = usize::from(matches!(status, "retryable" | "submitted"));
            assert_eq!(flow.count(), initial_sends);
            for field in ["confirmation_id", "nonce", "intent_checksum"] {
                let mut damaged = original.clone();
                let mut value = damaged["pending"][field].as_str().unwrap().to_owned();
                let last = value.pop().unwrap();
                value.push(if last == '0' { '1' } else { '0' });
                damaged["pending"][field] = json!(value);
                let bytes = serde_json::to_vec(&damaged).unwrap();
                std::fs::write(&path, &bytes).unwrap();
                for command in [Flow::command(&preview).to_string(), Flow::preview_command(side)] {
                    let result = flow.restart(&command, "");
                    assert_eq!(result["code"], "trade_reconciliation_required", "{side}/{status}/{field}: {result}");
                    assert_eq!(result["exit"], 30, "{result}");
                    assert_eq!(std::fs::read(&path).unwrap(), bytes);
                    assert_eq!(flow.count(), initial_sends);
                }
                assert!(crate::broker::trade::state::clear_on_logout().is_err());
                assert_eq!(std::fs::read(&path).unwrap(), bytes);
                assert_eq!(flow.count(), initial_sends);
            }
        }
    }
}

#[test]
fn a_real_initial_storage_failure_sends_no_placement() {
    for side in ["buy", "sell"] {
        let mut flow = Flow::new();
        let preview = flow.preview(side);
        let path = flow.tmp.path().join("trade_confirmation_v2.json");
        let bytes = std::fs::read(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        let result = flow.restart(Flow::command(&preview), "");
        assert_eq!(result["code"], "trade_reconciliation_required", "{result}");
        assert_eq!(flow.count(), 0);
        std::fs::remove_dir(&path).unwrap();
        std::fs::write(&path, bytes).unwrap();
        let result = flow.restart(Flow::command(&preview), "");
        assert_eq!(
            result["ok"]["result"]["order_submission"]["order_id"], "order-1",
            "{result}"
        );
        assert_eq!(flow.count(), 1);
    }
}

#[test]
fn blank_order_ids_never_report_known_success_or_allow_a_replacement_preview() {
    for side in ["buy", "sell"] {
        for order_id in ["", "   ", "\t\r\n"] {
            let mut flow = Flow::new();
            let preview = flow.preview(side);
            let key = flow.stored(&preview).submission.idempotency_key;
            *flow.response.lock().unwrap() = json!({"data": {"placeOrder": {
                "orderData": {"orderId": order_id, "isMarketable": true}
            }}})
            .to_string();
            let result = flow.restart(Flow::command(&preview), "");
            assert_eq!(result["wire"]["ok"], false, "{result}");
            assert_eq!(
                result["wire"]["error"]["code"], "order_submission_failed",
                "{result}"
            );
            assert_eq!(result["exit"], 30);
            assert_eq!(result["human_exit"], 1);
            assert_eq!(flow.count(), 1);
            let stored = flow.stored(&preview);
            assert_eq!(stored.submission.idempotency_key, key);
            assert!(matches!(
                stored.submission.state,
                SubmissionState::Retryable {}
            ));
            assert!(stored.consumed_at_epoch.is_none());
            let replacement = flow.restart(&Flow::preview_command(side), "");
            assert_eq!(
                replacement["wire"]["error"]["code"],
                "trade_reconciliation_required"
            );
            assert_eq!(replacement["human_exit"], 30);
            assert_eq!(flow.count(), 1);
        }
    }
}

#[test]
fn graphql_error_recovery_hints_match_persisted_state() {
    for side in ["buy", "sell"] {
        for point in ["before", "permissions", "parent_sync"] {
            let mut flow = Flow::new();
            let preview = flow.preview(side);
            *flow.response.lock().unwrap() =
                json!({"errors": [{"message": "placement outcome unknown"}]}).to_string();
            let result = flow.restart(Flow::command(&preview), &format!("retryable:{point}"));
            assert_eq!(result["wire"]["ok"], false, "{result}");
            assert_eq!(
                result["wire"]["error"]["code"], "order_submission_failed",
                "{result}"
            );
            assert_eq!(result["exit"], 30);
            assert_eq!(flow.count(), 1);
            let hints = result["wire"]["hints"].to_string();
            if point == "before" {
                assert!(hints.contains("further placement is blocked"), "{result}");
                assert!(matches!(
                    flow.stored(&preview).submission.state,
                    SubmissionState::InFlight {}
                ));
            } else {
                assert!(
                    hints.contains("durability could not be confirmed"),
                    "{result}"
                );
                assert!(
                    hints.contains("Only after establishing non-placement"),
                    "{result}"
                );
                assert!(
                    hints.contains(preview["confirmation"]["id"].as_str().unwrap()),
                    "{result}"
                );
                assert!(
                    hints.contains(&flow.stored(&preview).submission.idempotency_key),
                    "{result}"
                );
                assert!(matches!(
                    flow.stored(&preview).submission.state,
                    SubmissionState::Retryable {}
                ));
            }
        }
    }
}

#[test]
fn damaged_existing_stores_block_preview_submission_and_logout_after_restart() {
    for side in ["buy", "sell"] {
        let mut flow = Flow::new();
        let preview = flow.preview(side);
        let path = flow.tmp.path().join("trade_confirmation_v2.json");
        let original: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        let mut cases = vec![b"{}".to_vec(), br#"{"pending":null}"#.to_vec(), b"{".to_vec(), b"\xff".to_vec()];
        for state in [json!({"status":"ready"}), json!({"status":"in_flight"}), json!({"status":"retryable"}), json!({"status":"submitted", "order_id":"order-1"})] {
            let mut record = original.clone();
            record["pending"]["submission"]["idempotency_key"] = json!("invalid-uuid");
            record["pending"]["submission"]["state"] = state;
            cases.push(serde_json::to_vec(&record).unwrap());
        }
        for order_id in ["", " \t\r\n"] {
            let mut record = original.clone();
            record["pending"]["submission"]["state"] = json!({"status":"submitted", "order_id":order_id});
            cases.push(serde_json::to_vec(&record).unwrap());
        }
        for status in ["ready", "in_flight", "retryable"] {
            let mut record = original.clone();
            record["pending"]["submission"]["state"] = json!({"status": status});
            record["pending"]["consumed_at_epoch"] = json!(1_111);
            cases.push(serde_json::to_vec(&record).unwrap());
            // Submitted can be saved before consumption. Corrupting only its
            // status must not discard the retained order acknowledgement.
            record["pending"]["consumed_at_epoch"] = Value::Null;
            record["pending"]["submission"]["state"] = json!({
                "status": status, "order_id": "acknowledged-order", "is_marketable": null,
            });
            cases.push(serde_json::to_vec(&record).unwrap());
        }
        for status in ["ready", "retryable"] {
            let now = current_epoch_seconds();
            for (created_at, expires_at) in [
                // The real lifetime has ended; only the stored deadline was extended.
                (now - CONFIRMATION_TTL_SECONDS - 1, now + CONFIRMATION_TTL_SECONDS),
                (i64::MAX, i64::MAX),
            ] {
                let mut record = original.clone();
                record["pending"]["submission"]["state"] = json!({"status": status});
                record["pending"]["created_at_epoch"] = json!(created_at);
                record["pending"]["expires_at_epoch"] = json!(expires_at);
                cases.push(serde_json::to_vec(&record).unwrap());
            }
            for portfolio in ["", " \t", "other-portfolio"] {
                let mut record = original.clone();
                record["pending"]["submission"]["state"] = json!({"status": status});
                record["pending"]["portfolio_id"] = json!(portfolio);
                cases.push(serde_json::to_vec(&record).unwrap());
            }
        }
        for bytes in cases {
            std::fs::write(&path, &bytes).unwrap();
            for command in [Flow::command(&preview).to_string(), Flow::preview_command(side)] {
                let result = flow.restart(&command, "");
                assert_eq!(result["code"], "trade_reconciliation_required", "{result}");
                assert_eq!(result["exit"], 30);
                assert_eq!(result["human_exit"], 30);
                for message in [&result["stderr"], &result["wire"]["error"]["message"]] {
                    let headline = message.as_str().unwrap().lines().next().unwrap();
                    assert!(headline.trim_start_matches("Error: ").starts_with("Trade submission state requires reconciliation"), "{result}");
                }
                let hints = result["wire"]["hints"].as_array().unwrap().iter()
                    .map(|hint| hint.as_str().unwrap()).collect::<Vec<_>>().join(" ");
                for text in [result["human_error"].as_str().unwrap(), &hints] {
                    assert!(text.contains(&path.display().to_string()), "{result}");
                }
                assert_eq!(std::fs::read(&path).unwrap(), bytes);
                assert_eq!(flow.count(), 0);
            }
            assert!(crate::broker::trade::state::clear_on_logout().is_err());
            assert_eq!(std::fs::read(&path).unwrap(), bytes);
        }
    }
}

#[test]
fn placement_recovery_never_displays_arbitrary_backend_details() {
    let sentinel = "LOCAL_READ_ONLY: opaque-backend-detail-123: Place the order again in the app";
    for side in ["buy", "sell"] {
        for (status, body) in [
            (500, json!({"error": sentinel})),
            (200, json!({"errors": [{"message": sentinel, "extensions": {"code": sentinel}}]})),
        ] {
            let mut flow = Flow::new();
            let preview = flow.preview(side);
            let confirmation = flow.stored(&preview);
            let captured = flow.placements.clone();
            let response = body.to_string();
            let placement = flow.server.mock("POST", "/")
                .match_body(Matcher::PartialJson(json!({"operation_name":"placeOrder"})))
                .with_status(status).with_header("content-type", "application/json")
                .with_body_from_request(move |request| {
                    captured.lock().unwrap().push((
                        request.header("x-sc-idempotency-id")[0].to_str().unwrap().into(),
                        request.body().unwrap().clone(),
                    ));
                    response.as_bytes().to_vec()
                }).expect(1).create();
            let result = flow.restart(Flow::command(&preview), "");
            assert_eq!(result["code"], "order_submission_failed", "{result}");
            assert_eq!(result["exit"], 30, "{result}");
            assert_eq!(result["wire"]["error"]["code"], "order_submission_failed", "{result}");
            assert_eq!(result["human_exit"], 1, "{result}");
            for text in [result["stderr"].to_string(), result["wire"].to_string()] {
                assert!(!text.to_ascii_lowercase().contains("opaque-backend-detail-123"), "{result}");
                assert!(text.contains("No usable order acknowledgement was received"), "{result}");
                assert!(text.contains("Only after establishing non-placement"), "{result}");
            }
            assert_scoped_recovery(&result, &confirmation);
            assert!(result["error"].as_str().unwrap().to_ascii_lowercase().contains("opaque-backend-detail-123"));
            let saved = flow.stored(&preview);
            assert!(matches!(saved.submission.state, SubmissionState::Retryable {}));
            assert_eq!(saved.submission.idempotency_key, confirmation.submission.idempotency_key);
            assert_eq!(flow.count(), 1);
            placement.assert();
        }
    }
}

#[test]
fn partial_order_acknowledgements_prevent_refresh_replay_and_survive_restart() {
    for side in ["buy", "sell"] {
        for code in ["INTERNAL_SERVER_ERROR", "UNAUTHENTICATED"] {
            let mut flow = Flow::new();
            let mut session = sample_stored_session(crate::channel::current_env());
            session.session.refresh_token = Some("refresh-token".into());
            flow.manager.save_active(&session).unwrap();
            drop(flow._channel._override);
            flow._channel._override = crate::channel::TestEnvConfigOverrideGuard::set(crate::config::EnvConfig {
                graphql_url: flow.server.url(),
                auth: crate::config::AuthConfig {
                    issuer: flow.server.url(), audience: "https://audience.test".into(), client_id: "client-id".into(),
                },
            });
            let no_refresh = flow.server.mock("GET", "/.well-known/openid-configuration").with_status(500).expect(0).create();
            let preview = flow.preview(side);
            *flow.response.lock().unwrap() = json!({
                "data": {"placeOrder": {"orderData": {"orderId": "acknowledged-order", "isMarketable": null}}},
                "errors": [{"message": "another field failed", "extensions": {"code": code}}]
            }).to_string();
            let result = execute_test_trade_command(Flow::command(&preview), &flow.config, &mut flow.manager).unwrap();
            assert_eq!(result["result"]["order_submission"]["order_id"], "acknowledged-order");
            assert_eq!(flow.count(), 1);
            no_refresh.assert();
            let repeated = flow.restart(Flow::command(&preview), "");
            assert_eq!(repeated["code"], "confirmation_already_used", "{repeated}");
            assert_eq!(flow.count(), 1);
        }
    }
}

#[test]
fn retry_validation_failures_require_scoped_reconciliation_without_another_placement() {
    for mode in ["amount", "snapshot", "costs"] {
        let mut flow = Flow::new();
        let command = if mode == "amount" {
            Flow::preview_command("buy").replace("--shares 2", "--amount 210")
        } else { Flow::preview_command("buy") };
        let preview = execute_test_trade_command(&command, &flow.config, &mut flow.manager).unwrap();
        *flow.response.lock().unwrap() = "{".into();
        assert_eq!(flow.restart(Flow::command(&preview), "")["code"], "order_submission_failed");
        let path = flow.tmp.path().join("trade_confirmation_v2.json");
        if mode == "amount" {
            *flow.quote.lock().unwrap() = 300.0;
        } else {
            let mut record: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
            if mode == "snapshot" {
                record["pending"]["fields"]["entry_total"] = json!("999");
            } else {
                record["pending"]["ex_ante_costs"]["incidentalCosts"]["amount"] = json!(999);
            }
            std::fs::write(&path, record.to_string()).unwrap();
        }
        let before = std::fs::read(&path).unwrap();
        let result = flow.restart(Flow::command(&preview), "");
        assert_eq!(result["code"], "trade_reconciliation_required", "{result}");
        assert!(result["stderr"].as_str().unwrap().contains("original portfolio"), "{result}");
        assert!(result["wire"]["hints"].to_string().contains("broker trade reset"), "{result}");
        for text in [result["stderr"].to_string(), result["wire"].to_string()] {
            if mode != "amount" {
                let reason = if mode == "snapshot" { "Fresh confirmation field 'entry_total' changed" } else { "Fresh ex-ante costs differ from the confirmed snapshot" };
                assert!(text.contains(reason), "{text}");
            }
            assert!(!text.contains("rerun phase 1") && !text.contains("new preview without --confirm"), "{text}");
        }
        assert_eq!(flow.count(), 1);
        assert_eq!(std::fs::read(&path).unwrap(), before);
    }
}

#[test]
fn changed_session_after_unauthorized_placement_retains_typed_error_and_recovery_state() {
    for side in ["buy", "sell"] {
        for point in ["", "before", "permissions", "parent_sync"] {
            let mut flow = Flow::new();
            let mut session = sample_stored_session(crate::channel::current_env());
            session.session.refresh_token = Some("refresh-token".into());
            flow.manager.save_active(&session).unwrap();
            let original_session = session.clone();
            let preview = flow.preview(side);
            let confirmation = flow.stored(&preview);
            let key = confirmation.submission.idempotency_key.clone();
            session.session.person_id = "different-person".into();
            let placement = flow.unauthorized_placement(Some(session));
            let fault = if point.is_empty() { String::new() } else { format!("retryable:{point}") };
            let result = flow.restart(Flow::command(&preview), &fault);
            assert_eq!(result["code"], "session_changed", "{result}");
            assert_eq!(result["wire"]["error"]["code"], "session_changed");
            assert_eq!(result["exit"], 20);
            assert_eq!(result["human_exit"], 1);
            assert_eq!(flow.count(), 1);
            let stored = flow.stored(&preview);
            assert_eq!(stored.submission.idempotency_key, key);
            assert_eq!(matches!(stored.submission.state, SubmissionState::InFlight {}), point == "before");
            let guidance = match point {
                "" => "Only after establishing non-placement",
                "before" => "further placement is blocked",
                _ => "durability could not be confirmed",
            };
            for text in [result["human_error"].to_string(), result["wire"]["hints"].to_string()] {
                assert!(text.contains(guidance), "{result}");
                assert!(text.to_ascii_lowercase().contains("do not retry or create a new preview"), "{result}");
                for value in [&confirmation.confirmation_id, &confirmation.env, &confirmation.portfolio_id, &confirmation.side, &confirmation.fields.isin] {
                    assert!(text.contains(value), "missing {value}: {text}");
                }
            }
            placement.assert();
            placement.remove();
            flow.manager.save_active(&original_session).unwrap();
            let retry = flow.restart(Flow::command(&preview), "");
            if point == "before" {
                assert_eq!(retry["code"], "trade_reconciliation_required", "{retry}");
                assert_eq!(flow.count(), 1);
            } else {
                assert_eq!(retry["ok"]["result"]["order_submission"]["submitted"], true, "{retry}");
                let placements = flow.placements.lock().unwrap();
                assert_eq!(placements.len(), 2);
                assert_eq!(placements[0], placements[1]);
            }
        }
    }
}

fn assert_scoped_recovery(result: &Value, confirmation: &TradeConfirmation) {
    let hints = result["wire"]["hints"].to_string();
    let message = result["wire"]["error"]["message"].as_str().unwrap();
    for text in [result["stderr"].as_str().unwrap(), &hints, message] {
        for value in [
            &confirmation.confirmation_id,
            &confirmation.env,
            &confirmation.portfolio_id,
            &confirmation.side,
            &confirmation.fields.isin,
        ] {
            assert!(text.contains(value), "missing {value}: {result}");
        }
        let lower = text.to_ascii_lowercase();
        for advice in [
            "pick another", "choose another", "choose an isin", "rerun phase 1",
            "use web or mobile", "retry the command", "retry later",
        ] {
            assert!(!lower.contains(advice), "{text}");
        }
    }
}

fn assert_failed_retry(result: &Value, confirmation: &TradeConfirmation) {
    assert_scoped_recovery(result, confirmation);
    for text in [result["stderr"].to_string(), result["wire"]["hints"].to_string()] {
        assert!(text.contains("No placement request was sent in this call"), "{result}");
        assert!(text.contains("Only after establishing non-placement"), "{result}");
    }
}

#[test]
fn retry_missing_warning_acknowledgement_identifies_the_flag_without_authorizing_replay() {
    let mut flow = Flow::new();
    let mut tradability: Value =
        serde_json::from_str(&trade_preparation_tradability_response("MUNC")).unwrap();
    let portfolio = &mut tradability["data"]["account"]["brokerPortfolio"];
    portfolio["suitabilityStatuses"] = json!([{
        "suitabilityType": "COMPLEX_INSTRUMENT", "result": "UNSUITABLE", "suitabilityId": "suit-ci-1"
    }]);
    portfolio["security"]["requiredSuitability"] = json!({
        "suitabilityType": "COMPLEX_INSTRUMENT", "actionWhenUnsuitable": "PROCEED_TO_ORDER_FLOW"
    });
    let tradability = flow.server.mock("POST", "/")
        .match_body(Matcher::PartialJson(json!({"operation_name":"getTradingTradability"})))
        .with_header("content-type", "application/json")
        .with_body(tradability.to_string()).expect(3).create();
    let warning = flow.server.mock("POST", "/")
        .match_body(Matcher::PartialJson(json!({"operation_name":"getBrokerAppropriatenessWarning"})))
        .with_header("content-type", "application/json")
        .with_body(json!({"data":{"brokerAppropriatenessWarning":{
            "version":"warning-1", "locale":"en-DE", "promptText":"Please review these risks.",
            "acknowledgementText":"I understand the risks."
        }}}).to_string()).expect(3).create();
    let preview = flow.preview_with_prior_attempt("buy", true);
    let confirmation = flow.stored(&preview);
    assert!(matches!(confirmation.submission.state, SubmissionState::Retryable {}));
    let path = flow.tmp.path().join("trade_confirmation_v2.json");
    let before = std::fs::read(&path).unwrap();
    let flag = "--acknowledge-appropriateness-warning";
    let command = Flow::command(&preview);
    assert!(command.contains(flag));
    let result = flow.restart(&command.replace(flag, ""), "");
    assert_eq!(result["wire"]["error"]["code"], "trade_reconciliation_required", "{result}");
    assert_failed_retry(&result, &confirmation);
    assert_eq!(flow.count(), 1);
    assert_eq!(std::fs::read(path).unwrap(), before);
    tradability.assert();
    warning.assert();
    for text in [result["stderr"].to_string(), result["wire"]["hints"].to_string()] {
        assert!(text.contains(flag), "{text}");
        assert!(!text.contains("rerun phase 2"), "{text}");
    }
}

#[test]
fn session_failures_before_dispatch_preserve_identity_and_recovery_in_both_modes() {
    use base64::Engine;
    for side in ["buy", "sell"] {
        for unresolved in [false, true] {
            for (stage, code, exit) in [
                ("initial", "no_session", 20),
                if unresolved {
                    ("expired", "trade_reconciliation_required", 30)
                } else {
                    ("expired", "internal_error", 1)
                },
                ("issuer", if unresolved { "trade_reconciliation_required" } else { "refresh_retryable" }, 30),
                ("read", "refresh_relogin_required", 20),
                ("reload", "no_session", 20),
                ("access", "local_read_only", 10),
            ] {
                let mut flow = Flow::new();
                let preview = flow.preview_with_prior_attempt(side, unresolved);
                let confirmation = flow.stored(&preview);
                let path = flow.tmp.path().join("trade_confirmation_v2.json");
                let before = std::fs::read(&path).unwrap();
                let mut session = flow.manager.load_required_active().unwrap();
                let probe = match stage {
                    "initial" => {
                        flow.manager.delete_active().unwrap();
                        None
                    }
                    "expired" => {
                        session.session.expires_at = Some(1);
                        session.session.refresh_token = None;
                        flow.manager.save_active(&session).unwrap();
                        None
                    }
                    "issuer" => {
                        // Only the header is decoded before discovery fails.
                        let header = base64::engine::general_purpose::URL_SAFE_NO_PAD
                            .encode(r#"{"alg":"RS256","kid":"test-key"}"#);
                        session.session.access_token = format!("{header}.e30.signature");
                        session.session.refresh_token = Some("test-refresh".into());
                        session.refresh_recovery_pending = true;
                        flow.manager.save_active(&session).unwrap();
                        Some(flow.server.mock("GET", "/.well-known/openid-configuration")
                            .with_status(503).expect_at_least(1).create())
                    }
                    "read" => {
                        session.session.refresh_token = Some("test-refresh".into());
                        flow.manager.save_active(&session).unwrap();
                        Some(flow.server.mock("POST", "/")
                            .match_body(Matcher::PartialJson(json!({"operation_name":"getTradingTradability"})))
                            .with_status(401).expect(1).create())
                    }
                    "reload" | "access" => {
                        let config = flow.config.clone();
                        session.mode = Some(crate::session::SessionMode::LocalReadOnly);
                        Some(flow.server.mock("POST", "/")
                            .match_body(Matcher::PartialJson(json!({"operation_name":"getSingleTradeExAnteCost"})))
                            .with_header("content-type", "application/json")
                            .with_body_from_request(move |_| {
                                let mut manager = SessionManager::new(&config).unwrap();
                                if stage == "reload" {
                                    manager.delete_active().unwrap();
                                } else {
                                    manager.save_active(&session).unwrap();
                                }
                                trade_preparation_ex_ante_response().into_bytes()
                            }).expect(1).create())
                    }
                    _ => unreachable!(),
                };
                let result = flow.restart(Flow::command(&preview), "");
                assert_eq!(result["wire"]["error"]["code"], code, "{stage}: {result}");
                assert_eq!(result["exit"], exit, "{stage}: {result}");
                assert_eq!(result["human_exit"], if unresolved { exit } else { 1 }, "{stage}: {result}");
                if unresolved {
                    assert_failed_retry(&result, &confirmation);
                    if stage == "initial" {
                        let blocked = flow.restart(&Flow::preview_command(side), "");
                        assert_eq!(blocked["wire"]["error"]["code"], "trade_reconciliation_required", "{blocked}");
                        assert_scoped_recovery(&blocked, &confirmation);
                    }
                } else if stage == "issuer" {
                    for text in [result["wire"]["hints"].to_string(), result["stderr"].to_string()] {
                        assert!(text.contains("Retry the command"), "{result}");
                    }
                } else if stage == "access" {
                    assert!(result["wire"]["hints"].to_string().contains("--local-read-only"), "{result}");
                }
                if stage == "expired" && !unresolved {
                    assert!(result["wire"]["error"]["message"].as_str().unwrap().contains("login"));
                    assert!(result["stderr"].as_str().unwrap().contains("login"));
                } else if stage == "expired" || matches!(code, "no_session" | "refresh_relogin_required") {
                    for text in [result["wire"]["hints"].to_string(), result["stderr"].to_string()] {
                        assert!(text.contains("login"), "{stage}: {result}");
                    }
                }
                if let Some(mock) = probe {
                    mock.assert();
                }
                assert_eq!(flow.count(), usize::from(unresolved));
                assert_eq!(std::fs::read(path).unwrap(), before);
            }
        }
    }
}

#[test]
fn failed_refresh_after_placement_retains_login_and_original_trade_guidance() {
    for side in ["buy", "sell"] {
        let mut flow = Flow::new();
        let preview = flow.preview(side);
        let confirmation = flow.stored(&preview);
        let mut session = flow.manager.load_required_active().unwrap();
        // The synthetic access token is usable for the mock, but fails local
        // verification during refresh. The matching stale session is cleared.
        session.session.refresh_token = Some("test-refresh".into());
        flow.manager.save_active(&session).unwrap();
        let unauthorized = flow.unauthorized_placement(None);
        let result = flow.restart(Flow::command(&preview), "");
        unauthorized.assert();
        assert_eq!(flow.count(), 1);
        assert!(flow.manager.load_active().unwrap().is_none());
        let stored = flow.stored(&preview);
        assert!(matches!(stored.submission.state, SubmissionState::Retryable {}));
        assert_eq!(stored.submission.idempotency_key, confirmation.submission.idempotency_key);
        assert_eq!(flow.placements.lock().unwrap()[0].0, stored.submission.idempotency_key);
        assert_eq!(result["wire"]["error"]["code"], "refresh_relogin_required", "{result}");
        assert_eq!(result["exit"], 20);
        assert_eq!(result["human_exit"], 1);
        assert_scoped_recovery(&result, &confirmation);
        for text in [result["wire"]["hints"].to_string(), result["stderr"].to_string()] {
            assert!(text.contains("login"), "{result}");
            assert!(text.contains("Only after establishing non-placement"), "{result}");
        }
    }
}

#[test]
fn changed_trading_restrictions_preserve_state_and_give_state_specific_guidance() {
    for side in ["buy", "sell"] {
        for unresolved in [false, true] {
            for (mode, ready_code) in [
                ("suitability", "unsupported_trade_suitability_type"),
                ("read", "backend_graphql_error"),
                ("venue", "trade_not_tradable"),
                ("missing_venue", "trade_input_invalid"),
                ("sellable", "trade_input_invalid"),
                ("denied", "trade_control_isin_denied"),
                ("allowed", "trade_control_isin_not_allowed"),
                ("notional", "trade_control_order_notional_exceeded"),
                ("portfolio", "broker_portfolio_not_allowed"),
                ("current_portfolio", "broker_portfolio_not_allowed"),
            ] {
                if (mode == "sellable" && side == "buy") || (mode == "suitability" && side == "sell") {
                    continue;
                }
                let mut flow = Flow::new();
                let preview = flow.preview_with_prior_attempt(side, unresolved);
                let confirmation = flow.stored(&preview);
                let path = flow.tmp.path().join("trade_confirmation_v2.json");
                let before = std::fs::read(&path).unwrap();
                let tradability = matches!(mode, "venue" | "missing_venue" | "sellable" | "suitability" | "read").then(|| {
                    let mut response: Value = serde_json::from_str(&trade_preparation_tradability_response("MUNC")).unwrap();
                    let security = &mut response["data"]["account"]["brokerPortfolio"]["security"];
                    for field in ["buyTradabilityForTrading", "sellTradabilityForTrading"] {
                        if mode == "venue" {
                            security[field]["venues"][0]["tradabilityStatus"] = json!("NOT_TRADABLE");
                            security[field]["venues"][0]["unavailabilityReason"] = json!("Use web or mobile and retry the order");
                        } else if mode == "missing_venue" {
                            security[field]["venues"].as_array_mut().unwrap().retain(|venue| venue["venue"] != "MUNC");
                        }
                    }
                    if mode == "sellable" {
                        security["inventory"]["position"]["sellableByVenue"][0]["sellable"] = json!(1);
                    } else if mode == "suitability" {
                        security["requiredSuitability"] = json!({"suitabilityType":"ELTIF", "actionWhenUnsuitable":"PROCEED_TO_ORDER_FLOW"});
                    } else if mode == "read" {
                        response = json!({"errors":[{"message":"read failed","extensions":{"code":"INTERNAL_SERVER_ERROR"}}]});
                    }
                    flow.server.mock("POST", "/")
                        .match_body(Matcher::PartialJson(json!({"operation_name":"getTradingTradability"})))
                        .with_header("content-type", "application/json")
                        .with_body(response.to_string()).expect(1).create()
                });
                flow.config.trade_controls = Some(crate::config::TradeControlsConfig {
                    allowed_isins: (mode == "allowed").then(|| vec!["US0000000001".into()]),
                    denied_isins: (mode == "denied").then(|| vec![confirmation.fields.isin.clone()]),
                    max_order_notional: (mode == "notional").then(|| "100".into()),
                });
                flow.config.access_controls = matches!(mode, "portfolio" | "current_portfolio").then(|| crate::config::AccessControlsConfig {
                    allowed_broker_portfolio_ids: Some(vec![if mode == "portfolio" { "another-portfolio".into() } else { confirmation.portfolio_id.clone() }]),
                });
                if mode == "current_portfolio" {
                    crate::broker_context::save_context(crate::broker_context::BrokerContext {
                        account_id: confirmation.account_id.clone(),
                        portfolio_id: Some("another-portfolio".into()),
                    }).unwrap();
                }
                let result = flow.restart(Flow::command(&preview), "");
                let expected_code = if unresolved { "trade_reconciliation_required" } else { ready_code };
                assert_eq!(result["wire"]["error"]["code"], expected_code, "{mode}: {result}");
                assert_eq!(result["exit"], if unresolved || mode == "read" { 30 } else { 10 }, "{result}");
                assert_eq!(result["human_exit"], if unresolved || mode == "read" { 30 } else if matches!(mode, "portfolio" | "current_portfolio") { 10 } else { 1 }, "{result}");
                if unresolved {
                    assert_failed_retry(&result, &confirmation);
                    assert!(result["wire"]["hints"].to_string().contains("broker trade reset"), "{result}");
                    let reason = match mode {
                        "venue" | "missing_venue" => Some("The selected venue is unavailable for this trade"),
                        "denied" => Some("Local trade controls deny this ISIN via denied_isins"),
                        "allowed" => Some("Local trade controls require this ISIN in allowed_isins"),
                        "notional" => Some("Estimated order notional exceeds max_order_notional"),
                        "portfolio" | "current_portfolio" => Some("Local Broker portfolio access controls block current validation"),
                        _ => None,
                    };
                    if let Some(reason) = reason {
                        for text in [result["stderr"].to_string(), result["wire"].to_string()] {
                            assert!(text.contains(reason), "{text}");
                            if matches!(mode, "portfolio" | "current_portfolio") {
                                assert!(text.contains("access_controls.allowed_broker_portfolio_ids"), "{text}");
                            }
                            assert!(!text.contains("Use web or mobile and retry the order"), "{text}");
                        }
                    }
                } else if matches!(mode, "suitability" | "read") {
                    let advice = if mode == "read" { "Retry later" } else { "Use web or mobile" };
                    assert!(result["wire"]["hints"].to_string().contains(advice), "{result}");
                }
                assert_eq!(flow.count(), usize::from(unresolved));
                assert_eq!(std::fs::read(&path).unwrap(), before);
                if unresolved {
                    // The failing backend response and local controls are still active.
                    let result = flow.restart(&Flow::preview_command(side), "");
                    assert_eq!(result["wire"]["error"]["code"], "trade_reconciliation_required", "{result}");
                    assert_eq!(result["exit"], 30);
                    assert_eq!(result["human_exit"], 30);
                    assert_scoped_recovery(&result, &confirmation);
                    assert_eq!(flow.count(), 1);
                    assert_eq!(std::fs::read(path).unwrap(), before);
                }
                if let Some(mock) = tradability {
                    mock.assert();
                }
            }
        }
    }
}

fn placement_rejection(code: &str) -> Value {
    json!({"data": null, "errors": [{
        "message": "private backend explanation",
        "errorType": "DataFetchingException",
        "extensions": {"classification": "DataFetchingException"},
        "path": ["placeOrder"],
        "validationErrors": {"errorCode": code},
        "mutationErrors": [{"argument": "", "field": "", "code": code}]
    }]})
}

#[test]
fn placement_rejection_retires_only_the_first_unambiguous_attempt() {
    for code in [
        "InsufficientBuyingPower",
        "OrderRejectedDueToTradingRestrictions",
        "InsufficientInventory",
        "FractionalRequestedQuantity",
        "TickSizeRegimeValidationFailure",
    ] {
        let mut flow = Flow::new();
        let preview = flow.preview("buy");
        *flow.response.lock().unwrap() = placement_rejection(code).to_string();
        let result = flow.restart(Flow::command(&preview), "");
        assert_eq!(
            result["wire"]["error"]["code"], "order_rejected",
            "{result}"
        );
        assert!(
            result["wire"]["error"]["message"]
                .as_str()
                .unwrap()
                .contains(code)
        );
        assert!(!result.to_string().contains("private backend explanation"));
        assert!(!flow.tmp.path().join("trade_confirmation_v2.json").exists());
        flow.restart(Flow::command(&preview), "");
        flow.preview("buy");
        assert_eq!(flow.count(), 1);
    }
}

#[test]
fn placement_rejection_stays_definite_when_local_cleanup_fails() {
    for stage in ["before_remove", "parent_sync"] {
        let mut flow = Flow::new();
        let preview = flow.preview("buy");
        let code = "InsufficientBuyingPower";
        *flow.response.lock().unwrap() = placement_rejection(code).to_string();
        crate::broker::trade::confirmation::FAIL_RETIRE.with(|fault| fault.set(Some(stage)));

        let error = execute_test_trade_command(
            Flow::command(&preview),
            &flow.config,
            &mut flow.manager,
        )
        .unwrap_err();
        let classified = crate::machine::classify_error(&error);
        assert_eq!(classified.code, "order_rejected", "{stage}: {error:#}");
        assert_eq!(classified.exit_code, 30);
        let message = error.to_string();
        assert!(message.contains(code), "{stage}: {message}");
        assert!(
            message.contains("Local confirmation cleanup could not be confirmed"),
            "{stage}: {message}"
        );
        assert!(
            classified.hints.join(" ").contains("broker trade reset"),
            "{stage}: {classified:?}"
        );
        assert!(!message.contains("private backend explanation"));
        assert!(message.contains(stage), "{stage}: {message}");

        let inspected = crate::broker::trade::reset::execute(
            &crate::broker::trade::args::BrokerTradeResetArgs {
                attempt: None,
                json: true,
            },
        )
        .unwrap();
        let path = flow.tmp.path().join("trade_confirmation_v2.json");
        if stage == "before_remove" {
            assert!(path.exists());
            assert!(matches!(
                flow.stored(&preview).submission.state,
                SubmissionState::InFlight {}
            ));
            assert_eq!(inspected["status"], "inspection");
            assert_eq!(
                inspected["record"]["scope"]["submission"]["status"],
                "in_flight"
            );
        } else {
            assert!(!path.exists());
            assert_eq!(inspected["status"], "no_local_state");
        }
        assert_eq!(flow.count(), 1, "{stage}");
    }
}

#[test]
fn placement_rejection_accepts_matching_nested_validation_code() {
    let mut flow = Flow::new();
    let preview = flow.preview("buy");
    let mut response = placement_rejection("InsufficientBuyingPower");
    response["errors"][0]["extensions"]["validationErrors"] =
        json!({"errorCode": "InsufficientBuyingPower"});
    *flow.response.lock().unwrap() = response.to_string();
    let result = flow.restart(Flow::command(&preview), "");
    assert_eq!(result["wire"]["error"]["code"], "order_rejected", "{result}");
    assert!(!flow.tmp.path().join("trade_confirmation_v2.json").exists());
    assert_eq!(flow.count(), 1);
}

#[test]
fn placement_rejection_preserves_earlier_uncertainty_and_conflicting_evidence() {
    for case in [
        "retry",
        "unknown",
        "mixed",
        "conflict",
        "other_path",
        "partial",
        "missing",
        "extensions",
        "nested_conflict",
        "nested_unknown",
        "nested_null",
        "nested_missing_code",
        "nested_non_string",
        "nested_array",
    ] {
        let mut flow = Flow::new();
        let preview = flow.preview_with_prior_attempt("sell", case == "retry");
        let mut response = placement_rejection("InsufficientInventory");
        match case {
            "retry" => (),
            "unknown" => response = placement_rejection("NewCode"),
            "mixed" => response["errors"]
                .as_array_mut()
                .unwrap()
                .push(json!({"message":"other failure"})),
            "conflict" => {
                response["errors"][0]["mutationErrors"][0]["code"] =
                    json!("InsufficientBuyingPower")
            }
            "other_path" => response["errors"][0]["path"] = json!(["placeOrder", "orderData"]),
            "partial" => response["data"] = json!({"placeOrder":{"orderData":{"orderId":" "}}}),
            "missing" => response["errors"][0]["mutationErrors"] = json!([]),
            "extensions" => {
                response["errors"][0]["extensions"]["code"] = json!("INTERNAL_SERVER_ERROR")
            }
            "nested_conflict" => {
                response["errors"][0]["extensions"]["validationErrors"] =
                    json!({"errorCode": "InsufficientBuyingPower"})
            }
            "nested_unknown" => {
                response["errors"][0]["extensions"]["validationErrors"] =
                    json!({"errorCode": "NewCode"})
            }
            "nested_null" => {
                response["errors"][0]["extensions"]["validationErrors"] = Value::Null
            }
            "nested_missing_code" => {
                response["errors"][0]["extensions"]["validationErrors"] = json!({})
            }
            "nested_non_string" => {
                response["errors"][0]["extensions"]["validationErrors"] = json!({"errorCode": 1})
            }
            "nested_array" => {
                response["errors"][0]["extensions"]["validationErrors"] =
                    json!([{"errorCode": "InsufficientInventory"}])
            }
            _ => unreachable!(),
        }
        *flow.response.lock().unwrap() = response.to_string();
        let result = flow.restart(Flow::command(&preview), "");
        assert_eq!(
            result["code"], "order_submission_failed",
            "{case}: {result}"
        );
        assert!(matches!(
            flow.stored(&preview).submission.state,
            SubmissionState::Retryable {}
        ));
        assert_eq!(flow.count(), 1 + usize::from(case == "retry"));
    }
}

#[test]
fn placement_rejection_never_overrides_an_acknowledgement() {
    let mut flow = Flow::new();
    let preview = flow.preview("buy");
    let mut response = placement_rejection("InsufficientBuyingPower");
    response["data"] = json!({"placeOrder":{"orderData":{"orderId":"accepted-order"}}});
    *flow.response.lock().unwrap() = response.to_string();
    let result = flow.restart(Flow::command(&preview), "");
    assert_eq!(
        result["ok"]["result"]["order_submission"]["order_id"], "accepted-order",
        "{result}"
    );
    assert_eq!(flow.count(), 1);
}

fn reject_next_placement(flow: &mut Flow) -> mockito::Mock {
    flow.server
        .mock("POST", "/")
        .match_body(Matcher::PartialJson(json!({"operation_name":"placeOrder"})))
        .with_body(placement_rejection("InsufficientBuyingPower").to_string())
        .expect(1)
        .create()
}

#[test]
fn placement_rejection_after_nonce_replay_preserves_uncertainty() {
    let mut flow = Flow::new();
    let preview = flow.preview("buy");
    let challenge = flow
        .server
        .mock("POST", "/")
        .match_body(Matcher::PartialJson(json!({"operation_name":"placeOrder"})))
        .with_status(401)
        .with_header("DPoP-Nonce", "nonce-1")
        .with_body(r#"{"error":"use_dpop_nonce"}"#)
        .expect(1)
        .create();
    let rejection = reject_next_placement(&mut flow);
    let result = flow.restart(Flow::command(&preview), "");
    challenge.assert();
    rejection.assert();
    assert_eq!(result["code"], "order_submission_failed", "{result}");
    assert!(
        result["wire"]["error"]["message"]
            .as_str()
            .unwrap()
            .contains("InsufficientBuyingPower")
    );
    assert!(matches!(
        flow.stored(&preview).submission.state,
        SubmissionState::Retryable {}
    ));
}

#[test]
fn placement_rejection_after_session_replay_preserves_uncertainty() {
    let mut flow = Flow::new();
    let mut session = sample_stored_session(crate::channel::current_env());
    session.session.refresh_token = Some("refresh-token".into());
    flow.manager.save_active(&session).unwrap();
    let preview = flow.preview("buy");
    session.session.access_token = "newer-test-token".into();
    let challenge = flow.unauthorized_placement(Some(session));
    let rejection = reject_next_placement(&mut flow);
    let result = flow.restart(Flow::command(&preview), "");
    challenge.assert();
    rejection.assert();
    assert_eq!(result["code"], "order_submission_failed", "{result}");
    assert!(matches!(
        flow.stored(&preview).submission.state,
        SubmissionState::Retryable {}
    ));
}
