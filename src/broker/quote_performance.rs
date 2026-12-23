use serde_json::{Value, json};

// Security lists share the quote command's field names but expose only the
// requested market timeframe. An empty array means unavailable, never zero.
pub(super) fn add_year_to_date_performance(row: &mut Value, quote: &Value) {
    row["quote_performance_date"] = quote
        .get("performanceDate")
        .and_then(|date| date.get("date"))
        .cloned()
        .unwrap_or(Value::Null);
    row["quote_performances"] = quote
        .get("performancesByTimeframe")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|entry| entry.get("timeframe").and_then(Value::as_str) == Some("YEAR_TO_DATE"))
        .map(|entry| {
            json!({
                "timeframe": "YEAR_TO_DATE",
                "performance": entry.get("performance").cloned().unwrap_or(Value::Null),
                "simple_absolute_return": entry.get("simpleAbsoluteReturn").cloned().unwrap_or(Value::Null),
            })
        })
        .collect();
}
