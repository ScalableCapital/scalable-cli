use super::*;
use crate::overnight::queries::OvernightTransactionsOptions;
use serde_json::{Value, json};

fn discovery_account(id: &str, configuration: Value) -> Value {
    json!({
        "__typename": "OvernightSavingsAccount", "id": id,
        "configuration": configuration, "state": "ACTIVE",
        "personalizations": {"name": "Emergency Fund"}
    })
}

#[test]
fn discovery_projects_only_confirmed_personal_overnight_accounts() {
    let mut fixed = discovery_account("fixed-1", json!("SINGLE"));
    fixed["__typename"] = json!("FixedTermSavingsAccount");
    let response = json!({"account": {"savingsAccounts": [
        discovery_account("sav-2", json!("SINGLE")),
        discovery_account("junior-secret-id", json!("JUNIOR")),
        fixed
    ]}});
    let projected = project_overnight_discovery_response(&response).unwrap();
    assert_eq!(
        projected,
        vec![DiscoveredOvernightAccount {
            savings_account_id: "sav-2".into(),
            display_name: "Emergency Fund".into(),
            owner_kind: OvernightOwnerKind::Personal,
            is_active: true,
        }]
    );
}

#[test]
fn discovery_excludes_junior_only_and_ambiguous_ownership() {
    for configuration in [
        json!("JUNIOR"),
        json!("JOINT"),
        json!("UNKNOWN"),
        Value::Null,
        json!(true),
        json!({}),
    ] {
        let response = json!({"account": {"savingsAccounts": [
            discovery_account("excluded", configuration)
        ]}});
        assert!(
            project_overnight_discovery_response(&response)
                .unwrap()
                .is_empty()
        );
    }
    let mut missing = discovery_account("excluded", json!("SINGLE"));
    missing.as_object_mut().unwrap().remove("configuration");
    assert!(
        project_overnight_discovery_response(&json!({"account": {
            "savingsAccounts": [missing]
        }}))
        .unwrap()
        .is_empty()
    );
}

#[test]
fn discovery_preserves_personal_names_states_sorting_and_deduplication() {
    let mut fallback = discovery_account("sav-1", json!("SINGLE"));
    fallback["personalizations"] = Value::Null;
    fallback["state"] = json!("PENDING");
    let mut malformed = discovery_account("broken", json!("SINGLE"));
    malformed.as_object_mut().unwrap().remove("state");
    let projected = project_overnight_discovery_response(&json!({"account": {"savingsAccounts": [
        discovery_account("sav-2", json!("SINGLE")), fallback, malformed,
        discovery_account("sav-2", json!("SINGLE"))
    ]}}))
    .unwrap();
    assert_eq!(projected.len(), 2);
    assert_eq!(projected[0].savings_account_id, "sav-1");
    assert_eq!(projected[0].display_name, "Overnight");
    assert!(!projected[0].is_active);
    assert_eq!(projected[1].savings_account_id, "sav-2");
    assert!(projected[1].is_active);
}

#[test]
fn project_overnight_summary_maps_expected_fields() {
    let input = OvernightSummaryInput::new("person-1", "sav-1").expect("input");
    let response = json!({
        "account": {
            "savingsAccount": {
                "id": "sav-1",
                "interests": {
                    "currentAccruedAmount": "1.23",
                    "currentInterestBearingAmount": "1000",
                    "depositAccruedLifetimeAmount": "12.34",
                    "depositInterestRate": "0.02",
                    "estimatedNextPayoutAmount": "0.98",
                    "nextPayoutDate": {
                        "epochSecond": 0
                    }
                },
                "nextPayoutDate": {
                    "epochSecond": 0
                },
                "totalAmount": "1001.23"
            }
        }
    });

    let projected = project_overnight_summary_response(&input, &response).expect("project");

    assert_eq!(projected["balance"], "1001.23");
    assert_eq!(projected["current_accrued_amount"], "1.23");
    assert_eq!(projected["current_interest_bearing_amount"], "1000");
    assert_eq!(projected["deposit_accrued_lifetime_amount"], "12.34");
    assert_eq!(projected["interest_rate"], "0.02");
    assert_eq!(projected["estimated_next_payout_amount"], "0.98");
    assert_eq!(projected["next_payout_date"], "1970-01-01T00:00:00+00:00");
    assert!(
        projected
            .get("effective_yearly_deposit_interest_rate")
            .is_none()
    );
    assert!(projected.get("granted_overdraft_interest_rate").is_none());
    assert!(projected.get("current_deposit_interest_schemes").is_none());
}

#[test]
fn project_overnight_summary_allows_missing_next_payout_date() {
    let input = OvernightSummaryInput::new("person-1", "sav-1").expect("input");
    let response = json!({
        "account": {
            "savingsAccount": {
                "id": "sav-1",
                "interests": {
                    "currentAccruedAmount": "1.23",
                    "currentInterestBearingAmount": "1000",
                    "depositAccruedLifetimeAmount": "12.34",
                    "depositInterestRate": "0.02",
                    "estimatedNextPayoutAmount": "0.98"
                },
                "totalAmount": "1001.23"
            }
        }
    });

    let projected = project_overnight_summary_response(&input, &response).expect("project");

    assert_eq!(projected["next_payout_date"], Value::Null);
}

#[test]
fn project_overnight_summary_rejects_missing_interests() {
    let input = OvernightSummaryInput::new("person-1", "sav-1").expect("input");
    let response = json!({
        "account": {
            "savingsAccount": {
                "id": "sav-1",
                "totalAmount": "1001.23"
            }
        }
    });

    let err = project_overnight_summary_response(&input, &response).expect_err("project");
    assert!(err.to_string().contains("account.savingsAccount.interests"));
}

#[test]
fn project_overnight_transactions_maps_cash_transaction_page_in_backend_order() {
    let input = overnight_transactions_input();
    let response = json!({
        "account": {
            "savingsAccount": {
                "id": "sav-1",
                "moreTransactions": {
                    "cursor": "next-page",
                    "total": 2,
                    "transactions": [
                        {
                            "id": "tx-2",
                            "currency": "EUR",
                            "type": "CASH_TRANSACTION",
                            "status": "CONFIRMED",
                            "isCancellation": false,
                            "lastEventDateTime": "2026-03-02T12:00:00Z",
                            "description": "Interest",
                            "cashTransactionType": "INTEREST",
                            "amount": "1.23",
                            "custodian": "BAADER_BANK",
                            "relatedIsin": null
                        },
                        {
                            "id": "tx-1",
                            "currency": "EUR",
                            "type": "CASH_TRANSACTION",
                            "status": "SETTLED",
                            "isCancellation": false,
                            "lastEventDateTime": null,
                            "description": "Deposit",
                            "cashTransactionType": "DEPOSIT",
                            "amount": "100.00",
                            "custodian": null,
                            "relatedIsin": null
                        }
                    ]
                }
            }
        }
    });

    let projected = project_overnight_transactions_response(&input, &response).expect("project");

    assert_eq!(projected["cursor"], "next-page");
    assert_eq!(projected["total"], 2);
    assert_eq!(projected["count"], 2);
    assert_eq!(projected["items"][0]["id"], "tx-2");
    assert_eq!(projected["items"][1]["id"], "tx-1");
    assert_eq!(projected["items"][0]["cash_transaction_type"], "INTEREST");
}

#[test]
fn project_overnight_transactions_rejects_mismatched_account_id() {
    let input = overnight_transactions_input();
    let response = json!({
        "account": {
            "savingsAccount": {
                "id": "sav-2",
                "moreTransactions": {"cursor": null, "total": 0, "transactions": []}
            }
        }
    });

    let err = project_overnight_transactions_response(&input, &response)
        .expect_err("account mismatch should fail");
    assert!(err.to_string().contains("did not match"));
}

#[test]
fn project_overnight_transactions_accepts_empty_page() {
    let input = overnight_transactions_input();
    let response = json!({
        "account": {
            "savingsAccount": {
                "id": "sav-1",
                "moreTransactions": {"cursor": null, "total": 0, "transactions": []}
            }
        }
    });

    let projected = project_overnight_transactions_response(&input, &response).expect("project");

    assert_eq!(projected["cursor"], Value::Null);
    assert_eq!(projected["total"], 0);
    assert_eq!(projected["count"], 0);
    assert_eq!(projected["items"], json!([]));
}

#[test]
fn project_overnight_transactions_rejects_malformed_page_shape() {
    let input = overnight_transactions_input();
    let malformed_responses = [
        json!({"account": {"savingsAccount": {"id": "sav-1"}}}),
        json!({"account": {"savingsAccount": {"id": "sav-1", "moreTransactions": {"total": 1, "transactions": {}}}}}),
        json!({"account": {"savingsAccount": {"id": "sav-1", "moreTransactions": {"transactions": []}}}}),
        json!({"account": {"savingsAccount": {"id": "sav-1", "moreTransactions": {"total": null, "transactions": []}}}}),
    ];

    for response in malformed_responses {
        assert!(project_overnight_transactions_response(&input, &response).is_err());
    }
}

fn overnight_transactions_input() -> OvernightTransactionsInput {
    let options =
        OvernightTransactionsOptions::new(20, None, &[], None, None, None).expect("options");
    OvernightTransactionsInput::new("person-1", "sav-1", options).expect("input")
}
