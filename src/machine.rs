use anyhow::Error;
use clap::error::{Error as ClapError, ErrorKind};
use serde::Serialize;
use serde_json::Value;
use std::borrow::Cow;

use crate::auth::{REFRESH_RELOGIN_REQUIRED_PREFIX, REFRESH_RETRYABLE_PREFIX};
use crate::broker::chart::BROKER_CHART_DATA_UNAVAILABLE_PREFIX;
use crate::broker::trade::controls::{
    LOCAL_TRADE_CONTROL_ISIN_DENIED_PREFIX, LOCAL_TRADE_CONTROL_ISIN_NOT_ALLOWED_PREFIX,
    LOCAL_TRADE_CONTROL_ORDER_NOTIONAL_EXCEEDED_PREFIX,
};
use crate::broker_shared::{
    BROKER_PORTFOLIO_GROUP_ALREADY_EXISTS_ERROR_PREFIX,
    BROKER_PORTFOLIO_GROUP_CANNOT_BE_REMOVED_ERROR_PREFIX,
    BROKER_PORTFOLIO_GROUP_INVALID_CHARACTERS_ERROR_PREFIX,
    BROKER_PORTFOLIO_GROUP_NOT_FOUND_ERROR_PREFIX,
    BROKER_PORTFOLIO_GROUPS_LIMIT_REACHED_ERROR_PREFIX,
    BROKER_PORTFOLIO_GROUPS_QUOTA_EXCEEDED_ERROR_PREFIX,
};
use crate::graphql::{BROKER_TRANSACTION_NOT_FOUND_ERROR_PREFIX, LOCAL_READ_ONLY_ERROR_PREFIX};
use crate::platform::EXECUTABLE_NAME;
use crate::platform::dpop::{SecureEnclaveKeyLocked, session_key_relogin_message};
use crate::session::{SessionChanged, SessionStorageError, session_changed_recovery};

const DEVICE_LOCKED_ERROR_CODE: &str = "device_locked";
const DEVICE_LOCKED_ERROR_MESSAGE: &str = "The Mac is locked, so the Secure Enclave signing key cannot be used. Unlock the Mac and retry.";
const DEVICE_LOCKED_ERROR_HINT: &str =
    "If the Mac is already unlocked, check Secure Enclave and keychain access.";

#[derive(Debug, Serialize)]
struct MachineEnvelope {
    ok: bool,
    command: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    data: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<MachineError>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    hints: Vec<String>,
}

#[derive(Debug, Serialize)]
struct MachineError {
    code: String,
    message: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClassifiedError {
    pub code: &'static str,
    pub exit_code: i32,
    pub hints: Vec<String>,
}

pub fn print_success(command: &str, data: Value) {
    let envelope = MachineEnvelope {
        ok: true,
        command: command.to_string(),
        data: Some(data),
        error: None,
        hints: Vec::new(),
    };
    println!(
        "{}",
        serde_json::to_string(&envelope).expect("Machine envelope should serialize")
    );
}

pub fn print_error(command: &str, err: &Error) -> i32 {
    let classified = classify_error(err);
    print_classified_error(
        command,
        &user_error_message(err),
        &classified,
        recovery_diagnostic(err),
    )
}

pub fn print_clap_error(command: &str, err: &ClapError) -> i32 {
    let classified = classify_clap_error(err);
    print_classified_error(command, &err.to_string(), &classified, None)
}

fn print_classified_error(
    command: &str,
    message: &str,
    classified: &ClassifiedError,
    submission: Option<&crate::diagnostic::Diagnostic>,
) -> i32 {
    let envelope = classified_error_envelope(command, message, classified, submission);
    println!(
        "{}",
        serde_json::to_string(&envelope).expect("Machine envelope should serialize")
    );
    classified.exit_code
}

fn classified_error_envelope(
    command: &str,
    message: &str,
    classified: &ClassifiedError,
    submission: Option<&crate::diagnostic::Diagnostic>,
) -> MachineEnvelope {
    MachineEnvelope {
        ok: false,
        command: command.to_string(),
        data: None,
        error: Some(MachineError {
            code: classified.code.to_string(),
            message: submission.map_or_else(
                || machine_error_message(message, classified),
                |diagnostic| sanitize_error_message(&diagnostic.message).into_owned(),
            ),
        }),
        hints: classified.hints.clone(),
    }
}

fn machine_error_message(message: &str, classified: &ClassifiedError) -> String {
    if classified.code == DEVICE_LOCKED_ERROR_CODE {
        return DEVICE_LOCKED_ERROR_MESSAGE.to_string();
    }

    sanitize_error_message(message).into_owned()
}

pub fn user_error_message(err: &Error) -> String {
    if let Some(diagnostic) = recovery_diagnostic(err) {
        return sanitize_error_message(&diagnostic.message).to_string();
    }
    sanitize_error_message(&full_error_text(err)).to_string()
}

#[derive(Debug)]
struct LegacyHumanError(Error);

impl std::fmt::Display for LegacyHumanError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(&self.0, f)
    }
}

impl std::error::Error for LegacyHumanError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.0.as_ref())
    }
}

// Root dispatch uses this for migrated commands whose human error contract
// remains message-only with exit 1. Remove their adapters only when that
// command's human error contract is deliberately changed.
pub(crate) fn preserve_legacy_human_error(err: Error) -> Error {
    Error::new(LegacyHumanError(err))
}

pub fn human_error_message(err: &Error) -> String {
    if let Some(diagnostic) = recovery_diagnostic(err) {
        return sanitize_error_message(&diagnostic.message).to_string();
    }
    let err = err
        .downcast_ref::<LegacyHumanError>()
        .map_or(err, |legacy| &legacy.0);
    sanitize_error_message(&format_error_chain_for_display(err)).to_string()
}

pub fn print_human_error(err: &Error) -> i32 {
    eprintln!("Error: {}", human_error_message(err));
    let Some(classified) = human_typed_diagnostic(err) else {
        return 1;
    };
    for hint in classified.hints {
        eprintln!("Hint: {hint}");
    }
    classified.exit_code
}

fn human_typed_diagnostic(err: &Error) -> Option<ClassifiedError> {
    let has_read_server_error = err
        .chain()
        .any(|cause| cause.is::<crate::graphql::GraphqlReadServerError>());
    // Read-server failures use the shared backend contract in both output modes.
    if err.is::<LegacyHumanError>() && !has_read_server_error {
        return None;
    }
    let has_diagnostic = err
        .downcast_ref::<crate::diagnostic::Diagnostic>()
        .is_some()
        || err
            .chain()
            .any(|cause| cause.is::<crate::diagnostic::Diagnostic>());
    (has_diagnostic || has_read_server_error).then(|| classify_error(err))
}

fn sanitize_error_message(message: &str) -> Cow<'_, str> {
    if !message.contains(REFRESH_RELOGIN_REQUIRED_PREFIX)
        && !message.contains(REFRESH_RETRYABLE_PREFIX)
        && !message.contains(LOCAL_READ_ONLY_ERROR_PREFIX)
        && !message.contains(LOCAL_TRADE_CONTROL_ISIN_NOT_ALLOWED_PREFIX)
        && !message.contains(LOCAL_TRADE_CONTROL_ISIN_DENIED_PREFIX)
        && !message.contains(LOCAL_TRADE_CONTROL_ORDER_NOTIONAL_EXCEEDED_PREFIX)
    {
        return Cow::Borrowed(message);
    }

    let mut sanitized = message.to_string();
    for prefix in [
        REFRESH_RELOGIN_REQUIRED_PREFIX,
        REFRESH_RETRYABLE_PREFIX,
        LOCAL_READ_ONLY_ERROR_PREFIX,
        LOCAL_TRADE_CONTROL_ISIN_NOT_ALLOWED_PREFIX,
        LOCAL_TRADE_CONTROL_ISIN_DENIED_PREFIX,
        LOCAL_TRADE_CONTROL_ORDER_NOTIONAL_EXCEEDED_PREFIX,
    ] {
        let mut parts = sanitized.split(prefix);
        let mut rebuilt = parts.next().unwrap_or_default().to_string();
        for part in parts {
            rebuilt.push_str(part.trim_start());
        }
        sanitized = rebuilt;
    }
    Cow::Owned(sanitized)
}

fn looks_like_clap_input_error(lower: &str) -> bool {
    [
        "required arguments were not provided",
        "unexpected argument",
        "unexpected value",
        "unrecognized subcommand",
        "invalid value",
        "a value is required for",
        "one of the values isn't valid",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

fn classify_clap_error(err: &ClapError) -> ClassifiedError {
    match err.kind() {
        ErrorKind::ArgumentConflict
        | ErrorKind::NoEquals
        | ErrorKind::InvalidValue
        | ErrorKind::InvalidSubcommand
        | ErrorKind::MissingRequiredArgument
        | ErrorKind::MissingSubcommand
        | ErrorKind::InvalidUtf8
        | ErrorKind::TooManyValues
        | ErrorKind::TooFewValues
        | ErrorKind::ValueValidation
        | ErrorKind::WrongNumberOfValues
        | ErrorKind::UnknownArgument => ClassifiedError {
            code: "invalid_input",
            exit_code: 10,
            hints: vec!["Check command arguments and input values.".to_string()],
        },
        _ => ClassifiedError {
            code: "internal_error",
            exit_code: 1,
            hints: Vec::new(),
        },
    }
}

fn classify_auth_message(text: &str, lower: &str) -> Option<ClassifiedError> {
    if text.contains("No active session") {
        return Some(ClassifiedError {
            code: "no_session",
            exit_code: 20,
            hints: vec![format!(
                "Run '{EXECUTABLE_NAME} login' first to create a session."
            )],
        });
    }

    if text.contains(REFRESH_RELOGIN_REQUIRED_PREFIX) {
        return Some(ClassifiedError {
            code: "refresh_relogin_required",
            exit_code: 20,
            hints: vec![format!(
                "Run '{EXECUTABLE_NAME} login' again to create a fresh session."
            )],
        });
    }

    if text.contains(&session_key_relogin_message()) {
        return Some(ClassifiedError {
            code: "refresh_relogin_required",
            exit_code: 20,
            hints: vec![format!(
                "Run '{EXECUTABLE_NAME} login' again to create a fresh session."
            )],
        });
    }

    if lower.contains("grant type")
        || lower.contains("unauthorized_client")
        || lower.contains("unsupported_grant_type")
    {
        return Some(ClassifiedError {
            code: "auth_grant_not_enabled",
            exit_code: 20,
            hints: vec![
                "Enable required grants (Device Code, Refresh Token) for the OAuth app."
                    .to_string(),
            ],
        });
    }

    None
}

fn local_read_only_error() -> ClassifiedError {
    ClassifiedError {
        code: "local_read_only",
        exit_code: 10,
        hints: vec![format!(
            "Run `{EXECUTABLE_NAME} login` without `--local-read-only` to perform write operations."
        )],
    }
}

pub fn classify_error(err: &Error) -> ClassifiedError {
    let mut classified = classify_error_kind(err);
    // A retryable token refresh does not authorize repeating an unresolved
    // trade. Other security/session causes retain their code and exit status.
    if let Some(diagnostic) = recovery_diagnostic(err) {
        if classified.code == "refresh_retryable" {
            classified.code = diagnostic.code;
            classified.exit_code = diagnostic.exit_code;
        }
        classified.hints = diagnostic.hints.clone();
    }
    classified
}

fn recovery_diagnostic(err: &Error) -> Option<&crate::diagnostic::Diagnostic> {
    let err = err
        .downcast_ref::<LegacyHumanError>()
        .map_or(err, |legacy| &legacy.0);
    err.downcast_ref::<crate::diagnostic::Diagnostic>()
        .or_else(|| {
            err.chain()
                .find_map(|cause| cause.downcast_ref::<crate::diagnostic::Diagnostic>())
        })
        .filter(|diagnostic| {
            matches!(
                diagnostic.code,
                "order_submission_failed"
                    | "trade_reconciliation_required"
                    | "confirmation_fields_mismatch"
            )
        })
}

fn classify_error_kind(err: &Error) -> ClassifiedError {
    // Durable refresh recovery defines the safe next action, even when its
    // final save failed with a typed storage error that normally advises login.
    if err
        .chain()
        .any(|cause| cause.to_string().starts_with(REFRESH_RETRYABLE_PREFIX))
    {
        return ClassifiedError {
            code: "refresh_retryable",
            exit_code: 30,
            hints: vec!["Retry the command. The stored session was preserved.".to_string()],
        };
    }

    // A failed recovery write requires login even when the underlying vault
    // error would normally be classified as a storage configuration failure.
    if err.chain().any(|cause| {
        cause
            .to_string()
            .starts_with(REFRESH_RELOGIN_REQUIRED_PREFIX)
    }) {
        let hints = if session_storage_error_in_chain(err).is_some() {
            vec![crate::session::file_storage_hint(
                "the scalable-cli config.toml",
            )]
        } else {
            vec![format!("Run '{EXECUTABLE_NAME} login' again.")]
        };
        return ClassifiedError {
            code: "refresh_relogin_required",
            exit_code: 20,
            hints,
        };
    }

    if let Some(storage_error) = session_storage_error_in_chain(err) {
        return match storage_error {
            SessionStorageError::SecretStoreUnavailable { .. } => ClassifiedError {
                code: "secret_storage_unavailable",
                exit_code: 20,
                hints: vec![crate::session::file_storage_hint(
                    "the scalable-cli config.toml",
                )],
            },
        };
    }

    if secure_enclave_key_locked_in_chain(err) {
        return ClassifiedError {
            code: DEVICE_LOCKED_ERROR_CODE,
            exit_code: 20,
            hints: vec![DEVICE_LOCKED_ERROR_HINT.to_string()],
        };
    }

    if err.chain().any(|cause| cause.is::<SessionChanged>()) {
        return ClassifiedError {
            code: "session_changed",
            exit_code: 20,
            hints: vec![session_changed_recovery()],
        };
    }

    let text = full_error_text(err);
    let lower = text.to_lowercase();

    // Typed feature diagnostics follow shared security/recovery checks,
    // before legacy feature-text matching.
    let recovery = recovery_diagnostic(err);
    if let Some(diagnostic) = recovery
        .or_else(|| err.downcast_ref::<crate::diagnostic::Diagnostic>())
        .or_else(|| {
            err.chain()
                .find_map(|cause| cause.downcast_ref::<crate::diagnostic::Diagnostic>())
        })
    {
        if err
            .chain()
            .any(|cause| cause.to_string().starts_with(LOCAL_READ_ONLY_ERROR_PREFIX))
        {
            return local_read_only_error();
        }
        // Recovery metadata controls advice. Recognize genuine session causes,
        // without classifying auth wording embedded in the recovery message.
        if recovery.is_some() {
            for cause in err.chain() {
                let message = cause.to_string();
                if (message.starts_with("No active session")
                    || message == session_key_relogin_message())
                    && let Some(classified) =
                        classify_auth_message(&message, &message.to_lowercase())
                {
                    return classified;
                }
            }
        } else if let Some(classified) = classify_auth_message(&text, &lower) {
            return classified;
        }
        return ClassifiedError {
            code: diagnostic.code,
            exit_code: diagnostic.exit_code,
            hints: diagnostic.hints.clone(),
        };
    }

    if text.contains("Provide exactly one of --query or --query-file")
        || text.contains("Provide at most one of --variables or --variables-file")
        || text.contains("Token from stdin is empty")
        || looks_like_clap_input_error(&lower)
    {
        return ClassifiedError {
            code: "invalid_input",
            exit_code: 10,
            hints: vec!["Check command arguments and input values.".to_string()],
        };
    }

    if lower.contains("unable to resolve broker portfolio id") {
        return ClassifiedError {
            code: "broker_context_missing",
            exit_code: 10,
            hints: vec![format!(
                "Provide --portfolio-id or run `{EXECUTABLE_NAME} broker context select --portfolio-id ...`."
            )],
        };
    }

    if lower.contains("unable to resolve overnight savings account id") {
        return ClassifiedError {
            code: "overnight_selection_required",
            exit_code: 10,
            hints: vec![
                "If multiple overnight accounts exist, rerun with `--savings-account-id <ID>`."
                    .to_string(),
            ],
        };
    }

    if lower.contains("overnight input invalid:") {
        return ClassifiedError {
            code: "overnight_input_invalid",
            exit_code: 10,
            hints: vec!["Check overnight command inputs and retry.".to_string()],
        };
    }

    if text.contains("SAVINGS_PLAN_INPUT_INVALID:") {
        return ClassifiedError {
            code: "savings_plan_input_invalid",
            exit_code: 10,
            hints: vec!["Check savings-plan command inputs and retry.".to_string()],
        };
    }

    if text.contains("SAVINGS_PLAN_CONFIG_UNAVAILABLE:") {
        return ClassifiedError {
            code: "savings_plan_config_unavailable",
            exit_code: 10,
            hints: vec![
                "Savings plan configuration is unavailable for the instrument in this context."
                    .to_string(),
            ],
        };
    }

    if text.contains("SAVINGS_PLAN_EX_ANTE_COST_UNAVAILABLE:") {
        return ClassifiedError {
            code: "savings_plan_ex_ante_cost_unavailable",
            exit_code: 30,
            hints: vec![
                "Ex-ante costs are unavailable. Do not submit; rerun phase 1 later.".to_string(),
            ],
        };
    }

    if text.contains("SAVINGS_PLAN_CONFIRMATION_NOT_FOUND:") {
        return ClassifiedError {
            code: "savings_plan_confirmation_not_found",
            exit_code: 10,
            hints: vec![
                "Run savings-plan phase 1 again to obtain a new confirmation id.".to_string(),
            ],
        };
    }

    if text.contains("SAVINGS_PLAN_CONFIRMATION_EXPIRED:") {
        return ClassifiedError {
            code: "savings_plan_confirmation_expired",
            exit_code: 10,
            hints: vec!["Run savings-plan phase 1 again; the confirmation expired.".to_string()],
        };
    }

    if text.contains("SAVINGS_PLAN_CONFIRMATION_ALREADY_USED:") {
        return ClassifiedError {
            code: "savings_plan_confirmation_already_used",
            exit_code: 10,
            hints: vec![
                "Run a new savings-plan phase 1 preview for a new client instruction.".to_string(),
            ],
        };
    }

    if text.contains("SAVINGS_PLAN_CONFIRMATION_CORRUPT:") {
        return ClassifiedError {
            code: "savings_plan_confirmation_corrupt",
            exit_code: 20,
            hints: vec![
                "Do not submit. Clear the corrupt local confirmation state and run phase 1 again."
                    .to_string(),
            ],
        };
    }

    for (prefix, code) in [
        (
            "SAVINGS_PLAN_CONFIRMATION_ENV_MISMATCH:",
            "savings_plan_confirmation_env_mismatch",
        ),
        (
            "SAVINGS_PLAN_CONFIRMATION_ACCOUNT_MISMATCH:",
            "savings_plan_confirmation_account_mismatch",
        ),
        (
            "SAVINGS_PLAN_CONFIRMATION_PORTFOLIO_MISMATCH:",
            "savings_plan_confirmation_portfolio_mismatch",
        ),
        (
            "SAVINGS_PLAN_CONFIRMATION_FIELDS_MISMATCH:",
            "savings_plan_confirmation_fields_mismatch",
        ),
    ] {
        if text.contains(prefix) {
            return ClassifiedError {
                code,
                exit_code: 10,
                hints: vec![
                    "The preview no longer matches. Run savings-plan phase 1 again.".to_string(),
                ],
            };
        }
    }

    if text.contains("SAVINGS_PLAN_SUBMISSION_FAILED:") {
        return ClassifiedError {
            code: "savings_plan_submission_failed",
            exit_code: 30,
            hints: vec!["The backend rejected the submission. Run a new phase 1 preview before trying again.".to_string()],
        };
    }

    if text.contains("SAVINGS_PLAN_SUBMISSION_UNKNOWN:") {
        return ClassifiedError {
            code: "savings_plan_submission_unknown",
            exit_code: 30,
            hints: vec![format!(
                "Do not retry the add command. Inspect `{EXECUTABLE_NAME} broker savings-plans` for the same account and portfolio first."
            )],
        };
    }

    if lower.contains("broker input invalid:") {
        return ClassifiedError {
            code: "broker_input_invalid",
            exit_code: 10,
            hints: vec!["Check broker command inputs and retry.".to_string()],
        };
    }

    if text.contains(BROKER_TRANSACTION_NOT_FOUND_ERROR_PREFIX) {
        return ClassifiedError {
            code: "broker_transaction_not_found",
            exit_code: 10,
            hints: vec![
                "Check the transaction id and selected broker portfolio, then retry.".to_string(),
            ],
        };
    }

    if text.contains(BROKER_PORTFOLIO_GROUP_NOT_FOUND_ERROR_PREFIX) {
        return ClassifiedError {
            code: "portfolio_group_not_found",
            exit_code: 10,
            hints: vec![
                "Check the group id and selected broker portfolio, then retry.".to_string(),
            ],
        };
    }

    if text.contains(BROKER_PORTFOLIO_GROUP_INVALID_CHARACTERS_ERROR_PREFIX) {
        return ClassifiedError {
            code: "portfolio_group_invalid_characters",
            exit_code: 10,
            hints: vec!["Remove the unsupported characters and retry.".to_string()],
        };
    }

    if text.contains(BROKER_PORTFOLIO_GROUPS_QUOTA_EXCEEDED_ERROR_PREFIX) {
        return ClassifiedError {
            code: "portfolio_groups_quota_exceeded",
            exit_code: 10,
            hints: vec![
                "Upgrade the offer or reduce existing portfolio groups, then retry.".to_string(),
            ],
        };
    }

    if text.contains(BROKER_PORTFOLIO_GROUPS_LIMIT_REACHED_ERROR_PREFIX) {
        return ClassifiedError {
            code: "portfolio_groups_limit_reached",
            exit_code: 10,
            hints: vec![
                "The technical maximum number of portfolio groups has been reached.".to_string(),
            ],
        };
    }

    if text.contains(BROKER_PORTFOLIO_GROUP_ALREADY_EXISTS_ERROR_PREFIX) {
        return ClassifiedError {
            code: "portfolio_group_already_exists",
            exit_code: 10,
            hints: vec!["Choose a different portfolio group name and retry.".to_string()],
        };
    }

    if text.contains(BROKER_PORTFOLIO_GROUP_CANNOT_BE_REMOVED_ERROR_PREFIX) {
        return ClassifiedError {
            code: "portfolio_group_cannot_be_removed",
            exit_code: 10,
            hints: vec!["Remove dependent items or pending activity, then retry.".to_string()],
        };
    }
    if text.contains(BROKER_CHART_DATA_UNAVAILABLE_PREFIX) {
        return ClassifiedError {
            code: "broker_chart_data_unavailable",
            exit_code: 10,
            hints: vec![
                "The instrument may not have market data for this timeframe; try another timeframe or security."
                    .to_string(),
            ],
        };
    }
    if lower.contains("broker response invalid:") {
        return ClassifiedError {
            code: "broker_response_invalid",
            exit_code: 30,
            hints: vec![
                "Backend response shape did not match expected broker contract.".to_string(),
            ],
        };
    }

    if lower.contains("overnight response invalid:") {
        return ClassifiedError {
            code: "overnight_response_invalid",
            exit_code: 30,
            hints: vec![
                "Backend response shape did not match expected overnight contract.".to_string(),
            ],
        };
    }

    if text.contains("FRACTIONAL_TRADING_UNAVAILABLE:") {
        return ClassifiedError {
            code: "fractional_trading_unavailable",
            exit_code: 10,
            hints: vec!["Fractional orders require EIX and portfolio and instrument eligibility. Fractional BUY orders also require a valid minimum order value. Do not change venue or quantity without a new preview and confirmation.".to_string()],
        };
    }

    if text.contains("TRADE_NOT_TRADABLE:") {
        return ClassifiedError {
            code: "trade_not_tradable",
            exit_code: 10,
            hints: vec![
                "Pick another instrument or venue and retry the pre-trade checks.".to_string(),
            ],
        };
    }

    if text.contains("CONFIRMATION_REQUIRED:") {
        return ClassifiedError {
            code: "confirmation_required",
            exit_code: 10,
            hints: vec![
                "Run phase 1 first, then repeat the same trade command with --confirm <id>."
                    .to_string(),
            ],
        };
    }

    if text.contains("CONFIRMATION_NOT_FOUND:") {
        return ClassifiedError {
            code: "confirmation_not_found",
            exit_code: 10,
            hints: vec!["The original submission identity cannot be established from this confirmation. Check orders and transactions for the original portfolio before another preview; do not submit again if an order exists or the outcome is unclear.".to_string()],
        };
    }

    if text.contains("CONFIRMATION_EXPIRED:") {
        return ClassifiedError {
            code: "confirmation_expired",
            exit_code: 10,
            hints: vec![
                "Confirmation tokens expire quickly; rerun phase 1 and retry phase 2.".to_string(),
            ],
        };
    }

    if text.contains("CONFIRMATION_ALREADY_USED:") {
        return ClassifiedError {
            code: "confirmation_already_used",
            exit_code: 10,
            hints: vec!["This confirmation was already submitted. Check orders and transactions for the original portfolio; do not submit the same intended order again. A separately intended order needs its own reviewed preview and explicit confirmation.".to_string()],
        };
    }

    if text.contains("CONFIRMATION_ENV_MISMATCH:") {
        return ClassifiedError {
            code: "confirmation_env_mismatch",
            exit_code: 10,
            hints: vec![
                "Use the same environment as phase 1. Reconcile any previous submission outcome before considering a replacement preview."
                    .to_string(),
            ],
        };
    }

    if text.contains("CONFIRMATION_FIELDS_MISMATCH:") {
        return ClassifiedError {
            code: "confirmation_fields_mismatch",
            exit_code: 10,
            hints: vec![
                "Use exactly the phase-1 trade inputs (isin/amount-or-shares/venue/order-type/limit-price/stop-price). If an earlier submission may have dispatched, reconcile its orders and transactions before a replacement preview."
                    .to_string(),
            ],
        };
    }

    if text.contains(LOCAL_TRADE_CONTROL_ISIN_NOT_ALLOWED_PREFIX) {
        return ClassifiedError {
            code: "trade_control_isin_not_allowed",
            exit_code: 10,
            hints: vec![
                "Choose an ISIN listed in local trade_controls.allowed_isins or update the local config."
                    .to_string(),
            ],
        };
    }

    if text.contains(LOCAL_TRADE_CONTROL_ISIN_DENIED_PREFIX) {
        return ClassifiedError {
            code: "trade_control_isin_denied",
            exit_code: 10,
            hints: vec![
                "Choose another ISIN or update local trade_controls.denied_isins.".to_string(),
            ],
        };
    }

    if text.contains(LOCAL_TRADE_CONTROL_ORDER_NOTIONAL_EXCEEDED_PREFIX) {
        return ClassifiedError {
            code: "trade_control_order_notional_exceeded",
            exit_code: 10,
            hints: vec![
                "Reduce the order size or raise local trade_controls.max_order_notional, then rerun phase 1."
                    .to_string(),
            ],
        };
    }

    if text.contains(LOCAL_READ_ONLY_ERROR_PREFIX) {
        return local_read_only_error();
    }

    if text.contains("CONFIRMATION_WARNING_VERSION_REQUIRED:") {
        return ClassifiedError {
            code: "confirmation_warning_version_required",
            exit_code: 10,
            hints: vec!["Rerun phase 1 and confirm again; warning context changed.".to_string()],
        };
    }

    if text.contains("CONFIRMATION_APPROPRIATENESS_WARNING_ACK_REQUIRED:") {
        return ClassifiedError {
            code: "confirmation_appropriateness_warning_ack_required",
            exit_code: 10,
            hints: vec![
                "Repeat the phase-2 trade command with --acknowledge-appropriateness-warning."
                    .to_string(),
            ],
        };
    }

    if text.contains("SUITABILITY_QUESTIONNAIRE_REQUIRED:") {
        return ClassifiedError {
            code: "suitability_questionnaire_required",
            exit_code: 10,
            hints: vec![
                "Complete the required suitability questionnaire in web or mobile, then rerun phase 1."
                    .to_string(),
            ],
        };
    }

    if text.contains("UNSUPPORTED_TRADE_SUITABILITY_TYPE:") {
        return ClassifiedError {
            code: "unsupported_trade_suitability_type",
            exit_code: 10,
            hints: vec!["Use web or mobile for this product flow.".to_string()],
        };
    }

    if text.contains("SUITABILITY_ID_MISSING:") {
        return ClassifiedError {
            code: "suitability_id_missing",
            exit_code: 30,
            hints: vec![
                "The backend omitted the suitability id needed for order submission; retry later or investigate the response contract."
                    .to_string(),
            ],
        };
    }

    if text.contains("PRESENTATION_MAPPING_INCOMPLETE:") {
        return ClassifiedError {
            code: "presentation_mapping_incomplete",
            exit_code: 10,
            hints: vec![
                "Phase 1 presentation mapping is incomplete; retry or update the client."
                    .to_string(),
            ],
        };
    }

    if text.contains("APPROPRIATENESS_REQUIRED:") {
        return ClassifiedError {
            code: "appropriateness_required",
            exit_code: 10,
            hints: vec![
                "Complete appropriateness questionnaire flow before retrying trade.".to_string(),
            ],
        };
    }

    if text.contains("APPROPRIATENESS_WARNING_ACK_REQUIRED:") {
        return ClassifiedError {
            code: "appropriateness_warning_ack_required",
            exit_code: 10,
            hints: vec!["Provide the exact acknowledgement text when prompted.".to_string()],
        };
    }

    if text.contains("ORDER_SIZE_BELOW_ONE_SHARE:") {
        return ClassifiedError {
            code: "order_size_below_one_share",
            exit_code: 10,
            hints: vec![crate::trade::ORDER_SIZE_BELOW_ONE_SHARE_RECOVERY.to_string()],
        };
    }

    if text.contains("EX_ANTE_COST_UNAVAILABLE:") {
        return ClassifiedError {
            code: "ex_ante_cost_unavailable",
            exit_code: 10,
            hints: vec![
                "Quote or ex-ante costs are unavailable for this trade attempt.".to_string(),
            ],
        };
    }

    if text.contains("DISCLOSURE_NOT_ACKNOWLEDGED:") {
        return ClassifiedError {
            code: "disclosure_not_acknowledged",
            exit_code: 10,
            hints: vec![
                "Confirm the ex-ante disclosure acknowledgement exactly as prompted.".to_string(),
            ],
        };
    }

    if text.contains("ORDER_CONFIRMATION_REQUIRED:") {
        return ClassifiedError {
            code: "order_confirmation_required",
            exit_code: 10,
            hints: vec!["Provide exact PLACE ORDER confirmation when prompted.".to_string()],
        };
    }

    if text.contains("ORDER_SUBMISSION_FAILED:") {
        return ClassifiedError {
            code: "order_submission_failed",
            exit_code: 30,
            hints: vec![
                "For the same portfolio, check transactions or order status first. Do not retry or create a new preview if an order exists or the outcome is unclear. Eligible intentional retries retain the original key; backend deduplication checks only the last order per portfolio."
                    .to_string(),
            ],
        };
    }

    if lower.contains("trade input invalid:") {
        return ClassifiedError {
            code: "trade_input_invalid",
            exit_code: 10,
            hints: vec!["Check trade arguments and retry.".to_string()],
        };
    }

    if lower.contains("trade response invalid:") {
        return ClassifiedError {
            code: "trade_response_invalid",
            exit_code: 30,
            hints: vec!["Backend response shape did not match trade contract.".to_string()],
        };
    }

    if let Some(classified) = classify_auth_message(&text, &lower) {
        return classified;
    }

    if lower.contains("failed to call graphql endpoint")
        || lower.contains("failed to fetch")
        || lower.contains("error sending request")
    {
        return ClassifiedError {
            code: "network_error",
            exit_code: 30,
            hints: vec!["Check network connectivity and endpoint reachability.".to_string()],
        };
    }

    if text.contains("RATE_LIMITED:") {
        let mut hints = vec!["Wait before retrying the command.".to_string()];
        if lower.contains("retry after") {
            hints.push("Respect backend Retry-After guidance when present.".to_string());
        }
        return ClassifiedError {
            code: "rate_limited",
            exit_code: 30,
            hints,
        };
    }

    if lower.contains("graphql http error") {
        return ClassifiedError {
            code: "backend_http_error",
            exit_code: 30,
            hints: vec!["Inspect backend response and token validity.".to_string()],
        };
    }

    if err
        .chain()
        .any(|cause| cause.is::<crate::graphql::GraphqlReadServerError>())
    {
        return ClassifiedError {
            code: "backend_graphql_error",
            exit_code: 30,
            hints: vec!["The backend could not complete the read. Retry later.".to_string()],
        };
    }

    ClassifiedError {
        code: "internal_error",
        exit_code: 1,
        hints: Vec::new(),
    }
}

fn full_error_text(err: &Error) -> String {
    err.chain()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(": ")
}

fn format_error_chain_for_display(err: &Error) -> String {
    let mut chain = err.chain().map(ToString::to_string);
    let Some(message) = chain.next() else {
        return String::new();
    };

    let causes = chain.collect::<Vec<_>>();
    if causes.is_empty() {
        return message;
    }

    let mut formatted = message;
    formatted.push_str("\n\nCaused by:");
    for cause in causes {
        formatted.push_str("\n  ");
        formatted.push_str(&cause);
    }
    formatted
}

fn session_storage_error_in_chain(err: &Error) -> Option<&SessionStorageError> {
    err.chain()
        .find_map(|cause| cause.downcast_ref::<SessionStorageError>())
}

fn secure_enclave_key_locked_in_chain(err: &Error) -> bool {
    err.downcast_ref::<SecureEnclaveKeyLocked>().is_some()
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::anyhow;

    #[test]
    fn legacy_human_errors_preserve_messages_and_exit_without_typed_hints() {
        let error = Error::new(crate::diagnostic::Diagnostic::new(
            "test_contract_invalid",
            30,
            "Invalid response",
            vec!["Inspect the response.".into()],
        ))
        .context("Request failed");
        let message = human_error_message(&error);
        assert_eq!(human_typed_diagnostic(&error).unwrap().exit_code, 30);
        let legacy = preserve_legacy_human_error(error);
        assert_eq!(human_error_message(&legacy), message);
        assert!(human_typed_diagnostic(&legacy).is_none());
        assert_eq!(print_human_error(&legacy), 1);
        assert!(
            legacy
                .chain()
                .any(|cause| cause.is::<crate::diagnostic::Diagnostic>())
        );
    }

    #[test]
    fn neutral_diagnostics_survive_context_and_precede_legacy_text() {
        let diagnostic = crate::diagnostic::Diagnostic::new(
            "test_contract_invalid",
            30,
            "Broker input invalid: fixture",
            vec!["Inspect the response.".into()],
        );
        let error = anyhow::Error::new(diagnostic).context("Request failed");
        let classified = classify_error(&error);
        assert_eq!(classified.code, "test_contract_invalid");
        assert_eq!(classified.exit_code, 30);
        assert_eq!(classified.hints, ["Inspect the response."]);
    }

    #[test]
    fn recovery_preserves_complete_messages_and_safe_hints_despite_embedded_auth_text() {
        for code in ["order_submission_failed", "trade_reconciliation_required"] {
            let error = Error::new(crate::diagnostic::Diagnostic::new(
                code,
                30,
                format!(
                    "Recovery failed: No active session; {REFRESH_RELOGIN_REQUIRED_PREFIX}; {}; {}",
                    session_key_relogin_message(),
                    "storage failure ".repeat(30)
                ),
                vec!["Further placement is blocked pending reconciliation.".into()],
            ));
            let classified = classify_error(&error);
            let envelope = serde_json::to_value(classified_error_envelope(
                "broker.trade.buy",
                &user_error_message(&error),
                &classified,
                recovery_diagnostic(&error),
            ))
            .unwrap();
            assert_eq!(classified.exit_code, 30);
            assert_eq!(envelope["error"]["code"], code);
            assert_eq!(envelope["error"]["message"], user_error_message(&error));
            assert_eq!(
                envelope["hints"][0],
                "Further placement is blocked pending reconciliation."
            );
        }
    }

    #[test]
    fn fractional_sell_diagnostic_has_the_same_human_and_machine_recovery() {
        let sellable = crate::broker::trade::SellQuantity::parse("2.5").unwrap();
        let error = crate::broker::trade::resolve_sell_quantity(
            "1.5",
            "MUNC",
            Some(&sellable),
            Some(false),
        )
        .unwrap_err();
        let classified = classify_error(&error);
        let envelope = serde_json::to_value(classified_error_envelope(
            "broker.trade.sell",
            &user_error_message(&error),
            &classified,
            None,
        ))
        .unwrap();
        assert_eq!(classified.exit_code, 10);
        assert_eq!(
            envelope["error"]["code"],
            "trade_fractional_sell_unsupported"
        );
        assert_eq!(envelope["error"]["message"], human_error_message(&error));
        assert_eq!(human_typed_diagnostic(&error), Some(classified));
        assert!(
            envelope["hints"][0]
                .as_str()
                .unwrap()
                .contains("new preview")
        );
        assert!(!envelope.to_string().contains("retry"));
    }

    #[test]
    fn recovery_context_controls_complete_error_output() {
        for recovery_code in ["order_submission_failed", "trade_reconciliation_required"] {
            for (cause, code, exit) in [
                (locked_secure_enclave_error(), "device_locked", 20),
                (Error::new(SessionChanged), "session_changed", 20),
                (
                    crate::auth::refresh_retryable_with_error(
                        "Verified access token could not be saved. Retry the command",
                        Error::new(SessionStorageError::secret_store_unavailable(
                            keyring_core::Error::NoDefaultStore,
                        )),
                    )
                    .into_error(),
                    recovery_code,
                    30,
                ),
                (anyhow!("No active session for dev"), "no_session", 20),
                (
                    anyhow!(session_key_relogin_message()),
                    "refresh_relogin_required",
                    20,
                ),
                (
                    Error::new(crate::diagnostic::Diagnostic::new(
                        "unsupported_trade_suitability_type",
                        10,
                        "Use the app instead",
                        vec!["Request a new preview".into()],
                    )),
                    recovery_code,
                    30,
                ),
                (anyhow!("preparation failed"), recovery_code, 30),
            ] {
                let message = "Order placement is blocked pending reconciliation.";
                let error = cause.context(crate::diagnostic::Diagnostic::new(
                    recovery_code,
                    30,
                    message,
                    vec![message.into()],
                ));
                let classified = classify_error(&error);
                let envelope = serde_json::to_value(classified_error_envelope(
                    "broker.trade.buy",
                    &user_error_message(&error),
                    &classified,
                    recovery_diagnostic(&error),
                ))
                .unwrap();
                assert_eq!(classified.exit_code, exit);
                assert_eq!(envelope["error"]["code"], code);
                assert_eq!(envelope["error"]["message"], message);
                assert_eq!(envelope["hints"], serde_json::json!([message]));
                assert_eq!(human_error_message(&error), message);
                assert_eq!(human_typed_diagnostic(&error), Some(classified));
                assert_eq!(
                    human_error_message(&preserve_legacy_human_error(error)),
                    message
                );
            }
        }
    }

    #[test]
    fn neutral_diagnostics_preserve_security_and_recovery_precedence() {
        for diagnostic_code in [
            "test_contract_invalid",
            "order_submission_failed",
            "trade_reconciliation_required",
        ] {
            for (error, expected) in [
                (locked_secure_enclave_error(), "device_locked"),
                (anyhow!("{LOCAL_READ_ONLY_ERROR_PREFIX}"), "local_read_only"),
                (
                    anyhow!("{REFRESH_RETRYABLE_PREFIX} retry safely"),
                    if diagnostic_code == "test_contract_invalid" {
                        "refresh_retryable"
                    } else {
                        diagnostic_code
                    },
                ),
                (
                    anyhow!("{REFRESH_RELOGIN_REQUIRED_PREFIX} log in again"),
                    "refresh_relogin_required",
                ),
                (
                    anyhow::Error::new(SessionStorageError::secret_store_unavailable(
                        keyring_core::Error::NoDefaultStore,
                    )),
                    "secret_storage_unavailable",
                ),
                (anyhow::Error::new(SessionChanged), "session_changed"),
            ] {
                let error = error.context(crate::diagnostic::Diagnostic::new(
                    diagnostic_code,
                    30,
                    "Fixture failed",
                    Vec::new(),
                ));
                assert_eq!(classify_error(&error).code, expected);
                assert_eq!(human_typed_diagnostic(&error).unwrap().code, expected);
            }
        }
    }

    #[test]
    fn legacy_feature_errors_keep_precedence_over_embedded_auth_text() {
        for marker in [
            "No active session",
            REFRESH_RELOGIN_REQUIRED_PREFIX,
            LOCAL_READ_ONLY_ERROR_PREFIX,
            "unsupported_grant_type",
        ] {
            for (message, code, exit_code) in [
                (
                    format!("Broker input invalid: duplicate id '{marker}'"),
                    "broker_input_invalid",
                    10,
                ),
                (
                    format!("SAVINGS_PLAN_SUBMISSION_UNKNOWN: {marker}"),
                    "savings_plan_submission_unknown",
                    30,
                ),
            ] {
                let classified = classify_error(&anyhow!(message));
                assert_eq!((classified.code, classified.exit_code), (code, exit_code));
            }
        }
    }

    fn clap_error(kind: ErrorKind) -> ClapError {
        ClapError::raw(kind, "parse failed")
    }

    fn locked_secure_enclave_error() -> Error {
        crate::platform::dpop::map_secure_enclave_signing_error(-25308, "OSStatus error -25308")
            .context("Failed generating DPoP proof for GraphQL request")
    }

    #[test]
    fn classify_locked_secure_enclave_key_error() {
        let err = locked_secure_enclave_error();

        let classified = classify_error(&err);

        assert_eq!(classified.code, "device_locked");
        assert_eq!(classified.exit_code, 20);
        assert_eq!(
            classified.hints,
            vec!["If the Mac is already unlocked, check Secure Enclave and keychain access."]
        );
    }

    #[test]
    fn locked_secure_enclave_key_uses_fixed_machine_envelope_message() {
        let err = locked_secure_enclave_error();
        let classified = classify_error(&err);
        let envelope =
            classified_error_envelope("broker.quote", &user_error_message(&err), &classified, None);
        let value = serde_json::to_value(envelope).expect("serialize machine envelope");

        assert_eq!(value["ok"], false);
        assert_eq!(value["command"], "broker.quote");
        assert_eq!(value["error"]["code"], "device_locked");
        assert_eq!(
            value["error"]["message"],
            "The Mac is locked, so the Secure Enclave signing key cannot be used. Unlock the Mac and retry."
        );
        assert_eq!(
            value["hints"],
            serde_json::json!([
                "If the Mac is already unlocked, check Secure Enclave and keychain access."
            ])
        );
        assert!(
            !value["error"]["message"]
                .as_str()
                .expect("machine error message")
                .contains("OSStatus")
        );
    }

    #[test]
    fn generic_osstatus_interaction_not_allowed_text_remains_internal_error() {
        let err =
            anyhow!("Failed generating DPoP proof for GraphQL request: OSStatus error -25308");

        let classified = classify_error(&err);

        assert_eq!(classified.code, "internal_error");
        assert_eq!(classified.exit_code, 1);
    }

    #[test]
    fn unmarked_secure_enclave_error_remains_internal_error() {
        let err = crate::platform::dpop::map_secure_enclave_signing_error(
            -25309,
            "native Secure Enclave signing failure",
        )
        .context("Failed generating DPoP proof for GraphQL request");

        let classified = classify_error(&err);

        assert_eq!(classified.code, "internal_error");
        assert_eq!(classified.exit_code, 1);
    }

    #[test]
    fn human_error_message_retains_locked_secure_enclave_guidance() {
        let message = human_error_message(&locked_secure_enclave_error());

        assert!(message.contains(
            "The Mac is locked, so the Secure Enclave signing key cannot be used. Unlock the Mac and retry."
        ));
    }

    #[test]
    fn classify_no_session_error() {
        let err = anyhow!("No active session for dev.");
        let c = classify_error(&err);
        assert_eq!(c.code, "no_session");
        assert_eq!(c.exit_code, 20);
        assert_eq!(
            c.hints,
            vec![format!(
                "Run '{EXECUTABLE_NAME} login' first to create a session."
            )]
        );
    }

    #[test]
    fn classify_broker_context_missing_error() {
        let err = anyhow!("Unable to resolve broker portfolio id.");
        let c = classify_error(&err);
        assert_eq!(c.code, "broker_context_missing");
        assert_eq!(c.exit_code, 10);
    }

    #[test]
    fn portfolio_group_membership_validation_uses_machine_input_error_envelope() {
        let err = anyhow!(
            "Broker input invalid: ISINs already assigned to portfolio group 'group-1': [US0378331005]"
        );
        let classified = classify_error(&err);
        let envelope = classified_error_envelope(
            "broker.portfolio-groups.assign",
            &user_error_message(&err),
            &classified,
            None,
        );
        let value = serde_json::to_value(envelope).expect("serialize machine envelope");

        assert_eq!(value["command"], "broker.portfolio-groups.assign");
        assert_eq!(value["error"]["code"], "broker_input_invalid");
        assert_eq!(
            value["error"]["message"],
            "Broker input invalid: ISINs already assigned to portfolio group 'group-1': [US0378331005]"
        );
    }

    #[test]
    fn classify_clap_missing_required_argument_error() {
        let err = anyhow!(
            "error: the following required arguments were not provided:\n  --portfolio-id <PORTFOLIO_ID>\n\nUsage: sc broker context select --portfolio-id <PORTFOLIO_ID>"
        );
        let c = classify_error(&err);
        assert_eq!(c.code, "invalid_input");
        assert_eq!(c.exit_code, 10);
    }

    #[test]
    fn classify_clap_invalid_subcommand_error() {
        let err = anyhow!("error: unrecognized subcommand 'bogus'\n\nUsage: sc broker <COMMAND>");
        let c = classify_error(&err);
        assert_eq!(c.code, "invalid_input");
        assert_eq!(c.exit_code, 10);
    }

    #[test]
    fn classify_non_clap_subcommand_text_does_not_match_invalid_input() {
        let err = anyhow!("downstream service reported that the subcommand failed unexpectedly");
        let c = classify_error(&err);
        assert_eq!(c.code, "internal_error");
        assert_eq!(c.exit_code, 1);
    }

    #[test]
    fn classify_common_clap_kinds_as_invalid_input() {
        for kind in [
            ErrorKind::UnknownArgument,
            ErrorKind::InvalidValue,
            ErrorKind::TooManyValues,
            ErrorKind::TooFewValues,
            ErrorKind::WrongNumberOfValues,
            ErrorKind::ArgumentConflict,
            ErrorKind::NoEquals,
            ErrorKind::ValueValidation,
        ] {
            let classified = classify_clap_error(&clap_error(kind));
            assert_eq!(classified.code, "invalid_input");
            assert_eq!(classified.exit_code, 10);
            assert_eq!(
                classified.hints,
                vec!["Check command arguments and input values."]
            );
        }
    }

    #[test]
    fn classify_broker_response_invalid_error() {
        let err =
            anyhow!("Broker response invalid: missing account.brokerPortfolio.watchlist.items");
        let c = classify_error(&err);
        assert_eq!(c.code, "broker_response_invalid");
        assert_eq!(c.exit_code, 30);
    }

    #[test]
    fn classify_broker_chart_data_unavailable_error() {
        let message = "Chart data is unavailable for ISIN 'US0378331005' in the '1d' timeframe.";
        let err = anyhow!(message);

        let classified = classify_error(&err);
        assert_eq!(classified.code, "broker_chart_data_unavailable");
        assert_eq!(classified.exit_code, 10);
        assert_eq!(
            classified.hints,
            vec![
                "The instrument may not have market data for this timeframe; try another timeframe or security."
            ]
        );

        let envelope =
            classified_error_envelope("broker.chart", &user_error_message(&err), &classified, None);
        let value = serde_json::to_value(envelope).expect("serialize machine envelope");
        assert_eq!(value["error"]["code"], "broker_chart_data_unavailable");
        assert_eq!(value["error"]["message"], message);
        assert_eq!(human_error_message(&err), message);
        assert!(message.starts_with(BROKER_CHART_DATA_UNAVAILABLE_PREFIX));
    }

    #[test]
    fn classify_broker_transaction_not_found_error() {
        let err = anyhow!("Broker transaction not found: field 'transaction_id' was not found");
        let c = classify_error(&err);
        assert_eq!(c.code, "broker_transaction_not_found");
        assert_eq!(c.exit_code, 10);
        assert!(
            c.hints
                .iter()
                .any(|hint| hint.contains("selected broker portfolio"))
        );
    }

    #[test]
    fn classify_portfolio_group_not_found_error() {
        let err = anyhow!(
            "Broker portfolio group not found: portfolio group 'group-1' was not found in the active portfolio"
        );
        let c = classify_error(&err);
        assert_eq!(c.code, "portfolio_group_not_found");
        assert_eq!(c.exit_code, 10);
        assert!(
            c.hints
                .iter()
                .any(|hint| hint.contains("selected broker portfolio"))
        );
    }

    #[test]
    fn classify_portfolio_group_lifecycle_validation_errors() {
        let cases = [
            (
                "Broker portfolio group invalid characters: name contains '@'",
                "portfolio_group_invalid_characters",
            ),
            (
                "Broker portfolio groups quota exceeded: offer does not allow another group",
                "portfolio_groups_quota_exceeded",
            ),
            (
                "Broker portfolio groups limit reached: technical maximum reached",
                "portfolio_groups_limit_reached",
            ),
            (
                "Broker portfolio group already exists: Group already exists",
                "portfolio_group_already_exists",
            ),
            (
                "Broker portfolio group cannot be removed: The portfolio group cannot be removed",
                "portfolio_group_cannot_be_removed",
            ),
        ];

        for (message, code) in cases {
            assert_eq!(classify_error(&anyhow!(message)).code, code);
        }
    }

    #[test]
    fn classify_refresh_relogin_required_error() {
        let err = anyhow!(
            "{REFRESH_RELOGIN_REQUIRED_PREFIX} Token refresh requires a new login (OAuth 400 - invalid_grant). Run 'sc login'."
        );
        let c = classify_error(&err);
        assert_eq!(c.code, "refresh_relogin_required");
        assert_eq!(c.exit_code, 20);
    }

    #[test]
    fn classify_retryable_refresh_error() {
        let err = anyhow!(
            "{REFRESH_RETRYABLE_PREFIX} Token refresh succeeded, but token verification is temporarily unavailable."
        );
        let classified = classify_error(&err);

        assert_eq!(classified.code, "refresh_retryable");
        assert_eq!(classified.exit_code, 30);
        assert_eq!(
            sanitize_error_message(&err.to_string()),
            "Token refresh succeeded, but token verification is temporarily unavailable."
        );
    }

    #[test]
    fn classify_retryable_refresh_overrides_underlying_typed_storage_error() {
        let _lock = crate::lock_test_env();
        let storage_error = anyhow::Error::new(SessionStorageError::secret_store_unavailable(
            keyring_core::Error::NoDefaultStore,
        ));
        let error = crate::auth::refresh_retryable_with_error(
            "The rotated refresh token was saved but final session persistence failed. Retry the command",
            storage_error,
        )
        .into_error()
        .context("Authenticated command failed");

        assert!(session_storage_error_in_chain(&error).is_some());
        let classified = classify_error(&error);
        assert_eq!(classified.code, "refresh_retryable");
        assert_eq!(classified.exit_code, 30);
        assert_eq!(
            classified.hints,
            vec!["Retry the command. The stored session was preserved."]
        );
    }

    #[test]
    fn classify_local_read_only_error() {
        let err = anyhow!(
            "{LOCAL_READ_ONLY_ERROR_PREFIX} local read-only mode blocks write operation 'BrokerAddToWatchlist'. Re-login without --local-read-only to perform write operations."
        );
        let c = classify_error(&err);
        assert_eq!(c.code, "local_read_only");
        assert_eq!(c.exit_code, 10);
        assert_eq!(
            c.hints,
            vec![format!(
                "Run `{EXECUTABLE_NAME} login` without `--local-read-only` to perform write operations."
            )]
        );
    }

    #[test]
    fn classify_trade_control_isin_not_allowed_error() {
        let err = anyhow!(
            "{LOCAL_TRADE_CONTROL_ISIN_NOT_ALLOWED_PREFIX} local trade controls require ISIN 'US0378331005' to be present in allowed_isins"
        );
        let c = classify_error(&err);
        assert_eq!(c.code, "trade_control_isin_not_allowed");
        assert_eq!(c.exit_code, 10);
    }

    #[test]
    fn classify_trade_control_isin_denied_error() {
        let err = anyhow!(
            "{LOCAL_TRADE_CONTROL_ISIN_DENIED_PREFIX} local trade controls deny ISIN 'US0378331005' via denied_isins"
        );
        let c = classify_error(&err);
        assert_eq!(c.code, "trade_control_isin_denied");
        assert_eq!(c.exit_code, 10);
    }

    #[test]
    fn classify_trade_control_order_notional_exceeded_error() {
        let err = anyhow!(
            "{LOCAL_TRADE_CONTROL_ORDER_NOTIONAL_EXCEEDED_PREFIX} local trade controls block estimated order notional '1200' because it exceeds max_order_notional '1000'"
        );
        let c = classify_error(&err);
        assert_eq!(c.code, "trade_control_order_notional_exceeded");
        assert_eq!(c.exit_code, 10);
    }

    #[test]
    fn classify_secret_storage_unavailable_error() {
        let err = anyhow::Error::new(SessionStorageError::secret_store_unavailable(
            keyring_core::Error::PlatformFailure(Box::new(std::io::Error::other(
                "DBus error: org.freedesktop.secrets",
            ))),
        ))
        .context(format!(
            "Storage diagnostic mentions {REFRESH_RETRYABLE_PREFIX}"
        ));
        let c = classify_error(&err);
        assert_eq!(c.code, "secret_storage_unavailable");
        assert_eq!(c.exit_code, 20);
        assert!(c.hints[0].contains("session_backend = \"file\""));
        #[cfg(target_os = "windows")]
        assert!(c.hints[0].contains("signing_key_backend = \"file\""));
    }

    #[test]
    fn classify_failed_refresh_recovery_write_requires_relogin_before_storage_repair() {
        let err = anyhow::Error::new(SessionStorageError::secret_store_unavailable(
            keyring_core::Error::NoDefaultStore,
        ))
        .context(format!(
            "{REFRESH_RELOGIN_REQUIRED_PREFIX} rotated token could not be saved"
        ));
        let classified = classify_error(&err);
        assert_eq!(classified.code, "refresh_relogin_required");
        assert_eq!(classified.exit_code, 20);
        assert!(classified.hints[0].contains(&format!("{EXECUTABLE_NAME} login")));
        #[cfg(target_os = "windows")]
        assert!(classified.hints[0].contains("signing_key_backend = \"file\""));
    }

    #[test]
    fn classify_dpop_session_key_relogin_error() {
        let err = anyhow!(crate::platform::dpop::session_key_relogin_message());
        let c = classify_error(&err);
        assert_eq!(c.code, "refresh_relogin_required");
        assert_eq!(c.exit_code, 20);
        assert_eq!(
            c.hints,
            vec![format!(
                "Run '{EXECUTABLE_NAME} login' again to create a fresh session."
            )]
        );
    }

    #[test]
    fn classify_session_changed_through_context_and_serialize_recovery() {
        for error in [
            Error::new(SessionChanged),
            Error::new(SessionChanged).context("Whoami could not finish"),
        ] {
            let classified = classify_error(&error);
            assert_eq!(classified.code, "session_changed");
            assert_eq!(classified.exit_code, 20);
            let envelope =
                classified_error_envelope("whoami", &user_error_message(&error), &classified, None);
            let json = serde_json::to_value(envelope).expect("error envelope");
            assert_eq!(json["ok"], false);
            assert_eq!(json["error"]["code"], "session_changed");
            assert_eq!(
                json["hints"][0],
                format!(
                    "Verify the active identity with '{EXECUTABLE_NAME} whoami' and check the intended portfolio before rerunning the command."
                )
            );
            let human_message = human_error_message(&error);
            assert!(human_message.contains("Active session changed"));
            assert!(human_message.contains(&format!(
                "Verify the active identity with '{EXECUTABLE_NAME} whoami'"
            )));
            assert!(human_message.contains("check the intended portfolio before rerunning"));
        }
    }

    #[test]
    fn classify_rate_limited_error_without_retry_after() {
        let err =
            anyhow!("RATE_LIMITED: backend rate limit exceeded during BrokerOverview; retry later");
        let c = classify_error(&err);
        assert_eq!(c.code, "rate_limited");
        assert_eq!(c.exit_code, 30);
        assert_eq!(c.hints, vec!["Wait before retrying the command."]);
    }

    #[test]
    fn classify_rate_limited_error_with_retry_after_guidance() {
        let err = anyhow!(
            "RATE_LIMITED: backend rate limit exceeded during BrokerOverview; retry after 30s"
        );
        let c = classify_error(&err);
        assert_eq!(c.code, "rate_limited");
        assert_eq!(c.exit_code, 30);
        assert_eq!(
            c.hints,
            vec![
                "Wait before retrying the command.",
                "Respect backend Retry-After guidance when present."
            ]
        );
    }

    #[test]
    fn classify_savings_plan_input_invalid_error() {
        let err = anyhow!("SAVINGS_PLAN_INPUT_INVALID: field 'amount' must be a positive decimal");
        let c = classify_error(&err);
        assert_eq!(c.code, "savings_plan_input_invalid");
        assert_eq!(c.exit_code, 10);
    }

    #[test]
    fn classify_wrapped_savings_plan_input_invalid_error() {
        let err = anyhow!(
            "SAVINGS_PLAN_INPUT_INVALID: Broker input invalid: field 'isin' must be a valid ISIN"
        );
        let c = classify_error(&err);
        assert_eq!(c.code, "savings_plan_input_invalid");
        assert_eq!(c.exit_code, 10);
    }

    #[test]
    fn classify_savings_plan_config_unavailable_error() {
        let err = anyhow!("SAVINGS_PLAN_CONFIG_UNAVAILABLE: missing schedules in config");
        let c = classify_error(&err);
        assert_eq!(c.code, "savings_plan_config_unavailable");
        assert_eq!(c.exit_code, 10);
    }

    #[test]
    fn classify_new_savings_plan_confirmation_errors() {
        for (message, code, exit_code) in [
            (
                "SAVINGS_PLAN_EX_ANTE_COST_UNAVAILABLE: missing total",
                "savings_plan_ex_ante_cost_unavailable",
                30,
            ),
            (
                "SAVINGS_PLAN_CONFIRMATION_NOT_FOUND: missing",
                "savings_plan_confirmation_not_found",
                10,
            ),
            (
                "SAVINGS_PLAN_CONFIRMATION_EXPIRED: expired",
                "savings_plan_confirmation_expired",
                10,
            ),
            (
                "SAVINGS_PLAN_CONFIRMATION_ALREADY_USED: consumed",
                "savings_plan_confirmation_already_used",
                10,
            ),
            (
                "SAVINGS_PLAN_CONFIRMATION_CORRUPT: invalid JSON",
                "savings_plan_confirmation_corrupt",
                20,
            ),
            (
                "SAVINGS_PLAN_CONFIRMATION_ENV_MISMATCH: wrong env",
                "savings_plan_confirmation_env_mismatch",
                10,
            ),
            (
                "SAVINGS_PLAN_CONFIRMATION_ACCOUNT_MISMATCH: wrong account",
                "savings_plan_confirmation_account_mismatch",
                10,
            ),
            (
                "SAVINGS_PLAN_CONFIRMATION_PORTFOLIO_MISMATCH: wrong portfolio",
                "savings_plan_confirmation_portfolio_mismatch",
                10,
            ),
            (
                "SAVINGS_PLAN_CONFIRMATION_FIELDS_MISMATCH: costs changed",
                "savings_plan_confirmation_fields_mismatch",
                10,
            ),
            (
                "SAVINGS_PLAN_SUBMISSION_FAILED: backend rejected",
                "savings_plan_submission_failed",
                30,
            ),
            (
                "SAVINGS_PLAN_SUBMISSION_UNKNOWN: timeout",
                "savings_plan_submission_unknown",
                30,
            ),
        ] {
            let classified = classify_error(&anyhow!(message));
            assert_eq!(classified.code, code, "{message}");
            assert_eq!(classified.exit_code, exit_code, "{message}");
        }
    }

    #[test]
    fn classify_trade_not_tradable_error() {
        let err = anyhow!("TRADE_NOT_TRADABLE: buy trading is not available on venue 'MUNC'");
        let c = classify_error(&err);
        assert_eq!(c.code, "trade_not_tradable");
        assert_eq!(c.exit_code, 10);
    }

    #[test]
    fn classify_disclosure_not_acknowledged_error() {
        let err =
            anyhow!("DISCLOSURE_NOT_ACKNOWLEDGED: ex-ante disclosure acknowledgement required");
        let c = classify_error(&err);
        assert_eq!(c.code, "disclosure_not_acknowledged");
        assert_eq!(c.exit_code, 10);
    }

    #[test]
    fn classify_order_submission_failed_error() {
        let err = anyhow!("ORDER_SUBMISSION_FAILED: timeout");
        let c = classify_error(&err);
        assert_eq!(c.code, "order_submission_failed");
        assert_eq!(c.exit_code, 30);
        assert!(
            c.hints
                .iter()
                .any(|hint| hint.contains("check transactions or order status first"))
        );
    }

    #[test]
    fn classify_confirmation_appropriateness_warning_ack_required_error() {
        let err = anyhow!(
            "CONFIRMATION_APPROPRIATENESS_WARNING_ACK_REQUIRED: phase 1 requires acknowledgement of an appropriateness warning"
        );
        let c = classify_error(&err);
        assert_eq!(c.code, "confirmation_appropriateness_warning_ack_required");
        assert_eq!(c.exit_code, 10);
        assert!(
            c.hints
                .iter()
                .any(|hint| hint.contains("--acknowledge-appropriateness-warning"))
        );
    }

    #[test]
    fn classify_suitability_questionnaire_required_error() {
        let err = anyhow!(
            "SUITABILITY_QUESTIONNAIRE_REQUIRED: complete the required KNOCKOUT questionnaire outside the CLI before trading"
        );
        let c = classify_error(&err);
        assert_eq!(c.code, "suitability_questionnaire_required");
        assert_eq!(c.exit_code, 10);
    }

    #[test]
    fn classify_unsupported_trade_suitability_type_error() {
        let err = anyhow!(
            "UNSUPPORTED_TRADE_SUITABILITY_TYPE: ELTIF suitability is not supported in sc broker trade; use web or mobile for this product flow."
        );
        let c = classify_error(&err);
        assert_eq!(c.code, "unsupported_trade_suitability_type");
        assert_eq!(c.exit_code, 10);
        assert!(c.hints.iter().any(|hint| hint.contains("web or mobile")));
    }

    #[test]
    fn classify_suitability_id_missing_error() {
        let err = anyhow!(
            "SUITABILITY_ID_MISSING: suitabilityId is missing for proceedable KNOCKOUT trade"
        );
        let c = classify_error(&err);
        assert_eq!(c.code, "suitability_id_missing");
        assert_eq!(c.exit_code, 30);
    }

    #[test]
    fn classify_presentation_mapping_incomplete_error() {
        let err =
            anyhow!("PRESENTATION_MAPPING_INCOMPLETE: missing required path '/result/intent'");
        let c = classify_error(&err);
        assert_eq!(c.code, "presentation_mapping_incomplete");
        assert_eq!(c.exit_code, 10);
    }

    #[test]
    fn machine_envelope_preserves_complete_error_chain() {
        let context = "é".repeat(300);
        let err = anyhow!("deepest cause")
            .context("first line\nsecond line")
            .context(context.clone());
        let classified = classify_error(&err);
        let envelope =
            classified_error_envelope("whoami", &user_error_message(&err), &classified, None);
        let serialized = serde_json::to_string(&envelope).expect("serialize machine envelope");
        let decoded: Value = serde_json::from_str(&serialized).expect("machine json envelope");

        assert_eq!(serialized.lines().count(), 1);
        assert_eq!(
            decoded["error"]["message"],
            format!("{context}: first line\nsecond line: deepest cause")
        );
    }

    #[test]
    fn human_error_message_formats_causes_on_separate_lines() {
        let err = anyhow!("inner failure").context("outer context.");

        assert_eq!(
            human_error_message(&err),
            "outer context.\n\nCaused by:\n  inner failure"
        );
    }

    #[test]
    fn human_error_message_formats_multiple_causes_in_order() {
        let err = anyhow!("module load failed")
            .context("Failed to load PKCS#11 module")
            .context("Failed to load PKCS#11 DPoP key material")
            .context(crate::platform::dpop::session_key_relogin_message());

        assert_eq!(
            human_error_message(&err),
            format!(
                "The DPoP signing key for the current session is missing or changed; run '{EXECUTABLE_NAME} login' again.\n\nCaused by:\n  Failed to load PKCS#11 DPoP key material\n  Failed to load PKCS#11 module\n  module load failed"
            )
        );
    }

    #[test]
    fn human_error_message_does_not_join_sentence_context_with_colon() {
        let err = anyhow!("inner failure").context(
            format!("The DPoP signing key for the current session is missing or changed; run '{EXECUTABLE_NAME} login' again."),
        );

        let message = human_error_message(&err);

        assert!(!message.contains(".:"));
        assert_eq!(
            message,
            format!(
                "The DPoP signing key for the current session is missing or changed; run '{EXECUTABLE_NAME} login' again.\n\nCaused by:\n  inner failure"
            )
        );
    }

    #[test]
    fn user_error_message_remains_single_line_for_embedding() {
        let err = anyhow!("inner failure").context("outer context");

        assert_eq!(user_error_message(&err), "outer context: inner failure");
    }

    #[test]
    fn sanitize_error_message_strips_refresh_relogin_prefix() {
        let text = format!("{REFRESH_RELOGIN_REQUIRED_PREFIX} Token refresh requires a new login.");
        assert_eq!(
            sanitize_error_message(&text),
            "Token refresh requires a new login."
        );
    }

    #[test]
    fn sanitize_error_message_strips_local_read_only_prefix() {
        let text = format!(
            "{LOCAL_READ_ONLY_ERROR_PREFIX} local read-only mode blocks write operation 'BrokerAddToWatchlist'."
        );
        assert_eq!(
            sanitize_error_message(&text),
            "local read-only mode blocks write operation 'BrokerAddToWatchlist'."
        );
    }

    #[test]
    fn sanitize_error_message_strips_trade_control_prefix_and_reason_token() {
        let text = format!(
            "{LOCAL_TRADE_CONTROL_ISIN_DENIED_PREFIX} local trade controls deny ISIN 'US0378331005' via denied_isins"
        );
        assert_eq!(
            sanitize_error_message(&text),
            "local trade controls deny ISIN 'US0378331005' via denied_isins"
        );
    }

    #[test]
    fn user_error_message_strips_refresh_relogin_prefix_from_contextualized_errors() {
        let err = anyhow!(
            "Token refresh after unauthorized response failed: {REFRESH_RELOGIN_REQUIRED_PREFIX} Token refresh requires a new login."
        );
        assert_eq!(
            user_error_message(&err),
            "Token refresh after unauthorized response failed: Token refresh requires a new login."
        );
    }

    #[test]
    fn sanitize_error_message_strips_refresh_relogin_prefix_from_contextualized_errors() {
        let text = format!(
            "Token refresh after unauthorized response failed: {REFRESH_RELOGIN_REQUIRED_PREFIX} Token refresh requires a new login."
        );
        assert_eq!(
            sanitize_error_message(&text),
            "Token refresh after unauthorized response failed: Token refresh requires a new login."
        );
    }

    #[test]
    fn classify_refresh_relogin_required_error_from_error_chain() {
        let err = anyhow!("Token refresh requires a new login.")
            .context(format!("{REFRESH_RELOGIN_REQUIRED_PREFIX} refresh marker"));
        assert_eq!(classify_error(&err).code, "refresh_relogin_required");
    }
}
