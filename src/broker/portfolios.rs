use anyhow::Result;
use serde_json::{Value, json};

pub(crate) const RESOLVE_BROKER_IDS_QUERY: &str = r#"
query ResolveBrokerIds($id: ID!) {
  account(id: $id) {
    id
    brokerPortfolios {
      id
      configuration
    }
  }
}
"#;

// Person/product membership can include related products. Only confirmed SINGLE
// configuration belongs in CLI discovery, candidate lists, and automatic selection.
pub(crate) fn personal_portfolio_ids(response: &Value) -> Result<Vec<String>> {
    let account = response
        .get("account")
        .and_then(Value::as_object)
        .ok_or_else(|| anyhow::anyhow!("Broker response invalid: missing account"))?;
    let broker_portfolios = account
        .get("brokerPortfolios")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            anyhow::anyhow!("Broker response invalid: missing account.brokerPortfolios")
        })?;

    let portfolio_ids = broker_portfolios
        .iter()
        .filter(|portfolio| {
            portfolio.get("configuration").and_then(Value::as_str) == Some("SINGLE")
        })
        .map(|portfolio| {
            portfolio
                .get("id")
                .and_then(Value::as_str)
                .map(ToString::to_string)
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "Broker response invalid: account.brokerPortfolios[].id must be a string"
                    )
                })
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(normalize_portfolio_ids(portfolio_ids))
}

pub(crate) fn project_accessible_broker_portfolios_response(response: &Value) -> Result<Value> {
    let portfolio_ids = personal_portfolio_ids(response)?;

    let (status, auto_resolved_portfolio_id) = match portfolio_ids.as_slice() {
        [] => ("none_available", None),
        [portfolio_id] => ("auto_resolved", Some(portfolio_id.clone())),
        _ => ("selection_required", None),
    };
    let portfolios = portfolio_ids
        .into_iter()
        .map(|portfolio_id| json!({ "portfolio_id": portfolio_id }))
        .collect::<Vec<_>>();

    Ok(json!({
        "portfolios": portfolios,
        "resolution": {
            "status": status,
            "auto_resolved_portfolio_id": auto_resolved_portfolio_id,
        },
    }))
}

pub(crate) fn normalize_portfolio_ids(portfolio_ids: Vec<String>) -> Vec<String> {
    let mut portfolio_ids = portfolio_ids
        .into_iter()
        .map(|portfolio_id| portfolio_id.trim().to_string())
        .filter(|portfolio_id| !portfolio_id.is_empty())
        .collect::<Vec<_>>();
    portfolio_ids.sort();
    portfolio_ids.dedup();
    portfolio_ids
}

#[cfg(test)]
mod tests {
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
            let payload = crate::broker_query_execution::execute_broker_portfolios(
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
            let selection = crate::broker_shared::resolve_broker_ids(
                &mut sessions,
                crate::channel::current_env(),
                &crate::channel::current_env_config(),
                &mut session,
                crate::graphql::GraphqlAccessContext::default(),
                &crate::channel::current_dpop_runtime_options(&config),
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
            let context = crate::broker_commands::bootstrap_broker_context_after_login(
                &mut sessions,
                crate::channel::current_env(),
                &crate::channel::current_env_config(),
                &crate::channel::current_dpop_runtime_options(&config),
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
