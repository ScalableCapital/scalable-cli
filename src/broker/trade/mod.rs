//! Trade state coordination, exact sell sizing, and fractional-sale validation.

pub(crate) mod args;
pub(crate) mod commands;
pub(crate) mod confirmation;
pub(crate) mod controls;
mod exact_decimal;
pub(crate) mod numeric;
mod quantity;
pub(crate) mod reset;
pub(crate) mod selection;
pub(crate) mod state;
pub(crate) mod submission;
pub use quantity::SellQuantity;

use std::collections::BTreeMap;

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use serde_json::{
    Map, Value,
    value::{RawValue, to_raw_value},
};

use crate::diagnostic::Diagnostic;

/// Keep normal validation text while exposing a locally authored recovery reason.
/// The reason must contain no replay advice or free-form backend messages.
#[derive(Debug)]
pub(crate) struct ValidationFailure {
    message: String,
    pub(crate) recovery_reason: String,
}

impl ValidationFailure {
    pub(crate) fn new(message: impl Into<String>, recovery_reason: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            recovery_reason: recovery_reason.into(),
        }
    }
}

impl std::fmt::Display for ValidationFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ValidationFailure {}

fn raw_field<'a>(raw: &'a RawValue, field: &str) -> Result<&'a RawValue> {
    let fields: BTreeMap<String, &'a RawValue> = serde_json::from_str(raw.get())?;
    fields
        .get(field)
        .copied()
        .ok_or_else(|| anyhow!("missing {field}"))
}

pub(crate) fn selected_sellable(raw: &RawValue, venue: &str) -> Result<SellQuantity> {
    let decode = || -> Result<SellQuantity> {
        let mut current = raw;
        for field in [
            "account",
            "brokerPortfolio",
            "security",
            "inventory",
            "position",
            "sellableByVenue",
        ] {
            current = raw_field(current, field)?;
        }
        #[derive(Deserialize)]
        struct VenueQuantity<'a> {
            venue: String,
            #[serde(borrow)]
            sellable: &'a RawValue,
        }
        let entries: Vec<VenueQuantity<'_>> = serde_json::from_str(current.get())?;
        let mut matching = entries.iter().filter(|entry| entry.venue == venue);
        let entry = matching
            .next()
            .ok_or_else(|| anyhow!("missing selected venue"))?;
        if matching.next().is_some() {
            bail!("ambiguous selected venue");
        }
        SellQuantity::from_raw(entry.sellable)
    };
    decode().with_context(|| {
        format!("Trade response invalid: invalid sellable quantity for selected venue '{venue}'")
    })
}

#[derive(Debug, PartialEq, Eq)]
enum FractionalSellDecision {
    Supported,
    Unsupported,
    Deferred,
}

fn fractional_sell_decision(
    requested: &SellQuantity,
    sellable: &SellQuantity,
    partial_enabled: Option<bool>,
) -> FractionalSellDecision {
    if !requested.is_fractional() {
        FractionalSellDecision::Supported
    } else if requested < sellable && partial_enabled == Some(false) {
        FractionalSellDecision::Unsupported
    } else {
        // Equality is not proof of venue liquidation support. Enabled partial trading
        // still has quantity/instrument rules. Both cases retain backend validation.
        FractionalSellDecision::Deferred
    }
}

pub(crate) fn resolve_sell_quantity(
    requested: &str,
    venue: &str,
    sellable: Option<&SellQuantity>,
    partial_enabled: Option<bool>,
) -> Result<bool> {
    let quantity = SellQuantity::parse(requested)?;
    if quantity.is_zero() {
        bail!("Trade input invalid: shares must be positive");
    }
    let sellable = sellable.ok_or_else(|| {
        anyhow!("Trade response invalid: missing sellable quantity for selected venue '{venue}'")
    })?;
    if &quantity > sellable {
        bail!(
            "Trade input invalid: shares {requested} exceed sellable quantity {sellable} on venue '{venue}'"
        );
    }
    if fractional_sell_decision(&quantity, sellable, partial_enabled)
        == FractionalSellDecision::Unsupported
    {
        return Err(Diagnostic::new(
            "trade_fractional_sell_unsupported", 10,
            format!("Fractional sell quantity {requested} is unsupported for this request on venue '{venue}': partial fractional trading is disabled for the selected portfolio."),
            vec!["If you change the quantity or venue, request a new preview and review it before confirming.".to_string()],
        ).into());
    }
    Ok(&quantity == sellable)
}

#[derive(Serialize)]
struct QuantityFields<'a> {
    #[serde(flatten)]
    fields: &'a Map<String, Value>,
    #[serde(rename = "numberOfShares")]
    quantity: SellQuantity,
}

#[derive(Serialize)]
struct OrderVariables<'a> {
    #[serde(flatten)]
    fields: &'a Map<String, Value>,
    input: QuantityFields<'a>,
}

// Keep the existing variable builders for the legacy orchestration adapter. Only
// quantity is replaced, and the completed typed variables never pass through Value.
pub(crate) fn cost_variables(mut variables: Value, shares: Option<&str>) -> Result<Box<RawValue>> {
    let Some(shares) = shares else {
        return Ok(to_raw_value(&variables)?);
    };
    let fields = variables
        .as_object_mut()
        .context("Trade input invalid: cost variables must be an object")?;
    fields.remove("numberOfShares");
    Ok(to_raw_value(&QuantityFields {
        fields,
        quantity: SellQuantity::parse(shares)?,
    })?)
}

pub(crate) fn order_variables(mut variables: Value, shares: Option<&str>) -> Result<Box<RawValue>> {
    let Some(shares) = shares else {
        return Ok(to_raw_value(&variables)?);
    };
    let fields = variables
        .as_object_mut()
        .context("Trade input invalid: order variables must be an object")?;
    let mut input = fields
        .remove("input")
        .context("Trade input invalid: missing order input")?;
    let input = input
        .as_object_mut()
        .context("Trade input invalid: order input must be an object")?;
    input.remove("numberOfShares");
    Ok(to_raw_value(&OrderVariables {
        fields,
        input: QuantityFields {
            fields: input,
            quantity: SellQuantity::parse(shares)?,
        },
    })?)
}

#[cfg(test)]
mod tests;
