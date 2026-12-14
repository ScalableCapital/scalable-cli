//! Read-only Wealth command composition. Output policy belongs to the root.
mod overview;
mod portfolios;
#[cfg(test)]
mod tests;

use anyhow::Result;
use clap::{Args, Subcommand};
use serde_json::{Value, json};

use crate::config::AppConfig;
use crate::diagnostic::Diagnostic;
use crate::platform::EXECUTABLE_NAME;
use crate::session::SessionManager;

#[derive(Debug, Args)]
pub(crate) struct WealthArgs {
    #[command(subcommand)]
    pub(crate) command: WealthCommand,
    #[arg(long, help = "Print a JSON envelope")]
    pub(crate) json: bool,
}

#[derive(Debug, Subcommand)]
pub(crate) enum WealthCommand {
    /// List accessible Wealth portfolios without changing Broker context
    Portfolios(portfolios::Args),
    /// Show current Wealth valuation and backend-provided returns
    Overview(overview::Args),
}

enum View {
    Portfolios,
    Overview,
}

pub(crate) struct Outcome {
    data: Value,
    view: View,
}

impl Outcome {
    pub(crate) fn into_json(self) -> Value {
        self.data
    }

    pub(crate) fn render(&self) -> Vec<String> {
        match self.view {
            View::Portfolios => portfolios::render(&self.data),
            View::Overview => overview::render(&self.data),
        }
    }
}

pub(crate) fn execute(
    command: WealthCommand,
    config: &AppConfig,
    sessions: &mut SessionManager,
) -> Result<Outcome> {
    let (data, view) = match command {
        WealthCommand::Portfolios(_) => (portfolios::execute(config, sessions)?, View::Portfolios),
        WealthCommand::Overview(args) => {
            (overview::execute(args, config, sessions)?, View::Overview)
        }
    };
    Ok(Outcome { data, view })
}

pub(crate) const COMMAND_NAMES: [&str; 2] = ["wealth.portfolios", "wealth.overview"];

pub(crate) fn capabilities() -> Value {
    json!({
        "read_only": true,
        "json_supported": true,
        "selection": "explicit_accessible_id_or_sole_wealth_portfolio",
        "financial_values": "decimal_strings_or_null",
        "rate_units": "fraction",
        "amount_units": "unscaled_currency_amount",
        "currency": "EUR"
    })
}

pub(crate) fn overview_capabilities() -> Value {
    let mut metadata = capabilities();
    metadata["valuation_status"] = json!(["available", "unavailable"]);
    metadata["unavailable_valuation"] = json!("null_snapshot");
    metadata["timestamp_formats"] = json!(["iso_local_datetime", "rfc3339"]);
    metadata["timestamps"] = json!("preserved_without_timezone_inference");
    metadata
}

fn invalid(field: &'static str) -> anyhow::Error {
    invalid_detail(&format!("invalid or missing {field}"))
}

fn invalid_detail(detail: &str) -> anyhow::Error {
    Diagnostic {
        code: "wealth_response_invalid",
        exit_code: 30,
        hints: vec!["Retry later. The Wealth response did not match the required contract.".into()],
        message: format!("Wealth response invalid: {detail}"),
    }
    .into()
}

fn selection_error(message: &'static str) -> anyhow::Error {
    Diagnostic {
        code: "wealth_selection_required",
        exit_code: 10,
        hints: vec![
            format!("Run `{EXECUTABLE_NAME} wealth portfolios`, then use `{EXECUTABLE_NAME} wealth overview --portfolio-id <ID>`."),
        ],
        message: message.into(),
    }
    .into()
}

fn text(value: &Value) -> &str {
    value.as_str().unwrap_or("<unavailable>")
}
