//! Exact decimal text normalization shared by trading, savings plans and market data.

pub(crate) fn normalize_decimal_str(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return "0".to_string();
    }
    if trimmed.eq_ignore_ascii_case("n/a") {
        return "n/a".to_string();
    }

    let mut chars = trimmed.chars();
    let negative = matches!(chars.next(), Some('-'));
    let unsigned = if negative || trimmed.starts_with('+') {
        &trimmed[1..]
    } else {
        trimmed
    };

    if unsigned.is_empty() {
        return "0".to_string();
    }

    let parts = unsigned.split('.').collect::<Vec<_>>();
    if parts.len() > 2
        || !parts
            .iter()
            .all(|segment| segment.chars().all(|ch| ch.is_ascii_digit()))
    {
        return trimmed.to_string();
    }

    let integer_raw = parts[0].trim_start_matches('0');
    let integer = if integer_raw.is_empty() {
        "0"
    } else {
        integer_raw
    };
    let fraction = if parts.len() == 2 {
        parts[1].trim_end_matches('0')
    } else {
        ""
    };

    let mut normalized = if fraction.is_empty() {
        integer.to_string()
    } else {
        format!("{integer}.{fraction}")
    };

    if negative && normalized != "0" {
        normalized = format!("-{normalized}");
    }

    normalized
}

pub(crate) fn normalize_numeric_decimal(raw: &str) -> Option<String> {
    if raw.len() > 4096 {
        return None;
    }
    let (mantissa, exponent) = match raw.split_once(['e', 'E']) {
        Some((mantissa, exponent)) => (mantissa, exponent.parse::<i32>().ok()?),
        None => (raw, 0),
    };
    if !(-4096..=4096).contains(&exponent) {
        return None;
    }
    let negative = mantissa.starts_with('-');
    let unsigned = mantissa.strip_prefix('-').unwrap_or(mantissa);
    let (whole, fraction) = unsigned.split_once('.').unwrap_or((unsigned, ""));
    if whole.is_empty()
        || !whole
            .bytes()
            .chain(fraction.bytes())
            .all(|byte| byte.is_ascii_digit())
    {
        return None;
    }
    let digits = format!("{whole}{fraction}");
    let position = whole.len() as i64 + i64::from(exponent);
    let expanded = if position <= 0 {
        format!("0.{}{digits}", "0".repeat((-position) as usize))
    } else if position >= digits.len() as i64 {
        format!("{digits}{}", "0".repeat(position as usize - digits.len()))
    } else {
        let position = position as usize;
        format!("{}.{}", &digits[..position], &digits[position..])
    };
    Some(normalize_decimal_str(&if negative {
        format!("-{expanded}")
    } else {
        expanded
    }))
}
