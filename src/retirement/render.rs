use serde_json::Value;

use crate::platform::{EXECUTABLE_NAME, decimal::percentage};

fn text(value: &Value) -> &str {
    value.as_str().unwrap_or("<unavailable>")
}

fn identity(account: &Value) -> String {
    format!(
        "{} ({}) | {} | {}",
        text(&account["display_name"]),
        text(&account["product_id"]),
        text(&account["product_type"]),
        text(&account["account_opening_status"])
    )
}

fn valuation(label: &str, amount: &Value) -> String {
    if amount.is_null() {
        return format!("{label}: <unavailable>");
    }
    format!(
        "{label}: {} {} | as of: {}",
        text(&amount["value"]),
        text(&amount["currency_iso_code"]),
        text(&amount["source_updated_at"])
    )
}

pub(crate) fn render(data: &Value) -> Vec<String> {
    let account = &data["account"];
    if data["status"] != "overview" {
        let mut lines = vec![text(&data["message"]).to_owned()];
        if let Some(choices) = data["accounts"].as_array() {
            lines.extend(choices.iter().map(identity));
            lines.push(format!(
                "Run `{EXECUTABLE_NAME} retirement overview --product-id <ID>` with one of these IDs."
            ));
        } else if !account.is_null() {
            lines.push(identity(account));
        }
        return lines;
    }

    let total = &data["total_value_including_cash"];
    let mut lines = vec![
        format!(
            "Retirement: {} | {}",
            identity(account),
            text(&account["state"])
        ),
        valuation("Total including cash", total),
        valuation("Invested value", &data["invested_value"]),
        format!("Cash balance: {}", text(&data["cash_balance"])),
    ];
    if account["product_type"] == "SELF_DIRECTED_RETIREMENT" {
        lines.push(format!(
            "Cash available to invest: {}",
            text(&data["cash_available_to_invest"])
        ));
    }
    match data["returns"].as_array() {
        None => lines.push("Returns: <unavailable>".into()),
        Some(periods) if periods.is_empty() => lines.push("Returns: no periods".into()),
        Some(periods) => {
            lines.push("Returns (absolute | time-weighted):".into());
            for period in periods {
                lines.push(format!(
                    "  {}: {} {} | {}",
                    text(&period["timeframe"]),
                    text(&period["absolute_return"]),
                    text(&total["currency_iso_code"]),
                    percentage(&period["relative_return"])
                ));
            }
        }
    }
    let plan = &data["withdrawal_plan"];
    lines.push(if plan.is_null() {
        "Payout schedule: <unavailable>".into()
    } else {
        format!(
            "Phase: {} | payout months: {} to {}",
            text(&plan["phase"]),
            text(&plan["payout_start"]),
            text(&plan["payout_end"])
        )
    });
    if account["product_type"] == "STANDARD_RETIREMENT" {
        let allocation = &data["asset_allocation"];
        lines.push(format!(
            "Saved strategy: {}",
            text(&allocation["allocation_strategy"])
        ));
        if let Some(points) = allocation["glide_path"].as_array() {
            if points.is_empty() {
                lines.push("Glide path: no points".into());
            } else {
                lines.push("Glide path (months before payout start | target equity):".into());
                for point in points {
                    lines.push(format!(
                        "  {} | {}%",
                        point["months_before_retirement"],
                        text(&point["equity_percentage"])
                    ));
                }
            }
        }
    }
    if let Some(messages) = data["unavailable_sections"].as_array() {
        lines.extend(
            messages
                .iter()
                .map(|message| format!("Note: {}", text(message))),
        );
    }
    lines
}
