use std::collections::BTreeMap;

use anyhow::Result;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json, value::RawValue};

use crate::platform::{decimal::decimal_parts, timestamp::Timestamp};

use super::{eligible_state, invalid};

#[derive(Deserialize)]
struct Response {
    product: BTreeMap<String, Box<RawValue>>,
}

impl Response {
    // Require the queried key even when its value may explicitly be null.
    fn field<T: DeserializeOwned>(&self, name: &str) -> Result<T> {
        let raw = self.product.get(name).ok_or_else(|| invalid(name))?;
        serde_json::from_str(raw.get()).map_err(|_| invalid(name))
    }
}

// Never round a JSON number through a floating-point representation.
#[derive(Deserialize, Serialize)]
#[serde(try_from = "Box<RawValue>")]
struct Decimal(String);

impl TryFrom<Box<RawValue>> for Decimal {
    type Error = &'static str;

    fn try_from(raw: Box<RawValue>) -> Result<Self, Self::Error> {
        let token = raw.get();
        let value = if token.starts_with('"') {
            serde_json::from_str::<String>(token).map_err(|_| "invalid decimal")?
        } else {
            token.to_owned()
        };
        decimal_parts(&value).ok_or("invalid decimal")?;
        Ok(Self(value))
    }
}

#[derive(Deserialize)]
struct SourceTime {
    time: String,
}

impl SourceTime {
    fn checked(self) -> Result<String> {
        if self.time.as_bytes().get(10) != Some(&b'T')
            || self.time.get(17..19) == Some("60")
            || Timestamp::parse(&self.time).is_none()
        {
            return Err(invalid("timestampUtc"));
        }
        Ok(self.time)
    }
}

#[derive(Deserialize)]
struct Performance {
    summary: Summary,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Summary {
    valuation: Decimal,
    currency: String,
    timestamp_utc: SourceTime,
    returns_over_time: Vec<Period>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all(deserialize = "camelCase"))]
struct Period {
    timeframe: Timeframe,
    absolute_return: Decimal,
    relative_return: Decimal,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
enum Timeframe {
    Intraday,
    TwoDays,
    OneWeek,
    OneMonth,
    ThreeMonths,
    SixMonths,
    YearToDate,
    OneYear,
    ThreeYears,
    FiveYears,
    TenYears,
    SinceBuy,
    Max,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Inventory {
    #[serde(deserialize_with = "Option::deserialize")]
    total_valuation: Option<Decimal>,
    #[serde(deserialize_with = "Option::deserialize")]
    currency: Option<String>,
    #[serde(deserialize_with = "Option::deserialize")]
    timestamp_utc: Option<SourceTime>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CashPosition {
    buying_power: BuyingPower,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct BuyingPower {
    cash_balance: Decimal,
    cash_available_to_invest: Option<Decimal>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all(deserialize = "camelCase"))]
struct WithdrawalPlan {
    phase: Phase,
    payout_start: String,
    payout_end: String,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
enum Phase {
    Accumulation,
    Payout,
    Completed,
}

fn valid_month(value: &str) -> bool {
    value.split_once('-').is_some_and(|(year, month)| {
        year.len() == 4
            && year.bytes().all(|b| b.is_ascii_digit())
            && month.len() == 2
            && month.bytes().all(|b| b.is_ascii_digit())
            && ("01"..="12").contains(&month)
    })
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all(deserialize = "camelCase"))]
struct Allocation {
    allocation_strategy: Strategy,
    glide_path: Vec<Point>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
enum Strategy {
    ZfaRecommended,
    Balanced,
    Growth,
    Custom,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all(deserialize = "camelCase"))]
struct Point {
    #[serde(deserialize_with = "month_offset")]
    months_before_retirement: i32,
    equity_percentage: Decimal,
}

fn month_offset<'de, D: serde::Deserializer<'de>>(de: D) -> Result<i32, D::Error> {
    Decimal::deserialize(de)?
        .0
        .parse()
        .map_err(serde::de::Error::custom)
}

fn valuation(
    value: Option<Decimal>,
    currency: Option<String>,
    timestamp: Option<String>,
) -> Result<Value> {
    if currency.as_ref().is_some_and(|s| s.trim().is_empty()) {
        return Err(invalid("currency"));
    }
    let Some(value) = value else {
        return Ok(Value::Null);
    };
    Ok(json!({
        "value": value, "currency_iso_code": currency, "source_updated_at": timestamp,
    }))
}

pub(super) fn project(data: &RawValue, account: &Value, warnings: Vec<String>) -> Result<Value> {
    let response: Response = serde_json::from_str(data.get()).map_err(|_| invalid("product"))?;
    let state: String = response.field("state")?;
    let product_type: String = response.field("__typename")?;
    let standard = match (account["product_type"].as_str(), product_type.as_str()) {
        (Some("STANDARD_RETIREMENT"), "StandardRetirementProduct") => true,
        (Some("SELF_DIRECTED_RETIREMENT"), "SelfDirectedRetirementProduct") => false,
        _ => return Err(invalid("product type")),
    };
    if response.field::<String>("id")? != account["product_id"]
        || response.field::<String>("configuration")? != "SINGLE"
        || response.field::<String>("accountOpeningStatus")? != "ACCOUNT_OPENED"
        || !eligible_state(&state)
    {
        return Err(invalid("account details"));
    }

    let mut account = account.clone();
    account["state"] = json!(state);
    let (total, returns) = match response.field::<Option<Performance>>("performance")? {
        Some(Performance { summary }) => (
            valuation(
                Some(summary.valuation),
                Some(summary.currency),
                Some(summary.timestamp_utc.checked()?),
            )?,
            Some(summary.returns_over_time),
        ),
        None => (Value::Null, None),
    };
    let invested = match response.field::<Option<Inventory>>("inventory")? {
        Some(inventory) => valuation(
            inventory.total_valuation,
            inventory.currency,
            inventory
                .timestamp_utc
                .map(SourceTime::checked)
                .transpose()?,
        )?,
        None => Value::Null,
    };
    let cash = response.field::<CashPosition>("cashPosition")?.buying_power;
    let (allocation, available) = if standard {
        (
            response.field::<Option<Allocation>>("assetAllocation")?,
            None,
        )
    } else {
        (
            None,
            Some(
                cash.cash_available_to_invest
                    .ok_or_else(|| invalid("cashAvailableToInvest"))?,
            ),
        )
    };
    let plan: Option<WithdrawalPlan> = response.field("withdrawalPlan")?;
    if plan
        .as_ref()
        .is_some_and(|p| !valid_month(&p.payout_start) || !valid_month(&p.payout_end))
    {
        return Err(invalid("withdrawalPlan"));
    }
    Ok(json!({
        "status": "overview", "account": account,
        "total_value_including_cash": total, "invested_value": invested,
        "cash_balance": cash.cash_balance, "cash_available_to_invest": available,
        "returns": returns, "withdrawal_plan": plan, "asset_allocation": allocation,
        "unavailable_sections": warnings,
    }))
}

#[cfg(test)]
#[path = "details_tests.rs"]
mod tests;
