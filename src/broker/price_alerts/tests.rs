use super::*;

#[test]
fn resolve_price_alert_lookup_from_items_resolves_security_match() {
    let security_items = vec![json!({
        "alert_id": "alert-1",
        "isin": "US0378331005"
    })];
    let crypto_items = vec![];

    let resolved = resolve_price_alert_lookup_from_items("alert-1", &security_items, &crypto_items)
        .expect("resolved");

    assert_eq!(
        resolved,
        ResolvedPriceAlert::Security {
            alert_id: "alert-1".to_string(),
            isin: "US0378331005".to_string(),
        }
    );
}

#[test]
fn resolve_price_alert_lookup_from_items_routes_crypto_match() {
    let security_items = vec![];
    let crypto_items = vec![json!({
        "alert_id": "alert-1",
        "ticker": "BTC"
    })];

    let resolved = resolve_price_alert_lookup_from_items("alert-1", &security_items, &crypto_items)
        .expect("resolved");

    assert_eq!(
        resolved,
        ResolvedPriceAlert::Crypto {
            alert_id: "alert-1".to_string(),
            ticker: "BTC".to_string(),
        }
    );
}

#[test]
fn resolve_price_alert_lookup_from_items_rejects_unknown_id() {
    let err = resolve_price_alert_lookup_from_items("missing", &[], &[]).unwrap_err();
    assert!(
        err.to_string()
            .contains("was not found in the active portfolio")
    );
}

#[test]
fn resolve_price_alert_lookup_from_items_rejects_duplicate_cross_kind_matches() {
    let security_items = vec![json!({
        "alert_id": "alert-1",
        "isin": "US0378331005"
    })];
    let crypto_items = vec![json!({
        "alert_id": "alert-1",
        "ticker": "BTC"
    })];

    let err = resolve_price_alert_lookup_from_items("alert-1", &security_items, &crypto_items)
        .unwrap_err();
    assert!(err.to_string().contains("matched multiple alert kinds"));
}

#[test]
fn resolve_price_alert_lookup_with_crypto_loader_short_circuits_after_security_match() {
    let security_items = vec![json!({
        "alert_id": "alert-1",
        "isin": "US0378331005"
    })];

    let resolved = resolve_price_alert_lookup_with_crypto_loader(
        "alert-1",
        &security_items,
        || -> Result<Vec<Value>> {
            panic!("crypto lookup should not run when security already matched");
        },
    )
    .expect("resolved");

    assert_eq!(
        resolved,
        ResolvedPriceAlert::Security {
            alert_id: "alert-1".to_string(),
            isin: "US0378331005".to_string(),
        }
    );
}

#[test]
fn resolve_price_alert_lookup_with_crypto_loader_uses_crypto_when_security_missing() {
    let security_items = vec![];

    let resolved =
        resolve_price_alert_lookup_with_crypto_loader("alert-1", &security_items, || {
            Ok(vec![json!({
                "alert_id": "alert-1",
                "ticker": "BTC"
            })])
        })
        .expect("resolved");

    assert_eq!(
        resolved,
        ResolvedPriceAlert::Crypto {
            alert_id: "alert-1".to_string(),
            ticker: "BTC".to_string(),
        }
    );
}

use crate::broker::http_test_support::*;
use crate::machine::classify_error;
use mockito::{Matcher, Mock, Server};

fn with_session(test: impl FnOnce(&mut Server, &AppConfig, &mut SessionManager)) {
    let tmp = tempfile::tempdir().expect("tempdir");
    let mut server = Server::new();
    let _channel = TestChannelGuard::for_server(&server);
    let _config_dir = EnvGuard::set("SC_CONFIG_DIR", tmp.path().to_string_lossy().to_string());
    let config = sample_config();
    ensure_runtime_dpop_key(&config);
    let mut sessions = SessionManager::new(&config).expect("sessions");
    sessions
        .save_active(&sample_stored_session(crate::channel::current_env()))
        .expect("save session");
    test(&mut server, &config, &mut sessions);
}

fn update_args() -> BrokerPriceAlertUpdateArgs {
    BrokerPriceAlertUpdateArgs {
        portfolio_id: Some("portfolio-1".into()),
        alert_id: "alert-1".into(),
        price: "123.450000000000000001".into(),
        json: true,
    }
}

fn mock_lookups(server: &mut Server, crypto: bool, active: bool, found: bool) -> (Mock, Mock) {
    let alert = json!({
        "id": "alert-1", "isActive": active,
        "price": "123.450000000000000001",
        "triggeredTimestamp": if active { Value::Null } else { json!({"time": "2026-12-01T10:00:00Z"}) },
        "security": {"isin": "US0378331005"}, "coin": {"ticker": "BTC"},
    });
    let security_items = if found && !crypto {
        json!([{"items": [alert.clone()]}])
    } else {
        json!([])
    };
    let crypto_items = if found && crypto {
        json!([{"items": [alert]}])
    } else {
        json!([])
    };
    let security = server.mock("POST", "/")
        .match_header("authorization", expected_authorization_header())
        .match_header("dpop", Matcher::Any)
        .match_body(Matcher::PartialJson(json!({
            "operation_name": "BrokerPriceAlerts", "query": BROKER_PRICE_ALERTS_QUERY,
            "variables": {"accountId": "person-1", "portfolioId": "portfolio-1", "activeOnly": false},
        })))
        .with_header("content-type", "application/json")
        .with_body(json!({"data": {"account": {"brokerPortfolio": {"priceAlerts": {"itemsPerInstrument": security_items}}}}}).to_string())
        .expect(1).create();
    let crypto_lookup = server.mock("POST", "/")
        .match_header("authorization", expected_authorization_header())
        .match_header("dpop", Matcher::Any)
        .match_body(Matcher::PartialJson(json!({
            "operation_name": "BrokerCryptoPriceAlerts", "query": BROKER_CRYPTO_PRICE_ALERTS_QUERY,
            "variables": {"accountId": "person-1", "portfolioId": "portfolio-1"},
        })))
        .with_header("content-type", "application/json")
        .with_body(json!({"data": {"account": {"brokerPortfolio": {"crypto": {"priceAlerts": {"itemsPerInstrument": crypto_items}}}}}}).to_string())
        .expect(usize::from(crypto || !found)).create();
    (security, crypto_lookup)
}

fn mutation_details(crypto: bool) -> (&'static str, &'static str, &'static str) {
    if crypto {
        (
            "BrokerUpdateCryptoPriceAlert",
            "updateCryptoPriceAlert",
            BROKER_UPDATE_CRYPTO_PRICE_ALERT_MUTATION,
        )
    } else {
        (
            "BrokerUpdatePriceAlert",
            "updatePriceAlert",
            BROKER_UPDATE_PRICE_ALERT_MUTATION,
        )
    }
}

#[test]
fn price_alert_update_routes_active_and_inactive_alerts_and_preserves_decimal_price() {
    // These mocks validate requests and acknowledgements, not backend reactivation semantics.
    for crypto in [false, true] {
        for active in [false, true] {
            for price in ["123.450000000000000001", "0.00000000000000000001"] {
                with_session(|server, config, sessions| {
                    let (security, crypto_lookup) = mock_lookups(server, crypto, active, true);
                    let (operation, field, query) = mutation_details(crypto);
                    let mutation = server.mock("POST", "/")
                        .match_header("authorization", expected_authorization_header())
                        .match_header("dpop", Matcher::Any)
                        .match_body(Matcher::Json(json!({
                            "operation_name": operation, "query": query,
                            "variables": {"portfolioId": "portfolio-1", "input": {"id": "alert-1", "price": price}},
                        })))
                        .with_header("content-type", "application/json")
                        .with_body(json!({"data": {field: {"id": "portfolio-1"}}}).to_string())
                        .expect(1).create();
                    let mut args = update_args();
                    args.alert_id = " alert-1 ".into();
                    args.price = format!(" {price} ");
                    let payload = crate::broker_commands::run_broker_command_machine(
                        crate::cli::BrokerArgs {
                            command: crate::cli::BrokerCommand::PriceAlerts(
                                crate::cli::BrokerPriceAlertsArgs {
                                    command: Some(crate::cli::BrokerPriceAlertsCommand::Update(
                                        args,
                                    )),
                                    portfolio_id: None,
                                    active_only: false,
                                    json: false,
                                },
                            ),
                        },
                        config,
                        sessions,
                    )
                    .expect("update acknowledgement");
                    let (kind, instrument_field, instrument) = if crypto {
                        ("crypto", "ticker", "BTC")
                    } else {
                        ("security", "isin", "US0378331005")
                    };
                    assert_eq!(
                        payload["result"],
                        json!({
                            "action": "update", "kind": kind, "alert_id": "alert-1",
                            instrument_field: instrument, "price": price, "updated": true,
                        })
                    );
                    assert_eq!(payload["portfolio_id"], "portfolio-1");
                    assert_eq!(payload["resolution"]["portfolio"], "explicit");
                    security.assert();
                    crypto_lookup.assert();
                    mutation.assert();
                });
            }
        }
    }
}

#[test]
fn price_alert_update_rejects_invalid_prices_and_blank_ids_before_lookup() {
    with_session(|server, config, sessions| {
        let no_requests = server.mock("POST", "/").expect(0).create();
        for price in [
            "", " ", "0", "0.000", "-1", "1e2", "NaN", "inf", "1,25", ".", "1.2.3",
        ] {
            let mut args = update_args();
            args.price = price.into();
            let error = execute_broker_price_alert_update(args, config, sessions).expect_err(price);
            assert_eq!(classify_error(&error).code, "broker_input_invalid");
            assert!(error.to_string().contains("price"));
        }
        let mut args = update_args();
        args.alert_id = " ".into();
        let error =
            execute_broker_price_alert_update(args, config, sessions).expect_err("blank id");
        assert_eq!(classify_error(&error).code, "broker_input_invalid");
        assert!(error.to_string().contains("alert_id"));
        no_requests.assert();
    });
}

#[test]
fn price_alert_update_rejects_unknown_id_without_mutation() {
    with_session(|server, config, sessions| {
        let (security, crypto_lookup) = mock_lookups(server, false, false, false);
        let no_mutation = server
            .mock("POST", "/")
            .match_body(Matcher::Regex("mutation ".into()))
            .expect(0)
            .create();
        let error = execute_broker_price_alert_update(update_args(), config, sessions)
            .expect_err("unknown id");
        assert_eq!(classify_error(&error).code, "broker_input_invalid");
        assert!(
            error
                .to_string()
                .contains("was not found in the active portfolio")
        );
        security.assert();
        crypto_lookup.assert();
        no_mutation.assert();
    });
}

#[test]
fn price_alert_update_blocks_mutation_in_local_read_only_mode_for_both_kinds() {
    for crypto in [false, true] {
        with_session(|server, config, sessions| {
            let mut stored = sessions.load_required_active().expect("session");
            stored.mode = Some(crate::session::SessionMode::LocalReadOnly);
            sessions.save_active(&stored).expect("read-only session");
            let (security, crypto_lookup) = mock_lookups(server, crypto, false, true);
            let no_mutation = server
                .mock("POST", "/")
                .match_body(Matcher::Regex("mutation ".into()))
                .expect(0)
                .create();
            let error = execute_broker_price_alert_update(update_args(), config, sessions)
                .expect_err("read-only protection");
            assert_eq!(classify_error(&error).code, "local_read_only");
            assert_eq!(
                sessions.load_required_active().expect("unchanged session"),
                stored
            );
            security.assert();
            crypto_lookup.assert();
            no_mutation.assert();
        });
    }
}

#[test]
fn price_alert_update_preserves_backend_failure_and_invalid_response_conventions() {
    for crypto in [false, true] {
        let (_, field, _) = mutation_details(crypto);
        for (status, response, code) in [
            (503, json!({}), "backend_http_error"),
            (
                200,
                json!({"data": {field: {"id": "portfolio-1"}}, "errors": [{"message": "active alert limit reached", "extensions": {"code": "BAD_USER_INPUT"}}]}),
                "internal_error",
            ),
            (
                200,
                json!({"data": {field: null}}),
                "broker_response_invalid",
            ),
            (
                200,
                json!({"data": {field: {"id": " "}}}),
                "broker_response_invalid",
            ),
        ] {
            with_session(|server, config, sessions| {
                let (security, crypto_lookup) = mock_lookups(server, crypto, false, true);
                let (operation, _, query) = mutation_details(crypto);
                let mutation = server
                    .mock("POST", "/")
                    .match_body(Matcher::PartialJson(
                        json!({"operation_name": operation, "query": query}),
                    ))
                    .with_status(status)
                    .with_header("content-type", "application/json")
                    .with_body(response.to_string())
                    .expect(1)
                    .create();
                let error = execute_broker_price_alert_update(update_args(), config, sessions)
                    .expect_err("mutation failure");
                assert_eq!(classify_error(&error).code, code);
                security.assert();
                crypto_lookup.assert();
                mutation.assert();
            });
        }
    }
}

#[test]
fn price_alert_update_uses_saved_portfolio_selection() {
    with_session(|server, config, sessions| {
        crate::broker_context::save_context(crate::broker_context::BrokerContext {
            account_id: "person-1".into(),
            portfolio_id: Some("portfolio-1".into()),
        })
        .expect("save context");
        let (security, crypto_lookup) = mock_lookups(server, false, true, true);
        let mutation = server.mock("POST", "/")
            .match_body(Matcher::PartialJson(json!({"operation_name": "BrokerUpdatePriceAlert", "variables": {"portfolioId": "portfolio-1"}})))
            .with_header("content-type", "application/json")
            .with_body(json!({"data": {"updatePriceAlert": {"id": "portfolio-1"}}}).to_string())
            .expect(1).create();
        let mut args = update_args();
        args.portfolio_id = None;
        let payload =
            execute_broker_price_alert_update(args, config, sessions).expect("saved selection");
        assert_eq!(payload["portfolio_id"], "portfolio-1");
        assert_eq!(payload["resolution"]["portfolio"], "selected_context");
        security.assert();
        crypto_lookup.assert();
        mutation.assert();
    });
}
