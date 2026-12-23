use anyhow::Result;
use graphql_parser::query::{
    Definition, Field, OperationDefinition, Selection, SelectionSet, parse_query,
};
use serde_json::{Value, json};

use crate::broker_queries::BrokerInput;

pub(crate) fn response(collection: &str) -> Value {
    let tick = |performance: Value, absolute: Value| {
        json!({
            "venue": "MUNC", "midPrice": 100, "currency": "EUR", "isOutdated": false,
            "timestampUtc": {"time": "2026-12-14T12:00:00Z"},
            "performanceDate": {"date": "2026-12-14"},
            "performancesByTimeframe": [
                {"timeframe": "SINCE_BUY", "performance": 0.5, "simpleAbsoluteReturn": 50},
                {"timeframe": "YEAR_TO_DATE", "performance": performance, "simpleAbsoluteReturn": absolute},
                {"timeframe": "ONE_DAY", "performance": 0.01, "simpleAbsoluteReturn": 1}
            ]
        })
    };
    let mut without_date = tick(json!("0.0000"), json!("0.0000"));
    without_date
        .as_object_mut()
        .unwrap()
        .remove("performanceDate");
    json!({"account": {"brokerPortfolio": {
        collection: {"items": [
            {"isin": "C", "quoteTick": tick(json!(0.1234), json!(12.34))},
            {"isin": "A", "quoteTick": tick(json!(-0.05), json!(-5))},
            {"isin": "D", "quoteTick": {"venue": "MUNC", "performanceDate": {"date": "2026-12-14"},
                "performancesByTimeframe": [
                    {"timeframe": "SINCE_BUY", "performance": 9, "simpleAbsoluteReturn": 900},
                    {"timeframe": "ONE_DAY", "performance": 0, "simpleAbsoluteReturn": 0}
                ]}},
            {"isin": "B", "quoteTick": tick(json!(0), json!(0))},
            {"isin": "E", "quoteTick": null},
            {"isin": "F"},
            {"isin": "G", "quoteTick": {"venue": "SEIX"}},
            {"isin": "H", "quoteTick": without_date}
        ]},
        "crypto": {"coins": [{"ticker": "TEST", "name": "Test coin",
            "position": {"filled": 0.5, "pending": 0, "sellable": 0.5},
            "inventory": [{"isin": "ETP-A", "etpSecurity": {"name": "Test ETP",
                "inventory": {"position": {"filled": 1, "pending": 0, "blocked": 0}}}}]
        }]}
    }}})
}

pub(crate) fn assert_projection(
    collection: &str,
    project: impl Fn(&BrokerInput, &Value) -> Result<Value>,
) {
    let response = response(collection);
    let without = project(
        &BrokerInput::new("account", "portfolio", false).unwrap(),
        &response,
    )
    .unwrap();
    let mut with = project(
        &BrokerInput::new("account", "portfolio", true).unwrap(),
        &response,
    )
    .unwrap();
    assert_eq!(with["count"], 8);
    let rows = with["items"].as_array_mut().unwrap();
    for (index, (performance, absolute)) in [
        (json!(-0.05), json!(-5)),
        (json!(0), json!(0)),
        (json!(0.1234), json!(12.34)),
    ]
    .into_iter()
    .enumerate()
    {
        assert_eq!(rows[index]["isin"], ["A", "B", "C"][index]);
        assert_eq!(rows[index]["quote_performance_date"], "2026-12-14");
        assert_eq!(
            rows[index]["quote_performances"],
            json!([{
                "timeframe": "YEAR_TO_DATE", "performance": performance, "simple_absolute_return": absolute
            }])
        );
    }
    for (index, isin) in [(3, "D"), (4, "E"), (5, "F"), (6, "G")] {
        assert_eq!(rows[index]["isin"], isin);
        assert_eq!(rows[index]["quote_performances"], json!([]));
        assert_eq!(
            rows[index]["quote_performance_date"],
            if index == 3 {
                json!("2026-12-14")
            } else {
                Value::Null
            }
        );
    }
    assert_eq!(
        rows[7]["quote_performances"],
        json!([{
            "timeframe": "YEAR_TO_DATE", "performance": "0.0000", "simple_absolute_return": "0.0000"
        }])
    );
    assert_eq!(rows[7]["quote_performance_date"], Value::Null);
    for row in rows {
        let row = row.as_object_mut().unwrap();
        row.remove("quote_performances");
        row.remove("quote_performance_date");
    }
    // This also compares holdings' crypto rows and all pre-existing quote/position fields.
    assert_eq!(with, without);
    let mut unselected = response.clone();
    for row in unselected["account"]["brokerPortfolio"][collection]["items"]
        .as_array_mut()
        .unwrap()
    {
        if let Some(quote) = row["quoteTick"].as_object_mut() {
            quote.remove("performancesByTimeframe");
            quote.remove("performanceDate");
        }
    }
    assert_eq!(
        without,
        project(
            &BrokerInput::new("account", "portfolio", false).unwrap(),
            &unselected
        )
        .unwrap()
    );
}

fn field<'a>(selection: &'a SelectionSet<'a, String>, name: &str) -> &'a Field<'a, String> {
    selection
        .items
        .iter()
        .find_map(|item| match item {
            Selection::Field(field) if field.name == name => Some(field),
            _ => None,
        })
        .unwrap_or_else(|| panic!("missing field {name}"))
}

pub(crate) fn assert_query(
    query: &str,
    collection: &str,
    variables: impl Fn(&BrokerInput) -> Result<Value>,
) {
    let document = parse_query::<String>(query).unwrap();
    let Definition::Operation(OperationDefinition::Query(operation)) = &document.definitions[0]
    else {
        panic!("expected query")
    };
    let account = field(&operation.selection_set, "account");
    let portfolio = field(&account.selection_set, "brokerPortfolio");
    let collection = field(&portfolio.selection_set, collection);
    let items = field(&collection.selection_set, "items");
    let quote = field(&items.selection_set, "quoteTick");
    assert_eq!(
        quote.arguments,
        vec![
            (
                "source".to_string(),
                graphql_parser::query::Value::Variable("quoteSource".to_string())
            ),
            (
                "includeYearToDate".to_string(),
                graphql_parser::query::Value::Variable("includeYearToDate".to_string())
            ),
        ]
    );
    let performances = field(&quote.selection_set, "performancesByTimeframe");
    for name in ["timeframe", "performance", "simpleAbsoluteReturn"] {
        field(&performances.selection_set, name);
    }
    let date = field(&quote.selection_set, "performanceDate");
    field(&date.selection_set, "date");
    for selection in [performances, date] {
        assert_eq!(selection.directives.len(), 1);
        assert_eq!(selection.directives[0].name, "include");
        assert_eq!(
            selection.directives[0].arguments,
            vec![(
                "if".to_string(),
                graphql_parser::query::Value::Variable("includeYearToDate".to_string())
            )]
        );
    }
    for enabled in [false, true] {
        for source in [
            crate::quote_source::QuoteSource::Consolidated,
            crate::quote_source::QuoteSource::Munc,
            crate::quote_source::QuoteSource::Seix,
            crate::quote_source::QuoteSource::Xves,
        ] {
            let input = BrokerInput::new("account", "portfolio", enabled)
                .unwrap()
                .with_quote_source(source);
            let vars = variables(&input).unwrap();
            assert_eq!(vars["includeYearToDate"], enabled);
            assert_eq!(vars["quoteSource"], source.as_graphql());
            assert_eq!(vars["accountId"], "account");
            assert_eq!(vars["portfolioId"], "portfolio");
        }
    }
}

pub(crate) fn assert_execution(command: &str, collection: &str, query: &str) {
    use crate::broker::http_test_support::*;
    use crate::cli::{Cli, Commands};
    use crate::session::SessionManager;
    use clap::Parser;
    use mockito::{Matcher, Server};

    for enabled in [false, true] {
        for machine in [false, true] {
            let tmp = tempfile::tempdir().unwrap();
            let mut server = Server::new();
            let _channel_guard = TestChannelGuard::for_server(&server);
            let _cfg_guard =
                EnvGuard::set("SC_CONFIG_DIR", tmp.path().to_string_lossy().into_owned());
            let config = sample_config();
            ensure_runtime_dpop_key(&config);
            let mut sessions = SessionManager::new(&config).unwrap();
            sessions
                .save_active(&sample_stored_session(crate::channel::current_env()))
                .unwrap();
            let discovery = server
                .mock("POST", "/")
                .match_header("authorization", expected_authorization_header())
                .match_body(Matcher::PartialJson(json!({
                    "query": crate::broker::portfolios::RESOLVE_BROKER_IDS_QUERY,
                    "variables": {"id": "person-1"}
                })))
                .with_status(200)
                .with_header("content-type", "application/json")
                .with_body(
                    json!({"data": {"account": {"id": "person-1", "brokerPortfolios": [
                        {"id": "related-product", "configuration": "JUNIOR"},
                        {"id": "portfolio-1", "configuration": "SINGLE"}
                    ]}}})
                    .to_string(),
                )
                .expect(1)
                .create();
            let mut variables = json!({
                "accountId": "person-1", "portfolioId": "portfolio-1",
                "includeYearToDate": enabled,
                "quoteSource": if command == "search" {"CONSOLIDATED"} else {"XVES"}
            });
            if command == "search" {
                variables["searchTerm"] = json!("test");
            }
            let request = server
                .mock("POST", "/")
                .match_header("authorization", expected_authorization_header())
                .match_body(Matcher::PartialJson(
                    json!({"query": query, "variables": variables}),
                ))
                .with_status(200)
                .with_header("content-type", "application/json")
                .with_body(json!({"data": response(collection)}).to_string())
                .expect(1)
                .create();
            let mut args = vec!["sc", "broker", command];
            if command == "search" {
                args.push("test");
            } else {
                args.extend(["--quote-source", "vestima"]);
            }
            if enabled {
                args.push("--include-year-to-date");
            }
            if machine {
                args.push("--json");
            }
            let cli = Cli::try_parse_from(args).unwrap();
            let command = crate::normalize_command(cli.command).unwrap();
            let context = crate::execution_context::ExecutionContext::from_command(&command);
            assert_eq!(context.requests_machine_output(), machine);
            let payload = if machine {
                crate::run_machine_command(command, &config, &mut sessions).unwrap()
            } else {
                let Commands::Broker(args) = command else {
                    panic!("expected broker")
                };
                let output =
                    crate::broker_commands::run_broker_command_human(args, &config, &mut sessions)
                        .unwrap();
                let crate::broker_commands::HumanBrokerOutput::Json(payload, false) = output else {
                    panic!("expected readable JSON")
                };
                let rendered = serde_json::to_string_pretty(&payload).unwrap();
                serde_json::from_str::<Value>(&rendered).unwrap()
            };
            let result = &payload["result"];
            assert_eq!(result["portfolio_id"], "portfolio-1");
            assert_eq!(result["requested_quote_source"], variables["quoteSource"]);
            assert_eq!(result["count"], 8);
            assert_eq!(result["items"][0]["isin"], "A");
            assert_eq!(result["items"][7]["isin"], "H");
            if enabled {
                assert_eq!(
                    result["items"][0]["quote_performances"][0]["performance"],
                    -0.05
                );
                assert_eq!(
                    result["items"][1]["quote_performances"][0]["performance"],
                    0
                );
                assert_eq!(
                    result["items"][2]["quote_performances"][0]["performance"],
                    0.1234
                );
                assert_eq!(result["items"][2]["quote_performance_date"], "2026-12-14");
                assert_eq!(result["items"][3]["quote_performances"], json!([]));
                assert_eq!(result["items"][4]["quote_performances"], json!([]));
            } else {
                for row in result["items"].as_array().unwrap() {
                    assert!(row.get("quote_performances").is_none());
                    assert!(row.get("quote_performance_date").is_none());
                }
            }
            if collection == "inventory" {
                assert_eq!(result["crypto_count"], 1);
                assert_eq!(result["crypto_items"][0]["ticker"], "TEST");
                assert!(
                    result["crypto_items"][0]
                        .get("quote_performances")
                        .is_none()
                );
            }
            discovery.assert();
            request.assert();
        }
    }
}
