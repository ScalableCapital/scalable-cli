use std::path::PathBuf;

use anyhow::{Result, bail};
use clap::{Args, Subcommand};
use serde_json::{Value, json};

use super::{discover, validate_id};
use crate::active_session::resolve_active_env;
use crate::broker_context::{BrokerContext, context_file_path, load_context, save_context};
use crate::config::{AppConfig, EnvConfig, TargetEnv};
use crate::graphql::GraphqlAccessContext;
use crate::platform::EXECUTABLE_NAME;
use crate::session::SessionManager;

#[derive(Debug, Args)]
pub struct BrokerContextArgs {
    #[command(subcommand)]
    pub command: BrokerContextCommand,
}

#[derive(Debug, Subcommand)]
pub enum BrokerContextCommand {
    #[command(about = "Show current broker context")]
    Show(BrokerContextShowArgs),
    #[command(about = "Set the active broker context")]
    Select(BrokerContextSelectArgs),
}

#[derive(Debug, Args)]
pub struct BrokerContextShowArgs {
    #[arg(long, help = "Print compact JSON")]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct BrokerContextSelectArgs {
    #[arg(long, help = "Broker portfolio id")]
    pub portfolio_id: String,

    #[arg(long, help = "Print compact JSON")]
    pub json: bool,
}

pub(crate) struct ContextResult {
    path: PathBuf,
    context: Option<BrokerContext>,
    saved: bool,
}

impl ContextResult {
    pub(crate) fn payload(&self) -> Value {
        let mut value = json!({"context_file":self.path, "context":self.context});
        if self.saved {
            value["saved"] = json!(true);
        }
        value
    }

    pub(crate) fn render(&self) -> Vec<String> {
        let mut lines = if self.saved {
            vec!["Saved broker context.".to_string()]
        } else {
            vec![format!("context_file: {}", self.path.display())]
        };
        lines.push(format!(
            "account_id: {}",
            self.context
                .as_ref()
                .map(|ctx| ctx.account_id.as_str())
                .unwrap_or("<unset>")
        ));
        lines.push(format!(
            "portfolio_id: {}",
            self.context
                .as_ref()
                .and_then(|ctx| ctx.portfolio_id.as_deref())
                .unwrap_or("<unset>")
        ));
        lines
    }
}

pub(crate) fn execute(
    command: BrokerContextCommand,
    config: &AppConfig,
    sessions: &SessionManager,
) -> Result<ContextResult> {
    let env = resolve_active_env(sessions)?;
    let (context, saved) = match command {
        BrokerContextCommand::Show(_) => {
            let context = load_context()?;
            if let Some(id) = context.as_ref().and_then(|ctx| ctx.portfolio_id.as_deref()) {
                validate_id(config, id)?;
            }
            (context, false)
        }
        BrokerContextCommand::Select(args) => {
            let id = args.portfolio_id.trim();
            if id.is_empty() {
                bail!("Broker context invalid: --portfolio-id must be a non-empty string");
            }
            validate_id(config, id)?;
            let context = BrokerContext {
                account_id: context_account_or_session_person_id(sessions, env)?,
                portfolio_id: Some(id.to_string()),
            };
            save_context(context.clone())?;
            (Some(context), true)
        }
    };
    Ok(ContextResult {
        path: context_file_path()?,
        context,
        saved,
    })
}

fn context_account_or_session_person_id(
    sessions: &SessionManager,
    env: TargetEnv,
) -> Result<String> {
    if let Some(existing) = load_context()?
        && !existing.account_id.trim().is_empty()
    {
        return Ok(existing.account_id.trim().to_string());
    }
    let stored = sessions.load_required_active()?;
    if stored.env != env {
        bail!(
            "Stored session belongs to {}, not {env}. Run '{EXECUTABLE_NAME} login' to replace it.",
            stored.env
        );
    }
    let account_id = stored.session.person_id.trim();
    if account_id.is_empty() {
        bail!("Broker context invalid: session person id must be a non-empty string");
    }
    Ok(account_id.to_string())
}

pub(crate) fn bootstrap_broker_context_after_login(
    sessions: &mut SessionManager,
    env: TargetEnv,
    env_cfg: &EnvConfig,
    config: &AppConfig,
) -> Result<BrokerContext> {
    let stored = sessions.load_required_active()?;
    if stored.env != env {
        bail!("No active session for {env} after login");
    }
    let mut session = stored.session;
    let mut context = BrokerContext {
        account_id: session.person_id.clone(),
        portfolio_id: None,
    };
    let account_id = session.person_id.clone();
    if let Ok(found) = discover(
        sessions,
        env,
        env_cfg,
        &mut session,
        GraphqlAccessContext::with_session_mode(stored.mode),
        config,
        &account_id,
    ) {
        context.portfolio_id = found.sole_portfolio().map(String::from);
        if let Some(id) = found.account_id {
            context.account_id = id;
        }
    }
    save_context(context.clone())?;
    Ok(context)
}
