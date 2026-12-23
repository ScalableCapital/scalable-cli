use clap::Parser;
use mockito::{Matcher, Server};
use serde_json::{Value, json};

use super::queries::{
    DISCOVER_OVERNIGHT_ACCOUNTS_QUERY, OVERNIGHT_SUMMARY_QUERY, OVERNIGHT_TRANSACTIONS_QUERY,
};
use crate::cli::{Cli, Commands};
use crate::config::{
    AppConfig, AuthConfig, DpopKeyBackend, EnvConfig, RuntimeAuthConfig, SessionBackendPreference,
};
use crate::session::{LoginSource, Session, SessionManager, SessionMode, StoredSession};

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
        trade_controls: None,
        access_controls: None,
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
                access_token: "overnight-test-token".into(),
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
        .match_header("authorization", "DPoP overnight-test-token")
        .match_header("dpop", Matcher::Regex("^.+\\..+\\..+$".into()))
        .match_body(Matcher::Json(
            json!({"query":query,"operation_name":operation,"variables":variables}),
        ))
        .with_body(json!({"data":data}).to_string())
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

fn account(id: &str, name: &str, configuration: Value) -> Value {
    json!({"__typename": "OvernightSavingsAccount", "id": id,
        "configuration": configuration, "personalizations": {"name": name}, "state": "ACTIVE"})
}

fn personal(id: &str) -> Value {
    account(id, "Emergency Fund", json!("SINGLE"))
}

fn junior() -> Value {
    account("junior-secret-id", "Child Secret Label", json!("JUNIOR"))
}

fn discovery(accounts: Vec<Value>) -> Value {
    json!({"account": {"savingsAccounts": accounts}})
}

fn run(
    config: &AppConfig,
    sessions: &mut SessionManager,
    transactions: bool,
    machine: bool,
    explicit: Option<&str>,
) -> anyhow::Result<Value> {
    let mut argv = vec!["sc", "overnight"];
    if transactions {
        argv.push("transactions");
    }
    if machine {
        argv.push("--json");
    }
    if let Some(id) = explicit {
        argv.extend(["--savings-account-id", id]);
    }
    let command = Cli::parse_from(argv).command;
    if machine {
        crate::run_machine_command(command, config, sessions)
    } else {
        let Commands::Overnight(args) = command else {
            unreachable!()
        };
        match super::run_overnight_command_human(args, config, sessions)? {
            super::HumanOvernightOutput::Json(payload, _) => Ok(payload),
            super::HumanOvernightOutput::Text(lines) => Ok(json!(lines)),
        }
    }
}

fn assert_personal_only(text: &str) {
    for excluded in ["junior-secret-id", "Child Secret Label"] {
        assert!(!text.contains(excluded), "excluded identity leaked: {text}");
    }
}

#[test]
fn rejected_selections_never_request_summary_or_history_or_expose_excluded_identity() {
    with_session(|config, sessions, server| {
        for transactions in [false, true] {
            for machine in [false, true] {
                for (accounts, explicit, expected) in [
                    (vec![junior()], None, "no accessible overnight accounts"),
                    (vec![], None, "no accessible overnight accounts"),
                    (
                        vec![personal("sav-1"), junior()],
                        Some("junior-secret-id"),
                        "requested ID",
                    ),
                    (vec![junior()], Some("junior-secret-id"), "requested ID"),
                    (
                        vec![personal("sav-1"), junior()],
                        Some("unknown-secret-id"),
                        "requested ID",
                    ),
                    (
                        vec![account("ambiguous", "Uncertain", Value::Null)],
                        Some("ambiguous"),
                        "requested ID",
                    ),
                    (
                        vec![personal("sav-1"), personal("sav-2"), junior()],
                        None,
                        "multiple active",
                    ),
                ] {
                    let discovery = mock_read(
                        server,
                        DISCOVER_OVERNIGHT_ACCOUNTS_QUERY,
                        "DiscoverOvernightAccounts",
                        json!({"accountId": "person-1"}),
                        discovery(accounts),
                    );
                    // Reject every post-discovery operation, including any direct-ID fallback.
                    let no_followup = server
                        .mock("POST", "/")
                        .match_body(Matcher::Regex(
                            "savingsAccountId|OvernightSummary|OvernightTransactions".into(),
                        ))
                        .expect(0)
                        .create();
                    let err = run(config, sessions, transactions, machine, explicit).unwrap_err();
                    let message = crate::machine::user_error_message(&err);
                    assert!(message.contains(expected), "{message}");
                    assert_personal_only(&message);
                    assert!(!message.contains("unknown-secret-id"));
                    if message.contains("multiple active") {
                        assert!(message.contains("sav-1 (Emergency Fund, personal)"));
                        assert!(message.contains("sav-2 (Emergency Fund, personal)"));
                    }
                    discovery.assert();
                    no_followup.assert();
                }
            }
        }
    });
}

#[test]
fn personal_summary_and_history_preserve_auto_and_explicit_selection_in_both_views() {
    with_session(|config, sessions, server| {
        for transactions in [false, true] {
            for machine in [false, true] {
                for explicit in [None, Some("sav-1")] {
                    for mixed in [false, true] {
                        let mut accounts = vec![personal("sav-1")];
                        if mixed {
                            accounts.push(junior());
                        }
                        let discovery = mock_read(
                            server,
                            DISCOVER_OVERNIGHT_ACCOUNTS_QUERY,
                            "DiscoverOvernightAccounts",
                            json!({"accountId": "person-1"}),
                            discovery(accounts),
                        );
                        let (query, operation, variables, data) = if transactions {
                            (
                                OVERNIGHT_TRANSACTIONS_QUERY,
                                "OvernightTransactions",
                                json!({"accountId": "person-1", "savingsAccountId": "sav-1", "input": {
                                    "pageSize": 20, "cursor": null, "type": null, "searchTerm": null,
                                    "fromTime": null, "toTime": null}}),
                                json!({"id": "sav-1", "moreTransactions": {"cursor": null, "total": 0, "transactions": []}}),
                            )
                        } else {
                            (
                                OVERNIGHT_SUMMARY_QUERY,
                                "OvernightSummary",
                                json!({"accountId": "person-1", "savingsAccountId": "sav-1"}),
                                json!({"id": "sav-1", "totalAmount": "123.45", "interests": {
                                    "depositInterestRate": "0.02", "currentAccruedAmount": "0.01",
                                    "currentInterestBearingAmount": "123.44", "depositAccruedLifetimeAmount": "1.23",
                                    "estimatedNextPayoutAmount": "0.05"}}),
                            )
                        };
                        let read = mock_read(
                            server,
                            query,
                            operation,
                            variables,
                            json!({"account": {"savingsAccount": data}}),
                        );
                        let output =
                            run(config, sessions, transactions, machine, explicit).unwrap();
                        assert_personal_only(&output.to_string());
                        if machine || transactions {
                            assert_eq!(output["savings_account_id"], "sav-1");
                            assert_eq!(
                                output["account"],
                                json!({"display_name": "Emergency Fund", "owner_kind": "personal", "is_active": true})
                            );
                            assert_eq!(
                                output["selection"]["account"],
                                if explicit.is_some() {
                                    "explicit"
                                } else {
                                    "auto_resolve"
                                }
                            );
                            if transactions {
                                assert_eq!(output["result"]["count"], 0);
                                assert_eq!(output["result"]["input"]["pageSize"], 20);
                                assert!(output["result"]["input_fingerprint"].is_string());
                            } else {
                                assert_eq!(output["result"]["balance"], "123.45");
                                assert_eq!(output["result"]["interest_rate"], "0.02");
                            }
                        } else {
                            let lines = output.as_array().unwrap();
                            assert!(lines.contains(&json!("savings_account_id: sav-1")));
                            assert!(lines.contains(&json!("owner_kind: personal")));
                            assert!(lines.contains(&json!("balance: 123.45")));
                        }
                        discovery.assert();
                        read.assert();
                    }
                }
            }
        }
    });
}
