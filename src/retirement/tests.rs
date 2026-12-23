use super::*;
use crate::config::{
    AuthConfig, DpopKeyBackend, EnvConfig, RuntimeAuthConfig, SessionBackendPreference,
};
use crate::session::{LoginSource, Session, SessionMode, StoredSession};
use mockito::{Matcher, Server};
use serde_json::value::RawValue;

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
        access_controls: None,
        trade_controls: None,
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
                access_token: "retirement-test-token".into(),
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
        .match_header("authorization", "DPoP retirement-test-token")
        .match_header("dpop", Matcher::Regex("^.+\\..+\\..+$".into()))
        .match_body(Matcher::Json(
            json!({"query":query,"operation_name":operation,"variables":variables}),
        ))
        .with_body(data.to_string())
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

fn product(id: &str) -> Value {
    json!({"id":id, "type":"STANDARD_RETIREMENT","configuration":"SINGLE","name":"  Pension  ",
        "productOffering":null,"state":"INVESTED","accountOpeningStatus":"ACCOUNT_OPENED"})
}

fn discovery(items: Vec<Value>) -> Value {
    json!({"productList":{"single":items}})
}

fn response(items: Vec<Value>, id: Option<&str>) -> Value {
    let Selection::Respond(result) = select(&discovery(items), id).unwrap() else {
        panic!("unexpected detail read")
    };
    result
}

#[test]
fn discovery_never_selects_ineligible_or_ambiguous_products() {
    let mut excluded = vec![];
    for (field, value) in [
        ("configuration", "JUNIOR"),
        ("configuration", "JOINT"),
        ("type", "BROKER"),
        ("state", "ABANDONED"),
        ("state", "FULLY_CANCELLED"),
        ("state", "CANCELLATION_FINISHED"),
        ("state", "CANCELLED_BY_USER"),
    ] {
        let mut p = product(value);
        p[field] = json!(value);
        excluded.push(p);
    }
    assert_eq!(
        response(excluded.clone(), Some("JUNIOR"))["status"],
        "no_retirement_account"
    );
    assert!(
        crate::retirement::render(&response(vec![], None))
            .join("\n")
            .contains("You have no personal Retirement account")
    );
    excluded.push(product("a"));
    let stale = response(excluded, Some("JUNIOR"));
    assert_eq!(stale["status"], "select_account");
    assert_eq!(stale["accounts"].as_array().unwrap().len(), 1);
    assert_eq!(stale["accounts"][0]["product_id"], "a");
    assert!(select(&discovery(vec![product("a"), product("a")]), None).is_err());
    assert!(select(&json!({"productList":null}), None).is_err());
    for field in ["configuration", "type", "name", "productOffering"] {
        let mut malformed = product("b");
        malformed.as_object_mut().unwrap().remove(field);
        assert!(
            select(&discovery(vec![product("a"), malformed]), None).is_err(),
            "{field}"
        );
    }
}

#[test]
fn labelled_choices_and_pending_accounts_do_not_read_financial_details() {
    let mut second = product("b");
    second["type"] = json!("SELF_DIRECTED_RETIREMENT");
    second["name"] = Value::Null;
    second["productOffering"] = json!({"displayName":"  Flexible  "});
    second["accountOpeningStatus"] = json!("PENDING_ACCOUNT_OPENING");
    let items = vec![product("a"), second];
    let choices = response(items.clone(), None);
    assert_eq!(choices["accounts"][0]["display_name"], "Pension");
    assert_eq!(choices["accounts"][1]["display_name"], "Flexible");
    let pending = response(items, Some("b"));
    assert_eq!(pending["status"], "account_opening");
    assert_eq!(pending["account"], choices["accounts"][1]);
    let rendered_choices = crate::retirement::render(&choices);
    let rendered_pending = crate::retirement::render(&pending);
    assert!(rendered_choices.iter().any(|line| {
        line == "Flexible (b) | SELF_DIRECTED_RETIREMENT | PENDING_ACCOUNT_OPENING"
    }));
    assert!(rendered_choices.last().unwrap().contains("--product-id"));
    assert_eq!(rendered_pending.len(), 2);
    assert_eq!(rendered_pending[1], rendered_choices[2]);
}

#[test]
fn partial_results_require_matching_nulls_and_no_other_error() {
    let data=RawValue::from_string(r#"{"product":{"performance":null,"inventory":{"currency":null,"timestampUtc":null,"totalValuation":12.001}}}"#.into()).unwrap();
    let error = json!({"path":["product","inventory","currency"],"extensions":{"code":"SERVICE_UNAVAILABLE"}});
    let warnings = partial::recover(
        &data,
        &json!([error,error,{"path":["product","inventory","timestampUtc","time"]}]),
    )
    .unwrap();
    assert_eq!(warnings.len(), 2);
    assert!(warnings[0].contains("currency"));
    assert!(warnings[1].contains("timestamp"));
    for other in [
        json!({"path":["product"]}),
        json!({"path":["product","cashPosition"]}),
        json!({"path":["product","inventory","totalValuation"]}),
        json!({"path":["product","performance"],"errorCode":"FORBIDDEN"}),
        json!({"path":["product","performance"],"extensions":{"code":"UNAUTHENTICATED"}}),
    ] {
        assert!(partial::recover(&data, &json!([error, other])).is_none());
    }
}

#[test]
fn explicit_choice_reads_only_the_selected_self_directed_account() {
    with_session(|config, sessions, server| {
        let mut second = product("b");
        second["type"] = json!("SELF_DIRECTED_RETIREMENT");
        let list = mock_read(
            server,
            PRODUCTS,
            "RetirementProducts",
            json!({"personId":"person-1"}),
            json!({"data":discovery(vec![product("a"), second])}),
        );
        let detail = mock_read(
            server,
            OVERVIEW,
            "RetirementOverview",
            json!({"productId":"b"}),
            json!({"data":{"product":{
                "id":"b", "__typename":"SelfDirectedRetirementProduct", "configuration":"SINGLE",
                "state":"FUNDED", "accountOpeningStatus":"ACCOUNT_OPENED", "performance":null,
                "inventory":null, "withdrawalPlan":null,
                "cashPosition":{"buyingPower":{"cashBalance":"5.50","cashAvailableToInvest":"4.75"}}
            }}}),
        );
        let result = execute(
            Command::Overview {
                json: true,
                product_id: Some("b".into()),
            },
            config,
            sessions,
        )
        .unwrap();
        assert_eq!(result["account"]["product_id"], "b");
        assert_eq!(result["cash_available_to_invest"], "4.75");
        assert_eq!(result["unavailable_sections"], json!([]));
        assert!(
            crate::retirement::render(&result)
                .join("\n")
                .contains("Cash available to invest: 4.75")
        );
        list.assert();
        detail.assert();
    });
}

#[test]
fn read_only_session_rediscovers_membership_and_preserves_partial_data() {
    with_session(|config, sessions, server| {
        let run = |sessions: &mut SessionManager, id: Option<&str>| {
            execute(
                Command::Overview {
                    json: true,
                    product_id: id.map(str::to_owned),
                },
                config,
                sessions,
            )
        };
        for code in ["INTERNAL_SERVER_ERROR", "FORBIDDEN"] {
            let list = mock_read(
                server,
                PRODUCTS,
                "RetirementProducts",
                json!({"personId":"person-1"}),
                json!({"data":discovery(vec![product("a")])}),
            );
            let detail = mock_read(
                server,
                OVERVIEW,
                "RetirementOverview",
                json!({"productId":"a"}),
                json!({
                    "data":{"product":{"id":"a","__typename":"StandardRetirementProduct","state":"INVESTED","configuration":"SINGLE",
                        "accountOpeningStatus":"ACCOUNT_OPENED","performance":null,"inventory":null,"assetAllocation":null,
                        "withdrawalPlan":null,"cashPosition":{"buyingPower":{"cashBalance":0}}}},
                    "errors":[{"path":["product","performance"],"extensions":{"code":code}}]
                }),
            );
            let result = run(sessions, None);
            if code == "FORBIDDEN" {
                assert!(result.is_err());
            } else {
                let data = result.unwrap();
                assert_eq!(data["cash_balance"], "0");
                assert!(data["returns"].is_null());
                assert_eq!(data["unavailable_sections"].as_array().unwrap().len(), 1);
                assert!(
                    crate::retirement::render(&data)
                        .join("\n")
                        .contains("Returns: <unavailable>")
                );
                assert!(
                    crate::retirement::render(&data)
                        .join("\n")
                        .contains("Note: Account value and returns are currently unavailable.")
                );
            }
            list.assert();
            detail.assert();
        }
        let changed = mock_read(
            server,
            PRODUCTS,
            "RetirementProducts",
            json!({"personId":"person-1"}),
            json!({"data":discovery(vec![product("b")])}),
        );
        let data = run(sessions, Some("a")).unwrap();
        assert_eq!(data["status"], "select_account");
        assert_eq!(data["accounts"][0]["product_id"], "b");
        changed.assert();
    });
}
