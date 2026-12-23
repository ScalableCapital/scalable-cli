use super::*;

#[test]
fn placement_headers_are_request_local_and_include_cli_origin() {
    assert_eq!(
        place_order_headers("key"),
        [("X-SC-Idempotency-Id", "key"), ("X-SC-Order-Origin", "CLI")]
    );
}

#[test]
fn failure_guidance_requires_reconciliation_before_retry() {
    for error in [
        "GraphQL returned errors for placeOrder.",
        "Failed to parse GraphQL JSON response",
        "timeout",
        "Token refresh verification failed. Retry the command",
        "RATE_LIMITED: placement rate exceeded; retry after 30s",
        "Place the order again in the app",
        "opaque-backend-detail-123",
    ] {
        let failure = order_submission_failed_error(
            anyhow::anyhow!("{error}"),
            "key",
            "confirmation",
            123,
            RecoverySave::Durable,
        );
        assert!(format!("{failure:#}").ends_with(error));
        let message = failure.to_string();
        assert!(message.contains("No usable order acknowledgement was received"));
        assert!(!message.contains(error));
        assert!(!message.contains(".."));
        assert!(message.contains("Check transactions or order status first"));
        assert!(message.contains("same idempotency key key"));
        assert!(message.contains("last order per portfolio"));
        assert!(!message.contains("Retry the command"));
        assert!(!message.contains("retry after 30s"));
    }
}

#[test]
fn submission_failures_preserve_security_and_session_recovery() {
    for (recovery, guidance) in [
        (
            RecoverySave::Durable,
            "Only after establishing non-placement",
        ),
        (
            RecoverySave::Replaced("write failed".into()),
            "durability could not be confirmed",
        ),
        (
            RecoverySave::Unchanged("write failed".into()),
            "further placement is blocked",
        ),
    ] {
        for (cause, code, exit) in [
            (
                anyhow::Error::new(crate::session::SessionChanged).context("refresh after 401"),
                "session_changed",
                20,
            ),
            (
                anyhow::Error::new(crate::platform::dpop::SecureEnclaveKeyLocked)
                    .context("signing failed"),
                "device_locked",
                20,
            ),
            (
                anyhow::Error::new(
                    crate::session::SessionStorageError::secret_store_unavailable(
                        keyring_core::Error::NoDefaultStore,
                    ),
                ),
                "secret_storage_unavailable",
                20,
            ),
            (
                crate::auth::refresh_retryable_with_error(
                    "Verified access token could not be saved. Retry the command",
                    anyhow::Error::new(
                        crate::session::SessionStorageError::secret_store_unavailable(
                            keyring_core::Error::NoDefaultStore,
                        ),
                    ),
                )
                .into_error(),
                "order_submission_failed",
                30,
            ),
            (
                crate::auth::refresh_relogin_required_with_error(
                    "Rotated refresh token could not be saved",
                    anyhow::Error::new(
                        crate::session::SessionStorageError::secret_store_unavailable(
                            keyring_core::Error::NoDefaultStore,
                        ),
                    ),
                )
                .into_error(),
                "refresh_relogin_required",
                20,
            ),
            (
                crate::auth::refresh_retryable_with_error(
                    "Verified access token could not be saved. Retry the command",
                    std::io::Error::other("write failed").into(),
                )
                .into_error()
                .context("Token refresh after unauthorized response failed"),
                "order_submission_failed",
                30,
            ),
            (
                crate::auth::refresh_relogin_required_with_error(
                    "Rotated refresh token could not be saved",
                    std::io::Error::other("write failed").into(),
                )
                .into_error()
                .context("Token refresh after unauthorized response failed"),
                "refresh_relogin_required",
                20,
            ),
        ] {
            let original_cause = format!("{cause:#}");
            let error =
                order_submission_failed_error(cause, "key", "confirmation", 123, recovery.clone());
            assert!(format!("{error:#}").ends_with(&original_cause));
            let classified = crate::machine::classify_error(&error);
            assert_eq!(classified.code, code);
            assert_eq!(classified.exit_code, exit);
            for text in [
                crate::machine::human_error_message(&error),
                classified.hints.join(" "),
            ] {
                assert!(text.contains(guidance), "{text}");
                if code == "refresh_relogin_required" {
                    assert!(
                        text.contains(&format!("{} login", crate::platform::EXECUTABLE_NAME)),
                        "{text}"
                    );
                }
                for unsafe_advice in [
                    "Retry the command",
                    "Unlock the Mac and retry",
                    "before rerunning the command",
                ] {
                    assert!(!text.contains(unsafe_advice), "{text}");
                }
                assert!(
                    text.to_ascii_lowercase()
                        .contains("do not retry or create a new preview"),
                    "{text}"
                );
            }
        }
    }
}
