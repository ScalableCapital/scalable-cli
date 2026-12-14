use anyhow::{Context, Result, bail};
use serde_json::{Value, json};

use crate::broker::portfolios::{RESOLVE_BROKER_IDS_QUERY, normalize_portfolio_ids};
use crate::broker_context::load_context as load_broker_context;
use crate::config::{EnvConfig, TargetEnv};
use crate::graphql::{GraphqlAccessContext, execute_graphql};
use crate::helpers::BrokerInput;
use crate::identity::session_refresh::execute_with_refresh_retry;
use crate::payload_fingerprint::input_fingerprint_payload;
use crate::platform::EXECUTABLE_NAME;
use crate::platform::dpop::DpopRuntimeOptions;
use crate::session::{Session, SessionManager};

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

pub(crate) struct ResolvedBrokerIds {
    pub(crate) account_id: String,
    pub(crate) portfolio_id: String,
    pub(crate) account_source: &'static str,
    pub(crate) portfolio_source: &'static str,
}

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

pub(crate) fn resolve_broker_ids(
    session_manager: &mut SessionManager,
    env: TargetEnv,
    env_cfg: &EnvConfig,
    session: &mut Session,
    access_context: GraphqlAccessContext,
    dpop_options: &DpopRuntimeOptions,
    explicit_portfolio_id: Option<&str>,
) -> Result<ResolvedBrokerIds> {
    let context = load_broker_context().ok().flatten();

    let mut account_source = "auto_session_person_id";
    let mut account_id = session.person_id.clone();
    if let Some(ctx) = &context
        && let Some(ctx_account) = Some(ctx.account_id.trim()).filter(|v| !v.is_empty())
    {
        account_source = "selected_context";
        account_id = ctx_account.to_string();
    }

    let mut portfolio_source = "";
    let mut portfolio_id = None::<String>;
    if let Some(explicit) = explicit_portfolio_id
        .map(str::trim)
        .filter(|v| !v.is_empty())
    {
        portfolio_source = "explicit";
        portfolio_id = Some(explicit.to_string());
    } else if let Some(ctx) = &context
        && let Some(ctx_portfolio) = ctx.portfolio_id.as_deref().filter(|v| !v.is_empty())
    {
        portfolio_source = "selected_context";
        portfolio_id = Some(ctx_portfolio.to_string());
    }

    if let Some(portfolio_id) = portfolio_id {
        return Ok(ResolvedBrokerIds {
            account_id,
            portfolio_id,
            account_source,
            portfolio_source,
        });
    }

    let resolve_response = execute_with_refresh_retry(
        session_manager,
        env,
        env_cfg,
        session,
        access_context,
        dpop_options,
        |token| {
            execute_graphql(
                &env_cfg.graphql_url,
                token,
                RESOLVE_BROKER_IDS_QUERY,
                &json!({ "id": account_id }),
                Some("ResolveBrokerIds"),
                access_context,
                dpop_options,
            )
        },
    )?;
    if let Some(resolved_account) = resolve_response
        .get("account")
        .and_then(|v| v.get("id"))
        .and_then(Value::as_str)
        .filter(|v| !v.is_empty())
    {
        account_source = "auto_resolve";
        account_id = resolved_account.to_string();
    }

    if portfolio_id.is_none() {
        let candidates = crate::broker::portfolios::personal_portfolio_ids(&resolve_response)
            .unwrap_or_default();
        portfolio_id = resolve_portfolio_id_from_candidates(candidates)?;
        if let Some(resolved) = portfolio_id {
            portfolio_source = "auto_resolve";
            portfolio_id = Some(resolved);
        }
    }

    let portfolio_id = portfolio_id.with_context(|| {
        format!("Unable to resolve broker portfolio id. Provide --portfolio-id or set one via `{EXECUTABLE_NAME} broker context select --portfolio-id ...`")
    })?;

    Ok(ResolvedBrokerIds {
        account_id,
        portfolio_id,
        account_source,
        portfolio_source,
    })
}

fn resolve_portfolio_id_from_candidates(candidates: Vec<String>) -> Result<Option<String>> {
    let candidates = normalize_portfolio_ids(candidates);

    match candidates.len() {
        0 => Ok(None),
        1 => Ok(candidates.into_iter().next()),
        _ => bail!(
            "Unable to resolve broker portfolio id: multiple portfolios found [{}]. Provide --portfolio-id or set one via `{EXECUTABLE_NAME} broker context select --portfolio-id ...`",
            candidates.join(", ")
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn broker_portfolio_resolution_normalizes_whitespace_equivalent_duplicates() {
        let resolved = resolve_portfolio_id_from_candidates(vec![
            " portfolio-1 ".to_string(),
            "portfolio-1".to_string(),
        ])
        .expect("resolve portfolio id");

        assert_eq!(resolved.as_deref(), Some("portfolio-1"));
    }
}
