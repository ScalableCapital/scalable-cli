use serde_json::Value;

// A bounded decimal grammar supports both backend numeric tokens and decimal
// strings, including exponents. Never parse financial values through f64.
// Bounds also prevent exponent-driven allocations in human percentage output.
pub(crate) fn decimal_parts(value: &str) -> Option<(&str, i32, bool)> {
    if value.is_empty() || value.len() > 256 {
        return None;
    }
    let negative = value.starts_with('-');
    let unsigned = value.strip_prefix('-').unwrap_or(value);
    let (mantissa, exponent) = match unsigned.split_once(['e', 'E']) {
        Some((mantissa, exp)) => {
            let digits = exp.strip_prefix(['+', '-']).unwrap_or(exp);
            if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            let exponent = exp.parse::<i32>().ok()?;
            if !(-256..=256).contains(&exponent) {
                return None;
            }
            (mantissa, exponent)
        }
        None => (unsigned, 0),
    };
    let (integer, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    if integer.is_empty()
        || !integer.bytes().all(|b| b.is_ascii_digit())
        || (integer.len() > 1 && integer.starts_with('0'))
        || !fraction.bytes().all(|b| b.is_ascii_digit())
        || (mantissa.contains('.') && fraction.is_empty())
    {
        return None;
    }
    Some((mantissa, integer.len() as i32 + exponent, negative))
}

pub(crate) fn percentage(value: &Value) -> String {
    let Some(value) = value.as_str() else {
        return "<unavailable>".into();
    };
    let Some((mantissa, position, negative)) = decimal_parts(value) else {
        return "<unavailable>".into();
    };
    let digits = mantissa.replace('.', "");
    let position = position + 2;
    let expanded = if position <= 0 {
        format!("0.{}{}", "0".repeat((-position) as usize), digits)
    } else if position as usize >= digits.len() {
        format!("{}{}", digits, "0".repeat(position as usize - digits.len()))
    } else {
        let (whole, fraction) = digits.split_at(position as usize);
        format!("{whole}.{fraction}")
    };
    let expanded = expanded.trim_start_matches('0');
    let expanded = if expanded.is_empty() {
        "0".into()
    } else if expanded.starts_with('.') {
        format!("0{expanded}")
    } else {
        expanded.to_owned()
    };
    let number = if expanded.contains('.') {
        expanded.trim_end_matches('0').trim_end_matches('.')
    } else {
        &expanded
    };
    format!("{}{number}%", if negative { "-" } else { "" })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn percentages_scale_exactly_and_bound_exponents() {
        for (input, expected) in [
            ("0.123456789012345678901", "12.3456789012345678901%"),
            ("-0.0123", "-1.23%"),
            ("0", "0%"),
            ("-0.0", "-0%"),
            ("1e-4", "0.01%"),
            ("1E+3", "100000%"),
            ("0.0100", "1%"),
        ] {
            assert_eq!(percentage(&json!(input)), expected);
        }
        for input in [
            "NaN", "inf", "01", ".5", "1.", " 1", "1e", "1e999999", "1e-257", "1e+257", "true",
            "1.2.3", "+1",
        ] {
            assert!(decimal_parts(input).is_none(), "{input}");
        }
        assert_eq!(percentage(&Value::Null), "<unavailable>");
        assert!(decimal_parts(&"1".repeat(257)).is_none());
    }
}
