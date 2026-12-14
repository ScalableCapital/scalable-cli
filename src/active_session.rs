use anyhow::{Result, bail};

use crate::config::{EnvConfig, TargetEnv};
use crate::graphql::GraphqlAccessContext;
use crate::identity::session_refresh::refresh_loaded_session_if_needed;
use crate::platform::EXECUTABLE_NAME;
use crate::platform::dpop::DpopRuntimeOptions;
use crate::session::{Session, SessionManager};
use crate::transport_security::validate_env_transport_security;

pub(crate) struct LoadedActiveSession {
    pub(crate) session: Session,
    pub(crate) access_context: GraphqlAccessContext,
}

pub(crate) fn resolve_active_env(session_manager: &SessionManager) -> Result<TargetEnv> {
    let stored = session_manager.load_required_active()?;
    crate::channel::require_current_channel(stored.env)?;
    Ok(stored.env)
}

pub(crate) fn load_active_session(
    session_manager: &mut SessionManager,
    env: TargetEnv,
    env_cfg: &EnvConfig,
    dpop_options: &DpopRuntimeOptions,
) -> Result<LoadedActiveSession> {
    validate_env_transport_security(env_cfg)?;
    let stored = session_manager.load_required_active()?;
    if stored.env != env {
        bail!(
            "Stored session belongs to {}, not {env}. Run '{EXECUTABLE_NAME} login' to replace it.",
            stored.env
        );
    }
    let access_context = GraphqlAccessContext::with_session_mode(stored.mode);
    let session =
        refresh_loaded_session_if_needed(session_manager, env, env_cfg, stored, dpop_options)?;
    Ok(LoadedActiveSession {
        session,
        access_context,
    })
}
