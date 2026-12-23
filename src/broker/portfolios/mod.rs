//! Shared Broker portfolio discovery, selection and local access controls.

pub(crate) mod context;

use anyhow::{Context, Result, bail};
use clap::Args;
use serde_json::{Value, json};

use crate::active_session::{load_active_session, resolve_active_env};
use crate::broker_context::load_context;
use crate::config::{AppConfig, EnvConfig, TargetEnv};
use crate::diagnostic::Diagnostic;
use crate::graphql::{GraphqlAccessContext, execute_graphql};
use crate::identity::session_refresh::execute_with_refresh_retry;
use crate::platform::EXECUTABLE_NAME;
use crate::session::{Session, SessionManager};

pub(crate) const RESOLVE_BROKER_IDS_QUERY: &str = r#"
query ResolveBrokerIds($id: ID!) {
  account(id: $id) {
    id
    brokerPortfolios {
      id
      configuration
    }
  }
}
"#;

#[derive(Debug)]
pub(crate) struct ResolvedBrokerIds {
    pub(crate) account_id: String,
    pub(crate) portfolio_id: String,
    pub(crate) account_source: &'static str,
    pub(crate) portfolio_source: &'static str,
}

fn allowed_ids(config: &AppConfig) -> Option<&[String]> {
    config
        .access_controls
        .as_ref()?
        .allowed_broker_portfolio_ids
        .as_deref()
}

fn permits(config: &AppConfig, id: &str) -> bool {
    allowed_ids(config).is_none_or(|ids| ids.iter().any(|allowed| allowed == id.trim()))
}

fn access_denied() -> anyhow::Error {
    Diagnostic::new(
        "broker_portfolio_not_allowed",
        10,
        "Local access controls do not permit the requested Broker portfolio",
        vec!["Select a permitted portfolio or update access_controls.allowed_broker_portfolio_ids in config.toml.".to_string()],
    ).into()
}

pub(crate) fn validate_id(config: &AppConfig, id: &str) -> Result<()> {
    if !permits(config, id) {
        return Err(access_denied());
    }
    Ok(())
}

pub(crate) fn capabilities(config: &AppConfig) -> Value {
    let ids = allowed_ids(config);
    json!({
        "enabled": ids.is_some(),
        "allowed_broker_portfolio_ids": ids,
    })
}

pub(crate) struct PortfolioDiscovery {
    pub(crate) account_id: Option<String>,
    portfolio_ids: Vec<String>,
    all_portfolios_denied: bool,
}

impl PortfolioDiscovery {
    fn from_response(config: &AppConfig, response: &Value) -> Result<Self> {
        let mut portfolio_ids = personal_portfolio_ids(response)?;
        let had_candidates = !portfolio_ids.is_empty();
        portfolio_ids.retain(|id| permits(config, id));
        let all_portfolios_denied = had_candidates && portfolio_ids.is_empty();
        let account_id = response
            .pointer("/account/id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .map(String::from);
        Ok(Self {
            account_id,
            portfolio_ids,
            all_portfolios_denied,
        })
    }

    pub(crate) fn sole_portfolio(&self) -> Option<&str> {
        match self.portfolio_ids.as_slice() {
            [id] => Some(id),
            _ => None,
        }
    }

    pub(crate) fn ensure_supported(&self, account_id: &str, portfolio_id: &str) -> Result<()> {
        if self.account_id.as_deref() != Some(account_id) {
            bail!(
                "Trade response invalid: portfolio discovery account does not match selected account"
            );
        }
        if !self.portfolio_ids.iter().any(|id| id == portfolio_id) {
            bail!(
                "Trade input invalid: --portfolio-id must select an accessible supported personal portfolio"
            );
        }
        Ok(())
    }

    fn payload(&self) -> Value {
        let status = match self.portfolio_ids.len() {
            0 => "none_available",
            1 => "auto_resolved",
            _ => "selection_required",
        };
        json!({
            "portfolios": self.portfolio_ids.iter().map(|id| json!({"portfolio_id":id})).collect::<Vec<_>>(),
            "resolution": {
                "status": status,
                "auto_resolved_portfolio_id": self.sole_portfolio(),
            },
        })
    }
}

pub(crate) fn discover(
    sessions: &mut SessionManager,
    env: TargetEnv,
    env_cfg: &EnvConfig,
    session: &mut Session,
    access_context: GraphqlAccessContext,
    config: &AppConfig,
    account_id: &str,
) -> Result<PortfolioDiscovery> {
    if allowed_ids(config).is_some_and(<[String]>::is_empty) {
        return Ok(PortfolioDiscovery {
            account_id: Some(account_id.to_string()),
            portfolio_ids: vec![],
            all_portfolios_denied: true,
        });
    }
    let options = crate::channel::current_dpop_runtime_options(config);
    let response = execute_with_refresh_retry(
        sessions,
        env,
        env_cfg,
        session,
        access_context,
        &options,
        |token| {
            execute_graphql(
                &env_cfg.graphql_url,
                token,
                RESOLVE_BROKER_IDS_QUERY,
                &json!({"id":account_id}),
                Some("ResolveBrokerIds"),
                access_context,
                &options,
            )
        },
    )?;
    PortfolioDiscovery::from_response(config, &response)
}

#[derive(Debug, Args)]
pub struct BrokerPortfoliosArgs {
    #[arg(long, help = "Print compact JSON")]
    pub json: bool,
}

pub(crate) fn execute_broker_portfolios(
    _args: BrokerPortfoliosArgs,
    config: &AppConfig,
    sessions: &mut SessionManager,
) -> Result<Value> {
    let options = crate::channel::current_dpop_runtime_options(config);
    let env = resolve_active_env(sessions)?;
    let env_cfg = crate::channel::current_env_config();
    let loaded = load_active_session(sessions, env, &env_cfg, &options)?;
    let mut session = loaded.session;
    let account_id = session.person_id.trim().to_string();
    if account_id.is_empty() {
        bail!("Broker context invalid: session person id must be a non-empty string");
    }
    Ok(discover(
        sessions,
        env,
        &env_cfg,
        &mut session,
        loaded.access_context,
        config,
        &account_id,
    )?
    .payload())
}

pub(crate) fn resolve_broker_ids(
    sessions: &mut SessionManager,
    env: TargetEnv,
    env_cfg: &EnvConfig,
    session: &mut Session,
    access_context: GraphqlAccessContext,
    config: &AppConfig,
    explicit_portfolio_id: Option<&str>,
) -> Result<ResolvedBrokerIds> {
    let context = load_context().ok().flatten();
    let (mut account_id, mut account_source) = context
        .as_ref()
        .map(|ctx| ctx.account_id.trim())
        .filter(|id| !id.is_empty())
        .map(|id| (id.to_string(), "selected_context"))
        .unwrap_or_else(|| (session.person_id.clone(), "auto_session_person_id"));
    let explicit = explicit_portfolio_id
        .map(str::trim)
        .filter(|id| !id.is_empty());
    let saved = context
        .as_ref()
        .and_then(|ctx| ctx.portfolio_id.as_deref())
        .map(str::trim)
        .filter(|id| !id.is_empty());
    if let Some((id, source)) = explicit
        .map(|id| (id, "explicit"))
        .or_else(|| saved.map(|id| (id, "selected_context")))
    {
        validate_id(config, id)?;
        return Ok(ResolvedBrokerIds {
            account_id,
            portfolio_id: id.to_string(),
            account_source,
            portfolio_source: source,
        });
    }
    if allowed_ids(config).is_some_and(<[String]>::is_empty) {
        return Err(access_denied());
    }
    let found = discover(
        sessions,
        env,
        env_cfg,
        session,
        access_context,
        config,
        &account_id,
    )?;
    if found.all_portfolios_denied {
        return Err(access_denied());
    }
    if let Some(id) = found.account_id {
        account_id = id;
        account_source = "auto_resolve";
    }
    let portfolio_id = resolve_portfolio_id_from_candidates(found.portfolio_ids)?.with_context(|| {
        format!("Unable to resolve broker portfolio id. Provide --portfolio-id or set one via `{EXECUTABLE_NAME} broker context select --portfolio-id ...`")
    })?;
    Ok(ResolvedBrokerIds {
        account_id,
        portfolio_id,
        account_source,
        portfolio_source: "auto_resolve",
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

fn personal_portfolio_ids(response: &Value) -> Result<Vec<String>> {
    let account = response
        .get("account")
        .and_then(Value::as_object)
        .ok_or_else(|| anyhow::anyhow!("Broker response invalid: missing account"))?;
    let broker_portfolios = account
        .get("brokerPortfolios")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            anyhow::anyhow!("Broker response invalid: missing account.brokerPortfolios")
        })?;

    let portfolio_ids = broker_portfolios
        .iter()
        .filter(|portfolio| {
            portfolio.get("configuration").and_then(Value::as_str) == Some("SINGLE")
        })
        .map(|portfolio| {
            portfolio
                .get("id")
                .and_then(Value::as_str)
                .map(ToString::to_string)
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "Broker response invalid: account.brokerPortfolios[].id must be a string"
                    )
                })
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(normalize_portfolio_ids(portfolio_ids))
}

pub(crate) fn normalize_portfolio_ids(portfolio_ids: Vec<String>) -> Vec<String> {
    let mut portfolio_ids = portfolio_ids
        .into_iter()
        .map(|portfolio_id| portfolio_id.trim().to_string())
        .filter(|portfolio_id| !portfolio_id.is_empty())
        .collect::<Vec<_>>();
    portfolio_ids.sort();
    portfolio_ids.dedup();
    portfolio_ids
}

pub(crate) fn render_broker_portfolios_text(payload: &Value) -> Vec<String> {
    let status = payload
        .pointer("/resolution/status")
        .and_then(Value::as_str)
        .unwrap_or("<unknown>");
    let auto_resolved_portfolio_id = payload
        .pointer("/resolution/auto_resolved_portfolio_id")
        .and_then(Value::as_str);
    let portfolios = payload
        .get("portfolios")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    let mut lines = vec![format!("resolution: {status}")];
    if let Some(portfolio_id) = auto_resolved_portfolio_id {
        lines.push(format!("auto_resolved_portfolio_id: {portfolio_id}"));
    }
    if portfolios.is_empty() {
        lines.push("portfolios: <none>".to_string());
    } else {
        lines.push("portfolios:".to_string());
        lines.extend(portfolios.iter().filter_map(|portfolio| {
            portfolio
                .get("portfolio_id")
                .and_then(Value::as_str)
                .map(|portfolio_id| format!("- {portfolio_id}"))
        }));
    }
    if status == "selection_required" {
        lines.push(
            format!("Select one with `{EXECUTABLE_NAME} broker context select --portfolio-id <PORTFOLIO_ID>`."),
        );
    }
    lines
}

#[cfg(test)]
mod tests;
