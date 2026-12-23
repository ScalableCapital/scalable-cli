use super::*;
use crate::machine::classify_error;

#[test]
fn project_broker_chart_response_maps_series_fields() {
    let response = json!({
        "timeSeriesBySecurity": [
            {
                "isin": "US0378331005",
                "timeFrame": "ONE_MONTH",
                "currency": "EUR",
                "source": "CONSOLIDATED",
                "closingReferencePoint": {
                    "midPrice": 184.12,
                    "timestampUtc": {
                        "time": "2026-05-22T21:59:59Z"
                    }
                },
                "dataPoints": [
                    {
                        "midPrice": 185.01,
                        "timestampUtc": {
                            "time": "2026-05-23T09:00:00Z"
                        }
                    },
                    {
                        "midPrice": 183.50,
                        "timestampUtc": {
                            "time": "2026-05-24T09:00:00Z"
                        }
                    }
                ]
            }
        ]
    });

    let projected = project_broker_chart_response(
        "US0378331005",
        crate::cli::BrokerChartTimeframe::OneMonth,
        &response,
    )
    .expect("project");

    assert_eq!(projected["isin"], "US0378331005");
    assert_eq!(projected["timeframe"], "1m");
    assert_eq!(projected["currency"], "EUR");
    assert_eq!(projected["source"], "CONSOLIDATED");
    assert_eq!(projected["closing_reference_point"]["mid_price"], 184.12);
    assert_eq!(
        projected["closing_reference_point"]["timestamp_utc"],
        "2026-05-22T21:59:59Z"
    );
    assert_eq!(projected["data_points"][0]["mid_price"], 185.01);
    assert_eq!(
        projected["data_points"][0]["timestamp_utc"],
        "2026-05-23T09:00:00Z"
    );
    assert_eq!(projected["data_points"][1]["mid_price"], 183.50);
    assert_eq!(
        projected["data_points"][1]["timestamp_utc"],
        "2026-05-24T09:00:00Z"
    );
    assert_eq!(projected["point_count"], 2);
}

#[test]
fn project_broker_chart_response_returns_empty_data_points_successfully() {
    let response = json!({
        "timeSeriesBySecurity": [
            {
                "isin": "US0378331005",
                "timeFrame": "YEAR_TO_DATE",
                "currency": "EUR",
                "source": "CONSOLIDATED",
                "closingReferencePoint": {
                    "midPrice": 184.12,
                    "timestampUtc": {
                        "time": "2026-05-22T21:59:59Z"
                    }
                },
                "dataPoints": []
            }
        ]
    });

    let projected = project_broker_chart_response(
        "US0378331005",
        crate::cli::BrokerChartTimeframe::YearToDate,
        &response,
    )
    .expect("project");

    assert_eq!(projected["data_points"], json!([]));
    assert_eq!(projected["point_count"], 0);
}

#[test]
fn project_broker_chart_response_requires_requested_timeframe() {
    let response = json!({
        "timeSeriesBySecurity": [
            {
                "isin": "US0378331005",
                "timeFrame": "ONE_MONTH",
                "currency": "EUR",
                "source": "CONSOLIDATED",
                "closingReferencePoint": {},
                "dataPoints": []
            }
        ]
    });

    let err = project_broker_chart_response(
        "US0378331005",
        crate::cli::BrokerChartTimeframe::YearToDate,
        &response,
    )
    .unwrap_err();

    assert_eq!(
        err.to_string(),
        "Chart data is unavailable for ISIN 'US0378331005' in the 'ytd' timeframe."
    );
    let classified = classify_error(&err);
    assert_eq!(classified.code, "broker_chart_data_unavailable");
    assert_eq!(classified.exit_code, 10);
}

#[test]
fn project_broker_chart_response_reports_empty_series_as_unavailable() {
    let err = project_broker_chart_response(
        "US0378331005",
        crate::cli::BrokerChartTimeframe::OneDay,
        &json!({"timeSeriesBySecurity": []}),
    )
    .unwrap_err();

    assert_eq!(
        err.to_string(),
        "Chart data is unavailable for ISIN 'US0378331005' in the '1d' timeframe."
    );
    let classified = classify_error(&err);
    assert_eq!(classified.code, "broker_chart_data_unavailable");
    assert_eq!(classified.exit_code, 10);
}

#[test]
fn project_broker_chart_response_rejects_malformed_nonmatching_series() {
    let cases = [
        json!([{}]),
        json!([null]),
        json!([42]),
        json!([{"isin": "US0378331005"}]),
        json!([{"isin": "US0378331005", "timeFrame": null}]),
        json!([{"isin": "US0378331005", "timeFrame": 42}]),
        json!([{"isin": "US0378331005", "timeFrame": " "}]),
        json!([{"timeFrame": "YEAR_TO_DATE"}]),
        json!([{"isin": null, "timeFrame": "YEAR_TO_DATE"}]),
        json!([{"isin": 42, "timeFrame": "YEAR_TO_DATE"}]),
        json!([{"isin": " ", "timeFrame": "YEAR_TO_DATE"}]),
        json!([{"isin": "DE000BASF111", "timeFrame": "YEAR_TO_DATE"}]),
        json!([
            {"isin": "US0378331005", "timeFrame": "YEAR_TO_DATE"},
            {}
        ]),
    ];

    for series in cases {
        let response = json!({"timeSeriesBySecurity": series});
        let err = project_broker_chart_response(
            "US0378331005",
            crate::cli::BrokerChartTimeframe::OneMonth,
            &response,
        )
        .unwrap_err();

        let classified = classify_error(&err);
        assert_eq!(classified.code, "broker_response_invalid", "{response}");
        assert_eq!(classified.exit_code, 30, "{response}");
    }
}

#[test]
fn project_broker_chart_response_preserves_invalid_response_classification() {
    let cases = [
        json!({}),
        json!({"timeSeriesBySecurity": null}),
        json!({"timeSeriesBySecurity": {}}),
        json!({
            "timeSeriesBySecurity": [{
                "timeFrame": "ONE_MONTH"
            }]
        }),
        json!({
            "timeSeriesBySecurity": [{
                "isin": "DE000BASF111",
                "timeFrame": "ONE_MONTH"
            }]
        }),
    ];

    for response in cases {
        let err = project_broker_chart_response(
            "US0378331005",
            crate::cli::BrokerChartTimeframe::OneMonth,
            &response,
        )
        .unwrap_err();

        let classified = classify_error(&err);
        assert_eq!(classified.code, "broker_response_invalid");
        assert_eq!(classified.exit_code, 30);
    }
}

#[test]
fn project_broker_chart_response_requires_matching_returned_isin() {
    let response = json!({
        "timeSeriesBySecurity": [
            {
                "isin": "DE000BASF111",
                "timeFrame": "ONE_MONTH",
                "currency": "EUR",
                "source": "CONSOLIDATED",
                "closingReferencePoint": {},
                "dataPoints": []
            }
        ]
    });

    let err = project_broker_chart_response(
        "US0378331005",
        crate::cli::BrokerChartTimeframe::OneMonth,
        &response,
    )
    .unwrap_err();

    assert!(err.to_string().contains("requested isin 'US0378331005'"));
}

#[test]
fn project_broker_chart_response_rejects_malformed_data_points() {
    for points in [
        None,
        Some(json!(null)),
        Some(json!({})),
        Some(json!("invalid")),
        Some(json!([null])),
    ] {
        let mut series = json!({
            "isin": "US0378331005", "timeFrame": "ONE_MONTH",
            "currency": "EUR", "source": "CONSOLIDATED",
            "closingReferencePoint": {"midPrice": "184.12", "timestampUtc": {"time": "2026-12-14T12:00:00Z"}}
        });
        if let Some(points) = points {
            series["dataPoints"] = points;
        }
        let response = json!({"timeSeriesBySecurity": [series]});
        let err = project_broker_chart_response(
            "US0378331005",
            crate::cli::BrokerChartTimeframe::OneMonth,
            &response,
        )
        .expect_err("malformed points must not become a successful chart");
        let classified = classify_error(&err);
        assert_eq!(classified.code, "broker_response_invalid");
        assert_eq!(classified.exit_code, 30);
    }
}

#[test]
fn broker_chart_query_contains_timeseries_fields_without_deprecated_timestamps() {
    for required in [
        "timeSeriesBySecurity(",
        "timeFrames: $timeFrames",
        "includeYearToDate: $includeYearToDate",
        "timeFrame",
        "source",
        "closingReferencePoint",
        "dataPoints",
        "midPrice",
        "timestampUtc",
    ] {
        assert!(
            BROKER_CHART_QUERY.contains(required),
            "chart query should contain {required}"
        );
    }
    assert!(
        !BROKER_CHART_QUERY.contains("\n        timestamp\n"),
        "chart query should not request deprecated timestamp"
    );
    assert!(
        !BROKER_CHART_QUERY.contains("epochSeconds"),
        "chart query should not request deprecated epochSeconds"
    );
}

#[test]
fn broker_chart_variables_normalize_lowercase_isin() {
    let vars = broker_chart_variables("us0378331005", crate::cli::BrokerChartTimeframe::OneMonth)
        .expect("vars");
    assert_eq!(vars["isin"], "US0378331005");
}

#[test]
fn broker_chart_variables_reject_non_isin_shape() {
    let err = broker_chart_variables("000000000000", crate::cli::BrokerChartTimeframe::OneMonth)
        .unwrap_err();
    assert!(err.to_string().contains("field 'isin'"));
    assert!(err.to_string().contains("valid ISIN"));
}

#[test]
fn broker_chart_variables_reject_invalid_isin_checksum() {
    let err = broker_chart_variables("US0378331006", crate::cli::BrokerChartTimeframe::OneMonth)
        .unwrap_err();
    assert!(err.to_string().contains("field 'isin'"));
    assert!(err.to_string().contains("valid ISIN"));
}

#[test]
fn broker_chart_variables_reject_blank_isin() {
    let err = broker_chart_variables("  ", crate::cli::BrokerChartTimeframe::OneMonth).unwrap_err();
    assert!(err.to_string().contains("field 'isin'"));
}

#[test]
fn broker_chart_variables_map_input() {
    let vars = broker_chart_variables(" US0378331005 ", crate::cli::BrokerChartTimeframe::OneMonth)
        .expect("vars");
    assert_eq!(vars["isin"], "US0378331005");
    assert_eq!(vars["timeFrames"], json!(["ONE_MONTH"]));
    assert_eq!(vars["includeYearToDate"], true);
}
