use crate::config::{AppConfig, TargetEnv};
use crate::session::{LoginSource, Session, StoredSession};
use mockito::Server;

pub(crate) struct EnvGuard {
    key: &'static str,
    original: Option<String>,
}

impl EnvGuard {
    pub(crate) fn set(key: &'static str, value: String) -> Self {
        let original = std::env::var(key).ok();
        unsafe {
            std::env::set_var(key, value);
        }
        Self { key, original }
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        match &self.original {
            Some(value) => unsafe {
                std::env::set_var(self.key, value);
            },
            None => unsafe {
                std::env::remove_var(self.key);
            },
        }
    }
}

pub(crate) struct TestChannelGuard {
    _override: crate::channel::TestEnvConfigOverrideGuard,
    _lock: std::sync::MutexGuard<'static, ()>,
}

impl TestChannelGuard {
    pub(crate) fn for_server(server: &Server) -> Self {
        let lock = crate::lock_test_env();
        let env_cfg = crate::config::EnvConfig {
            graphql_url: server.url(),
            auth: crate::config::AuthConfig {
                issuer: "https://issuer.test".to_string(),
                audience: "https://audience.test".to_string(),
                client_id: "client-id".to_string(),
            },
        };
        Self {
            _lock: lock,
            _override: crate::channel::TestEnvConfigOverrideGuard::set(env_cfg),
        }
    }
}

fn sample_session() -> Session {
    Session {
        access_token: "test-token".to_string(),
        refresh_token: None,
        expires_at: Some(9_999_999_999),
        person_id: "person-1".to_string(),
        source: LoginSource::DeviceCode,
    }
}

pub(crate) fn sample_stored_session(env: TargetEnv) -> StoredSession {
    StoredSession {
        env,
        session: sample_session(),
        dpop_jwk_thumbprint: Some(current_runtime_dpop_thumbprint()),
        mode: None,
        refresh_recovery_pending: false,
    }
}

pub(crate) fn sample_config() -> AppConfig {
    AppConfig {
        auth: crate::config::RuntimeAuthConfig {
            session_backend: crate::config::SessionBackendPreference::File,
            signing_key_backend: crate::config::DpopKeyBackend::File,
            pkcs11: None,
        },
        trade_controls: None,
        access_controls: None,
    }
}

pub(crate) fn expected_authorization_header() -> &'static str {
    "DPoP test-token"
}

pub(crate) fn ensure_runtime_dpop_key(config: &AppConfig) {
    crate::platform::dpop::DpopKeyMaterial::load_or_create_for_options(
        &crate::channel::current_dpop_runtime_options(config),
    )
    .expect("create runtime dpop key");
}

fn current_runtime_dpop_thumbprint() -> String {
    crate::platform::dpop::DpopKeyMaterial::load_existing_for_options(
        &crate::channel::current_dpop_runtime_options(&sample_config()),
    )
    .expect("load runtime dpop key")
    .jwk_thumbprint()
    .expect("runtime dpop thumbprint")
}
