//! Coordination for confirmation-owned trade submission state.

use std::fs;

use anyhow::Result;

use super::confirmation::delete_confirmation_store;

/// Hold from the phase-2 confirmation read through submission and consumption.
/// All state writers require this guard, including previews and logout cleanup.
/// Acquire it before session locks; never acquire it while holding a session lock.
pub(crate) struct TradeStateLock {
    _file: fs::File,
}

impl TradeStateLock {
    pub(crate) fn for_reset() -> Result<Self> {
        let file = crate::platform::state_lock::try_acquire("trade_state.lock", "trade state")?
            .ok_or_else(|| crate::diagnostic::Diagnostic::new(
                "trade_reset_busy", 30,
                "Another trade operation is active. The local record was not reset.",
                vec!["Wait for the active operation to finish, then inspect the local record again.".into()],
            ))?;
        Ok(Self { _file: file })
    }

    pub(crate) fn acquire() -> Result<Self> {
        Ok(Self {
            _file: crate::platform::state_lock::acquire("trade_state.lock", "trade state")?,
        })
    }

    pub(crate) fn for_submission() -> Result<Self> {
        let file = crate::platform::state_lock::try_acquire("trade_state.lock", "trade state")?
            .ok_or_else(|| crate::diagnostic::Diagnostic::new(
                "trade_submission_busy", 30,
                "Another trade operation is active. No placement request was sent in this call. Do not automatically retry. Establish the active operation's outcome before deliberately invoking an eligible confirmation.",
                vec!["Check the active operation's result and the original portfolio's orders and transactions before deciding whether to retry. Lock availability does not establish non-placement.".into()],
            ))?;
        Ok(Self { _file: file })
    }
}

pub(crate) fn clear_on_logout() -> Result<()> {
    let state = TradeStateLock::acquire()?;
    delete_confirmation_store(&state)
}

#[cfg(all(test, any(unix, windows)))]
mod tests {
    use super::*;
    use std::io::{BufRead, Write};
    use std::process::{Child, Command, Stdio};
    use std::sync::mpsc;
    use std::time::Duration;

    struct Worker(Child);

    impl Drop for Worker {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    #[test]
    #[ignore = "subprocess worker for trade_state_lock_serializes_processes"]
    fn trade_state_lock_process_worker() {
        let busy = TradeStateLock::for_submission().err().unwrap();
        assert_eq!(
            crate::machine::classify_error(&busy).code,
            "trade_submission_busy"
        );
        println!("trade-lock-ready");
        std::io::stdout().flush().unwrap();
        let _state = TradeStateLock::acquire().unwrap();
        println!("trade-lock-acquired");
    }

    #[test]
    fn trade_state_lock_serializes_processes() {
        let _env = crate::lock_test_env();
        let tmp = tempfile::tempdir().unwrap();
        // The parent and child use the same existing configuration directory.
        let original = std::env::var_os("SC_CONFIG_DIR");
        unsafe {
            std::env::set_var("SC_CONFIG_DIR", tmp.path());
        }
        let state = TradeStateLock::acquire();
        match original {
            Some(value) => unsafe {
                std::env::set_var("SC_CONFIG_DIR", value);
            },
            None => unsafe {
                std::env::remove_var("SC_CONFIG_DIR");
            },
        }
        let state = state.unwrap();
        let mut worker = Worker(
            Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "broker::trade::state::tests::trade_state_lock_process_worker",
                    "--ignored",
                    "--nocapture",
                ])
                .env("SC_CONFIG_DIR", tmp.path())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap(),
        );
        let stdout = worker.0.stdout.take().unwrap();
        let (ready_tx, ready_rx) = mpsc::channel();
        let (acquired_tx, acquired_rx) = mpsc::channel();
        let reader = std::thread::spawn(move || {
            for line in std::io::BufReader::new(stdout).lines() {
                let line = line.unwrap();
                if line.contains("trade-lock-ready") {
                    ready_tx.send(()).unwrap();
                }
                if line.contains("trade-lock-acquired") {
                    acquired_tx.send(()).unwrap();
                }
            }
        });
        ready_rx.recv_timeout(Duration::from_secs(10)).unwrap();
        let early = acquired_rx.recv_timeout(Duration::from_millis(100));
        drop(state);
        if early.is_err() {
            acquired_rx.recv_timeout(Duration::from_secs(10)).unwrap();
        }
        assert!(worker.0.wait().unwrap().success());
        reader.join().unwrap();
        assert!(
            matches!(early, Err(mpsc::RecvTimeoutError::Timeout)),
            "another process must wait until the trade-state guard is dropped"
        );
    }
}
