// Included in the legacy orchestration test module to exercise the complete
// preview/confirmation/HTTP path while keeping numeric scenarios with Broker.
#[test]
fn numeric_trade_values_survive_preview_confirmation_and_placement() {
    for (sizing, ask, prices, expected_shares, expected_volume, fresh_ask) in [
        ("--amount 10.20", "0.10", "", "102", "10.2", "0.10"),
        ("--amount 30.15", "10.05", "", "3", "30.15", "10.05"),
        ("--amount 30.14", "10.05", "", "2", "20.1", "10.05"),
        (
            "--amount 10.20",
            "0.10",
            "--order-type stop --stop-price 0.2",
            "102",
            "20.4",
            "0.10",
        ),
        ("--shares 1", "1.23445", "", "1", "1.2344", "1.23445"),
        ("--shares 1", "1.23455", "", "1", "1.2346", "1.23455"),
        (
            "--shares 2",
            "1.3",
            "--order-type limit --limit-price 1.2344",
            "2",
            "2.4688",
            "1.3",
        ),
        (
            "--shares 2",
            "1.3",
            "--order-type limit --limit-price 1.2346",
            "2",
            "2.4692",
            "1.3",
        ),
        // Fresh quote changes quantity: no placement and confirmation stays usable.
        ("--amount 10.20", "0.10", "", "102", "10.2", "0.12"),
        // A permitted quote refresh with unchanged quantity retains all checks.
        ("--amount 30.14", "10.05", "", "2", "20.1", "10.06"),
    ] {
        assert_numeric_trade_flow(
            sizing,
            ask,
            prices,
            expected_shares,
            expected_volume,
            fresh_ask,
        );
    }
}

fn assert_numeric_trade_flow(
    sizing: &str,
    ask: &str,
    prices: &str,
    shares: &str,
    volume: &str,
    fresh_ask: &str,
) {
    let tmp = tempfile::tempdir().unwrap();
    let mut server = Server::new();
    let _channel_guard = TestChannelGuard::for_server(&server);
    let _cfg_guard = EnvGuard::set("SC_CONFIG_DIR", tmp.path().to_string_lossy().to_string());
    let config = sample_config();
    ensure_runtime_dpop_key(&config);
    let mut manager = SessionManager::new(&config).unwrap();
    manager
        .save_active(&sample_stored_session(crate::channel::current_env()))
        .unwrap();
    let command =
        format!("sc broker trade buy --isin US0000000001 {sizing} {prices} --venue gettex --json");
    let resolve = server.mock("POST", "/").match_body(Matcher::Regex("ResolveBrokerIds".into()))
        .with_status(200).with_header("content-type","application/json")
        .with_body(json!({"data":{"account":{"id":"person-1","brokerPortfolios":[{"id":"portfolio-1","configuration":"SINGLE"}]}}}).to_string()).expect(2).create();
    let tradability = server
        .mock("POST", "/")
        .match_body(Matcher::Regex("getTradingTradability".into()))
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(trade_preparation_tradability_response("MUNC"))
        .expect(2)
        .create();
    let captured_costs = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let capture_costs = captured_costs.clone();
    let costs = server
        .mock("POST", "/")
        .match_body(Matcher::Regex("getSingleTradeExAnteCost".into()))
        .match_request(move |request| {
            capture_costs
                .lock()
                .unwrap()
                .push(request.utf8_lossy_body().unwrap().to_string());
            true
        })
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(trade_preparation_ex_ante_response())
        .expect(2)
        .create();
    let tick_body = |price: &str| {
        format!(
            r#"{{"data":{{"account":{{"brokerPortfolio":{{"security":{{"quoteTick":{{"venue":"MUNC","askPrice":{price},"bidPrice":0.1,"midPrice":{price},"currency":"EUR","isOutdated":false}}}}}}}}}}}}"#
        )
    };
    let tick = mock_trade_read(
        &mut server,
        "getSecurityTick",
        json!({"source":"MUNC"}),
        tick_body(ask),
    );
    let preview = execute_test_trade_command(&command, &config, &mut manager).unwrap();
    assert_eq!(preview["result"]["calculation"]["shares"], shares);
    assert_eq!(
        preview["result"]["calculation"]["estimated_order_volume"],
        volume
    );
    assert_eq!(
        preview["result"]["market_quote"]["ask_price"],
        ask.trim_end_matches('0').trim_end_matches('.')
    );
    let id = preview["confirmation"]["id"].as_str().unwrap();
    let stored = load_confirmation(id).unwrap().unwrap();
    assert_eq!(stored.fields.shares, shares);
    if let Some(price) = prices.split("--limit-price ").nth(1) {
        assert_eq!(preview["result"]["intent"]["limit_price"], price);
        assert_eq!(stored.phase1_input.limit_price.as_deref(), Some(price));
    }
    tick.assert();
    tick.remove();
    let tick = mock_trade_read(
        &mut server,
        "getSecurityTick",
        json!({"source":"MUNC"}),
        tick_body(fresh_ask),
    );
    let changed_quantity = sizing == "--amount 10.20" && fresh_ask == "0.12";
    let captured = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let capture = captured.clone();
    let order = server.mock("POST", "/").match_body(Matcher::Regex("mutation placeOrder".into()))
        .match_request(move |request| { capture.lock().unwrap().push(request.utf8_lossy_body().unwrap().to_string()); true })
        .with_status(200).with_header("content-type","application/json")
        .with_body(json!({"data":{"placeOrder":{"brokerPortfolio":{"id":"portfolio-1"},"orderData":{"orderId":"numeric-order","isMarketable":true}}}}).to_string())
        .expect(usize::from(!changed_quantity)).create();
    let result = execute_test_trade_command(
        preview["confirmation"]["phase_2_command_template_json"]
            .as_str()
            .unwrap(),
        &config,
        &mut manager,
    );
    if changed_quantity {
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("CONFIRMATION_FIELDS_MISMATCH")
        );
        let pending = load_confirmation(id).unwrap().unwrap();
        assert!(pending.consumed_at_epoch.is_none());
        assert!(matches!(pending.submission.state, SubmissionState::Ready {}));
        assert_eq!(pending.submission.idempotency_key, stored.submission.idempotency_key);
        assert!(captured.lock().unwrap().is_empty());
    } else {
        assert_eq!(
            result.unwrap()["result"]["order_submission"]["order_id"],
            "numeric-order"
        );
        let bodies = captured.lock().unwrap();
        assert_eq!(bodies.len(), 1);
        let body: Value = serde_json::from_str(&bodies[0]).unwrap();
        assert_eq!(
            body["variables"]["input"]["numberOfShares"].as_u64(),
            Some(shares.parse().unwrap())
        );
        if let Some(price) = stored.phase1_input.limit_price {
            assert_eq!(
                Decimal::parse(
                    &body["variables"]["input"]["limitPrice"].to_string(),
                    4,
                    "limit"
                )
                .unwrap(),
                Decimal::parse(&price, 4, "limit").unwrap()
            );
        }
        if let Some(price) = stored.phase1_input.stop_price {
            assert_eq!(
                Decimal::parse(
                    &body["variables"]["input"]["stopPrice"].to_string(),
                    4,
                    "stop"
                )
                .unwrap(),
                Decimal::parse(&price, 4, "stop").unwrap()
            );
        }
    }
    let costs_bodies = captured_costs.lock().unwrap();
    assert_eq!(costs_bodies.len(), 2);
    let cost: Value = serde_json::from_str(&costs_bodies[0]).unwrap();
    assert_eq!(
        Decimal::parse(
            &cost["variables"]["estimatedOrderVolume"].to_string(),
            4,
            "notional"
        )
        .unwrap(),
        Decimal::parse(volume, 4, "notional").unwrap()
    );
    assert_eq!(
        cost["variables"]["numberOfShares"].as_u64(),
        Some(shares.parse().unwrap())
    );
    resolve.assert();
    tradability.assert();
    costs.assert();
    tick.assert();
    order.assert();
}

#[test]
fn numeric_input_rejections_happen_before_any_backend_request() {
    let tmp = tempfile::tempdir().unwrap();
    let mut server = Server::new();
    let _channel_guard = TestChannelGuard::for_server(&server);
    let _cfg_guard = EnvGuard::set("SC_CONFIG_DIR", tmp.path().to_string_lossy().to_string());
    let config = sample_config();
    let mut manager = SessionManager::new(&config).unwrap();
    let requests = server.mock("POST", "/").expect(0).with_status(500).create();
    for input in [
        "buy --amount 0.001",
        "buy --amount 1000000000",
        "buy --shares 18446744073709551616",
        "buy --shares 1 --order-type limit --limit-price 1.23445",
        "buy --shares 1 --order-type limit --limit-price 1.23455",
        "sell --shares 1.2345645",
        "sell --shares 1.2345655",
        "sell --shares 0.0000001",
        "sell --shares 999999999.9999999",
        "sell --shares 1.00000000000000001",
        "sell --shares 1000000000",
        "buy --shares 1000000000",
        "buy --shares 1.2345678 --venue eix",
        "buy --shares 999999999.9999999 --venue eix",
        "buy --shares 1 --order-type stop --stop-price 0.00001",
    ] {
        let error = execute_test_trade_command(
            &format!("sc broker trade {input} --isin US0000000001 --json"),
            &config,
            &mut manager,
        )
        .unwrap_err();
        assert!(
            error.to_string().starts_with("Trade input invalid:"),
            "{input}: {error:#}"
        );
    }
    requests.assert();
    assert!(!tmp.path().join("trade_confirmation_v2.json").exists());
}
