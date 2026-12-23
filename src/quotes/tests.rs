use super::*;
use crate::config::{
    AuthConfig, DpopKeyBackend, EnvConfig, RuntimeAuthConfig, SessionBackendPreference,
};
use clap::Parser;
use mockito::{Matcher, Server};
use serde_json::json;

const SECURITY_A: &str = "ZZ1000000006";
const SECURITY_B: &str = "ZZ2000000004";

fn request(isins: &[&str]) -> Request {
    Request::new(
        &isins.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
        QuoteSource::default(),
    )
    .unwrap()
}

fn instrument() -> Value {
    json!({"isin": SECURITY_A, "name": "Security A", "type": "STOCK", "quoteTick": {
        "isin": SECURITY_A, "venue": "MUNC", "midPrice": "225.15", "bidPrice": "225.10", "askPrice": "225.20",
        "currency": "EUR", "timestampUtc": {"time": "2026-11-04T09:00:00Z"}, "isOutdated": true
    }})
}

fn project_value(isins: &[&str], data: Value) -> Result<Payload> {
    let response = serde_json::from_value(data).map_err(|_| invalid_response())?;
    project(&request(isins), response)
}

fn synthetic_isin(i: usize) -> String {
    let prefix = format!("ZZ{i:09}");
    (0..10)
        .map(|n| format!("{prefix}{n}"))
        .find(|s| crate::isin::normalize(s).is_some())
        .unwrap()
}

#[test]
fn input_is_atomic_normalized_ordered_and_bounded_by_distinct_count() {
    assert_eq!(
        request(&[" zz1000000006 ", SECURITY_B, SECURITY_A]).isins,
        [SECURITY_A, SECURITY_B]
    );
    for inputs in [
        vec![],
        vec![""],
        vec![" "],
        vec!["bad"],
        vec![SECURITY_A, "ZZ1000000007"],
    ] {
        let values = inputs.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(
            crate::machine::classify_error(
                &Request::new(&values, QuoteSource::default()).unwrap_err()
            )
            .code,
            "invalid_input"
        );
    }
    let mut values = (0..MAX_QUOTE_ISINS).map(synthetic_isin).collect::<Vec<_>>();
    assert_eq!(
        Request::new(&values, QuoteSource::Seix)
            .unwrap()
            .isins
            .len(),
        MAX_QUOTE_ISINS
    );
    values.extend(values.clone());
    assert_eq!(
        Request::new(&values, QuoteSource::Seix)
            .unwrap()
            .isins
            .len(),
        MAX_QUOTE_ISINS
    );
    values.push(synthetic_isin(MAX_QUOTE_ISINS));
    let error = Request::new(&values, QuoteSource::Seix).unwrap_err();
    assert!(error.to_string().contains("101"));
    assert!(error.to_string().contains("100"));
}

#[test]
fn projector_preserves_order_outcomes_and_backend_quote_flag() {
    for is_outdated in [false, true] {
        let mut available = instrument();
        available["quoteTick"]["isOutdated"] = json!(is_outdated);
        let data = json!({"financialInstruments": {"items": [
            {"isin": SECURITY_B, "name": "SECURITY_B", "type": "FUTURE_TYPE", "quoteTick": null}, available
        ]}});
        let unknown = synthetic_isin(1);
        let payload = project_value(&[SECURITY_A, &unknown, SECURITY_B], data).unwrap();
        let output = json!(&payload);
        assert_eq!(output["items"][0]["isin"], SECURITY_A);
        assert_eq!(
            output["items"][0]["quote"],
            json!({
                "venue": "MUNC", "mid_price": "225.15", "bid_price": "225.10",
                "ask_price": "225.20", "currency": "EUR",
                "timestamp_utc": "2026-11-04T09:00:00Z", "is_outdated": is_outdated
            })
        );
        assert_eq!(output["items"][0]["status"], "ok");
        assert_eq!(
            output["items"][1],
            json!({"isin": unknown, "name": null,
                "security_type": null, "status": "not_found", "quote": null})
        );
        assert_eq!(output["items"][2]["status"], "quote_unavailable");
        assert_eq!(output["items"][2]["security_type"], "FUTURE_TYPE");
        assert_eq!(
            render(&payload).join("\n"),
            format!(
                "isin: {SECURITY_A}\nname: Security A\nsecurity_type: STOCK\nstatus: ok\n\
                 venue: MUNC\ncurrency: EUR\nmid_price: 225.15\nbid_price: 225.10\n\
                 ask_price: 225.20\ntimestamp_utc: 2026-11-04T09:00:00Z\n\n\
                 isin: {unknown}\nstatus: not_found (instrument not found)\n\n\
                 isin: {SECURITY_B}\nname: SECURITY_B\nsecurity_type: FUTURE_TYPE\n\
                 status: quote_unavailable (no quote available)"
            )
        );
    }
    let empty = project_value(
        &[SECURITY_A],
        json!({"financialInstruments": {"items": []}}),
    )
    .unwrap();
    assert_eq!(json!(empty)["items"][0]["status"], "not_found");
}

#[test]
fn projector_enforces_shared_quote_venue_policy_before_returning_prices() {
    for venue in ["MUNC", "SEIX", "XVES"] {
        let mut item = instrument();
        item["quoteTick"]["venue"] = json!(venue);
        let payload = project_value(
            &[SECURITY_A],
            json!({"financialInstruments": {"items": [item]}}),
        )
        .unwrap();
        assert_eq!(json!(&payload)["items"][0]["quote"]["venue"], venue);
        assert!(render(&payload).contains(&format!("venue: {venue}")));
    }
    for venue in [json!(null), json!("XXXX"), json!("XETR"), json!("UNKNOWN")] {
        let mut second = instrument();
        second["isin"] = json!(SECURITY_B);
        second["quoteTick"]["isin"] = json!(SECURITY_B);
        second["quoteTick"]["venue"] = venue;
        let error = project_value(
            &[SECURITY_A, SECURITY_B],
            json!({"financialInstruments": {"items": [instrument(), second]}}),
        )
        .unwrap_err();
        assert_eq!(
            crate::machine::classify_error(&error).code,
            "quotes_response_invalid"
        );
        assert!(!error.to_string().contains("225.15"));
    }
}

#[test]
fn projector_rejects_malformed_containers_fields_and_identity_as_one_failure() {
    let valid = json!({"financialInstruments": {"items": [instrument()]}});
    let mut cases = vec![
        json!(null),
        json!({}),
        json!({"financialInstruments": null}),
        json!({"financialInstruments": {}}),
        json!({"financialInstruments": {"items": null}}),
        json!({"financialInstruments": {"items": [null]}}),
        json!({"financialInstruments": {"items": [instrument(), instrument()]}}),
    ];
    for pointer in [
        "/isin",
        "/name",
        "/type",
        "/quoteTick",
        "/quoteTick/isin",
        "/quoteTick/venue",
        "/quoteTick/midPrice",
        "/quoteTick/bidPrice",
        "/quoteTick/askPrice",
        "/quoteTick/currency",
        "/quoteTick/timestampUtc",
        "/quoteTick/isOutdated",
    ] {
        let mut missing = valid.clone();
        let (parent, key) = pointer.rsplit_once('/').unwrap();
        missing
            .pointer_mut(&format!("/financialInstruments/items/0{parent}"))
            .unwrap()
            .as_object_mut()
            .unwrap()
            .remove(key);
        cases.push(missing);
    }
    for (pointer, value) in [
        ("/isin", json!(SECURITY_B)),
        ("/isin", json!("invalid")),
        ("/name", json!(" ")),
        ("/type", json!("")),
        ("/quoteTick/isin", json!(SECURITY_B)),
        ("/quoteTick/midPrice", json!(null)),
        ("/quoteTick/midPrice", json!(true)),
        ("/quoteTick/midPrice", json!("NaN")),
        ("/quoteTick/midPrice", json!("1 ")),
        ("/quoteTick/currency", json!("")),
        ("/quoteTick/timestampUtc/time", json!(null)),
        ("/quoteTick/isOutdated", json!("false")),
    ] {
        let mut wrong = valid.clone();
        *wrong
            .pointer_mut(&format!("/financialInstruments/items/0{pointer}"))
            .unwrap() = value;
        cases.push(wrong);
    }
    for data in cases {
        let error = project_value(&[SECURITY_A], data.clone()).unwrap_err();
        assert_eq!(
            crate::machine::classify_error(&error).code,
            "quotes_response_invalid",
            "{data}"
        );
    }
}

#[test]
fn raw_prices_remain_lossless_strings_with_a_bounded_decimal_grammar() {
    for (token, expected) in [
        (
            "12345678901234567890.1234567890123456789",
            "12345678901234567890.1234567890123456789",
        ),
        ("1e-1000", "1e-1000"),
        (r#""+0001.2300E+09""#, "+0001.2300E+09"),
        ("-0", "-0"),
    ] {
        assert_eq!(
            price(serde_json::from_str(token).unwrap()).unwrap(),
            expected
        );
    }
    for token in [
        r#""""#, r#"".1""#, r#""1.""#, r#""NaN""#, r#""1e""#, r#"" 1""#, "null", "true", "{}", "[]",
    ] {
        assert!(
            price(serde_json::from_str(token).unwrap()).is_err(),
            "{token}"
        );
    }
    assert!(price(serde_json::from_str(&format!("\"{}\"", "1".repeat(4097))).unwrap()).is_err());
}

fn file_config() -> AppConfig {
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

#[test]
fn direct_execution_rejects_invalid_input_before_session_access() {
    use crate::session::{FileStore, StorageBackend};

    let dir = tempfile::tempdir().unwrap();
    let mut sessions = SessionManager::with_store(StorageBackend::File(
        FileStore::new(dir.path().to_path_buf()).unwrap(),
    ));
    let config = file_config();
    let oversized = (0..=MAX_QUOTE_ISINS)
        .map(synthetic_isin)
        .collect::<Vec<_>>()
        .join(",");
    for isins in ["bad", oversized.as_str()] {
        let error = execute(Args::try_parse_for_test(isins), &config, &mut sessions).unwrap_err();
        assert_eq!(crate::machine::classify_error(&error).code, "invalid_input");
    }
}

struct ConfigDirGuard(Option<std::ffi::OsString>);
impl Drop for ConfigDirGuard {
    fn drop(&mut self) {
        unsafe {
            match &self.0 {
                Some(value) => std::env::set_var("SC_CONFIG_DIR", value),
                None => std::env::remove_var("SC_CONFIG_DIR"),
            }
        }
    }
}

fn with_quote_server(
    test: impl FnOnce(&mut Server, &AppConfig, &mut SessionManager, &std::path::Path),
) {
    use crate::session::{LoginSource, Session, SessionMode, StoredSession};
    let _lock = crate::lock_test_env();
    let dir = tempfile::tempdir().unwrap();
    let _config_dir = ConfigDirGuard(std::env::var_os("SC_CONFIG_DIR"));
    unsafe {
        std::env::set_var("SC_CONFIG_DIR", dir.path());
    }
    let mut server = Server::new();
    let _channel = crate::channel::TestEnvConfigOverrideGuard::set(EnvConfig {
        graphql_url: server.url(),
        auth: AuthConfig {
            issuer: server.url(),
            audience: "aud".into(),
            client_id: "client".into(),
        },
    });
    let config = file_config();
    let key = crate::platform::dpop::DpopKeyMaterial::load_or_create_for_options(
        &crate::channel::current_dpop_runtime_options(&config),
    )
    .unwrap();
    let mut sessions = SessionManager::new(&config).unwrap();
    let stored = StoredSession {
        env: crate::channel::current_env(),
        mode: Some(SessionMode::LocalReadOnly),
        dpop_jwk_thumbprint: Some(key.jwk_thumbprint().unwrap()),
        refresh_recovery_pending: false,
        session: Session {
            access_token: "test-token".into(),
            refresh_token: None,
            expires_at: Some(9_999_999_999),
            person_id: "person".into(),
            source: LoginSource::DeviceCode,
        },
    };
    sessions.save_active(&stored).unwrap();
    test(&mut server, &config, &mut sessions, dir.path());
}

#[test]
fn explicit_sources_apply_to_one_deduplicated_batch_without_fallback() {
    with_quote_server(|server, config, sessions, _| {
        let mut requests = Vec::new();
        for (input, expected) in [
            ("consolidated", "CONSOLIDATED"),
            ("gettex", "MUNC"),
            ("mUnC", "MUNC"),
            ("EiX", "SEIX"),
            ("SEIX", "SEIX"),
            ("vestima", "XVES"),
            ("XVES", "XVES"),
        ] {
            let mut available = instrument();
            let venue = if expected == "CONSOLIDATED" {
                "MUNC"
            } else {
                expected
            };
            available["quoteTick"]["venue"] = json!(venue);
            let response = json!({"data": {"financialInstruments": {"items": [
                available,
                {"isin": SECURITY_B, "name": "Security B", "type": "STOCK", "quoteTick": null}
            ]}}});
            let mock = server
                .mock("POST", "/")
                .match_body(Matcher::AllOf(vec![
                    Matcher::Regex(r"\$quoteSource:\s*MarketDataSource!".into()),
                    Matcher::Regex(r"quoteTick\(source:\s*\$quoteSource\)".into()),
                    Matcher::Json(json!({
                        "query": QUERY, "operation_name": "Quotes",
                        "variables": {"isins": [SECURITY_B, SECURITY_A], "quoteSource": expected}
                    })),
                ]))
                .with_body(response.to_string())
                .expect(1)
                .create();
            requests.push(mock);
            let cli = crate::cli::Cli::parse_from([
                "sc",
                "quotes",
                "--isin",
                &format!("{SECURITY_B},{SECURITY_A}"),
                "--isin",
                SECURITY_B,
                "--quote-source",
                input,
                "--json",
            ]);
            let payload = crate::run_machine_command(cli.command, config, sessions).unwrap();
            assert_eq!(payload["requested_quote_source"], expected);
            let items = payload["items"].as_array().unwrap();
            assert_eq!(items.len(), 2);
            assert_eq!(items[0]["isin"], SECURITY_B);
            assert_eq!(items[0]["status"], "quote_unavailable");
            assert_eq!(items[0]["quote"], Value::Null);
            assert_eq!(items[1]["isin"], SECURITY_A);
            assert_eq!(items[1]["quote"]["venue"], venue);
        }
        // A fallback to a previously requested source would increment its count.
        for request in requests {
            request.assert();
        }
    });
}

#[test]
fn batch_dispatch_preserves_raw_prices_without_portfolio_context() {
    with_quote_server(|server, config, sessions, dir| {
        // Hand-written wire JSON prevents a Value/f64 fixture from concealing rounding.
        let raw = r#"{"data":{"financialInstruments":{"items":[{"isin":"ZZ1000000006","name":"Security A","type":"STOCK","quoteTick":{"isin":"ZZ1000000006","venue":"MUNC","midPrice":12345678901234567890.1234567890123456789,"bidPrice":1e-1000,"askPrice":"+0001.2300E+09","currency":"EUR","timestampUtc":{"time":"2026-11-04T09:00:00Z"},"isOutdated":false}}]}}}"#;
        for context in [
            None,
            Some("invalid JSON context"),
            Some(r#"{"portfolio_id":"stale"}"#),
        ] {
            if let Some(context) = context {
                std::fs::write(dir.join("broker_context.json"), context).unwrap();
            }
            let mock = server
                .mock("POST", "/")
                .match_header("authorization", "DPoP test-token")
                .match_header("dpop", Matcher::Regex("^.+\\..+\\..+$".into()))
                .match_body(Matcher::Json(json!({
                    "query": QUERY, "operation_name": "Quotes",
                    "variables": {"isins": [SECURITY_A, SECURITY_B], "quoteSource": "CONSOLIDATED"}
                })))
                .with_header("content-type", "application/json")
                .with_body(raw)
                .expect(1)
                .create();
            let cli = crate::cli::Cli::parse_from([
                "sc", "quotes", "--isin", SECURITY_A, "--isin", SECURITY_B, "--json",
            ]);
            let command = crate::normalize_command(cli.command).unwrap();
            assert!(
                crate::execution_context::ExecutionContext::from_command(&command)
                    .requests_machine_output()
            );
            let payload = crate::run_machine_command(command, config, sessions).unwrap();
            assert_eq!(payload["requested_quote_source"], "CONSOLIDATED");
            assert_eq!(payload["items"][0]["quote"]["venue"], "MUNC");
            assert_eq!(
                payload["items"][0]["quote"]["mid_price"],
                "12345678901234567890.1234567890123456789"
            );
            assert_eq!(payload["items"][0]["quote"]["bid_price"], "1e-1000");
            assert_eq!(payload["items"][0]["quote"]["ask_price"], "+0001.2300E+09");
            assert_eq!(payload["items"][1]["status"], "not_found");
            mock.assert();
        }
        // Human root dispatch uses the same authenticated executor and one batch.
        let human = server
            .mock("POST", "/")
            .match_body(Matcher::PartialJson(json!({"operation_name": "Quotes"})))
            .with_header("content-type", "application/json")
            .with_body(raw)
            .expect(1)
            .create();
        crate::run_human_command(
            crate::cli::Commands::Quotes(Args::try_parse_for_test(SECURITY_A)),
            config,
            sessions,
        )
        .unwrap();
        human.assert();

        let malformed = server
            .mock("POST", "/")
            .with_header("content-type", "application/json")
            .with_body(r#"{"data":{"financialInstruments":{"items":[{"isin":"bad"}]}}}"#)
            .expect(1)
            .create();
        let error = execute(Args::try_parse_for_test(SECURITY_A), config, sessions).unwrap_err();
        assert_eq!(
            crate::machine::classify_error(&error).code,
            "quotes_response_invalid"
        );
        malformed.assert();
    });
}

impl Args {
    fn try_parse_for_test(isin: &str) -> Self {
        let crate::cli::Commands::Quotes(args) =
            crate::cli::Cli::parse_from(["sc", "quotes", "--isin", isin]).command
        else {
            panic!("quotes")
        };
        args
    }
}
