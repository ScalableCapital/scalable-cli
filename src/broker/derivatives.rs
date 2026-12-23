//! Derivative expiry calendar-date validation.

use anyhow::{Result, anyhow};
use time::{Date, Month};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NormalizedDateRange {
    pub(crate) start_date: Option<String>,
    pub(crate) end_date: Option<String>,
}

pub(crate) fn normalize_date_range(
    start_date: Option<&str>,
    end_date: Option<&str>,
    start_field: &str,
    end_field: &str,
) -> Result<Option<NormalizedDateRange>> {
    let start_date = start_date
        .map(|value| normalize_local_date(value, start_field))
        .transpose()?;
    let end_date = end_date
        .map(|value| normalize_local_date(value, end_field))
        .transpose()?;

    if let (Some(start_date), Some(end_date)) = (start_date.as_deref(), end_date.as_deref()) {
        let start = parse_local_date(start_date).ok_or_else(|| {
            anyhow!("Broker input invalid: field '{start_field}' must use YYYY-MM-DD format")
        })?;
        let end = parse_local_date(end_date).ok_or_else(|| {
            anyhow!("Broker input invalid: field '{end_field}' must use YYYY-MM-DD format")
        })?;
        if start > end {
            return Err(anyhow!(
                "Broker input invalid: fields '{start_field}' and '{end_field}' must define a valid range"
            ));
        }
    }

    if start_date.is_none() && end_date.is_none() {
        Ok(None)
    } else {
        Ok(Some(NormalizedDateRange {
            start_date,
            end_date,
        }))
    }
}

fn normalize_local_date(raw: &str, field: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(anyhow!(
            "Broker input invalid: field '{field}' must use YYYY-MM-DD format"
        ));
    }
    parse_local_date(trimmed).ok_or_else(|| {
        anyhow!("Broker input invalid: field '{field}' must use YYYY-MM-DD format")
    })?;
    Ok(trimmed.to_string())
}

// Retain the accepted numeric widths, optional year sign, and whitespace before
// numeric fields. Calendar validity and comparison remain the library's job.
fn parse_local_date(raw: &str) -> Option<Date> {
    let raw = raw.trim_start();
    let (negative, signed, raw) = match raw.as_bytes().first()? {
        b'-' => (true, true, &raw[1..]),
        b'+' => (false, true, &raw[1..]),
        _ => (false, false, raw),
    };
    let (year, rest) = raw.split_once('-')?;
    if year.is_empty() || (!signed && year.len() > 4) || !year.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let year = year.parse::<i32>().ok()? * if negative { -1 } else { 1 };
    if !(-262_143..=262_142).contains(&year) {
        return None;
    }
    let (month, day) = rest.split_once('-')?;
    let component = |value: &str| {
        let value = value.trim_start();
        if !(1..=2).contains(&value.len()) || !value.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        value.parse::<u8>().ok()
    };
    Date::from_calendar_date(
        year,
        Month::try_from(component(month)?).ok()?,
        component(day)?,
    )
    .ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expiry_dates_keep_accepted_input_and_validate_calendar_values() {
        for raw in [
            "2024-02-29",
            "2024-2-9",
            "24-2-9",
            "+2024-02-09",
            "-0001-1-1",
            "+262142-12-31",
            "-262143-01-01",
            "2024- 2- 9",
            " 2024-02-09 ",
        ] {
            assert_eq!(
                normalize_local_date(raw, "start").unwrap(),
                raw.trim(),
                "{raw}"
            );
        }
        for raw in [
            "",
            "2023-02-29",
            "2024-04-31",
            "2024-00-01",
            "2024-13-01",
            "2024-01-00",
            "2024-01-32",
            "2024 -02-09",
            "2024-02 -09",
            "2024-002-09",
            "2024-02-009",
            "262142-12-31",
            "+262143-01-01",
            "-262144-01-01",
            "2024-02-29Z",
            "é-1-1",
        ] {
            let error = normalize_local_date(raw, "start").unwrap_err();
            assert_eq!(
                error.to_string(),
                "Broker input invalid: field 'start' must use YYYY-MM-DD format",
                "{raw}"
            );
        }
    }

    #[test]
    fn expiry_ranges_compare_calendar_dates_and_preserve_bounds() {
        let range = normalize_date_range(Some("2024-2-9"), Some("2024-02-10"), "start", "end")
            .unwrap()
            .unwrap();
        assert_eq!(range.start_date.as_deref(), Some("2024-2-9"));
        assert_eq!(range.end_date.as_deref(), Some("2024-02-10"));
        assert!(
            normalize_date_range(Some("2024-02-10"), Some("2024-2-9"), "start", "end")
                .unwrap_err()
                .to_string()
                .contains("valid range")
        );
        assert!(normalize_date_range(Some("2024-02-09"), Some("2024-2-9"), "start", "end").is_ok());
        assert!(normalize_date_range(None, Some("2024-02-29"), "start", "end").is_ok());
        assert!(
            normalize_date_range(None, None, "start", "end")
                .unwrap()
                .is_none()
        );
    }
}
