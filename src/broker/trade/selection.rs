use anyhow::{Result, bail};

pub(crate) fn normalize_portfolio_override(value: Option<&str>) -> Result<Option<String>> {
    value
        .map(|value| {
            let value = value.trim();
            if value.is_empty() {
                bail!("Trade input invalid: --portfolio-id must be a non-empty string");
            }
            Ok(value.to_string())
        })
        .transpose()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_override_preserves_omission_and_rejects_empty_selection() {
        assert_eq!(normalize_portfolio_override(None).unwrap(), None);
        assert_eq!(
            normalize_portfolio_override(Some(" portfolio-2 "))
                .unwrap()
                .as_deref(),
            Some("portfolio-2")
        );
        for value in ["", " ", "\n\t"] {
            assert!(
                normalize_portfolio_override(Some(value))
                    .unwrap_err()
                    .to_string()
                    .contains("--portfolio-id must be a non-empty string")
            );
        }
    }
}
