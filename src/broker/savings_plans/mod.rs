pub(crate) mod confirmation;

use crate::active_session::{load_active_session, resolve_active_env};
use crate::broker::portfolios::resolve_broker_ids;
use crate::broker_queries::BrokerInput;
use crate::broker_shared::{broker_result_envelope, validated_broker_input};
use crate::config::AppConfig;
use crate::decimal::normalize_numeric_decimal;
use crate::graphql::execute_graphql;
use crate::identity::session_refresh::execute_with_refresh_retry;
use crate::session::SessionManager;
use anyhow::{Result, anyhow, bail};
use confirmation::begin_matching_inspection;
use serde_json::{Value, json};

pub(crate) fn execute_broker_savings_plans(
    args: crate::cli::BrokerSavingsPlansArgs,
    config: &AppConfig,
    session_manager: &mut SessionManager,
) -> Result<Value> {
    let dpop_options = crate::channel::current_dpop_runtime_options(config);
    let dpop_options = &dpop_options;
    let crate::cli::BrokerSavingsPlansArgs {
        command: _,
        portfolio_id,
        json: _,
    } = args;

    let env = resolve_active_env(session_manager)?;
    let env_cfg = crate::channel::current_env_config();
    let loaded = load_active_session(session_manager, env, &env_cfg, dpop_options)?;
    let mut session = loaded.session;
    let access_context = loaded.access_context;
    let ids = resolve_broker_ids(
        session_manager,
        env,
        &env_cfg,
        &mut session,
        access_context,
        config,
        portfolio_id.as_deref(),
    )?;
    let input = validated_broker_input(&ids, false)?;
    let variables = broker_savings_plans_variables(&input)?;
    let inspection = begin_matching_inspection(env.as_str(), &ids.account_id, &ids.portfolio_id)?;
    let response = execute_with_refresh_retry(
        session_manager,
        env,
        &env_cfg,
        &mut session,
        access_context,
        dpop_options,
        |token| {
            execute_graphql(
                &env_cfg.graphql_url,
                token,
                BROKER_SAVINGS_PLANS_QUERY,
                &variables,
                Some("BrokerSavingsPlans"),
                access_context,
                dpop_options,
            )
        },
    )?;
    let mut projected = project_broker_savings_plans_response(&input, &response)?;
    if let Some(candidate) = inspection {
        let inspection = candidate.complete()?;
        let result = projected
            .as_object_mut()
            .expect("list projection is an object");
        result.insert(
            "submission_inspection".to_string(),
            json!({
                "cleared_unknown_submission_gate": inspection.cleared_unknown_submission_gate,
                "isin": inspection.marker.isin,
                "timestamp_epoch": inspection.marker.timestamp_epoch,
                "state": inspection.marker.state,
            }),
        );
    }
    Ok(broker_result_envelope(&ids, projected))
}

pub const BROKER_SAVINGS_PLANS_QUERY: &str = r#"
query BrokerSavingsPlans($accountId: ID!, $portfolioId: ID!) {
  account(id: $accountId) {
    brokerPortfolio(id: $portfolioId) {
      totalSavingsPlanAmount
      inventory {
        items {
          isin
          name
          type
          inventory {
            savingsPlan {
              isin
              amount
              frequency
              dayOfTheMonth
              dynamizationRate
              paymentMethod
              nextExecutionDate {
                date
                epochDay
              }
            }
          }
        }
      }
      crypto {
        coins {
          ticker
          name
          savingsPlanAmount
        }
      }
    }
  }
}
"#;

pub fn broker_savings_plans_variables(input: &BrokerInput) -> Result<Value> {
    Ok(json!({
        "accountId": input.account_id_value(),
        "portfolioId": input.portfolio_id_value(),
    }))
}

pub fn project_broker_savings_plans_response(
    input: &BrokerInput,
    response: &Value,
) -> Result<Value> {
    let portfolio = response
        .get("account")
        .and_then(|v| v.get("brokerPortfolio"))
        .ok_or_else(|| anyhow!("Broker response invalid: missing account.brokerPortfolio"))?;

    let total_savings_plan_amount = portfolio
        .get("totalSavingsPlanAmount")
        .cloned()
        .unwrap_or(Value::Null);

    let security_items = portfolio
        .get("inventory")
        .and_then(|v| v.get("items"))
        .and_then(Value::as_array)
        .ok_or_else(|| {
            anyhow!("Broker response invalid: missing account.brokerPortfolio.inventory.items")
        })?;

    validate_security_savings_plan_items(security_items)?;

    let mut non_crypto_items = security_items
        .iter()
        .filter_map(|item| {
            let savings_plan = item
                .get("inventory")
                .and_then(|v| v.get("savingsPlan"))
                .filter(|v| !v.is_null())?;
            let next_execution = savings_plan
                .get("nextExecutionDate")
                .cloned()
                .unwrap_or(Value::Null);

            Some(json!({
                "kind": "security",
                "isin": item.get("isin").cloned().unwrap_or(Value::Null),
                "name": item.get("name").cloned().unwrap_or(Value::Null),
                "security_type": item.get("type").cloned().unwrap_or(Value::Null),
                "amount": savings_plan.get("amount").cloned().unwrap_or(Value::Null),
                "frequency": savings_plan.get("frequency").cloned().unwrap_or(Value::Null),
                "day_of_month": savings_plan.get("dayOfTheMonth").cloned().unwrap_or(Value::Null),
                "dynamization_rate": savings_plan.get("dynamizationRate").cloned().unwrap_or(Value::Null),
                "payment_method": savings_plan.get("paymentMethod").cloned().unwrap_or(Value::Null),
                "next_execution_date": next_execution.get("date").cloned().unwrap_or(Value::Null),
                "next_execution_epoch_day": next_execution.get("epochDay").cloned().unwrap_or(Value::Null),
            }))
        })
        .collect::<Vec<_>>();

    let crypto_coins = match portfolio.get("crypto") {
        None | Some(Value::Null) => &[][..],
        Some(crypto) => crypto
            .get("coins")
            .and_then(Value::as_array)
            .ok_or_else(|| anyhow!("Broker response invalid: crypto.coins must be an array"))?,
    };
    let mut crypto_items = crypto_coins
        .iter()
        .filter_map(|coin| project_crypto_savings_plan(coin).transpose())
        .collect::<Result<Vec<_>>>()?;

    non_crypto_items.sort_by(|a, b| {
        let a_isin = a.get("isin").and_then(Value::as_str).unwrap_or_default();
        let b_isin = b.get("isin").and_then(Value::as_str).unwrap_or_default();
        a_isin.cmp(b_isin)
    });
    crypto_items.sort_by(|a, b| {
        let a_ticker = a.get("ticker").and_then(Value::as_str).unwrap_or_default();
        let b_ticker = b.get("ticker").and_then(Value::as_str).unwrap_or_default();
        a_ticker.cmp(b_ticker)
    });

    let non_crypto_count = non_crypto_items.len();
    let crypto_count = crypto_items.len();
    let mut items = non_crypto_items;
    items.extend(crypto_items);

    Ok(json!({
        "account_id": input.account_id_value(),
        "portfolio_id": input.portfolio_id_value(),
        "total_savings_plan_amount": total_savings_plan_amount,
        "count": items.len(),
        "non_crypto_count": non_crypto_count,
        "crypto_count": crypto_count,
        "items": items,
    }))
}

fn validate_security_savings_plan_items(security_items: &[Value]) -> Result<()> {
    // A malformed element must not disappear through filter_map and turn an
    // invalid response into an apparently valid empty recovery inspection.
    for item in security_items {
        if !item.get("isin").is_some_and(Value::is_string) {
            bail!("Broker response invalid: inventory item is missing its ISIN");
        }
        let inventory = item.get("inventory").ok_or_else(|| {
            anyhow!("Broker response invalid: inventory item is missing inventory")
        })?;
        // Security.inventory and InventoryItem.savingsPlan are schema-nullable.
        if inventory.is_null() {
            continue;
        }
        let plan = inventory.get("savingsPlan").ok_or_else(|| {
            anyhow!("Broker response invalid: inventory item is missing savingsPlan")
        })?;
        if plan.is_null() {
            continue;
        }
        if !plan.is_object() {
            bail!("Broker response invalid: savingsPlan must be an object or null");
        }
        is_non_zero_savings_plan_amount(&plan["amount"])?;
    }

    Ok(())
}

fn project_crypto_savings_plan(coin: &Value) -> Result<Option<Value>> {
    if !coin.get("ticker").is_some_and(Value::is_string) {
        bail!("Broker response invalid: malformed crypto savings-plan item");
    }
    let amount = &coin["savingsPlanAmount"];
    if !is_non_zero_savings_plan_amount(amount)? {
        return Ok(None);
    }
    Ok(Some(json!({
        "kind": "crypto",
        "ticker": coin["ticker"],
        "name": coin.get("name").cloned().unwrap_or(Value::Null),
        "amount": amount,
    })))
}

fn is_non_zero_savings_plan_amount(amount: &Value) -> Result<bool> {
    let normalized = match amount {
        Value::Number(number) => normalize_numeric_decimal(&number.to_string()),
        Value::String(raw) => normalize_numeric_decimal(raw.trim()),
        _ => None,
    }
    .filter(|normalized| !normalized.starts_with('-'))
    .ok_or_else(|| {
        anyhow!("Broker response invalid: savings-plan amount must be a non-negative decimal")
    })?;
    Ok(normalized != "0")
}

#[cfg(test)]
mod tests;
