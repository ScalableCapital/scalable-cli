use std::path::PathBuf;

use anyhow::Result;

pub(crate) fn linux_default_config_dir_path(
    xdg_config_home: Option<&str>,
    home_dir: impl FnOnce() -> Result<PathBuf>,
) -> Result<PathBuf> {
    if let Some(raw_xdg_config_home) = xdg_config_home {
        let trimmed = raw_xdg_config_home.trim();
        if !trimmed.is_empty() {
            return Ok(PathBuf::from(trimmed).join("scalable-cli"));
        }
    }

    Ok(home_dir()?.join(".config").join("scalable-cli"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn linux_default_config_dir_prefers_xdg_without_resolving_home() {
        let dir = linux_default_config_dir_path(Some(" /var/lib/test-user/.config "), || {
            panic!("explicit XDG path must not resolve home")
        })
        .expect("XDG path");
        assert_eq!(
            dir,
            PathBuf::from("/var/lib/test-user/.config/scalable-cli")
        );
    }

    #[test]
    fn linux_default_config_dir_resolves_home_only_for_fallback() {
        for xdg in [None, Some("   ")] {
            let dir = linux_default_config_dir_path(xdg, || Ok(PathBuf::from("/home/test-user")))
                .expect("home fallback");
            assert_eq!(dir, PathBuf::from("/home/test-user/.config/scalable-cli"));
            let error = linux_default_config_dir_path(xdg, || anyhow::bail!("home unavailable"))
                .expect_err("missing fallback home");
            assert_eq!(error.to_string(), "home unavailable");
        }
    }
}
