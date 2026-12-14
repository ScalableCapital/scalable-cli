use super::*;
use serde_json::json;

fn quantity(raw: &str) -> SellQuantity {
    SellQuantity::parse(raw).unwrap()
}

#[test]
fn exact_quantities_preserve_fractions_and_numeric_equivalence() {
    for (raw, canonical) in [
        ("2.500", "2.5"),
        ("+.25e1", "2.5"),
        ("250e-2", "2.5"),
        ("9007199254740993", "9007199254740993"),
        ("1.00000000000000001", "1.00000000000000001"),
        ("1e-20", "0.00000000000000000001"),
        ("0.000", "0"),
    ] {
        let value = quantity(raw);
        assert_eq!(value.to_string(), canonical);
        assert_eq!(value, quantity(canonical));
        assert_eq!(serde_json::to_string(&value).unwrap(), canonical);
    }
    assert!(quantity("2.500000001") > quantity("2.5"));
    assert!(quantity("9007199254740993") > quantity("9007199254740992"));
    assert!(quantity("0.0000001") < quantity("0.01"));
    assert!(quantity("1.00000000000000001").is_fractional());
    assert!(!quantity("25e1").is_fractional());
    for raw in [
        "", "NaN", "inf", "-1", "1.2.3", ".", "1ee2", "1e4097", "1e-4097",
    ] {
        assert!(SellQuantity::parse(raw).is_err(), "{raw}");
    }
}

#[test]
fn fractional_policy_rejects_only_proven_partial_sales() {
    for (requested, sellable, enabled, expected) in [
        (
            "1.5",
            "2.5",
            Some(false),
            FractionalSellDecision::Unsupported,
        ),
        ("1.5", "2.5", Some(true), FractionalSellDecision::Deferred),
        ("1.5", "2.5", None, FractionalSellDecision::Deferred),
        (
            "2.500",
            "2.5",
            Some(false),
            FractionalSellDecision::Deferred,
        ),
        (
            "0.0000001",
            "0.0000001",
            Some(false),
            FractionalSellDecision::Deferred,
        ),
        ("2", "2.5", Some(false), FractionalSellDecision::Supported),
        // A venue's rounded sellable value is a lower bound on full inventory.
        ("1.5", "2", Some(false), FractionalSellDecision::Unsupported),
    ] {
        assert_eq!(
            fractional_sell_decision(&quantity(requested), &quantity(sellable), enabled),
            expected
        );
    }
    let full = quantity("0.0000001");
    assert!(resolve_sell_quantity("0.0000001", "MUNC", Some(&full), Some(false)).unwrap());
}

#[test]
fn exact_inventory_errors_precede_policy() {
    let sellable = quantity("2.5");
    let error =
        resolve_sell_quantity("2.500000001", "MUNC", Some(&sellable), Some(false)).unwrap_err();
    assert!(error.to_string().contains("exceed sellable quantity 2.5"));
    assert!(resolve_sell_quantity("0", "MUNC", Some(&sellable), None).is_err());
    assert!(
        resolve_sell_quantity("1.5", "MUNC", None, None)
            .unwrap_err()
            .to_string()
            .contains("Trade response invalid")
    );
    let error = resolve_sell_quantity("1.5", "MUNC", Some(&sellable), Some(false)).unwrap_err();
    let diagnostic = error.downcast_ref::<Diagnostic>().unwrap();
    assert_eq!(diagnostic.code, "trade_fractional_sell_unsupported");
    assert_eq!(diagnostic.exit_code, 10);
    assert!(diagnostic.hints[0].contains("new preview"));
}

fn raw_inventory(entries: &str) -> Box<RawValue> {
    RawValue::from_string(r#"{"account":{"brokerPortfolio":{"security":{"inventory":{"position":{"sellableByVenue":ENTRIES}}}}}}"#.replace("ENTRIES", entries)).unwrap()
}

#[test]
fn inventory_decoding_retains_raw_tokens_and_rejects_invalid_selected_inventory() {
    let raw = raw_inventory(
        r#"[{"venue":"MUNC","sellable":2.50000000000000001},{"venue":"SEIX","sellable":7}]"#,
    );
    assert_eq!(
        selected_sellable(&raw, "MUNC").unwrap(),
        quantity("2.50000000000000001")
    );
    for entries in [
        "[]",
        r#"[{"venue":"MUNC","sellable":null}]"#,
        r#"[{"venue":"MUNC","sellable":-1}]"#,
        r#"[{"venue":"MUNC","sellable":"2.5"}]"#,
        r#"[{"venue":"MUNC","sellable":2},{"venue":"MUNC","sellable":3}]"#,
    ] {
        assert!(
            selected_sellable(&raw_inventory(entries), "MUNC").is_err(),
            "{entries}"
        );
    }
}

#[test]
fn typed_cost_and_order_variables_preserve_exact_quantity_without_changing_other_fields() {
    let shares = "9007199254740992.00000000000000001";
    let costs = cost_variables(
        json!({"numberOfShares": 1.0,"venue":"MUNC","estimatedOrderVolume":7.25}),
        Some(shares),
    )
    .unwrap();
    let order = order_variables(json!({"portfolioId":"portfolio-1","isBuy":false,"input":{"numberOfShares":1.0,"side":"SELL","limitPrice":7.25}}), Some(shares)).unwrap();
    for variables in [&costs, &order] {
        let body = serde_json::to_string(&json_request(variables)).unwrap();
        assert!(
            body.contains(&format!(r#""numberOfShares":{shares}"#)),
            "{body}"
        );
        assert_eq!(body.matches("numberOfShares").count(), 1);
        assert!(body.contains("7.25"));
    }
    let buy = json!({"input":{"numberOfShares":9},"isBuy":true});
    assert_eq!(
        serde_json::from_str::<Value>(order_variables(buy.clone(), None).unwrap().get()).unwrap(),
        buy
    );
}

fn json_request(variables: &RawValue) -> impl Serialize + '_ {
    #[derive(Serialize)]
    struct Request<'a> {
        variables: &'a RawValue,
    }
    Request { variables }
}
