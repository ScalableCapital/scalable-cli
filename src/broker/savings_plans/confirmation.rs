use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fs::{self, File, OpenOptions};
use std::path::{Path, PathBuf};

use crate::config::{config_dir_path, set_private_file_permissions, write_private_file_atomic};
use crate::payload_fingerprint::checksum_for_payload;
use crate::platform::EXECUTABLE_NAME;

const CONFIRMATION_FILE_NAME: &str = "savings_plan_confirmation.json";
const STORE_LOCK_FILE_NAME: &str = "savings_plan_confirmation.lock";
const ACTIVE_SUBMISSION_LOCK_FILE_NAME: &str = "savings_plan_active_submission.lock";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct SavingsPlanConfirmation {
    pub(crate) confirmation_id: String,
    pub(crate) snapshot_checksum: String,
    pub(crate) created_at_epoch: i64,
    pub(crate) expires_at_epoch: i64,
    pub(crate) env: String,
    pub(crate) account_id: String,
    pub(crate) portfolio_id: String,
    pub(crate) isin: String,
    pub(crate) snapshot: Value,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct UnknownSavingsPlanSubmission {
    pub(crate) env: String,
    pub(crate) account_id: String,
    pub(crate) portfolio_id: String,
    pub(crate) isin: String,
    pub(crate) timestamp_epoch: i64,
    pub(crate) state: String,
}

pub(crate) struct SavingsPlanSubmissionInspection {
    pub(crate) marker: UnknownSavingsPlanSubmission,
    pub(crate) cleared_unknown_submission_gate: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct SubmissionStarted {
    confirmation_id: String,
    env: String,
    account_id: String,
    portfolio_id: String,
    isin: String,
    started_at_epoch: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ConsumedConfirmation {
    confirmation_id: String,
    consumed_at_epoch: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "state", content = "value", rename_all = "snake_case")]
enum ConfirmationState {
    Pending(SavingsPlanConfirmation),
    SubmissionStarted(SubmissionStarted),
    Unknown(UnknownSavingsPlanSubmission),
    Consumed(ConsumedConfirmation),
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct ConfirmationStore {
    #[serde(default)]
    generation: Option<String>,
    state: Option<ConfirmationState>,
}

pub(crate) struct StartedSavingsPlanSubmission {
    pub(crate) confirmation: SavingsPlanConfirmation,
    _guard: SubmissionGuard,
    _active_guard: ActiveSubmissionGuard,
}

pub(crate) fn store_pending(confirmation: SavingsPlanConfirmation) -> Result<()> {
    validate_confirmation(&confirmation)?;
    let _lock = StoreLock::acquire()?;
    let store = load_store()?;
    match store.state {
        Some(ConfirmationState::Unknown(_)) | Some(ConfirmationState::SubmissionStarted(_)) => {
            bail!(
                "SAVINGS_PLAN_SUBMISSION_UNKNOWN: inspect `{EXECUTABLE_NAME} broker savings-plans` for the matching account and portfolio before creating a new preview"
            );
        }
        Some(ConfirmationState::Pending(_)) | Some(ConfirmationState::Consumed(_)) | None => {}
    }
    save_store(&ConfirmationStore {
        generation: None,
        state: Some(ConfirmationState::Pending(confirmation)),
    })
}

pub(crate) fn assert_preview_allowed() -> Result<()> {
    let _lock = StoreLock::acquire()?;
    let store = load_store()?;
    match store.state {
        Some(ConfirmationState::Unknown(_)) | Some(ConfirmationState::SubmissionStarted(_)) => {
            bail!(
                "SAVINGS_PLAN_SUBMISSION_UNKNOWN: inspect `{EXECUTABLE_NAME} broker savings-plans` for the matching account and portfolio before creating a new preview"
            );
        }
        Some(ConfirmationState::Pending(_)) | Some(ConfirmationState::Consumed(_)) | None => Ok(()),
    }
}

pub(crate) fn load_pending(
    confirmation_id: &str,
    now_epoch: i64,
) -> Result<SavingsPlanConfirmation> {
    let confirmation_id = normalized_confirmation_id(confirmation_id)?;
    let _lock = StoreLock::acquire()?;
    let store = load_store()?;
    match store.state {
        Some(ConfirmationState::Pending(confirmation)) => {
            if confirmation.confirmation_id != confirmation_id {
                bail!(
                    "SAVINGS_PLAN_CONFIRMATION_NOT_FOUND: no phase 1 snapshot found for id '{confirmation_id}'"
                );
            }
            if now_epoch > confirmation.expires_at_epoch {
                bail!(
                    "SAVINGS_PLAN_CONFIRMATION_EXPIRED: confirmation id '{confirmation_id}' expired at epoch {}",
                    confirmation.expires_at_epoch
                );
            }
            Ok(confirmation)
        }
        Some(ConfirmationState::Consumed(consumed))
            if consumed.confirmation_id == confirmation_id =>
        {
            bail!(
                "SAVINGS_PLAN_CONFIRMATION_ALREADY_USED: confirmation id '{confirmation_id}' was already used"
            );
        }
        Some(ConfirmationState::SubmissionStarted(started))
            if started.confirmation_id == confirmation_id =>
        {
            bail!(
                "SAVINGS_PLAN_SUBMISSION_UNKNOWN: submission for confirmation id '{confirmation_id}' has already started; inspect `{EXECUTABLE_NAME} broker savings-plans` before any new preview"
            );
        }
        Some(ConfirmationState::Unknown(_)) => bail!(
            "SAVINGS_PLAN_SUBMISSION_UNKNOWN: inspect `{EXECUTABLE_NAME} broker savings-plans` for the matching account and portfolio before creating a new preview"
        ),
        Some(ConfirmationState::Consumed(_))
        | Some(ConfirmationState::SubmissionStarted(_))
        | None => {
            bail!(
                "SAVINGS_PLAN_CONFIRMATION_NOT_FOUND: no phase 1 snapshot found for id '{confirmation_id}'"
            );
        }
    }
}

pub(crate) fn start_submission(
    confirmation_id: &str,
    expected_checksum: &str,
    now_epoch: i64,
) -> Result<StartedSavingsPlanSubmission> {
    let confirmation_id = normalized_confirmation_id(confirmation_id)?;
    let Some(guard) = SubmissionGuard::try_acquire(&confirmation_id)? else {
        mark_started_as_unknown(&confirmation_id, now_epoch)?;
        bail!(
            "SAVINGS_PLAN_SUBMISSION_UNKNOWN: another process may be submitting confirmation id '{confirmation_id}'; inspect `{EXECUTABLE_NAME} broker savings-plans`"
        );
    };
    let Some(active_guard) = ActiveSubmissionGuard::try_acquire()? else {
        mark_started_as_unknown(&confirmation_id, now_epoch)?;
        bail!(
            "SAVINGS_PLAN_SUBMISSION_UNKNOWN: another savings-plan submission may still be active; inspect `{EXECUTABLE_NAME} broker savings-plans`"
        );
    };

    let confirmation = {
        let _lock = StoreLock::acquire()?;
        let store = load_store()?;
        let Some(ConfirmationState::Pending(confirmation)) = store.state else {
            return start_state_error(&confirmation_id);
        };
        if confirmation.confirmation_id != confirmation_id {
            return start_state_error(&confirmation_id);
        }
        if confirmation.snapshot_checksum != expected_checksum {
            bail!(
                "SAVINGS_PLAN_CONFIRMATION_FIELDS_MISMATCH: confirmation id '{confirmation_id}' changed before submission"
            );
        }
        if now_epoch > confirmation.expires_at_epoch {
            bail!(
                "SAVINGS_PLAN_CONFIRMATION_EXPIRED: confirmation id '{confirmation_id}' expired at epoch {}",
                confirmation.expires_at_epoch
            );
        }
        let started = SubmissionStarted {
            confirmation_id: confirmation.confirmation_id.clone(),
            env: confirmation.env.clone(),
            account_id: confirmation.account_id.clone(),
            portfolio_id: confirmation.portfolio_id.clone(),
            isin: confirmation.isin.clone(),
            started_at_epoch: now_epoch,
        };
        save_store(&ConfirmationStore {
            generation: None,
            state: Some(ConfirmationState::SubmissionStarted(started)),
        })?;
        confirmation
    };

    Ok(StartedSavingsPlanSubmission {
        confirmation,
        _guard: guard,
        _active_guard: active_guard,
    })
}

pub(crate) fn finalize_consumed(
    started: &StartedSavingsPlanSubmission,
    now_epoch: i64,
) -> Result<()> {
    let confirmation_id = started.confirmation.confirmation_id.clone();
    let _lock = StoreLock::acquire()?;
    let store = load_store()?;
    ensure_submission_started(&store, &confirmation_id)?;
    save_store(&ConfirmationStore {
        generation: None,
        state: Some(ConfirmationState::Consumed(ConsumedConfirmation {
            confirmation_id,
            consumed_at_epoch: now_epoch,
        })),
    })
}

pub(crate) fn finalize_unknown(
    started: &StartedSavingsPlanSubmission,
    now_epoch: i64,
) -> Result<()> {
    let confirmation_id = started.confirmation.confirmation_id.clone();
    let marker = unknown_marker_from_confirmation(&started.confirmation, now_epoch);
    let _lock = StoreLock::acquire()?;
    let store = load_store()?;
    match store.state {
        Some(ConfirmationState::SubmissionStarted(current))
            if current.confirmation_id == confirmation_id =>
        {
            save_store(&ConfirmationStore {
                generation: None,
                state: Some(ConfirmationState::Unknown(marker)),
            })
        }
        Some(ConfirmationState::Unknown(_)) => Ok(()),
        _ => bail!(
            "SAVINGS_PLAN_SUBMISSION_UNKNOWN: unable to prove final state for confirmation id '{confirmation_id}'"
        ),
    }
}

pub(crate) fn clear_on_logout() -> Result<()> {
    let _lock = StoreLock::acquire()?;
    let store = load_store()?;
    match store.state {
        Some(ConfirmationState::Unknown(_)) | Some(ConfirmationState::SubmissionStarted(_)) => {
            Ok(())
        }
        Some(ConfirmationState::Pending(_)) | Some(ConfirmationState::Consumed(_)) | None => {
            delete_store_file()
        }
    }
}

/// A list may reconcile only the inactive record observed before its request.
/// No file locks are retained while the backend request is in flight.
pub(crate) struct SavingsPlanInspectionCandidate {
    generation: String,
    state: InspectionState,
    eligible: bool,
}

#[derive(PartialEq, Eq)]
enum InspectionState {
    Unknown(UnknownSavingsPlanSubmission),
    SubmissionStarted(SubmissionStarted),
}

impl InspectionState {
    fn from_store(store: &ConfirmationStore) -> Option<Self> {
        match &store.state {
            Some(ConfirmationState::Unknown(marker)) => Some(Self::Unknown(marker.clone())),
            Some(ConfirmationState::SubmissionStarted(started)) => {
                Some(Self::SubmissionStarted(started.clone()))
            }
            _ => None,
        }
    }

    fn marker(&self) -> UnknownSavingsPlanSubmission {
        match self {
            Self::Unknown(marker) => marker.clone(),
            Self::SubmissionStarted(started) => unknown_marker_from_started(started),
        }
    }

    fn try_guards(&self) -> Result<Option<(Option<SubmissionGuard>, ActiveSubmissionGuard)>> {
        // Match submission lock ordering: confirmation, active submission, store.
        let submission = if let Self::SubmissionStarted(started) = self {
            let Some(guard) = SubmissionGuard::try_acquire(&started.confirmation_id)? else {
                return Ok(None);
            };
            Some(guard)
        } else {
            None
        };
        Ok(ActiveSubmissionGuard::try_acquire()?.map(|active| (submission, active)))
    }
}

impl SavingsPlanInspectionCandidate {
    fn matches_store(&self, store: &ConfirmationStore) -> bool {
        store.generation.as_deref() == Some(self.generation.as_str())
            && InspectionState::from_store(store).as_ref() == Some(&self.state)
    }

    /// Call only after the list request and projection both succeed.
    pub(crate) fn complete(self) -> Result<SavingsPlanSubmissionInspection> {
        let mut inspection = SavingsPlanSubmissionInspection {
            marker: self.state.marker(),
            cleared_unknown_submission_gate: false,
        };
        if !self.eligible {
            return Ok(inspection);
        }
        let Some(_guards) = self.state.try_guards()? else {
            return Ok(inspection);
        };
        let _lock = StoreLock::acquire()?;
        if self.matches_store(&load_store()?) {
            save_store(&ConfirmationStore::default())?;
            inspection.cleared_unknown_submission_gate = true;
        }
        // Metadata describes the pre-request observation, never a replacement record.
        Ok(inspection)
    }
}

pub(crate) fn begin_matching_inspection(
    env: &str,
    account_id: &str,
    portfolio_id: &str,
) -> Result<Option<SavingsPlanInspectionCandidate>> {
    let mut candidate = {
        let _lock = StoreLock::acquire()?;
        let mut store = load_store()?;
        let Some(state) = InspectionState::from_store(&store) else {
            return Ok(None);
        };
        if !matches_marker(&state.marker(), env, account_id, portfolio_id) {
            return Ok(None);
        }
        // Older records have no generation. Assign one once under the store lock
        // so parallel readers cannot confuse a replacement with this record.
        if store.generation.is_none() {
            store.generation = Some(new_generation());
            persist_store(&store)?;
        }
        SavingsPlanInspectionCandidate {
            generation: store.generation.expect("generation assigned above"),
            state,
            eligible: false,
        }
    };
    if let Some(_guards) = candidate.state.try_guards()? {
        let _lock = StoreLock::acquire()?;
        candidate.eligible = candidate.matches_store(&load_store()?);
    }
    Ok(Some(candidate))
}

fn start_state_error(confirmation_id: &str) -> Result<StartedSavingsPlanSubmission> {
    bail!(
        "SAVINGS_PLAN_CONFIRMATION_NOT_FOUND: no phase 1 snapshot found for id '{confirmation_id}'"
    )
}

fn mark_started_as_unknown(confirmation_id: &str, now_epoch: i64) -> Result<()> {
    let _lock = StoreLock::acquire()?;
    let store = load_store()?;
    let Some(ConfirmationState::SubmissionStarted(started)) = store.state else {
        return Ok(());
    };
    if started.confirmation_id != confirmation_id {
        return Ok(());
    }
    save_store(&ConfirmationStore {
        generation: None,
        state: Some(ConfirmationState::Unknown(UnknownSavingsPlanSubmission {
            env: started.env,
            account_id: started.account_id,
            portfolio_id: started.portfolio_id,
            isin: started.isin,
            timestamp_epoch: now_epoch,
            state: "unknown".to_string(),
        })),
    })
}

fn ensure_submission_started(store: &ConfirmationStore, confirmation_id: &str) -> Result<()> {
    match &store.state {
        Some(ConfirmationState::SubmissionStarted(current))
            if current.confirmation_id == confirmation_id =>
        {
            Ok(())
        }
        _ => bail!(
            "SAVINGS_PLAN_SUBMISSION_UNKNOWN: unable to prove final state for confirmation id '{confirmation_id}'"
        ),
    }
}

fn unknown_marker_from_confirmation(
    confirmation: &SavingsPlanConfirmation,
    now_epoch: i64,
) -> UnknownSavingsPlanSubmission {
    UnknownSavingsPlanSubmission {
        env: confirmation.env.clone(),
        account_id: confirmation.account_id.clone(),
        portfolio_id: confirmation.portfolio_id.clone(),
        isin: confirmation.isin.clone(),
        timestamp_epoch: now_epoch,
        state: "unknown".to_string(),
    }
}

fn unknown_marker_from_started(started: &SubmissionStarted) -> UnknownSavingsPlanSubmission {
    UnknownSavingsPlanSubmission {
        env: started.env.clone(),
        account_id: started.account_id.clone(),
        portfolio_id: started.portfolio_id.clone(),
        isin: started.isin.clone(),
        timestamp_epoch: started.started_at_epoch,
        state: "submission_started".to_string(),
    }
}

fn matches_marker(
    marker: &UnknownSavingsPlanSubmission,
    env: &str,
    account_id: &str,
    portfolio_id: &str,
) -> bool {
    marker.env == env && marker.account_id == account_id && marker.portfolio_id == portfolio_id
}

fn validate_confirmation(confirmation: &SavingsPlanConfirmation) -> Result<()> {
    normalized_confirmation_id(&confirmation.confirmation_id)?;
    for (name, value) in [
        ("snapshot_checksum", confirmation.snapshot_checksum.as_str()),
        ("env", confirmation.env.as_str()),
        ("account_id", confirmation.account_id.as_str()),
        ("portfolio_id", confirmation.portfolio_id.as_str()),
        ("isin", confirmation.isin.as_str()),
    ] {
        if value.trim().is_empty() {
            bail!("SAVINGS_PLAN_CONFIRMATION_CORRUPT: field '{name}' must not be blank");
        }
    }
    if confirmation.expires_at_epoch < confirmation.created_at_epoch {
        bail!("SAVINGS_PLAN_CONFIRMATION_CORRUPT: expiry precedes creation time");
    }
    if checksum_for_payload(&confirmation.snapshot) != confirmation.snapshot_checksum {
        bail!(
            "SAVINGS_PLAN_CONFIRMATION_CORRUPT: snapshot checksum does not match stored snapshot"
        );
    }
    Ok(())
}

fn normalized_confirmation_id(raw: &str) -> Result<String> {
    let id = raw.trim();
    if !id.starts_with("scsp1_")
        || id.len() <= "scsp1_".len()
        || !id
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-')
    {
        bail!("SAVINGS_PLAN_CONFIRMATION_NOT_FOUND: confirmation id is invalid");
    }
    Ok(id.to_string())
}

fn load_store() -> Result<ConfirmationStore> {
    let path = confirmation_file_path()?;
    if !path.exists() {
        return Ok(ConfirmationStore::default());
    }
    let raw = fs::read_to_string(&path).with_context(|| {
        format!(
            "SAVINGS_PLAN_CONFIRMATION_CORRUPT: failed reading {}",
            path.display()
        )
    })?;
    let store: ConfirmationStore = serde_json::from_str(&raw).with_context(|| {
        format!(
            "SAVINGS_PLAN_CONFIRMATION_CORRUPT: invalid JSON at {}",
            path.display()
        )
    })?;
    if let Some(ConfirmationState::Pending(confirmation)) = &store.state {
        validate_confirmation(confirmation)?;
    }
    Ok(store)
}

fn new_generation() -> String {
    format!("{:032x}", rand::random::<u128>())
}

fn save_store(store: &ConfirmationStore) -> Result<()> {
    persist_store(&ConfirmationStore {
        generation: Some(new_generation()),
        state: store.state.clone(),
    })
}

fn persist_store(store: &ConfirmationStore) -> Result<()> {
    let path = confirmation_file_path()?;
    let serialized = serde_json::to_string_pretty(store)?;
    write_private_file_atomic(&path, serialized.as_bytes()).with_context(|| {
        format!(
            "SAVINGS_PLAN_CONFIRMATION_CORRUPT: failed writing {}",
            path.display()
        )
    })
}

fn delete_store_file() -> Result<()> {
    let path = confirmation_file_path()?;
    match fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).with_context(|| {
            format!(
                "SAVINGS_PLAN_CONFIRMATION_CORRUPT: failed deleting {}",
                path.display()
            )
        }),
    }
}

fn confirmation_file_path() -> Result<PathBuf> {
    Ok(config_dir_path()?.join(CONFIRMATION_FILE_NAME))
}

struct StoreLock {
    _file: File,
}

impl StoreLock {
    fn acquire() -> Result<Self> {
        let file = open_lock_file(&config_dir_path()?.join(STORE_LOCK_FILE_NAME))?;
        lock_file(&file, false)?
            .then_some(Self { _file: file })
            .ok_or_else(|| {
                anyhow!(
                    "SAVINGS_PLAN_SUBMISSION_UNKNOWN: unable to acquire confirmation-state lock"
                )
            })
    }
}

struct SubmissionGuard {
    _file: File,
}

impl SubmissionGuard {
    fn try_acquire(confirmation_id: &str) -> Result<Option<Self>> {
        let path =
            config_dir_path()?.join(format!("savings_plan_submission_{confirmation_id}.lock"));
        let file = open_lock_file(&path)?;
        Ok(lock_file(&file, true)?.then_some(Self { _file: file }))
    }
}

struct ActiveSubmissionGuard {
    _file: File,
}

impl ActiveSubmissionGuard {
    fn try_acquire() -> Result<Option<Self>> {
        let path = config_dir_path()?.join(ACTIVE_SUBMISSION_LOCK_FILE_NAME);
        let file = open_lock_file(&path)?;
        Ok(lock_file(&file, true)?.then_some(Self { _file: file }))
    }
}

fn open_lock_file(path: &Path) -> Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
        .with_context(|| format!("Failed opening confirmation lock {}", path.display()))?;
    set_private_file_permissions(path)?;
    Ok(file)
}

#[cfg(unix)]
fn lock_file(file: &File, nonblocking: bool) -> Result<bool> {
    use std::os::fd::AsRawFd;

    let flags = libc::LOCK_EX | if nonblocking { libc::LOCK_NB } else { 0 };
    // SAFETY: `file` remains open for the lifetime of the advisory lock and its
    // descriptor is obtained from the standard library's `AsRawFd` contract.
    let result = unsafe { libc::flock(file.as_raw_fd(), flags) };
    if result == 0 {
        return Ok(true);
    }
    let error = std::io::Error::last_os_error();
    if nonblocking && error.kind() == std::io::ErrorKind::WouldBlock {
        return Ok(false);
    }
    Err(error).context("flock LOCK_EX failed")
}

#[cfg(windows)]
fn lock_file(file: &File, nonblocking: bool) -> Result<bool> {
    if nonblocking {
        match file.try_lock() {
            Ok(()) => Ok(true),
            Err(fs::TryLockError::WouldBlock) => Ok(false),
            Err(fs::TryLockError::Error(err)) => {
                Err(err).context("Windows exclusive confirmation lock failed")
            }
        }
    } else {
        file.lock()
            .context("Windows exclusive confirmation lock failed")?;
        Ok(true)
    }
}

#[cfg(not(any(unix, windows)))]
fn lock_file(_file: &File, _nonblocking: bool) -> Result<bool> {
    bail!("SAVINGS_PLAN_SUBMISSION_UNKNOWN: advisory file locks are unavailable on this platform")
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    struct EnvGuard {
        previous: Option<String>,
        _lock: std::sync::MutexGuard<'static, ()>,
    }

    impl EnvGuard {
        fn set(path: &Path) -> Self {
            let lock = crate::lock_test_env();
            let previous = std::env::var("SC_CONFIG_DIR").ok();
            unsafe { std::env::set_var("SC_CONFIG_DIR", path) };
            Self {
                previous,
                _lock: lock,
            }
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            match &self.previous {
                Some(value) => unsafe { std::env::set_var("SC_CONFIG_DIR", value) },
                None => unsafe { std::env::remove_var("SC_CONFIG_DIR") },
            }
        }
    }

    fn setup() -> (TempDir, EnvGuard) {
        let temp = tempfile::tempdir().expect("temp config dir");
        let guard = EnvGuard::set(temp.path());
        (temp, guard)
    }

    #[test]
    fn config_dir_guard_holds_environment_lock_until_restoration() {
        let (temp, guard) = setup();
        let previous = guard.previous.clone();
        assert!(matches!(
            crate::test_env_mutex().try_lock(),
            Err(std::sync::TryLockError::WouldBlock)
        ));
        assert_eq!(
            std::env::var_os("SC_CONFIG_DIR").as_deref(),
            Some(temp.path().as_os_str())
        );

        drop(guard);
        let _lock = crate::lock_test_env();
        assert_eq!(std::env::var("SC_CONFIG_DIR").ok(), previous);
    }

    fn inspect_and_clear_matching(
        env: &str,
        account_id: &str,
        portfolio_id: &str,
    ) -> Result<Option<SavingsPlanSubmissionInspection>> {
        begin_matching_inspection(env, account_id, portfolio_id)?
            .map(SavingsPlanInspectionCandidate::complete)
            .transpose()
    }

    fn sample_confirmation(id: &str) -> SavingsPlanConfirmation {
        let snapshot = serde_json::json!({"costs": {"entry": null}});
        SavingsPlanConfirmation {
            confirmation_id: id.to_string(),
            snapshot_checksum: checksum_for_payload(&snapshot),
            created_at_epoch: 100,
            expires_at_epoch: 1_000,
            env: "dev".to_string(),
            account_id: "account-1".to_string(),
            portfolio_id: "portfolio-1".to_string(),
            isin: "US0378331005".to_string(),
            snapshot,
        }
    }

    #[test]
    fn pending_confirmation_round_trips_and_replaces_prior_pending_state() {
        let (_temp, _guard) = setup();
        store_pending(sample_confirmation("scsp1_first")).expect("save first");
        store_pending(sample_confirmation("scsp1_second")).expect("replace pending");

        assert!(load_pending("scsp1_first", 101).is_err());
        let loaded = load_pending("scsp1_second", 101).expect("load second");
        assert_eq!(loaded.isin, "US0378331005");
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn confirmation_locks_exclude_other_processes_and_release_on_drop() {
        let (temp, _guard) = setup();
        let path = temp.path().join("test.lock");
        let held = open_lock_file(&path).expect("open lock");
        assert!(lock_file(&held, false).expect("blocking lock"));
        let probe = |expected: &str| {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--ignored",
                    "--exact",
                    "broker::savings_plans::confirmation::tests::probe_confirmation_lock_in_child",
                ])
                .env("SC_TEST_LOCK_PATH", &path)
                .env("SC_TEST_LOCK_EXPECTED", expected)
                .output()
                .expect("run lock probe");
            assert!(
                output.status.success(),
                "lock probe failed: {}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        };
        probe("locked");
        drop(held);
        probe("available");
    }

    #[cfg(any(unix, windows))]
    #[test]
    #[ignore = "runs only in the isolated file-lock child process"]
    fn probe_confirmation_lock_in_child() {
        let path = std::env::var_os("SC_TEST_LOCK_PATH").expect("lock path");
        let expected = std::env::var("SC_TEST_LOCK_EXPECTED").expect("expected lock state");
        let file = open_lock_file(Path::new(&path)).expect("open lock");
        assert_eq!(
            lock_file(&file, true).expect("nonblocking lock"),
            expected == "available"
        );
    }

    #[test]
    fn submission_started_blocks_preview_until_matching_list_inspection_after_guard_releases() {
        let (_temp, _guard) = setup();
        let confirmation = sample_confirmation("scsp1_started");
        let checksum = confirmation.snapshot_checksum.clone();
        store_pending(confirmation).expect("save pending");
        let started = start_submission("scsp1_started", checksum.as_str(), 200).expect("start");

        let live_marker = inspect_and_clear_matching("dev", "account-1", "portfolio-1")
            .expect("inspect while live")
            .expect("marker");
        assert_eq!(live_marker.marker.state, "submission_started");
        assert!(!live_marker.cleared_unknown_submission_gate);
        assert!(assert_preview_allowed().is_err());

        drop(started);
        let cleared = inspect_and_clear_matching("dev", "account-1", "portfolio-1")
            .expect("inspect after guard release")
            .expect("marker");
        assert_eq!(cleared.marker.isin, "US0378331005");
        assert!(cleared.cleared_unknown_submission_gate);
        assert_preview_allowed().expect("matching inspection clears gate");
    }

    #[test]
    fn unknown_submission_survives_logout_and_clears_only_for_matching_binding() {
        let (_temp, _guard) = setup();
        let confirmation = sample_confirmation("scsp1_unknown");
        let checksum = confirmation.snapshot_checksum.clone();
        store_pending(confirmation).expect("save pending");
        let started = start_submission("scsp1_unknown", checksum.as_str(), 200).expect("start");
        finalize_unknown(&started, 201).expect("mark unknown");

        let live_inspection = inspect_and_clear_matching("dev", "account-1", "portfolio-1")
            .expect("inspect while unknown submission remains live")
            .expect("inspection result");
        assert!(!live_inspection.cleared_unknown_submission_gate);
        assert!(assert_preview_allowed().is_err());

        drop(started);
        clear_on_logout().expect("logout cleanup");

        assert!(assert_preview_allowed().is_err());
        assert!(
            inspect_and_clear_matching("dev", "other", "portfolio-1")
                .expect("different binding")
                .is_none()
        );
        assert!(assert_preview_allowed().is_err());
        let cleared = inspect_and_clear_matching("dev", "account-1", "portfolio-1")
            .expect("matching binding")
            .expect("matching marker");
        assert!(cleared.cleared_unknown_submission_gate);
        assert_preview_allowed().expect("matching inspection clears unknown gate");
    }

    #[test]
    fn corrupt_store_fails_with_stable_error_prefix() {
        let (_temp, _guard) = setup();
        let path = confirmation_file_path().expect("path");
        fs::write(path, "not-json").expect("write corrupt fixture");

        let err = load_pending("scsp1_corrupt", 100).expect_err("corrupt state must fail");
        assert!(
            err.to_string()
                .contains("SAVINGS_PLAN_CONFIRMATION_CORRUPT:")
        );
    }

    #[test]
    fn tampered_pending_snapshot_fails_checksum_validation() {
        let (_temp, _guard) = setup();
        store_pending(sample_confirmation("scsp1_tampered")).expect("save pending");
        let path = confirmation_file_path().expect("path");
        let mut stored: Value =
            serde_json::from_str(&fs::read_to_string(&path).expect("read stored confirmation"))
                .expect("stored JSON");
        stored["state"]["value"]["snapshot"]["costs"]["entry"] =
            Value::String("changed".to_string());
        fs::write(
            &path,
            serde_json::to_vec(&stored).expect("serialize tampered store"),
        )
        .expect("overwrite test fixture");

        let err =
            load_pending("scsp1_tampered", 101).expect_err("tampered snapshot must fail closed");
        assert!(
            err.to_string()
                .contains("SAVINGS_PLAN_CONFIRMATION_CORRUPT:")
        );
    }
    #[test]
    fn active_writer_at_completion_cannot_clear_unchanged_record() {
        let (_temp, _guard) = setup();
        let pending = sample_confirmation("scsp1_unchanged");
        let checksum = pending.snapshot_checksum.clone();
        store_pending(pending).expect("pending");
        let started = start_submission("scsp1_unchanged", &checksum, 200).expect("start");
        finalize_unknown(&started, 201).expect("unknown");
        drop(started);
        let candidate = begin_matching_inspection("dev", "account-1", "portfolio-1")
            .expect("begin")
            .expect("candidate");
        let writer = ActiveSubmissionGuard::try_acquire()
            .expect("lock")
            .expect("writer guard");
        let inspection = candidate.complete().expect("complete");
        assert!(!inspection.cleared_unknown_submission_gate);
        assert!(assert_preview_allowed().is_err());
        drop(writer);
        assert!(
            inspect_and_clear_matching("dev", "account-1", "portfolio-1")
                .expect("fresh inspection")
                .expect("marker")
                .cleared_unknown_submission_gate
        );
    }

    #[test]
    fn legacy_unresolved_records_gain_stable_generation_and_recover() {
        for state in ["unknown", "submission_started"] {
            let (_temp, _guard) = setup();
            let pending = sample_confirmation("scsp1_legacy");
            let checksum = pending.snapshot_checksum.clone();
            store_pending(pending).expect("pending");
            let started = start_submission("scsp1_legacy", &checksum, 200).expect("start");
            if state == "unknown" {
                finalize_unknown(&started, 201).expect("unknown");
            }
            drop(started);
            let path = confirmation_file_path().expect("path");
            let mut legacy: Value =
                serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
            legacy.as_object_mut().unwrap().remove("generation");
            fs::write(&path, serde_json::to_vec(&legacy).unwrap()).unwrap();
            clear_on_logout().expect("logout retains legacy gate");
            let first = begin_matching_inspection("dev", "account-1", "portfolio-1")
                .unwrap()
                .unwrap();
            let second = begin_matching_inspection("dev", "account-1", "portfolio-1")
                .unwrap()
                .unwrap();
            assert_eq!(first.generation, second.generation);
            assert_eq!(first.generation.len(), 32);
            assert!(first.complete().unwrap().cleared_unknown_submission_gate);
            // An overlapping inspection cannot claim to have cleared it again.
            assert!(!second.complete().unwrap().cleared_unknown_submission_gate);
            assert_preview_allowed().expect("legacy gate recovered");
        }
    }

    #[test]
    fn inspection_requires_all_scope_fields_and_preserves_single_use_confirmation() {
        let (_temp, _guard) = setup();
        let pending = sample_confirmation("scsp1_scoped");
        let checksum = pending.snapshot_checksum.clone();
        store_pending(pending).expect("pending");
        let started = start_submission("scsp1_scoped", &checksum, 200).expect("start");
        finalize_unknown(&started, 201).expect("unknown");
        drop(started);
        for (env, account, portfolio) in [
            ("prod", "account-1", "portfolio-1"),
            ("dev", "account-2", "portfolio-1"),
            ("dev", "account-1", "portfolio-2"),
        ] {
            assert!(
                begin_matching_inspection(env, account, portfolio)
                    .unwrap()
                    .is_none()
            );
            assert!(assert_preview_allowed().is_err());
        }
        inspect_and_clear_matching("dev", "account-1", "portfolio-1").unwrap();
        assert!(start_submission("scsp1_scoped", &checksum, 202).is_err());
        let pending = sample_confirmation("scsp1_consumed");
        let checksum = pending.snapshot_checksum.clone();
        store_pending(pending).expect("new preview");
        let started = start_submission("scsp1_consumed", &checksum, 203).unwrap();
        finalize_consumed(&started, 204).expect("consume once");
        drop(started);
        assert!(
            load_pending("scsp1_consumed", 205)
                .unwrap_err()
                .to_string()
                .starts_with("SAVINGS_PLAN_CONFIRMATION_ALREADY_USED:")
        );
    }
}
