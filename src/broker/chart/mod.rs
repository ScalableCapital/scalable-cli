use anyhow::{Result, anyhow};
use serde_json::{Value, json};

use crate::broker_queries::{normalize_broker_isin, timestamp_value_or_null};
use crate::cli::BrokerChartTimeframe;

pub(crate) const BROKER_CHART_DATA_UNAVAILABLE_PREFIX: &str = "Chart data is unavailable for ISIN ";

pub const BROKER_CHART_QUERY: &str = r#"
query BrokerChart($isin: String!, $timeFrames: [TimeFrame!]!, $includeYearToDate: Boolean!) {
  timeSeriesBySecurity(
    isin: $isin
    timeFrames: $timeFrames
    includeYearToDate: $includeYearToDate
  ) {
    isin
    timeFrame
    currency
    source
    closingReferencePoint {
      midPrice
      timestampUtc {
        time
      }
    }
    dataPoints {
      midPrice
      timestampUtc {
        time
      }
    }
  }
}
"#;

pub fn broker_chart_variables(isin: &str, timeframe: BrokerChartTimeframe) -> Result<Value> {
    let isin = normalize_broker_isin(isin, "isin")?;

    Ok(json!({
        "isin": isin,
        "timeFrames": [timeframe.as_graphql()],
        "includeYearToDate": true,
    }))
}

pub fn project_broker_chart_response(
    requested_isin: &str,
    requested_timeframe: BrokerChartTimeframe,
    response: &Value,
) -> Result<Value> {
    let series = response
        .get("timeSeriesBySecurity")
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow!("Broker response invalid: missing timeSeriesBySecurity"))?;

    let requested_isin = requested_isin.trim();
    let requested_timeframe_graphql = requested_timeframe.as_graphql();
    let requested_timeframe_cli = requested_timeframe.as_cli_value();
    let matching_series = series
        .iter()
        .find(|entry| {
            entry
                .get("timeFrame")
                .and_then(Value::as_str)
                .map(str::trim)
                == Some(requested_timeframe_graphql)
        })
        .ok_or_else(|| {
            for entry in series {
                if entry
                    .get("timeFrame")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .is_none()
                {
                    return anyhow!(
                        "Broker response invalid: missing or invalid timeSeriesBySecurity[].timeFrame"
                    );
                }
                if entry.get("isin").and_then(Value::as_str).map(str::trim)
                    != Some(requested_isin)
                {
                    return anyhow!(
                        "Broker response invalid: missing or mismatched timeSeriesBySecurity[].isin"
                    );
                }
            }
            anyhow!(
                "{BROKER_CHART_DATA_UNAVAILABLE_PREFIX}'{requested_isin}' in the '{requested_timeframe_cli}' timeframe."
            )
        })?;

    let actual_isin = matching_series
        .get("isin")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| anyhow!("Broker response invalid: missing timeSeriesBySecurity[].isin"))?;
    if actual_isin != requested_isin {
        return Err(anyhow!(
            "Broker response invalid: requested isin '{requested_isin}' does not match returned security isin '{actual_isin}'"
        ));
    }

    let raw_data_points = matching_series
        .get("dataPoints")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            anyhow!("Broker response invalid: timeSeriesBySecurity[].dataPoints must be an array")
        })?;
    if raw_data_points.iter().any(|point| !point.is_object()) {
        return Err(anyhow!(
            "Broker response invalid: timeSeriesBySecurity[].dataPoints[] must be an object"
        ));
    }
    let data_points = raw_data_points
        .iter()
        .map(map_broker_chart_point)
        .collect::<Vec<_>>();

    Ok(json!({
        "isin": actual_isin,
        "timeframe": requested_timeframe_cli,
        "currency": matching_series.get("currency").cloned().unwrap_or(Value::Null),
        "source": matching_series.get("source").cloned().unwrap_or(Value::Null),
        "closing_reference_point": map_broker_chart_point(
            matching_series
                .get("closingReferencePoint")
                .unwrap_or(&Value::Null),
        ),
        "data_points": data_points,
        "point_count": raw_data_points.len(),
    }))
}

fn map_broker_chart_point(point: &Value) -> Value {
    json!({
        "mid_price": point.get("midPrice").cloned().unwrap_or(Value::Null),
        "timestamp_utc": timestamp_value_or_null(point.get("timestampUtc")),
    })
}

#[cfg(test)]
mod tests;
