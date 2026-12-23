//! Authenticated, portfolio-independent quote snapshots.

use std::collections::{HashMap, HashSet};

use anyhow::{Error, Result};
use clap::ValueEnum;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json, value::RawValue};

use crate::active_session::{load_active_session, resolve_active_env};
use crate::config::AppConfig;
use crate::diagnostic::Diagnostic;
use crate::graphql::execute_graphql_typed;
use crate::identity::session_refresh::execute_with_refresh_retry;
use crate::quote_source::QuoteSource;
use crate::session::SessionManager;

const MAX_QUOTE_ISINS: usize = 100;
const MAX_PRICE_TOKEN_BYTES: usize = 4096;

#[derive(Debug, clap::Args)]
#[command(about = "Read quote snapshots for one or more ISINs", long_about = format!(
    "Read quote snapshots for up to {MAX_QUOTE_ISINS} distinct ISINs. Login required; no portfolio selection needed. Repeat --isin or separate values with commas. Duplicates are removed in first-seen order. Results distinguish available, not-found and unavailable quotes. Use timestamp_utc to assess quote age."
))]
pub(crate) struct Args {
    #[arg(
        long,
        required = true,
        value_delimiter = ',',
        help = "ISIN (repeatable or comma-separated)"
    )]
    isin: Vec<String>,
    #[arg(
        long,
        value_enum,
        default_value_t = QuoteSource::default(),
        ignore_case = true,
        help = "Quote source for the entire batch (aliases: gettex, eix, vestima)"
    )]
    quote_source: QuoteSource,
    #[arg(long, help = "Print a JSON envelope")]
    pub(crate) json: bool,
}

impl Args {
    pub(crate) fn validate(&self) -> Result<()> {
        Request::new(&self.isin, self.quote_source).map(|_| ())
    }
}

#[derive(Debug)]
struct Request {
    isins: Vec<String>,
    source: QuoteSource,
}

impl Request {
    fn new(values: &[String], source: QuoteSource) -> Result<Self> {
        let mut seen = HashSet::new();
        let mut isins = Vec::new();
        for raw in values {
            let isin = crate::isin::normalize(raw).ok_or_else(|| {
                invalid_input("Each --isin element must be a non-empty, checksum-valid ISIN.")
            })?;
            if seen.insert(isin.clone()) {
                isins.push(isin);
            }
        }
        if isins.is_empty() {
            return Err(invalid_input("Provide at least one ISIN with --isin."));
        }
        if isins.len() > MAX_QUOTE_ISINS {
            return Err(invalid_input(format!(
                "Received {} distinct ISINs; maximum is {MAX_QUOTE_ISINS}.",
                isins.len()
            )));
        }
        Ok(Self { isins, source })
    }
}

fn invalid_input(message: impl Into<String>) -> Error {
    Error::new(Diagnostic::new(
        "invalid_input",
        10,
        message,
        vec![format!(
            "Use --isin ISIN or repeat --isin; maximum {MAX_QUOTE_ISINS} distinct ISINs."
        )],
    ))
}

fn invalid_response() -> Error {
    Error::new(Diagnostic::new(
        "quotes_response_invalid",
        30,
        "Backend response did not match the quotes contract.",
        vec!["Retry the lookup. If it persists, report the response-contract failure.".into()],
    ))
}

pub(crate) fn capability_metadata() -> Value {
    json!({"requires_login": true, "requires_portfolio": false,
        "max_isins": MAX_QUOTE_ISINS, "result_collection": true,
        "quote_source": {
            "flag": "--quote-source", "scope": "batch", "case_insensitive": true,
            "default": QuoteSource::default().as_graphql(),
            "values": QuoteSource::value_variants().iter().map(|s| s.as_graphql()).collect::<Vec<_>>(),
            "aliases": {"gettex": "MUNC", "eix": "SEIX", "vestima": "XVES"}
        },
        "item_statuses": ["ok", "not_found", "quote_unavailable"]})
}

const QUERY: &str = r#"query Quotes($isins: [ID!]!, $quoteSource: MarketDataSource!) {
  financialInstruments(isins: $isins) {
    items {
      isin
      name
      type
      quoteTick(source: $quoteSource) {
        isin
        venue
        midPrice
        bidPrice
        askPrice
        currency
        timestampUtc { time }
        isOutdated
      }
    }
  }
}"#;

pub(crate) fn execute(
    args: Args,
    config: &AppConfig,
    sessions: &mut SessionManager,
) -> Result<Payload> {
    // Direct callers also validate before session I/O.
    let request = Request::new(&args.isin, args.quote_source)?;
    let dpop_options = crate::channel::current_dpop_runtime_options(config);
    let env = resolve_active_env(sessions)?;
    let env_cfg = crate::channel::current_env_config();
    let loaded = load_active_session(sessions, env, &env_cfg, &dpop_options)?;
    let mut session = loaded.session;
    let variables = json!({"isins": request.isins, "quoteSource": request.source.as_graphql()});
    let data: Box<RawValue> = execute_with_refresh_retry(
        sessions,
        env,
        &env_cfg,
        &mut session,
        loaded.access_context,
        &dpop_options,
        |token| {
            execute_graphql_typed(
                &env_cfg.graphql_url,
                token,
                QUERY,
                &variables,
                Some("Quotes"),
                loaded.access_context,
                &dpop_options,
            )
        },
    )?;
    // Interpret only response data here. Shared transport/security failures
    // propagate unchanged, even if their underlying cause is a JSON error.
    let response = serde_json::from_str(data.get()).map_err(|_| invalid_response())?;
    project(&request, response)
}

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
    name: String,
    #[serde(rename = "type")]
    security_type: String,
    // Required raw value distinguishes an omitted field from explicit null.
    quote_tick: Box<RawValue>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Tick {
    isin: String,
    venue: String,
    mid_price: Box<RawValue>,
    bid_price: Box<RawValue>,
    ask_price: Box<RawValue>,
    currency: String,
    timestamp_utc: Timestamp,
    is_outdated: bool,
}

#[derive(Deserialize)]
struct Timestamp {
    time: String,
}

#[derive(Debug, Serialize)]
pub(crate) struct Payload {
    requested_quote_source: &'static str,
    items: Vec<Item>,
}

#[derive(Debug, Serialize)]
struct Item {
    isin: String,
    name: Option<String>,
    security_type: Option<String>,
    status: Status,
    quote: Option<Quote>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "snake_case")]
enum Status {
    Ok,
    NotFound,
    QuoteUnavailable,
}

#[derive(Debug, Serialize)]
struct Quote {
    venue: String,
    mid_price: String,
    bid_price: String,
    ask_price: String,
    currency: String,
    timestamp_utc: String,
    is_outdated: bool,
}

fn project(request: &Request, response: Response) -> Result<Payload> {
    let mut indexed = HashMap::new();
    for instrument in response.financial_instruments.items {
        let isin = crate::isin::normalize(&instrument.isin).ok_or_else(invalid_response)?;
        if !request.isins.contains(&isin)
            || indexed.contains_key(&isin)
            || instrument.name.trim().is_empty()
            || instrument.security_type.trim().is_empty()
        {
            return Err(invalid_response());
        }
        let quote = if instrument.quote_tick.get() == "null" {
            None
        } else {
            let tick: Tick = serde_json::from_str(instrument.quote_tick.get())
                .map_err(|_| invalid_response())?;
            if crate::isin::normalize(&tick.isin).as_ref() != Some(&isin)
                || tick.currency.trim().is_empty()
                || tick.timestamp_utc.time.trim().is_empty()
            {
                return Err(invalid_response());
            }
            crate::quote_source::validate_quote_venue(Some(&tick.venue))
                .map_err(|_| invalid_response())?;
            Some(Quote {
                venue: tick.venue,
                mid_price: price(&tick.mid_price)?,
                bid_price: price(&tick.bid_price)?,
                ask_price: price(&tick.ask_price)?,
                currency: tick.currency,
                timestamp_utc: tick.timestamp_utc.time,
                is_outdated: tick.is_outdated,
            })
        };
        let status = if quote.is_some() {
            Status::Ok
        } else {
            Status::QuoteUnavailable
        };
        indexed.insert(
            isin.clone(),
            Item {
                isin,
                name: Some(instrument.name),
                security_type: Some(instrument.security_type),
                status,
                quote,
            },
        );
    }
    let items = request
        .isins
        .iter()
        .map(|isin| {
            indexed.remove(isin).unwrap_or_else(|| Item {
                isin: isin.clone(),
                name: None,
                security_type: None,
                status: Status::NotFound,
                quote: None,
            })
        })
        .collect();
    Ok(Payload {
        requested_quote_source: request.source.as_graphql(),
        items,
    })
}

fn price(raw: &RawValue) -> Result<String> {
    let token = raw.get();
    if token.len() > MAX_PRICE_TOKEN_BYTES {
        return Err(invalid_response());
    }
    let text = if token.starts_with('"') {
        serde_json::from_str::<String>(token).map_err(|_| invalid_response())?
    } else {
        token.to_string()
    };
    if !is_decimal(&text) {
        return Err(invalid_response());
    }
    Ok(text)
}

// Validate spelling only: no floating point, normalization or exponent expansion.
fn is_decimal(text: &str) -> bool {
    let bytes = text.as_bytes();
    let mut i = usize::from(matches!(bytes.first(), Some(b'+' | b'-')));
    let integer_start = i;
    while bytes.get(i).is_some_and(u8::is_ascii_digit) {
        i += 1;
    }
    if i == integer_start {
        return false;
    }
    if bytes.get(i) == Some(&b'.') {
        i += 1;
        let fraction_start = i;
        while bytes.get(i).is_some_and(u8::is_ascii_digit) {
            i += 1;
        }
        if i == fraction_start {
            return false;
        }
    }
    if matches!(bytes.get(i), Some(b'e' | b'E')) {
        i += 1;
        if matches!(bytes.get(i), Some(b'+' | b'-')) {
            i += 1;
        }
        let exponent_start = i;
        while bytes.get(i).is_some_and(u8::is_ascii_digit) {
            i += 1;
        }
        if i == exponent_start {
            return false;
        }
    }
    i == bytes.len()
}

pub(crate) fn render(payload: &Payload) -> Vec<String> {
    let mut lines = Vec::new();
    for item in &payload.items {
        if !lines.is_empty() {
            lines.push(String::new());
        }
        lines.push(format!("isin: {}", item.isin));
        if let Some(name) = &item.name {
            lines.push(format!("name: {name}"));
        }
        if let Some(kind) = &item.security_type {
            lines.push(format!("security_type: {kind}"));
        }
        let status = match item.status {
            Status::Ok => "ok",
            Status::NotFound => "not_found (instrument not found)",
            Status::QuoteUnavailable => "quote_unavailable (no quote available)",
        };
        lines.push(format!("status: {status}"));
        if let Some(quote) = &item.quote {
            lines.extend([
                format!("venue: {}", quote.venue),
                format!("currency: {}", quote.currency),
                format!("mid_price: {}", quote.mid_price),
                format!("bid_price: {}", quote.bid_price),
                format!("ask_price: {}", quote.ask_price),
                format!("timestamp_utc: {}", quote.timestamp_utc),
            ]);
        }
    }
    lines
}

#[cfg(test)]
mod tests;
