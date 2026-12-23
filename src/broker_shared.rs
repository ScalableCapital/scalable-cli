use anyhow::Result;
use serde_json::{Value, json};

use crate::broker::portfolios::ResolvedBrokerIds;
use crate::helpers::BrokerInput;
use crate::payload_fingerprint::input_fingerprint_payload;

pub(crate) const BROKER_PORTFOLIO_GROUP_NOT_FOUND_ERROR_PREFIX: &str =
    "Broker portfolio group not found:";
pub(crate) const BROKER_PORTFOLIO_GROUP_INVALID_CHARACTERS_ERROR_PREFIX: &str =
    "Broker portfolio group invalid characters:";
pub(crate) const BROKER_PORTFOLIO_GROUPS_QUOTA_EXCEEDED_ERROR_PREFIX: &str =
    "Broker portfolio groups quota exceeded:";
pub(crate) const BROKER_PORTFOLIO_GROUPS_LIMIT_REACHED_ERROR_PREFIX: &str =
    "Broker portfolio groups limit reached:";
pub(crate) const BROKER_PORTFOLIO_GROUP_ALREADY_EXISTS_ERROR_PREFIX: &str =
    "Broker portfolio group already exists:";
pub(crate) const BROKER_PORTFOLIO_GROUP_CANNOT_BE_REMOVED_ERROR_PREFIX: &str =
    "Broker portfolio group cannot be removed:";

pub(crate) fn fingerprint_payload_for_transactions_input(normalized_input: &Value) -> Value {
    input_fingerprint_payload(normalized_input)
}

pub(crate) fn validated_broker_input(
    ids: &ResolvedBrokerIds,
    include_year_to_date: bool,
) -> Result<BrokerInput> {
    BrokerInput::new(&ids.account_id, &ids.portfolio_id, include_year_to_date)
}

pub(crate) fn broker_result_envelope(ids: &ResolvedBrokerIds, result: Value) -> Value {
    json!({
        "account_id": ids.account_id,
        "portfolio_id": ids.portfolio_id,
        "resolution": {
            "account": ids.account_source,
            "portfolio": ids.portfolio_source,
        },
        "result": result,
    })
}
