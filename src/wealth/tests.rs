use clap::Parser;
use mockito::{Matcher, Server};
use serde_json::{Value, json, value::RawValue};

use super::{overview, portfolios};
use crate::cli::{Cli, Commands};
use crate::config::{
    AppConfig, AuthConfig, DpopKeyBackend, EnvConfig, RuntimeAuthConfig, SessionBackendPreference,
};
use crate::machine::classify_error;
use crate::session::{LoginSource, Session, SessionManager, SessionMode, StoredSession};

// All identities and financial values in these fixtures are synthetic.
const SYNTHETIC_ZERO_SNAPSHOT: &str = r#"{"portfolioOverview":{"realTimeValuation":{"absoluteReturn":0,"dateTime":"2042-04-05T06:07:08","simpleRateOfReturn":0,"timeWeightedReturn":0,"valuation":0}}}"#;

fn portfolio(id: &str) -> Value {
    json!({"id": id, "configuration": "SINGLE", "personalizations": {"name": " Synthetic Wealth "},
        "portfolioSummary": {"name": "Synthetic Strategy", "cancelled": false, "invested": true,
            "portfolioType": "STANDARD", "accountOpeningStatus": "OPEN"}})
}

fn junior() -> Value {
    let mut item = portfolio("junior-secret-id");
    item["configuration"] = json!("JUNIOR");
    item["personalizations"]["name"] = json!("Child Secret Label");
    item
}

#[test]
fn discovery_excludes_junior_and_uncertain_ownership_before_selection() {
    for configuration in [
        json!("JUNIOR"),
        json!("JOINT"),
        json!("FUTURE"),
        Value::Null,
        json!(true),
    ] {
        let mut item = junior();
        item["configuration"] = configuration;
        let mixed = portfolios::project(
            &discovery(vec![item.clone(), portfolio("wealth-1")]),
            "person-1",
        )
        .unwrap();
        assert_eq!(mixed["portfolios"].as_array().unwrap().len(), 1);
        assert_eq!(
            portfolios::select(&mixed, None).unwrap().0["portfolio_id"],
            "wealth-1"
        );
        assert!(portfolios::select(&mixed, Some("junior-secret-id")).is_err());
        let only_excluded = portfolios::project(&discovery(vec![item]), "person-1").unwrap();
        assert_eq!(only_excluded, json!({"portfolios": []}));
    }
    let output = portfolios::project(
        &discovery(vec![json!({"id": "missing-configuration"})]),
        "person-1",
    )
    .unwrap();
    assert_eq!(output, json!({"portfolios": []}));
}

fn discovery(items: Vec<Value>) -> Value {
    json!({"account": {"id": "person-1", "wealthPortfolios": items}})
}

fn valuation() -> Value {
    json!({"portfolioOverview": {"realTimeValuation": {
        "dateTime": "2042-10-30T12:34:56+01:00", "valuation": "12345.678901234567890123",
        "absoluteReturn": "-100.00", "simpleRateOfReturn": "-0.0123", "timeWeightedReturn": "0.0456"
    }}})
}

fn project_overview(data: &Value) -> anyhow::Result<Value> {
    overview::project(
        &RawValue::from_string(data.to_string()).unwrap(),
        &json!({"portfolio_id": "wealth-1", "display_name": "Synthetic Wealth"}),
        "discovery",
    )
}

#[test]
fn discovery_preserves_memberships_nullable_metadata_and_names() {
    assert_eq!(
        portfolios::project(&discovery(vec![]), "person-1").unwrap(),
        json!({"portfolios": []})
    );
    let mut second = portfolio("wealth-2");
    second["personalizations"] = Value::Null;
    second["portfolioSummary"]["cancelled"] = json!(true);
    let mut third = json!({"id": "wealth-3", "configuration": "SINGLE"});
    third["portfolioSummary"] = Value::Null;
    let output = portfolios::project(
        &discovery(vec![portfolio("wealth-1"), second, third]),
        "person-1",
    )
    .unwrap();
    assert_eq!(
        output["portfolios"][0],
        json!({
            "portfolio_id": "wealth-1", "display_name": "Synthetic Wealth", "name": "Synthetic Strategy", "personalized_name": " Synthetic Wealth ",
            "portfolio_type": "STANDARD", "account_opening_status": "OPEN", "cancelled": false, "invested": true
        })
    );
    assert_eq!(
        output["portfolios"][1]["display_name"],
        "Synthetic Strategy"
    );
    assert_eq!(output["portfolios"][1]["cancelled"], true);
    assert_eq!(output["portfolios"][2]["display_name"], "wealth-3");
    assert_eq!(output["portfolios"][2]["invested"], Value::Null);
    assert_eq!(
        portfolios::render(&output)[0],
        "Synthetic Wealth (wealth-1) | type: STANDARD | opening: OPEN | invested: true | cancelled: false"
    );
}

#[test]
fn discovery_rejects_incomplete_identity_duplicate_ids_and_malformed_metadata() {
    for data in [
        json!({}),
        json!({"account": null}),
        json!({"account": {"id": "other", "wealthPortfolios": []}}),
        json!({"account": {"id": "person-1", "wealthPortfolios": null}}),
        discovery(vec![Value::Null]),
        discovery(vec![json!({"id": " ", "configuration": "SINGLE"})]),
        discovery(vec![json!({"id": 1, "configuration": "SINGLE"})]),
        discovery(vec![portfolio("same"), portfolio("same")]),
    ] {
        assert_eq!(
            classify_error(&portfolios::project(&data, "person-1").unwrap_err()).code,
            "wealth_response_invalid"
        );
    }
    for (path, bad) in [
        ("/personalizations", json!([])),
        ("/personalizations/name", json!(true)),
        ("/portfolioSummary", json!("bad")),
        ("/portfolioSummary/name", json!(4)),
        ("/portfolioSummary/invested", json!("yes")),
        ("/portfolioSummary/cancelled", json!(0)),
        ("/portfolioSummary/portfolioType", json!([])),
        ("/portfolioSummary/accountOpeningStatus", json!({})),
    ] {
        let mut item = portfolio("wealth-1");
        *item.pointer_mut(path).unwrap() = bad;
        assert!(
            portfolios::project(&discovery(vec![item]), "person-1").is_err(),
            "{path}"
        );
    }
}

#[test]
fn selection_requires_accessible_wealth_membership_or_a_sole_portfolio() {
    let empty = portfolios::project(&discovery(vec![]), "person-1").unwrap();
    assert!(portfolios::select(&empty, None).is_err());
    let sole = portfolios::project(&discovery(vec![portfolio("wealth-1")]), "person-1").unwrap();
    assert_eq!(portfolios::select(&sole, None).unwrap().1, "discovery");
    let multiple = portfolios::project(
        &discovery(vec![portfolio("wealth-1"), portfolio("wealth-2")]),
        "person-1",
    )
    .unwrap();
    assert!(portfolios::select(&multiple, None).is_err());
    assert_eq!(
        portfolios::select(&multiple, Some("wealth-2")).unwrap().0["portfolio_id"],
        "wealth-2"
    );
    for id in ["inaccessible", "broker-1", "minor-1"] {
        assert!(portfolios::select(&multiple, Some(id)).is_err());
    }
}

#[test]
fn overview_preserves_precision_units_and_timestamp() {
    let result = project_overview(&valuation()).unwrap();
    assert_eq!(
        result,
        json!({
            "portfolio_id": "wealth-1", "display_name": "Synthetic Wealth", "selection_source": "discovery",
            "valuation_status": "available",
            "valuation": "12345.678901234567890123", "absolute_return": "-100.00",
            "simple_rate_of_return": "-0.0123", "time_weighted_return": "0.0456",
            "as_of": "2042-10-30T12:34:56+01:00",
            "currency": "EUR",
            "units": {"valuation": "unscaled_currency_amount", "absolute_return": "unscaled_currency_amount",
                "simple_rate_of_return": "fraction", "time_weighted_return": "fraction"}
        })
    );
    let human = overview::render(&result).join("\n");
    assert!(human.contains("Valuation / account balance: 12345.678901234567890123 EUR"));
    assert!(human.contains("Absolute return: -100.00 EUR"));
    assert!(human.contains("-1.23%"));
    assert!(human.contains("4.56%"));
    let raw = RawValue::from_string(r#"{"portfolioOverview":{"realTimeValuation":{"dateTime":"2042-10-30T00:00:00Z","valuation":12345678901234567890.1234567890123456789,"absoluteReturn":0,"simpleRateOfReturn":1.234567890123456789e-12}}}"#.into()).unwrap();
    let projected = overview::project(
        &raw,
        &json!({"portfolio_id":"wealth-1", "display_name":"Synthetic Strategy"}),
        "explicit",
    )
    .unwrap();
    assert_eq!(
        projected["valuation"],
        "12345678901234567890.1234567890123456789"
    );
    assert_eq!(
        projected["simple_rate_of_return"],
        "1.234567890123456789e-12"
    );
    assert_eq!(projected["absolute_return"], "0");
    let mut zero = valuation();
    zero["portfolioOverview"]["realTimeValuation"]["valuation"] = json!("0.0000");
    zero["portfolioOverview"]["realTimeValuation"]["absoluteReturn"] = json!("-0.00");
    let output = project_overview(&zero).unwrap();
    assert_eq!(output["valuation"], "0.0000");
    assert_eq!(output["absolute_return"], "-0.00");
}

#[test]
fn overview_distinguishes_zero_missing_and_null_returns_and_requires_valuation_and_time() {
    let mut data = valuation();
    for field in [
        "valuation",
        "absoluteReturn",
        "simpleRateOfReturn",
        "timeWeightedReturn",
    ] {
        data["portfolioOverview"]["realTimeValuation"][field] = json!(0);
    }
    let zero = project_overview(&data).unwrap();
    assert_eq!(zero["valuation"], "0");
    assert!(
        overview::render(&zero)
            .join("\n")
            .contains("Simple rate of return: 0%")
    );
    for field in ["absoluteReturn", "simpleRateOfReturn", "timeWeightedReturn"] {
        data["portfolioOverview"]["realTimeValuation"][field] = Value::Null;
    }
    let nulls = project_overview(&data).unwrap();
    assert_eq!(nulls["absolute_return"], Value::Null);
    assert_eq!(nulls["simple_rate_of_return"], Value::Null);
    assert_eq!(nulls["time_weighted_return"], Value::Null);
    assert!(
        overview::render(&nulls)
            .join("\n")
            .contains("<unavailable>")
    );
    data["portfolioOverview"]["realTimeValuation"]
        .as_object_mut()
        .unwrap()
        .remove("absoluteReturn");
    assert_eq!(
        project_overview(&data).unwrap()["absolute_return"],
        Value::Null
    );
    for field in ["valuation", "dateTime"] {
        for bad in [
            Value::Null,
            json!(false),
            json!({}),
            json!("private-malformed-value"),
        ] {
            let mut data = valuation();
            let missing = bad.is_null();
            data["portfolioOverview"]["realTimeValuation"][field] = bad;
            let err = project_overview(&data).unwrap_err();
            assert_eq!(classify_error(&err).code, "wealth_response_invalid");
            assert_eq!(classify_error(&err).exit_code, 30);
            if field == "dateTime" {
                assert!(err.to_string().contains(if missing {
                    "missing required realTimeValuation.dateTime"
                } else {
                    "malformed realTimeValuation.dateTime"
                }));
            }
            assert!(!err.to_string().contains("private-malformed-value"));
        }
        let mut data = valuation();
        data["portfolioOverview"]["realTimeValuation"]
            .as_object_mut()
            .unwrap()
            .remove(field);
        let err = project_overview(&data).unwrap_err();
        if field == "dateTime" {
            assert!(
                err.to_string()
                    .contains("missing required realTimeValuation.dateTime")
            );
        }
    }
    for data in [
        json!(null),
        json!([]),
        json!({}),
        json!({"portfolioOverview":null}),
        json!({"portfolioOverview":[]}),
        json!({"portfolioOverview":{}}),
        json!({"portfolioOverview":{"realTimeValuation":[]}}),
        json!({"portfolioOverview":{"realTimeValuation":{}}}),
    ] {
        assert!(project_overview(&data).is_err());
    }
    for field in ["absoluteReturn", "simpleRateOfReturn", "timeWeightedReturn"] {
        for bad in [
            json!({}),
            json!([]),
            json!(true),
            json!("NaN"),
            json!("1e99999999"),
        ] {
            let mut data = valuation();
            data["portfolioOverview"]["realTimeValuation"][field] = bad;
            assert!(project_overview(&data).is_err(), "{field}");
        }
    }
}

#[test]
fn null_snapshot_is_unavailable_without_losing_selected_identity() {
    let output =
        project_overview(&json!({"portfolioOverview":{"realTimeValuation":null}})).unwrap();
    assert_eq!(output["valuation_status"], "unavailable");
    assert_eq!(output["portfolio_id"], "wealth-1");
    assert_eq!(output["selection_source"], "discovery");
    assert_eq!(output["currency"], "EUR");
    for field in [
        "valuation",
        "absolute_return",
        "simple_rate_of_return",
        "time_weighted_return",
        "as_of",
    ] {
        assert_eq!(output[field], Value::Null, "{field}");
    }
    assert_eq!(
        overview::render(&output),
        [
            "Wealth: Synthetic Wealth (wealth-1)",
            "Valuation unavailable"
        ]
    );
}

#[test]
fn timestamps_validate_whole_calendar_and_time_values_without_rewriting() {
    for timestamp in [
        "2042-04-05T06:07:08",
        "2040-02-29T00:00:00.123456789",
        "2040-02-29T00:00:00.12345678901234567890",
        "2042-10-30T12:34:56.12345678901234567890−03:30",
        "0000-01-01T00:00:00",
        "2042-10-30T12:34:56-00:00",
        "2042-10-30T12:34:56Z",
        "2042-10-30T12:34:56.000-03:30",
        "2042-10-30t12:34:56z",
    ] {
        let mut data = valuation();
        data["portfolioOverview"]["realTimeValuation"]["dateTime"] = json!(timestamp);
        assert_eq!(project_overview(&data).unwrap()["as_of"], timestamp);
    }
    for timestamp in [
        "",
        " ",
        "2042-11-02",
        "2042-11-02T22:59",
        "2042-04-05T06:07:08trailing",
        "2042-04-05T06:07:08Ztrailing",
        "2042-04-05T06:07:08.",
        "2042-04-05T06:07:08.bad",
        "2042-11-02 22:59:00Z",
        "2042-11-02X22:59:00Z",
        "2042-11-02t22:59:00",
        "2042-11-02T22:59:60",
        "2042-11-02T22:59:60.123Z",
        "2042-1-02T22:59:00",
        "2042-02-29T22:59:00",
        "2042-04-31T22:59:00",
        "2042-13-02T22:59:00",
        "2042-11-02T24:00:00",
        "2042-11-02T22:60:00",
        "2042-11-02T22:59:60Z",
        "2042-04-05T06:07:08+24:00",
        "2042-04-05T06:07:08+01:60",
        "2042-04-05T06:07:08+0100",
        "2042-04-05T06:07:08 ",
        "ééééééééééT22:59:00",
    ] {
        let mut data = valuation();
        data["portfolioOverview"]["realTimeValuation"]["dateTime"] = json!(timestamp);
        let err = project_overview(&data).unwrap_err();
        assert_eq!(
            classify_error(&err).code,
            "wealth_response_invalid",
            "{timestamp}"
        );
        assert_eq!(classify_error(&err).exit_code, 30);
        assert!(
            err.to_string()
                .contains("malformed realTimeValuation.dateTime"),
            "{timestamp}: {err}"
        );
    }
}

#[test]
fn wealth_queries_are_named_reads_with_only_evidenced_fields() {
    use graphql_parser::query::{Definition, OperationDefinition, Selection};
    fn fields<'a>(set: &graphql_parser::query::SelectionSet<'a, &'a str>) -> Vec<String> {
        set.items
            .iter()
            .flat_map(|item| match item {
                Selection::Field(field) => {
                    let mut names = vec![field.name.into()];
                    names.extend(fields(&field.selection_set));
                    names
                }
                _ => panic!("queries use plain fields"),
            })
            .collect()
    }
    for (query, expected, variable, expected_fields) in [
        (
            portfolios::QUERY,
            "WealthPortfolios",
            "accountId",
            vec![
                "account",
                "id",
                "wealthPortfolios",
                "configuration",
                "id",
                "personalizations",
                "name",
                "portfolioSummary",
                "name",
                "cancelled",
                "invested",
                "portfolioType",
                "accountOpeningStatus",
            ],
        ),
        (
            overview::QUERY,
            "WealthOverview",
            "portfolioId",
            vec![
                "portfolioOverview",
                "realTimeValuation",
                "dateTime",
                "valuation",
                "absoluteReturn",
                "simpleRateOfReturn",
                "timeWeightedReturn",
            ],
        ),
    ] {
        let doc = graphql_parser::parse_query::<&str>(query).unwrap();
        let [Definition::Operation(OperationDefinition::Query(operation))] =
            doc.definitions.as_slice()
        else {
            panic!("one query required")
        };
        assert_eq!(operation.name, Some(expected));
        assert_eq!(operation.variable_definitions.len(), 1);
        assert_eq!(operation.variable_definitions[0].name, variable);
        assert_eq!(fields(&operation.selection_set), expected_fields);
    }
}

struct ConfigDirGuard(Option<std::ffi::OsString>);
impl Drop for ConfigDirGuard {
    fn drop(&mut self) {
        // SAFETY: these tests hold the repository environment lock.
        unsafe {
            match &self.0 {
                Some(value) => std::env::set_var("SC_CONFIG_DIR", value),
                None => std::env::remove_var("SC_CONFIG_DIR"),
            }
        }
    }
}

fn config() -> AppConfig {
    AppConfig {
        auth: RuntimeAuthConfig {
            session_backend: SessionBackendPreference::File,
            signing_key_backend: DpopKeyBackend::File,
            pkcs11: None,
        },
        trade_controls: None,
        access_controls: None,
    }
}

fn save_session(config: &AppConfig) -> SessionManager {
    let key = crate::platform::dpop::DpopKeyMaterial::load_or_create_for_options(
        &crate::channel::current_dpop_runtime_options(config),
    )
    .unwrap();
    let mut sessions = SessionManager::new(config).unwrap();
    sessions
        .save_active(&StoredSession {
            env: crate::channel::current_env(),
            mode: Some(SessionMode::LocalReadOnly),
            dpop_jwk_thumbprint: Some(key.jwk_thumbprint().unwrap()),
            session: Session {
                access_token: "wealth-test-token".into(),
                refresh_token: None,
                expires_at: Some(9_999_999_999),
                person_id: "person-1".into(),
                source: LoginSource::DeviceCode,
            },
            refresh_recovery_pending: false,
        })
        .unwrap();
    sessions
}

fn mock_read(
    server: &mut Server,
    query: &str,
    operation: &str,
    variables: Value,
    data: Value,
) -> mockito::Mock {
    server
        .mock("POST", "/")
        .match_header("authorization", "DPoP wealth-test-token")
        .match_header("dpop", Matcher::Regex("^.+\\..+\\..+$".into()))
        .match_body(Matcher::Json(
            json!({"query":query,"operation_name":operation,"variables":variables}),
        ))
        .with_body(json!({"data":data}).to_string())
        .expect(1)
        .create()
}

fn with_session(test: impl FnOnce(&AppConfig, &mut SessionManager, &mut Server)) {
    let _lock = crate::lock_test_env();
    let tmp = tempfile::tempdir().unwrap();
    let _guard = ConfigDirGuard(std::env::var_os("SC_CONFIG_DIR"));
    // SAFETY: the environment lock and guards live through the test closure.
    unsafe {
        std::env::set_var("SC_CONFIG_DIR", tmp.path());
    }
    let mut server = Server::new();
    let _channel = crate::channel::TestEnvConfigOverrideGuard::set(EnvConfig {
        graphql_url: server.url(),
        auth: AuthConfig {
            issuer: "https://issuer.test".into(),
            audience: "https://audience.test".into(),
            client_id: "client-id".into(),
        },
    });
    let config = config();
    let mut sessions = save_session(&config);
    test(&config, &mut sessions, &mut server);
}

#[test]
fn authenticated_workflow_executes_once_for_either_view_and_never_uses_broker_context() {
    with_session(|config, sessions, server| {
        crate::broker_context::save_context(crate::broker_context::BrokerContext {
            account_id: "person-1".into(),
            portfolio_id: Some("broker-1".into()),
        })
        .unwrap();
        let context_before = crate::broker_context::load_context().unwrap();
        for (leaf, machine) in [
            ("portfolios", false),
            ("portfolios", true),
            ("overview", false),
            ("overview", true),
        ] {
            let mut item = portfolio("wealth-1");
            item["portfolioSummary"]["invested"] = json!(false);
            let discovery = mock_read(
                server,
                portfolios::QUERY,
                "WealthPortfolios",
                json!({"accountId":"person-1"}),
                discovery(vec![item, junior()]),
            );
            let valuation = (leaf == "overview").then(|| {
                mock_read(
                    server,
                    overview::QUERY,
                    "WealthOverview",
                    json!({"portfolioId":"wealth-1"}),
                    serde_json::from_str(SYNTHETIC_ZERO_SNAPSHOT).unwrap(),
                )
            });
            let mut argv = vec!["sc", "wealth", leaf];
            if machine {
                argv.push("--json");
            }
            let command = Cli::parse_from(argv).command;
            let context = crate::ExecutionContext::from_command(&command);
            assert_eq!(context.requests_machine_output(), machine);
            if machine {
                let result = crate::run_machine_command(command, config, sessions).unwrap();
                if leaf == "overview" {
                    assert_eq!(context.command_name, "wealth.overview");
                    assert_eq!(result["portfolio_id"], "wealth-1");
                    assert_eq!(result["selection_source"], "discovery");
                    assert_eq!(result["valuation_status"], "available");
                    assert_eq!(result["valuation"], "0");
                    assert_eq!(result["as_of"], "2042-04-05T06:07:08");
                } else {
                    assert_eq!(result["portfolios"][0]["portfolio_id"], "wealth-1");
                }
            } else {
                let Commands::Wealth(args) = command else {
                    unreachable!()
                };
                let lines =
                    crate::run_wealth_command_human(args.command, config, sessions).unwrap();
                assert!(lines[0].contains("Synthetic Wealth (wealth-1)"));
                if leaf == "overview" {
                    assert!(
                        lines
                            .iter()
                            .any(|line| line == "Valuation / account balance: 0 EUR")
                    );
                }
            }
            discovery.assert();
            if let Some(valuation) = valuation {
                valuation.assert();
            }
        }
        assert_eq!(
            crate::broker_context::load_context().unwrap(),
            context_before
        );
    });
}

#[test]
fn failed_selection_never_requests_valuation_and_empty_discovery_succeeds() {
    with_session(|config, sessions, server| {
        for (items, id) in [
            (vec![], None),
            (vec![junior()], None),
            (
                vec![portfolio("wealth-1"), junior()],
                Some("junior-secret-id"),
            ),
            (vec![portfolio("wealth-1"), portfolio("wealth-2")], None),
            (vec![portfolio("wealth-1")], Some("broker-1")),
            (vec![portfolio("wealth-1")], Some("inaccessible")),
        ] {
            let discovery = mock_read(
                server,
                portfolios::QUERY,
                "WealthPortfolios",
                json!({"accountId":"person-1"}),
                discovery(items),
            );
            let no_valuation = server
                .mock("POST", "/")
                .match_body(Matcher::PartialJson(
                    json!({"operation_name":"WealthOverview"}),
                ))
                .expect(0)
                .create();
            let mut args = vec!["sc", "wealth", "overview", "--json"];
            if let Some(id) = id {
                args.extend(["--portfolio-id", id]);
            }
            let err = crate::run_machine_command(Cli::parse_from(args).command, config, sessions)
                .unwrap_err();
            assert_eq!(classify_error(&err).code, "wealth_selection_required");
            assert!(!err.to_string().contains("junior-secret-id"));
            assert!(!err.to_string().contains("Child Secret Label"));
            discovery.assert();
            no_valuation.assert();
        }
        let discovery = mock_read(
            server,
            portfolios::QUERY,
            "WealthPortfolios",
            json!({"accountId":"person-1"}),
            discovery(vec![]),
        );
        let result = crate::run_machine_command(
            Cli::parse_from(["sc", "wealth", "portfolios", "--json"]).command,
            config,
            sessions,
        )
        .unwrap();
        assert_eq!(result, json!({"portfolios":[]}));
        discovery.assert();
    });
}

#[test]
fn graphql_errors_do_not_become_unavailable_valuation() {
    with_session(|config, sessions, server| {
        for data in [
            Value::Null,
            json!({"portfolioOverview":{"realTimeValuation":null}}),
        ] {
            let discovery = mock_read(
                server,
                portfolios::QUERY,
                "WealthPortfolios",
                json!({"accountId":"person-1"}),
                discovery(vec![portfolio("wealth-1")]),
            );
            let failure = server
                .mock("POST", "/")
                .match_body(Matcher::PartialJson(
                    json!({"operation_name":"WealthOverview"}),
                ))
                .with_body(
                    json!({"data":data,"errors":[{"message":"private backend detail"}]})
                        .to_string(),
                )
                .expect(1)
                .create();
            let err = crate::run_machine_command(
                Cli::parse_from(["sc", "wealth", "overview", "--json"]).command,
                config,
                sessions,
            )
            .unwrap_err();
            let message = crate::machine::user_error_message(&err);
            assert!(!message.contains("wealth-test-token"));
            assert!(!message.contains("private backend detail"));
            assert_ne!(classify_error(&err).code, "wealth_response_invalid");
            discovery.assert();
            failure.assert();
        }
    });
}

#[test]
fn explicit_selection_remains_scoped_after_nonce_recovery() {
    with_session(|config, sessions, server| {
        let challenge = server
            .mock("POST", "/")
            .match_body(Matcher::PartialJson(
                json!({"operation_name":"WealthOverview"}),
            ))
            .with_status(401)
            .with_header("DPoP-Nonce", "wealth-nonce")
            .with_body(r#"{"error":"use_dpop_nonce"}"#)
            .expect(1)
            .create();
        let discovery = mock_read(
            server,
            portfolios::QUERY,
            "WealthPortfolios",
            json!({"accountId":"person-1"}),
            discovery(vec![portfolio("wealth-1"), portfolio("wealth-2")]),
        );
        let valuation = mock_read(
            server,
            overview::QUERY,
            "WealthOverview",
            json!({"portfolioId":"wealth-2"}),
            valuation(),
        );
        let result = crate::run_machine_command(
            Cli::parse_from([
                "sc",
                "wealth",
                "overview",
                "--portfolio-id",
                " wealth-2 ",
                "--json",
            ])
            .command,
            config,
            sessions,
        )
        .unwrap();
        assert_eq!(result["portfolio_id"], "wealth-2");
        assert_eq!(result["selection_source"], "explicit");
        challenge.assert();
        discovery.assert();
        valuation.assert();
    });
}

#[test]
fn feature_diagnostics_preserve_root_security_and_recovery_precedence() {
    let diagnostic = || crate::diagnostic::Diagnostic {
        code: "test_feature_error",
        exit_code: 30,
        hints: vec![],
        message: "Feature response invalid".into(),
    };
    let changed = anyhow::Error::new(crate::session::SessionChanged).context(diagnostic());
    assert_eq!(classify_error(&changed).code, "session_changed");
    for (cause, expected) in [
        (
            format!("{} test recovery", crate::auth::REFRESH_RETRYABLE_PREFIX),
            "refresh_retryable",
        ),
        (
            format!(
                "{} test relogin",
                crate::auth::REFRESH_RELOGIN_REQUIRED_PREFIX
            ),
            "refresh_relogin_required",
        ),
        (
            crate::platform::dpop::session_key_relogin_message(),
            "refresh_relogin_required",
        ),
    ] {
        assert_eq!(
            classify_error(&anyhow::anyhow!(cause).context(diagnostic())).code,
            expected
        );
    }
    assert_eq!(
        classify_error(&anyhow::Error::new(diagnostic())).code,
        "test_feature_error"
    );
}
