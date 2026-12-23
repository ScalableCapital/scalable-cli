pub(crate) mod decimal;
pub mod dpop;
pub(crate) mod state_lock;
pub(crate) mod timestamp;

/// Executable name used in client-facing commands, independent of invocation path.
pub(crate) const EXECUTABLE_NAME: &str = if cfg!(target_os = "windows") {
    "scalable-cli.exe"
} else {
    "sc"
};

#[cfg(any(target_os = "linux", test))]
pub(crate) mod config_path;
