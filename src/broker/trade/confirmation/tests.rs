use super::*;
use tempfile::TempDir;

struct EnvGuard {
    key: &'static str,
    original: Option<String>,
}

impl EnvGuard {
    fn set(key: &'static str, value: String) -> Self {
        let original = std::env::var(key).ok();
        unsafe {
            std::env::set_var(key, value);
        }
        Self { key, original }
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        match &self.original {
            Some(v) => unsafe {
                std::env::set_var(self.key, v);
            },
            None => unsafe {
                std::env::remove_var(self.key);
            },
        }
    }
}

fn temp_config_dir() -> (TempDir, String) {
    let tmp = tempfile::tempdir().expect("tempdir");
    let config_dir = tmp.path().to_string_lossy().to_string();
    (tmp, config_dir)
}

fn confirmation_id(nonce: &str) -> String {
    confirmation_id_from_nonce_and_checksum(nonce, "sum1")
}

fn sample_confirmation(nonce: &str) -> TradeConfirmation {
    TradeConfirmation {
        confirmation_id: confirmation_id(nonce),
        intent_checksum: "sum1".to_string(),
        nonce: nonce.to_string(),
        created_at_epoch: 1_000,
        expires_at_epoch: 1_000 + CONFIRMATION_TTL_SECONDS,
        consumed_at_epoch: None,
        submission: Submission::new(),
        env: "dev".to_string(),
        account_id: "a1".to_string(),
        portfolio_id: "p1".to_string(),
        side: "buy".to_string(),
        order_type: "market".to_string(),
        locale: "en_DE".to_string(),
        venue_override: Some("MUNC".to_string()),
        warning_version: Some("v1".to_string()),
        requires_appropriateness_warning_acknowledgement: false,
        phase1_input: ConfirmationPhase1Input {
            portfolio_id: None,
            side: "buy".to_string(),
            isin: "US0378331005".to_string(),
            amount: Some("500".to_string()),
            shares: None,
            venue: Some("MUNC".to_string()),
            order_type: "market".to_string(),
            limit_price: None,
            stop_price: None,
            trailing_stop: None,
            initial_stop_price: None,
        },
        fields: ConfirmationFields {
            isin: "US0378331005".to_string(),
            amount: Some("500".to_string()),
            currency: "EUR".to_string(),
            venue: "MUNC".to_string(),
            shares: "2".to_string(),
            entry_total: "1.2".to_string(),
            ongoing_total: "0.4".to_string(),
            exit_total: "0.3".to_string(),
            five_years_total: "5.0".to_string(),
        },
        snapshot_payload: serde_json::json!({
            "env": "dev", "account_id": "a1", "portfolio_id": "p1",
            "intent": {"side": "buy", "isin": "US0378331005", "order_type": "market", "locale": "en_DE"},
        }),
        ex_ante_costs: serde_json::json!({"entryCosts": {"total": {"amount": "1.2"}}}),
    }
}

fn reset_args(attempt: Option<&str>) -> super::super::args::BrokerTradeResetArgs {
    super::super::args::BrokerTradeResetArgs {
        attempt: attempt.map(str::to_owned),
        json: false,
    }
}

#[test]
fn reset_reports_removal_and_durability_failures_accurately() {
    let _lock = crate::lock_test_env();
    let (_tmp, config_dir) = temp_config_dir();
    let _guard = EnvGuard::set("SC_CONFIG_DIR", config_dir);
    let path = confirmation_file_path().unwrap();
    for stage in ["before_remove", "parent_sync"] {
        fs::write(&path, b"damaged-state").unwrap();
        let inspection = super::super::reset::execute(&reset_args(None)).unwrap();
        FAIL_RETIRE.with(|fault| fault.set(Some(stage)));
        let error =
            super::super::reset::execute(&reset_args(inspection["record"]["attempt"].as_str()))
                .unwrap_err();
        assert!(format!("{error:#}").contains(stage));
        if stage == "before_remove" {
            assert_eq!(fs::read(&path).unwrap(), b"damaged-state");
        } else {
            assert_eq!(
                crate::machine::classify_error(&error).code,
                "trade_reset_persistence_uncertain"
            );
            assert!(!path.exists());
            let inspected = super::super::reset::execute(&reset_args(None)).unwrap();
            assert_eq!(inspected["status"], "no_local_state");
        }
    }
}

#[test]
fn reset_cannot_retire_a_new_preview_using_the_previous_reference() {
    let _lock = crate::lock_test_env();
    let (_tmp, config_dir) = temp_config_dir();
    let _guard = EnvGuard::set("SC_CONFIG_DIR", config_dir);
    let state = TradeStateLock::acquire().unwrap();
    upsert_confirmation(&state, sample_confirmation("older"), 1_000).unwrap();
    let old = inspect_confirmation_store(&state).unwrap().unwrap();
    let newer = sample_confirmation("newer");
    upsert_confirmation(&state, newer.clone(), 1_000).unwrap();
    let before = fs::read(confirmation_file_path().unwrap()).unwrap();
    drop(state);
    let error = super::super::reset::execute(&reset_args(old["attempt"].as_str())).unwrap_err();
    assert_eq!(
        crate::machine::classify_error(&error).code,
        "trade_reset_stale"
    );
    assert_eq!(fs::read(confirmation_file_path().unwrap()).unwrap(), before);
    assert!(load_confirmation(&newer.confirmation_id).unwrap().is_some());
}

#[test]
fn reset_clears_each_saved_state_without_reusing_confirmation() {
    let _lock = crate::lock_test_env();
    let (_tmp, config_dir) = temp_config_dir();
    let _guard = EnvGuard::set("SC_CONFIG_DIR", config_dir);
    for status in [
        SubmissionState::Ready {},
        SubmissionState::InFlight {},
        SubmissionState::Retryable {},
        SubmissionState::Submitted {
            order_id: "order-1".into(),
            is_marketable: None,
        },
    ] {
        let mut confirmation = sample_confirmation("reset");
        confirmation.submission.state = status;
        {
            let state = TradeStateLock::acquire().unwrap();
            upsert_confirmation(&state, confirmation.clone(), 10_000).unwrap();
        }
        let path = confirmation_file_path().unwrap();
        let bytes = fs::read(&path).unwrap();
        let inspection = super::super::reset::execute(&reset_args(None)).unwrap();
        assert_eq!(
            fs::read(&path).unwrap(),
            bytes,
            "inspection never changes the record"
        );
        assert_eq!(inspection["record"]["scope"]["portfolio_id"], "p1");
        let reference = inspection["record"]["attempt"].as_str().unwrap();
        let cleared = super::super::reset::execute(&reset_args(Some(reference))).unwrap();
        assert_eq!(cleared["reset"], true);
        assert!(
            load_confirmation(&confirmation.confirmation_id)
                .unwrap()
                .is_none()
        );
        assert!(path.parent().unwrap().join("trade_state.lock").exists());
        let state = TradeStateLock::acquire().unwrap();
        ensure_preview_allowed(&state).unwrap();
    }
}

#[test]
fn reset_reference_changes_after_a_retry_of_the_same_confirmation() {
    let _lock = crate::lock_test_env();
    let (_tmp, config_dir) = temp_config_dir();
    let _guard = EnvGuard::set("SC_CONFIG_DIR", config_dir);
    let mut confirmation = sample_confirmation("retry-reset");
    confirmation.submission.state = SubmissionState::Retryable {};
    let state = TradeStateLock::acquire().unwrap();
    upsert_confirmation(&state, confirmation.clone(), 1_000).unwrap();
    let old = inspect_confirmation_store(&state).unwrap().unwrap();
    record_submission_state(
        &state,
        &confirmation.confirmation_id,
        SubmissionState::InFlight {},
    )
    .unwrap();
    record_submission_state(
        &state,
        &confirmation.confirmation_id,
        SubmissionState::Retryable {},
    )
    .unwrap();
    let current = fs::read(confirmation_file_path().unwrap()).unwrap();
    drop(state);
    let error = super::super::reset::execute(&reset_args(old["attempt"].as_str())).unwrap_err();
    assert_eq!(
        crate::machine::classify_error(&error).code,
        "trade_reset_stale"
    );
    assert_eq!(
        fs::read(confirmation_file_path().unwrap()).unwrap(),
        current
    );
}

#[test]
fn reset_handles_damaged_and_missing_records_without_trusting_scope() {
    let _lock = crate::lock_test_env();
    let (_tmp, config_dir) = temp_config_dir();
    let _guard = EnvGuard::set("SC_CONFIG_DIR", config_dir);
    let path = confirmation_file_path().unwrap();
    fs::write(&path, b"{\"portfolio_id\":\"untrusted\"").unwrap();
    let inspected = super::super::reset::execute(&reset_args(None)).unwrap();
    assert_eq!(inspected["record"]["state"], "damaged");
    assert!(inspected["record"]["scope"].is_null());
    super::super::reset::execute(&reset_args(inspected["record"]["attempt"].as_str())).unwrap();
    let absent = super::super::reset::execute(&reset_args(Some("old-reference"))).unwrap();
    assert_eq!(absent["status"], "no_local_state");
}

#[test]
fn reset_does_not_queue_behind_active_submission_or_remove_unreadable_state() {
    let _lock = crate::lock_test_env();
    let (_tmp, config_dir) = temp_config_dir();
    let _guard = EnvGuard::set("SC_CONFIG_DIR", config_dir);
    let state = TradeStateLock::for_submission().unwrap();
    let error = super::super::reset::execute(&reset_args(Some("any"))).unwrap_err();
    assert_eq!(
        crate::machine::classify_error(&error).code,
        "trade_reset_busy"
    );
    drop(state);
    let path = confirmation_file_path().unwrap();
    fs::create_dir(&path).unwrap();
    assert!(super::super::reset::execute(&reset_args(Some("any"))).is_err());
    assert!(path.is_dir());
}

#[test]
fn legacy_submission_defaults_generation_and_exhaustion_cannot_dispatch() {
    let _lock = crate::lock_test_env();
    let (_tmp, config_dir) = temp_config_dir();
    let _guard = EnvGuard::set("SC_CONFIG_DIR", config_dir);
    let mut confirmation = sample_confirmation("legacy");
    let mut raw = serde_json::to_value(&confirmation).unwrap();
    raw["submission"]
        .as_object_mut()
        .unwrap()
        .remove("generation");
    let legacy: TradeConfirmation = serde_json::from_value(raw).unwrap();
    assert_eq!(legacy.submission.generation, 0);
    confirmation.submission.generation = u64::MAX;
    let state = TradeStateLock::acquire().unwrap();
    upsert_confirmation(&state, confirmation.clone(), 1_000).unwrap();
    let before = fs::read(confirmation_file_path().unwrap()).unwrap();
    assert!(
        record_submission_state(
            &state,
            &confirmation.confirmation_id,
            SubmissionState::InFlight {}
        )
        .is_err()
    );
    assert_eq!(fs::read(confirmation_file_path().unwrap()).unwrap(), before);
}

#[test]
fn upsert_and_load_confirmation_round_trip() {
    let _lock = crate::lock_test_env();
    let (_tmp, config_dir) = temp_config_dir();
    let _guard = EnvGuard::set("SC_CONFIG_DIR", config_dir);
    let state = TradeStateLock::acquire().unwrap();

    upsert_confirmation(&state, sample_confirmation("scb1_1"), 1_000).expect("save");
    let loaded = load_confirmation(&confirmation_id("scb1_1"))
        .expect("load")
        .expect("should exist");

    assert_eq!(loaded.confirmation_id, confirmation_id("scb1_1"));
    assert_eq!(loaded.fields.currency, "EUR");
}

#[test]
fn confirmation_store_preserves_warning_acknowledgement_requirement() {
    let _lock = crate::lock_test_env();
    let (_tmp, config_dir) = temp_config_dir();
    let _guard = EnvGuard::set("SC_CONFIG_DIR", config_dir);
    let state = TradeStateLock::acquire().unwrap();

    let mut confirmation = sample_confirmation("scb1_warning");
    confirmation.requires_appropriateness_warning_acknowledgement = true;

    upsert_confirmation(&state, confirmation, 1_000).expect("save");
    let stored: Value = serde_json::from_str(
        &fs::read_to_string(confirmation_file_path().expect("confirmation path"))
            .expect("read confirmation store"),
    )
    .expect("parse confirmation store");
    assert_eq!(
        stored["pending"]["requires_appropriateness_warning_acknowledgement"],
        true
    );

    let loaded = load_confirmation(&confirmation_id("scb1_warning"))
        .expect("load")
        .expect("should exist");

    assert!(loaded.requires_appropriateness_warning_acknowledgement);
}

#[test]
fn upsert_and_load_confirmation_round_trip_preserves_buy_shares_input() {
    let _lock = crate::lock_test_env();
    let (_tmp, config_dir) = temp_config_dir();
    let _guard = EnvGuard::set("SC_CONFIG_DIR", config_dir);
    let state = TradeStateLock::acquire().unwrap();

    let mut confirmation = sample_confirmation("scb1_buy_shares");
    confirmation.phase1_input.isin = " us0378331005 ".into();
    confirmation.phase1_input.amount = None;
    confirmation.phase1_input.shares = Some("3".to_string());
    confirmation.fields.amount = None;
    confirmation.fields.shares = "3".to_string();

    upsert_confirmation(&state, confirmation, 1_000).expect("save");
    let loaded = load_confirmation(&confirmation_id("scb1_buy_shares"))
        .expect("load")
        .expect("should exist");

    assert_eq!(loaded.phase1_input.amount, None);
    assert_eq!(loaded.phase1_input.shares.as_deref(), Some("3"));
    assert_eq!(loaded.fields.amount, None);
    assert_eq!(loaded.fields.shares, "3");
    assert_eq!(loaded.phase1_input.isin, " us0378331005 ");
}

#[test]
fn mark_confirmation_consumed_sets_timestamp() {
    let _lock = crate::lock_test_env();
    let (_tmp, config_dir) = temp_config_dir();
    let _guard = EnvGuard::set("SC_CONFIG_DIR", config_dir);
    let state = TradeStateLock::acquire().unwrap();

    upsert_confirmation(&state, sample_confirmation("scb1_2"), 1_000).expect("save");
    record_submission_state(
        &state,
        &confirmation_id("scb1_2"),
        SubmissionState::InFlight {},
    )
    .unwrap();
    record_submission_state(
        &state,
        &confirmation_id("scb1_2"),
        SubmissionState::Submitted {
            order_id: "order-1".into(),
            is_marketable: None,
        },
    )
    .unwrap();
    assert!(
        load_confirmation(&confirmation_id("scb1_2"))
            .unwrap()
            .unwrap()
            .consumed_at_epoch
            .is_none()
    );
    mark_confirmation_consumed(&state, &confirmation_id("scb1_2"), 1_111).expect("consume");
    let loaded = load_confirmation(&confirmation_id("scb1_2"))
        .expect("load")
        .expect("should exist");

    assert_eq!(loaded.consumed_at_epoch, Some(1_111));
}

#[test]
fn unacknowledged_confirmations_cannot_be_consumed_or_saved_as_consumed() {
    let _lock = crate::lock_test_env();
    let (_tmp, config_dir) = temp_config_dir();
    let _guard = EnvGuard::set("SC_CONFIG_DIR", config_dir);
    let state = TradeStateLock::acquire().unwrap();
    let path = confirmation_file_path().unwrap();
    for progress in [
        SubmissionState::Ready {},
        SubmissionState::InFlight {},
        SubmissionState::Retryable {},
    ] {
        let mut confirmation = sample_confirmation("original");
        confirmation.submission.state = progress;
        save_store(&ConfirmationStore {
            pending: Some(confirmation.clone()),
        })
        .unwrap();
        let before = fs::read(&path).unwrap();
        let error =
            mark_confirmation_consumed(&state, &confirmation_id("original"), 1_111).unwrap_err();
        assert_eq!(
            crate::machine::classify_error(&error).code,
            "trade_reconciliation_required"
        );
        assert_eq!(fs::read(&path).unwrap(), before);

        fs::remove_file(&path).unwrap();
        confirmation.consumed_at_epoch = Some(1_111);
        let error = upsert_confirmation(&state, confirmation, 1_111).unwrap_err();
        assert_eq!(
            crate::machine::classify_error(&error).code,
            "trade_reconciliation_required"
        );
        assert!(!path.exists());
    }
}

#[test]
fn upsert_replaces_existing_pending_confirmation() {
    let _lock = crate::lock_test_env();
    let (_tmp, config_dir) = temp_config_dir();
    let _guard = EnvGuard::set("SC_CONFIG_DIR", config_dir);
    let state = TradeStateLock::acquire().unwrap();

    upsert_confirmation(&state, sample_confirmation("scb1_old"), 1_000).expect("save old");
    upsert_confirmation(&state, sample_confirmation("scb1_new"), 1_001).expect("save new");

    let old_loaded = load_confirmation(&confirmation_id("scb1_old")).expect("load old");
    let new_loaded = load_confirmation(&confirmation_id("scb1_new")).expect("load new");

    assert!(
        old_loaded.is_none(),
        "old pending confirmation should be replaced"
    );
    assert!(
        new_loaded.is_some(),
        "new pending confirmation should remain"
    );
}

#[test]
fn delete_confirmation_store_removes_existing_file() {
    let _lock = crate::lock_test_env();
    let (_tmp, config_dir) = temp_config_dir();
    let _guard = EnvGuard::set("SC_CONFIG_DIR", config_dir);
    let state = TradeStateLock::acquire().unwrap();

    upsert_confirmation(&state, sample_confirmation("scb1_delete"), 1_000).expect("save");

    let path = confirmation_file_path().expect("confirmation path");
    assert!(path.exists());

    delete_confirmation_store(&state).expect("delete confirmation store");

    assert!(!path.exists());
}

#[test]
fn delete_confirmation_store_ignores_missing_file() {
    let _lock = crate::lock_test_env();
    let (_tmp, config_dir) = temp_config_dir();
    let _guard = EnvGuard::set("SC_CONFIG_DIR", config_dir);
    let state = TradeStateLock::acquire().unwrap();

    let path = confirmation_file_path().expect("confirmation path");
    assert!(!path.exists());

    delete_confirmation_store(&state).expect("delete missing confirmation store");

    assert!(!path.exists());
}

#[test]
fn damaged_existing_stores_require_scoped_reconciliation_without_writes() {
    let _lock = crate::lock_test_env();
    let (_tmp, config_dir) = temp_config_dir();
    let _guard = EnvGuard::set("SC_CONFIG_DIR", config_dir);
    let state = TradeStateLock::acquire().unwrap();
    let path = confirmation_file_path().unwrap();
    for bytes in [b"{}".as_slice(), br#"{"pending":null}"#, b"{", b"\xff"] {
        fs::write(&path, bytes).unwrap();
        for operation in 0..3 {
            let result = match operation {
                0 => load_confirmation(&confirmation_id("original")).map(|_| ()),
                1 => upsert_confirmation(&state, sample_confirmation("replacement"), 1_000),
                _ => delete_confirmation_store(&state),
            };
            let error = result.unwrap_err();
            assert_eq!(
                crate::machine::classify_error(&error).code,
                "trade_reconciliation_required"
            );
            assert!(error.is::<Diagnostic>());
            assert!(
                crate::machine::human_error_message(&error)
                    .starts_with("Trade submission state requires reconciliation.")
            );
            if bytes == b"{" || bytes == b"\xff" {
                assert!(error.is::<serde_json::Error>() || error.is::<std::io::Error>());
                assert!(
                    crate::machine::classify_error(&error)
                        .hints
                        .iter()
                        .any(|hint| hint.starts_with("Local state error:"))
                );
            }
            for text in [
                crate::machine::human_error_message(&error),
                crate::machine::classify_error(&error).hints.join(" "),
            ] {
                assert!(text.contains(&path.display().to_string()), "{text}");
            }
            assert_eq!(fs::read(&path).unwrap(), bytes);
        }
    }
}

#[test]
fn saved_confirmation_requires_nonblank_identity_and_matching_scope() {
    let _lock = crate::lock_test_env();
    let (_tmp, config_dir) = temp_config_dir();
    let _guard = EnvGuard::set("SC_CONFIG_DIR", config_dir);
    let state = TradeStateLock::acquire().unwrap();
    upsert_confirmation(&state, sample_confirmation("original"), 1_000).unwrap();
    let path = confirmation_file_path().unwrap();
    let original: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    for field in [
        "confirmation_id",
        "intent_checksum",
        "nonce",
        "env",
        "account_id",
        "portfolio_id",
        "side",
        "order_type",
        "locale",
        "fields/isin",
    ] {
        for blank in ["", " \t\r\n"] {
            let mut damaged = original.clone();
            *damaged.pointer_mut(&format!("/pending/{field}")).unwrap() = serde_json::json!(blank);
            let bytes = serde_json::to_vec(&damaged).unwrap();
            fs::write(&path, &bytes).unwrap();
            let error = load_confirmation(&confirmation_id("original")).unwrap_err();
            assert_eq!(
                crate::machine::classify_error(&error).code,
                "trade_reconciliation_required"
            );
            assert_eq!(fs::read(&path).unwrap(), bytes);
        }
    }
    for field in [
        "env",
        "account_id",
        "portfolio_id",
        "side",
        "order_type",
        "locale",
        "fields/isin",
        "snapshot_payload/env",
        "snapshot_payload/account_id",
        "snapshot_payload/portfolio_id",
        "snapshot_payload/intent/side",
        "snapshot_payload/intent/isin",
        "snapshot_payload/intent/order_type",
        "snapshot_payload/intent/locale",
        "phase1_input/side",
        "phase1_input/isin",
        "phase1_input/order_type",
        "phase1_input/portfolio_id",
    ] {
        let mut damaged = original.clone();
        *damaged.pointer_mut(&format!("/pending/{field}")).unwrap() =
            serde_json::json!("conflicting-scope");
        fs::write(&path, serde_json::to_vec(&damaged).unwrap()).unwrap();
        assert!(
            load_confirmation(&confirmation_id("original")).is_err(),
            "{field}"
        );
    }
    fs::remove_file(&path).unwrap();
    let mut invalid = sample_confirmation("new");
    invalid.portfolio_id = "conflicting-scope".into();
    assert!(upsert_confirmation(&state, invalid, 1_000).is_err());
    assert!(!path.exists());
}

#[test]
fn inconsistent_confirmation_binding_cannot_be_saved_loaded_replaced_or_deleted() {
    let _lock = crate::lock_test_env();
    let (_tmp, config_dir) = temp_config_dir();
    let _guard = EnvGuard::set("SC_CONFIG_DIR", config_dir);
    let state = TradeStateLock::acquire().unwrap();
    let path = confirmation_file_path().unwrap();
    for progress in [
        SubmissionState::Ready {},
        SubmissionState::InFlight {},
        SubmissionState::Retryable {},
        SubmissionState::Submitted {
            order_id: "order-1".into(),
            is_marketable: None,
        },
    ] {
        let mut confirmation = sample_confirmation("original");
        confirmation.submission.state = progress;
        confirmation.validate().unwrap();
        for field in ["confirmation_id", "nonce", "intent_checksum"] {
            let mut damaged = serde_json::to_value(&confirmation).unwrap();
            let mut value = damaged[field].as_str().unwrap().to_owned();
            let last = value.pop().unwrap();
            value.push(if last == '0' { '1' } else { '0' });
            damaged[field] = serde_json::json!(value);
            let bytes = serde_json::to_vec(&serde_json::json!({"pending": damaged})).unwrap();
            let error =
                upsert_confirmation(&state, serde_json::from_value(damaged).unwrap(), 1_000)
                    .unwrap_err();
            assert_eq!(
                crate::machine::classify_error(&error).code,
                "trade_reconciliation_required"
            );
            assert!(!path.exists());

            fs::write(&path, &bytes).unwrap();
            for result in [
                load_confirmation(&confirmation.confirmation_id).map(|_| ()),
                upsert_confirmation(&state, sample_confirmation("replacement"), 1_000),
                delete_confirmation_store(&state),
            ] {
                let error = result.unwrap_err();
                assert_eq!(
                    crate::machine::classify_error(&error).code,
                    "trade_reconciliation_required"
                );
                assert!(
                    crate::machine::classify_error(&error)
                        .hints
                        .iter()
                        .any(|hint| hint.contains(&path.display().to_string()))
                );
                assert_eq!(fs::read(&path).unwrap(), bytes);
            }
            fs::remove_file(&path).unwrap();
        }
    }
}

#[test]
fn saved_confirmation_requires_the_fixed_lifetime() {
    let _lock = crate::lock_test_env();
    let (_tmp, config_dir) = temp_config_dir();
    let _guard = EnvGuard::set("SC_CONFIG_DIR", config_dir);
    let state = TradeStateLock::acquire().unwrap();
    let path = confirmation_file_path().unwrap();
    for progress in [
        SubmissionState::Ready {},
        SubmissionState::InFlight {},
        SubmissionState::Retryable {},
        SubmissionState::Submitted {
            order_id: "order-1".into(),
            is_marketable: None,
        },
    ] {
        for (created_at, expires_at) in [(1_000, 1_899), (1_000, 1_901), (i64::MAX, i64::MAX)] {
            let mut confirmation = sample_confirmation("original");
            confirmation.submission.state = progress.clone();
            confirmation.created_at_epoch = created_at;
            confirmation.expires_at_epoch = expires_at;
            save_store(&ConfirmationStore {
                pending: Some(confirmation.clone()),
            })
            .unwrap();
            let before = fs::read(&path).unwrap();
            let error = load_confirmation(&confirmation_id("original")).unwrap_err();
            assert_eq!(
                crate::machine::classify_error(&error).code,
                "trade_reconciliation_required"
            );
            assert_eq!(fs::read(&path).unwrap(), before);
            fs::remove_file(&path).unwrap();
            let error = upsert_confirmation(&state, confirmation, 1_000).unwrap_err();
            assert_eq!(
                crate::machine::classify_error(&error).code,
                "trade_reconciliation_required"
            );
            assert!(!path.exists());
        }
    }
}

#[test]
fn non_submitted_states_reject_acknowledgement_fields() {
    for status in ["ready", "in_flight", "retryable"] {
        let clean = serde_json::json!({"status": status});
        let state: SubmissionState = serde_json::from_value(clean.clone()).unwrap();
        assert_eq!(serde_json::to_value(state).unwrap(), clean);
        for fields in [
            serde_json::json!({"order_id": "acknowledged-order"}),
            serde_json::json!({"order_id": null}),
            serde_json::json!({"is_marketable": true}),
            serde_json::json!({"is_marketable": null}),
        ] {
            let mut damaged = clean.clone();
            damaged
                .as_object_mut()
                .unwrap()
                .extend(fields.as_object().unwrap().clone());
            assert!(
                serde_json::from_value::<SubmissionState>(damaged.clone()).is_err(),
                "acknowledgement evidence must not be discarded: {damaged}"
            );
        }
    }
}

#[test]
fn rejected_submission_transitions_leave_the_record_unchanged() {
    use SubmissionState::{InFlight, Ready, Retryable, Submitted};
    let _lock = crate::lock_test_env();
    let (_tmp, config_dir) = temp_config_dir();
    let _guard = EnvGuard::set("SC_CONFIG_DIR", config_dir);
    let state = TradeStateLock::acquire().unwrap();
    let submitted = Submitted {
        order_id: "order-1".into(),
        is_marketable: None,
    };
    let mut cases = vec![
        (Ready {}, Ready {}),
        (Ready {}, Retryable {}),
        (Ready {}, submitted.clone()),
        (InFlight {}, Ready {}),
        (InFlight {}, InFlight {}),
        (Retryable {}, Ready {}),
        (Retryable {}, Retryable {}),
        (Retryable {}, submitted.clone()),
        (submitted.clone(), Ready {}),
        (submitted.clone(), InFlight {}),
        (submitted.clone(), Retryable {}),
        (submitted.clone(), submitted),
    ];
    for id in ["", " ", "\t\r\n"] {
        cases.push((
            InFlight {},
            Submitted {
                order_id: id.into(),
                is_marketable: None,
            },
        ));
    }
    for (current, next) in cases {
        let mut confirmation = sample_confirmation("original");
        confirmation.submission.state = current;
        save_store(&ConfirmationStore {
            pending: Some(confirmation),
        })
        .unwrap();
        let path = confirmation_file_path().unwrap();
        let before = fs::read(&path).unwrap();
        let error =
            record_submission_state(&state, &confirmation_id("original"), next).unwrap_err();
        assert_eq!(
            crate::machine::classify_error(&error).code,
            "trade_reconciliation_required"
        );
        assert_eq!(fs::read(&path).unwrap(), before);
    }
    let before = fs::read(confirmation_file_path().unwrap()).unwrap();
    let error = record_submission_state(&state, "another-confirmation", Retryable {}).unwrap_err();
    assert_eq!(
        crate::machine::classify_error(&error).code,
        "trade_reconciliation_required"
    );
    assert_eq!(fs::read(confirmation_file_path().unwrap()).unwrap(), before);
}

#[test]
fn unresolved_records_identify_the_trade_to_reconcile() {
    let _lock = crate::lock_test_env();
    let (_tmp, config_dir) = temp_config_dir();
    let _guard = EnvGuard::set("SC_CONFIG_DIR", config_dir);
    let state = TradeStateLock::acquire().unwrap();
    for progress in [SubmissionState::InFlight {}, SubmissionState::Retryable {}] {
        let mut confirmation = sample_confirmation("original");
        confirmation.submission.state = progress;
        save_store(&ConfirmationStore {
            pending: Some(confirmation.clone()),
        })
        .unwrap();
        let before = fs::read(confirmation_file_path().unwrap()).unwrap();
        for result in [
            upsert_confirmation(&state, sample_confirmation("replacement"), 1_000),
            delete_confirmation_store(&state),
        ] {
            let error = result.unwrap_err();
            let classified = crate::machine::classify_error(&error);
            assert_eq!(classified.code, "trade_reconciliation_required");
            for text in [
                crate::machine::human_error_message(&error),
                classified.hints.join(" "),
            ] {
                for value in [
                    &confirmation.confirmation_id,
                    &confirmation.env,
                    &confirmation.portfolio_id,
                    &confirmation.side,
                    &confirmation.fields.isin,
                ] {
                    assert!(text.contains(value), "missing {value}: {text}");
                }
            }
            assert_eq!(fs::read(confirmation_file_path().unwrap()).unwrap(), before);
        }
    }
}
