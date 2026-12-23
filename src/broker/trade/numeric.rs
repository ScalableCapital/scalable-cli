//! Bounded decimals for order instructions and exact trade arithmetic.
use std::fmt;

use anyhow::{Result, anyhow, bail};
use serde_json::{Value, value::RawValue};

pub use super::exact_decimal::{EIX_QUANTITY_DECIMALS, TradeDecimal};
use super::quantity::SellQuantity;

const SCALE: u128 = 10_000_000_000;
const MAX_UNITS: u128 = 1_000_000_000 * SCALE;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Decimal(u128);

impl Decimal {
    pub(crate) fn parse(raw: &str, places: usize, field: &str) -> Result<Self> {
        let invalid = || {
            anyhow!(
                "Trade input invalid: field '{field}' must be a positive decimal below 1000000000 with at most {places} fractional digits and 15 significant digits"
            )
        };
        let canonical = SellQuantity::parse(raw).map_err(|_| invalid())?.to_string();
        let (whole, fraction) = canonical.split_once('.').unwrap_or((&canonical, ""));
        let digits = format!("{whole}{fraction}");
        if whole.len() > 9
            || fraction.len() > places
            || fraction.len() > 10
            || digits.trim_start_matches('0').len() > 15
        {
            return Err(invalid());
        }
        let coefficient = digits.parse::<u128>().map_err(|_| invalid())?;
        let units = coefficient
            .checked_mul(10_u128.pow(10 - fraction.len() as u32))
            .ok_or_else(invalid)?;
        if units == 0 || units >= MAX_UNITS {
            return Err(invalid());
        }
        let decimal = Self(units);
        // The trading API converts through a JavaScript number. Its shortest
        // decimal representation must retain the accepted numeric value.
        let number = canonical.parse::<f64>().map_err(|_| invalid())?;
        if SellQuantity::parse(&number.to_string())
            .map_err(|_| invalid())?
            .to_string()
            != canonical
        {
            return Err(invalid());
        }
        Ok(decimal)
    }

    pub(crate) fn from_f64(value: f64, places: usize, field: &str) -> Result<Self> {
        Self::parse(&value.to_string(), places, field)
    }

    pub(crate) fn as_f64(self) -> f64 {
        self.to_string().parse().expect("bounded decimal")
    }

    pub(crate) fn whole_shares(self, ask: Self) -> Result<u64> {
        let quantity = self.0 / ask.0;
        if quantity >= 1_000_000_000 {
            bail!("Trade input invalid: calculated shares exceed the supported numeric range");
        }
        u64::try_from(quantity).map_err(Into::into)
    }

    /// Keep every product digit for eligible fractional costs and value controls.
    pub(crate) fn exact_notional(self, price: Self) -> Result<TradeDecimal> {
        let product = self
            .0
            .checked_mul(price.0)
            .ok_or_else(|| anyhow!("Trade input invalid: estimated order volume overflow"))?;
        if product >= 1_000_000_000 * SCALE * SCALE {
            bail!(
                "Trade input invalid: estimated order volume exceeds the supported numeric range"
            );
        }
        Ok(TradeDecimal::from_scaled(product, 20))
    }

    pub(crate) fn notional(self, price: Self) -> Result<(f64, f64)> {
        let product = self
            .0
            .checked_mul(price.0)
            .ok_or_else(|| anyhow!("Trade input invalid: estimated order volume overflow"))?;
        let divisor = SCALE * 1_000_000;
        // At four decimals, the half-even tie also rounds to zero.
        if product <= divisor / 2 {
            bail!("EX_ANTE_COST_UNAVAILABLE: estimated order volume is not positive");
        }
        let rounded = Self::rounded(product, divisor, 4)?;
        // The raw estimate is informational. Order sizing and rounded notional
        // above never depend on this conversion.
        let raw = format!(
            "{}.{:020}",
            product / (SCALE * SCALE),
            product % (SCALE * SCALE)
        )
        .parse::<f64>()?;
        Ok((raw, rounded.as_f64()))
    }

    fn rounded(numerator: u128, divisor: u128, places: u32) -> Result<Self> {
        let quotient = numerator / divisor;
        let remainder = numerator % divisor;
        let increment = remainder > divisor / 2 || (remainder == divisor / 2 && quotient % 2 == 1);
        let coefficient = quotient
            .checked_add(u128::from(increment))
            .ok_or_else(|| anyhow!("Trade input invalid: decimal overflow"))?;
        let units = coefficient
            .checked_mul(10_u128.pow(10 - places))
            .ok_or_else(|| anyhow!("Trade input invalid: decimal overflow"))?;
        Self::parse(
            &Self(units).to_string(),
            places as usize,
            "calculated value",
        )
    }

    pub(crate) fn validate_trailing_distance(self, bid: Self, percentage: bool) -> Result<()> {
        let valid = if percentage {
            (SCALE / 2..100 * SCALE).contains(&self.0)
        } else {
            self.0.checked_mul(200).is_some_and(|v| v >= bid.0) && self < bid
        };
        if !valid {
            bail!(
                "Trade input invalid: trailing distance must be between 0.5% and 100% and produce a positive stop below the bid price"
            );
        }
        Ok(())
    }

    pub(crate) fn trailing_stop(self, bid: Self, percentage: bool) -> Result<Self> {
        self.validate_trailing_distance(bid, percentage)?;
        let (numerator, divisor) = if percentage {
            (bid.0.checked_mul(100 * SCALE - self.0), 100 * SCALE)
        } else {
            (Some(bid.0 - self.0), 1)
        };
        let stop = Self::rounded(
            numerator.ok_or_else(|| anyhow!("Trade input invalid: trailing stop overflow"))?,
            divisor * 1_000_000,
            4,
        )?;
        if stop >= bid {
            bail!("Trade input invalid: rounded trailing stop must be below the bid price");
        }
        Ok(stop)
    }
}

impl fmt::Display for Decimal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let raw = format!("{}.{:010}", self.0 / SCALE, self.0 % SCALE);
        f.write_str(raw.trim_end_matches('0').trim_end_matches('.'))
    }
}

/// Check exact wire tokens before serde_json's legacy Value/f64 adapter.
pub(crate) fn quote_response(raw: &RawValue) -> Result<Value> {
    let decode = || -> Result<Value> {
        let mut tick = raw;
        for field in ["account", "brokerPortfolio", "security", "quoteTick"] {
            tick = super::raw_field(tick, field)?;
        }
        let fields: std::collections::BTreeMap<String, &RawValue> =
            serde_json::from_str(tick.get())?;
        let mut response: Value = serde_json::from_str(raw.get())?;
        for field in ["askPrice", "bidPrice", "midPrice"] {
            if let Some(raw) = fields.get(field) {
                if raw.get() == "null" {
                    continue;
                }
                let value =
                    SellQuantity::from_raw(raw).map_err(|_| anyhow!("invalid quote {field}"))?;
                if value.is_zero() {
                    continue;
                }
                let decimal = Decimal::parse(raw.get(), 10, field)
                    .map_err(|_| anyhow!("unsupported quote {field} precision or range"))?;
                // Value's default JSON float parser can introduce an extra ULP.
                // Populate the adapter from the validated decimal's standard parser.
                response["account"]["brokerPortfolio"]["security"]["quoteTick"][field] =
                    serde_json::json!(decimal.as_f64());
            }
        }
        Ok(response)
    };
    decode().map_err(|error| anyhow!("Trade response invalid: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(raw: &str) -> Decimal {
        Decimal::parse(raw, 10, "test").unwrap()
    }

    #[test]
    fn exact_floor_and_checked_range() {
        for (amount, ask, expected) in [
            ("10.20", "0.10", 102),
            ("30.15", "10.05", 3),
            ("30.14", "10.05", 2),
            ("0.01", "10.05", 0),
        ] {
            assert_eq!(d(amount).whole_shares(d(ask)).unwrap(), expected);
        }
        assert_eq!(d("999999999").whole_shares(d("1")).unwrap(), 999999999);
        assert!(d("1").whole_shares(d("0.0000000001")).is_err());
    }

    #[test]
    fn accepts_supported_boundaries_and_rejects_precision_and_range() {
        for (raw, places) in [
            ("0.01", 2),
            ("999999999.99", 2),
            ("999999999.9999", 4),
            ("999999999.999999", 6),
            ("0.000001", 6),
            ("0.0000000001", 10),
            ("99999.9999999999", 10),
            ("+0001.230000", 2),
            ("1e-6", 6),
        ] {
            let value = Decimal::parse(raw, places, "input").unwrap();
            assert_eq!(
                Decimal::from_f64(value.as_f64(), places, "input").unwrap(),
                value
            );
        }
        for (raw, places) in [
            ("0", 2),
            ("-1", 2),
            ("NaN", 2),
            ("inf", 2),
            ("1000000000", 2),
            ("18446744073709551616", 0),
            ("1e4096", 2),
            ("1e-4096", 2),
            ("0.001", 2),
            ("1.23445", 4),
            ("1.23455", 4),
            ("1.2345645", 6),
            ("1.2345655", 6),
            ("0.00000000001", 10),
            ("999999.9999999999", 10),
        ] {
            assert!(Decimal::parse(raw, places, "input").is_err(), "{raw}");
        }
    }

    #[test]
    fn notionals_round_half_even_once_and_reject_zero_or_overflow() {
        for (quantity, price, expected) in [
            ("1", "1.23445", 1.2344),
            ("1", "1.23455", 1.2346),
            ("1", "1.2344499999", 1.2344),
            ("1", "1.2345500001", 1.2346),
            ("3", "10.05", 30.15),
        ] {
            assert_eq!(d(quantity).notional(d(price)).unwrap().1, expected);
        }
        for (shares, price) in [("0.000001", "0.0001"), ("1", "0.00001"), ("1", "0.00005")] {
            let error = d(shares).notional(d(price)).unwrap_err();
            let classified = crate::machine::classify_error(&error);
            assert_eq!(classified.code, "ex_ante_cost_unavailable", "{error:#}");
            assert_eq!(classified.exit_code, 10);
        }
        assert_eq!(d("1").notional(d("0.0000500001")).unwrap().1, 0.0001);
        assert!(d("999999999").notional(d("999999999")).is_err());
    }

    #[test]
    fn fractional_products_keep_tiny_values_and_precision_beyond_input_scale() {
        for (quantity, price, expected) in [
            ("0.000001", "10", "0.00001"),
            ("0.000001", "0.0000000001", "0.0000000000000001"),
            ("1.234567", "0.810001", "1.000000504567"),
            ("999999999", "1", "999999999"),
        ] {
            let product = d(quantity).exact_notional(d(price)).unwrap();
            assert_eq!(product.to_string(), expected);
            assert_eq!(serde_json::to_string(&product).unwrap(), expected);
        }
        assert!(d("999999999").exact_notional(d("2")).is_err());
    }

    #[test]
    fn trailing_stops_round_half_even_before_confirmation() {
        assert_eq!(
            d("0.01")
                .trailing_stop(d("1.23445"), false)
                .unwrap()
                .to_string(),
            "1.2244"
        );
        assert_eq!(
            d("0.01")
                .trailing_stop(d("1.23455"), false)
                .unwrap()
                .to_string(),
            "1.2246"
        );
        assert_eq!(
            d("0.5")
                .trailing_stop(d("1.2345"), true)
                .unwrap()
                .to_string(),
            "1.2283"
        );
        assert_eq!(
            d("0.5")
                .trailing_stop(d("1.2346"), false)
                .unwrap()
                .to_string(),
            "0.7346"
        );
        assert!(
            d("0.005")
                .trailing_stop(d("1.23945"), false)
                .unwrap_err()
                .to_string()
                .contains("0.5%")
        );
        assert!(d("0.005").trailing_stop(d("0.00501"), false).is_err());
    }

    #[test]
    fn raw_quotes_reject_precision_before_float_conversion() {
        for (token, allowed) in [
            ("0.1000000000", true),
            ("1e-10", true),
            ("999999999.999999", true),
            ("436782659.15748800000000000000000000000000000", true),
            ("1.00000000000000001", false),
            ("0.10000000001", false),
            ("1000000000", false),
            ("\"1\"", false),
        ] {
            let raw=RawValue::from_string(format!(r#"{{"account":{{"brokerPortfolio":{{"security":{{"quoteTick":{{"askPrice":{token}}}}}}}}}}}"#)).unwrap();
            let response = quote_response(&raw);
            assert_eq!(response.is_ok(), allowed, "{token}");
            if allowed {
                let decoded = response.unwrap()["account"]["brokerPortfolio"]["security"]["quoteTick"]["askPrice"].to_string();
                assert_eq!(
                    SellQuantity::parse(&decoded).unwrap(),
                    SellQuantity::parse(token).unwrap()
                );
            } else {
                assert_eq!(
                    crate::machine::classify_error(&response.unwrap_err()).code,
                    "trade_response_invalid"
                );
            }
        }
    }
    #[test]
    fn malformed_quote_shape_remains_a_backend_response_error() {
        for json in [
            "{}",
            r#"{"account":null}"#,
            r#"{"account":{"brokerPortfolio":{"security":{"quoteTick":null}}}}"#,
        ] {
            let raw = RawValue::from_string(json.to_string()).unwrap();
            let error = quote_response(&raw).unwrap_err();
            let classified = crate::machine::classify_error(&error);
            assert_eq!(classified.code, "trade_response_invalid", "{error:#}");
            assert_eq!(classified.exit_code, 30);
        }
    }
}
