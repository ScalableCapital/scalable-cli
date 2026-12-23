use anyhow::{Result, anyhow};
use serde_json::{Value, json};

use crate::broker_queries::{
    BrokerInput, normalize_optional_non_empty_string, timestamp_value_or_null,
};
use crate::platform::timestamp::Timestamp;

pub(crate) const PAGINATION_HELP: &str = "Pagination:
  count and crypto.count are the numbers of items returned in items and crypto.items.
  total and crypto.total are deprecated upstream page-count fields, not all-pages counts.
  Follow cursor with --cursor and crypto.cursor independently with --crypto-cursor
  until each is null. Keep the same filters; do not infer completion from total or page length.";

const VALID_BROKER_TRANSACTION_TYPE_FILTERS: &[&str] = &[
    "BUY",
    "SELL",
    "SAVINGS_PLAN",
    "DEPOSIT",
    "WITHDRAWAL",
    "DISTRIBUTION",
    "FEE",
    "INTEREST",
    "TAX",
    "TAX_RETURN",
    "SWAP_IN",
    "SWAP_OUT",
    "TRANSFER_IN",
    "TRANSFER_OUT",
    "CURRENCY_SWITCH_BUY",
    "CURRENCY_SWITCH_SELL",
    "CASH_TRANSFER_IN",
    "CASH_TRANSFER_OUT",
    "POCKET_MONEY",
    "REINVESTMENT",
    "REINVESTMENT_DISTRIBUTION",
    "REINVESTMENT_POCKET_MONEY",
];

const VALID_BROKER_TRANSACTION_STATUSES: &[&str] = &[
    "CREATED",
    "REQUESTED",
    "PENDING",
    "PARTIAL_FILLED",
    "FILLED",
    "SETTLED",
    "CANCELLED",
    "CANCEL_REQUESTED",
    "EXPIRED",
    "REJECTED",
    "CONFIRMED",
];

// The crypto backend accepts fewer types than the shared GraphQL input enum.
// Reinvestment filters are also excluded: the API drops them before forwarding.
const CRYPTO_TRANSACTION_TYPE_FILTERS: &[&str] = &[
    "BUY",
    "SELL",
    "SAVINGS_PLAN",
    "TRANSFER_IN",
    "TRANSFER_OUT",
    "CURRENCY_SWITCH_BUY",
    "CURRENCY_SWITCH_SELL",
];

const CRYPTO_TRANSACTION_STATUSES: &[&str] = &[
    "REQUESTED",
    "PENDING",
    "PARTIAL_FILLED",
    "FILLED",
    "SETTLED",
    "CANCELLED",
    "CANCEL_REQUESTED",
    "EXPIRED",
    "REJECTED",
    "CONFIRMED",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NormalizedBrokerTransactionsQueryInput {
    pub(crate) page_size: u16,
    pub(crate) cursor: Option<String>,
    pub(crate) crypto_cursor: Option<String>,
    pub(crate) type_filter: Option<Vec<String>>,
    pub(crate) status: Option<Vec<String>>,
    pub(crate) search_term: Option<String>,
    pub(crate) from_time_seconds: Option<i64>,
    pub(crate) to_time_seconds: Option<i64>,
    pub(crate) isin: Option<String>,
    pub(crate) crypto_ticker: Option<String>,
    pub(crate) include_reinvestment_subtypes: bool,
}

impl NormalizedBrokerTransactionsQueryInput {
    fn includes_securities(&self) -> bool {
        self.crypto_ticker.is_none() || self.isin.is_some()
    }

    fn includes_crypto(&self) -> bool {
        (self.isin.is_none() || self.crypto_ticker.is_some())
            && self.type_filter.as_ref().is_none_or(|types| {
                types
                    .iter()
                    .any(|kind| CRYPTO_TRANSACTION_TYPE_FILTERS.contains(&kind.as_str()))
            })
            && self.status.as_ref().is_none_or(|statuses| {
                statuses
                    .iter()
                    .any(|status| CRYPTO_TRANSACTION_STATUSES.contains(&status.as_str()))
            })
    }
}

pub(crate) fn broker_transactions_type_filter_help() -> String {
    format_enum_filter_help(
        "Transaction type filter (repeatable). Accepted values",
        VALID_BROKER_TRANSACTION_TYPE_FILTERS,
        "Input is normalized, so values like `buy`, `cash transfer in`, and `cash-transfer-in` are accepted.",
    )
}

pub(crate) fn broker_transactions_status_help() -> String {
    format_enum_filter_help(
        "Transaction status filter (repeatable). Accepted values",
        VALID_BROKER_TRANSACTION_STATUSES,
        "Input is normalized, so values like `filled` and `partial filled` are accepted.",
    )
}

pub(crate) const BROKER_TRANSACTIONS_QUERY: &str = r#"
query BrokerTransactions(
  $accountId: ID!
  $portfolioId: ID!
  $brokerInput: BrokerTransactionInput!
  $cryptoInput: CryptoTransactionInput!
  $includeSecurities: Boolean!
  $includeCrypto: Boolean!
) {
  account(id: $accountId) {
    brokerPortfolio(id: $portfolioId) {
      moreTransactions(input: $brokerInput) @include(if: $includeSecurities) {
        cursor
        total
        transactions {
          __typename
          id
          currency
          type
          status
          isCancellation
          lastEventDateTime
          description
          custodian
          ... on BrokerSecurityTransactionSummary {
            isin
            securityTransactionType
            quantity
            amount
            side
            limitPrice
            stopPrice
          }
          ... on BrokerCashTransactionSummary {
            relatedIsin
            cashTransactionType
            amount
          }
          ... on BrokerNonTradeSecurityTransactionSummary {
            isin
            nonTradeSecurityTransactionType
            quantity
            amount
          }
          ... on BrokerEltifTransactionSummary {
            isin
            securityTransactionType
            eltifQuantity
            amount
            side
          }
        }
      }
      crypto @include(if: $includeCrypto) {
        moreTransactions(input: $cryptoInput) {
          cursor
          total
          transactions {
            __typename
            id
            currency
            type
            status
            lastEventDateTime
            description
            ... on CryptoSecurityTransactionSummary {
              ticker
              securityTransactionType
              coinQuantity
              quantity
              amount
              side
            }
            ... on CryptoNonTradeSecurityTransactionSummary {
              nonTradeSecurityTransactionType
              coinQuantity
              quantity
              amount
            }
          }
        }
      }
    }
  }
}
"#;

#[allow(clippy::too_many_arguments)]
pub(crate) fn normalize_broker_transactions_query_input(
    page_size: u16,
    cursor: Option<&str>,
    crypto_cursor: Option<&str>,
    type_filter: &[String],
    status: &[String],
    search_term: Option<&str>,
    from_time: Option<&str>,
    to_time: Option<&str>,
    isin: Option<&str>,
    crypto_ticker: Option<&str>,
    include_reinvestment_subtypes: bool,
) -> Result<NormalizedBrokerTransactionsQueryInput> {
    if page_size == 0 || page_size > 100 {
        return Err(anyhow!(
            "Broker input invalid: field 'page_size' must be between 1 and 100"
        ));
    }

    let normalized_cursor = normalize_optional_non_empty_string(cursor);
    let normalized_crypto_cursor = normalize_optional_non_empty_string(crypto_cursor);
    let normalized_type_filter = normalize_enum_filter_values(type_filter, "type_filter")?;
    validate_enum_filter_values(
        normalized_type_filter.as_deref(),
        "type_filter",
        VALID_BROKER_TRANSACTION_TYPE_FILTERS,
    )?;
    let normalized_status = normalize_enum_filter_values(status, "status")?;
    validate_enum_filter_values(
        normalized_status.as_deref(),
        "status",
        VALID_BROKER_TRANSACTION_STATUSES,
    )?;
    let normalized_search_term = normalize_optional_non_empty_string(search_term);
    let normalized_isin = normalize_optional_non_empty_string(isin);
    let normalized_crypto_ticker =
        normalize_optional_non_empty_string(crypto_ticker).map(|value| value.to_ascii_uppercase());

    let from_time_parsed = from_time
        .map(|value| parse_iso_8601_timestamp(value, "from_time"))
        .transpose()?;
    let to_time_parsed = to_time
        .map(|value| parse_iso_8601_timestamp(value, "to_time"))
        .transpose()?;
    if let (Some(from), Some(to)) = (&from_time_parsed, &to_time_parsed)
        && from > to
    {
        return Err(anyhow!(
            "Broker input invalid: field 'from_time' must be before or equal to 'to_time'"
        ));
    }
    let from_time_seconds = from_time_parsed.map(epoch_seconds);
    let to_time_seconds = to_time_parsed.map(epoch_seconds);

    Ok(NormalizedBrokerTransactionsQueryInput {
        page_size,
        cursor: normalized_cursor,
        crypto_cursor: normalized_crypto_cursor,
        type_filter: normalized_type_filter,
        status: normalized_status,
        search_term: normalized_search_term,
        from_time_seconds,
        to_time_seconds,
        isin: normalized_isin,
        crypto_ticker: normalized_crypto_ticker,
        include_reinvestment_subtypes,
    })
}

pub(crate) fn broker_transactions_variables_from_normalized(
    input: &BrokerInput,
    normalized: &NormalizedBrokerTransactionsQueryInput,
) -> Value {
    let crypto_types: Option<Vec<&str>> = normalized.type_filter.as_ref().map(|types| {
        types
            .iter()
            .map(String::as_str)
            .filter(|kind| CRYPTO_TRANSACTION_TYPE_FILTERS.contains(kind))
            .collect()
    });
    let crypto_status: Option<Vec<&str>> = normalized.status.as_ref().map(|statuses| {
        statuses
            .iter()
            .map(String::as_str)
            .filter(|status| CRYPTO_TRANSACTION_STATUSES.contains(status))
            .collect()
    });
    // An unsupported-only filter must skip crypto, never become an unfiltered request.
    let include_crypto = normalized.includes_crypto();
    let broker_input = json!({
        "pageSize": normalized.page_size,
        "cursor": normalized.cursor.clone(),
        "type": normalized.type_filter.clone(),
        "status": normalized.status.clone(),
        "searchTerm": normalized.search_term.clone(),
        "fromTime": normalized.from_time_seconds,
        "toTime": normalized.to_time_seconds,
        "isin": normalized.isin.clone(),
        "includeReinvestmentSubtypes": normalized.include_reinvestment_subtypes,
    });
    let crypto_input = json!({
        "pageSize": normalized.page_size,
        "cursor": normalized.crypto_cursor.clone(),
        "type": crypto_types,
        "status": crypto_status,
        "searchTerm": normalized.search_term.clone(),
        "fromTime": normalized.from_time_seconds,
        "toTime": normalized.to_time_seconds,
        "coin": normalized.crypto_ticker.clone(),
        "includeReinvestmentSubtypes": normalized.include_reinvestment_subtypes,
    });

    json!({
        "accountId": input.account_id_value(),
        "portfolioId": input.portfolio_id_value(),
        "brokerInput": broker_input,
        "cryptoInput": crypto_input,
        "includeSecurities": normalized.includes_securities(),
        "includeCrypto": include_crypto,
    })
}

pub(crate) fn project_broker_transactions_response(
    input: &BrokerInput,
    response: &Value,
    normalized: &NormalizedBrokerTransactionsQueryInput,
) -> Result<Value> {
    let portfolio = response
        .get("account")
        .and_then(|v| v.get("brokerPortfolio"))
        .and_then(Value::as_object)
        .ok_or_else(|| anyhow!("Broker response invalid: missing account.brokerPortfolio"))?;
    // Omitted streams keep the same empty output shape without accepting a
    // missing response for a stream that was actually requested.
    let empty = json!({"transactions": [], "cursor": null, "total": null});
    let include_securities = normalized.includes_securities();
    let summaries = if include_securities {
        portfolio.get("moreTransactions").ok_or_else(|| {
            anyhow!("Broker response invalid: missing account.brokerPortfolio.moreTransactions")
        })?
    } else {
        &empty
    };
    let items = summaries
        .get("transactions")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            anyhow!(
                "Broker response invalid: missing account.brokerPortfolio.moreTransactions.transactions"
            )
        })?;

    let projected_items = items
        .iter()
        .map(map_broker_transaction_summary)
        .collect::<Vec<_>>();

    let crypto = if normalized.includes_crypto() {
        portfolio.get("crypto")
    } else {
        None
    };
    let crypto_summaries = match crypto {
        None | Some(Value::Null) => None,
        Some(crypto) => Some(crypto.get("moreTransactions").ok_or_else(|| {
            anyhow!(
                "Broker response invalid: missing account.brokerPortfolio.crypto.moreTransactions"
            )
        })?),
    };
    let crypto_items = match crypto_summaries {
        None => Vec::new(),
        Some(summaries) => summaries
            .get("transactions")
            .and_then(Value::as_array)
            .ok_or_else(|| {
                anyhow!(
                    "Broker response invalid: missing account.brokerPortfolio.crypto.moreTransactions.transactions"
                )
            })?
            .iter()
            .map(map_crypto_transaction_summary)
            .collect::<Vec<_>>(),
    };

    // Legacy total fields pass through upstream page counts; count measures returned items.
    Ok(json!({
        "account_id": input.account_id_value(),
        "portfolio_id": input.portfolio_id_value(),
        "cursor": summaries.get("cursor").cloned().unwrap_or(Value::Null),
        "total": summaries.get("total").cloned().unwrap_or(Value::Null),
        "count": projected_items.len(),
        "items": projected_items,
        "crypto": {
            "cursor": crypto_summaries
                .and_then(|value| value.get("cursor"))
                .cloned()
                .unwrap_or(Value::Null),
            "total": crypto_summaries
                .and_then(|value| value.get("total"))
                .cloned()
                .unwrap_or(Value::Null),
            "count": crypto_items.len(),
            "items": crypto_items,
        },
    }))
}

fn map_broker_transaction_summary(item: &Value) -> Value {
    let typename = item
        .get("__typename")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let mut mapped = json!({
        "id": item.get("id").cloned().unwrap_or(Value::Null),
        "summary_type": item.get("__typename").cloned().unwrap_or(Value::Null),
        "currency": item.get("currency").cloned().unwrap_or(Value::Null),
        "type": item.get("type").cloned().unwrap_or(Value::Null),
        "status": item.get("status").cloned().unwrap_or(Value::Null),
        "is_cancellation": item.get("isCancellation").cloned().unwrap_or(Value::Null),
        "last_event_datetime": timestamp_value_or_null(item.get("lastEventDateTime")),
        "description": item.get("description").cloned().unwrap_or(Value::Null),
        "custodian": item.get("custodian").cloned().unwrap_or(Value::Null),
        "unknown_summary_type": false,
    });

    if let Some(obj) = mapped.as_object_mut() {
        match typename {
            "BrokerSecurityTransactionSummary" => {
                obj.insert(
                    "isin".to_string(),
                    item.get("isin").cloned().unwrap_or(Value::Null),
                );
                obj.insert(
                    "security_transaction_type".to_string(),
                    item.get("securityTransactionType")
                        .cloned()
                        .unwrap_or(Value::Null),
                );
                obj.insert(
                    "quantity".to_string(),
                    item.get("quantity").cloned().unwrap_or(Value::Null),
                );
                obj.insert(
                    "amount".to_string(),
                    item.get("amount").cloned().unwrap_or(Value::Null),
                );
                obj.insert(
                    "side".to_string(),
                    item.get("side").cloned().unwrap_or(Value::Null),
                );
                obj.insert(
                    "limit_price".to_string(),
                    item.get("limitPrice").cloned().unwrap_or(Value::Null),
                );
                obj.insert(
                    "stop_price".to_string(),
                    item.get("stopPrice").cloned().unwrap_or(Value::Null),
                );
            }
            "BrokerCashTransactionSummary" => {
                obj.insert(
                    "related_isin".to_string(),
                    item.get("relatedIsin").cloned().unwrap_or(Value::Null),
                );
                obj.insert(
                    "cash_transaction_type".to_string(),
                    item.get("cashTransactionType")
                        .cloned()
                        .unwrap_or(Value::Null),
                );
                obj.insert(
                    "amount".to_string(),
                    item.get("amount").cloned().unwrap_or(Value::Null),
                );
            }
            "BrokerNonTradeSecurityTransactionSummary" => {
                obj.insert(
                    "isin".to_string(),
                    item.get("isin").cloned().unwrap_or(Value::Null),
                );
                obj.insert(
                    "non_trade_security_transaction_type".to_string(),
                    item.get("nonTradeSecurityTransactionType")
                        .cloned()
                        .unwrap_or(Value::Null),
                );
                obj.insert(
                    "quantity".to_string(),
                    item.get("quantity").cloned().unwrap_or(Value::Null),
                );
                obj.insert(
                    "amount".to_string(),
                    item.get("amount").cloned().unwrap_or(Value::Null),
                );
            }
            "BrokerEltifTransactionSummary" => {
                obj.insert(
                    "isin".to_string(),
                    item.get("isin").cloned().unwrap_or(Value::Null),
                );
                obj.insert(
                    "security_transaction_type".to_string(),
                    item.get("securityTransactionType")
                        .cloned()
                        .unwrap_or(Value::Null),
                );
                obj.insert(
                    "eltif_quantity".to_string(),
                    item.get("eltifQuantity").cloned().unwrap_or(Value::Null),
                );
                obj.insert(
                    "amount".to_string(),
                    item.get("amount").cloned().unwrap_or(Value::Null),
                );
                obj.insert(
                    "side".to_string(),
                    item.get("side").cloned().unwrap_or(Value::Null),
                );
            }
            _ => {
                obj.insert("unknown_summary_type".to_string(), Value::Bool(true));
            }
        }
    }

    mapped
}

fn map_crypto_transaction_summary(item: &Value) -> Value {
    let typename = item
        .get("__typename")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let (kind, transaction_type_field) = match typename {
        "CryptoSecurityTransactionSummary" => ("security", "securityTransactionType"),
        "CryptoNonTradeSecurityTransactionSummary" => {
            ("non_trade_security", "nonTradeSecurityTransactionType")
        }
        _ => ("unknown", ""),
    };

    json!({
        "id": item.get("id").cloned().unwrap_or(Value::Null),
        "kind": kind,
        "summary_type": item.get("__typename").cloned().unwrap_or(Value::Null),
        "currency": item.get("currency").cloned().unwrap_or(Value::Null),
        "type": item.get("type").cloned().unwrap_or(Value::Null),
        "status": item.get("status").cloned().unwrap_or(Value::Null),
        "last_event_datetime": timestamp_value_or_null(item.get("lastEventDateTime")),
        "description": item.get("description").cloned().unwrap_or(Value::Null),
        "ticker": item.get("ticker").cloned().unwrap_or(Value::Null),
        "transaction_type": if transaction_type_field.is_empty() {
            Value::Null
        } else {
            item.get(transaction_type_field).cloned().unwrap_or(Value::Null)
        },
        "coin_quantity": item.get("coinQuantity").cloned().unwrap_or(Value::Null),
        "quantity": item.get("quantity").cloned().unwrap_or(Value::Null),
        "amount": item.get("amount").cloned().unwrap_or(Value::Null),
        "side": item.get("side").cloned().unwrap_or(Value::Null),
        "unknown_summary_type": kind == "unknown",
    })
}

fn parse_iso_8601_timestamp(raw: &str, field: &str) -> Result<Timestamp> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(anyhow!(
            "Broker input invalid: field '{field}' must be a non-empty ISO-8601 timestamp"
        ));
    }
    let parsed = Timestamp::parse(trimmed).ok_or_else(|| {
        anyhow!("Broker input invalid: field '{field}' must be an ISO-8601 timestamp with timezone")
    })?;
    Ok(parsed)
}

fn epoch_seconds(timestamp: Timestamp) -> i64 {
    timestamp.unix_timestamp()
}

fn normalize_enum_filter_values(values: &[String], field: &str) -> Result<Option<Vec<String>>> {
    if values.is_empty() {
        return Ok(None);
    }

    let mut normalized = values
        .iter()
        .map(|value| normalize_enum_filter_value(value, field))
        .collect::<Result<Vec<_>>>()?;
    normalized.sort();
    normalized.dedup();

    if normalized.is_empty() {
        Ok(None)
    } else {
        Ok(Some(normalized))
    }
}

fn normalize_enum_filter_value(raw: &str, field: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(anyhow!(
            "Broker input invalid: field '{field}' contains an empty value"
        ));
    }

    let mut normalized = String::with_capacity(trimmed.len() + 4);
    let mut prev_was_word = false;
    let mut prev_was_lower_or_digit = false;

    for ch in trimmed.chars() {
        if ch.is_ascii_alphanumeric() {
            if ch.is_ascii_uppercase() && prev_was_lower_or_digit && !normalized.ends_with('_') {
                normalized.push('_');
            }
            normalized.push(ch.to_ascii_uppercase());
            prev_was_word = true;
            prev_was_lower_or_digit = ch.is_ascii_lowercase() || ch.is_ascii_digit();
            continue;
        }

        if ch == '_' || ch == '-' || ch == ' ' {
            if prev_was_word && !normalized.ends_with('_') {
                normalized.push('_');
            }
            prev_was_word = false;
            prev_was_lower_or_digit = false;
            continue;
        }

        return Err(anyhow!(
            "Broker input invalid: field '{field}' contains unsupported characters"
        ));
    }

    let collapsed = normalized.trim_matches('_').to_string();
    if collapsed.is_empty() {
        return Err(anyhow!(
            "Broker input invalid: field '{field}' contains an empty value"
        ));
    }
    Ok(collapsed)
}

fn validate_enum_filter_values(
    values: Option<&[String]>,
    field: &str,
    allowed: &[&str],
) -> Result<()> {
    let Some(values) = values else {
        return Ok(());
    };

    for value in values {
        if !allowed.contains(&value.as_str()) {
            return Err(anyhow!(
                "Broker input invalid: field '{field}' value '{value}' is not supported. Valid values: {}",
                allowed.join(", ")
            ));
        }
    }

    Ok(())
}

fn format_enum_filter_help(prefix: &str, allowed: &[&str], normalization_hint: &str) -> String {
    format!("{prefix}: {}. {normalization_hint}", allowed.join(", "))
}

#[cfg(test)]
mod tests;
