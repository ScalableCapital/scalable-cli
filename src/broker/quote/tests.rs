use super::*;
use crate::broker::http_test_support::*;
use crate::cli::BrokerQuoteArgs;
use crate::machine::classify_error;
use mockito::{Matcher, Server};

fn broker_input(include_year_to_date: bool) -> BrokerInput {
    BrokerInput::new("acc-1", "port-1", include_year_to_date).expect("input")
}

fn sample_quote_args() -> BrokerQuoteArgs {
    BrokerQuoteArgs {
        portfolio_id: Some("portfolio-1".to_string()),
        isin: "US0378331005".to_string(),
        include_year_to_date: true,
        quote_source: None,
        json: true,
    }
}

#[test]
fn execute_broker_quote_accepts_derivative_isin() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let mut server = Server::new();
    let _channel_guard = TestChannelGuard::for_server(&server);
    let _cfg_guard = EnvGuard::set("SC_CONFIG_DIR", tmp.path().to_string_lossy().to_string());
    let config = sample_config();
    ensure_runtime_dpop_key(&config);
    let mut session_manager = SessionManager::new(&config).expect("session manager");
    session_manager
        .save_active(&sample_stored_session(crate::channel::current_env()))
        .expect("save session");
    let expected_auth_header = expected_authorization_header();

    let quote_mock = server
        .mock("POST", "/")
        .match_header("authorization", expected_auth_header)
        .match_body(Matcher::Regex("BrokerQuote".to_string()))
        .match_body(Matcher::PartialJson(json!({
            "variables": {
                "accountId": "person-1",
                "portfolioId": "portfolio-1",
                "includeYearToDate": false,
                "isin": "DE000HSBC121"
            }
        })))
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(
            r#"{
                "data": {
                    "financialInstrument": {"isin": "DE000HSBC121"},
                    "account": {
                        "brokerPortfolio": {
                            "security": {
                                "id": "security-derivative-1",
                                "isin": "DE000HSBC121",
                                "name": "Apple Turbo Long",
                                "type": "WARRANT",
                                "quoteTick": {
                                    "venue": "MUNC",
                                    "id": "tick-1",
                                    "midPrice": 12.34,
                                    "bidPrice": 12.30,
                                    "askPrice": 12.38,
                                    "currency": "EUR",
                                    "timestampUtc": {
                                        "time": "2026-03-11T08:00:00Z"
                                    },
                                    "isOutdated": false,
                                    "performanceDate": {
                                        "date": "2026-03-11"
                                    },
                                    "performancesByTimeframe": []
                                }
                            }
                        }
                    }
                }
            }"#,
        )
        .create();

    let payload = execute_broker_quote(
        crate::cli::BrokerQuoteArgs {
            portfolio_id: Some("portfolio-1".to_string()),
            isin: "DE000HSBC121".to_string(),
            include_year_to_date: false,
            quote_source: None,
            json: true,
        },
        &config,
        &mut session_manager,
    )
    .expect("quote payload");

    assert_eq!(
        payload.pointer("/result/isin").and_then(Value::as_str),
        Some("DE000HSBC121")
    );
    assert_eq!(
        payload
            .pointer("/result/security_type")
            .and_then(Value::as_str),
        Some("WARRANT")
    );
    quote_mock.assert();
}

#[test]
fn execute_broker_quote_rejects_invalid_isin_before_network() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let server = Server::new();
    let _channel_guard = TestChannelGuard::for_server(&server);
    let _cfg_guard = EnvGuard::set("SC_CONFIG_DIR", tmp.path().to_string_lossy().to_string());
    let config = sample_config();
    ensure_runtime_dpop_key(&config);
    let mut session_manager = SessionManager::new(&config).expect("session manager");
    session_manager
        .save_active(&sample_stored_session(crate::channel::current_env()))
        .expect("save session");

    let mut args = sample_quote_args();
    args.isin = "US0378331006".to_string();

    let err = execute_broker_quote(args, &config, &mut session_manager)
        .expect_err("invalid isin should fail locally");
    assert!(err.to_string().contains("field 'isin'"));
    assert!(err.to_string().contains("valid ISIN"));
}

#[test]
fn execute_broker_quote_happy_path_wraps_quote_in_resolution_envelope() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let mut server = Server::new();
    let _channel_guard = TestChannelGuard::for_server(&server);
    let _cfg_guard = EnvGuard::set("SC_CONFIG_DIR", tmp.path().to_string_lossy().to_string());
    let config = sample_config();
    ensure_runtime_dpop_key(&config);
    let mut session_manager = SessionManager::new(&config).expect("session manager");
    session_manager
        .save_active(&sample_stored_session(crate::channel::current_env()))
        .expect("save session");
    let expected_auth_header = expected_authorization_header();

    let quote_mock = server
        .mock("POST", "/")
        .match_header("authorization", expected_auth_header)
        .match_body(Matcher::Regex("BrokerQuote".to_string()))
        .match_body(Matcher::PartialJson(json!({
            "variables": {
                "accountId": "person-1",
                "portfolioId": "portfolio-1",
                "isin": "US0378331005",
                "includeYearToDate": true,
                "quoteSource": "CONSOLIDATED"
            }
        })))
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(
            r#"{
                "data": {
                    "financialInstrument": {"isin": "US0378331005"},
                    "account": {
                        "brokerPortfolio": {
                            "security": {
                                "id": "security-1",
                                "isin": "US0378331005",
                                "name": "Apple",
                                "type": "EQ",
                                "quoteTick": {
                                    "venue": "MUNC",
                                    "id": "tick-1",
                                    "isin": "US0378331005",
                                    "midPrice": 201.1,
                                    "currency": "USD",
                                    "bidPrice": 201.0,
                                    "askPrice": 201.2,
                                    "isOutdated": false,
                                    "timestampUtc": {
                                        "time": "2026-03-11T08:00:00Z"
                                    },
                                    "performanceDate": {
                                        "date": "2026-03-11"
                                    },
                                    "performancesByTimeframe": [
                                        {
                                            "timeframe": "ONE_DAY",
                                            "performance": 0.01,
                                            "simpleAbsoluteReturn": 2.0
                                        }
                                    ]
                                }
                            }
                        }
                    }
                }
            }"#,
        )
        .create();

    let payload = execute_broker_quote(sample_quote_args(), &config, &mut session_manager)
        .expect("quote payload");

    assert_eq!(
        payload,
        json!({
            "account_id": "person-1",
            "portfolio_id": "portfolio-1",
            "resolution": {"account": "auto_session_person_id", "portfolio": "explicit"},
            "result": {
                "account_id": "person-1", "portfolio_id": "portfolio-1",
                "isin": "US0378331005", "security_id": "security-1", "name": "Apple",
                "security_type": "EQ", "requested_quote_source": "CONSOLIDATED",
                "quote_tick_id": "tick-1", "quote_venue": "MUNC", "quote_mid_price": 201.1,
                "quote_bid_price": 201.0, "quote_ask_price": 201.2, "quote_currency": "USD",
                "quote_is_outdated": false, "quote_timestamp_utc": "2026-03-11T08:00:00Z",
                "quote_performance_date": "2026-03-11",
                "quote_performances": [{"timeframe": "ONE_DAY", "performance": 0.01, "simple_absolute_return": 2.0}]
            }
        })
    );
    quote_mock.assert();
}

#[test]
fn execute_broker_quote_rejects_checksum_valid_unknown_isin() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let mut server = Server::new();
    let _channel_guard = TestChannelGuard::for_server(&server);
    let _cfg_guard = EnvGuard::set("SC_CONFIG_DIR", tmp.path().to_string_lossy().to_string());
    let config = sample_config();
    ensure_runtime_dpop_key(&config);
    let mut session_manager = SessionManager::new(&config).expect("session manager");
    session_manager
        .save_active(&sample_stored_session(crate::channel::current_env()))
        .expect("save session");
    let expected_auth_header = expected_authorization_header();

    let quote_mock = server
        .mock("POST", "/")
        .match_header("authorization", expected_auth_header)
        .match_body(Matcher::Regex("BrokerQuote".to_string()))
        .match_body(Matcher::PartialJson(json!({
            "variables": {
                "accountId": "person-1",
                "portfolioId": "portfolio-1",
                "isin": "US98765432Z8",
                "includeYearToDate": false
            }
        })))
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(
            r#"{
                "data": {
                    "financialInstrument": null,
                    "account": {
                        "brokerPortfolio": {
                            "security": {
                                "id": "US98765432Z8",
                                "isin": "US98765432Z8",
                                "name": "US98765432Z8",
                                "type": "STOCK",
                                "quoteTick": null
                            }
                        }
                    }
                }
            }"#,
        )
        .create();

    let err = execute_broker_quote(
        BrokerQuoteArgs {
            portfolio_id: Some("portfolio-1".to_string()),
            isin: "US98765432Z8".to_string(),
            include_year_to_date: false,
            quote_source: None,
            json: true,
        },
        &config,
        &mut session_manager,
    )
    .expect_err("unknown instrument must fail");

    let classified = classify_error(&err);
    assert_eq!(classified.code, "broker_instrument_not_found");
    assert_eq!(classified.exit_code, 10);
    assert_eq!(crate::machine::print_error("broker.quote", &err), 10);
    assert_eq!(crate::machine::print_human_error(&err), 10);
    quote_mock.assert();
}

#[test]
fn project_broker_quote_response_maps_quote_fields() {
    let input = broker_input(true);
    let response = json!({
        "financialInstrument": {"isin": "US0378331005"},
        "account": {
            "brokerPortfolio": {
                "security": {
                    "id": "security-1",
                    "isin": "US0378331005",
                    "name": "Apple",
                    "type": "STOCK",
                    "quoteTick": {
                        "venue": "MUNC",
                        "id": "tick-1",
                        "midPrice": 201.1,
                        "bidPrice": 201.0,
                        "askPrice": 201.2,
                        "currency": "USD",
                        "timestampUtc": {
                            "time": "2026-03-11T08:00:00Z"
                        },
                        "isOutdated": false,
                        "performanceDate": {
                            "date": "2026-03-11"
                        },
                        "performancesByTimeframe": [
                            {
                                "timeframe": "SINCE_BUY",
                                "performance": 0.15,
                                "simpleAbsoluteReturn": 30.0
                            },
                            {
                                "timeframe": "ONE_WEEK",
                                "performance": 0.02,
                                "simpleAbsoluteReturn": 4.0
                            },
                            {
                                "timeframe": "ONE_DAY",
                                "performance": 0.01,
                                "simpleAbsoluteReturn": 2.0
                            }
                        ]
                    }
                }
            }
        }
    });

    let projected =
        project_broker_quote_response(&input, "US0378331005", &response).expect("project");
    assert_eq!(projected["security_id"], "security-1");
    assert_eq!(projected["isin"], "US0378331005");
    assert_eq!(projected["name"], "Apple");
    assert_eq!(projected["quote_tick_id"], "tick-1");
    assert_eq!(projected["quote_mid_price"], 201.1);
    assert_eq!(projected["quote_bid_price"], 201.0);
    assert_eq!(projected["quote_ask_price"], 201.2);
    assert_eq!(projected["quote_currency"], "USD");
    assert_eq!(projected["quote_timestamp_utc"], "2026-03-11T08:00:00Z");
    assert_eq!(projected["quote_performance_date"], "2026-03-11");
    assert_eq!(projected["quote_performances"][0]["timeframe"], "ONE_DAY");
    assert_eq!(projected["quote_performances"][1]["timeframe"], "ONE_WEEK");
    assert_eq!(
        projected["quote_performances"][2],
        json!({
            "timeframe": "SINCE_BUY", "performance": 0.15, "simple_absolute_return": 30.0
        })
    );
}

#[test]
fn project_broker_quote_response_requires_matching_returned_isin() {
    let input = broker_input(false);
    let response = json!({
        "financialInstrument": {"isin": "US0378331005"},
        "account": {
            "brokerPortfolio": {
                "security": {
                    "isin": "DE0007100000",
                    "quoteTick": {}
                }
            }
        }
    });

    let err = project_broker_quote_response(&input, "US0378331005", &response).unwrap_err();
    assert!(
        err.to_string()
            .contains("does not match returned security isin")
    );
}

#[test]
fn project_broker_quote_response_requires_security_node() {
    let input = broker_input(false);
    let response = json!({
        "financialInstrument": {"isin": "US0378331005"},
        "account": {
            "brokerPortfolio": {}
        }
    });

    let err = project_broker_quote_response(&input, "US0378331005", &response).unwrap_err();
    assert!(err.to_string().contains("account.brokerPortfolio.security"));
}

#[test]
fn broker_quote_variables_reject_blank_isin() {
    let err = broker_quote_variables(&broker_input(false), "  ").unwrap_err();
    assert!(err.to_string().contains("field 'isin'"));
}

#[test]
fn broker_quote_variables_reject_invalid_isin_checksum() {
    let err = broker_quote_variables(&broker_input(false), "US0378331006").unwrap_err();
    assert!(err.to_string().contains("field 'isin'"));
    assert!(err.to_string().contains("valid ISIN"));
}

#[test]
fn broker_quote_variables_reject_non_isin_shape() {
    let err = broker_quote_variables(&broker_input(false), "000000000000").unwrap_err();
    assert!(err.to_string().contains("field 'isin'"));
    assert!(err.to_string().contains("valid ISIN"));
}

#[test]
fn broker_quote_variables_normalize_lowercase_isin() {
    let vars = broker_quote_variables(&broker_input(false), "us0378331005").expect("vars");
    assert_eq!(vars["isin"], "US0378331005");
}

#[test]
fn broker_quote_query_contains_app_parity_identity_and_tick_fields() {
    for required in [
        "financialInstrument(isin: $isin)",
        "security(isin: $isin)",
        "id",
        "bidPrice",
        "askPrice",
        "timestampUtc",
        "performancesByTimeframe",
        "simpleAbsoluteReturn",
    ] {
        assert!(
            BROKER_QUOTE_QUERY.contains(required),
            "quote query should contain {required}"
        );
    }
    assert!(
        !BROKER_QUOTE_QUERY.contains("\n          time\n"),
        "quote query should not request deprecated QuoteTick.time"
    );
}

fn quote_response(isin: &str) -> Value {
    json!({
        "financialInstrument": {"isin": isin},
        "account": {"brokerPortfolio": {"security": {
            "id": isin, "isin": isin, "name": isin, "type": "STOCK", "quoteTick": null
        }}}
    })
}

#[test]
fn known_instrument_with_placeholder_like_metadata_and_no_quote_still_succeeds() {
    let response = quote_response("US0378331005");
    let projected = project_broker_quote_response(&broker_input(false), "US0378331005", &response)
        .expect("known instrument without a quote");
    assert_eq!(projected["name"], "US0378331005");
    assert_eq!(projected["security_id"], "US0378331005");
    assert_eq!(projected["security_type"], "STOCK");
    assert!(projected["quote_mid_price"].is_null());
    assert!(projected["quote_tick_id"].is_null());
    assert_eq!(projected["quote_performances"], json!([]));
}

#[test]
fn malformed_or_mismatched_instrument_lookup_is_a_response_error() {
    for instrument in [
        None,
        Some(json!({})),
        Some(json!([])),
        Some(json!(false)),
        Some(json!("US0378331005")),
        Some(json!({"isin": null})),
        Some(json!({"isin": 123})),
        Some(json!({"isin": ""})),
        Some(json!({"isin": "US98765432Z8"})),
    ] {
        let mut response = quote_response("US0378331005");
        match instrument {
            Some(value) => response["financialInstrument"] = value,
            None => {
                response
                    .as_object_mut()
                    .unwrap()
                    .remove("financialInstrument");
            }
        }
        let err = project_broker_quote_response(&broker_input(false), "US0378331005", &response)
            .expect_err("lookup must have a matching identity or explicit null");
        assert_eq!(
            classify_error(&err).code,
            "broker_response_invalid",
            "{response}"
        );
        assert_eq!(classify_error(&err).exit_code, 30);
    }
}

#[test]
fn invalid_portfolio_data_does_not_become_not_found() {
    for security in [
        Value::Null,
        json!([]),
        json!({}),
        json!({"isin": "US0378331005", "quoteTick": null}),
        json!({"isin": "US98765432Z8", "quoteTick": []}),
        json!({"isin": "US98765432Z8", "quoteTick": "invalid"}),
        json!({"isin": "US98765432Z8"}),
        json!({"isin": "US98765432Z8", "quoteTick": {"venue": "XXXX", "midPrice": 10}}),
        json!({"isin": "US98765432Z8", "quoteTick": {"isin": "US0378331005"}}),
    ] {
        let response = json!({
            "financialInstrument": null,
            "account": {"brokerPortfolio": {"security": security}}
        });
        let err = project_broker_quote_response(&broker_input(false), "US98765432Z8", &response)
            .expect_err("invalid portfolio data");
        assert_eq!(
            classify_error(&err).code,
            "broker_response_invalid",
            "{response}"
        );
    }
}

#[test]
fn execute_broker_quote_preserves_lookup_failures() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let mut server = Server::new();
    let _channel_guard = TestChannelGuard::for_server(&server);
    let _cfg_guard = EnvGuard::set("SC_CONFIG_DIR", tmp.path().to_string_lossy().to_string());
    let config = sample_config();
    ensure_runtime_dpop_key(&config);
    let mut session_manager = SessionManager::new(&config).expect("session manager");
    session_manager
        .save_active(&sample_stored_session(crate::channel::current_env()))
        .expect("save session");

    let mut partial_data = quote_response("US98765432Z8");
    partial_data["financialInstrument"] = Value::Null;
    for (status, body, expected_code) in [
        (503, "unavailable".to_string(), "backend_http_error"),
        (200, "{".to_string(), "internal_error"),
        (200, json!({"data": null}).to_string(), "internal_error"),
        (
            200,
            json!({"data": {}}).to_string(),
            "broker_response_invalid",
        ),
        (
            200,
            json!({"data": partial_data, "errors": [{
                "message": "lookup failed", "path": ["financialInstrument"],
                "extensions": {"code": "INTERNAL_SERVER_ERROR"}
            }]})
            .to_string(),
            "backend_graphql_error",
        ),
    ] {
        let mock = server
            .mock("POST", "/")
            .match_body(Matcher::PartialJson(
                json!({"operation_name": "BrokerQuote"}),
            ))
            .with_status(status)
            .with_header("content-type", "application/json")
            .with_body(body)
            .create();
        let err = execute_broker_quote(
            BrokerQuoteArgs {
                isin: "US98765432Z8".into(),
                ..sample_quote_args()
            },
            &config,
            &mut session_manager,
        )
        .expect_err("lookup failure");
        let classified = classify_error(&err);
        assert_eq!(classified.code, expected_code, "{err}");
        assert_ne!(classified.exit_code, 0);
        mock.assert();
    }
}

#[test]
fn execute_broker_quote_preserves_sources_and_context_resolution() {
    use crate::broker_context::{BrokerContext, save_context};
    use crate::quote_source::QuoteSource;

    let tmp = tempfile::tempdir().expect("tempdir");
    let mut server = Server::new();
    let _channel_guard = TestChannelGuard::for_server(&server);
    let _cfg_guard = EnvGuard::set("SC_CONFIG_DIR", tmp.path().to_string_lossy().to_string());
    let config = sample_config();
    ensure_runtime_dpop_key(&config);
    let mut session_manager = SessionManager::new(&config).expect("session manager");
    session_manager
        .save_active(&sample_stored_session(crate::channel::current_env()))
        .expect("save session");

    for (source, venue, explicit, selected) in [
        (QuoteSource::Consolidated, "MUNC", true, false),
        (QuoteSource::Munc, "MUNC", false, true),
        (QuoteSource::Seix, "SEIX", true, true),
        (QuoteSource::Xves, "XVES", false, false),
    ] {
        let account_id = if selected {
            "selected-account"
        } else {
            "person-1"
        };
        let portfolio_id = if explicit {
            "explicit-portfolio"
        } else if selected {
            "selected-portfolio"
        } else {
            "discovered-portfolio"
        };
        if selected {
            save_context(BrokerContext {
                account_id: account_id.into(),
                portfolio_id: Some("selected-portfolio".into()),
            })
            .expect("save context");
        } else {
            crate::broker_context::delete_context().expect("clear context");
        }
        let discovery_mock = if !explicit && !selected {
            Some(
                server
                    .mock("POST", "/")
                    .match_body(Matcher::PartialJson(
                        json!({"operation_name": "ResolveBrokerIds"}),
                    ))
                    .with_body(
                        json!({"data": {"account": {"id": account_id, "brokerPortfolios": [
                            {"id": portfolio_id, "configuration": "SINGLE"}
                        ]}}})
                        .to_string(),
                    )
                    .create(),
            )
        } else {
            None
        };
        let mut response = quote_response("US0378331005");
        response["account"]["brokerPortfolio"]["security"]["quoteTick"] = json!({
            "isin": "US0378331005", "venue": venue, "midPrice": 201.1,
            "performancesByTimeframe": [{"timeframe": "SINCE_BUY", "performance": 0.15, "simpleAbsoluteReturn": 30.0}]
        });
        let quote_mock = server.mock("POST", "/")
            .match_body(Matcher::PartialJson(json!({
                "operation_name": "BrokerQuote", "query": BROKER_QUOTE_QUERY,
                "variables": {"isin": "US0378331005", "accountId": account_id,
                    "portfolioId": portfolio_id, "quoteSource": source.as_graphql(), "includeYearToDate": true}
            })))
            .with_body(json!({"data": response}).to_string()).create();
        let payload = execute_broker_quote(
            BrokerQuoteArgs {
                portfolio_id: explicit.then(|| portfolio_id.to_string()),
                isin: " us0378331005 ".into(),
                quote_source: Some(source),
                ..sample_quote_args()
            },
            &config,
            &mut session_manager,
        )
        .expect("portfolio quote");
        assert_eq!(payload["account_id"], account_id);
        assert_eq!(payload["portfolio_id"], portfolio_id);
        assert_eq!(
            payload["resolution"]["account"],
            if selected {
                "selected_context"
            } else if explicit {
                "auto_session_person_id"
            } else {
                "auto_resolve"
            }
        );
        assert_eq!(
            payload["resolution"]["portfolio"],
            if explicit {
                "explicit"
            } else if selected {
                "selected_context"
            } else {
                "auto_resolve"
            }
        );
        assert_eq!(
            payload["result"]["requested_quote_source"],
            source.as_graphql()
        );
        assert_eq!(payload["result"]["quote_venue"], venue);
        assert_eq!(payload["result"]["quote_mid_price"], 201.1);
        assert_eq!(
            payload["result"]["quote_performances"],
            json!([{
                "timeframe": "SINCE_BUY", "performance": 0.15, "simple_absolute_return": 30.0
            }])
        );
        quote_mock.assert();
        if let Some(mock) = discovery_mock {
            mock.assert();
        }
    }
}
