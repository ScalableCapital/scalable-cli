use std::collections::BTreeMap;

use serde_json::{Value, value::RawValue};

type Object<'a> = BTreeMap<&'a str, &'a RawValue>;

// A partial read is safe only when every error identifies an optional
// section (or inventory field) that actually came back null.
pub(super) fn recover(data: &RawValue, errors: &Value) -> Option<Vec<String>> {
    let root: Object = serde_json::from_str(data.get()).ok()?;
    let product: Object = serde_json::from_str(root.get("product")?.get()).ok()?;
    let mut messages = Vec::new();
    for error in errors.as_array()? {
        if error.get("errorCode").is_some() {
            return None;
        }
        if let Some(extensions) = error.get("extensions")
            && let Some(code) = extensions.as_object()?.get("code")
            && !matches!(
                code.as_str(),
                Some("INTERNAL_SERVER_ERROR" | "SERVICE_UNAVAILABLE")
            )
        {
            return None;
        }
        let [root, section, rest @ ..] = error.get("path")?.as_array()?.as_slice() else {
            return None;
        };
        if root != "product" {
            return None;
        }
        let section = section.as_str()?;
        let raw = product.get(section)?.get();
        let message = match (section, raw) {
            ("performance", "null") => "Account value and returns are currently unavailable.",
            ("withdrawalPlan", "null") => "Payout schedule is currently unavailable.",
            ("assetAllocation", "null") => "Saved allocation is currently unavailable.",
            ("inventory", "null") => INVESTED,
            ("inventory", value) => inventory_warning(value, rest)?,
            _ => return None,
        };
        if !messages.iter().any(|m| m == message) {
            messages.push(message.to_owned());
        }
    }
    (!messages.is_empty()).then_some(messages)
}

const INVESTED: &str = "Invested value is currently unavailable.";

fn inventory_warning(raw: &str, path: &[Value]) -> Option<&'static str> {
    let inventory: Object = serde_json::from_str(raw).ok()?;
    let field = path.first()?.as_str()?;
    if inventory.get(field)?.get() != "null" {
        return None;
    }
    let message = match path {
        [_] if field == "totalValuation" => INVESTED,
        [_] if field == "currency" => "Invested value currency is currently unavailable.",
        [_] if field == "timestampUtc" => "Invested value timestamp is currently unavailable.",
        [_, time] if field == "timestampUtc" && time == "time" => {
            "Invested value timestamp is currently unavailable."
        }
        _ => return None,
    };
    Some(if inventory.get("totalValuation")?.get() == "null" {
        INVESTED
    } else {
        message
    })
}
