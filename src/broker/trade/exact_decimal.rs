//! Exact computed values for fractional notionals, minimums, and local controls.
//! Submitted numeric inputs are bounded separately by `numeric::Decimal`.
use std::{cmp::Ordering, fmt};

use anyhow::{Result, anyhow, bail};
use serde::{Serialize, Serializer};
use serde_json::Value;

pub const EIX_QUANTITY_DECIMALS: u32 = 6;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TradeDecimal {
    units: u128,
    scale: u32,
}

impl TradeDecimal {
    pub fn parse(raw: &str) -> Result<Self> {
        let (units, scale) = Self::parse_mantissa(raw)?;
        if scale > 18 {
            bail!(
                "Trade input invalid: expected a non-negative plain decimal within the supported numeric range"
            );
        }
        Ok(Self { units, scale })
    }

    fn parse_mantissa(raw: &str) -> Result<(u128, u32)> {
        let invalid = || {
            anyhow!(
                "Trade input invalid: expected a non-negative plain decimal within the supported numeric range"
            )
        };
        if raw.is_empty() || raw.len() > 80 {
            return Err(invalid());
        }
        let (whole, fraction) = raw.split_once('.').unwrap_or((raw, ""));
        if whole.is_empty()
            || !whole.bytes().all(|v| v.is_ascii_digit())
            || !fraction.bytes().all(|v| v.is_ascii_digit())
        {
            return Err(invalid());
        }
        let fraction = fraction.trim_end_matches('0');
        let scale = u32::try_from(fraction.len()).map_err(|_| invalid())?;
        let units = format!("{whole}{fraction}")
            .parse::<u128>()
            .map_err(|_| invalid())?;
        Ok((units, scale))
    }

    pub fn from_json(value: &Value) -> Result<Self> {
        let raw = match value {
            Value::Number(number) => number.to_string(),
            Value::String(raw) => raw.clone(),
            _ => bail!("Trade response invalid: expected a decimal number"),
        };
        // JSON numbers may use exponent notation; normalize before bounded arithmetic.
        if let Some((mantissa, exponent)) = raw.split_once(['e', 'E']) {
            let (mut units, mantissa_scale) = Self::parse_mantissa(mantissa)?;
            let exponent = exponent.parse::<i32>()?;
            let mut scale = i64::from(mantissa_scale) - i64::from(exponent);
            if units == 0 {
                if !(-38..=18).contains(&scale) {
                    bail!("Trade response invalid: decimal exponent outside supported range");
                }
                return Ok(Self { units, scale: 0 });
            }
            // Remove coefficient trailing zeroes before checking the final scale.
            // This accepts equivalent exponent forms without relaxing precision bounds.
            while scale > 0 && units.is_multiple_of(10) {
                units /= 10;
                scale -= 1;
            }
            if !(-38..=18).contains(&scale) {
                bail!("Trade response invalid: decimal exponent outside supported range");
            }
            if scale < 0 {
                units = units
                    .checked_mul(10_u128.pow((-scale) as u32))
                    .ok_or_else(|| anyhow!("Trade response invalid: decimal overflow"))?
            }
            Ok(Self {
                units,
                scale: scale.max(0) as u32,
            })
        } else {
            Self::parse(&raw)
        }
    }

    pub(super) fn from_scaled(mut units: u128, mut scale: u32) -> Self {
        while scale > 0 && units.is_multiple_of(10) {
            units /= 10;
            scale -= 1;
        }
        Self { units, scale }
    }

    pub fn is_zero(self) -> bool {
        self.units == 0
    }
    pub fn is_fractional(self) -> bool {
        self.scale > 0
    }

    pub fn eix_quantity(self) -> Result<Self> {
        if self.scale > EIX_QUANTITY_DECIMALS {
            bail!(
                "Trade input invalid: fractional shares accept at most {EIX_QUANTITY_DECIMALS} decimal places"
            );
        }
        super::numeric::Decimal::parse(&self.to_string(), 6, "shares")?;
        if self.is_zero() {
            bail!(
                "Trade input invalid: shares must be positive; smallest supported order quantity is 0.000001"
            );
        }
        Ok(self)
    }

    pub fn checked_mul(self, other: Self) -> Result<Self> {
        let units = self.units.checked_mul(other.units).ok_or_else(|| {
            anyhow!("Trade input invalid: exact order value exceeds supported numeric range")
        })?;
        let scale = self.scale + other.scale;
        if scale > 38 {
            bail!("Trade input invalid: exact order value exceeds supported precision");
        }
        Ok(Self::from_scaled(units, scale))
    }

    pub fn to_json(self) -> Result<Value> {
        Ok(serde_json::from_str(&self.to_string())?)
    }

    pub fn as_f64(self) -> f64 {
        self.units as f64 / 10_f64.powi(self.scale as i32)
    }
}

impl Serialize for TradeDecimal {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.to_json()
            .map_err(serde::ser::Error::custom)?
            .serialize(serializer)
    }
}

impl fmt::Display for TradeDecimal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.scale == 0 {
            return write!(f, "{}", self.units);
        }
        let digits = format!("{:0width$}", self.units, width = self.scale as usize + 1);
        let (whole, fraction) = digits.split_at(digits.len() - self.scale as usize);
        write!(f, "{whole}.{fraction}")
    }
}

impl Ord for TradeDecimal {
    fn cmp(&self, other: &Self) -> Ordering {
        // String alignment avoids overflowing a cross-scaled u128 comparison.
        let left = self.to_string();
        let right = other.to_string();
        let (li, lf) = left.split_once('.').unwrap_or((&left, ""));
        let (ri, rf) = right.split_once('.').unwrap_or((&right, ""));
        li.len()
            .cmp(&ri.len())
            .then_with(|| li.cmp(ri))
            .then_with(|| {
                let width = lf.len().max(rf.len());
                format!("{lf:0<width$}").cmp(&format!("{rf:0<width$}"))
            })
    }
}

impl PartialOrd for TradeDecimal {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserves_six_decimal_eix_quantities_without_rounding() {
        for (input, expected) in [
            ("1.234567", "1.234567"),
            ("0.999999", "0.999999"),
            ("0.000001", "0.000001"),
            ("1.23000000", "1.23"),
        ] {
            let value = TradeDecimal::parse(input).unwrap().eix_quantity().unwrap();
            assert_eq!(value.to_string(), expected);
            assert_eq!(
                serde_json::to_string(&value.to_json().unwrap()).unwrap(),
                expected
            );
        }
    }

    #[test]
    fn rejects_zero_excess_precision_and_unsafe_magnitude() {
        for input in ["0", "0.0000001", "1.2345678", "1000000000.000001"] {
            assert!(
                TradeDecimal::parse(input).unwrap().eix_quantity().is_err(),
                "{input}"
            );
        }
        for input in ["NaN", "inf", "-1", "+1", "1e-4", ".1", "1.2.3", ""] {
            assert!(TradeDecimal::parse(input).is_err(), "{input}");
        }
    }

    #[test]
    fn exact_comparison_and_multiplication_preserve_small_differences() {
        let below = TradeDecimal::parse("1000.000001").unwrap();
        let above = TradeDecimal::parse("1000.000002").unwrap();
        assert!(below < above);
        assert_eq!(
            TradeDecimal::parse("1.0000").unwrap(),
            TradeDecimal::parse("1").unwrap()
        );
        let value = TradeDecimal::parse("0.1")
            .unwrap()
            .checked_mul(TradeDecimal::parse("9.999999").unwrap())
            .unwrap();
        assert!(value < TradeDecimal::parse("1").unwrap());
        assert_eq!(value.to_string(), "0.9999999");
    }

    #[test]
    fn json_response_retains_decimal_tokens_and_handles_exponents() {
        let value: Value = serde_json::from_str("1000.000000000000001").unwrap();
        assert_eq!(
            TradeDecimal::from_json(&value).unwrap().to_string(),
            "1000.000000000000001"
        );
        let value: Value = serde_json::from_str("1e-6").unwrap();
        assert_eq!(
            TradeDecimal::from_json(&value).unwrap().to_string(),
            "0.000001"
        );

        for (raw, expected) in [
            ("10000000000000e-19", "0.000001"),
            ("1.0000000000000000001e1", "10.000000000000000001"),
            ("1e-18", "0.000000000000000001"),
            ("1e38", "100000000000000000000000000000000000000"),
            ("0e38", "0"),
        ] {
            let value: Value = serde_json::from_str(raw).unwrap();
            assert_eq!(
                TradeDecimal::from_json(&value).unwrap().to_string(),
                expected,
                "{raw}"
            );
        }

        let zero: Value = serde_json::from_str("0e-1").unwrap();
        let zero = TradeDecimal::from_json(&zero).unwrap();
        assert_eq!(zero, TradeDecimal::parse("0").unwrap());
        assert!(!zero.is_fractional());

        for raw in ["1e-19", "1.0000000000000000001e0", "1e39", "0e-19", "0e39"] {
            let value: Value = serde_json::from_str(raw).unwrap();
            assert!(TradeDecimal::from_json(&value).is_err(), "{raw}");
        }
    }
}
