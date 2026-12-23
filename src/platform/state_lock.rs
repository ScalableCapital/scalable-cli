use std::fs;

use anyhow::{Context, Result};

use crate::config::config_dir_path;

pub(crate) fn acquire(filename: &str, label: &str) -> Result<fs::File> {
    let file = open_lock_file(filename, label)?;
    lock_file_exclusive(&file).with_context(|| format!("Failed locking {label}"))?;
    Ok(file)
}

/// Use the same exclusive lock without queueing behind an active operation.
pub(crate) fn try_acquire(filename: &str, label: &str) -> Result<Option<fs::File>> {
    let file = open_lock_file(filename, label)?;
    #[cfg(any(unix, windows))]
    match file.try_lock() {
        Ok(()) => {}
        Err(fs::TryLockError::WouldBlock) => return Ok(None),
        Err(fs::TryLockError::Error(error)) => {
            return Err(error).with_context(|| format!("Failed locking {label}"));
        }
    }
    Ok(Some(file))
}

fn open_lock_file(filename: &str, label: &str) -> Result<fs::File> {
    let path = config_dir_path()?.join(filename);
    fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&path)
        .with_context(|| format!("Failed opening {label} lock {}", path.display()))
}

#[cfg(unix)]
fn lock_file_exclusive(file: &fs::File) -> Result<()> {
    use std::os::fd::AsRawFd;

    loop {
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) };
        if rc == 0 {
            return Ok(());
        }

        let err = std::io::Error::last_os_error();
        if err.kind() == std::io::ErrorKind::Interrupted {
            continue;
        }

        return Err(err).context("flock LOCK_EX failed");
    }
}

#[cfg(windows)]
fn lock_file_exclusive(file: &fs::File) -> Result<()> {
    file.lock().context("Windows exclusive session lock failed")
}

#[cfg(not(any(unix, windows)))]
fn lock_file_exclusive(_file: &fs::File) -> Result<()> {
    Ok(())
}
