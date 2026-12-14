use std::collections::BTreeMap;

use anyhow::Result;
use serde_json::{Value, json, value::RawValue};

use crate::active_session::{load_active_session, resolve_active_env};
use crate::config::AppConfig;
use crate::graphql::execute_graphql_typed;
use crate::identity::session_refresh::execute_with_refresh_retry;
use crate::session::SessionManager;

#[derive(Debug, clap::Args)]
pub(crate) struct Args {
    #[arg(long, value_parser = portfolio_id, help = "Accessible Wealth portfolio ID; required when discovery is ambiguous")]
    pub(crate) portfolio_id: Option<String>,
    #[arg(long, help = "Print a JSON envelope; rates are fractions")]
    pub(crate) json: bool,
}

fn portfolio_id(raw: &str) -> Result<String, String> {
    let id = raw.trim();
    if id.is_empty() {
        return Err("portfolio ID must not be blank".into());
    }
    Ok(id.into())
}

pub(super) const QUERY: &str = r#"
query WealthOverview($portfolioId: ID!) {
  portfolioOverview(id: $portfolioId) {
    realTimeValuation {
      dateTime
      valuation
      absoluteReturn
      simpleRateOfReturn
      timeWeightedReturn
    }
  }
}
"#;

pub(super) fn execute(
    args: Args,
    config: &AppConfig,
    sessions: &mut SessionManager,
) -> Result<Value> {
    let env = resolve_active_env(sessions)?;
    let env_cfg = crate::channel::current_env_config();
    let dpop = crate::channel::current_dpop_runtime_options(config);
    let mut loaded = load_active_session(sessions, env, &env_cfg, &dpop)?;
    let discovery = super::portfolios::discover(
        sessions,
        env,
        &env_cfg,
        &mut loaded.session,
        loaded.access_context,
        &dpop,
    )?;
    let (selected, source) = super::portfolios::select(&discovery, args.portfolio_id.as_deref())?;
    let variables = json!({"portfolioId": selected["portfolio_id"]});
    let response: Box<RawValue> = execute_with_refresh_retry(
        sessions,
        env,
        &env_cfg,
        &mut loaded.session,
        loaded.access_context,
        &dpop,
        |token| {
            execute_graphql_typed(
                &env_cfg.graphql_url,
                token,
                QUERY,
                &variables,
                Some("WealthOverview"),
                loaded.access_context,
                &dpop,
            )
        },
    )?;
    project(&response, selected, source)
}

type RawObject = BTreeMap<String, Box<RawValue>>;

fn object(raw: &RawValue, field: &'static str) -> Result<RawObject> {
    serde_json::from_str(raw.get()).map_err(|_| super::invalid(field))
}

pub(super) fn project(raw: &RawValue, selected: &Value, source: &str) -> Result<Value> {
    let root = object(raw, "data")?;
    let overview = root
        .get("portfolioOverview")
        .ok_or_else(|| super::invalid("portfolioOverview"))?;
    let overview = object(overview, "portfolioOverview")?;
    let valuation = overview
        .get("realTimeValuation")
        .ok_or_else(|| super::invalid("realTimeValuation"))?;
    let snapshot = if valuation.get() == "null" {
        None
    } else {
        Some(object(valuation, "realTimeValuation")?)
    };
    let field = |name: &str| {
        snapshot
            .as_ref()
            .and_then(|snapshot| snapshot.get(name))
            .map(Box::as_ref)
    };
    let as_of = snapshot
        .as_ref()
        .map(|_| timestamp(field("dateTime")))
        .transpose()?;
    let amount = decimal(field("valuation"), "realTimeValuation.valuation")?;
    if snapshot.is_some() && amount.is_none() {
        return Err(super::invalid("realTimeValuation.valuation"));
    }
    Ok(json!({
        "portfolio_id": selected["portfolio_id"],
        "display_name": selected["display_name"],
        "selection_source": source,
        "valuation_status": if snapshot.is_some() { "available" } else { "unavailable" },
        "valuation": amount,
        "absolute_return": decimal(field("absoluteReturn"), "realTimeValuation.absoluteReturn")?,
        "simple_rate_of_return": decimal(field("simpleRateOfReturn"), "realTimeValuation.simpleRateOfReturn")?,
        "time_weighted_return": decimal(field("timeWeightedReturn"), "realTimeValuation.timeWeightedReturn")?,
        "as_of": as_of,
        "currency": "EUR",
        "units": {
            "valuation": "unscaled_currency_amount",
            "absolute_return": "unscaled_currency_amount",
            "simple_rate_of_return": "fraction",
            "time_weighted_return": "fraction"
        }
    }))
}

fn timestamp(raw: Option<&RawValue>) -> Result<String> {
    let raw = raw
        .filter(|raw| raw.get() != "null")
        .ok_or_else(|| super::invalid_detail("missing required realTimeValuation.dateTime"))?;
    let malformed = || super::invalid_detail("malformed realTimeValuation.dateTime");
    let value: String = serde_json::from_str(raw.get()).map_err(|_| malformed())?;
    if !valid_timestamp(&value) {
        return Err(malformed());
    }
    Ok(value)
}

fn valid_timestamp(value: &str) -> bool {
    let bytes = value.as_bytes();
    // Require a complete ASCII date and time before parsing calendar values.
    // Chrono's RFC3339 parser also permits a space separator and leap-second
    // representations; neither establishes valid backend local calendar/time data.
    if bytes.len() < 19
        || !bytes[..19]
            .iter()
            .enumerate()
            .all(|(index, byte)| match index {
                4 | 7 => *byte == b'-',
                10 => matches!(byte, b'T' | b't'),
                13 | 16 => *byte == b':',
                _ => byte.is_ascii_digit(),
            })
        || &value[17..19] == "60"
    {
        return false;
    }
    if chrono::DateTime::parse_from_rfc3339(value).is_ok() {
        return true;
    }
    // PFM supplies LocalDateTime. Validate the entire suffix, allowing only
    // optional fractional seconds, and never attach or infer a timezone.
    let suffix = &value[19..];
    let local_suffix = suffix.is_empty()
        || suffix.strip_prefix('.').is_some_and(|fraction| {
            !fraction.is_empty() && fraction.bytes().all(|byte| byte.is_ascii_digit())
        });
    local_suffix && chrono::NaiveDateTime::parse_from_str(&value[..19], "%Y-%m-%dT%H:%M:%S").is_ok()
}

fn decimal(raw: Option<&RawValue>, field: &'static str) -> Result<Option<String>> {
    let Some(raw) = raw.filter(|raw| raw.get() != "null") else {
        return Ok(None);
    };
    let token = raw.get();
    let value = if token.starts_with('"') {
        serde_json::from_str::<String>(token).map_err(|_| super::invalid(field))?
    } else {
        token.to_owned()
    };
    decimal_parts(&value).ok_or_else(|| super::invalid(field))?;
    Ok(Some(value))
}

// A bounded decimal grammar supports both backend numeric tokens and decimal
// strings, including exponents. Never parse financial values through f64.
// Bounds also prevent exponent-driven allocations in human percentage output.
fn decimal_parts(value: &str) -> Option<(&str, i32, bool)> {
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

fn percentage(value: &Value) -> String {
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

pub(super) fn render(payload: &Value) -> Vec<String> {
    let identity = format!(
        "Wealth: {} ({})",
        super::text(&payload["display_name"]),
        super::text(&payload["portfolio_id"])
    );
    if payload["valuation_status"] == "unavailable" {
        return vec![identity, "Valuation unavailable".into()];
    }
    vec![
        identity,
        "Valuation available".into(),
        format!(
            "Valuation / account balance: {} EUR",
            super::text(&payload["valuation"])
        ),
        format!(
            "Absolute return: {} EUR",
            super::text(&payload["absolute_return"])
        ),
        format!(
            "Simple rate of return: {}",
            percentage(&payload["simple_rate_of_return"])
        ),
        format!(
            "Time-weighted return: {}",
            percentage(&payload["time_weighted_return"])
        ),
        format!("As of: {}", super::text(&payload["as_of"])),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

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
