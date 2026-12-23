//! Portfolio-aware quotes with authoritative instrument existence checks.

use anyhow::{Result, anyhow};
use serde_json::{Value, json};

use crate::active_session::{load_active_session, resolve_active_env};
use crate::broker::portfolios::resolve_broker_ids;
use crate::broker_queries::{
    BrokerInput, broker_holdings_variables, normalize_broker_isin, timestamp_value_or_null,
};
use crate::broker_shared::{broker_result_envelope, validated_broker_input};
use crate::config::AppConfig;
use crate::diagnostic::Diagnostic;
use crate::graphql::execute_graphql;
use crate::identity::session_refresh::execute_with_refresh_retry;
use crate::session::SessionManager;

pub(crate) const BROKER_QUOTE_QUERY: &str = r#"
query BrokerQuote(
  $accountId: ID!
  $portfolioId: ID!
  $isin: ID!
  $includeYearToDate: Boolean!
  $quoteSource: MarketDataSource!
) {
  financialInstrument(isin: $isin) {
    isin
  }
  account(id: $accountId) {
    brokerPortfolio(id: $portfolioId) {
      security(isin: $isin) {
        id
        isin
        name
        type
        quoteTick(source: $quoteSource, includeYearToDate: $includeYearToDate) {
          venue
          id
          isin
          midPrice
          currency
          bidPrice
          askPrice
          isOutdated
          timestampUtc {
            time
          }
          performanceDate {
            date
          }
          performancesByTimeframe {
            timeframe
            performance
            simpleAbsoluteReturn
          }
        }
      }
    }
  }
}
"#;

pub(crate) fn broker_quote_variables(input: &BrokerInput, isin: &str) -> Result<Value> {
    let isin = normalize_broker_isin(isin, "isin")?;

    let mut vars = broker_holdings_variables(input)?
        .as_object()
        .cloned()
        .ok_or_else(|| anyhow!("Broker input invalid: variables must be an object"))?;
    vars.insert("isin".to_string(), Value::String(isin));
    Ok(Value::Object(vars))
}

pub(crate) fn execute_broker_quote(
    args: crate::cli::BrokerQuoteArgs,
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
    let input = validated_broker_input(&ids, args.include_year_to_date)?
        .with_quote_source(args.quote_source.unwrap_or_default());
    let requested_isin = normalize_broker_isin(&args.isin, "isin")?;
    let variables = broker_quote_variables(&input, &requested_isin)?;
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
                BROKER_QUOTE_QUERY,
                &variables,
                Some("BrokerQuote"),
                access_context,
                dpop_options,
            )
        },
    )?;
    let projected = project_broker_quote_response(&input, &requested_isin, &response)?;
    Ok(broker_result_envelope(&ids, projected))
}

pub(crate) fn project_broker_quote_response(
    input: &BrokerInput,
    requested_isin: &str,
    response: &Value,
) -> Result<Value> {
    let instrument = response
        .get("financialInstrument")
        .ok_or_else(|| anyhow!("Broker response invalid: missing financialInstrument"))?;
    if !instrument.is_null() {
        let actual_isin = instrument
            .get("isin")
            .and_then(Value::as_str)
            .filter(|isin| !isin.is_empty())
            .ok_or_else(|| anyhow!("Broker response invalid: invalid financialInstrument.isin"))?;
        if actual_isin != requested_isin {
            return Err(anyhow!(
                "Broker response invalid: requested isin '{requested_isin}' does not match returned financialInstrument isin '{actual_isin}'"
            ));
        }
    }

    let security = response
        .get("account")
        .and_then(|v| v.get("brokerPortfolio"))
        .and_then(|v| v.get("security"))
        .ok_or_else(|| {
            anyhow!("Broker response invalid: missing account.brokerPortfolio.security")
        })?;
    let actual_isin = security
        .get("isin")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            anyhow!("Broker response invalid: missing account.brokerPortfolio.security.isin")
        })?;
    if actual_isin != requested_isin {
        return Err(anyhow!(
            "Broker response invalid: requested isin '{requested_isin}' does not match returned security isin '{actual_isin}'"
        ));
    }

    let quote = security
        .get("quoteTick")
        .filter(|quote| quote.is_null() || quote.is_object())
        .ok_or_else(|| anyhow!("Broker response invalid: invalid or missing security.quoteTick"))?;
    crate::quote_source::validate_quote_tick(quote)
        .map_err(|message| anyhow!("Broker response invalid: {message}"))?;
    if let Some(isin) = quote.get("isin")
        && isin.as_str() != Some(requested_isin)
    {
        return Err(anyhow!(
            "Broker response invalid: quoteTick.isin does not match requested isin"
        ));
    }
    // Only an explicit null from the authoritative lookup establishes absence.
    // Validate the portfolio response first so malformed data cannot become not-found.
    if instrument.is_null() {
        return Err(Diagnostic::new(
            "broker_instrument_not_found",
            10,
            format!("Broker instrument not found: ISIN '{requested_isin}' was not found"),
            vec!["Check the ISIN and retry.".to_string()],
        )
        .into());
    }

    let mut performances = quote
        .get("performancesByTimeframe")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    performances.sort_by(|a, b| {
        let a_timeframe = a
            .get("timeframe")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let b_timeframe = b
            .get("timeframe")
            .and_then(Value::as_str)
            .unwrap_or_default();
        a_timeframe.cmp(b_timeframe)
    });
    let mapped_performances = performances
        .iter()
        .map(|entry| {
            json!({
                "timeframe": entry.get("timeframe").cloned().unwrap_or(Value::Null),
                "performance": entry.get("performance").cloned().unwrap_or(Value::Null),
                "simple_absolute_return": entry
                    .get("simpleAbsoluteReturn")
                    .cloned()
                    .unwrap_or(Value::Null),
            })
        })
        .collect::<Vec<_>>();

    Ok(json!({
        "requested_quote_source": input.quote_source().as_graphql(),
        "account_id": input.account_id_value(),
        "portfolio_id": input.portfolio_id_value(),
        "security_id": security.get("id").cloned().unwrap_or(Value::Null),
        "isin": actual_isin,
        "name": security.get("name").cloned().unwrap_or(Value::Null),
        "security_type": security.get("type").cloned().unwrap_or(Value::Null),
        "quote_tick_id": quote.get("id").cloned().unwrap_or(Value::Null),
        "quote_venue": quote.get("venue").cloned().unwrap_or(Value::Null),
        "quote_mid_price": quote.get("midPrice").cloned().unwrap_or(Value::Null),
        "quote_bid_price": quote.get("bidPrice").cloned().unwrap_or(Value::Null),
        "quote_ask_price": quote.get("askPrice").cloned().unwrap_or(Value::Null),
        "quote_currency": quote.get("currency").cloned().unwrap_or(Value::Null),
        "quote_timestamp_utc": timestamp_value_or_null(quote.get("timestampUtc")),
        "quote_is_outdated": quote.get("isOutdated").cloned().unwrap_or(Value::Null),
        "quote_performance_date": quote
            .get("performanceDate")
            .and_then(|v| v.get("date"))
            .cloned()
            .unwrap_or(Value::Null),
        "quote_performances": mapped_performances,
    }))
}

#[cfg(test)]
mod tests;
