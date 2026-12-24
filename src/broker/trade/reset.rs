//! Offline inspection and deliberate retirement of one local trade record.

use anyhow::Result;
use serde_json::{Value, json};

use super::args::BrokerTradeResetArgs;
use super::confirmation::{inspect_confirmation_store, retire_confirmation_store};
use super::state::TradeStateLock;
use crate::diagnostic::Diagnostic;
use crate::platform::EXECUTABLE_NAME;

pub(crate) fn execute(args: &BrokerTradeResetArgs) -> Result<Value> {
    let state = TradeStateLock::for_reset()?;
    let Some(record) = inspect_confirmation_store(&state)? else {
        return Ok(json!({"status": "no_local_state", "reset": false}));
    };
    let Some(attempt) = &args.attempt else {
        return Ok(json!({"status": "inspection", "reset": false, "record": record}));
    };
    if record["attempt"].as_str() != Some(attempt.as_str()) {
        return Err(Diagnostic::new(
            "trade_reset_stale",
            30,
            "The saved trade record differs from that reference. Nothing was reset.",
            vec![format!(
                "Run {EXECUTABLE_NAME} broker trade reset to inspect the current record."
            )],
        )
        .into());
    }
    retire_confirmation_store(&state)?;
    Ok(json!({"status": "reset", "reset": true, "record": record}))
}

pub(crate) fn render(payload: &Value) -> Vec<String> {
    match payload["status"].as_str() {
        Some("no_local_state") => vec!["No saved local trade confirmation.".into()],
        Some("reset") => vec![
            "Local trade confirmation reset. No order was placed or cancelled.".into(),
            "Check the original order's outcome before placing another order. Any new placement needs a fresh preview and separate confirmation.".into(),
        ],
        _ => {
            let record = &payload["record"];
            let mut lines = vec!["Saved local trade confirmation (unchanged):".into()];
            if let Some(scope) = record["scope"].as_object() {
                for field in ["confirmation_id", "environment", "account_id", "portfolio_id", "side", "isin"] {
                    lines.push(format!("{field}: {}", scope[field].as_str().unwrap_or("unknown")));
                }
                lines.push(format!("submission: {}", scope["submission"]));
            } else {
                lines.push("The saved record is damaged; its trade details cannot be trusted.".into());
            }
            lines.push("Check the original order's outcome before clearing this record. Reset does not cancel an order or verify its outcome.".into());
            lines.push(format!("To clear this record: {EXECUTABLE_NAME} broker trade reset --attempt {}", record["attempt"].as_str().unwrap_or_default()));
            lines
        }
    }
}

pub(crate) fn capability_metadata() -> Value {
    json!({
        "offline": true,
        "without_attempt": "Inspect the local record and its reset reference without changing it.",
        "with_attempt": "Clear only the matching local record. Does not cancel orders or verify their outcome.",
        "inspect_command": format!("{EXECUTABLE_NAME} broker trade reset --json"),
        "reset_command_template": format!("{EXECUTABLE_NAME} broker trade reset --attempt <REFERENCE> --json"),
    })
}
