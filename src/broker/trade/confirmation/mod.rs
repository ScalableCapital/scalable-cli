use std::fs;
use std::path::PathBuf;

use anyhow::{Context, Result, anyhow};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::state::TradeStateLock;
use crate::config::{config_dir_path, write_private_file_atomic};
use crate::diagnostic::Diagnostic;

pub(crate) const CONFIRMATION_TTL_SECONDS: i64 = 15 * 60;

pub(crate) fn confirmation_id_from_nonce_and_checksum(nonce: &str, checksum: &str) -> String {
    let digest = Sha256::digest(format!("{nonce}:{checksum}").as_bytes());
    let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    format!("scb1_{}", &hex[..26])
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ConfirmationFields {
    pub isin: String,
    pub amount: Option<String>,
    pub currency: String,
    pub venue: String,
    pub shares: String,
    pub entry_total: String,
    pub ongoing_total: String,
    pub exit_total: String,
    pub five_years_total: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct ConfirmationPhase1Input {
    pub portfolio_id: Option<String>,
    pub side: String,
    pub isin: String,
    pub amount: Option<String>,
    pub shares: Option<String>,
    pub venue: Option<String>,
    pub order_type: String,
    pub limit_price: Option<String>,
    pub stop_price: Option<String>,
    #[serde(default)]
    pub trailing_stop: Option<crate::trade::TrailingStop>,
    #[serde(default)]
    pub initial_stop_price: Option<String>,
}

/// Identity and dispatch progress are saved in the same atomic record as scope.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Submission {
    pub idempotency_key: String,
    // Changes on each authorized dispatch, including retries of the same identity.
    #[serde(default)]
    pub generation: u64,
    pub state: SubmissionState,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
// Empty struct variants make Serde reject fields from a different state.
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
pub enum SubmissionState {
    Ready {},
    InFlight {},
    // A response failure was recorded, not proof that no order was created.
    Retryable {},
    Submitted {
        order_id: String,
        is_marketable: Option<bool>,
    },
}

impl Submission {
    pub fn new() -> Self {
        let mut bytes = rand::random::<[u8; 16]>();
        bytes[6] = (bytes[6] & 0x0f) | 0x40;
        bytes[8] = (bytes[8] & 0x3f) | 0x80;
        let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
        Self {
            generation: 0,
            idempotency_key: format!(
                "{}-{}-{}-{}-{}",
                &hex[..8],
                &hex[8..12],
                &hex[12..16],
                &hex[16..20],
                &hex[20..]
            ),
            state: SubmissionState::Ready {},
        }
    }

    pub fn unresolved(&self) -> bool {
        matches!(
            self.state,
            SubmissionState::InFlight {} | SubmissionState::Retryable {}
        )
    }

    fn validate(&self) -> Result<()> {
        let bytes = self.idempotency_key.as_bytes();
        let valid_key = bytes.len() == 36
            && bytes.iter().enumerate().all(|(i, b)| {
                if [8, 13, 18, 23].contains(&i) {
                    *b == b'-'
                } else {
                    b.is_ascii_hexdigit()
                }
            });
        if !valid_key
            || matches!(&self.state, SubmissionState::Submitted { order_id, .. } if order_id.trim().is_empty())
        {
            return Err(reconciliation_required());
        }
        Ok(())
    }

    pub fn ensure_dispatchable(&self) -> Result<()> {
        self.validate()?;
        if !matches!(
            self.state,
            SubmissionState::Ready {} | SubmissionState::Retryable {}
        ) {
            return Err(reconciliation_required());
        }
        Ok(())
    }
}

pub(crate) fn reconciliation_required() -> anyhow::Error {
    reconciliation_diagnostic().into()
}

fn reconciliation_diagnostic() -> Diagnostic {
    Diagnostic::new(
        "trade_reconciliation_required",
        30,
        "Trade submission state requires reconciliation. Check orders and transactions for the original portfolio before any further submission; do not create another preview while the outcome is unclear.",
        vec![format!(
            "Check the original outcome, then run {} broker trade reset to inspect and deliberately clear the local record. Reset does not cancel an order or verify its outcome.",
            crate::platform::EXECUTABLE_NAME
        )],
    )
}

pub(crate) fn confirmation_context(confirmation: &TradeConfirmation) -> String {
    format!(
        "Confirmation {}; environment {}; portfolio {}; side {}; ISIN {}",
        confirmation.confirmation_id,
        confirmation.env,
        confirmation.portfolio_id,
        confirmation.side,
        confirmation.fields.isin,
    )
}

pub(crate) fn reconciliation_required_for(confirmation: &TradeConfirmation) -> anyhow::Error {
    let mut diagnostic = reconciliation_diagnostic();
    let context = confirmation_context(confirmation);
    diagnostic.message = format!("{context}. {}", diagnostic.message);
    diagnostic.hints.insert(0, context);
    diagnostic.into()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TradeConfirmation {
    pub confirmation_id: String,
    pub intent_checksum: String,
    pub nonce: String,
    pub created_at_epoch: i64,
    pub expires_at_epoch: i64,
    pub consumed_at_epoch: Option<i64>,
    pub submission: Submission,
    pub env: String,
    pub account_id: String,
    pub portfolio_id: String,
    pub side: String,
    pub order_type: String,
    pub locale: String,
    pub venue_override: Option<String>,
    pub warning_version: Option<String>,
    pub requires_appropriateness_warning_acknowledgement: bool,
    pub phase1_input: ConfirmationPhase1Input,
    pub fields: ConfirmationFields,
    pub snapshot_payload: Value,
    pub ex_ante_costs: Value,
}

impl TradeConfirmation {
    fn validate(&self) -> Result<()> {
        self.submission.validate()?;
        if self.created_at_epoch.checked_add(CONFIRMATION_TTL_SECONDS)
            != Some(self.expires_at_epoch)
            || (self.consumed_at_epoch.is_some()
                && !matches!(self.submission.state, SubmissionState::Submitted { .. }))
        {
            return Err(reconciliation_required());
        }
        let required = [
            &self.confirmation_id,
            &self.intent_checksum,
            &self.nonce,
            &self.env,
            &self.account_id,
            &self.portfolio_id,
            &self.side,
            &self.order_type,
            &self.locale,
            &self.fields.isin,
        ];
        let scope = [
            ("/env", self.env.as_str()),
            ("/account_id", self.account_id.as_str()),
            ("/portfolio_id", self.portfolio_id.as_str()),
            ("/intent/side", self.side.as_str()),
            ("/intent/isin", self.fields.isin.as_str()),
            ("/intent/order_type", self.order_type.as_str()),
            ("/intent/locale", self.locale.as_str()),
        ];
        if required.iter().any(|value| value.trim().is_empty())
            || confirmation_id_from_nonce_and_checksum(&self.nonce, &self.intent_checksum)
                != self.confirmation_id
            || !matches!(self.env.as_str(), "dev" | "prod")
            || !matches!(self.side.as_str(), "buy" | "sell")
            || scope.iter().any(|(path, value)| {
                self.snapshot_payload.pointer(path).and_then(Value::as_str) != Some(*value)
            })
            || self.phase1_input.side != self.side
            || !self
                .phase1_input
                .isin
                .trim()
                .eq_ignore_ascii_case(&self.fields.isin)
            || self.phase1_input.order_type != self.order_type
            || self
                .phase1_input
                .portfolio_id
                .as_deref()
                .is_some_and(|id| id != self.portfolio_id)
        {
            return Err(reconciliation_required());
        }
        Ok(())
    }

    pub(crate) fn ensure_not_expired(&self, now_epoch: i64) -> Result<()> {
        if now_epoch <= self.expires_at_epoch {
            return Ok(());
        }
        if self.submission.unresolved() {
            return Err(reconciliation_required_for(self));
        }
        Err(anyhow!(
            "CONFIRMATION_EXPIRED: confirmation id '{}' expired at epoch {}",
            self.confirmation_id,
            self.expires_at_epoch
        ))
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct ConfirmationStore {
    pending: Option<TradeConfirmation>,
}

pub fn upsert_confirmation(
    _state: &TradeStateLock,
    mut confirmation: TradeConfirmation,
    _now_epoch: i64,
) -> Result<()> {
    ensure_replaceable(&load_store()?)?;
    confirmation.confirmation_id =
        required_non_empty(&confirmation.confirmation_id, "confirmation_id")?;
    confirmation.intent_checksum =
        required_non_empty(&confirmation.intent_checksum, "intent_checksum")?;
    confirmation.nonce = required_non_empty(&confirmation.nonce, "nonce")?;
    confirmation.env = required_non_empty(&confirmation.env, "env")?;
    confirmation.account_id = required_non_empty(&confirmation.account_id, "account_id")?;
    confirmation.portfolio_id = required_non_empty(&confirmation.portfolio_id, "portfolio_id")?;
    confirmation.side = required_non_empty(&confirmation.side, "side")?;
    confirmation.order_type = required_non_empty(&confirmation.order_type, "order_type")?;
    confirmation.locale = required_non_empty(&confirmation.locale, "locale")?;
    confirmation.validate()?;

    let store = ConfirmationStore {
        pending: Some(confirmation),
    };
    save_store(&store)
}

fn ensure_replaceable(store: &ConfirmationStore) -> Result<()> {
    if let Some(confirmation) = &store.pending
        && confirmation.submission.unresolved()
    {
        return Err(reconciliation_required_for(confirmation));
    }
    Ok(())
}

pub(crate) fn ensure_preview_allowed(_state: &TradeStateLock) -> Result<()> {
    ensure_replaceable(&load_store()?)
}

pub fn record_submission_state(
    _state: &TradeStateLock,
    confirmation_id: &str,
    next: SubmissionState,
) -> Result<()> {
    let mut store = load_store()?;
    let confirmation = store
        .pending
        .as_mut()
        .filter(|c| c.confirmation_id == confirmation_id)
        .ok_or_else(reconciliation_required)?;
    let submission = &mut confirmation.submission;
    match (&submission.state, &next) {
        (
            SubmissionState::Ready {} | SubmissionState::Retryable {},
            SubmissionState::InFlight {},
        ) => submission.ensure_dispatchable()?,
        (SubmissionState::InFlight {}, SubmissionState::Retryable {}) => {}
        (SubmissionState::InFlight {}, SubmissionState::Submitted { order_id, .. })
            if !order_id.trim().is_empty() => {}
        _ => return Err(reconciliation_required()),
    }
    if matches!(next, SubmissionState::InFlight {}) {
        submission.generation = submission
            .generation
            .checked_add(1)
            .ok_or_else(reconciliation_required)?;
    }
    submission.state = next;
    save_store(&store)
}

pub fn load_confirmation(confirmation_id: &str) -> Result<Option<TradeConfirmation>> {
    let id = confirmation_id.trim();
    let store = load_store()?;
    Ok(match store.pending {
        Some(confirmation) if confirmation.confirmation_id == id => Some(confirmation),
        Some(confirmation) if confirmation.submission.unresolved() => {
            return Err(reconciliation_required_for(&confirmation));
        }
        _ => None,
    })
}

pub fn mark_confirmation_consumed(
    _state: &TradeStateLock,
    confirmation_id: &str,
    now_epoch: i64,
) -> Result<()> {
    let id = confirmation_id.trim();
    if id.is_empty() {
        return Err(anyhow!("Confirmation id must not be empty"));
    }

    let mut store = load_store()?;
    let Some(confirmation) = store.pending.as_mut() else {
        return Err(anyhow!("Confirmation id '{}' not found", id));
    };
    if confirmation.confirmation_id != id {
        return Err(anyhow!("Confirmation id '{}' not found", id));
    }
    if !matches!(
        confirmation.submission.state,
        SubmissionState::Submitted { .. }
    ) {
        return Err(reconciliation_required_for(confirmation));
    }
    confirmation.consumed_at_epoch = Some(now_epoch);
    save_store(&store)
}

pub fn delete_confirmation_store(_state: &TradeStateLock) -> Result<()> {
    ensure_replaceable(&load_store()?)?;
    let path = confirmation_file_path()?;
    match fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err).with_context(|| {
            format!(
                "Failed to delete trade confirmation store {}",
                path.display()
            )
        }),
    }
}

/// Retire the current record while the caller holds the trade-state lock.
/// Explicit reset checks its reference first; known rejection already owns dispatch.
pub(crate) fn retire_confirmation_store(_state: &TradeStateLock) -> Result<()> {
    let path = confirmation_file_path()?;
    let parent = path.parent().context("Trade state path has no parent")?;
    #[cfg(test)]
    retirement_checkpoint("before_remove")?;
    match fs::remove_file(&path) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error).context("The local trade record could not be removed"),
    }
    let persist_removal = || -> Result<()> {
        #[cfg(test)]
        retirement_checkpoint("parent_sync")?;
        crate::config::sync_parent_dir(parent)
    };
    persist_removal().map_err(|error| error.context(Diagnostic::new(
            "trade_reset_persistence_uncertain", 30,
            "The local trade record was removed, but its removal could not be confirmed durable. Inspect the local record again before continuing.",
            vec!["Reset does not cancel an order or establish its outcome.".into()],
        )))
}

#[cfg(test)]
thread_local! {
    pub(crate) static FAIL_RETIRE: std::cell::Cell<Option<&'static str>> = const { std::cell::Cell::new(None) };
}

#[cfg(test)]
fn retirement_checkpoint(stage: &'static str) -> Result<()> {
    FAIL_RETIRE.with(|fault| {
        if fault.get() == Some(stage) {
            fault.set(None);
            anyhow::bail!("Injected retirement failure: {stage}");
        }
        Ok(())
    })
}

/// Inspect exact bytes even when the saved scope cannot be trusted.
pub(crate) fn inspect_confirmation_store(_state: &TradeStateLock) -> Result<Option<Value>> {
    let path = confirmation_file_path()?;
    match fs::symlink_metadata(&path) {
        Ok(metadata) if metadata.file_type().is_file() => {}
        Ok(_) => {
            anyhow::bail!("The local trade record is not a regular file and cannot be inspected")
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).context("The local trade record could not be inspected"),
    }
    let raw = match fs::read(&path) {
        Ok(raw) => raw,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).context("The local trade record could not be read"),
    };
    let digest = Sha256::digest(&raw);
    let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    let reference = format!("scr1_{hex}");
    let valid = serde_json::from_slice::<ConfirmationStore>(&raw)
        .ok()
        .and_then(|store| store.pending)
        .filter(|confirmation| confirmation.validate().is_ok());
    let scope = valid.as_ref().map(|confirmation| {
        serde_json::json!({
            "confirmation_id": confirmation.confirmation_id,
            "environment": confirmation.env,
            "account_id": confirmation.account_id,
            "portfolio_id": confirmation.portfolio_id,
            "side": confirmation.side,
            "isin": confirmation.fields.isin,
            "submission": confirmation.submission.state,
        })
    });
    Ok(Some(serde_json::json!({
        "attempt": reference,
        "state": if valid.is_some() { "saved" } else { "damaged" },
        "scope": scope,
    })))
}

fn required_non_empty(input: &str, field: &str) -> Result<String> {
    let value = input.trim();
    if value.is_empty() {
        return Err(anyhow!(
            "Trade confirmation '{}' must be a non-empty string",
            field
        ));
    }
    Ok(value.to_string())
}

fn load_store() -> Result<ConfirmationStore> {
    let path = confirmation_file_path()?;
    let reconciliation_error = |detail: Option<String>| {
        let mut diagnostic = reconciliation_diagnostic();
        let context = format!("Trade confirmation store: {}", path.display());
        diagnostic.message = format!("{} {context}.", diagnostic.message);
        diagnostic.hints.insert(0, context);
        if let Some(detail) = detail {
            diagnostic
                .hints
                .push(format!("Local state error: {detail}"));
        }
        diagnostic
    };
    let raw = match fs::read_to_string(&path) {
        Ok(raw) => raw,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Ok(ConfirmationStore::default());
        }
        Err(err) => {
            let diagnostic = reconciliation_error(Some(err.to_string()));
            return Err(anyhow::Error::new(err).context(diagnostic));
        }
    };
    let store = serde_json::from_str::<ConfirmationStore>(&raw).map_err(|err| {
        let diagnostic = reconciliation_error(Some(err.to_string()));
        anyhow::Error::new(err).context(diagnostic)
    })?;
    let Some(confirmation) = &store.pending else {
        return Err(reconciliation_error(None).into());
    };
    confirmation
        .validate()
        .map_err(|error| error.context(reconciliation_error(None)))?;
    Ok(store)
}

#[cfg(test)]
thread_local! {
    pub(crate) static FAIL_WRITE: std::cell::Cell<Option<&'static str>> = const { std::cell::Cell::new(None) };
}

fn save_store(store: &ConfirmationStore) -> Result<()> {
    let path = confirmation_file_path()?;
    let serialized = serde_json::to_string_pretty(store)?;
    #[cfg(test)]
    if let Some(confirmation) = &store.pending {
        let stage = if confirmation.consumed_at_epoch.is_some() {
            "consumed"
        } else {
            match &confirmation.submission.state {
                SubmissionState::InFlight {} => "in_flight",
                SubmissionState::Retryable {} => "retryable",
                SubmissionState::Submitted { .. } => "submitted",
                SubmissionState::Ready {} => "ready",
            }
        };
        FAIL_WRITE.with(|fault| {
            if let Some(spec) = fault.get() {
                let (transition, point) = spec.split_once(':').unwrap_or((spec, "before"));
                if transition == stage {
                    let point = match point {
                        "before" => crate::config::AtomicWriteStage::BeforeReplace,
                        "permissions" => crate::config::AtomicWriteStage::Permissions,
                        "parent_sync" => crate::config::AtomicWriteStage::ParentSync,
                        _ => panic!("unknown atomic write fault: {point}"),
                    };
                    crate::config::FAIL_ATOMIC_WRITE.with(|slot| slot.set(Some(point)));
                    fault.set(None);
                }
            }
        });
    }

    let result = write_private_file_atomic(&path, serialized.as_bytes());
    #[cfg(test)]
    crate::config::FAIL_ATOMIC_WRITE.with(|fault| fault.set(None));
    result.with_context(|| {
        format!(
            "Failed to write trade confirmation store {}",
            path.display()
        )
    })?;
    Ok(())
}

fn confirmation_file_path() -> Result<PathBuf> {
    Ok(config_dir_path()?.join("trade_confirmation_v2.json"))
}

#[cfg(test)]
mod tests;
