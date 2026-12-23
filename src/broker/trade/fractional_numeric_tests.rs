// Included by the orchestration tests to check numeric policy across both phases.
#[test]
fn fractional_caps_and_eligibility_changes_preserve_confirmation_safety() {
    struct Scenario {
        eligible: [bool; 2],
        prices: [&'static str; 2],
        volumes: [&'static str; 2],
        cap: &'static str,
        failure: Option<(usize, &'static str)>,
    }
    for scenario in [
        Scenario {
            eligible: [true, true],
            prices: ["10", "10"],
            volumes: ["12.34567", "12.34567"],
            cap: "12.34567",
            failure: None,
        },
        Scenario {
            eligible: [true, true],
            prices: ["0.81", "0.810001"],
            volumes: ["0.99999927", "1.000000504567"],
            cap: "1",
            failure: Some((2, "exceeds max_order_notional")),
        },
        Scenario {
            eligible: [true, false],
            prices: ["0.81", "0.810001"],
            volumes: ["0.99999927", "1"],
            cap: "1",
            failure: Some((2, "fractional notional precision changed")),
        },
        // Legacy-origin fallback stays available within the input bounds.
        Scenario {
            eligible: [false, false],
            prices: ["0.81", "0.81"],
            volumes: ["1", "1"],
            cap: "1",
            failure: None,
        },
        Scenario {
            eligible: [true, true],
            prices: ["0.810001", "0.810001"],
            volumes: ["1.000000504567", "1.000000504567"],
            cap: "1",
            failure: Some((1, "exceeds max_order_notional")),
        },
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let mut server = Server::new();
        let _channel_guard = TestChannelGuard::for_server(&server);
        let _cfg_guard = EnvGuard::set("SC_CONFIG_DIR", tmp.path().to_string_lossy().to_string());
        let mut config = sample_config();
        config.trade_controls = Some(crate::config::TradeControlsConfig {
            max_order_notional: Some(scenario.cap.into()),
            ..Default::default()
        });
        ensure_runtime_dpop_key(&config);
        let mut sessions = SessionManager::new(&config).unwrap();
        sessions.save_active(&sample_stored_session(crate::channel::current_env())).unwrap();
        let mut command = "sc broker trade sell --isin DE0007100000 --shares 1.234567 --venue eix --json".to_string();
        let mut saved_bytes = None;
        let mut confirmation_id = None;
        for phase in 1..=2 {
            let index = phase - 1;
            let mut tradability = eix_tradability_response();
            tradability["data"]["account"]["brokerPortfolio"]["security"]["featuresByVenue"][0]["features"]["isFractionalTradingEligible"] = json!(scenario.eligible[index]);
            let mut tick: Value = serde_json::from_str(&trade_preparation_tick_response(10.0)).unwrap();
            tick["data"]["account"]["brokerPortfolio"]["security"]["quoteTick"]["bidPrice"] = serde_json::from_str(scenario.prices[index]).unwrap();
            let resolve = server.mock("POST", "/").match_body(Matcher::Regex("ResolveBrokerIds".into()))
                .with_status(200).with_header("content-type", "application/json")
                .with_body(json!({"data":{"account":{"id":"person-1","brokerPortfolios":[{"id":"portfolio-1","configuration":"SINGLE"}]}}}).to_string()).expect(1).create();
            let gate = server.mock("POST", "/").match_body(Matcher::Regex("getTradingTradability".into()))
                .with_status(200).with_header("content-type", "application/json")
                .with_body(tradability.to_string()).expect(1).create();
            let quote = server.mock("POST", "/").match_body(Matcher::Regex("getSecurityTick".into()))
                .with_status(200).with_header("content-type", "application/json")
                .with_body(tick.to_string()).expect(1).create();
            let volume: Value = if scenario.eligible[index] {
                serde_json::from_str(scenario.volumes[index]).unwrap()
            } else {
                json!(scenario.volumes[index].parse::<f64>().unwrap())
            };
            let costs = server.mock("POST", "/")
                .match_body(graphql_variables_matcher("getSingleTradeExAnteCost", json!({"numberOfShares": 1.234567, "estimatedOrderVolume": volume})))
                .with_status(200).with_header("content-type", "application/json")
                .with_body(trade_preparation_ex_ante_response()).expect(1).create();
            let failure = scenario.failure.filter(|(failed_phase, _)| *failed_phase == phase);
            let order = server.mock("POST", "/").match_body(Matcher::Regex("placeOrder".into()))
                .with_status(200).with_header("content-type", "application/json")
                .with_body(json!({"data":{"placeOrder":{"brokerPortfolio":{"id":"portfolio-1"},"orderData":{"orderId":"fractional-cap-order"}}}}).to_string())
                .expect(usize::from(phase == 2 && failure.is_none())).create();
            let result = execute_test_trade_command(&command, &config, &mut sessions);
            if let Some((_, expected)) = failure {
                let error = result.unwrap_err();
                assert!(error.to_string().contains(expected), "{error:#}");
                let file = tmp.path().join("trade_confirmation_v2.json");
                if let Some(bytes) = &saved_bytes {
                    assert_eq!(&std::fs::read(file).unwrap(), bytes);
                    let stored = load_confirmation(confirmation_id.as_deref().unwrap()).unwrap().unwrap();
                    assert!(matches!(stored.submission.state, SubmissionState::Ready {}));
                } else {
                    assert!(!file.exists());
                }
            } else {
                let payload = result.unwrap();
                assert_eq!(payload["result"]["calculation"]["estimated_order_volume"], scenario.volumes[index]);
                if phase == 1 {
                    let id = payload["confirmation"]["id"].as_str().unwrap().to_string();
                    let stored = load_confirmation(&id).unwrap().unwrap();
                    assert_eq!(stored.snapshot_payload["calculation"]["exact_fractional_notional"], scenario.eligible[0]);
                    confirmation_id = Some(id);
                    saved_bytes = Some(std::fs::read(tmp.path().join("trade_confirmation_v2.json")).unwrap());
                    command = payload["confirmation"]["phase_2_command_template_json"].as_str().unwrap().to_string();
                }
            }
            for mock in [resolve, gate, quote, costs, order] {
                mock.assert();
                mock.remove();
            }
            if failure.is_some() {
                break;
            }
        }
    }
}
