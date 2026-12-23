use std::collections::HashMap;

use anyhow::{Context, Result};
use reqwest::StatusCode;
use reqwest::blocking::Client;
use reqwest::header::HeaderMap;
use reqwest::redirect::Policy;
use serde::Deserialize;

use crate::platform::EXECUTABLE_NAME;
use crate::platform::dpop::DpopKeyMaterial;
use crate::transport_security::{
    CLI_USER_AGENT, RUNTIME_HTTP_TIMEOUT, configure_client_builder, reject_redirect,
    validate_https_url,
};

pub(crate) const REFRESH_RELOGIN_REQUIRED_PREFIX: &str = "REFRESH_RELOGIN_REQUIRED:";

/// The point at which a refresh attempt failed. A transport error after
/// `RequestSent` is ambiguous: the issuer may have rotated the credential
/// even though the CLI did not receive a usable response.
#[derive(Debug)]
pub(crate) enum RefreshExchangeError {
    BeforeRequest(anyhow::Error),
    ConnectionFailed(anyhow::Error),
    RequestSent(anyhow::Error),
}

impl RefreshExchangeError {
    pub(crate) fn before_request(error: anyhow::Error) -> Self {
        Self::BeforeRequest(error)
    }

    pub(crate) fn request_sent(error: anyhow::Error) -> Self {
        Self::RequestSent(error)
    }

    fn into_error(self) -> anyhow::Error {
        match self {
            Self::BeforeRequest(error)
            | Self::ConnectionFailed(error)
            | Self::RequestSent(error) => error,
        }
    }
}

#[derive(Debug, Deserialize)]
pub(crate) struct DeviceErrorResponse {
    pub(crate) error: String,
    #[serde(default)]
    pub(crate) error_description: Option<String>,
}

pub(crate) fn send_refresh_form(
    url: &str,
    form: &HashMap<&str, &str>,
    key_material: &DpopKeyMaterial,
) -> std::result::Result<reqwest::blocking::Response, RefreshExchangeError> {
    let client = configure_client_builder(
        Client::builder()
            .user_agent(CLI_USER_AGENT)
            .timeout(RUNTIME_HTTP_TIMEOUT)
            .redirect(Policy::none())
            .retry(reqwest::retry::never()),
    )
    .build()
    .context("Failed to build HTTPS-only refresh client")
    .map_err(RefreshExchangeError::before_request)?;
    send_oauth_form_with_attempt_stage(&client, url, form, "Token refresh", key_material, true)
}

pub(crate) fn send_oauth_form(
    client: &Client,
    url: &str,
    form: &HashMap<&str, &str>,
    action: &str,
    key_material: &DpopKeyMaterial,
) -> Result<reqwest::blocking::Response> {
    send_oauth_form_with_attempt_stage(client, url, form, action, key_material, false)
        .map_err(RefreshExchangeError::into_error)
}

fn send_oauth_form_with_attempt_stage(
    client: &Client,
    url: &str,
    form: &HashMap<&str, &str>,
    action: &str,
    key_material: &DpopKeyMaterial,
    classify_connection_failure: bool,
) -> std::result::Result<reqwest::blocking::Response, RefreshExchangeError> {
    let validated_url = validate_https_url(url, "auth endpoint URL")
        .with_context(|| format!("Invalid URL for {action}: {url}"))
        .map_err(RefreshExchangeError::before_request)?
        .to_string();
    let mut nonce = None::<String>;
    for attempt in 0..2 {
        let mut request = client.post(&validated_url).form(form);
        let proof = key_material
            .proof_for_request("POST", &validated_url, nonce.as_deref(), None)
            .with_context(|| format!("Failed generating DPoP proof for {action}"))
            .map_err(RefreshExchangeError::before_request)?;
        request = request.header("DPoP", proof);

        let response = request.send().map_err(|error| {
            // Only the dedicated refresh client disables automatic replays.
            // After any response, conservatively retain ambiguity.
            let connection_failed =
                classify_connection_failure && attempt == 0 && error.is_connect();
            let error = anyhow::Error::new(error).context(format!("Failed performing {action}"));
            if connection_failed {
                RefreshExchangeError::ConnectionFailed(error)
            } else {
                RefreshExchangeError::request_sent(error)
            }
        })?;

        reject_redirect(response.status(), action).map_err(RefreshExchangeError::request_sent)?;

        if response.status().is_success() {
            return Ok(response);
        }

        let status = response.status();
        let retry_nonce = dpop_nonce_from_headers(response.headers());
        let body = response.text().unwrap_or_default();
        if attempt == 0 && should_retry_with_dpop_nonce(status, retry_nonce.as_deref(), &body) {
            nonce = retry_nonce;
            continue;
        }

        let message = format_oauth_error(action, status, &body);
        return Err(RefreshExchangeError::request_sent(anyhow::anyhow!(
            with_dpop_troubleshooting_hint(message, status, &body)
        )));
    }

    unreachable!("OAuth form retry loop should always return");
}

pub(crate) fn dpop_nonce_from_headers(headers: &HeaderMap) -> Option<String> {
    headers
        .get("DPoP-Nonce")
        .or_else(|| headers.get("dpop-nonce"))
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToString::to_string)
}

pub(crate) fn should_retry_with_dpop_nonce(
    status: StatusCode,
    nonce: Option<&str>,
    response_body: &str,
) -> bool {
    let Some(nonce_value) = nonce else {
        return false;
    };
    if nonce_value.is_empty() {
        return false;
    }

    let lower_body = response_body.to_lowercase();
    status == StatusCode::UNAUTHORIZED
        || lower_body.contains("use_dpop_nonce")
        || lower_body.contains("invalid_dpop_proof")
}

pub(crate) fn format_oauth_error(action: &str, status: StatusCode, body: &str) -> String {
    let parsed = serde_json::from_str::<DeviceErrorResponse>(body).ok();
    let code = parsed
        .as_ref()
        .map(|p| p.error.as_str())
        .unwrap_or("unknown_error");
    let desc = parsed
        .as_ref()
        .and_then(|p| p.error_description.as_deref())
        .unwrap_or(body)
        .trim();

    if action == "Token refresh" && code == "invalid_grant" {
        return format!(
            "{REFRESH_RELOGIN_REQUIRED_PREFIX} Token refresh requires a new login (OAuth {} - {code}). Run '{EXECUTABLE_NAME} login'.",
            status.as_u16()
        );
    }

    let mut message = format!("{action} failed (OAuth {} - {code})", status.as_u16());

    let lower_desc = desc.to_lowercase();
    match code {
        "unauthorized_client" | "unsupported_grant_type" => {
            message.push_str(
                ". The required grant type is likely not enabled for this application (Device Code or Refresh Token).",
            );
        }
        "invalid_request" if lower_desc.contains("audience") => {
            message.push_str(
                ". Check OAuth API audience configuration and ensure it matches the CLI environment config.",
            );
        }
        "invalid_request" if lower_desc.contains("scope") => {
            message.push_str(". Check requested scopes in OAuth and application API permissions.");
        }
        _ => {}
    }

    message
}

pub(crate) fn with_dpop_troubleshooting_hint(
    message: String,
    status: StatusCode,
    body: &str,
) -> String {
    let lower_body = body.to_lowercase();
    if status == StatusCode::UNAUTHORIZED
        && (lower_body.contains("use_dpop_nonce")
            || lower_body.contains("invalid_dpop_proof")
            || lower_body.contains("\"dpop"))
    {
        return format!(
            "{message}. DPoP validation failed; verify your system clock is in sync and retry."
        );
    }

    message
}

#[cfg(test)]
mod tests {
    use super::*;
    use mockito::{Matcher, Server};

    #[test]
    fn send_oauth_form_adds_dpop_header_when_enabled() {
        let mut server = Server::new();
        let _m = server
            .mock("POST", "/oauth/token")
            .match_header("dpop", Matcher::Regex(".+".to_string()))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(r#"{"ok":true}"#)
            .create();

        let client = Client::new();
        let mut form = HashMap::new();
        form.insert("grant_type", "refresh_token");
        form.insert("client_id", "client-id");
        form.insert("refresh_token", "refresh-1");

        let dpop = DpopKeyMaterial::from_private_scalar_bytes([9_u8; 32]).expect("fixed dpop key");

        let response = send_oauth_form(
            &client,
            &format!("{}/oauth/token", server.url()),
            &form,
            "Token refresh",
            &dpop,
        )
        .expect("request should succeed");

        assert!(response.status().is_success());
    }

    #[test]
    fn send_oauth_form_retries_once_when_dpop_nonce_is_challenged() {
        let mut server = Server::new();
        let first = server
            .mock("POST", "/oauth/token")
            .match_header("dpop", Matcher::Regex(".+".to_string()))
            .with_status(401)
            .with_header("DPoP-Nonce", "nonce-1")
            .with_header("content-type", "application/json")
            .with_body(r#"{"error":"use_dpop_nonce","error_description":"Provide DPoP nonce"}"#)
            .expect(1)
            .create();
        let second = server
            .mock("POST", "/oauth/token")
            .match_header("dpop", Matcher::Regex(".+".to_string()))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(r#"{"ok":true}"#)
            .expect(1)
            .create();

        let client = Client::new();
        let mut form = HashMap::new();
        form.insert("grant_type", "refresh_token");
        form.insert("client_id", "client-id");
        form.insert("refresh_token", "refresh-1");
        let dpop = DpopKeyMaterial::from_private_scalar_bytes([4_u8; 32]).expect("fixed dpop key");

        let response = send_oauth_form(
            &client,
            &format!("{}/oauth/token", server.url()),
            &form,
            "Token refresh",
            &dpop,
        )
        .expect("request should succeed on retry");

        assert!(response.status().is_success());
        first.assert();
        second.assert();
    }

    #[test]
    fn send_oauth_form_adds_dpop_clock_hint_when_proof_is_rejected() {
        let mut server = Server::new();
        let first = server
            .mock("POST", "/oauth/token")
            .match_header("dpop", Matcher::Regex(".+".to_string()))
            .with_status(401)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{"error":"invalid_dpop_proof","error_description":"DPoP proof was rejected"}"#,
            )
            .expect(1)
            .create();

        let client = Client::new();
        let mut form = HashMap::new();
        form.insert("grant_type", "refresh_token");
        form.insert("client_id", "client-id");
        form.insert("refresh_token", "refresh-1");
        let dpop = DpopKeyMaterial::from_private_scalar_bytes([8_u8; 32]).expect("fixed dpop key");

        let err = send_oauth_form(
            &client,
            &format!("{}/oauth/token", server.url()),
            &form,
            "Token refresh",
            &dpop,
        )
        .expect_err("request should fail with dpop troubleshooting hint");

        let msg = err.to_string();
        assert!(msg.contains("Token refresh failed"));
        assert!(msg.contains("system clock is in sync"));
        first.assert();
    }

    #[test]
    fn send_oauth_form_error_omits_raw_error_description() {
        let mut server = Server::new();
        let marker = "LEAK_SECRET_AUTH_3";
        let _m = server
            .mock("POST", "/oauth/token")
            .with_status(403)
            .with_header("content-type", "application/json")
            .with_body(format!(
                r#"{{"error":"unauthorized_client","error_description":"grant blocked: {marker}"}}"#
            ))
            .create();

        let client = Client::new();
        let mut form = HashMap::new();
        form.insert("grant_type", "refresh_token");
        form.insert("client_id", "client-id");
        form.insert("refresh_token", "refresh-1");

        let err = send_oauth_form(
            &client,
            &format!("{}/oauth/token", server.url()),
            &form,
            "Token refresh",
            &DpopKeyMaterial::from_private_scalar_bytes([3_u8; 32]).expect("fixed dpop key"),
        )
        .expect_err("request should fail");

        let msg = err.to_string();
        assert!(msg.contains("Token refresh failed (OAuth 403 - unauthorized_client)"));
        assert!(!msg.contains(marker));
    }

    #[test]
    fn response_timeout_retains_an_ambiguous_outcome() {
        use std::time::Duration;

        let mut server = Server::new();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let release_rx = std::sync::Mutex::new(release_rx);
        let response = server
            .mock("POST", "/oauth/token")
            .with_status_code_from_request(move |_| {
                release_rx
                    .lock()
                    .expect("release lock")
                    .recv_timeout(Duration::from_secs(5))
                    .expect("release issuer");
                200
            })
            .expect(1)
            .create();
        let client = Client::builder()
            .timeout(Duration::from_millis(250))
            .redirect(Policy::none())
            .retry(reqwest::retry::never())
            .build()
            .expect("client");
        let key = DpopKeyMaterial::from_private_scalar_bytes([3_u8; 32]).expect("key");
        let error = send_oauth_form_with_attempt_stage(
            &client,
            &format!("{}/oauth/token", server.url()),
            &HashMap::from([("refresh_token", "synthetic-refresh-token")]),
            "Token refresh",
            &key,
            true,
        )
        .expect_err("issuer response times out");
        release_tx.send(()).expect("release issuer");
        response.assert();

        let RefreshExchangeError::RequestSent(error) = error else {
            panic!("a response timeout must retain ambiguity");
        };
        assert!(
            error
                .downcast_ref::<reqwest::Error>()
                .expect("transport error")
                .is_timeout()
        );
    }

    #[test]
    fn dns_failure_is_retryable_only_before_the_initial_submission() {
        use reqwest::dns::{Addrs, Name, Resolve, Resolving};
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };

        struct FailingResolver {
            address: std::net::SocketAddr,
            first_succeeds: bool,
            calls: AtomicUsize,
        }

        impl Resolve for FailingResolver {
            fn resolve(&self, _name: Name) -> Resolving {
                let first = self.calls.fetch_add(1, Ordering::Relaxed) == 0;
                let first_address = (self.first_succeeds && first).then_some(self.address);
                Box::pin(async move {
                    match first_address {
                        Some(address) => Ok(Box::new(std::iter::once(address)) as Addrs),
                        None => Err(std::io::Error::other("synthetic DNS failure").into()),
                    }
                })
            }
        }

        for after_challenge in [false, true] {
            let mut server = Server::new();
            let challenge = server
                .mock("POST", "/oauth/token")
                .with_status(401)
                .with_header("DPoP-Nonce", "nonce-1")
                .with_header("connection", "close")
                .with_body(r#"{"error":"use_dpop_nonce"}"#)
                .expect(usize::from(after_challenge))
                .create();
            let client = Client::builder()
                .dns_resolver(Arc::new(FailingResolver {
                    address: server.socket_address(),
                    first_succeeds: after_challenge,
                    calls: AtomicUsize::new(0),
                }))
                .no_proxy()
                .redirect(Policy::none())
                .retry(reqwest::retry::never())
                .build()
                .expect("client");
            let key = DpopKeyMaterial::from_private_scalar_bytes([3_u8; 32]).expect("key");
            let error = send_oauth_form_with_attempt_stage(
                &client,
                &format!(
                    "http://localhost:{}/oauth/token",
                    server.socket_address().port()
                ),
                &HashMap::from([("refresh_token", "synthetic-refresh-token")]),
                "Token refresh",
                &key,
                true,
            )
            .expect_err("DNS fails before the relevant request");

            let transport = match (after_challenge, error) {
                (false, RefreshExchangeError::ConnectionFailed(error))
                | (true, RefreshExchangeError::RequestSent(error)) => error,
                (_, error) => panic!("unexpected exchange classification: {error:?}"),
            };
            let transport = transport
                .downcast_ref::<reqwest::Error>()
                .expect("transport error");
            assert!(transport.is_connect());
            assert!(transport.is_dns());
            challenge.assert();
        }
    }

    #[test]
    fn refresh_does_not_follow_redirects() {
        for (status, redirected_method) in [(302, "GET"), (307, "POST"), (308, "POST")] {
            let mut origin = Server::new();
            let mut target = Server::new();
            let unexpected = target
                .mock(redirected_method, "/redirected-token")
                .with_status(500)
                .expect(0)
                .create();
            let redirect = origin
                .mock("POST", "/oauth/token")
                .with_status(status)
                .with_header("location", &format!("{}/redirected-token", target.url()))
                .with_header("DPoP-Nonce", "synthetic-nonce")
                .with_body(r#"{"error":"use_dpop_nonce"}"#)
                .expect(1)
                .create();
            let key = DpopKeyMaterial::from_private_scalar_bytes([3_u8; 32]).expect("key");
            let error = send_refresh_form(
                &format!("{}/oauth/token", origin.url()),
                &HashMap::from([("refresh_token", "synthetic-refresh-token")]),
                &key,
            )
            .expect_err("redirects cannot prove the refresh token was unused");
            assert!(matches!(error, RefreshExchangeError::RequestSent(_)));
            redirect.assert();
            unexpected.assert();
        }
    }
}
