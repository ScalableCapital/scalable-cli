use std::collections::HashSet;

use anyhow::{Result, ensure};
use clap::{Args, ValueEnum};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json, value::RawValue};

use crate::{
    active_session, broker_queries::normalize_broker_isin, channel, config::AppConfig,
    graphql::execute_graphql_typed, identity::session_refresh::execute_with_refresh_retry,
    quote_source::QuoteSource, session::SessionManager,
};

#[derive(Debug, Args)]
pub struct MatrixArgs {
    #[arg(long, help = "Security ISIN")]
    pub isin: String,
    #[arg(long, value_enum, help = "Calendar granularity (default: all)")]
    granularity: Option<Granularity>,
    #[arg(long, value_enum, default_value = "consolidated", ignore_case = true)]
    quote_source: QuoteSource,
    #[arg(long, help = "Print compact JSON")]
    pub json: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, ValueEnum, Deserialize, Serialize)]
#[serde(rename_all = "UPPERCASE")]
enum Granularity {
    Monthly,
    Quarterly,
    Yearly,
}

const QUERY: &str = r#"
query BrokerPerformanceMatrix($isin: ID!, $source: MarketDataSource!, $granularity: FinancialInstrumentPerformanceGranularity) {
  financialInstruments(isins: [$isin]) { items {
    isin
    performanceMatrix(source: $source, granularity: $granularity) {
      isin source currency performances { granularity performances {
        year absolutePerformance relativePerformance
        ... on FinancialInstrumentQuarterlyPerformance { quarter: period }
        ... on FinancialInstrumentMonthlyPerformance { month: period }
      } }
    }
  } }
}"#;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Response {
    financial_instruments: Instruments,
}

#[derive(Deserialize)]
struct Instruments {
    items: Vec<Instrument>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Instrument {
    isin: String,
    #[serde(deserialize_with = "deserialize_present_option")]
    performance_matrix: Option<Matrix>,
}

// Option<T> fields normally accept a missing field as None. Here the API's
// explicit null means unavailable, so a missing field must remain an error.
fn deserialize_present_option<'de, D, T>(
    deserializer: D,
) -> std::result::Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer)
}

#[derive(Deserialize)]
struct Matrix {
    isin: String,
    source: String,
    currency: String,
    performances: Vec<Group>,
}

#[derive(Deserialize)]
struct Group {
    granularity: Granularity,
    performances: Vec<Entry>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Entry {
    year: i32,
    month: Option<String>,
    quarter: Option<String>,
    absolute_performance: Box<RawValue>,
    relative_performance: Box<RawValue>,
}

#[derive(Serialize)]
struct MatrixOutput {
    isin: String,
    source: String,
    matrix: Option<MatrixDataOutput>,
}

#[derive(Serialize)]
struct MatrixDataOutput {
    currency: String,
    performances: Vec<GroupOutput>,
}

#[derive(Serialize)]
struct GroupOutput {
    granularity: Granularity,
    performances: Vec<EntryOutput>,
}

#[derive(Serialize)]
struct EntryOutput {
    year: i32,
    #[serde(skip_serializing_if = "Option::is_none")]
    period: Option<String>,
    absolute_performance: String,
    relative_performance: String,
}

fn decimal(raw: &RawValue) -> Result<String> {
    let token = raw.get();
    let value = if token.starts_with('"') {
        serde_json::from_str::<String>(token)?
    } else {
        token.to_owned()
    };

    let is_number = matches!(
        serde_json::from_str::<&RawValue>(&value),
        Ok(number) if number.get() == value
    ) && value
        .as_bytes()
        .first()
        .is_some_and(|byte| matches!(byte, b'-' | b'0'..=b'9'));
    ensure!(is_number, "Broker response invalid: expected a decimal");

    Ok(value)
}

fn performance_period(group: Granularity, entry: &Entry) -> Result<Option<String>> {
    match (group, &entry.month, &entry.quarter) {
        (Granularity::Monthly, Some(month), None) => Ok(Some(month.clone())),
        (Granularity::Quarterly, None, Some(quarter)) => Ok(Some(quarter.clone())),
        (Granularity::Yearly, None, None) => Ok(None),
        _ => anyhow::bail!("Broker response invalid: unexpected performance period"),
    }
}

fn project_entry(group: Granularity, entry: Entry) -> Result<EntryOutput> {
    Ok(EntryOutput {
        year: entry.year,
        period: performance_period(group, &entry)?,
        absolute_performance: decimal(&entry.absolute_performance)?,
        relative_performance: decimal(&entry.relative_performance)?,
    })
}

fn project_group(group: Group, filter: Option<Granularity>) -> Result<GroupOutput> {
    ensure!(
        filter.is_none_or(|requested| requested == group.granularity),
        "Broker response invalid: unexpected granularity"
    );

    let performances = group
        .performances
        .into_iter()
        .map(|entry| project_entry(group.granularity, entry))
        .collect::<Result<Vec<_>>>()?;
    let mut seen_periods = HashSet::with_capacity(performances.len());
    for entry in &performances {
        ensure!(
            seen_periods.insert((entry.year, entry.period.as_deref())),
            "Broker response invalid: duplicate performance period"
        );
    }

    Ok(GroupOutput {
        granularity: group.granularity,
        performances,
    })
}

fn unavailable(isin: &str, source: QuoteSource) -> MatrixOutput {
    MatrixOutput {
        isin: isin.to_owned(),
        source: source.as_cli_value().to_owned(),
        matrix: None,
    }
}

fn project(
    response: Response,
    isin: &str,
    source: QuoteSource,
    filter: Option<Granularity>,
) -> Result<Value> {
    let mut items = response.financial_instruments.items;
    if items.is_empty() {
        return serde_json::to_value(unavailable(isin, source)).map_err(Into::into);
    }

    ensure!(
        items.len() == 1 && items[0].isin == isin,
        "Broker response invalid: unexpected security"
    );

    let Some(matrix) = items.pop().and_then(|item| item.performance_matrix) else {
        return serde_json::to_value(unavailable(isin, source)).map_err(Into::into);
    };

    ensure!(
        matrix.isin == isin && matrix.source == source.as_graphql(),
        "Broker response invalid: unexpected matrix identity"
    );
    ensure!(
        !matrix.currency.trim().is_empty(),
        "Broker response invalid: matrix currency is empty"
    );

    let mut seen_granularities = HashSet::with_capacity(matrix.performances.len());
    let performances = matrix
        .performances
        .into_iter()
        .map(|group| {
            ensure!(
                seen_granularities.insert(group.granularity),
                "Broker response invalid: duplicate performance granularity"
            );
            project_group(group, filter)
        })
        .collect::<Result<Vec<_>>>()?;

    serde_json::to_value(MatrixOutput {
        isin: isin.to_owned(),
        source: source.as_cli_value().to_owned(),
        matrix: Some(MatrixDataOutput {
            currency: matrix.currency,
            performances,
        }),
    })
    .map_err(Into::into)
}

pub(crate) fn execute(
    args: MatrixArgs,
    config: &AppConfig,
    manager: &mut SessionManager,
) -> Result<Value> {
    let isin = normalize_broker_isin(&args.isin, "isin")?;
    let vars =
        json!({"isin":isin,"source":args.quote_source.as_graphql(),"granularity":args.granularity});
    let opts = channel::current_dpop_runtime_options(config);
    let env = active_session::resolve_active_env(manager)?;
    let cfg = channel::current_env_config();
    let loaded = active_session::load_active_session(manager, env, &cfg, &opts)?;
    let mut session = loaded.session;
    let response = execute_with_refresh_retry(
        manager,
        env,
        &cfg,
        &mut session,
        loaded.access_context,
        &opts,
        |token| {
            execute_graphql_typed(
                &cfg.graphql_url,
                token,
                QUERY,
                &vars,
                Some("BrokerPerformanceMatrix"),
                loaded.access_context,
                &opts,
            )
            .map_err(|error| {
                if error.downcast_ref::<serde_json::Error>().is_some() {
                    anyhow::anyhow!(
                        "Broker response invalid: performance matrix response could not be mapped"
                    )
                } else {
                    error
                }
            })
        },
    )?;
    project(response, &isin, args.quote_source, args.granularity)
}

#[cfg(test)]
mod tests;
