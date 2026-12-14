use crate::broker::portfolios::project_accessible_broker_portfolios_response;
use crate::broker::transactions::{
    BROKER_TRANSACTIONS_QUERY, broker_transactions_variables_from_normalized,
    normalize_broker_transactions_query_input, project_broker_transactions_response,
};
use anyhow::{Result, anyhow};
use serde_json::{Value, json};

use crate::active_session::load_active_session;
use crate::active_session::resolve_active_env;
use crate::broker_projections::project_broker_portfolio_chart_response;
use crate::broker_queries::{
    BROKER_LATEST_STOP_PRICE_QUERY, BROKER_PORTFOLIO_CHART_QUERY, BrokerChartTarget,
    broker_portfolio_chart_variables, normalize_broker_chart_target,
};
use crate::broker_shared::{
    broker_result_envelope, fingerprint_payload_for_transactions_input, resolve_broker_ids,
    validated_broker_input,
};
use crate::config::AppConfig;
use crate::graphql::execute_graphql;
use crate::helpers::{
    BROKER_CHART_QUERY, BROKER_DERIVATIVES_SEARCH_QUERY, BROKER_HOLDINGS_QUERY,
    BROKER_LIMITS_QUERY, BROKER_ORDER_VENUES_QUERY, BROKER_OVERVIEW_QUERY,
    BROKER_PRICE_ALERTS_QUERY, BROKER_QUOTE_QUERY, BROKER_SAVINGS_PLANS_QUERY, BROKER_SEARCH_QUERY,
    BROKER_SECURITY_NEWS_QUERY, BROKER_TRANSACTION_DETAILS_QUERY, BROKER_WATCHLIST_QUERY,
    broker_chart_variables, broker_derivatives_search_variables, broker_holdings_variables,
    broker_limits_variables, broker_order_venues_variables, broker_overview_variables,
    broker_price_alerts_variables, broker_quote_variables, broker_savings_plans_variables,
    broker_search_variables, broker_transaction_details_variables, broker_watchlist_variables,
    normalize_broker_derivatives_search_query_input, project_broker_cash_breakdown_response,
    project_broker_chart_response, project_broker_derivatives_search_response,
    project_broker_holdings_response, project_broker_order_venues_response,
    project_broker_overview_response, project_broker_price_alerts_response,
    project_broker_quote_response, project_broker_savings_plans_response,
    project_broker_search_response, project_broker_security_news_response,
    project_broker_transaction_details_response, project_broker_watchlist_response,
};
use crate::identity::session_refresh::execute_with_refresh_retry;
use crate::payload_fingerprint::checksum_for_payload;
use crate::savings_plan_confirmation::inspect_and_clear_matching;
use crate::session::SessionManager;

pub(crate) fn execute_broker_portfolios(
    _args: crate::cli::BrokerPortfoliosArgs,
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
    let account_id = session.person_id.trim().to_string();
    if account_id.is_empty() {
        return Err(anyhow!(
            "Broker context invalid: session person id must be a non-empty string"
        ));
    }
    let variables = json!({ "id": account_id });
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
                crate::broker::portfolios::RESOLVE_BROKER_IDS_QUERY,
                &variables,
                Some("ResolveBrokerIds"),
                access_context,
                dpop_options,
            )
        },
    )?;

    project_accessible_broker_portfolios_response(&response)
}

pub(crate) fn execute_broker_overview(
    args: crate::cli::BrokerOverviewArgs,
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
        dpop_options,
        args.portfolio_id.as_deref(),
    )?;
    let input = validated_broker_input(&ids, args.include_year_to_date)?;
    let variables = broker_overview_variables(&input)?;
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
                BROKER_OVERVIEW_QUERY,
                &variables,
                Some("BrokerOverview"),
                access_context,
                dpop_options,
            )
        },
    )?;
    let projected = project_broker_overview_response(&input, &response)?;
    Ok(broker_result_envelope(&ids, projected))
}

pub(crate) fn execute_broker_transactions(
    args: crate::cli::BrokerTransactionsArgs,
    config: &AppConfig,
    session_manager: &mut SessionManager,
) -> Result<Value> {
    let normalized_query = normalize_broker_transactions_query_input(
        args.page_size,
        args.cursor.as_deref(),
        args.crypto_cursor.as_deref(),
        &args.type_filter,
        &args.status,
        args.search_term.as_deref(),
        args.from_time.as_deref(),
        args.to_time.as_deref(),
        args.isin.as_deref(),
        args.crypto_ticker.as_deref(),
        args.include_reinvestment_subtypes,
    )?;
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
        dpop_options,
        args.portfolio_id.as_deref(),
    )?;
    let input = validated_broker_input(&ids, false)?;
    let variables = broker_transactions_variables_from_normalized(&input, &normalized_query);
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
                BROKER_TRANSACTIONS_QUERY,
                &variables,
                Some("BrokerTransactions"),
                access_context,
                dpop_options,
            )
        },
    )?;
    let mut projected = project_broker_transactions_response(&input, &response, &normalized_query)?;

    let normalized_input = variables.get("brokerInput").cloned().unwrap_or(Value::Null);
    let normalized_crypto_input = variables.get("cryptoInput").cloned().unwrap_or(Value::Null);
    let fingerprint_payload = fingerprint_payload_for_transactions_input(&normalized_input);
    let input_fingerprint = checksum_for_payload(&fingerprint_payload);
    let crypto_fingerprint_payload =
        fingerprint_payload_for_transactions_input(&normalized_crypto_input);
    let crypto_input_fingerprint = checksum_for_payload(&crypto_fingerprint_payload);
    if let Some(result) = projected.as_object_mut() {
        result.insert("input".to_string(), normalized_input);
        result.insert(
            "input_fingerprint".to_string(),
            Value::String(input_fingerprint),
        );
        result.insert("crypto_input".to_string(), normalized_crypto_input);
        result.insert(
            "crypto_input_fingerprint".to_string(),
            Value::String(crypto_input_fingerprint),
        );
    }

    Ok(broker_result_envelope(&ids, projected))
}

pub(crate) fn execute_broker_transaction_details(
    args: crate::cli::BrokerTransactionDetailsArgs,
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
        dpop_options,
        args.portfolio_id.as_deref(),
    )?;
    let input = validated_broker_input(&ids, false)?;
    let variables = broker_transaction_details_variables(&input, &args.transaction_id)?;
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
                BROKER_TRANSACTION_DETAILS_QUERY,
                &variables,
                Some("BrokerTransactionDetails"),
                access_context,
                dpop_options,
            )
        },
    )?;
    let mut projected = project_broker_transaction_details_response(&input, &response)?;
    let now_millis = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    if trailing_stop_needs_refresh(&projected, now_millis) {
        let variables = json!({
            "personId": ids.account_id,
            "portfolioId": ids.portfolio_id,
            "transactionReference": projected["transaction_reference"],
        });
        let latest = execute_with_refresh_retry(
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
                    BROKER_LATEST_STOP_PRICE_QUERY,
                    &variables,
                    Some("latestStopPrice"),
                    access_context,
                    dpop_options,
                )
            },
        );
        apply_latest_stop_price(&mut projected, latest.as_ref().ok());
    }
    Ok(broker_result_envelope(&ids, projected))
}

fn trailing_stop_needs_refresh(projected: &Value, now_millis: u128) -> bool {
    projected["is_pending"] == true
        && projected["transaction_reference"]
            .as_str()
            .is_some_and(|v| !v.trim().is_empty())
        && projected
            .pointer("/security_trade/trailing_stop_info/latest_stop_price_epoch_millisecond")
            .and_then(Value::as_u64)
            .is_some_and(|epoch| now_millis.saturating_sub(u128::from(epoch)) > 30_000)
}

fn apply_latest_stop_price(projected: &mut Value, response: Option<&Value>) {
    let trailing = &mut projected["security_trade"]["trailing_stop_info"];
    trailing["refresh_status"] = json!("unavailable");
    let Some(latest) = response.and_then(|v| v.pointer("/account/brokerPortfolio/latestStopPrice"))
    else {
        return;
    };
    let valid_price = latest["stopPrice"]
        .as_f64()
        .or_else(|| latest["stopPrice"].as_str()?.parse().ok())
        .is_some_and(|v: f64| v.is_finite() && v > 0.0);
    let timestamp = &latest["latestStopPriceTimestamp"];
    if !valid_price
        || timestamp["epochMillisecond"].as_u64().is_none()
        || timestamp["time"].as_str().is_none()
    {
        return;
    }
    if timestamp["epochMillisecond"].as_u64()
        < trailing["latest_stop_price_epoch_millisecond"].as_u64()
    {
        return;
    }
    trailing["stop_price"] = latest["stopPrice"].clone();
    trailing["stop_price_source"] = json!("latest_available");
    trailing["refresh_status"] = json!("refreshed");
    trailing["latest_stop_price_timestamp"] = timestamp["time"].clone();
    trailing["latest_stop_price_epoch_second"] = timestamp["epochSecond"].clone();
    trailing["latest_stop_price_epoch_millisecond"] = timestamp["epochMillisecond"].clone();
}

pub(crate) fn execute_broker_holdings(
    args: crate::cli::BrokerHoldingsArgs,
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
        dpop_options,
        args.portfolio_id.as_deref(),
    )?;
    let input = validated_broker_input(&ids, args.include_year_to_date)?
        .with_quote_source(args.quote_source.unwrap_or_default());
    let variables = broker_holdings_variables(&input)?;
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
                BROKER_HOLDINGS_QUERY,
                &variables,
                Some("BrokerHoldings"),
                access_context,
                dpop_options,
            )
        },
    )?;
    let projected = project_broker_holdings_response(&input, &response)?;
    Ok(broker_result_envelope(&ids, projected))
}

pub(crate) fn execute_broker_order_venues(
    args: crate::cli::BrokerOrderVenuesArgs,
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
        dpop_options,
        args.portfolio_id.as_deref(),
    )?;
    let variables = broker_order_venues_variables(&ids.portfolio_id)?;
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
                BROKER_ORDER_VENUES_QUERY,
                &variables,
                Some("BrokerOrderVenues"),
                access_context,
                dpop_options,
            )
        },
    )?;
    let projected = project_broker_order_venues_response(&response)?;
    Ok(broker_result_envelope(&ids, projected))
}

pub(crate) fn execute_broker_watchlist(
    args: crate::cli::BrokerWatchlistArgs,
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
        dpop_options,
        args.portfolio_id.as_deref(),
    )?;
    let input = validated_broker_input(&ids, args.include_year_to_date)?
        .with_quote_source(args.quote_source.unwrap_or_default());
    let variables = broker_watchlist_variables(&input)?;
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
                BROKER_WATCHLIST_QUERY,
                &variables,
                Some("BrokerWatchlist"),
                access_context,
                dpop_options,
            )
        },
    )?;
    let projected = project_broker_watchlist_response(&input, &response)?;
    Ok(broker_result_envelope(&ids, projected))
}

pub(crate) fn execute_broker_search(
    args: crate::cli::BrokerSearchArgs,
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
        dpop_options,
        args.portfolio_id.as_deref(),
    )?;
    let input = validated_broker_input(&ids, args.include_year_to_date)?;
    let query = args.query.trim();
    let variables = broker_search_variables(&input, query)?;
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
                BROKER_SEARCH_QUERY,
                &variables,
                Some("BrokerSecuritySearch"),
                access_context,
                dpop_options,
            )
        },
    )?;
    let projected = project_broker_search_response(&input, query, &response)?;
    Ok(broker_result_envelope(&ids, projected))
}

pub(crate) fn execute_broker_derivatives_search(
    args: crate::cli::BrokerDerivativesSearchArgs,
    config: &AppConfig,
    session_manager: &mut SessionManager,
) -> Result<Value> {
    let normalized_query = normalize_broker_derivatives_search_query_input(&args)?;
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
        dpop_options,
        args.portfolio_id.as_deref(),
    )?;
    let input = validated_broker_input(&ids, false)?;
    let variables = broker_derivatives_search_variables(&input, &normalized_query)?;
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
                BROKER_DERIVATIVES_SEARCH_QUERY,
                &variables,
                Some("BrokerDerivativesSearch"),
                access_context,
                dpop_options,
            )
        },
    )?;
    let projected =
        project_broker_derivatives_search_response(&input, &normalized_query, &response)?;
    Ok(broker_result_envelope(&ids, projected))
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
        dpop_options,
        args.portfolio_id.as_deref(),
    )?;
    let input = validated_broker_input(&ids, args.include_year_to_date)?
        .with_quote_source(args.quote_source.unwrap_or_default());
    let requested_isin = args.isin.trim().to_string();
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

pub(crate) fn execute_broker_chart(
    args: crate::cli::BrokerChartArgs,
    config: &AppConfig,
    session_manager: &mut SessionManager,
) -> Result<Value> {
    let target = normalize_broker_chart_target(args.isin.as_deref(), args.portfolio_id.as_deref())?;
    let dpop_options = crate::channel::current_dpop_runtime_options(config);
    let dpop_options = &dpop_options;
    let env = resolve_active_env(session_manager)?;
    let env_cfg = crate::channel::current_env_config();
    let loaded = load_active_session(session_manager, env, &env_cfg, dpop_options)?;
    let mut session = loaded.session;
    let access_context = loaded.access_context;
    let requested_timeframe = args.timeframe;
    let execute_chart = |manager: &mut SessionManager,
                         session: &mut crate::session::Session,
                         query: &str,
                         variables: &Value,
                         operation: &str| {
        execute_with_refresh_retry(
            manager,
            env,
            &env_cfg,
            session,
            access_context,
            dpop_options,
            |token| {
                execute_graphql(
                    &env_cfg.graphql_url,
                    token,
                    query,
                    variables,
                    Some(operation),
                    access_context,
                    dpop_options,
                )
            },
        )
    };
    match target {
        BrokerChartTarget::Security { isin } => {
            let variables = broker_chart_variables(&isin, requested_timeframe)?;
            let response = execute_chart(
                session_manager,
                &mut session,
                BROKER_CHART_QUERY,
                &variables,
                "BrokerChart",
            )?;
            project_broker_chart_response(&isin, requested_timeframe, &response)
        }
        BrokerChartTarget::Portfolio { portfolio_id } => {
            let ids = resolve_broker_ids(
                session_manager,
                env,
                &env_cfg,
                &mut session,
                access_context,
                dpop_options,
                portfolio_id.as_deref(),
            )?;
            let input = validated_broker_input(&ids, true)?;
            let variables = broker_portfolio_chart_variables(&input);
            let response = execute_chart(
                session_manager,
                &mut session,
                BROKER_PORTFOLIO_CHART_QUERY,
                &variables,
                "BrokerPortfolioChart",
            )?;
            let projected =
                project_broker_portfolio_chart_response(&input, requested_timeframe, &response)?;
            Ok(broker_result_envelope(&ids, projected))
        }
    }
}

pub(crate) fn execute_broker_security_news(
    args: crate::cli::BrokerSecurityNewsArgs,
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
    let locale = args
        .locale
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .unwrap_or("en_DE")
        .to_string();
    let isin = args.isin.trim().to_string();
    let variables = json!({
        "isin": isin,
        "locale": locale,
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
                BROKER_SECURITY_NEWS_QUERY,
                &variables,
                Some("BrokerSecurityNews"),
                access_context,
                dpop_options,
            )
        },
    )?;
    project_broker_security_news_response(&isin, &locale, &response)
}

pub(crate) fn execute_broker_price_alerts(
    args: crate::cli::BrokerPriceAlertsArgs,
    config: &AppConfig,
    session_manager: &mut SessionManager,
) -> Result<Value> {
    let dpop_options = crate::channel::current_dpop_runtime_options(config);
    let dpop_options = &dpop_options;
    let crate::cli::BrokerPriceAlertsArgs {
        command: _,
        portfolio_id,
        active_only,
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
        dpop_options,
        portfolio_id.as_deref(),
    )?;
    let input = validated_broker_input(&ids, false)?;
    let variables = broker_price_alerts_variables(&input, active_only)?;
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
                BROKER_PRICE_ALERTS_QUERY,
                &variables,
                Some("BrokerPriceAlerts"),
                access_context,
                dpop_options,
            )
        },
    )?;
    let projected = project_broker_price_alerts_response(&input, active_only, &response)?;
    Ok(broker_result_envelope(&ids, projected))
}

pub(crate) fn execute_broker_cash_breakdown(
    args: crate::cli::BrokerCashBreakdownArgs,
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
        dpop_options,
        args.portfolio_id.as_deref(),
    )?;
    let input = validated_broker_input(&ids, false)?;
    let variables = broker_limits_variables(&input)?;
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
                BROKER_LIMITS_QUERY,
                &variables,
                Some("BrokerLimits"),
                access_context,
                dpop_options,
            )
        },
    )?;
    let projected = project_broker_cash_breakdown_response(&input, &response)?;
    Ok(broker_result_envelope(&ids, projected))
}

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
        dpop_options,
        portfolio_id.as_deref(),
    )?;
    let input = validated_broker_input(&ids, false)?;
    let variables = broker_savings_plans_variables(&input)?;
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
    if let Some(inspection) =
        inspect_and_clear_matching(env.as_str(), &ids.account_id, &ids.portfolio_id)?
        && let Some(result) = projected.as_object_mut()
    {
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

#[cfg(test)]
mod tests {
    use super::*;
    use mockito::{Matcher, Server};

    use crate::broker::http_test_support::*;
    use crate::cli::{
        BrokerCashBreakdownArgs, BrokerChartArgs, BrokerChartTimeframe, BrokerDerivativeIssuer,
        BrokerDerivativeKnockoutSubcategory, BrokerDerivativeSortField, BrokerDerivativeSortOrder,
        BrokerDerivativeStrategy, BrokerDerivativeType, BrokerDerivativesSearchArgs,
        BrokerOrderVenuesArgs, BrokerOverviewArgs, BrokerPortfoliosArgs, BrokerQuoteArgs,
        BrokerSearchArgs, BrokerTransactionDetailsArgs, BrokerTransactionsArgs,
    };
    use crate::machine::classify_error;

    fn sample_overview_args() -> BrokerOverviewArgs {
        BrokerOverviewArgs {
            portfolio_id: None,
            include_year_to_date: true,
            json: true,
        }
    }

    fn sample_order_venues_args() -> BrokerOrderVenuesArgs {
        BrokerOrderVenuesArgs {
            portfolio_id: Some("portfolio-1".to_string()),
            json: true,
        }
    }

    fn sample_portfolios_args() -> BrokerPortfoliosArgs {
        BrokerPortfoliosArgs { json: true }
    }

    fn sample_search_args() -> BrokerSearchArgs {
        BrokerSearchArgs {
            query: "tesla".to_string(),
            portfolio_id: Some("portfolio-1".to_string()),
            include_year_to_date: true,
            json: true,
        }
    }

    fn sample_cash_breakdown_args() -> BrokerCashBreakdownArgs {
        BrokerCashBreakdownArgs {
            portfolio_id: Some("portfolio-1".to_string()),
            json: true,
        }
    }

    fn sample_derivatives_search_args() -> BrokerDerivativesSearchArgs {
        BrokerDerivativesSearchArgs {
            portfolio_id: Some("portfolio-1".to_string()),
            underlying: "US0378331005".to_string(),
            derivative_type: BrokerDerivativeType::Knockout,
            limit: 25,
            offset: 50,
            issuer: vec![BrokerDerivativeIssuer::Hsbc],
            strategy: BrokerDerivativeStrategy::Long,
            product_subcategory: vec![BrokerDerivativeKnockoutSubcategory::Turbo],
            leverage_min: Some("2".to_string()),
            leverage_max: Some("5".to_string()),
            knockout_barrier_min: Some("180".to_string()),
            knockout_barrier_max: Some("200".to_string()),
            strike_min: Some("175".to_string()),
            strike_max: Some("195".to_string()),
            omega_min: None,
            omega_max: None,
            delta_min: None,
            delta_max: None,
            factor_min: None,
            factor_max: None,
            expiry_from: None,
            expiry_to: None,
            sort_field: Some(BrokerDerivativeSortField::Leverage),
            sort_order: Some(BrokerDerivativeSortOrder::Desc),
            json: true,
        }
    }

    fn sample_quote_args() -> BrokerQuoteArgs {
        BrokerQuoteArgs {
            portfolio_id: Some("portfolio-1".to_string()),
            isin: "US0378331005".to_string(),
            include_year_to_date: true,
            quote_source: None,
            json: true,
        }
    }

    fn sample_chart_args() -> BrokerChartArgs {
        BrokerChartArgs {
            isin: Some("US0378331005".to_string()),
            portfolio_id: None,
            timeframe: BrokerChartTimeframe::OneMonth,
            json: true,
        }
    }

    fn sample_transactions_args() -> BrokerTransactionsArgs {
        BrokerTransactionsArgs {
            portfolio_id: Some("portfolio-1".to_string()),
            page_size: 5,
            cursor: Some("cursor-123".to_string()),
            crypto_cursor: Some("crypto-cursor-123".to_string()),
            type_filter: vec!["BUY".to_string()],
            status: vec!["FILLED".to_string()],
            search_term: Some("monthly".to_string()),
            from_time: Some("2026-01-01T00:00:00Z".to_string()),
            to_time: Some("2026-02-01T00:00:00Z".to_string()),
            isin: Some("DE0007100000".to_string()),
            crypto_ticker: Some("btc".to_string()),
            include_reinvestment_subtypes: true,
            json: true,
        }
    }

    #[test]
    fn execute_broker_portfolios_returns_mcp_aligned_resolution_without_persisting_context() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut server = Server::new();
        let _channel_guard = TestChannelGuard::for_server(&server);
        let _cfg_guard = EnvGuard::set("SC_CONFIG_DIR", tmp.path().to_string_lossy().to_string());
        let config = sample_config();
        ensure_runtime_dpop_key(&config);
        let mut session_manager = SessionManager::new(&config).expect("session manager");
        session_manager
            .save_active(&sample_stored_session(crate::channel::current_env()))
            .expect("save session");
        crate::broker_context::save_context(crate::broker_context::BrokerContext {
            account_id: "selected-account".to_string(),
            portfolio_id: Some("selected-portfolio".to_string()),
        })
        .expect("save existing broker context");
        let context_before =
            std::fs::read(crate::broker_context::context_file_path().expect("broker context path"))
                .expect("read existing broker context");

        let portfolios_mock = server
            .mock("POST", "/")
            .match_header("authorization", expected_authorization_header())
            .match_body(Matcher::Regex("ResolveBrokerIds".to_string()))
            .match_body(Matcher::PartialJson(json!({
                "variables": {"id": "person-1"}
            })))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{
                    "data": {
                        "account": {
                            "id": "person-1",
                            "brokerPortfolios": [
                                {"id": "portfolio-1", "configuration": "SINGLE"},
                                {"id": "portfolio-1", "configuration": "SINGLE"}
                            ]
                        }
                    }
                }"#,
            )
            .create();

        let payload =
            execute_broker_portfolios(sample_portfolios_args(), &config, &mut session_manager)
                .expect("accessible portfolios payload");

        assert_eq!(
            payload["portfolios"],
            json!([{"portfolio_id": "portfolio-1"}])
        );
        assert_eq!(payload["resolution"]["status"], "auto_resolved");
        assert_eq!(
            payload["resolution"]["auto_resolved_portfolio_id"],
            "portfolio-1"
        );
        let context_after =
            std::fs::read(crate::broker_context::context_file_path().expect("broker context path"))
                .expect("read broker context after discovery");
        assert_eq!(
            context_after, context_before,
            "portfolio discovery must preserve an existing selection"
        );
        portfolios_mock.assert();
    }

    #[test]
    fn execute_broker_overview_happy_path_wraps_projected_result_in_resolution_envelope() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut server = Server::new();
        let _channel_guard = TestChannelGuard::for_server(&server);
        let _cfg_guard = EnvGuard::set("SC_CONFIG_DIR", tmp.path().to_string_lossy().to_string());
        let config = sample_config();
        ensure_runtime_dpop_key(&config);
        let mut session_manager = SessionManager::new(&config).expect("session manager");
        session_manager
            .save_active(&sample_stored_session(crate::channel::current_env()))
            .expect("save session");
        let expected_auth_header = expected_authorization_header();

        let resolve_mock = server
            .mock("POST", "/")
            .match_header("authorization", expected_auth_header)
            .match_body(Matcher::Regex("ResolveBrokerIds".to_string()))
            .match_body(Matcher::PartialJson(json!({
                "variables": {
                    "id": "person-1"
                }
            })))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{
                    "data": {
                        "account": {
                            "id": "account-1",
                            "brokerPortfolios": [{ "id": "portfolio-1", "configuration": "SINGLE" }]
                        }
                    }
                }"#,
            )
            .create();

        let overview_mock = server
            .mock("POST", "/")
            .match_header("authorization", expected_auth_header)
            .match_body(Matcher::Regex("BrokerOverview".to_string()))
            .match_body(Matcher::PartialJson(json!({
                "variables": {
                    "accountId": "account-1",
                    "portfolioId": "portfolio-1",
                    "includeYearToDate": true
                }
            })))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{
                    "data": {
                        "account": {
                            "brokerPortfolio": {
                                "valuation": {
                                    "valuation": 1234.56,
                                    "securitiesValuation": 1200.00,
                                    "cryptoValuation": 34.56,
                                    "timestampUtc": "2026-03-10T19:25:29Z",
                                    "lastInventoryUpdateTimestampUtc": "2026-03-10T18:00:00Z",
                                    "timeWeightedReturnByTimeframe": [{"timeframe":"ONE_DAY","value":0.01}]
                                }
                            }
                        }
                    }
                }"#,
            )
            .create();

        let payload =
            execute_broker_overview(sample_overview_args(), &config, &mut session_manager)
                .expect("overview payload");

        assert_eq!(
            payload.get("account_id").and_then(Value::as_str),
            Some("account-1")
        );
        assert_eq!(
            payload.get("portfolio_id").and_then(Value::as_str),
            Some("portfolio-1")
        );
        assert_eq!(
            payload
                .pointer("/resolution/account")
                .and_then(Value::as_str),
            Some("auto_resolve")
        );
        assert_eq!(
            payload
                .pointer("/resolution/portfolio")
                .and_then(Value::as_str),
            Some("auto_resolve")
        );
        assert_eq!(
            payload.pointer("/result/valuation/total"),
            Some(&json!(1234.56))
        );
        assert_eq!(
            payload
                .pointer("/result/timestamps/valuation_timestamp_utc")
                .and_then(Value::as_str),
            Some("2026-03-10T19:25:29Z")
        );
        resolve_mock.assert();
        overview_mock.assert();
    }

    #[test]
    fn execute_broker_order_venues_returns_cli_values_in_resolution_envelope() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut server = Server::new();
        let _channel_guard = TestChannelGuard::for_server(&server);
        let _cfg_guard = EnvGuard::set("SC_CONFIG_DIR", tmp.path().to_string_lossy().to_string());
        let config = sample_config();
        ensure_runtime_dpop_key(&config);
        let mut session_manager = SessionManager::new(&config).expect("session manager");
        session_manager
            .save_active(&sample_stored_session(crate::channel::current_env()))
            .expect("save session");

        let venues_mock = server
            .mock("POST", "/")
            .match_header("authorization", expected_authorization_header())
            .match_body(Matcher::Regex("BrokerOrderVenues".to_string()))
            .match_body(Matcher::PartialJson(json!({
                "variables": {"portfolioId": "portfolio-1"}
            })))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{
                    "data": {
                        "venues": {
                            "venues": [
                                {"mic": "SEIX", "emic": "MUC2"},
                                {"mic": "MUNC", "emic": "MUNC"}
                            ]
                        }
                    }
                }"#,
            )
            .create();

        let payload =
            execute_broker_order_venues(sample_order_venues_args(), &config, &mut session_manager)
                .expect("order venues payload");

        assert_eq!(payload["portfolio_id"], "portfolio-1");
        assert_eq!(payload["resolution"]["portfolio"], "explicit");
        assert_eq!(payload["result"]["count"], 2);
        assert_eq!(payload["result"]["venues"][0]["venue"], "gettex");
        assert_eq!(payload["result"]["venues"][1]["venue"], "eix");
        venues_mock.assert();
    }

    #[test]
    fn execute_broker_order_venues_errors_when_no_portfolio_is_available() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut server = Server::new();
        let _channel_guard = TestChannelGuard::for_server(&server);
        let _cfg_guard = EnvGuard::set("SC_CONFIG_DIR", tmp.path().to_string_lossy().to_string());
        let config = sample_config();
        ensure_runtime_dpop_key(&config);
        let mut session_manager = SessionManager::new(&config).expect("session manager");
        session_manager
            .save_active(&sample_stored_session(crate::channel::current_env()))
            .expect("save session");

        let resolve_mock = server
            .mock("POST", "/")
            .match_header("authorization", expected_authorization_header())
            .match_body(Matcher::Regex("ResolveBrokerIds".to_string()))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{
                    "data": {
                        "account": {
                            "id": "account-1",
                            "brokerPortfolios": []
                        }
                    }
                }"#,
            )
            .create();

        let error = execute_broker_order_venues(
            BrokerOrderVenuesArgs {
                portfolio_id: None,
                json: true,
            },
            &config,
            &mut session_manager,
        )
        .expect_err("missing portfolio should fail closed");

        assert!(
            error
                .to_string()
                .contains("Unable to resolve broker portfolio id")
        );
        assert!(error.to_string().contains("Provide --portfolio-id"));
        resolve_mock.assert();
    }

    #[test]
    fn execute_broker_transactions_preserves_backend_status_filters_and_results() {
        for (statuses, broker_status, crypto_status, include_crypto, security_status) in [
            (
                vec!["created"],
                json!(["CREATED"]),
                json!([]),
                false,
                "CREATED",
            ),
            (
                vec!["created", "requested"],
                json!(["CREATED", "REQUESTED"]),
                json!(["REQUESTED"]),
                true,
                "CREATED",
            ),
            (
                vec!["requested"],
                json!(["REQUESTED"]),
                json!(["REQUESTED"]),
                true,
                "REQUESTED",
            ),
            (vec![], Value::Null, Value::Null, true, "CREATED"),
        ] {
            let tmp = tempfile::tempdir().expect("tempdir");
            let mut server = Server::new();
            let _channel_guard = TestChannelGuard::for_server(&server);
            let _cfg_guard =
                EnvGuard::set("SC_CONFIG_DIR", tmp.path().to_string_lossy().to_string());
            let config = sample_config();
            ensure_runtime_dpop_key(&config);
            let mut session_manager = SessionManager::new(&config).expect("session manager");
            session_manager
                .save_active(&sample_stored_session(crate::channel::current_env()))
                .expect("save session");
            let mut args = sample_transactions_args();
            args.page_size = 1;
            args.status = statuses.into_iter().map(str::to_string).collect();

            let mut portfolio = json!({
                "moreTransactions": {
                    "cursor": "securities-next", "total": 2,
                    "transactions": [{
                        "__typename": "BrokerEltifTransactionSummary", "id": "eltif-1",
                        "status": security_status, "securityTransactionType": "BUY"
                    }]
                }
            });
            if include_crypto {
                portfolio["crypto"] = json!({"moreTransactions": {
                    "cursor": "crypto-next", "total": 3,
                    "transactions": [{
                        "__typename": "CryptoSecurityTransactionSummary", "id": "crypto-1",
                        "status": "REQUESTED", "securityTransactionType": "BUY", "ticker": "BTC"
                    }]
                }});
            }
            let transactions_mock = server.mock("POST", "/")
                .match_body(Matcher::PartialJson(json!({
                    "operation_name": "BrokerTransactions",
                    "variables": {
                        "includeCrypto": include_crypto,
                        "brokerInput": {"pageSize": 1, "cursor": "cursor-123", "status": broker_status},
                        "cryptoInput": {"pageSize": 1, "cursor": "crypto-cursor-123", "status": crypto_status}
                    }
                })))
                .with_status(200)
                .with_header("content-type", "application/json")
                .with_body(json!({"data": {"account": {"brokerPortfolio": portfolio}}}).to_string())
                .expect(1)
                .create();

            let payload = execute_broker_transactions(args, &config, &mut session_manager)
                .expect("transactions");
            let result = &payload["result"];
            assert_eq!(result["input"]["status"], broker_status);
            assert_eq!(result["crypto_input"]["status"], crypto_status);
            assert_eq!(result["count"], 1);
            assert_eq!(result["items"][0]["id"], "eltif-1");
            assert_eq!(result["items"][0]["status"], security_status);
            assert_eq!(result["cursor"], "securities-next");
            assert_eq!(result["total"], 2);
            if include_crypto {
                assert_eq!(result["crypto"]["count"], 1);
                assert_eq!(result["crypto"]["items"][0]["id"], "crypto-1");
                assert_eq!(result["crypto"]["items"][0]["status"], "REQUESTED");
                assert_eq!(result["crypto"]["cursor"], "crypto-next");
                assert_eq!(result["crypto"]["total"], 3);
            } else {
                assert_eq!(
                    result["crypto"],
                    json!({"count": 0, "items": [], "cursor": null, "total": null})
                );
            }
            transactions_mock.assert();
        }
    }

    #[test]
    fn execute_broker_transactions_isolates_instrument_filters() {
        for (isin, ticker, statuses, securities, crypto) in [
            (Some("US0378331005"), None, vec![], true, false),
            (None, Some("btc"), vec![], false, true),
            (Some("US0378331005"), Some("btc"), vec![], true, true),
            (None, None, vec![], true, true),
            (None, Some("btc"), vec!["created"], false, false),
            (None, Some("btc"), vec!["created", "filled"], false, true),
        ] {
            let tmp = tempfile::tempdir().expect("tempdir");
            let mut server = Server::new();
            let _channel_guard = TestChannelGuard::for_server(&server);
            let _cfg_guard =
                EnvGuard::set("SC_CONFIG_DIR", tmp.path().to_string_lossy().to_string());
            let config = sample_config();
            ensure_runtime_dpop_key(&config);
            let mut sessions = SessionManager::new(&config).expect("sessions");
            sessions
                .save_active(&sample_stored_session(crate::channel::current_env()))
                .expect("save");
            let mut args = sample_transactions_args();
            args.isin = isin.map(str::to_string);
            args.crypto_ticker = ticker.map(str::to_string);
            args.status = statuses.into_iter().map(str::to_string).collect();
            let mut portfolio = json!({});
            if securities {
                portfolio["moreTransactions"] = json!({"cursor": "securities-next", "total": 2,
                    "transactions": [{"__typename": "BrokerSecurityTransactionSummary", "id": "security-1", "isin": "US0378331005"}]});
            }
            if crypto {
                portfolio["crypto"] = json!({"moreTransactions": {"cursor": "crypto-next", "total": 3,
                    "transactions": [{"__typename": "CryptoSecurityTransactionSummary", "id": "crypto-1", "ticker": "BTC"}]}});
            }
            let request = server.mock("POST", "/")
                .match_body(Matcher::PartialJson(json!({"operation_name": "BrokerTransactions", "variables": {
                    "includeSecurities": securities, "includeCrypto": crypto,
                    "brokerInput": {"isin": isin, "cursor": "cursor-123"},
                    "cryptoInput": {"coin": ticker.map(str::to_ascii_uppercase), "cursor": "crypto-cursor-123"}
                }})))
                .with_header("content-type", "application/json")
                .with_body(json!({"data": {"account": {"brokerPortfolio": portfolio}}}).to_string())
                .expect(1).create();
            let payload =
                execute_broker_transactions(args, &config, &mut sessions).expect("transactions");
            let result = &payload["result"];
            for (stream, included, id, cursor, total) in [
                (result, securities, "security-1", "securities-next", 2),
                (&result["crypto"], crypto, "crypto-1", "crypto-next", 3),
            ] {
                assert_eq!(stream["count"], usize::from(included));
                if included {
                    assert_eq!(stream["items"][0]["id"], id);
                    assert_eq!(stream["cursor"], cursor);
                    assert_eq!(stream["total"], total);
                } else {
                    assert_eq!(stream["items"], json!([]));
                    assert!(stream["cursor"].is_null());
                    assert!(stream["total"].is_null());
                }
            }
            request.assert();
        }
    }

    #[test]
    fn execute_broker_transactions_happy_path_includes_envelope_input_and_fingerprint() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut server = Server::new();
        let _channel_guard = TestChannelGuard::for_server(&server);
        let _cfg_guard = EnvGuard::set("SC_CONFIG_DIR", tmp.path().to_string_lossy().to_string());
        let config = sample_config();
        ensure_runtime_dpop_key(&config);
        let mut session_manager = SessionManager::new(&config).expect("session manager");
        session_manager
            .save_active(&sample_stored_session(crate::channel::current_env()))
            .expect("save session");
        let expected_auth_header = expected_authorization_header();

        let args = sample_transactions_args();
        let transactions_mock = server
            .mock("POST", "/")
            .match_header("authorization", expected_auth_header)
            .match_body(Matcher::Regex("BrokerTransactions".to_string()))
            .match_body(Matcher::PartialJson(json!({
                "variables": {
                    "accountId": "person-1",
                    "portfolioId": "portfolio-1",
                    "brokerInput": {
                        "pageSize": 5,
                        "cursor": "cursor-123",
                        "type": ["BUY"],
                        "status": ["FILLED"],
                        "searchTerm": "monthly",
                        "fromTime": 1767225600u64,
                        "toTime": 1769904000u64,
                        "isin": "DE0007100000",
                        "includeReinvestmentSubtypes": true
                    },
                    "cryptoInput": {
                        "pageSize": 5,
                        "cursor": "crypto-cursor-123",
                        "type": ["BUY"],
                        "status": ["FILLED"],
                        "searchTerm": "monthly",
                        "fromTime": 1767225600u64,
                        "toTime": 1769904000u64,
                        "coin": "BTC",
                        "includeReinvestmentSubtypes": true
                    }
                }
            })))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{
                    "data": {
                        "account": {
                            "brokerPortfolio": {
                                "moreTransactions": {
                                    "cursor": "next-cursor",
                                    "total": 1,
                                    "transactions": [
                                        {
                                            "__typename": "BrokerSecurityTransactionSummary",
                                            "id": "txn-1",
                                            "currency": "EUR",
                                            "type": "TRADE",
                                            "status": "FILLED",
                                            "isCancellation": false,
                                            "lastEventDateTime": "2026-01-10T12:30:00Z",
                                            "description": "Monthly investment",
                                            "custodian": "BROKER",
                                            "isin": "DE0007100000",
                                            "securityTransactionType": "BUY",
                                            "quantity": 2.5,
                                            "amount": 250.0,
                                            "side": "BUY",
                                            "limitPrice": null,
                                            "stopPrice": null
                                        }
                                    ]
                                },
                                "crypto": {
                                    "moreTransactions": {
                                        "cursor": "crypto-next-cursor",
                                        "total": 1,
                                        "transactions": [{
                                            "__typename": "CryptoSecurityTransactionSummary",
                                            "id": "crypto-txn-1",
                                            "currency": "EUR",
                                            "type": "SECURITY_TRANSACTION",
                                            "status": "FILLED",
                                            "lastEventDateTime": "2026-01-10T12:30:00Z",
                                            "description": "Bitcoin buy",
                                            "ticker": "BTC",
                                            "securityTransactionType": "BUY",
                                            "coinQuantity": 0.01,
                                            "quantity": 1,
                                            "amount": 250.0,
                                            "side": "BUY"
                                        }]
                                    }
                                }
                            }
                        }
                    }
                }"#,
            )
            .create();

        let payload =
            execute_broker_transactions(args, &config, &mut session_manager).expect("payload");

        assert_eq!(
            payload.get("account_id").and_then(Value::as_str),
            Some("person-1")
        );
        assert_eq!(
            payload
                .pointer("/resolution/portfolio")
                .and_then(Value::as_str),
            Some("explicit")
        );
        assert_eq!(
            payload.pointer("/result/cursor").and_then(Value::as_str),
            Some("next-cursor")
        );
        assert_eq!(payload.pointer("/result/count"), Some(&json!(1)));
        assert_eq!(payload.pointer("/result/crypto/count"), Some(&json!(1)));
        assert_eq!(
            payload
                .pointer("/result/items/0/isin")
                .and_then(Value::as_str),
            Some("DE0007100000")
        );
        assert_eq!(
            payload
                .pointer("/result/crypto/items/0/ticker")
                .and_then(Value::as_str),
            Some("BTC")
        );
        assert_eq!(
            payload.pointer("/result/crypto/items/0/status"),
            Some(&json!("FILLED"))
        );
        assert_eq!(
            payload.pointer("/result/crypto/items/0/quantity"),
            Some(&json!(1))
        );
        assert_eq!(
            payload.pointer("/result/crypto/items/0/amount"),
            Some(&json!(250.0))
        );
        assert_eq!(
            payload.pointer("/result/crypto/items/0/last_event_datetime"),
            Some(&json!("2026-01-10T12:30:00Z"))
        );

        let expected_input = json!({
            "cursor": "cursor-123",
            "pageSize": 5,
            "type": ["BUY"],
            "status": ["FILLED"],
            "searchTerm": "monthly",
            "fromTime": 1767225600u64,
            "toTime": 1769904000u64,
            "isin": "DE0007100000",
            "includeReinvestmentSubtypes": true
        });
        assert_eq!(payload.pointer("/result/input"), Some(&expected_input));

        let expected_crypto_input = json!({
            "cursor": "crypto-cursor-123",
            "pageSize": 5,
            "type": ["BUY"],
            "status": ["FILLED"],
            "searchTerm": "monthly",
            "fromTime": 1767225600u64,
            "toTime": 1769904000u64,
            "coin": "BTC",
            "includeReinvestmentSubtypes": true
        });
        assert_eq!(
            payload.pointer("/result/crypto_input"),
            Some(&expected_crypto_input)
        );

        let expected_fingerprint =
            checksum_for_payload(&fingerprint_payload_for_transactions_input(&expected_input));
        assert_eq!(
            payload
                .pointer("/result/input_fingerprint")
                .and_then(Value::as_str),
            Some(expected_fingerprint.as_str())
        );
        let expected_crypto_fingerprint = checksum_for_payload(
            &fingerprint_payload_for_transactions_input(&expected_crypto_input),
        );
        assert_eq!(
            payload
                .pointer("/result/crypto_input_fingerprint")
                .and_then(Value::as_str),
            Some(expected_crypto_fingerprint.as_str())
        );
        transactions_mock.assert();
    }

    #[test]
    fn execute_broker_cash_breakdown_happy_path_filters_to_public_fields() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut server = Server::new();
        let _channel_guard = TestChannelGuard::for_server(&server);
        let _cfg_guard = EnvGuard::set("SC_CONFIG_DIR", tmp.path().to_string_lossy().to_string());
        let config = sample_config();
        ensure_runtime_dpop_key(&config);
        let mut session_manager = SessionManager::new(&config).expect("session manager");
        session_manager
            .save_active(&sample_stored_session(crate::channel::current_env()))
            .expect("save session");
        let expected_auth_header = expected_authorization_header();

        let cash_breakdown_mock = server
            .mock("POST", "/")
            .match_header("authorization", expected_auth_header)
            .match_body(Matcher::Regex("BrokerLimits".to_string()))
            .match_body(Matcher::PartialJson(json!({
                "variables": {
                    "accountId": "person-1",
                    "portfolioId": "portfolio-1"
                }
            })))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{
                    "data": {
                        "account": {
                            "brokerPortfolio": {
                                "depositLimits": {"min": "1", "max": "2"},
                                "withdrawalLimits": {"min": "3", "max": "4", "maxExcludingCredit": "5"},
                                "payments": {
                                    "buyingPower": {
                                        "cashBalance": "10",
                                        "liveLimit": "20",
                                        "loaned": "30",
                                        "pendingBuyOrdersAmount": "40",
                                        "pendingWithdrawalsAmount": "50",
                                        "pendingSavingsPlanAmount": "60",
                                        "pendingDividendsReinvestmentAmount": "70",
                                        "pendingPocketMoneyAmount": "80",
                                        "estimatedTaxes": "90",
                                        "directDebit": "100",
                                        "cashAvailableToInvest": "110",
                                        "cashAvailableToInvestWithoutCredit": "120"
                                    },
                                    "derivativesBuyingPower": {
                                        "cashAvailableToInvest": "130",
                                        "derivativesDirectDebit": "140",
                                        "pendingELTIFAmount": "150",
                                        "cashAvailableForDerivatives": "160"
                                    },
                                    "withdrawalPower": {
                                        "cashAvailableToInvest": "170",
                                        "sellTradesAmount": "180",
                                        "withdrawalDirectDebit": "190",
                                        "cashAvailableForWithdrawal": "200"
                                    }
                                }
                            }
                        }
                    }
                }"#,
            )
            .create();

        let payload = execute_broker_cash_breakdown(
            sample_cash_breakdown_args(),
            &config,
            &mut session_manager,
        )
        .expect("cash breakdown payload");

        assert_eq!(
            payload.get("account_id").and_then(Value::as_str),
            Some("person-1")
        );
        assert_eq!(
            payload
                .pointer("/resolution/portfolio")
                .and_then(Value::as_str),
            Some("explicit")
        );
        assert_eq!(payload.pointer("/result/cash_balance"), Some(&json!("10")));
        assert_eq!(payload.pointer("/result/buying_power"), Some(&json!("110")));
        assert_eq!(
            payload.pointer("/result/buying_power_without_credit"),
            Some(&json!("120"))
        );
        assert_eq!(
            payload.pointer("/result/available_credit_line"),
            Some(&json!("20"))
        );
        assert_eq!(payload.pointer("/result/loaned"), Some(&json!("30")));
        assert_eq!(
            payload.pointer("/result/pending_buy_orders_amount"),
            Some(&json!("40"))
        );
        assert_eq!(
            payload.pointer("/result/possible_taxes"),
            Some(&json!("90"))
        );
        assert_eq!(
            payload.pointer("/result/derivatives_buying_power"),
            Some(&json!("130"))
        );
        assert_eq!(
            payload.pointer("/result/available_for_derivatives"),
            Some(&json!("160"))
        );
        assert!(payload.pointer("/result/currency").is_none());
        assert!(payload.pointer("/result/deposit_limits").is_none());
        assert!(payload.pointer("/result/withdrawal_limits").is_none());
        assert!(payload.pointer("/result/withdrawal_power").is_none());
        assert!(
            payload
                .pointer("/result/pending_withdrawals_amount")
                .is_none()
        );

        cash_breakdown_mock.assert();
    }

    #[test]
    fn execute_broker_search_happy_path_wraps_sorted_results_in_resolution_envelope() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut server = Server::new();
        let _channel_guard = TestChannelGuard::for_server(&server);
        let _cfg_guard = EnvGuard::set("SC_CONFIG_DIR", tmp.path().to_string_lossy().to_string());
        let config = sample_config();
        ensure_runtime_dpop_key(&config);
        let mut session_manager = SessionManager::new(&config).expect("session manager");
        session_manager
            .save_active(&sample_stored_session(crate::channel::current_env()))
            .expect("save session");
        let expected_auth_header = expected_authorization_header();

        let search_mock = server
            .mock("POST", "/")
            .match_header("authorization", expected_auth_header)
            .match_body(Matcher::Regex("BrokerSecuritySearch".to_string()))
            .match_body(Matcher::PartialJson(json!({
                "variables": {
                    "accountId": "person-1",
                    "portfolioId": "portfolio-1",
                    "includeYearToDate": true,
                    "quoteSource": "CONSOLIDATED",
                    "searchTerm": "tesla"
                }
            })))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{
                    "data": {
                        "account": {
                            "brokerPortfolio": {
                                "simpleSecuritySearch": {
                                    "items": [
                                        {
                                            "isin": "US88160R1014",
                                            "name": "Tesla",
                                            "type": "EQ",
                                            "quoteTick": {
                                                "venue": "MUNC",
                                                "midPrice": 200.11,
                                                "currency": "USD",
                                                "timestampUtc": "2026-03-11T08:00:00Z",
                                                "isOutdated": false
                                            }
                                        },
                                        {
                                            "isin": "DE0007100000",
                                            "name": "Mercedes-Benz Group",
                                            "type": "EQ",
                                            "quoteTick": {
                                                "venue": "MUNC",
                                                "midPrice": 58.3,
                                                "currency": "EUR",
                                                "timestampUtc": "2026-03-11T08:01:00Z",
                                                "isOutdated": false
                                            }
                                        }
                                    ]
                                }
                            }
                        }
                    }
                }"#,
            )
            .create();

        let payload = execute_broker_search(sample_search_args(), &config, &mut session_manager)
            .expect("search payload");

        assert_eq!(
            payload.get("account_id").and_then(Value::as_str),
            Some("person-1")
        );
        assert_eq!(
            payload
                .pointer("/resolution/account")
                .and_then(Value::as_str),
            Some("auto_session_person_id")
        );
        assert_eq!(
            payload.pointer("/result/query").and_then(Value::as_str),
            Some("tesla")
        );
        assert_eq!(payload.pointer("/result/count"), Some(&json!(2)));
        assert_eq!(
            payload
                .pointer("/result/items/0/isin")
                .and_then(Value::as_str),
            Some("DE0007100000")
        );
        assert_eq!(
            payload
                .pointer("/result/items/1/isin")
                .and_then(Value::as_str),
            Some("US88160R1014")
        );
        search_mock.assert();
    }

    #[test]
    fn execute_broker_derivatives_search_happy_path_wraps_results_in_resolution_envelope() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut server = Server::new();
        let _channel_guard = TestChannelGuard::for_server(&server);
        let _cfg_guard = EnvGuard::set("SC_CONFIG_DIR", tmp.path().to_string_lossy().to_string());
        let config = sample_config();
        ensure_runtime_dpop_key(&config);
        let mut session_manager = SessionManager::new(&config).expect("session manager");
        session_manager
            .save_active(&sample_stored_session(crate::channel::current_env()))
            .expect("save session");
        let expected_auth_header = expected_authorization_header();

        let search_mock = server
            .mock("POST", "/")
            .match_header("authorization", expected_auth_header)
            .match_body(Matcher::Regex("BrokerDerivativesSearch".to_string()))
            .match_body(Matcher::PartialJson(json!({
                "variables": {
                    "accountId": "person-1",
                    "portfolioId": "portfolio-1",
                    "input": {
                        "knockoutInput": {
                            "underlyingIsin": "US0378331005",
                            "pagination": {
                                "offset": 50,
                                "limit": 25
                            },
                            "strategy": "LONG",
                            "issuers": ["HSBC"],
                            "productSubcategories": ["TURBO"],
                            "leverageRange": {
                                "min": "2",
                                "max": "5"
                            },
                            "knockoutBarrier": {
                                "min": "180",
                                "max": "200"
                            },
                            "strike": {
                                "min": "175",
                                "max": "195"
                            },
                            "sortBy": {
                                "field": "LEVERAGE",
                                "order": "DESC"
                            }
                        },
                        "warrantInput": Value::Null,
                        "factorCertificateInput": Value::Null
                    }
                }
            })))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{
                    "data": {
                        "account": {
                            "brokerPortfolio": {
                                "derivativesSearch": {
                                    "pagination": {
                                        "offset": 50,
                                        "limit": 25,
                                        "totalAvailable": 2
                                    },
                                    "results": [
                                        {
                                            "__typename": "KnockoutSearchResult",
                                            "id": "derivative-1",
                                            "isin": "DE000HSBC123",
                                            "underlyingIsin": "US0378331005",
                                            "issuer": "HSBC",
                                            "premiumPercentage": "0.0415",
                                            "expiryDate": {
                                                "date": null,
                                                "isOpenEnd": true
                                            },
                                            "leverage": "4.2",
                                            "knockoutBarrier": {
                                                "__typename": "Money",
                                                "currencyIsoCode": "EUR",
                                                "value": "195.10"
                                            },
                                            "distanceToKnockout": "3.5",
                                            "strike": {
                                                "__typename": "Money",
                                                "currencyIsoCode": "EUR",
                                                "value": "190.00"
                                            },
                                            "distanceToStrike": "1.2",
                                            "productSubcategory": "TURBO",
                                            "premiumAbsolute": {
                                                "currencyIsoCode": "EUR",
                                                "value": "7.40"
                                            },
                                            "strategy": "LONG"
                                        },
                                        {
                                            "__typename": "KnockoutSearchResult",
                                            "id": "derivative-2",
                                            "isin": "DE000HSBC124",
                                            "underlyingIsin": "US0378331005",
                                            "issuer": "HSBC",
                                            "premiumPercentage": "0.0515",
                                            "expiryDate": {
                                                "date": {
                                                    "date": "2026-12-31",
                                                    "epochDay": 20818
                                                },
                                                "isOpenEnd": false
                                            },
                                            "leverage": "3.9",
                                            "knockoutBarrier": {
                                                "__typename": "Point",
                                                "value": "18000"
                                            },
                                            "distanceToKnockout": "120",
                                            "strike": {
                                                "__typename": "Point",
                                                "value": "17500"
                                            },
                                            "distanceToStrike": "80",
                                            "productSubcategory": "MINI_FUTURE",
                                            "premiumAbsolute": {
                                                "currencyIsoCode": "EUR",
                                                "value": "8.10"
                                            },
                                            "strategy": "SHORT"
                                        }
                                    ]
                                }
                            }
                        }
                    }
                }"#,
            )
            .create();

        let payload = execute_broker_derivatives_search(
            sample_derivatives_search_args(),
            &config,
            &mut session_manager,
        )
        .expect("derivatives payload");

        assert_eq!(
            payload.get("account_id").and_then(Value::as_str),
            Some("person-1")
        );
        assert_eq!(
            payload
                .pointer("/result/derivative_type")
                .and_then(Value::as_str),
            Some("knockout")
        );
        assert_eq!(
            payload
                .pointer("/result/underlying_isin")
                .and_then(Value::as_str),
            Some("US0378331005")
        );
        assert_eq!(payload.pointer("/result/offset"), Some(&json!(50)));
        assert_eq!(payload.pointer("/result/limit"), Some(&json!(25)));
        assert_eq!(payload.pointer("/result/total_available"), Some(&json!(2)));
        assert_eq!(payload.pointer("/result/count"), Some(&json!(2)));
        assert_eq!(
            payload
                .pointer("/result/items/0/strike/kind")
                .and_then(Value::as_str),
            Some("money")
        );
        assert_eq!(
            payload
                .pointer("/result/items/1/knockout_barrier/kind")
                .and_then(Value::as_str),
            Some("point")
        );
        assert_eq!(
            payload
                .pointer("/result/items/1/expiry_is_open_end")
                .and_then(Value::as_bool),
            Some(false)
        );
        search_mock.assert();
    }

    #[test]
    fn execute_broker_derivatives_search_rejects_invalid_underlying_isin_before_network() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let server = Server::new();
        let _channel_guard = TestChannelGuard::for_server(&server);
        let _cfg_guard = EnvGuard::set("SC_CONFIG_DIR", tmp.path().to_string_lossy().to_string());
        let config = sample_config();
        ensure_runtime_dpop_key(&config);
        let mut session_manager = SessionManager::new(&config).expect("session manager");
        session_manager
            .save_active(&sample_stored_session(crate::channel::current_env()))
            .expect("save session");

        let mut args = sample_derivatives_search_args();
        args.underlying = "US0378331006".to_string();

        let err = execute_broker_derivatives_search(args, &config, &mut session_manager)
            .expect_err("invalid isin should fail locally");
        assert!(err.to_string().contains("field 'underlying'"));
        assert!(err.to_string().contains("valid ISIN"));
    }

    #[test]
    fn execute_broker_quote_accepts_derivative_isin() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut server = Server::new();
        let _channel_guard = TestChannelGuard::for_server(&server);
        let _cfg_guard = EnvGuard::set("SC_CONFIG_DIR", tmp.path().to_string_lossy().to_string());
        let config = sample_config();
        ensure_runtime_dpop_key(&config);
        let mut session_manager = SessionManager::new(&config).expect("session manager");
        session_manager
            .save_active(&sample_stored_session(crate::channel::current_env()))
            .expect("save session");
        let expected_auth_header = expected_authorization_header();

        let quote_mock = server
            .mock("POST", "/")
            .match_header("authorization", expected_auth_header)
            .match_body(Matcher::Regex("BrokerQuote".to_string()))
            .match_body(Matcher::PartialJson(json!({
                "variables": {
                    "accountId": "person-1",
                    "portfolioId": "portfolio-1",
                    "includeYearToDate": false,
                    "isin": "DE000HSBC121"
                }
            })))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{
                    "data": {
                        "account": {
                            "brokerPortfolio": {
                                "security": {
                                    "id": "security-derivative-1",
                                    "isin": "DE000HSBC121",
                                    "name": "Apple Turbo Long",
                                    "type": "WARRANT",
                                    "quoteTick": {
                                        "venue": "MUNC",
                                        "id": "tick-1",
                                        "midPrice": 12.34,
                                        "bidPrice": 12.30,
                                        "askPrice": 12.38,
                                        "currency": "EUR",
                                        "timestampUtc": {
                                            "time": "2026-03-11T08:00:00Z"
                                        },
                                        "isOutdated": false,
                                        "performanceDate": {
                                            "date": "2026-03-11"
                                        },
                                        "performancesByTimeframe": []
                                    }
                                }
                            }
                        }
                    }
                }"#,
            )
            .create();

        let payload = execute_broker_quote(
            crate::cli::BrokerQuoteArgs {
                portfolio_id: Some("portfolio-1".to_string()),
                isin: "DE000HSBC121".to_string(),
                include_year_to_date: false,
                quote_source: None,
                json: true,
            },
            &config,
            &mut session_manager,
        )
        .expect("quote payload");

        assert_eq!(
            payload.pointer("/result/isin").and_then(Value::as_str),
            Some("DE000HSBC121")
        );
        assert_eq!(
            payload
                .pointer("/result/security_type")
                .and_then(Value::as_str),
            Some("WARRANT")
        );
        quote_mock.assert();
    }

    #[test]
    fn execute_broker_quote_rejects_invalid_isin_before_network() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let server = Server::new();
        let _channel_guard = TestChannelGuard::for_server(&server);
        let _cfg_guard = EnvGuard::set("SC_CONFIG_DIR", tmp.path().to_string_lossy().to_string());
        let config = sample_config();
        ensure_runtime_dpop_key(&config);
        let mut session_manager = SessionManager::new(&config).expect("session manager");
        session_manager
            .save_active(&sample_stored_session(crate::channel::current_env()))
            .expect("save session");

        let mut args = sample_quote_args();
        args.isin = "US0378331006".to_string();

        let err = execute_broker_quote(args, &config, &mut session_manager)
            .expect_err("invalid isin should fail locally");
        assert!(err.to_string().contains("field 'isin'"));
        assert!(err.to_string().contains("valid ISIN"));
    }

    #[test]
    fn execute_broker_quote_happy_path_wraps_quote_in_resolution_envelope() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut server = Server::new();
        let _channel_guard = TestChannelGuard::for_server(&server);
        let _cfg_guard = EnvGuard::set("SC_CONFIG_DIR", tmp.path().to_string_lossy().to_string());
        let config = sample_config();
        ensure_runtime_dpop_key(&config);
        let mut session_manager = SessionManager::new(&config).expect("session manager");
        session_manager
            .save_active(&sample_stored_session(crate::channel::current_env()))
            .expect("save session");
        let expected_auth_header = expected_authorization_header();

        let quote_mock = server
            .mock("POST", "/")
            .match_header("authorization", expected_auth_header)
            .match_body(Matcher::Regex("BrokerQuote".to_string()))
            .match_body(Matcher::PartialJson(json!({
                "variables": {
                    "accountId": "person-1",
                    "portfolioId": "portfolio-1",
                    "isin": "US0378331005",
                    "includeYearToDate": true,
                    "quoteSource": "CONSOLIDATED"
                }
            })))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{
                    "data": {
                        "account": {
                            "brokerPortfolio": {
                                "security": {
                                    "id": "security-1",
                                    "isin": "US0378331005",
                                    "name": "Apple",
                                    "type": "EQ",
                                    "quoteTick": {
                                        "venue": "MUNC",
                                        "id": "tick-1",
                                        "isin": "US0378331005",
                                        "midPrice": 201.1,
                                        "currency": "USD",
                                        "bidPrice": 201.0,
                                        "askPrice": 201.2,
                                        "isOutdated": false,
                                        "timestampUtc": {
                                            "time": "2026-03-11T08:00:00Z"
                                        },
                                        "performanceDate": {
                                            "date": "2026-03-11"
                                        },
                                        "performancesByTimeframe": [
                                            {
                                                "timeframe": "ONE_DAY",
                                                "performance": 0.01,
                                                "simpleAbsoluteReturn": 2.0
                                            }
                                        ]
                                    }
                                }
                            }
                        }
                    }
                }"#,
            )
            .create();

        let payload = execute_broker_quote(sample_quote_args(), &config, &mut session_manager)
            .expect("quote payload");

        assert_eq!(
            payload.get("account_id").and_then(Value::as_str),
            Some("person-1")
        );
        assert_eq!(
            payload
                .pointer("/resolution/portfolio")
                .and_then(Value::as_str),
            Some("explicit")
        );
        assert_eq!(
            payload.pointer("/result/isin").and_then(Value::as_str),
            Some("US0378331005")
        );
        assert_eq!(
            payload
                .pointer("/result/security_id")
                .and_then(Value::as_str),
            Some("security-1")
        );
        assert_eq!(
            payload.pointer("/result/quote_mid_price"),
            Some(&json!(201.1))
        );
        assert_eq!(
            payload
                .pointer("/result/quote_tick_id")
                .and_then(Value::as_str),
            Some("tick-1")
        );
        assert_eq!(
            payload
                .pointer("/result/quote_timestamp_utc")
                .and_then(Value::as_str),
            Some("2026-03-11T08:00:00Z")
        );
        assert_eq!(
            payload.pointer("/result/quote_performances/0/timeframe"),
            Some(&json!("ONE_DAY"))
        );
        quote_mock.assert();
    }

    fn portfolio_chart_response(account: &str, portfolio: &str) -> Value {
        json!({"data": {"account": {"id": account, "brokerPortfolio": {"id": portfolio, "timeseries": [{
            "timeframe": "ONE_YEAR", "closingReferencePoint": {"valuation": "100.00", "absoluteReturn": 0, "timestampUtc": {"time": "2025-10-09T10:00:00Z"}},
            "dataPoints": [{"valuation": "90.123", "absoluteReturn": "-9.877", "timestampUtc": {"time": "2026-10-09T10:00:00Z"}}]
        }]}}}})
    }

    fn portfolio_chart_args(portfolio_id: Option<&str>) -> BrokerChartArgs {
        BrokerChartArgs {
            isin: None,
            portfolio_id: portfolio_id.map(str::to_string),
            timeframe: BrokerChartTimeframe::OneYear,
            json: true,
        }
    }

    #[test]
    fn portfolio_chart_execution_resolves_context_and_explicit_precedence_read_only() {
        for (
            selected,
            explicit,
            expected_account,
            expected_portfolio,
            account_source,
            portfolio_source,
        ) in [
            (
                false,
                Some(" portfolio-1 "),
                "person-1",
                "portfolio-1",
                "auto_session_person_id",
                "explicit",
            ),
            (
                true,
                Some(" portfolio-1 "),
                "selected-account",
                "portfolio-1",
                "selected_context",
                "explicit",
            ),
            (
                true,
                None,
                "selected-account",
                "selected-portfolio",
                "selected_context",
                "selected_context",
            ),
            (
                false,
                None,
                "resolved-account",
                "portfolio-1",
                "auto_resolve",
                "auto_resolve",
            ),
        ] {
            let tmp = tempfile::tempdir().expect("tempdir");
            let mut server = Server::new();
            let _channel_guard = TestChannelGuard::for_server(&server);
            let _cfg_guard =
                EnvGuard::set("SC_CONFIG_DIR", tmp.path().to_string_lossy().to_string());
            let config = sample_config();
            ensure_runtime_dpop_key(&config);
            let mut session_manager = SessionManager::new(&config).expect("manager");
            let mut stored = sample_stored_session(crate::channel::current_env());
            stored.mode = Some(crate::session::SessionMode::LocalReadOnly);
            session_manager.save_active(&stored).expect("session");
            if selected {
                crate::broker_context::save_context(crate::broker_context::BrokerContext {
                    account_id: "selected-account".to_string(),
                    portfolio_id: Some("selected-portfolio".to_string()),
                })
                .expect("context");
            }
            let context_path = crate::broker_context::context_file_path().expect("path");
            let context_before = std::fs::read(&context_path).ok();
            let discovery = server.mock("POST", "/")
                .match_body(Matcher::PartialJson(json!({"operation_name": "ResolveBrokerIds", "variables": {"id": "person-1"}})))
                .with_header("content-type", "application/json")
                .with_body(json!({"data": {"account": {"id": "resolved-account", "brokerPortfolios": [{"id": "portfolio-1", "configuration": "SINGLE"}]}}}).to_string())
                .expect(usize::from(!selected && explicit.is_none())).create();
            let chart = server.mock("POST", "/")
                .match_header("authorization", expected_authorization_header())
                .match_header("dpop", Matcher::Regex(".+".to_string()))
                .match_body(Matcher::Json(json!({"operation_name": "BrokerPortfolioChart", "query": BROKER_PORTFOLIO_CHART_QUERY, "variables": {"accountId": expected_account, "portfolioId": expected_portfolio}})))
                .with_header("content-type", "application/json")
                .with_body(portfolio_chart_response(expected_account, expected_portfolio).to_string()).expect(1).create();
            let payload = execute_broker_chart(
                portfolio_chart_args(explicit),
                &config,
                &mut session_manager,
            )
            .expect("portfolio chart");
            assert_eq!(payload["account_id"], expected_account);
            assert_eq!(payload["portfolio_id"], expected_portfolio);
            assert_eq!(
                payload["resolution"],
                json!({"account": account_source, "portfolio": portfolio_source})
            );
            assert_eq!(payload["result"]["target"], "portfolio");
            assert_eq!(payload["result"]["point_count"], 1);
            assert_eq!(
                payload["result"]["data_points"][0]["absolute_return"],
                "-9.877"
            );
            assert_eq!(std::fs::read(context_path).ok(), context_before);
            chart.assert();
            discovery.assert();
        }
    }

    #[test]
    fn portfolio_chart_execution_reports_missing_or_ambiguous_context() {
        for candidates in [
            json!([]),
            json!([{"id": "p1", "configuration": "SINGLE"}, {"id": "p2", "configuration": "SINGLE"}]),
        ] {
            let tmp = tempfile::tempdir().expect("tempdir");
            let mut server = Server::new();
            let _channel_guard = TestChannelGuard::for_server(&server);
            let _cfg_guard =
                EnvGuard::set("SC_CONFIG_DIR", tmp.path().to_string_lossy().to_string());
            let config = sample_config();
            ensure_runtime_dpop_key(&config);
            let mut manager = SessionManager::new(&config).expect("manager");
            manager
                .save_active(&sample_stored_session(crate::channel::current_env()))
                .expect("session");
            let discovery = server.mock("POST", "/").match_body(Matcher::PartialJson(json!({"operation_name": "ResolveBrokerIds"})))
                .with_header("content-type", "application/json").with_body(json!({"data": {"account": {"id": "person-1", "brokerPortfolios": candidates}}}).to_string()).create();
            let err = execute_broker_chart(portfolio_chart_args(None), &config, &mut manager)
                .expect_err("context required");
            assert_eq!(classify_error(&err).code, "broker_context_missing");
            assert_eq!(classify_error(&err).exit_code, 10);
            discovery.assert();
        }
    }

    #[test]
    fn portfolio_chart_execution_propagates_backend_and_response_errors() {
        for (response, expected_code) in [
            (
                json!({"errors": [{"message": "forbidden", "extensions": {"code": "FORBIDDEN"}}]}),
                "internal_error",
            ),
            (
                portfolio_chart_response("other-account", "portfolio-1"),
                "broker_response_invalid",
            ),
        ] {
            let tmp = tempfile::tempdir().expect("tempdir");
            let mut server = Server::new();
            let _channel_guard = TestChannelGuard::for_server(&server);
            let _cfg_guard =
                EnvGuard::set("SC_CONFIG_DIR", tmp.path().to_string_lossy().to_string());
            let config = sample_config();
            ensure_runtime_dpop_key(&config);
            let mut manager = SessionManager::new(&config).expect("manager");
            manager
                .save_active(&sample_stored_session(crate::channel::current_env()))
                .expect("session");
            let chart = server
                .mock("POST", "/")
                .match_body(Matcher::PartialJson(
                    json!({"operation_name": "BrokerPortfolioChart"}),
                ))
                .with_header("content-type", "application/json")
                .with_body(response.to_string())
                .expect(1)
                .create();
            let err = execute_broker_chart(
                portfolio_chart_args(Some("portfolio-1")),
                &config,
                &mut manager,
            )
            .expect_err("error");
            assert_eq!(classify_error(&err).code, expected_code, "{err:#}");
            chart.assert();
        }
    }

    #[test]
    fn execute_broker_chart_happy_path_returns_direct_payload() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut server = Server::new();
        let _channel_guard = TestChannelGuard::for_server(&server);
        let _cfg_guard = EnvGuard::set("SC_CONFIG_DIR", tmp.path().to_string_lossy().to_string());
        let config = sample_config();
        ensure_runtime_dpop_key(&config);
        let mut session_manager = SessionManager::new(&config).expect("session manager");
        session_manager
            .save_active(&sample_stored_session(crate::channel::current_env()))
            .expect("save session");
        let expected_auth_header = expected_authorization_header();

        let chart_mock = server
            .mock("POST", "/")
            .match_header("authorization", expected_auth_header)
            .match_body(Matcher::Regex("BrokerChart".to_string()))
            .match_body(Matcher::PartialJson(json!({
                "variables": {
                    "isin": "US0378331005",
                    "timeFrames": ["ONE_MONTH"],
                    "includeYearToDate": true
                }
            })))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{
                    "data": {
                        "timeSeriesBySecurity": [
                            {
                                "isin": "US0378331005",
                                "timeFrame": "ONE_MONTH",
                                "currency": "EUR",
                                "source": "CONSOLIDATED",
                                "closingReferencePoint": {
                                    "midPrice": 184.12,
                                    "timestampUtc": {
                                        "time": "2026-05-22T21:59:59Z"
                                    }
                                },
                                "dataPoints": [
                                    {
                                        "midPrice": 185.01,
                                        "timestampUtc": {
                                            "time": "2026-05-23T09:00:00Z"
                                        }
                                    }
                                ]
                            }
                        ]
                    }
                }"#,
            )
            .create();

        let payload = execute_broker_chart(sample_chart_args(), &config, &mut session_manager)
            .expect("chart payload");

        assert_eq!(payload.get("account_id"), None);
        assert_eq!(
            payload.get("isin").and_then(Value::as_str),
            Some("US0378331005")
        );
        assert_eq!(payload.get("timeframe").and_then(Value::as_str), Some("1m"));
        assert_eq!(
            payload.get("source").and_then(Value::as_str),
            Some("CONSOLIDATED")
        );
        assert_eq!(payload.get("point_count").and_then(Value::as_u64), Some(1));
        chart_mock.assert();
    }

    #[test]
    fn execute_broker_candlesticks_uses_existing_auth_and_direct_backend_data() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut server = Server::new();
        let _channel_guard = TestChannelGuard::for_server(&server);
        let _cfg_guard = EnvGuard::set("SC_CONFIG_DIR", tmp.path().to_string_lossy().to_string());
        let config = sample_config();
        ensure_runtime_dpop_key(&config);
        let mut session_manager = SessionManager::new(&config).expect("session manager");
        session_manager
            .save_active(&sample_stored_session(crate::channel::current_env()))
            .unwrap();
        let mock = server
            .mock("POST", "/")
            .match_header("authorization", expected_authorization_header())
            .match_header("dpop", Matcher::Regex(".+".to_string()))
            .match_body(Matcher::PartialJson(
                json!({"operation_name":"BrokerCandlesticks",
                "variables":{"isin":"US0378331005", "timeFrames":["ONE_MONTH"], "source":"SEIX"}}),
            ))
            .match_body(Matcher::Regex("source: \\$source".to_string()))
            .with_status(200)
            .with_header("content-type", "application/json")
            // Use raw numeric JSON to test precision through the HTTP decoder,
            // not just through an already parsed mapper fixture.
            .with_body(
                r#"{"data":{"candlesticksTimeSeries":{
                "isin":"US0378331005", "currency":"EUR", "source":"SEIX", "candlesticks":[{
                    "timeFrame":"ONE_MONTH", "dataPoints":[{
                        "open":9007199254740993.1234567890123456789,
                        "high":"9007199254740994.1234567890123456789", "low":0.000000000000000123, "close":1e-10,
                        "startTimestamp":{"time":"2026-09-09T05:30:00Z"},
                        "endTimestamp":{"time":"2026-09-09T21:00:00Z"}
                    }]
                }]
            }}}"#,
            )
            .create();
        let payload = crate::broker_candlesticks::execute(
            crate::cli::BrokerCandlesticksArgs {
                isin: " us0378331005 ".to_string(),
                timeframe: crate::cli::BrokerCandlesticksTimeframe::OneMonth,
                quote_source: crate::quote_source::QuoteSource::Seix,
                json: true,
            },
            &config,
            &mut session_manager,
        )
        .unwrap();
        assert_eq!(payload["isin"], "US0378331005");
        assert_eq!(payload["source"], "seix");
        assert_eq!(
            payload["candlesticks"][0]["open"],
            "9007199254740993.1234567890123456789"
        );
        assert_eq!(
            payload["candlesticks"][0]["high"],
            "9007199254740994.1234567890123456789"
        );
        assert_eq!(payload["candlesticks"][0]["low"], "0.000000000000000123");
        assert_eq!(payload["candlesticks"][0]["close"], "0.0000000001");
        assert_eq!(
            payload["candlesticks"][0]["end_time_utc"],
            "2026-09-09T21:00:00.000Z"
        );
        mock.assert();
    }

    #[test]
    fn execute_broker_chart_accepts_lowercase_isin() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut server = Server::new();
        let _channel_guard = TestChannelGuard::for_server(&server);
        let _cfg_guard = EnvGuard::set("SC_CONFIG_DIR", tmp.path().to_string_lossy().to_string());
        let config = sample_config();
        ensure_runtime_dpop_key(&config);
        let mut session_manager = SessionManager::new(&config).expect("session manager");
        session_manager
            .save_active(&sample_stored_session(crate::channel::current_env()))
            .expect("save session");
        let expected_auth_header = expected_authorization_header();

        let chart_mock = server
            .mock("POST", "/")
            .match_header("authorization", expected_auth_header)
            .match_body(Matcher::Regex("BrokerChart".to_string()))
            .match_body(Matcher::PartialJson(json!({
                "variables": {
                    "isin": "US0378331005",
                    "timeFrames": ["ONE_MONTH"],
                    "includeYearToDate": true
                }
            })))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{
                    "data": {
                        "timeSeriesBySecurity": [
                            {
                                "isin": "US0378331005",
                                "timeFrame": "ONE_MONTH",
                                "currency": "EUR",
                                "source": "CONSOLIDATED",
                                "closingReferencePoint": {
                                    "midPrice": 184.12,
                                    "timestampUtc": {
                                        "time": "2026-05-22T21:59:59Z"
                                    }
                                },
                                "dataPoints": []
                            }
                        ]
                    }
                }"#,
            )
            .create();

        let payload = execute_broker_chart(
            BrokerChartArgs {
                isin: Some("us0378331005".to_string()),
                portfolio_id: None,
                timeframe: BrokerChartTimeframe::OneMonth,
                json: true,
            },
            &config,
            &mut session_manager,
        )
        .expect("chart payload");

        assert_eq!(
            payload.get("isin").and_then(Value::as_str),
            Some("US0378331005")
        );
        assert_eq!(payload.get("point_count").and_then(Value::as_u64), Some(0));
        chart_mock.assert();
    }

    #[test]
    fn execute_broker_chart_reports_unavailable_requested_timeframe() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut server = Server::new();
        let _channel_guard = TestChannelGuard::for_server(&server);
        let _cfg_guard = EnvGuard::set("SC_CONFIG_DIR", tmp.path().to_string_lossy().to_string());
        let config = sample_config();
        ensure_runtime_dpop_key(&config);
        let mut session_manager = SessionManager::new(&config).expect("session manager");
        session_manager
            .save_active(&sample_stored_session(crate::channel::current_env()))
            .expect("save session");
        let expected_auth_header = expected_authorization_header();

        let chart_mock = server
            .mock("POST", "/")
            .match_header("authorization", expected_auth_header)
            .match_body(Matcher::Regex("BrokerChart".to_string()))
            .match_body(Matcher::PartialJson(json!({
                "variables": {
                    "isin": "US0378331005",
                    "timeFrames": ["TWO_DAYS"],
                    "includeYearToDate": true
                }
            })))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{
                    "data": {
                        "timeSeriesBySecurity": [
                            {
                                "isin": "US0378331005",
                                "timeFrame": "ONE_MONTH",
                                "currency": "EUR",
                                "source": "CONSOLIDATED",
                                "closingReferencePoint": {},
                                "dataPoints": []
                            }
                        ]
                    }
                }"#,
            )
            .create();

        let err = execute_broker_chart(
            BrokerChartArgs {
                isin: Some("us0378331005".to_string()),
                portfolio_id: None,
                timeframe: BrokerChartTimeframe::OneDay,
                json: true,
            },
            &config,
            &mut session_manager,
        )
        .unwrap_err();

        assert_eq!(
            err.to_string(),
            "Chart data is unavailable for ISIN 'US0378331005' in the '1d' timeframe."
        );
        let classified = classify_error(&err);
        assert_eq!(classified.code, "broker_chart_data_unavailable");
        assert_eq!(classified.exit_code, 10);
        chart_mock.assert();
    }

    #[test]
    fn execute_broker_candlesticks_rejects_http_graphql_and_invalid_data() {
        for (status, body, expected) in [
            (401, json!({}), "GraphQL HTTP error 401"),
            (403, json!({}), "GraphQL HTTP error 403"),
            (
                200,
                json!({"data":{"candlesticksTimeSeries":{
                "isin":"US0378331005", "currency":"EUR",
                "candlesticks":[{"timeFrame":"ONE_MONTH", "dataPoints":[]}]
            }}, "errors":[{"message":"Unavailable", "extensions":{"code":"INTERNAL_SERVER_ERROR"}}]}),
                "GraphQL returned errors",
            ),
            (
                200,
                json!({"data":{"candlesticksTimeSeries":{"isin":[]}}}),
                "Broker response invalid: candlesticks response could not be mapped",
            ),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let mut server = Server::new();
            let _channel_guard = TestChannelGuard::for_server(&server);
            let _cfg_guard =
                EnvGuard::set("SC_CONFIG_DIR", tmp.path().to_string_lossy().to_string());
            let config = sample_config();
            ensure_runtime_dpop_key(&config);
            let mut session_manager = SessionManager::new(&config).unwrap();
            session_manager
                .save_active(&sample_stored_session(crate::channel::current_env()))
                .unwrap();
            let mock = server
                .mock("POST", "/")
                .match_header("authorization", expected_authorization_header())
                .match_body(Matcher::Regex("BrokerCandlesticks".to_string()))
                .with_status(status)
                .with_header("content-type", "application/json")
                .with_body(body.to_string())
                .expect(1)
                .create();
            let error = crate::broker_candlesticks::execute(
                crate::cli::BrokerCandlesticksArgs {
                    isin: "US0378331005".to_string(),
                    timeframe: crate::cli::BrokerCandlesticksTimeframe::OneMonth,
                    quote_source: crate::quote_source::QuoteSource::Consolidated,
                    json: true,
                },
                &config,
                &mut session_manager,
            )
            .unwrap_err();
            assert!(error.to_string().contains(expected), "{error}");
            if expected.starts_with("Broker response invalid") {
                assert_eq!(classify_error(&error).code, "broker_response_invalid");
            }
            mock.assert();
        }
    }

    #[test]
    fn execute_broker_chart_maps_ytd_alias_to_year_to_date() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut server = Server::new();
        let _channel_guard = TestChannelGuard::for_server(&server);
        let _cfg_guard = EnvGuard::set("SC_CONFIG_DIR", tmp.path().to_string_lossy().to_string());
        let config = sample_config();
        ensure_runtime_dpop_key(&config);
        let mut session_manager = SessionManager::new(&config).expect("session manager");
        session_manager
            .save_active(&sample_stored_session(crate::channel::current_env()))
            .expect("save session");
        let expected_auth_header = expected_authorization_header();

        let chart_mock = server
            .mock("POST", "/")
            .match_header("authorization", expected_auth_header)
            .match_body(Matcher::Regex("BrokerChart".to_string()))
            .match_body(Matcher::PartialJson(json!({
                "variables": {
                    "isin": "US0378331005",
                    "timeFrames": ["YEAR_TO_DATE"],
                    "includeYearToDate": true
                }
            })))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{
                    "data": {
                        "timeSeriesBySecurity": [
                            {
                                "isin": "US0378331005",
                                "timeFrame": "YEAR_TO_DATE",
                                "currency": "EUR",
                                "source": "CONSOLIDATED",
                                "closingReferencePoint": {
                                    "midPrice": 184.12,
                                    "timestampUtc": {
                                        "time": "2026-05-22T21:59:59Z"
                                    }
                                },
                                "dataPoints": []
                            }
                        ]
                    }
                }"#,
            )
            .create();

        let payload = execute_broker_chart(
            BrokerChartArgs {
                isin: Some("US0378331005".to_string()),
                portfolio_id: None,
                timeframe: BrokerChartTimeframe::YearToDate,
                json: true,
            },
            &config,
            &mut session_manager,
        )
        .expect("chart payload");

        assert_eq!(
            payload.get("timeframe").and_then(Value::as_str),
            Some("ytd")
        );
        assert_eq!(payload.get("point_count").and_then(Value::as_u64), Some(0));
        chart_mock.assert();
    }

    #[test]
    fn execute_broker_quote_preserves_soft_success_for_checksum_valid_unknown_isin() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut server = Server::new();
        let _channel_guard = TestChannelGuard::for_server(&server);
        let _cfg_guard = EnvGuard::set("SC_CONFIG_DIR", tmp.path().to_string_lossy().to_string());
        let config = sample_config();
        ensure_runtime_dpop_key(&config);
        let mut session_manager = SessionManager::new(&config).expect("session manager");
        session_manager
            .save_active(&sample_stored_session(crate::channel::current_env()))
            .expect("save session");
        let expected_auth_header = expected_authorization_header();

        let quote_mock = server
            .mock("POST", "/")
            .match_header("authorization", expected_auth_header)
            .match_body(Matcher::Regex("BrokerQuote".to_string()))
            .match_body(Matcher::PartialJson(json!({
                "variables": {
                    "accountId": "person-1",
                    "portfolioId": "portfolio-1",
                    "isin": "LU2903252406",
                    "includeYearToDate": false
                }
            })))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{
                    "data": {
                        "account": {
                            "brokerPortfolio": {
                                "security": {
                                    "id": "security-unknown-1",
                                    "isin": "LU2903252406",
                                    "name": "LU2903252406",
                                    "type": "EQ",
                                    "quoteTick": null
                                }
                            }
                        }
                    }
                }"#,
            )
            .create();

        let payload = execute_broker_quote(
            BrokerQuoteArgs {
                portfolio_id: Some("portfolio-1".to_string()),
                isin: "LU2903252406".to_string(),
                include_year_to_date: false,
                quote_source: None,
                json: true,
            },
            &config,
            &mut session_manager,
        )
        .expect("quote payload");

        assert_eq!(
            payload.pointer("/result/isin").and_then(Value::as_str),
            Some("LU2903252406")
        );
        assert_eq!(
            payload
                .pointer("/result/security_id")
                .and_then(Value::as_str),
            Some("security-unknown-1")
        );
        assert_eq!(
            payload.pointer("/result/quote_mid_price"),
            Some(&Value::Null)
        );
        assert_eq!(payload.pointer("/result/quote_tick_id"), Some(&Value::Null));
        quote_mock.assert();
    }

    #[test]
    fn execute_broker_chart_rejects_invalid_isin_before_network() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let server = Server::new();
        let _channel_guard = TestChannelGuard::for_server(&server);
        let _cfg_guard = EnvGuard::set("SC_CONFIG_DIR", tmp.path().to_string_lossy().to_string());
        let config = sample_config();
        ensure_runtime_dpop_key(&config);
        let mut session_manager = SessionManager::new(&config).expect("session manager");
        session_manager
            .save_active(&sample_stored_session(crate::channel::current_env()))
            .expect("save session");

        let err = execute_broker_chart(
            BrokerChartArgs {
                isin: Some("US0378331006".to_string()),
                portfolio_id: None,
                timeframe: BrokerChartTimeframe::OneMonth,
                json: true,
            },
            &config,
            &mut session_manager,
        )
        .expect_err("invalid isin should fail locally");

        assert!(err.to_string().contains("field 'isin'"));
        assert!(err.to_string().contains("valid ISIN"));
    }

    #[test]
    fn execute_broker_transaction_details_maps_transaction_not_found_error() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut server = Server::new();
        let _channel_guard = TestChannelGuard::for_server(&server);
        let _cfg_guard = EnvGuard::set("SC_CONFIG_DIR", tmp.path().to_string_lossy().to_string());
        let config = sample_config();
        ensure_runtime_dpop_key(&config);
        let mut session_manager = SessionManager::new(&config).expect("session manager");
        session_manager
            .save_active(&sample_stored_session(crate::channel::current_env()))
            .expect("save session");
        let expected_auth_header = expected_authorization_header();

        let transaction_mock = server
            .mock("POST", "/")
            .match_header("authorization", expected_auth_header)
            .match_body(Matcher::Regex("BrokerTransactionDetails".to_string()))
            .match_body(Matcher::PartialJson(json!({
                "variables": {
                    "accountId": "person-1",
                    "portfolioId": "portfolio-1",
                    "transactionId": "not-a-real-transaction-id"
                }
            })))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{
                    "errors": [
                        {
                            "message": "Transaction with ID not-a-real-transaction-id not found",
                            "extensions": {
                                "code": "BAD_REQUEST"
                            },
                            "validationErrors": {
                                "errorCode": "TransactionNotFound"
                            }
                        }
                    ]
                }"#,
            )
            .create();

        let err = execute_broker_transaction_details(
            BrokerTransactionDetailsArgs {
                portfolio_id: Some("portfolio-1".to_string()),
                transaction_id: "not-a-real-transaction-id".to_string(),
                json: true,
            },
            &config,
            &mut session_manager,
        )
        .expect_err("transaction not found should be classified");

        assert_eq!(
            err.to_string(),
            "Broker transaction not found: field 'transaction_id' was not found"
        );
        assert_eq!(classify_error(&err).code, "broker_transaction_not_found");
        transaction_mock.assert();
    }
    include!("broker_query_execution_trailing_tests.rs");
}
