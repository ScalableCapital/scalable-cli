use std::collections::HashSet;

use anyhow::Result;
use serde_json::{Value, json};

use crate::active_session::{load_active_session, resolve_active_env};
use crate::config::{AppConfig, EnvConfig, TargetEnv};
use crate::graphql::{GraphqlAccessContext, execute_graphql};
use crate::identity::session_refresh::execute_with_refresh_retry;
use crate::platform::dpop::DpopRuntimeOptions;
use crate::session::{Session, SessionManager};

#[derive(Debug, clap::Args)]
pub(crate) struct Args {
    #[arg(long, help = "Print a JSON envelope")]
    pub(crate) json: bool,
}

pub(super) const QUERY: &str = r#"
query WealthPortfolios($accountId: ID!) {
  account(id: $accountId) {
    id
    wealthPortfolios {
      configuration
      id
      personalizations { name }
      portfolioSummary { name cancelled invested portfolioType accountOpeningStatus }
    }
  }
}
"#;

pub(super) fn execute(config: &AppConfig, sessions: &mut SessionManager) -> Result<Value> {
    let env = resolve_active_env(sessions)?;
    let env_cfg = crate::channel::current_env_config();
    let dpop = crate::channel::current_dpop_runtime_options(config);
    let mut loaded = load_active_session(sessions, env, &env_cfg, &dpop)?;
    discover(
        sessions,
        env,
        &env_cfg,
        &mut loaded.session,
        loaded.access_context,
        &dpop,
    )
}

pub(super) fn discover(
    sessions: &mut SessionManager,
    env: TargetEnv,
    env_cfg: &EnvConfig,
    session: &mut Session,
    access: GraphqlAccessContext,
    dpop: &DpopRuntimeOptions,
) -> Result<Value> {
    let variables = json!({"accountId": session.person_id});
    let response =
        execute_with_refresh_retry(sessions, env, env_cfg, session, access, dpop, |token| {
            execute_graphql(
                &env_cfg.graphql_url,
                token,
                QUERY,
                &variables,
                Some("WealthPortfolios"),
                access,
                dpop,
            )
        })?;
    project(&response, &session.person_id)
}

pub(super) fn project(response: &Value, person_id: &str) -> Result<Value> {
    let account = response
        .get("account")
        .and_then(Value::as_object)
        .ok_or_else(|| super::invalid("account"))?;
    if account.get("id").and_then(Value::as_str) != Some(person_id) {
        return Err(super::invalid("account.id"));
    }
    let items = account
        .get("wealthPortfolios")
        .and_then(Value::as_array)
        .ok_or_else(|| super::invalid("account.wealthPortfolios"))?;
    let mut seen = HashSet::new();
    let mut portfolios = Vec::with_capacity(items.len());
    for item in items {
        let item = item
            .as_object()
            .ok_or_else(|| super::invalid("wealthPortfolios[]"))?;
        // Collection membership alone does not establish supported product scope.
        if item.get("configuration").and_then(Value::as_str) != Some("SINGLE") {
            continue;
        }
        let id = item
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty() && id.trim() == *id)
            .ok_or_else(|| super::invalid("wealthPortfolios[].id"))?;
        if !seen.insert(id) {
            return Err(super::invalid("wealthPortfolios[].id (duplicate)"));
        }
        let summary = optional_object(item.get("portfolioSummary"), "portfolioSummary")?;
        let personalizations = optional_object(item.get("personalizations"), "personalizations")?;
        let name = optional_string(summary.get("name"), "portfolioSummary.name")?;
        let personalized_name =
            optional_string(personalizations.get("name"), "personalizations.name")?;
        let display = personalized_name
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| name.as_str().filter(|s| !s.trim().is_empty()))
            .unwrap_or(id)
            .trim();
        portfolios.push(json!({
            "portfolio_id": id, "display_name": display,
            "name": name, "personalized_name": personalized_name,
            "portfolio_type": optional_string(summary.get("portfolioType"), "portfolioSummary.portfolioType")?,
            "account_opening_status": optional_string(summary.get("accountOpeningStatus"), "portfolioSummary.accountOpeningStatus")?,
            "cancelled": optional_bool(summary.get("cancelled"), "portfolioSummary.cancelled")?,
            "invested": optional_bool(summary.get("invested"), "portfolioSummary.invested")?
        }));
    }
    Ok(json!({"portfolios": portfolios}))
}

fn optional_object<'a>(value: Option<&'a Value>, field: &'static str) -> Result<&'a Value> {
    match value {
        None | Some(Value::Null) => Ok(&Value::Null),
        Some(object @ Value::Object(_)) => Ok(object),
        _ => Err(super::invalid(field)),
    }
}

fn optional_string(value: Option<&Value>, field: &'static str) -> Result<Value> {
    match value {
        None | Some(Value::Null) => Ok(Value::Null),
        Some(value @ Value::String(_)) => Ok(value.clone()),
        _ => Err(super::invalid(field)),
    }
}

fn optional_bool(value: Option<&Value>, field: &'static str) -> Result<Value> {
    match value {
        None | Some(Value::Null) => Ok(Value::Null),
        Some(Value::Bool(value)) => Ok(json!(value)),
        _ => Err(super::invalid(field)),
    }
}

pub(super) fn select<'a>(
    payload: &'a Value,
    explicit: Option<&str>,
) -> Result<(&'a Value, &'static str)> {
    let portfolios = payload["portfolios"]
        .as_array()
        .ok_or_else(|| super::invalid("portfolios"))?;
    if let Some(id) = explicit {
        return portfolios
            .iter()
            .find(|p| p["portfolio_id"].as_str() == Some(id))
            .map(|p| (p, "explicit"))
            .ok_or_else(|| {
                super::selection_error("The requested ID is not an accessible Wealth portfolio.")
            });
    }
    match portfolios.as_slice() {
        [portfolio] => Ok((portfolio, "discovery")),
        [] => Err(super::selection_error(
            "No accessible Wealth portfolios found.",
        )),
        _ => Err(super::selection_error(
            "Multiple Wealth portfolios found; provide --portfolio-id.",
        )),
    }
}

pub(super) fn render(payload: &Value) -> Vec<String> {
    let Some(items) = payload["portfolios"]
        .as_array()
        .filter(|items| !items.is_empty())
    else {
        return vec!["No accessible Wealth portfolios found.".into()];
    };
    items
        .iter()
        .map(|p| {
            format!(
                "{} ({}) | type: {} | opening: {} | invested: {} | cancelled: {}",
                super::text(&p["display_name"]),
                super::text(&p["portfolio_id"]),
                super::text(&p["portfolio_type"]),
                super::text(&p["account_opening_status"]),
                p["invested"],
                p["cancelled"]
            )
        })
        .collect()
}
