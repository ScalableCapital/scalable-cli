use serde_json::{Value, json};

use crate::platform::timestamp::format_epoch_millis_rfc3339;

pub(crate) fn project_history(transaction: &Value) -> Value {
    let history = transaction
        .get("securityTransactionHistory")
        .or_else(|| transaction.get("cashTransactionHistory"))
        .or_else(|| transaction.get("nonTradeSecurityTransactionHistory"))
        .or_else(|| transaction.get("eltifTransactionHistory"))
        .or_else(|| transaction.get("transactionHistory"));

    history
        .and_then(Value::as_array)
        .map(|items| {
            Value::Array(
                items
                    .iter()
                    .map(|item| {
                        let time = item.get("time").or_else(|| item.get("timestamp"));
                        json!({
                            "state": item.get("state").cloned().unwrap_or(Value::Null),
                            "timestamp": time.map(|value| value.get("time").unwrap_or(value)),
                            "timestamp_utc": timestamp_utc(time),
                            "number_of_shares": map_number_of_shares(item.get("numberOfShares")),
                            "execution_price": item.get("executionPrice").cloned().unwrap_or(Value::Null),
                            "amount": item.get("amount").cloned().unwrap_or(Value::Null),
                            "eltif_quantity": item.get("eltifQuantity").cloned().unwrap_or(Value::Null),
                        })
                    })
                    .collect(),
            )
        })
        .unwrap_or_else(|| Value::Array(Vec::new()))
}

fn timestamp_utc(raw: Option<&Value>) -> Option<String> {
    // Legacy Timestamp.time is a local date-time; only the explicit epoch
    // milliseconds establish an instant without inferring a timezone.
    let millis = raw?.get("epochMillisecond")?.as_i64()?;
    format_epoch_millis_rfc3339(millis)
}

pub(crate) fn map_number_of_shares(raw: Option<&Value>) -> Value {
    match raw {
        Some(value) if !value.is_null() => json!({
            "filled": value.get("filled").cloned().unwrap_or(Value::Null),
            "total": value.get("total").cloned().unwrap_or(Value::Null),
        }),
        _ => Value::Null,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use time::{OffsetDateTime, format_description::well_known::Rfc3339};

    #[test]
    fn history_preserves_event_values_and_order_with_utc_from_epoch_millis() {
        let events = json!([
            {
                "state": "FILLED",
                "time": {
                    "time": "2026-04-15T12:22:31.123",
                    "epochMillisecond": 1_776_248_551_123_i64,
                },
                "numberOfShares": {"filled": "10.5000", "total": "12.0000"},
                "executionPrice": "123.456789",
                "amount": "1296.2962845",
                "eltifQuantity": "3.5000",
            },
            {
                "state": "REQUESTED",
                "time": {"time": "1970-01-01T01:00:00", "epochMillisecond": 0},
            },
        ]);
        let expected = json!([
            {
                "state": "FILLED",
                "timestamp": "2026-04-15T12:22:31.123",
                "timestamp_utc": "2026-04-15T10:22:31.123Z",
                "number_of_shares": {"filled": "10.5000", "total": "12.0000"},
                "execution_price": "123.456789",
                "amount": "1296.2962845",
                "eltif_quantity": "3.5000",
            },
            {
                "state": "REQUESTED",
                "timestamp": "1970-01-01T01:00:00",
                "timestamp_utc": "1970-01-01T00:00:00Z",
                "number_of_shares": null,
                "execution_price": null,
                "amount": null,
                "eltif_quantity": null,
            },
        ]);
        for alias in [
            "securityTransactionHistory",
            "cashTransactionHistory",
            "nonTradeSecurityTransactionHistory",
            "eltifTransactionHistory",
            "transactionHistory",
        ] {
            let mut transaction = json!({});
            transaction[alias] = events.clone();
            assert_eq!(project_history(&transaction), expected, "{alias}");
        }
    }

    #[test]
    fn history_utc_preserves_milliseconds_on_either_side_of_the_unix_epoch() {
        for (millis, expected) in [
            (-100, "1969-12-31T23:59:59.900Z"),
            (-1, "1969-12-31T23:59:59.999Z"),
            (1, "1970-01-01T00:00:00.001Z"),
            (100, "1970-01-01T00:00:00.100Z"),
        ] {
            let result = project_history(&json!({
                "transactionHistory": [{"time": {"epochMillisecond": millis}}],
            }));
            assert_eq!(result[0]["timestamp_utc"], expected);
        }
    }

    #[test]
    fn history_utc_stays_within_the_rfc3339_year_range() {
        for (millis, expected) in [
            (-62_167_219_200_001_i64, Value::Null),
            (-62_167_219_200_000, json!("0000-01-01T00:00:00Z")),
            (253_402_300_799_999, json!("9999-12-31T23:59:59.999Z")),
            (253_402_300_800_000, Value::Null),
        ] {
            let result = project_history(&json!({
                "transactionHistory": [{"time": {"epochMillisecond": millis}}],
            }));
            assert_eq!(result[0]["timestamp_utc"], expected);
            if let Some(timestamp) = result[0]["timestamp_utc"].as_str() {
                assert!(OffsetDateTime::parse(timestamp, &Rfc3339).is_ok());
            }
        }
    }

    #[test]
    fn history_leaves_utc_null_when_epoch_millis_cannot_establish_an_instant() {
        let text = "2026-04-15T12:22:31";
        let mut times = vec![
            json!({"time": text}),
            json!({"time": text, "epochSecond": 1_776_248_551}),
        ];
        for invalid in [
            Value::Null,
            json!(true),
            json!("1776248551123"),
            json!(1776248551123.5),
            json!([]),
            json!({}),
            json!(i64::MAX),
            json!(i64::MIN),
            json!(u64::MAX),
        ] {
            times.push(json!({"time": text, "epochMillisecond": invalid}));
        }
        for time in times {
            let result = project_history(&json!({"transactionHistory": [{"time": time}]}));
            assert_eq!(result[0]["timestamp"], text);
            assert_eq!(result[0]["timestamp_utc"], Value::Null);
        }
        for event in [json!({}), json!({"time": null}), json!({"time": text})] {
            let result = project_history(&json!({"transactionHistory": [event]}));
            assert_eq!(result[0]["timestamp_utc"], Value::Null);
        }
    }

    #[test]
    fn history_preserves_timestamp_alias_and_tolerates_unavailable_history() {
        let result = project_history(&json!({
            "transactionHistory": [{
                "timestamp": {"time": "1970-01-01T01:00:00", "epochMillisecond": 0},
            }],
        }));
        assert_eq!(result[0]["timestamp"], "1970-01-01T01:00:00");
        assert_eq!(result[0]["timestamp_utc"], "1970-01-01T00:00:00Z");

        for transaction in [
            json!({}),
            json!({"transactionHistory": null}),
            json!({"transactionHistory": []}),
            json!({"transactionHistory": {}}),
        ] {
            assert_eq!(project_history(&transaction), json!([]));
        }
    }
}
