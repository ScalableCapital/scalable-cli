//! Confirmation-owned placement workflow. Root retains output policy.

use super::confirmation::{
    SubmissionState, TradeConfirmation, confirmation_context, reconciliation_required_for,
    record_submission_state, retire_confirmation_store,
};
use super::state::TradeStateLock;
use crate::active_session::load_active_session;
use crate::config::{AppConfig, TargetEnv};
use crate::diagnostic::Diagnostic;
use crate::graphql::{
    GraphqlApplicationError, LOCAL_READ_ONLY_ERROR_PREFIX, execute_graphql_with_headers,
};
use crate::identity::session_refresh::execute_with_refresh_retry;
use crate::session::SessionManager;
use crate::trade::{TRADE_PLACE_ORDER_MUTATION, parse_place_order_result};
use anyhow::Result;
use serde_json::{Value, json, value::RawValue};

#[cfg(test)]
thread_local! {
    pub(crate) static AUTHORIZATION_TIME: std::cell::Cell<Option<i64>> = const { std::cell::Cell::new(None) };
}

fn authorization_epoch_seconds() -> i64 {
    #[cfg(test)]
    if let Some(now) = AUTHORIZATION_TIME.with(|clock| clock.get()) {
        return now;
    }
    let duration = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    i64::try_from(duration.as_secs()).unwrap_or(i64::MAX)
}

pub(crate) fn execute(
    state: &TradeStateLock,
    confirmation: &TradeConfirmation,
    variables: &RawValue,
    config: &AppConfig,
    session_manager: &mut SessionManager,
) -> Result<Value> {
    let submission = &confirmation.submission;
    submission
        .ensure_dispatchable()
        .map_err(|_| reconciliation_required_for(confirmation))?;
    let reused = matches!(submission.state, SubmissionState::Retryable {});
    let env = match confirmation.env.as_str() {
        "dev" => TargetEnv::Dev,
        "prod" => TargetEnv::Prod,
        _ => return Err(reconciliation_required_for(confirmation)),
    };
    let env_cfg = crate::channel::current_env_config();
    let options = crate::channel::current_dpop_runtime_options(config);
    let loaded = (|| -> Result<_> {
        crate::channel::require_current_channel(env)?;
        let loaded = load_active_session(session_manager, env, &env_cfg, &options)?;
        crate::graphql::enforce_graphql_access_policy(
            TRADE_PLACE_ORDER_MUTATION,
            Some("placeOrder"),
            loaded.access_context,
        )?;
        Ok(loaded)
    })()
    .map_err(|error| before_dispatch_error(confirmation, error))?;
    let mut session = loaded.session;
    // Final authorization follows all preparation and session/access checks.
    // Once authorized, the attempt may finish after the confirmation deadline.
    confirmation.ensure_not_expired(authorization_epoch_seconds())?;
    // Save before dispatch. Failure or interruption must never allocate a new key.
    record_submission_state(
        state,
        &confirmation.confirmation_id,
        SubmissionState::InFlight {},
    ).map_err(|error| {
        if error.is::<Diagnostic>() {
            return error;
        }
        let guidance = if error.is::<crate::config::AtomicFileReplaced>() {
            &format!("Local in-flight state was replaced, but its durability could not be confirmed. Further placement is blocked pending reconciliation; inspect local state with '{} broker trade reset'.", crate::platform::EXECUTABLE_NAME)
        } else if reused {
            "The previous local state was retained. The earlier submission outcome remains unresolved. Only after establishing non-placement, intentionally retry the exact phase-2 command if its checks permit it and the confirmation is still valid. Do not retry or create a new preview if an order exists or the outcome is unclear."
        } else {
            "The previous local state was retained. Retry the exact phase-2 command only if recovery checks permit it; establish the outcome of any earlier submission first."
        };
        let guidance = format!("No placement request was sent in this call. {guidance}");
        let context = confirmation_context(confirmation);
        let cause = format!("Local persistence error: {error:#}");
        Diagnostic::new(
            "order_submission_failed", 30,
            format!("ORDER_SUBMISSION_FAILED: {guidance} {context}. {cause}"),
            vec![guidance, context, cause],
        ).into()
    })?;
    let mut dispatches = 0;
    let response = execute_with_refresh_retry(
        session_manager,
        env,
        &env_cfg,
        &mut session,
        loaded.access_context,
        &options,
        |token| {
            dispatches += 1;
            match execute_graphql_with_headers(
                &env_cfg.graphql_url,
                token,
                TRADE_PLACE_ORDER_MUTATION,
                &variables,
                Some("placeOrder"),
                loaded.access_context,
                &place_order_headers(&submission.idempotency_key),
                &options,
            ) {
                Ok(data) => parse_place_order_result(&data),
                Err(error) => {
                    let acknowledged = error
                        .downcast_ref::<GraphqlApplicationError>()
                        .and_then(|partial| partial.data.as_ref())
                        .and_then(|data| serde_json::from_str::<Value>(data.get()).ok())
                        .and_then(|data| parse_place_order_result(&data).ok());
                    acknowledged.ok_or(error)
                }
            }
        },
    );
    match response {
        Ok(order) => {
            let saved = record_submission_state(
                state,
                &confirmation.confirmation_id,
                SubmissionState::Submitted {
                    order_id: order.order_id.clone(),
                    is_marketable: order.is_marketable,
                },
            );
            let mut result = json!({
                "submitted": true,
                "idempotency_key": submission.idempotency_key,
                "idempotency_reused": reused,
                "order_id": order.order_id,
                "is_marketable": order.is_marketable,
                "result_persisted": saved.is_ok(),
            });
            if let Err(error) = saved {
                result["persistence_warning"] = json!(format!(
                    "Order submitted successfully, but its result could not be saved locally. Do not submit again. Retain this order ID and reconcile orders and transactions for the original portfolio; restart will stop if only the in-flight marker remains. Local persistence error while saving submitted result: {error:#}"
                ));
            }
            Ok(result)
        }
        Err(err) => {
            // A later rejection cannot settle a previous dispatch, including
            // transparent retries for session refresh or a nonce challenge.
            if !reused
                && dispatches == 1
                && let Some(response) = err.downcast_ref::<GraphqlApplicationError>()
                && !response.nonce_retried
                && let Some(code) = rejection_code(response)
            {
                let guidance = match retire_confirmation_store(state) {
                    Ok(()) => "Request a fresh preview to place a new order.".to_owned(),
                    Err(error) => format!(
                        "Local confirmation cleanup could not be confirmed. Inspect local state with '{} broker trade reset'. Local persistence error: {error:#}",
                        crate::platform::EXECUTABLE_NAME
                    ),
                };
                return Err(Diagnostic::new(
                    "order_rejected",
                    30,
                    format!(
                        "ORDER_REJECTED: The order was rejected ({code}). {}. {guidance}",
                        confirmation_context(confirmation)
                    ),
                    vec![guidance],
                )
                .into());
            }
            let recovery = match record_submission_state(
                state,
                &confirmation.confirmation_id,
                SubmissionState::Retryable {},
            ) {
                Ok(()) => RecoverySave::Durable,
                Err(err)
                    if err
                        .downcast_ref::<crate::config::AtomicFileReplaced>()
                        .is_some() =>
                {
                    RecoverySave::Replaced(format!("{err:#}"))
                }
                Err(err) => RecoverySave::Unchanged(format!("{err:#}")),
            };
            Err(order_submission_failed_error(
                err,
                &submission.idempotency_key,
                &confirmation_context(confirmation),
                confirmation.expires_at_epoch,
                recovery,
            ))
        }
    }
}

fn rejection_code(response: &GraphqlApplicationError) -> Option<&str> {
    if let Some(data) = &response.data {
        let value: Value = serde_json::from_str(data.get()).ok()?;
        if !value.get("placeOrder")?.is_null() {
            return None;
        }
    }
    let [error] = response.errors.as_array()?.as_slice() else {
        return None;
    };
    let [mutation] = error.get("mutationErrors")?.as_array()?.as_slice() else {
        return None;
    };
    let code = error.get("validationErrors")?.get("errorCode")?.as_str()?;
    if error.get("path")? != &json!(["placeOrder"])
        || error
            .get("errorType")
            .is_some_and(|kind| kind != "DataFetchingException")
        || error.get("extensions").is_some_and(|extensions| {
            !extensions.is_object()
                || extensions.get("code").is_some()
                || extensions
                    .get("classification")
                    .is_some_and(|kind| kind != "DataFetchingException")
                || extensions
                    .get("validationErrors")
                    .is_some_and(|validation| {
                        validation.get("errorCode").and_then(Value::as_str) != Some(code)
                    })
        })
        || mutation.get("code")?.as_str()? != code
    {
        return None;
    }
    match code {
        "InsufficientBuyingPower"
        | "OrderRejectedDueToTradingRestrictions"
        | "InsufficientInventory"
        | "FractionalRequestedQuantity"
        | "TickSizeRegimeValidationFailure" => Some(code),
        _ => None,
    }
}

#[derive(Clone)]
enum RecoverySave {
    Durable,
    Replaced(String),
    Unchanged(String),
}

fn place_order_headers(idempotency_key: &str) -> [(&'static str, &str); 2] {
    [
        ("X-SC-Idempotency-Id", idempotency_key),
        ("X-SC-Order-Origin", "CLI"),
    ]
}

pub(crate) fn input_mismatch_error(
    confirmation: &TradeConfirmation,
    error: anyhow::Error,
) -> anyhow::Error {
    if !confirmation.submission.unresolved() {
        return error;
    }
    let context = confirmation_context(confirmation);
    let guidance = "No placement request was sent in this call. The earlier submission outcome remains unresolved. Only after establishing non-placement, correct the phase-2 arguments to match the original preview and intentionally retry the exact command if its checks permit it and the confirmation is still valid. Do not retry or create a new preview if an order exists or the outcome is unclear.";
    let detail = error.to_string();
    error.context(Diagnostic::new(
        "confirmation_fields_mismatch",
        10,
        format!("{context}. {detail}. {guidance}"),
        vec![context, detail, guidance.into()],
    ))
}

pub(crate) fn before_dispatch_error(
    confirmation: &TradeConfirmation,
    error: anyhow::Error,
) -> anyhow::Error {
    if !confirmation.submission.unresolved() {
        return error;
    }
    let context = confirmation_context(confirmation);
    let guidance = "No placement request was sent in this call. The earlier submission outcome remains unresolved. Check orders and transactions for the original portfolio; do not submit again or create a new preview if an order exists or the outcome is unclear.";
    let recovery = format!(
        "Only after establishing non-placement, intentionally retry the exact phase-2 command if its checks permit it and the confirmation is still valid (until epoch {}). If the outcome remains unclear or the exact confirmation cannot validate, inspect local state with '{} broker trade reset'.",
        confirmation.expires_at_epoch,
        crate::platform::EXECUTABLE_NAME
    );
    let detail = recovery_cause_hint(&error)
        .or_else(|| {
            error
                .downcast_ref::<super::ValidationFailure>()
                .map(|failure| failure.recovery_reason.clone())
        })
        .unwrap_or_else(|| {
            "Current validation could not be completed for the original confirmation".into()
        });
    let diagnostic = Diagnostic::new(
        "trade_reconciliation_required",
        30,
        format!("{context}. {guidance} {detail}. {recovery}"),
        vec![context, guidance.into(), detail, recovery],
    );
    error.context(diagnostic)
}

fn recovery_cause_hint(error: &anyhow::Error) -> Option<String> {
    if error
        .downcast_ref::<Diagnostic>()
        .is_some_and(|diagnostic| diagnostic.code == "broker_portfolio_not_allowed")
    {
        return Some("Local Broker portfolio access controls block current validation. Check access_controls.allowed_broker_portfolio_ids in config.toml and the selected portfolio; the original submission outcome remains unresolved".into());
    }
    let has_prefix = |prefix: &str| {
        error
            .chain()
            .any(|cause| cause.to_string().starts_with(prefix))
    };
    if has_prefix(crate::auth::REFRESH_RETRYABLE_PREFIX) {
        return Some("Session refresh could not be completed. The stored session was preserved; restore session access before inspecting the original submission".into());
    }
    let storage_unavailable = error.is::<crate::session::SessionStorageError>();
    if has_prefix(crate::auth::REFRESH_RELOGIN_REQUIRED_PREFIX) {
        return Some(if storage_unavailable {
            format!(
                "Credential storage is unavailable. Restore access to credential storage, then run '{} login' before inspecting the original submission",
                crate::platform::EXECUTABLE_NAME
            )
        } else {
            format!(
                "Run '{} login' to restore session access before inspecting the original submission",
                crate::platform::EXECUTABLE_NAME
            )
        });
    }
    if storage_unavailable {
        return Some(
            "Credential storage is unavailable. Restore access to credential storage".into(),
        );
    }
    if error.is::<crate::platform::dpop::SecureEnclaveKeyLocked>() {
        return Some(
            "The signing key is locked. Unlock the Mac to inspect the original submission".into(),
        );
    }
    if error.is::<crate::session::SessionChanged>() {
        return Some(
            "Active session changed. Verify the active identity and original portfolio".into(),
        );
    }
    if has_prefix("No active session")
        || has_prefix("Session access token is expired and no refresh token is available.")
        || error
            .chain()
            .any(|cause| cause.to_string() == crate::platform::dpop::session_key_relogin_message())
    {
        return Some(format!(
            "Run '{} login' to restore session access before inspecting the original submission",
            crate::platform::EXECUTABLE_NAME
        ));
    }
    if has_prefix(LOCAL_READ_ONLY_ERROR_PREFIX) {
        return Some(format!(
            "Run '{} login' without '--local-read-only' to restore write access; this does not resolve the original submission outcome",
            crate::platform::EXECUTABLE_NAME
        ));
    }
    if has_prefix("CONFIRMATION_APPROPRIATENESS_WARNING_ACK_REQUIRED:") {
        return Some("The original preview requires --acknowledge-appropriateness-warning. Include that flag only after the warning has been presented and explicitly acknowledged; this does not resolve the original submission outcome".into());
    }
    None
}

fn submission_failure_detail(error: &anyhow::Error) -> String {
    if let Some(detail) = recovery_cause_hint(error) {
        return detail;
    }
    if let Some(code) = error
        .downcast_ref::<GraphqlApplicationError>()
        .and_then(rejection_code)
    {
        return format!(
            "The latest request was rejected ({code}), but an earlier request remains unresolved"
        );
    }
    // External error text cannot supply recovery instructions after placement.
    "No usable order acknowledgement was received".into()
}

fn order_submission_failed_error(
    error: anyhow::Error,
    idempotency_key: &str,
    context: &str,
    confirmation_expires_at_epoch: i64,
    recovery: RecoverySave,
) -> anyhow::Error {
    let error_message = submission_failure_detail(&error);
    let error_message = error_message.trim_end_matches(['.', '!', '?']);
    let retry_guidance = format!(
        "the confirmation remains valid until epoch {confirmation_expires_at_epoch}; the same idempotency key {idempotency_key} will be reused"
    );
    let recovery_guidance = match recovery {
        RecoverySave::Durable => format!(
            "Only after establishing non-placement, intentionally retry the exact phase-2 command while {retry_guidance}."
        ),
        RecoverySave::Replaced(cause) => format!(
            "Local retryable state was replaced, but its durability could not be confirmed. Only after establishing non-placement, intentionally retry the exact phase-2 command if recovery checks permit it while {retry_guidance}. After a system interruption, the previous in-flight state may remain and require reconciliation. Local persistence error while saving retryable state: {cause}"
        ),
        RecoverySave::Unchanged(cause) => format!(
            "Local recovery state could not be replaced; the in-flight marker remains and further placement is blocked pending reconciliation. Local persistence error while saving retryable state: {cause}"
        ),
    };
    let diagnostic = Diagnostic::new(
        "order_submission_failed",
        30,
        format!(
            "ORDER_SUBMISSION_FAILED: {context}. {error_message}. The submit outcome may be ambiguous. Check transactions or order status first for the original portfolio. If an order exists or the outcome remains unclear, do not retry or create a new preview. {recovery_guidance} The backend checks only the last order per portfolio; another intervening order can defeat duplicate protection. If confirmation or recovery validation fails, stop for reconciliation before requesting another preview."
        ),
        vec![
            context.into(),
            recovery_guidance,
            "For the same portfolio, check transactions or order status first. Do not retry or create a new preview if an order exists or the outcome is unclear. Backend deduplication checks only the last order per portfolio.".into(),
            error_message.into(),
        ],
    );
    error.context(diagnostic)
}

#[cfg(test)]
mod tests;
