use std::{cmp::Ordering, fmt};

use anyhow::{Result, bail};
use serde::{Serialize, Serializer};
use serde_json::value::RawValue;

/// An exact non-negative sell quantity. Floating-point values are used only for estimates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SellQuantity(String);

impl SellQuantity {
    pub(crate) fn parse(raw: &str) -> Result<Self> {
        let invalid = || {
            anyhow::anyhow!(
                "Trade input invalid: shares must be a non-negative decimal within the supported numeric range"
            )
        };
        let raw = raw.trim().strip_prefix('+').unwrap_or(raw.trim());
        if raw.is_empty() || raw.len() > 4096 {
            return Err(invalid());
        }
        let (mantissa, exponent) = match raw.split_once(['e', 'E']) {
            Some((mantissa, exponent)) => {
                let exponent = exponent.parse::<i32>().map_err(|_| invalid())?;
                if !(-4096..=4096).contains(&exponent) {
                    return Err(invalid());
                }
                (mantissa, exponent)
            }
            None => (raw, 0),
        };
        let (whole, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
        let digits = format!("{whole}{fraction}");
        if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
            return Err(invalid());
        }
        let position = whole.len() as i32 + exponent;
        let expanded = if position <= 0 {
            format!("0.{}{digits}", "0".repeat((-position) as usize))
        } else if position as usize >= digits.len() {
            format!("{digits}{}", "0".repeat(position as usize - digits.len()))
        } else {
            let (whole, fraction) = digits.split_at(position as usize);
            format!("{whole}.{fraction}")
        };
        let (whole, fraction) = expanded.split_once('.').unwrap_or((&expanded, ""));
        let whole = whole.trim_start_matches('0');
        let whole = if whole.is_empty() { "0" } else { whole };
        let fraction = fraction.trim_end_matches('0');
        Ok(Self(if fraction.is_empty() {
            whole.to_string()
        } else {
            format!("{whole}.{fraction}")
        }))
    }

    pub(crate) fn from_raw(raw: &RawValue) -> Result<Self> {
        // Inventory is a JSON number, not a quoted or coerced numeric value.
        if raw.get().starts_with('"') {
            bail!("Trade response invalid: sellable quantity must be a non-negative number");
        }
        Self::parse(raw.get()).map_err(|_| {
            anyhow::anyhow!("Trade response invalid: sellable quantity must be a non-negative number within the supported numeric range")
        })
    }

    pub(crate) fn is_fractional(&self) -> bool {
        self.0.contains('.')
    }

    pub(crate) fn is_zero(&self) -> bool {
        self.0 == "0"
    }
}

impl fmt::Display for SellQuantity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl Ord for SellQuantity {
    fn cmp(&self, other: &Self) -> Ordering {
        let (li, lf) = self.0.split_once('.').unwrap_or((&self.0, ""));
        let (ri, rf) = other.0.split_once('.').unwrap_or((&other.0, ""));
        li.len()
            .cmp(&ri.len())
            .then_with(|| li.cmp(ri))
            .then_with(|| {
                let width = lf.len().max(rf.len());
                lf.bytes()
                    .chain(std::iter::repeat(b'0'))
                    .take(width)
                    .cmp(rf.bytes().chain(std::iter::repeat(b'0')).take(width))
            })
    }
}

impl PartialOrd for SellQuantity {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Serialize for SellQuantity {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        RawValue::from_string(self.0.clone())
            .map_err(serde::ser::Error::custom)?
            .serialize(serializer)
    }
}
