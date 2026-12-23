use anyhow::{Result, anyhow};
use serde_json::{Value, json};

use super::quote_performance::add_year_to_date_performance;
use crate::broker_queries::{BrokerInput, timestamp_value_or_null};

pub(crate) const BROKER_HOLDINGS_QUERY: &str = r#"
query BrokerHoldings(
  $accountId: ID!
  $portfolioId: ID!
  $includeYearToDate: Boolean!
  $quoteSource: MarketDataSource!
) {
  account(id: $accountId) {
    brokerPortfolio(id: $portfolioId) {
      inventory {
        items {
          isin
          name
          type
          inventory {
            position {
              filled
              pending
              blocked
              fifoPrice
            }
          }
          portfolioIsinPerformance {
            valuation
            currency
          }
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
      crypto {
        coins {
          ticker
          name
          position {
            filled
            sellable
            pending
          }
          inventory {
            isin
            etpSecurity {
              name
              inventory {
                position {
                  blocked
                  filled
                  pending
                }
              }
            }
          }
        }
      }
    }
  }
}
"#;

pub(crate) fn project_broker_holdings_response(
    input: &BrokerInput,
    response: &Value,
) -> Result<Value> {
    let portfolio = response
        .get("account")
        .and_then(|v| v.get("brokerPortfolio"))
        .ok_or_else(|| anyhow!("Broker response invalid: missing account.brokerPortfolio"))?;
    let items = portfolio
        .get("inventory")
        .and_then(|v| v.get("items"))
        .and_then(Value::as_array)
        .ok_or_else(|| {
            anyhow!("Broker response invalid: missing account.brokerPortfolio.inventory.items")
        })?;

    for item in items {
        crate::quote_source::validate_quote_tick(&item["quoteTick"])
            .map_err(|message| anyhow!("Broker response invalid: {message}"))?;
    }

    let mut projected = items
        .iter()
        .map(|item| {
            let position = item
                .get("inventory")
                .and_then(|v| v.get("position"))
                .cloned()
                .unwrap_or(Value::Null);
            let quote = item.get("quoteTick").cloned().unwrap_or(Value::Null);
            let performance = item
                .get("portfolioIsinPerformance")
                .cloned()
                .unwrap_or(Value::Null);

            let mut row = json!({
                "kind": "security",
                "isin": item.get("isin").cloned().unwrap_or(Value::Null),
                "name": item.get("name").cloned().unwrap_or(Value::Null),
                "security_type": item.get("type").cloned().unwrap_or(Value::Null),
                "quantity": position.get("filled").cloned().unwrap_or(Value::Null),
                "pending_quantity": position.get("pending").cloned().unwrap_or(Value::Null),
                "blocked_quantity": position.get("blocked").cloned().unwrap_or(Value::Null),
                "fifo_price": position.get("fifoPrice").cloned().unwrap_or(Value::Null),
                "valuation": performance.get("valuation").cloned().unwrap_or(Value::Null),
                "valuation_currency": performance.get("currency").cloned().unwrap_or(Value::Null),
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

    let mut crypto_items = match portfolio.get("crypto") {
        None | Some(Value::Null) => Vec::new(),
        Some(crypto) => {
            let coins = crypto
                .get("coins")
                .and_then(Value::as_array)
                .ok_or_else(|| {
                    anyhow!("Broker response invalid: missing account.brokerPortfolio.crypto.coins")
                })?;

            coins
                .iter()
                .map(|coin| -> Result<Value> {
                    let etps = coin
                        .get("inventory")
                        .and_then(Value::as_array)
                        .ok_or_else(|| {
                            anyhow!(
                                "Broker response invalid: missing account.brokerPortfolio.crypto.coins.inventory"
                            )
                        })?;
                    let mut etp_positions = etps
                        .iter()
                        .map(|etp| {
                            let security = etp.get("etpSecurity");
                            let position = security
                                .and_then(|value| value.get("inventory"))
                                .and_then(|value| value.get("position"));
                            json!({
                                "isin": etp.get("isin").cloned().unwrap_or(Value::Null),
                                "name": security
                                    .and_then(|value| value.get("name"))
                                    .cloned()
                                    .unwrap_or(Value::Null),
                                "position": position.map(|value| json!({
                                    "blocked": value.get("blocked").cloned().unwrap_or(Value::Null),
                                    "filled": value.get("filled").cloned().unwrap_or(Value::Null),
                                    "pending": value.get("pending").cloned().unwrap_or(Value::Null),
                                })).unwrap_or(Value::Null),
                            })
                        })
                        .collect::<Vec<_>>();
                    etp_positions.sort_by(|a, b| {
                        let a_isin = a.get("isin").and_then(Value::as_str).unwrap_or_default();
                        let b_isin = b.get("isin").and_then(Value::as_str).unwrap_or_default();
                        a_isin.cmp(b_isin)
                    });

                    let position = coin.get("position");
                    Ok(json!({
                        "kind": "crypto",
                        "ticker": coin.get("ticker").cloned().unwrap_or(Value::Null),
                        "name": coin.get("name").cloned().unwrap_or(Value::Null),
                        "position": {
                            "filled": position
                                .and_then(|value| value.get("filled"))
                                .cloned()
                                .unwrap_or(Value::Null),
                            "sellable": position
                                .and_then(|value| value.get("sellable"))
                                .cloned()
                                .unwrap_or(Value::Null),
                            "pending": position
                                .and_then(|value| value.get("pending"))
                                .cloned()
                                .unwrap_or(Value::Null),
                        },
                        "etp_positions": etp_positions,
                    }))
                })
                .collect::<Result<Vec<_>>>()?
        }
    };
    crypto_items.sort_by(|a, b| {
        let a_ticker = a.get("ticker").and_then(Value::as_str).unwrap_or_default();
        let b_ticker = b.get("ticker").and_then(Value::as_str).unwrap_or_default();
        a_ticker.cmp(b_ticker)
    });

    Ok(json!({
        "requested_quote_source": input.quote_source().as_graphql(),
        "account_id": input.account_id_value(),
        "portfolio_id": input.portfolio_id_value(),
        "count": projected.len(),
        "security_count": projected.len(),
        "crypto_count": crypto_items.len(),
        "items": projected,
        "crypto_items": crypto_items,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::broker::ytd_test_support;

    #[test]
    fn holdings_ytd_execution_in_human_and_machine_output() {
        ytd_test_support::assert_execution("holdings", "inventory", BROKER_HOLDINGS_QUERY);
    }

    #[test]
    fn holdings_ytd_regression_projection() {
        ytd_test_support::assert_projection("inventory", |input, response| {
            project_broker_holdings_response(input, response)
        });
    }

    #[test]
    fn holdings_ytd_query_selection_and_variables() {
        ytd_test_support::assert_query(BROKER_HOLDINGS_QUERY, "inventory", |input| {
            crate::broker_queries::broker_holdings_variables(input)
        });
    }

    #[test]
    fn project_broker_holdings_sorts_items() {
        let input = BrokerInput::new("acc-1", "port-1", false).unwrap();
        let response = json!({
            "account": {
                "brokerPortfolio": {
                    "inventory": {
                        "items": [
                            {"isin":"B","name":"Beta","type":"ETF","inventory":{"position":{}},"portfolioIsinPerformance":{},"quoteTick":{}},
                            {"isin":"A","name":"Alpha","type":"STOCK","inventory":{"position":{}},"portfolioIsinPerformance":{},"quoteTick":{}}
                        ]
                    }
                }
            }
        });

        let projected = project_broker_holdings_response(&input, &response).expect("project");
        assert_eq!(projected["count"], 2);
        assert_eq!(projected["security_count"], 2);
        assert_eq!(projected["crypto_count"], 0);
        assert_eq!(projected["items"][0]["isin"], "A");
        assert_eq!(projected["items"][0]["kind"], "security");
        assert_eq!(projected["crypto_items"], json!([]));
    }

    #[test]
    fn project_broker_holdings_maps_crypto_coin_and_all_etp_positions() {
        let input = BrokerInput::new("acc-1", "port-1", false).unwrap();
        let response = json!({
            "account": {
                "brokerPortfolio": {
                    "inventory": {
                        "items": [{
                            "isin": "US0378331005",
                            "name": "Apple",
                            "type": "STOCK",
                            "inventory": {"position": {"filled": 1, "pending": 0, "blocked": 0}},
                            "portfolioIsinPerformance": {"valuation": 200, "currency": "EUR"},
                            "quoteTick": {"venue": "MUNC", "midPrice": 200, "currency": "EUR"}
                        }]
                    },
                    "crypto": {
                        "coins": [{
                            "ticker": "BTC",
                            "name": "Bitcoin",
                            "position": {"filled": 0.25, "sellable": 0.2, "pending": 0.05},
                            "inventory": [
                                {
                                    "isin": "DE000A3GPMN9",
                                    "etpSecurity": {
                                        "name": "Bitcoin ETP B",
                                        "inventory": null
                                    }
                                },
                                {
                                    "isin": "CH0454664001",
                                    "etpSecurity": {
                                        "name": "Bitcoin ETP A",
                                        "inventory": {
                                            "position": {"blocked": 0.0, "filled": 1.5, "pending": 0.25}
                                        }
                                    }
                                }
                            ]
                        }]
                    }
                }
            }
        });

        let projected = project_broker_holdings_response(&input, &response).expect("project");
        assert_eq!(projected["count"], 1);
        assert_eq!(projected["items"][0]["isin"], "US0378331005");
        assert_eq!(projected["crypto_count"], 1);
        assert_eq!(projected["crypto_items"][0]["kind"], "crypto");
        assert_eq!(projected["crypto_items"][0]["ticker"], "BTC");
        assert_eq!(projected["crypto_items"][0]["name"], "Bitcoin");
        assert_eq!(projected["crypto_items"][0]["position"]["filled"], 0.25);
        assert_eq!(projected["crypto_items"][0]["position"]["sellable"], 0.2);
        assert_eq!(projected["crypto_items"][0]["position"]["pending"], 0.05);
        assert_eq!(
            projected["crypto_items"][0]["etp_positions"][0]["isin"],
            "CH0454664001"
        );
        assert_eq!(
            projected["crypto_items"][0]["etp_positions"][0]["position"]["filled"],
            1.5
        );
        assert_eq!(
            projected["crypto_items"][0]["etp_positions"][1]["position"],
            json!(null)
        );
    }
}
