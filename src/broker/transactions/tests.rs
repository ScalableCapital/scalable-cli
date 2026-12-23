use super::*;
use graphql_parser::query::parse_query;

fn broker_input(include_year_to_date: bool) -> BrokerInput {
    BrokerInput::new("acc-1", "port-1", include_year_to_date).expect("input")
}

fn unfiltered() -> NormalizedBrokerTransactionsQueryInput {
    normalize_broker_transactions_query_input(
        20,
        None,
        None,
        &[],
        &[],
        None,
        None,
        None,
        None,
        None,
        false,
    )
    .expect("normalized")
}

#[test]
fn broker_transactions_variables_map_input() {
    let normalized = normalize_broker_transactions_query_input(
        50,
        Some("cursor-1"),
        Some("crypto-cursor-1"),
        &["buy".to_string(), "reinvestmentDistribution".to_string()],
        &["filled".to_string(), "settled".to_string()],
        Some("apple"),
        Some("2026-03-01T00:00:00Z"),
        Some("2026-03-10T23:59:59Z"),
        Some("US0378331005"),
        Some(" btc "),
        true,
    )
    .expect("normalized");
    let vars = broker_transactions_variables_from_normalized(&broker_input(false), &normalized);
    assert_eq!(vars["accountId"], "acc-1");
    assert_eq!(vars["portfolioId"], "port-1");
    assert_eq!(vars["brokerInput"]["pageSize"], 50);
    assert_eq!(vars["brokerInput"]["cursor"], "cursor-1");
    assert_eq!(vars["brokerInput"]["type"][0], "BUY");
    assert_eq!(vars["brokerInput"]["type"][1], "REINVESTMENT_DISTRIBUTION");
    assert_eq!(vars["brokerInput"]["status"][0], "FILLED");
    assert_eq!(vars["brokerInput"]["status"][1], "SETTLED");
    assert_eq!(vars["brokerInput"]["searchTerm"], "apple");
    assert_eq!(vars["brokerInput"]["isin"], "US0378331005");
    assert_eq!(vars["brokerInput"]["fromTime"], 1772323200_i64);
    assert_eq!(vars["brokerInput"]["toTime"], 1773187199_i64);
    assert_eq!(vars["brokerInput"]["includeReinvestmentSubtypes"], true);
    assert_eq!(vars["cryptoInput"]["cursor"], "crypto-cursor-1");
    assert_eq!(vars["cryptoInput"]["coin"], "BTC");
    assert_eq!(vars["cryptoInput"]["type"][0], "BUY");
    assert!(vars["cryptoInput"].get("isin").is_none());
}

#[test]
fn broker_transactions_type_filters_are_scoped_to_each_backend() {
    for (transaction_type, supports_crypto) in [
        ("BUY", true),
        ("SELL", true),
        ("SAVINGS_PLAN", true),
        ("DEPOSIT", false),
        ("WITHDRAWAL", false),
        ("DISTRIBUTION", false),
        ("FEE", false),
        ("INTEREST", false),
        ("TAX", false),
        ("TAX_RETURN", false),
        ("SWAP_IN", false),
        ("SWAP_OUT", false),
        ("TRANSFER_IN", true),
        ("TRANSFER_OUT", true),
        ("CURRENCY_SWITCH_BUY", true),
        ("CURRENCY_SWITCH_SELL", true),
        ("CASH_TRANSFER_IN", false),
        ("CASH_TRANSFER_OUT", false),
        ("POCKET_MONEY", false),
        ("REINVESTMENT", false),
        ("REINVESTMENT_DISTRIBUTION", false),
        ("REINVESTMENT_POCKET_MONEY", false),
    ] {
        let mut normalized = unfiltered();
        normalized.type_filter = Some(vec![transaction_type.to_string()]);
        let variables =
            broker_transactions_variables_from_normalized(&broker_input(false), &normalized);
        assert_eq!(variables["brokerInput"]["type"], json!([transaction_type]));
        assert_eq!(variables["includeSecurities"], true);
        assert_eq!(
            variables["includeCrypto"], supports_crypto,
            "{transaction_type}"
        );
        assert_eq!(
            variables["cryptoInput"]["type"],
            if supports_crypto {
                json!([transaction_type])
            } else {
                json!([])
            },
            "{transaction_type}"
        );
    }

    let normalized = normalize_broker_transactions_query_input(
        20,
        None,
        None,
        &[
            " distribution ".to_string(),
            "buy".to_string(),
            "reinvestmentDistribution".to_string(),
            "BUY".to_string(),
        ],
        &[],
        None,
        None,
        None,
        None,
        None,
        true,
    )
    .expect("normalized");
    let variables =
        broker_transactions_variables_from_normalized(&broker_input(false), &normalized);
    assert_eq!(
        variables["brokerInput"]["type"],
        json!(["BUY", "DISTRIBUTION", "REINVESTMENT_DISTRIBUTION"])
    );
    assert_eq!(variables["cryptoInput"]["type"], json!(["BUY"]));
    assert_eq!(variables["includeCrypto"], true);
    assert_eq!(
        variables["cryptoInput"]["includeReinvestmentSubtypes"],
        true
    );

    let variables =
        broker_transactions_variables_from_normalized(&broker_input(false), &unfiltered());
    assert_eq!(variables["brokerInput"]["type"], Value::Null);
    assert_eq!(variables["cryptoInput"]["type"], Value::Null);
    assert_eq!(variables["includeCrypto"], true);
}

#[test]
fn broker_transactions_status_filters_are_scoped_to_each_backend() {
    for (statuses, expected_broker, expected_crypto, include_crypto) in [
        (vec![" created "], json!(["CREATED"]), json!([]), false),
        (
            vec!["created", "requested", "filled"],
            json!(["CREATED", "FILLED", "REQUESTED"]),
            json!(["FILLED", "REQUESTED"]),
            true,
        ),
        (
            vec![
                "REQUESTED",
                "PENDING",
                "PARTIAL_FILLED",
                "FILLED",
                "SETTLED",
                "CANCELLED",
                "CANCEL_REQUESTED",
                "EXPIRED",
                "REJECTED",
                "CONFIRMED",
            ],
            json!([
                "CANCELLED",
                "CANCEL_REQUESTED",
                "CONFIRMED",
                "EXPIRED",
                "FILLED",
                "PARTIAL_FILLED",
                "PENDING",
                "REJECTED",
                "REQUESTED",
                "SETTLED"
            ]),
            json!([
                "CANCELLED",
                "CANCEL_REQUESTED",
                "CONFIRMED",
                "EXPIRED",
                "FILLED",
                "PARTIAL_FILLED",
                "PENDING",
                "REJECTED",
                "REQUESTED",
                "SETTLED"
            ]),
            true,
        ),
        (vec![], Value::Null, Value::Null, true),
    ] {
        let statuses: Vec<_> = statuses.into_iter().map(str::to_string).collect();
        let normalized = normalize_broker_transactions_query_input(
            1,
            Some("securities-page"),
            Some("crypto-page"),
            &[],
            &statuses,
            None,
            None,
            None,
            None,
            None,
            false,
        )
        .expect("normalized");
        let variables =
            broker_transactions_variables_from_normalized(&broker_input(false), &normalized);
        assert_eq!(variables["brokerInput"]["status"], expected_broker);
        assert_eq!(variables["cryptoInput"]["status"], expected_crypto);
        assert_eq!(variables["includeCrypto"], include_crypto);
        assert_eq!(variables["brokerInput"]["pageSize"], 1);
        assert_eq!(variables["cryptoInput"]["pageSize"], 1);
        assert_eq!(variables["brokerInput"]["cursor"], "securities-page");
        assert_eq!(variables["cryptoInput"]["cursor"], "crypto-page");
    }
}

#[test]
fn broker_transactions_query_conditionally_fetches_each_stream() {
    use graphql_parser::query::{Definition, OperationDefinition, Selection, Value as QueryValue};
    let document = parse_query::<&str>(BROKER_TRANSACTIONS_QUERY).expect("valid query");
    let Definition::Operation(OperationDefinition::Query(query)) = &document.definitions[0] else {
        panic!("expected query");
    };
    let mut selection_set = &query.selection_set;
    for name in ["account", "brokerPortfolio"] {
        let field = selection_set
            .items
            .iter()
            .find_map(|selection| match selection {
                Selection::Field(field) if field.name == name => Some(field),
                _ => None,
            })
            .expect("field");
        selection_set = &field.selection_set;
    }
    for name in ["moreTransactions", "crypto"] {
        let field = selection_set
            .items
            .iter()
            .find_map(|selection| match selection {
                Selection::Field(field) if field.name == name => Some(field),
                _ => None,
            })
            .expect("transaction stream");
        let variable = if name == "crypto" {
            "includeCrypto"
        } else {
            "includeSecurities"
        };
        assert!(
            field
                .directives
                .iter()
                .any(|directive| directive.name == "include"
                    && directive.arguments == vec![("if", QueryValue::Variable(variable))])
        );
    }
}

#[test]
fn broker_transactions_variables_reject_invalid_range() {
    let err = normalize_broker_transactions_query_input(
        20,
        None,
        None,
        &[],
        &[],
        None,
        Some("2026-03-11T00:00:00Z"),
        Some("2026-03-10T00:00:00Z"),
        None,
        None,
        false,
    )
    .unwrap_err();
    assert!(err.to_string().contains("from_time"));
}

#[test]
fn broker_transactions_variables_reject_invalid_fractional_range_within_same_second() {
    let err = normalize_broker_transactions_query_input(
        20,
        None,
        None,
        &[],
        &[],
        None,
        Some("2026-01-01T00:00:00.900Z"),
        Some("2026-01-01T00:00:00.100Z"),
        None,
        None,
        false,
    )
    .unwrap_err();
    assert!(err.to_string().contains("from_time"));
}

#[test]
fn broker_transactions_variables_reject_page_size_above_max() {
    let err = normalize_broker_transactions_query_input(
        101,
        None,
        None,
        &[],
        &[],
        None,
        None,
        None,
        None,
        None,
        false,
    )
    .unwrap_err();
    assert!(err.to_string().contains("page_size"));
}

#[test]
fn broker_transactions_variables_reject_unsupported_type_filter() {
    let err = normalize_broker_transactions_query_input(
        20,
        None,
        None,
        &["CASH_TRANSACTION".to_string()],
        &[],
        None,
        None,
        None,
        None,
        None,
        false,
    )
    .unwrap_err();
    let message = err.to_string();
    assert!(message.contains("type_filter"));
    assert!(message.contains("CASH_TRANSACTION"));
    assert!(message.contains("not supported"));
    assert!(message.contains("BUY"));
}

#[test]
fn broker_transactions_variables_reject_unsupported_status_filter() {
    let err = normalize_broker_transactions_query_input(
        20,
        None,
        None,
        &[],
        &["DONE".to_string()],
        None,
        None,
        None,
        None,
        None,
        false,
    )
    .unwrap_err();
    let message = err.to_string();
    assert!(message.contains("status"));
    assert!(message.contains("DONE"));
    assert!(message.contains("not supported"));
    assert!(message.contains("FILLED"));
}

#[test]
fn broker_transactions_query_requests_independent_crypto_activity() {
    for required in [
        "$cryptoInput: CryptoTransactionInput!",
        "moreTransactions(input: $cryptoInput)",
        "CryptoSecurityTransactionSummary",
        "CryptoNonTradeSecurityTransactionSummary",
        "coinQuantity",
    ] {
        assert!(
            BROKER_TRANSACTIONS_QUERY.contains(required),
            "transactions query should contain {required}"
        );
    }
}

#[test]
fn project_broker_transactions_maps_variants_and_preserves_order() {
    let input = broker_input(false);
    let response = json!({
        "account": {
            "brokerPortfolio": {
                "moreTransactions": {
                    "cursor": "next-cursor",
                    "total": 7,
                    "transactions": [
                        {
                            "__typename": "BrokerCashTransactionSummary",
                            "id": "tx-1",
                            "currency": "EUR",
                            "type": "CASH_TRANSACTION",
                            "status": "SETTLED",
                            "isCancellation": false,
                            "lastEventDateTime": {"time":"2026-03-10T10:00:00Z"},
                            "description": "Deposit",
                            "custodian": "BAADER_BANK",
                            "relatedIsin": null,
                            "cashTransactionType": "DEPOSIT",
                            "amount": "100"
                        },
                        {
                            "__typename": "BrokerSecurityTransactionSummary",
                            "id": "tx-2",
                            "currency": "EUR",
                            "type": "SECURITY_TRANSACTION",
                            "status": "FILLED",
                            "isCancellation": false,
                            "lastEventDateTime": {"time":"2026-03-09T10:00:00Z"},
                            "description": "Buy",
                            "custodian": "BAADER_BANK",
                            "isin": "US0378331005",
                            "securityTransactionType": "SINGLE",
                            "quantity": "1.23",
                            "amount": "200",
                            "side": "BUY",
                            "limitPrice": null,
                            "stopPrice": null
                        },
                        {
                            "__typename": "FutureTransactionSummary",
                            "id": "tx-3",
                            "currency": "EUR",
                            "type": "CASH_TRANSACTION",
                            "status": "CREATED",
                            "isCancellation": false,
                            "lastEventDateTime": null,
                            "description": "Unknown variant",
                            "custodian": null
                        }
                    ]
                }
            }
        }
    });

    let projected =
        project_broker_transactions_response(&input, &response, &unfiltered()).expect("project");
    assert_eq!(projected["cursor"], "next-cursor");
    assert_eq!(projected["total"], 7);
    assert_eq!(projected["count"], 3);
    assert_eq!(projected["items"][0]["id"], "tx-1");
    assert_eq!(projected["items"][0]["cash_transaction_type"], "DEPOSIT");
    assert_eq!(projected["items"][1]["id"], "tx-2");
    assert_eq!(projected["items"][1]["security_transaction_type"], "SINGLE");
    assert_eq!(projected["items"][2]["id"], "tx-3");
    assert_eq!(projected["items"][2]["unknown_summary_type"], true);
    assert_eq!(projected["crypto"]["count"], 0);
    assert_eq!(projected["crypto"]["items"], json!([]));
}

#[test]
fn project_broker_transactions_maps_crypto_activity_and_pagination() {
    let input = broker_input(false);
    let response = json!({
        "account": {
            "brokerPortfolio": {
                "moreTransactions": {"cursor": null, "total": 0, "transactions": []},
                "crypto": {
                    "moreTransactions": {
                        "cursor": "crypto-next",
                        "total": 5,
                        "transactions": [
                            {
                                "__typename": "CryptoSecurityTransactionSummary",
                                "id": "crypto-1",
                                "currency": "EUR",
                                "type": "SECURITY_TRANSACTION",
                                "status": "FILLED",
                                "lastEventDateTime": {"time": "2026-03-11T10:00:00Z"},
                                "description": "Bitcoin buy",
                                "ticker": "BTC",
                                "securityTransactionType": "BUY",
                                "coinQuantity": "0.01",
                                "quantity": "1",
                                "amount": "500",
                                "side": "BUY"
                            },
                            {
                                "__typename": "CryptoNonTradeSecurityTransactionSummary",
                                "id": "crypto-2",
                                "currency": "EUR",
                                "type": "NON_TRADE_SECURITY_TRANSACTION",
                                "status": "SETTLED",
                                "lastEventDateTime": "2026-03-10T10:00:00Z",
                                "description": "Crypto transfer",
                                "nonTradeSecurityTransactionType": "TRANSFER_IN",
                                "coinQuantity": "0.02",
                                "quantity": "2",
                                "amount": "1000"
                            }
                        ]
                    }
                }
            }
        }
    });

    let projected =
        project_broker_transactions_response(&input, &response, &unfiltered()).expect("project");
    assert_eq!(projected["crypto"]["cursor"], "crypto-next");
    assert_eq!(projected["crypto"]["total"], 5);
    assert_eq!(projected["crypto"]["count"], 2);
    assert_eq!(projected["crypto"]["items"][0]["ticker"], "BTC");
    assert_eq!(projected["crypto"]["items"][0]["transaction_type"], "BUY");
    assert_eq!(projected["crypto"]["items"][0]["coin_quantity"], "0.01");
    assert_eq!(projected["crypto"]["items"][0]["quantity"], "1");
    assert_eq!(projected["crypto"]["items"][0]["status"], "FILLED");
    assert_eq!(projected["crypto"]["items"][0]["amount"], "500");
    assert_eq!(
        projected["crypto"]["items"][0]["last_event_datetime"],
        "2026-03-11T10:00:00Z"
    );
    assert_eq!(
        projected["crypto"]["items"][1]["transaction_type"],
        "TRANSFER_IN"
    );
    assert_eq!(projected["crypto"]["items"][1]["quantity"], "2");
    assert_eq!(projected["crypto"]["items"][1]["status"], "SETTLED");
    assert_eq!(projected["crypto"]["items"][1]["amount"], "1000");
    assert_eq!(
        projected["crypto"]["items"][1]["last_event_datetime"],
        "2026-03-10T10:00:00Z"
    );
}

#[test]
fn instrument_filters_select_only_the_matching_streams() {
    for (isin, ticker, statuses, securities, crypto) in [
        (None, None, vec![], true, true),
        (Some("US0378331005"), None, vec![], true, false),
        (None, Some(" btc "), vec![], false, true),
        (Some("US0378331005"), Some("BTC"), vec![], true, true),
        (Some("  "), Some("  "), vec![], true, true),
        (None, Some("BTC"), vec!["created"], false, false),
        (None, Some("BTC"), vec!["created", "filled"], false, true),
    ] {
        let statuses = statuses.into_iter().map(str::to_string).collect::<Vec<_>>();
        let normalized = normalize_broker_transactions_query_input(
            1,
            Some("securities-page"),
            Some("crypto-page"),
            &[],
            &statuses,
            None,
            None,
            None,
            isin,
            ticker,
            false,
        )
        .expect("normalized");
        let variables =
            broker_transactions_variables_from_normalized(&broker_input(false), &normalized);
        assert_eq!(variables["includeSecurities"], securities);
        assert_eq!(variables["includeCrypto"], crypto);
        assert_eq!(variables["brokerInput"]["cursor"], "securities-page");
        assert_eq!(variables["cryptoInput"]["cursor"], "crypto-page");
        if ticker.is_some_and(|value| !value.trim().is_empty()) {
            assert_eq!(variables["cryptoInput"]["coin"], "BTC");
        }
    }
}

#[test]
fn projection_requires_requested_securities_and_preserves_empty_selected_pages() {
    let input = broker_input(false);
    let omitted = json!({"account": {"brokerPortfolio": {}}});
    assert!(project_broker_transactions_response(&input, &omitted, &unfiltered()).is_err());
    let empty = json!({"account": {"brokerPortfolio": {
        "moreTransactions": {"transactions": [], "cursor": "next", "total": 12}
    }}});
    let projected =
        project_broker_transactions_response(&input, &empty, &unfiltered()).expect("empty page");
    assert_eq!(projected["items"], json!([]));
    assert_eq!(projected["count"], 0);
    assert_eq!(projected["total"], 12);
    assert_eq!(projected["cursor"], "next");
}

#[test]
fn malformed_portfolio_never_becomes_an_empty_history() {
    let input = broker_input(false);
    for portfolio in [
        Value::Null,
        json!([]),
        json!(false),
        json!(0),
        json!("unavailable"),
    ] {
        for (isin, ticker) in [
            (None, None),
            (Some("US0378331005"), None),
            (None, Some("BTC")),
        ] {
            let normalized = normalize_broker_transactions_query_input(
                20,
                None,
                None,
                &[],
                &[],
                None,
                None,
                None,
                isin,
                ticker,
                false,
            )
            .expect("normalized");
            let response = json!({"account": {"brokerPortfolio": portfolio}});
            let error = project_broker_transactions_response(&input, &response, &normalized)
                .expect_err("invalid portfolio must fail before empty-stream defaults");
            assert!(error.to_string().starts_with("Broker response invalid:"));
        }
    }
}

#[test]
fn transaction_time_ranges_compare_instants_before_epoch_truncation() {
    let normalize = |from, to| {
        normalize_broker_transactions_query_input(
            20,
            None,
            None,
            &[],
            &[],
            None,
            Some(from),
            Some(to),
            None,
            None,
            false,
        )
    };
    let normalized =
        normalize(" 1970-01-01T01:30:00.1+01:30 ", "1970-01-01t00:00:00.100z").unwrap();
    let variables =
        broker_transactions_variables_from_normalized(&broker_input(false), &normalized);
    assert_eq!(variables["brokerInput"]["fromTime"], 0);
    assert_eq!(variables["cryptoInput"]["toTime"], 0);
    assert!(
        normalize("1970-01-01T00:00:00.100001Z", "1970-01-01T00:00:00.1Z")
            .unwrap_err()
            .to_string()
            .contains("before or equal")
    );
    let normalized =
        normalize("1969-12-31T23:59:59.999999999Z", "2016-12-31T23:59:60.25Z").unwrap();
    let variables =
        broker_transactions_variables_from_normalized(&broker_input(false), &normalized);
    assert_eq!(variables["brokerInput"]["fromTime"], -1);
    assert_eq!(variables["brokerInput"]["toTime"], 1_483_228_799_i64);
    for raw in [
        "2024-01-01X00:00:00Z",
        "2024-02-30T00:00:00Z",
        "2024-01-01T00:00:00",
        "2024-01-01T00:00:00+24:00",
    ] {
        assert!(
            normalize(raw, "2025-01-01T00:00:00Z")
                .unwrap_err()
                .to_string()
                .contains("field 'from_time' must be an ISO-8601 timestamp with timezone")
        );
    }
}
