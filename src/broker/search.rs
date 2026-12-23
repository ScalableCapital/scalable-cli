use anyhow::{Result, anyhow};
use serde_json::{Value, json};

use super::quote_performance::add_year_to_date_performance;
use crate::broker_queries::{BrokerInput, timestamp_value_or_null};

pub(crate) const BROKER_SEARCH_QUERY: &str = r#"
query BrokerSecuritySearch(
  $accountId: ID!
  $portfolioId: ID!
  $searchTerm: String!
  $includeYearToDate: Boolean!
  $quoteSource: MarketDataSource!
) {
  account(id: $accountId) {
    brokerPortfolio(id: $portfolioId) {
      simpleSecuritySearch(searchTerm: $searchTerm) {
        items {
          isin
          name
          type
          quoteTick(source: $quoteSource, includeYearToDate: $includeYearToDate) {
            venue
            midPrice
            currency
            timestampUtc {
              time
            }
            isOutdated
            performanceDate @include(if: $includeYearToDate) { date }
            performancesByTimeframe @include(if: $includeYearToDate) {
              timeframe
              performance
              simpleAbsoluteReturn
            }
          }
        }
      }
    }
  }
}
"#;

pub(crate) fn project_broker_search_response(
    input: &BrokerInput,
    search_term: &str,
    response: &Value,
) -> Result<Value> {
    let items = response
        .get("account")
        .and_then(|v| v.get("brokerPortfolio"))
        .and_then(|v| v.get("simpleSecuritySearch"))
        .and_then(|v| v.get("items"))
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow!("Broker response invalid: missing account.brokerPortfolio.simpleSecuritySearch.items"))?;

    for item in items {
        crate::quote_source::validate_quote_tick(&item["quoteTick"])
            .map_err(|message| anyhow!("Broker response invalid: {message}"))?;
    }

    let mut projected = items
        .iter()
        .map(|item| {
            let quote = item.get("quoteTick").cloned().unwrap_or(Value::Null);
            let mut row = json!({
                "isin": item.get("isin").cloned().unwrap_or(Value::Null),
                "name": item.get("name").cloned().unwrap_or(Value::Null),
                "security_type": item.get("type").cloned().unwrap_or(Value::Null),
                "quote_venue": quote.get("venue").cloned().unwrap_or(Value::Null),
                "quote_mid_price": quote.get("midPrice").cloned().unwrap_or(Value::Null),
                "quote_currency": quote.get("currency").cloned().unwrap_or(Value::Null),
                "quote_timestamp_utc": timestamp_value_or_null(quote.get("timestampUtc")),
                "quote_is_outdated": quote.get("isOutdated").cloned().unwrap_or(Value::Null),
            });
            if input.include_year_to_date() {
                add_year_to_date_performance(&mut row, &quote);
            }
            row
        })
        .collect::<Vec<_>>();

    projected.sort_by(|a, b| {
        let a_isin = a.get("isin").and_then(Value::as_str).unwrap_or_default();
        let b_isin = b.get("isin").and_then(Value::as_str).unwrap_or_default();
        a_isin.cmp(b_isin)
    });

    Ok(json!({
        "requested_quote_source": input.quote_source().as_graphql(),
        "account_id": input.account_id_value(),
        "portfolio_id": input.portfolio_id_value(),
        "query": search_term,
        "count": projected.len(),
        "items": projected,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::broker::ytd_test_support;

    #[test]
    fn search_ytd_execution_in_human_and_machine_output() {
        ytd_test_support::assert_execution("search", "simpleSecuritySearch", BROKER_SEARCH_QUERY);
    }

    #[test]
    fn search_ytd_regression_projection() {
        ytd_test_support::assert_projection("simpleSecuritySearch", |input, response| {
            project_broker_search_response(input, "test", response)
        });
    }

    #[test]
    fn search_ytd_query_selection_and_variables() {
        ytd_test_support::assert_query(BROKER_SEARCH_QUERY, "simpleSecuritySearch", |input| {
            crate::broker_queries::broker_search_variables(input, "test")
        });
    }

    #[test]
    fn project_broker_search_includes_query() {
        let input = BrokerInput::new("acc-1", "port-1", false).unwrap();
        let response = json!({
            "account": {
                "brokerPortfolio": {
                    "simpleSecuritySearch": {
                        "items": [{"isin":"A","name":"Alpha","type":"STOCK","quoteTick":{}}]
                    }
                }
            }
        });

        let projected =
            project_broker_search_response(&input, "apple", &response).expect("project");
        assert_eq!(projected["query"], "apple");
        assert_eq!(projected["count"], 1);
    }
}
