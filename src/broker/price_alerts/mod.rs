//! Price-alert ID lookup and in-place mutations for security and crypto alerts.

use anyhow::{Result, anyhow, bail};
use clap::Args;
use serde_json::{Value, json};

use crate::active_session::{load_active_session, resolve_active_env};
use crate::broker::portfolios::resolve_broker_ids;
use crate::broker_projections::{
    project_broker_crypto_price_alerts_response, project_broker_price_alerts_response,
    project_broker_remove_crypto_price_alert_response, project_broker_remove_price_alert_response,
};
use crate::broker_queries::{
    BROKER_CRYPTO_PRICE_ALERTS_QUERY, BROKER_PRICE_ALERTS_QUERY,
    BROKER_REMOVE_CRYPTO_PRICE_ALERT_MUTATION, BROKER_REMOVE_PRICE_ALERT_MUTATION, BrokerInput,
    broker_crypto_price_alerts_variables, broker_price_alerts_variables,
    broker_remove_price_alert_variables, normalize_positive_decimal,
};
use crate::broker_shared::{broker_result_envelope, validated_broker_input};
use crate::config::{AppConfig, EnvConfig, TargetEnv};
use crate::graphql::execute_graphql;
use crate::identity::session_refresh::execute_with_refresh_retry;
use crate::session::{Session, SessionManager};

#[derive(Debug, Args)]
pub struct BrokerPriceAlertUpdateArgs {
    #[arg(long, help = "Portfolio id override")]
    pub portfolio_id: Option<String>,

    #[arg(long, help = "Price alert id")]
    pub alert_id: String,

    #[arg(long, help = "Alert trigger price (positive decimal; always required)")]
    pub price: String,

    #[arg(long, help = "Print compact JSON")]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct BrokerPriceAlertRemoveArgs {
    #[arg(long, help = "Portfolio id override")]
    pub portfolio_id: Option<String>,

    #[arg(long, help = "Price alert id")]
    pub alert_id: String,

    #[arg(long, help = "Print compact JSON")]
    pub json: bool,
}

const BROKER_UPDATE_PRICE_ALERT_MUTATION: &str = r#"
mutation BrokerUpdatePriceAlert($portfolioId: ID!, $input: UpdatePriceAlertInput!) {
  updatePriceAlert(portfolioId: $portfolioId, input: $input) {
    id
  }
}
"#;

const BROKER_UPDATE_CRYPTO_PRICE_ALERT_MUTATION: &str = r#"
mutation BrokerUpdateCryptoPriceAlert($portfolioId: ID!, $input: UpdateCryptoPriceAlertInput!) {
  updateCryptoPriceAlert(portfolioId: $portfolioId, input: $input) {
    id
  }
}
"#;

pub(crate) fn execute_broker_price_alert_update(
    args: BrokerPriceAlertUpdateArgs,
    config: &AppConfig,
    session_manager: &mut SessionManager,
) -> Result<Value> {
    let dpop_options = crate::channel::current_dpop_runtime_options(config);
    let dpop_options = &dpop_options;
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
        args.portfolio_id.as_deref(),
    )?;
    let input = validated_broker_input(&ids, false)?;
    let price = normalize_positive_decimal(&args.price)?;
    let requested_alert_id = args.alert_id.trim();
    let resolved = lookup_price_alert_by_id(
        session_manager,
        env,
        &env_cfg,
        &mut session,
        access_context,
        dpop_options,
        &input,
        requested_alert_id,
    )?;
    let (query, operation, field, kind, instrument_field, instrument_value) = match &resolved {
        ResolvedPriceAlert::Security { isin, .. } => (
            BROKER_UPDATE_PRICE_ALERT_MUTATION,
            "BrokerUpdatePriceAlert",
            "updatePriceAlert",
            "security",
            "isin",
            isin,
        ),
        ResolvedPriceAlert::Crypto { ticker, .. } => (
            BROKER_UPDATE_CRYPTO_PRICE_ALERT_MUTATION,
            "BrokerUpdateCryptoPriceAlert",
            "updateCryptoPriceAlert",
            "crypto",
            "ticker",
            ticker,
        ),
    };
    let variables = json!({
        "portfolioId": ids.portfolio_id,
        "input": {"id": requested_alert_id, "price": price},
    });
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
                query,
                &variables,
                Some(operation),
                access_context,
                dpop_options,
            )
        },
    )?;
    // The mutation returns the portfolio, so its id is not the alert id.
    response
        .get(field)
        .and_then(|value| value.get("id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .ok_or_else(|| anyhow!("Broker response invalid: missing {field}.id"))?;
    Ok(broker_result_envelope(
        &ids,
        json!({
            "action": "update",
            "kind": kind,
            "alert_id": requested_alert_id,
            instrument_field: instrument_value,
            "price": price,
            "updated": true,
        }),
    ))
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ResolvedPriceAlert {
    Security { alert_id: String, isin: String },
    Crypto { alert_id: String, ticker: String },
}

pub(crate) fn execute_broker_price_alert_remove(
    args: BrokerPriceAlertRemoveArgs,
    config: &AppConfig,
    session_manager: &mut SessionManager,
) -> Result<Value> {
    let dpop_options = crate::channel::current_dpop_runtime_options(config);
    let dpop_options = &dpop_options;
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
        args.portfolio_id.as_deref(),
    )?;
    let input = validated_broker_input(&ids, false)?;
    let requested_alert_id = args.alert_id.trim().to_string();

    let resolved = lookup_price_alert_by_id(
        session_manager,
        env,
        &env_cfg,
        &mut session,
        access_context,
        dpop_options,
        &input,
        requested_alert_id.as_str(),
    )?;

    let projected = match resolved {
        ResolvedPriceAlert::Security { alert_id, isin } => {
            let variables = broker_remove_price_alert_variables(&ids.portfolio_id, &alert_id)?;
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
                        BROKER_REMOVE_PRICE_ALERT_MUTATION,
                        &variables,
                        Some("BrokerRemovePriceAlert"),
                        access_context,
                        dpop_options,
                    )
                },
            )?;
            project_broker_remove_price_alert_response(&alert_id, &isin, &response)?
        }
        ResolvedPriceAlert::Crypto { alert_id, ticker } => {
            let variables = broker_remove_price_alert_variables(&ids.portfolio_id, &alert_id)?;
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
                        BROKER_REMOVE_CRYPTO_PRICE_ALERT_MUTATION,
                        &variables,
                        Some("BrokerRemoveCryptoPriceAlert"),
                        access_context,
                        dpop_options,
                    )
                },
            )?;
            project_broker_remove_crypto_price_alert_response(&alert_id, &ticker, &response)?
        }
    };

    Ok(json!({
        "account_id": ids.account_id,
        "portfolio_id": ids.portfolio_id,
        "resolution": {
            "account": ids.account_source,
            "portfolio": ids.portfolio_source,
        },
        "result": projected,
    }))
}

#[allow(clippy::too_many_arguments)]
fn lookup_price_alert_by_id(
    session_manager: &mut SessionManager,
    env: TargetEnv,
    env_cfg: &EnvConfig,
    session: &mut Session,
    access_context: crate::graphql::GraphqlAccessContext,
    dpop_options: &crate::platform::dpop::DpopRuntimeOptions,
    input: &BrokerInput,
    requested_alert_id: &str,
) -> Result<ResolvedPriceAlert> {
    let requested_alert_id = requested_alert_id.trim();
    if requested_alert_id.is_empty() {
        bail!("Broker input invalid: field 'alert_id' must be a non-empty string");
    }

    let security_variables = broker_price_alerts_variables(input, false)?;
    let security_response = execute_with_refresh_retry(
        session_manager,
        env,
        env_cfg,
        session,
        access_context,
        dpop_options,
        |token| {
            execute_graphql(
                &env_cfg.graphql_url,
                token,
                BROKER_PRICE_ALERTS_QUERY,
                &security_variables,
                Some("BrokerPriceAlerts"),
                access_context,
                dpop_options,
            )
        },
    )?;
    let security_projected =
        project_broker_security_price_alerts_response(input, &security_response)?;

    let security_items = security_projected
        .get("items")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            anyhow!("Broker response invalid: missing projected security price-alert items")
        })?
        .to_vec();

    resolve_price_alert_lookup_with_crypto_loader(requested_alert_id, &security_items, || {
        let crypto_variables = broker_crypto_price_alerts_variables(input)?;
        let crypto_response = execute_with_refresh_retry(
            session_manager,
            env,
            env_cfg,
            session,
            access_context,
            dpop_options,
            |token| {
                execute_graphql(
                    &env_cfg.graphql_url,
                    token,
                    BROKER_CRYPTO_PRICE_ALERTS_QUERY,
                    &crypto_variables,
                    Some("BrokerCryptoPriceAlerts"),
                    access_context,
                    dpop_options,
                )
            },
        )?;
        let crypto_projected =
            project_broker_crypto_price_alerts_response(input, &crypto_response)?;
        let crypto_items = crypto_projected
            .get("items")
            .and_then(Value::as_array)
            .ok_or_else(|| {
                anyhow!("Broker response invalid: missing projected crypto price-alert items")
            })?
            .to_vec();

        Ok(crypto_items)
    })
}

fn project_broker_security_price_alerts_response(
    input: &BrokerInput,
    response: &Value,
) -> Result<Value> {
    project_broker_price_alerts_response(input, false, response)
}

fn resolve_price_alert_lookup_with_crypto_loader<F>(
    requested_alert_id: &str,
    security_items: &[Value],
    load_crypto_items: F,
) -> Result<ResolvedPriceAlert>
where
    F: FnOnce() -> Result<Vec<Value>>,
{
    let requested_alert_id = requested_alert_id.trim();
    if requested_alert_id.is_empty() {
        bail!("Broker input invalid: field 'alert_id' must be a non-empty string");
    }

    if let Some(alert) = find_security_price_alert_match(security_items, requested_alert_id)? {
        return Ok(alert);
    }

    let crypto_items = load_crypto_items()?;
    resolve_price_alert_lookup_from_items(requested_alert_id, security_items, &crypto_items)
}

fn resolve_price_alert_lookup_from_items(
    requested_alert_id: &str,
    security_items: &[Value],
    crypto_items: &[Value],
) -> Result<ResolvedPriceAlert> {
    let requested_alert_id = requested_alert_id.trim();
    if requested_alert_id.is_empty() {
        bail!("Broker input invalid: field 'alert_id' must be a non-empty string");
    }

    let security_match = find_security_price_alert_match(security_items, requested_alert_id)?;
    let crypto_match = find_crypto_price_alert_match(crypto_items, requested_alert_id)?;

    match (security_match, crypto_match) {
        (Some(_), Some(_)) => Err(anyhow!(
            "Broker response invalid: price alert '{requested_alert_id}' matched multiple alert kinds in the active portfolio"
        )),
        (Some(alert), None) => Ok(alert),
        (None, Some(alert)) => Ok(alert),
        (None, None) => bail!(
            "Broker input invalid: price alert '{requested_alert_id}' was not found in the active portfolio"
        ),
    }
}

fn find_security_price_alert_match(
    items: &[Value],
    requested_alert_id: &str,
) -> Result<Option<ResolvedPriceAlert>> {
    let mut matches = items
        .iter()
        .filter(|item| item.get("alert_id").and_then(Value::as_str) == Some(requested_alert_id));

    let first = match matches.next() {
        Some(item) => item,
        None => return Ok(None),
    };

    if matches.next().is_some() {
        return Err(anyhow!(
            "Broker response invalid: price alert '{requested_alert_id}' matched multiple security alerts in the active portfolio"
        ));
    }

    let isin = first
        .get("isin")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            anyhow!(
                "Broker response invalid: security price alert '{requested_alert_id}' is missing isin"
            )
        })?;

    Ok(Some(ResolvedPriceAlert::Security {
        alert_id: requested_alert_id.to_string(),
        isin: isin.to_string(),
    }))
}

fn find_crypto_price_alert_match(
    items: &[Value],
    requested_alert_id: &str,
) -> Result<Option<ResolvedPriceAlert>> {
    let mut matches = items
        .iter()
        .filter(|item| item.get("alert_id").and_then(Value::as_str) == Some(requested_alert_id));

    let first = match matches.next() {
        Some(item) => item,
        None => return Ok(None),
    };

    if matches.next().is_some() {
        return Err(anyhow!(
            "Broker response invalid: price alert '{requested_alert_id}' matched multiple crypto alerts in the active portfolio"
        ));
    }

    let ticker = first
        .get("ticker")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            anyhow!(
                "Broker response invalid: crypto price alert '{requested_alert_id}' is missing ticker"
            )
        })?;

    Ok(Some(ResolvedPriceAlert::Crypto {
        alert_id: requested_alert_id.to_string(),
        ticker: ticker.to_string(),
    }))
}

#[cfg(test)]
mod tests;
