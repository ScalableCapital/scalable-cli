//! Read-only personal Retirement overview. Selection is local to each call.
mod details;
mod partial;
mod render;
#[cfg(test)]
mod tests;

use anyhow::Result;
use serde_json::{Value, json};
use std::collections::HashSet;

use crate::active_session::{load_active_session, resolve_active_env};
use crate::config::AppConfig;
use crate::diagnostic::Diagnostic;
use crate::graphql::{execute_graphql, execute_graphql_partial_read};
use crate::identity::session_refresh::execute_with_refresh_retry;
use crate::session::SessionManager;

pub(crate) use render::render;
pub(crate) const COMMAND: &str = "retirement.overview";

#[derive(Debug, clap::Args)]
pub(crate) struct Args {
    #[command(subcommand)]
    pub(crate) command: Command,
    #[arg(long, help = "Print a JSON envelope")]
    pub(crate) json: bool,
}

#[derive(Debug, clap::Subcommand)]
pub(crate) enum Command {
    /// Show value, performance and payout dates for a personal Retirement account
    Overview {
        #[arg(long, value_parser = product_id, help = "Choose a Retirement account from the returned choices")]
        product_id: Option<String>,
        #[arg(long, help = "Print a JSON envelope")]
        json: bool,
    },
}

fn product_id(raw: &str) -> Result<String, String> {
    let id = raw.trim();
    if id.is_empty() {
        return Err("product ID must not be blank".into());
    }
    Ok(id.into())
}

pub(crate) fn capabilities() -> Value {
    json!({
        "read_only": true, "json_supported": true,
        "selection": "explicit_accessible_id_or_sole_retirement_account",
        "statuses": ["no_retirement_account", "select_account", "account_opening", "overview"],
        "financial_values": "decimal_strings_or_null",
        "amount_units": "unscaled_currency_amount", "rate_units": "fraction",
        "equity_units": "percentage_points",
        "timestamps": "preserved_without_timezone_inference"
    })
}

fn invalid(field: &str) -> anyhow::Error {
    Diagnostic {
        code: "retirement_response_invalid",
        exit_code: 30,
        message: format!("Retirement response invalid: {field}"),
        hints: vec!["Retry the Retirement overview later.".into()],
    }
    .into()
}

const PRODUCTS: &str = r#"query RetirementProducts($personId: ID!) {
  productList(personId: $personId) {
    single(productTypes: [STANDARD_RETIREMENT, SELF_DIRECTED_RETIREMENT]) {
      id
      type
      configuration
      name
      state
      accountOpeningStatus
      productOffering { displayName }
    }
  }
}"#;

const OVERVIEW: &str = r#"query RetirementOverview($productId: ID!) {
  product(id: $productId) {
    id
    __typename
    configuration
    state
    accountOpeningStatus
    ... on StandardRetirementProduct {
      performance {
        summary {
          currency
          valuation
          timestampUtc { time }
          returnsOverTime { timeframe absoluteReturn relativeReturn }
        }
      }
      inventory {
        totalValuation
        currency
        timestampUtc { time }
      }
      cashPosition {
        buyingPower { cashBalance }
      }
      withdrawalPlan { phase payoutStart payoutEnd }
      assetAllocation {
        allocationStrategy
        glidePath { monthsBeforeRetirement equityPercentage }
      }
    }
    ... on SelfDirectedRetirementProduct {
      performance {
        summary {
          currency
          valuation
          timestampUtc { time }
          returnsOverTime { timeframe absoluteReturn relativeReturn }
        }
      }
      inventory {
        totalValuation
        currency
        timestampUtc { time }
      }
      cashPosition {
        buyingPower { cashBalance cashAvailableToInvest }
      }
      withdrawalPlan { phase payoutStart payoutEnd }
    }
  }
}"#;

pub(crate) fn execute(
    Command::Overview { product_id, .. }: Command,
    config: &AppConfig,
    sessions: &mut SessionManager,
) -> Result<Value> {
    let env = resolve_active_env(sessions)?;
    let cfg = crate::channel::current_env_config();
    let dpop = crate::channel::current_dpop_runtime_options(config);
    let mut loaded = load_active_session(sessions, env, &cfg, &dpop)?;
    let access = loaded.access_context;
    let variables = json!({"personId": loaded.session.person_id});
    let products = execute_with_refresh_retry(
        sessions,
        env,
        &cfg,
        &mut loaded.session,
        access,
        &dpop,
        |token| {
            execute_graphql(
                &cfg.graphql_url,
                token,
                PRODUCTS,
                &variables,
                Some("RetirementProducts"),
                access,
                &dpop,
            )
        },
    )?;
    let account = match select(&products, product_id.as_deref())? {
        Selection::Respond(response) => return Ok(response),
        Selection::Open(account) => account,
    };
    let variables = json!({"productId": account["product_id"]});
    let (data, warnings) = execute_with_refresh_retry(
        sessions,
        env,
        &cfg,
        &mut loaded.session,
        access,
        &dpop,
        |token| {
            execute_graphql_partial_read(
                &cfg.graphql_url,
                token,
                OVERVIEW,
                &variables,
                "RetirementOverview",
                access,
                &dpop,
                partial::recover,
            )
        },
    )?;
    details::project(&data, &account, warnings)
}

fn eligible_state(state: &str) -> bool {
    matches!(
        state,
        "CREATION_REQUESTED"
            | "CREATED"
            | "PRE_CONTRACTUAL_EMAIL_SENT"
            | "DECLARATION_OF_INTENT_ACCEPTED"
            | "SENT_TO_BANK"
            | "ADDED_TO_BANK"
            | "FUNDED"
            | "INVESTED"
            | "CANCELLATION_REQUESTED"
    )
}

enum Selection {
    Respond(Value),
    Open(Value),
}

fn select(data: &Value, requested: Option<&str>) -> Result<Selection> {
    let products = data
        .pointer("/productList/single")
        .and_then(Value::as_array)
        .ok_or_else(|| invalid("productList.single"))?;
    let mut ids = HashSet::new();
    let mut choices = Vec::new();
    for item in products {
        let id = item["id"]
            .as_str()
            .filter(|id| !id.is_empty() && id.trim() == *id)
            .ok_or_else(|| invalid("product ID"))?;
        if !ids.insert(id) {
            return Err(invalid("duplicate product ID"));
        }
        let configuration = item["configuration"]
            .as_str()
            .ok_or_else(|| invalid("configuration"))?;
        let kind = item["type"]
            .as_str()
            .filter(|kind| !kind.is_empty())
            .ok_or_else(|| invalid("product type"))?;
        let nullable_label = |value: Option<&Value>| match value {
            Some(Value::Null | Value::String(_)) => Ok(()),
            _ => Err(invalid("account label")),
        };
        nullable_label(item.get("name"))?;
        if !matches!(item.get("productOffering"), Some(Value::Null)) {
            nullable_label(item["productOffering"].get("displayName"))?;
        }
        if !matches!(
            item["accountOpeningStatus"].as_str(),
            Some("PENDING_ACCOUNT_OPENING" | "ACCOUNT_OPENED")
        ) {
            return Err(invalid("account opening status"));
        }
        match item["state"].as_str() {
            Some(
                "ABANDONED" | "CANCELLED_BY_USER" | "FULLY_CANCELLED" | "CANCELLATION_FINISHED",
            ) => continue,
            Some(state) if eligible_state(state) => (),
            _ => return Err(invalid("account state")),
        }
        let fallback = match (configuration, kind) {
            ("SINGLE", "STANDARD_RETIREMENT") => "Standard Retirement",
            ("SINGLE", "SELF_DIRECTED_RETIREMENT") => "Self-Directed Retirement",
            _ => continue,
        };
        let label = [&item["name"], &item["productOffering"]["displayName"]]
            .into_iter()
            .filter_map(Value::as_str)
            .map(str::trim)
            .find(|label| !label.is_empty())
            .unwrap_or(fallback);
        choices.push(
            json!({"product_id": id, "display_name":label, "product_type":item["type"],
            "account_opening_status":item["accountOpeningStatus"]}),
        );
    }
    if choices.is_empty() {
        return Ok(Selection::Respond(json!({"status":"no_retirement_account",
            "message":"You have no personal Retirement account available to view."})));
    }
    let selected = match requested {
        Some(id) => choices.iter().position(|a| a["product_id"] == id),
        None => (choices.len() == 1).then_some(0),
    };
    let Some(index) = selected else {
        let message = if requested.is_some() {
            "That Retirement account is unavailable. Choose one of the accounts shown."
        } else {
            "Choose a Retirement account."
        };
        return Ok(Selection::Respond(
            json!({"status":"select_account", "message":message,"accounts":choices}),
        ));
    };
    let account = choices.swap_remove(index);
    if account["account_opening_status"] == "PENDING_ACCOUNT_OPENING" {
        return Ok(Selection::Respond(
            json!({"status":"account_opening", "account":account,
            "message":"Your Retirement account is still being opened."}),
        ));
    }
    Ok(Selection::Open(account))
}
