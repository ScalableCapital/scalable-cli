use super::*;

fn project_accessible_broker_portfolios_response(response: &Value) -> Result<Value> {
    Ok(PortfolioDiscovery::from_response(&AppConfig::default(), response)?.payload())
}

#[cfg(test)]
mod projection_tests {
    use super::*;

    #[test]
    fn accessible_broker_portfolios_reports_none_available() {
        let projected = project_accessible_broker_portfolios_response(&json!({
            "account": {
                "id": "person-1",
                "brokerPortfolios": [],
            }
        }))
        .expect("project accessible portfolios");

        assert_eq!(projected["portfolios"], json!([]));
        assert_eq!(projected["resolution"]["status"], "none_available");
        assert_eq!(
            projected["resolution"]["auto_resolved_portfolio_id"],
            Value::Null
        );
    }

    #[test]
    fn accessible_broker_portfolios_auto_resolves_one_distinct_id() {
        let projected = project_accessible_broker_portfolios_response(&json!({
            "account": {
                "id": "person-1",
                "brokerPortfolios": [
                    {"id": " portfolio-1 ", "configuration": "SINGLE"},
                    {"id": "portfolio-1", "configuration": "SINGLE"},
                    {"id": "", "configuration": "SINGLE"},
                ],
            }
        }))
        .expect("project accessible portfolios");

        assert_eq!(
            projected["portfolios"],
            json!([{"portfolio_id": "portfolio-1"}])
        );
        assert_eq!(projected["resolution"]["status"], "auto_resolved");
        assert_eq!(
            projected["resolution"]["auto_resolved_portfolio_id"],
            "portfolio-1"
        );
    }

    #[test]
    fn accessible_broker_portfolios_requires_selection_for_multiple_ids() {
        let projected = project_accessible_broker_portfolios_response(&json!({
            "account": {
                "id": "person-1",
                "brokerPortfolios": [
                    {"id": "portfolio-2", "configuration": "SINGLE"},
                    {"id": "portfolio-1", "configuration": "SINGLE"},
                    {"id": "portfolio-2", "configuration": "SINGLE"},
                ],
            }
        }))
        .expect("project accessible portfolios");

        assert_eq!(
            projected["portfolios"],
            json!([
                {"portfolio_id": "portfolio-1"},
                {"portfolio_id": "portfolio-2"},
            ])
        );
        assert_eq!(projected["resolution"]["status"], "selection_required");
        assert_eq!(
            projected["resolution"]["auto_resolved_portfolio_id"],
            Value::Null
        );
    }

    #[test]
    fn accessible_broker_portfolios_rejects_malformed_upstream_shapes() {
        let cases = [
            (json!({"account": null}), "missing account"),
            (
                json!({"account": {"id": "person-1"}}),
                "missing account.brokerPortfolios",
            ),
            (
                json!({
                    "account": {
                        "id": "person-1",
                        "brokerPortfolios": {"id": "portfolio-1"},
                    }
                }),
                "missing account.brokerPortfolios",
            ),
            (
                json!({
                    "account": {
                        "id": "person-1",
                        "brokerPortfolios": [{"id": 123, "configuration": "SINGLE"}],
                    }
                }),
                "account.brokerPortfolios[].id must be a string",
            ),
        ];

        for (response, expected_message) in cases {
            let error = project_accessible_broker_portfolios_response(&response)
                .expect_err("malformed upstream response should fail closed");
            assert!(error.to_string().contains(expected_message));
            assert_eq!(
                crate::machine::classify_error(&error).code,
                "broker_response_invalid"
            );
        }
    }
}

#[cfg(test)]
mod ownership_tests {
    use super::*;
    use crate::broker::http_test_support::*;
    use crate::session::SessionManager;
    use mockito::{Matcher, Server};

    #[test]
    fn failed_login_discovery_keeps_account_context_without_selecting_a_portfolio() {
        let mut server = Server::new();
        let _channel = TestChannelGuard::for_server(&server);
        for (status, body) in [(500, "unavailable"), (200, r#"{"data":{"account":null}}"#)] {
            let tmp = tempfile::tempdir().unwrap();
            let _dir = EnvGuard::set("SC_CONFIG_DIR", tmp.path().to_string_lossy().into());
            let config = sample_config();
            ensure_runtime_dpop_key(&config);
            let mut sessions = SessionManager::new(&config).unwrap();
            sessions
                .save_active(&sample_stored_session(crate::channel::current_env()))
                .unwrap();
            let discovery = server
                .mock("POST", "/")
                .with_status(status)
                .with_body(body)
                .expect(1)
                .create();
            let context = context::bootstrap_broker_context_after_login(
                &mut sessions,
                crate::channel::current_env(),
                &crate::channel::current_env_config(),
                &config,
            )
            .unwrap();
            assert_eq!(context.account_id, "person-1");
            assert_eq!(context.portfolio_id, None);
            assert_eq!(
                crate::broker_context::load_context().unwrap().unwrap(),
                context
            );
            discovery.assert();
        }
    }

    #[test]
    fn explicit_and_saved_selection_apply_policy_without_discovery_or_context_changes() {
        let mut server = Server::new();
        let _channel = TestChannelGuard::for_server(&server);
        let tmp = tempfile::tempdir().unwrap();
        let _dir = EnvGuard::set("SC_CONFIG_DIR", tmp.path().to_string_lossy().into());
        let mut config = sample_config();
        config.access_controls = Some(crate::config::AccessControlsConfig {
            allowed_broker_portfolio_ids: Some(vec!["permitted".into()]),
        });
        ensure_runtime_dpop_key(&config);
        let mut sessions = SessionManager::new(&config).unwrap();
        sessions
            .save_active(&sample_stored_session(crate::channel::current_env()))
            .unwrap();
        let no_requests = server.mock("POST", "/").expect(0).create();
        for saved in ["denied-secret", "permitted"] {
            crate::broker_context::save_context(crate::broker_context::BrokerContext {
                account_id: "selected-account".into(),
                portfolio_id: Some(saved.into()),
            })
            .unwrap();
            let path = crate::broker_context::context_file_path().unwrap();
            let before = std::fs::read(&path).unwrap();
            for explicit in [
                None,
                Some(" permitted "),
                Some("denied-secret"),
                Some("PERMITTED"),
            ] {
                let mut session = sessions.load_required_active().unwrap().session;
                let result = resolve_broker_ids(
                    &mut sessions,
                    crate::channel::current_env(),
                    &crate::channel::current_env_config(),
                    &mut session,
                    crate::graphql::GraphqlAccessContext::default(),
                    &config,
                    explicit,
                );
                if explicit.map(str::trim).unwrap_or(saved) == "permitted" {
                    let result = result.unwrap();
                    assert_eq!(result.portfolio_id, "permitted");
                    assert_eq!(result.account_id, "selected-account");
                    assert_eq!(
                        result.portfolio_source,
                        if explicit.is_some() {
                            "explicit"
                        } else {
                            "selected_context"
                        }
                    );
                } else {
                    let error = result.unwrap_err();
                    let diagnostic = crate::machine::classify_error(&error);
                    assert_eq!(diagnostic.code, "broker_portfolio_not_allowed");
                    assert_eq!(diagnostic.exit_code, 10);
                    assert!(!error.to_string().contains("denied-secret"));
                }
                assert_eq!(std::fs::read(&path).unwrap(), before);
            }
        }
        no_requests.assert();
    }

    #[test]
    fn allowlist_filters_listing_automatic_selection_and_login_bootstrap() {
        let mut server = Server::new();
        let _channel = TestChannelGuard::for_server(&server);
        for allowed in [
            None,
            Some(vec![]),
            Some(vec!["p-1"]),
            Some(vec!["p-0", "p-1"]),
            Some(vec!["unavailable"]),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let _dir = EnvGuard::set("SC_CONFIG_DIR", tmp.path().to_string_lossy().into());
            let mut config = sample_config();
            config.access_controls = Some(crate::config::AccessControlsConfig {
                allowed_broker_portfolio_ids: allowed
                    .clone()
                    .map(|ids| ids.into_iter().map(String::from).collect()),
            });
            ensure_runtime_dpop_key(&config);
            let mut sessions = SessionManager::new(&config).unwrap();
            sessions
                .save_active(&sample_stored_session(crate::channel::current_env()))
                .unwrap();
            let expected = ["p-0", "p-1"]
                .into_iter()
                .filter(|id| allowed.as_ref().is_none_or(|ids| ids.contains(id)))
                .collect::<Vec<_>>();
            let mock = server
                .mock("POST", "/")
                .match_body(Matcher::PartialJson(
                    json!({"operation_name": "ResolveBrokerIds"}),
                ))
                .with_body(
                    json!({"data":{"account":{"id":"person-1","brokerPortfolios":[
                        {"id":"p-0","configuration":"SINGLE"},
                        {"id":"p-1","configuration":"SINGLE"},
                        {"id":"related-secret","configuration":"JUNIOR"}
                    ]}}})
                    .to_string(),
                )
                .expect(if allowed.as_ref().is_some_and(Vec::is_empty) {
                    0
                } else {
                    3
                })
                .create();
            let payload = crate::broker::portfolios::execute_broker_portfolios(
                crate::cli::BrokerPortfoliosArgs { json: true },
                &config,
                &mut sessions,
            )
            .unwrap();
            assert_eq!(
                payload["portfolios"],
                json!(
                    expected
                        .iter()
                        .map(|id| json!({"portfolio_id":id}))
                        .collect::<Vec<_>>()
                )
            );
            let mut session = sessions.load_required_active().unwrap().session;
            let selected = crate::broker::portfolios::resolve_broker_ids(
                &mut sessions,
                crate::channel::current_env(),
                &crate::channel::current_env_config(),
                &mut session,
                crate::graphql::GraphqlAccessContext::default(),
                &config,
                None,
            );
            if expected.len() == 1 {
                assert_eq!(selected.unwrap().portfolio_id, expected[0]);
            } else {
                let error = selected.expect_err("selection must fail");
                let message = error.to_string();
                assert!(!message.contains("related-secret"));
                if expected.is_empty() {
                    let diagnostic = crate::machine::classify_error(&error);
                    assert_eq!(diagnostic.code, "broker_portfolio_not_allowed");
                    assert_eq!(diagnostic.exit_code, 10);
                    assert_eq!(crate::machine::print_human_error(&error), 10);
                    assert!(!message.contains("p-0"));
                    assert!(!message.contains("p-1"));
                }
            }
            let context = crate::broker::portfolios::context::bootstrap_broker_context_after_login(
                &mut sessions,
                crate::channel::current_env(),
                &crate::channel::current_env_config(),
                &config,
            )
            .unwrap();
            assert_eq!(
                context.portfolio_id.as_deref(),
                if expected.len() == 1 {
                    Some(expected[0])
                } else {
                    None
                }
            );
            mock.assert();
        }
    }

    #[test]
    fn empty_supported_discovery_keeps_missing_context_with_or_without_an_allowlist() {
        let mut server = Server::new();
        let _channel = TestChannelGuard::for_server(&server);
        for allowed in [None, Some(vec!["permitted".into()])] {
            for portfolios in [
                json!([]),
                json!([{"id":"related-secret","configuration":"JUNIOR"}]),
            ] {
                let tmp = tempfile::tempdir().unwrap();
                let _dir = EnvGuard::set("SC_CONFIG_DIR", tmp.path().to_string_lossy().into());
                let mut config = sample_config();
                config.access_controls = Some(crate::config::AccessControlsConfig {
                    allowed_broker_portfolio_ids: allowed.clone(),
                });
                ensure_runtime_dpop_key(&config);
                let mut sessions = SessionManager::new(&config).unwrap();
                sessions
                    .save_active(&sample_stored_session(crate::channel::current_env()))
                    .unwrap();
                let mock = server
                    .mock("POST", "/")
                    .with_body(
                        json!({"data":{"account":{"id":"person-1","brokerPortfolios":portfolios}}})
                            .to_string(),
                    )
                    .expect(1)
                    .create();
                let mut session = sessions.load_required_active().unwrap().session;
                let error = resolve_broker_ids(
                    &mut sessions,
                    crate::channel::current_env(),
                    &crate::channel::current_env_config(),
                    &mut session,
                    crate::graphql::GraphqlAccessContext::default(),
                    &config,
                    None,
                )
                .unwrap_err();
                assert_eq!(
                    crate::machine::classify_error(&error).code,
                    "broker_context_missing"
                );
                assert_eq!(crate::machine::print_human_error(&error), 1);
                mock.assert();
            }
        }
    }

    fn excluded(configuration: Value) -> Value {
        json!({"id": "junior-secret-id", "configuration": configuration})
    }

    #[test]
    fn discovery_excludes_junior_joint_and_uncertain_configurations() {
        for configuration in [
            json!("JUNIOR"),
            json!("JOINT"),
            json!("FUTURE"),
            Value::Null,
            json!(true),
        ] {
            for personal in [false, true] {
                let mut items = vec![
                    excluded(configuration.clone()),
                    json!({"id": "unknown-secret-id"}),
                ];
                if personal {
                    items.push(json!({"id": "p-1", "configuration": "SINGLE"}));
                }
                let payload = project_accessible_broker_portfolios_response(
                    &json!({"account": {"brokerPortfolios": items}}),
                )
                .unwrap();
                assert_eq!(
                    payload["portfolios"],
                    if personal {
                        json!([{"portfolio_id": "p-1"}])
                    } else {
                        json!([])
                    }
                );
                assert_eq!(
                    payload["resolution"]["status"],
                    if personal {
                        "auto_resolved"
                    } else {
                        "none_available"
                    }
                );
            }
        }
    }

    #[test]
    fn list_automatic_selection_and_login_bootstrap_share_personal_discovery() {
        let mut server = Server::new();
        let _channel = TestChannelGuard::for_server(&server);
        for personal_count in 0..=2 {
            let tmp = tempfile::tempdir().unwrap();
            let _config_dir = EnvGuard::set("SC_CONFIG_DIR", tmp.path().to_string_lossy().into());
            let config = sample_config();
            ensure_runtime_dpop_key(&config);
            let mut sessions = SessionManager::new(&config).unwrap();
            sessions
                .save_active(&sample_stored_session(crate::channel::current_env()))
                .unwrap();
            let mut items = vec![
                excluded(json!("JUNIOR")),
                json!({"id": "unknown-secret-id"}),
            ];
            for index in 0..personal_count {
                items.push(json!({"id": format!("p-{index}"), "configuration": "SINGLE"}));
            }
            let discovery = server.mock("POST", "/")
                .match_header("authorization", expected_authorization_header())
                .match_body(Matcher::Json(json!({"query": RESOLVE_BROKER_IDS_QUERY, "operation_name": "ResolveBrokerIds", "variables": {"id": "person-1"}})))
                .with_body(json!({"data": {"account": {"id": "person-1", "brokerPortfolios": items}}}).to_string())
                .expect(3).create();
            let payload = crate::broker::portfolios::execute_broker_portfolios(
                crate::cli::BrokerPortfoliosArgs { json: true },
                &config,
                &mut sessions,
            )
            .unwrap();
            assert_eq!(
                payload["portfolios"].as_array().unwrap().len(),
                personal_count
            );
            let mut session = sessions.load_required_active().unwrap().session;
            let selection = crate::broker::portfolios::resolve_broker_ids(
                &mut sessions,
                crate::channel::current_env(),
                &crate::channel::current_env_config(),
                &mut session,
                crate::graphql::GraphqlAccessContext::default(),
                &config,
                None,
            );
            if personal_count == 1 {
                assert_eq!(selection.unwrap().portfolio_id, "p-0");
            } else {
                let message = selection.err().unwrap().to_string();
                assert!(!message.contains("junior-secret-id"));
                assert!(!message.contains("unknown-secret-id"));
                if personal_count == 2 {
                    assert!(message.contains("p-0, p-1"));
                }
            }
            let context = crate::broker::portfolios::context::bootstrap_broker_context_after_login(
                &mut sessions,
                crate::channel::current_env(),
                &crate::channel::current_env_config(),
                &config,
            )
            .unwrap();
            assert_eq!(
                context.portfolio_id.as_deref(),
                if personal_count == 1 {
                    Some("p-0")
                } else {
                    None
                }
            );
            discovery.assert();
        }
    }
}

#[test]
fn explicit_selection_requires_supported_membership_and_matching_account() {
    let response = json!({"account": {"id": "person-1", "brokerPortfolios": [
        {"id": "portfolio-1", "configuration": "SINGLE"},
        {"id": "portfolio-2", "configuration": "SINGLE"},
        {"id": "related-portfolio", "configuration": "JUNIOR"},
        {"id": "unclassified-portfolio"}
    ]}});
    PortfolioDiscovery::from_response(&AppConfig::default(), &response)
        .unwrap()
        .ensure_supported("person-1", "portfolio-2")
        .unwrap();
    for id in [
        "related-portfolio",
        "unclassified-portfolio",
        "inaccessible-portfolio",
    ] {
        assert!(
            PortfolioDiscovery::from_response(&AppConfig::default(), &response)
                .unwrap()
                .ensure_supported("person-1", id)
                .is_err()
        );
    }
    assert!(
        PortfolioDiscovery::from_response(&AppConfig::default(), &response)
            .unwrap()
            .ensure_supported("another-person", "portfolio-2")
            .is_err()
    );
    assert!(
        PortfolioDiscovery::from_response(
            &AppConfig::default(),
            &json!({"account": {"id": "person-1"}})
        )
        .is_err()
    );
}

#[test]
fn broker_portfolios_text_covers_none_available() {
    let lines = render_broker_portfolios_text(&json!({
        "portfolios": [],
        "resolution": {
            "status": "none_available",
            "auto_resolved_portfolio_id": null,
        },
    }));

    assert_eq!(
        lines,
        vec![
            "resolution: none_available".to_string(),
            "portfolios: <none>".to_string(),
        ]
    );
}

#[test]
fn broker_portfolios_text_covers_auto_resolved() {
    let lines = render_broker_portfolios_text(&json!({
        "portfolios": [{"portfolio_id": "portfolio-1"}],
        "resolution": {
            "status": "auto_resolved",
            "auto_resolved_portfolio_id": "portfolio-1",
        },
    }));

    assert_eq!(
        lines,
        vec![
            "resolution: auto_resolved".to_string(),
            "auto_resolved_portfolio_id: portfolio-1".to_string(),
            "portfolios:".to_string(),
            "- portfolio-1".to_string(),
        ]
    );
}

#[test]
fn broker_portfolios_text_covers_selection_required() {
    let lines = render_broker_portfolios_text(&json!({
        "portfolios": [
            {"portfolio_id": "portfolio-1"},
            {"portfolio_id": "portfolio-2"},
        ],
        "resolution": {
            "status": "selection_required",
            "auto_resolved_portfolio_id": null,
        },
    }));

    assert_eq!(
        lines,
        vec![
            "resolution: selection_required".to_string(),
            "portfolios:".to_string(),
            "- portfolio-1".to_string(),
            "- portfolio-2".to_string(),
            format!(
                "Select one with `{EXECUTABLE_NAME} broker context select --portfolio-id <PORTFOLIO_ID>`."
            ),
        ]
    );
}
