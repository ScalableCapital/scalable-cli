use super::*;

fn account(kind: &str) -> Value {
    json!({
        "product_id": "ret-1", "product_type": kind,
        "display_name": "Pension", "state": "FUNDED", "account_opening_status": "ACCOUNT_OPENED"
    })
}

fn standard() -> Value {
    json!({
        "id": "ret-1", "__typename": "StandardRetirementProduct", "configuration": "SINGLE",
        "state": "INVESTED", "accountOpeningStatus": "ACCOUNT_OPENED",
        "cashPosition": {"buyingPower": {"cashBalance": "0.00"}},
        "performance": {"summary": {
            "valuation": "956.70", "currency": "EUR", "timestampUtc": {"time": "2026-12-12T15:30:00+01:00"},
            "returnsOverTime": []
        }},
        "inventory": {"totalValuation": "456.70", "currency": "USD", "timestampUtc": {"time": "2026-12-11T12:00:00Z"}},
        "withdrawalPlan": {"phase": "ACCUMULATION", "payoutStart": "2040-01", "payoutEnd": "2060-12", "simulatedAmount": "500"},
        "assetAllocation": {"allocationStrategy": "ZFA_RECOMMENDED", "glidePath": [
            {"monthsBeforeRetirement": 36, "equityPercentage": "9e1"},
            {"monthsBeforeRetirement": -6, "equityPercentage": "0E-8"}
        ]}
    })
}

fn project_standard(product: Value) -> Result<Value> {
    let data = serde_json::value::to_raw_value(&json!({"product":product})).unwrap();
    project(&data, &account("STANDARD_RETIREMENT"), vec![])
}

#[test]
fn standard_preserves_independent_valuations_and_signed_glide_path() {
    let result = project_standard(standard()).unwrap();
    assert_eq!(result["account"]["state"], "INVESTED");
    assert_eq!(
        result["total_value_including_cash"],
        json!({
            "value":"956.70", "currency_iso_code":"EUR", "source_updated_at":"2026-12-12T15:30:00+01:00"
        })
    );
    assert_eq!(
        result["invested_value"],
        json!({
            "value":"456.70", "currency_iso_code":"USD", "source_updated_at":"2026-12-11T12:00:00Z"
        })
    );
    assert_eq!(result["returns"], json!([]));
    assert_eq!(result["cash_available_to_invest"], Value::Null);
    assert_eq!(
        result["withdrawal_plan"],
        json!({
            "phase":"ACCUMULATION", "payout_start":"2040-01","payout_end":"2060-12"
        })
    );
    assert_eq!(
        result["asset_allocation"],
        json!({
            "allocation_strategy":"ZFA_RECOMMENDED", "glide_path":[
                {"months_before_retirement":36, "equity_percentage":"9e1"},
                {"months_before_retirement":-6, "equity_percentage":"0E-8"}
            ]
        })
    );
    let rendered = crate::retirement::render(&result).join("\n");
    assert!(rendered.contains("Total including cash: 956.70 EUR"));
    assert!(rendered.contains("Invested value: 456.70 USD | as of: 2026-12-11T12:00:00Z"));
    assert!(rendered.lines().any(|line| line == "Cash balance: 0.00"));
    assert!(rendered.contains("Returns: no periods"));
    assert!(rendered.contains("payout months: 2040-01 to 2060-12"));
    assert!(rendered.contains("-6 | 0E-8%"));
}

#[test]
fn self_directed_numbers_survive_without_rounding_or_inferred_metadata() {
    let data: &RawValue = serde_json::from_str(r#"{"product":{
        "id":"ret-1", "__typename":"SelfDirectedRetirementProduct", "configuration":"SINGLE",
        "state":"INVESTED", "accountOpeningStatus":"ACCOUNT_OPENED",
        "performance":{"summary":{
            "valuation":12345678901234567890.123456789, "currency":"EUR",
            "timestampUtc":{"time":"2026-12-11T14:05:00Z"},
            "returnsOverTime":[
                {"timeframe":"ONE_YEAR","absoluteReturn":-1.234567890123456789e-12,"relativeReturn":0.01234567890123456789},
                {"timeframe":"MAX","absoluteReturn":0,"relativeReturn":0}
            ]
        }},
        "inventory":{"totalValuation":0,"currency":null,"timestampUtc":null},
        "cashPosition":{"buyingPower":{"cashBalance":0.00,"cashAvailableToInvest":98.76543210987654321}},
        "withdrawalPlan":null
    }}"#).unwrap();
    let result = project(data, &account("SELF_DIRECTED_RETIREMENT"), vec![]).unwrap();
    assert_eq!(
        result["total_value_including_cash"]["value"],
        "12345678901234567890.123456789"
    );
    assert_eq!(
        result["invested_value"],
        json!({"value":"0","currency_iso_code":null,"source_updated_at":null})
    );
    assert_eq!(result["cash_balance"], "0.00");
    assert_eq!(result["cash_available_to_invest"], "98.76543210987654321");
    assert_eq!(result["asset_allocation"], Value::Null);
    assert_eq!(
        result["returns"],
        json!([
            {"timeframe":"ONE_YEAR","absolute_return":"-1.234567890123456789e-12","relative_return":"0.01234567890123456789"},
            {"timeframe":"MAX","absolute_return":"0","relative_return":"0"}
        ])
    );
    let rendered = crate::retirement::render(&result).join("\n");
    assert!(rendered.contains("Cash available to invest: 98.76543210987654321"));
    assert!(rendered.contains("ONE_YEAR: -1.234567890123456789e-12 EUR | 1.234567890123456789%"));
}

#[test]
fn missing_and_null_sections_are_not_interchangeable() {
    let mut product = standard();
    product["performance"] = Value::Null;
    product["inventory"]["totalValuation"] = Value::Null;
    let result = project_standard(product.clone()).unwrap();
    assert!(result["returns"].is_null());
    assert!(result["total_value_including_cash"].is_null());
    assert!(result["invested_value"].is_null());
    assert_eq!(result["cash_balance"], "0.00");
    for key in [
        "performance",
        "inventory",
        "withdrawalPlan",
        "assetAllocation",
    ] {
        let mut missing = product.clone();
        missing.as_object_mut().unwrap().remove(key);
        assert!(project_standard(missing).is_err(), "{key}");
    }
}

#[test]
fn fail_closed_on_changed_access_and_malformed_financial_fields() {
    for (path, value) in [
        ("/id", json!("different-id")),
        ("/configuration", json!("JUNIOR")),
        ("/__typename", json!("SelfDirectedRetirementProduct")),
        ("/state", json!("FULLY_CANCELLED")),
        ("/accountOpeningStatus", json!("PENDING_ACCOUNT_OPENING")),
        ("/cashPosition/buyingPower/cashBalance", json!("NaN")),
        ("/withdrawalPlan/payoutStart", json!("2040-13")),
        ("/performance/summary/valuation", json!("1e257")),
        (
            "/performance/summary/timestampUtc/time",
            json!("2026-02-30T12:00:00Z"),
        ),
        (
            "/assetAllocation/glidePath/0/monthsBeforeRetirement",
            json!("2147483648"),
        ),
    ] {
        let mut product = standard();
        *product.pointer_mut(path).unwrap() = value;
        let message = project_standard(product).unwrap_err().to_string();
        assert!(
            !message.contains("Pension") && !message.contains("ret-1"),
            "{path}"
        );
    }
}
