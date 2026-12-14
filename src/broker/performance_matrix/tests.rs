use super::*;
use crate::broker::http_test_support::{
    EnvGuard, TestChannelGuard, ensure_runtime_dpop_key, expected_authorization_header,
    sample_config, sample_stored_session,
};
use crate::machine::classify_error;
use mockito::{Matcher, Server};

const ISIN: &str = "US0378331005";

fn response(items: &str) -> Response {
    serde_json::from_str(&format!(
        r#"{{"financialInstruments":{{"items":{items}}}}}"#
    ))
    .unwrap()
}

fn matrix(groups: &str) -> Response {
    response(&format!(
        r#"[{{"isin":"{ISIN}","performanceMatrix":{{"isin":"{ISIN}","source":"MUNC","currency":"EUR","performances":{groups}}}}}]"#
    ))
}

#[test]
fn preserves_periods_currency_and_exact_decimal_values() {
    let data = matrix(
        r#"[
        {"granularity":"MONTHLY","performances":[{"year":2025,"month":"MARCH","absolutePerformance":-0.123456789012345678901,"relativePerformance":"1.2300"}]},
        {"granularity":"QUARTERLY","performances":[{"year":2025,"quarter":"Q1","absolutePerformance":"2","relativePerformance":3e-12}]},
        {"granularity":"YEARLY","performances":[{"year":2025,"absolutePerformance":0,"relativePerformance":0}]}
    ]"#,
    );
    let payload = project(data, ISIN, QuoteSource::Munc, None).unwrap();
    assert_eq!(
        payload,
        json!({
            "isin":ISIN,"source":"munc","matrix":{"currency":"EUR","performances":[
                {"granularity":"MONTHLY","performances":[{"year":2025,"period":"MARCH","absolute_performance":"-0.123456789012345678901","relative_performance":"1.2300"}]},
                {"granularity":"QUARTERLY","performances":[{"year":2025,"period":"Q1","absolute_performance":"2","relative_performance":"3e-12"}]},
                {"granularity":"YEARLY","performances":[{"year":2025,"absolute_performance":"0","relative_performance":"0"}]}
            ]}
        })
    );
}

#[test]
fn unavailable_is_distinct_from_a_matrix_with_no_entries() {
    for items in [
        "[]",
        r#"[{"isin":"US0378331005","performanceMatrix":null}]"#,
    ] {
        let payload = project(response(items), ISIN, QuoteSource::Munc, None).unwrap();
        assert_eq!(payload["matrix"], Value::Null);
    }
    let payload = project(matrix("[]"), ISIN, QuoteSource::Munc, None).unwrap();
    assert_eq!(payload["matrix"]["performances"], json!([]));
}

#[test]
fn refuses_to_attribute_another_security_venue_or_granularity() {
    assert!(project(matrix("[]"), "US0000000002", QuoteSource::Munc, None).is_err());
    assert!(project(matrix("[]"), ISIN, QuoteSource::Seix, None).is_err());
    let data = matrix(r#"[{"granularity":"MONTHLY","performances":[]}]"#);
    assert!(project(data, ISIN, QuoteSource::Munc, Some(Granularity::Yearly)).is_err());
}

#[test]
fn missing_matrix_field_is_not_explicit_null() {
    assert!(
        serde_json::from_str::<Response>(
            r#"{"financialInstruments":{"items":[{"isin":"US0378331005"}]}}"#
        )
        .is_err()
    );
}

#[test]
fn rejects_decimal_strings_with_trailing_whitespace() {
    let data = matrix(
        r#"[{"granularity":"YEARLY","performances":[{"year":2025,"absolutePerformance":"1.23 ","relativePerformance":0.05}]}]"#,
    );

    assert!(project(data, ISIN, QuoteSource::Munc, None).is_err());
}

#[test]
fn rejects_empty_currency() {
    let data = response(
        r#"[{"isin":"US0378331005","performanceMatrix":{"isin":"US0378331005","source":"MUNC","currency":"  ","performances":[]}}]"#,
    );

    assert!(project(data, ISIN, QuoteSource::Munc, None).is_err());
}

#[test]
fn rejects_duplicate_granularity_groups() {
    let data = matrix(
        r#"[
            {"granularity":"YEARLY","performances":[]},
            {"granularity":"YEARLY","performances":[]}
        ]"#,
    );

    assert!(project(data, ISIN, QuoteSource::Munc, None).is_err());
}

#[test]
fn rejects_duplicate_year_period_entries() {
    let data = matrix(
        r#"[{"granularity":"QUARTERLY","performances":[
            {"year":2025,"quarter":"Q1","absolutePerformance":1,"relativePerformance":0.1},
            {"year":2025,"quarter":"Q1","absolutePerformance":2,"relativePerformance":0.2}
        ]}]"#,
    );

    assert!(project(data, ISIN, QuoteSource::Munc, None).is_err());
}

#[test]
fn allows_distinct_periods_across_years_and_within_one_year() {
    let data = matrix(
        r#"[{"granularity":"QUARTERLY","performances":[
            {"year":2024,"quarter":"Q1","absolutePerformance":1,"relativePerformance":0.1},
            {"year":2024,"quarter":"Q2","absolutePerformance":2,"relativePerformance":0.2},
            {"year":2025,"quarter":"Q1","absolutePerformance":3,"relativePerformance":0.3}
        ]}]"#,
    );

    let payload = project(data, ISIN, QuoteSource::Munc, None).unwrap();
    assert_eq!(
        payload["matrix"]["performances"][0]["performances"]
            .as_array()
            .unwrap()
            .len(),
        3
    );
}

#[test]
fn performance_matrix_authenticated_request_preserves_precision_and_rejects_malformed_data() {
    use crate::cli::{BrokerArgs, BrokerCommand, Cli, Commands};
    use clap::Parser;

    let tmp = tempfile::tempdir().unwrap();
    let mut server = Server::new();
    let _channel_guard = TestChannelGuard::for_server(&server);
    let _cfg_guard = EnvGuard::set("SC_CONFIG_DIR", tmp.path().to_string_lossy().into_owned());
    let config = sample_config();
    ensure_runtime_dpop_key(&config);
    let mut manager = SessionManager::new(&config).unwrap();
    manager
        .save_active(&sample_stored_session(crate::channel::current_env()))
        .unwrap();

    let cases = [
        (
            vec!["--quote-source", "eix", "--granularity", "quarterly"],
            json!({"isin":"US0378331005", "source":"SEIX", "granularity":"QUARTERLY"}),
            r#"{"data":{"financialInstruments":{"items":[{"isin":"US0378331005","performanceMatrix":{"isin":"US0378331005","source":"SEIX","currency":"EUR","performances":[{"granularity":"QUARTERLY","performances":[{"year":2025,"quarter":"Q4","absolutePerformance":-1.12345678901234567890123,"relativePerformance":"0.00001"}]}]}}]}}}"#,
            true,
        ),
        (
            vec![],
            json!({"isin":"US0378331005", "source":"CONSOLIDATED", "granularity":null}),
            r#"{"data":{"financialInstruments":{"items":[{"isin":"US0378331005"}]}}}"#,
            false,
        ),
    ];
    for (extra, variables, body, valid) in cases {
        let mock = server
            .mock("POST", "/")
            .match_header("authorization", expected_authorization_header())
            .match_header("dpop", Matcher::Regex(".+".into()))
            .match_body(Matcher::AllOf(vec![
                Matcher::PartialJson(
                    json!({"operation_name":"BrokerPerformanceMatrix", "variables":variables}),
                ),
                Matcher::Regex(
                    r"performanceMatrix\(source: \$source, granularity: \$granularity\)".into(),
                ),
                Matcher::Regex(
                    r"FinancialInstrumentQuarterlyPerformance \{ quarter: period".into(),
                ),
                Matcher::Regex(r"FinancialInstrumentMonthlyPerformance \{ month: period".into()),
            ]))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(body)
            .expect(1)
            .create();
        let cli = Cli::try_parse_from(
            [
                "sc",
                "broker",
                "performance-matrix",
                "--isin",
                "us0378331005",
                "--json",
            ]
            .into_iter()
            .chain(extra),
        )
        .unwrap();
        let Commands::Broker(BrokerArgs {
            command: BrokerCommand::PerformanceMatrix(args),
        }) = cli.command
        else {
            panic!("expected performance matrix");
        };
        let result = crate::broker::performance_matrix::execute(args, &config, &mut manager);
        if valid {
            let payload = result.unwrap();
            assert_eq!(
                payload["matrix"]["performances"][0]["performances"][0],
                json!({
                    "year":2025,"period":"Q4","absolute_performance":"-1.12345678901234567890123","relative_performance":"0.00001"
                })
            );
        } else {
            assert_eq!(
                classify_error(&result.unwrap_err()).code,
                "broker_response_invalid"
            );
        }
        mock.assert();
    }
}
