use std::time::Duration;

use anyhow::{Context, Result, bail};
use reqwest::header::HeaderMap;
use reqwest::header::{AUTHORIZATION, CONTENT_TYPE, RETRY_AFTER};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json, value::RawValue};

use crate::platform::dpop::{DpopKeyMaterial, DpopRuntimeOptions, session_key_relogin_message};
use crate::session::SessionMode;
use crate::transport_security::{
    RUNTIME_HTTP_TIMEOUT, build_blocking_client_https_only_with_timeout, reject_redirect,
    validate_https_url,
};

const GRAPHQL_HTTP_TIMEOUT: Duration = RUNTIME_HTTP_TIMEOUT;

const WHOAMI_QUERY: &str = r#"
query WhoAmI($id: ID!) {
  personOverview(id: $id) {
    id
    externalId
    locale
    personalDetails {
      firstName
      lastName
    }
  }
}
"#;

#[derive(Debug, Serialize)]
struct GraphqlRequest<'a, T: Serialize> {
    query: &'a str,
    variables: &'a T,
    #[serde(skip_serializing_if = "Option::is_none")]
    operation_name: Option<&'a str>,
}

#[derive(Debug, Deserialize)]
struct GraphqlResponse {
    data: Option<Box<RawValue>>,
    errors: Option<Value>,
    #[serde(skip)]
    nonce_retried: bool,
}

/// Keep structured evidence for feature-specific recovery, even without partial
/// data. Only the existing sanitized message may be displayed or debugged.
pub(crate) struct GraphqlApplicationError {
    pub(crate) data: Option<Box<RawValue>>,
    pub(crate) errors: Value,
    pub(crate) nonce_retried: bool,
    message: String,
}

impl std::fmt::Debug for GraphqlApplicationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GraphqlApplicationError")
            .field("message", &self.message)
            .finish_non_exhaustive()
    }
}

impl std::fmt::Display for GraphqlApplicationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for GraphqlApplicationError {}

/// A structured server failure from a read. Root classifies this only after
/// existing security, recovery and domain outcomes have had precedence.
#[derive(Debug)]
pub(crate) struct GraphqlReadServerError(String);

impl std::fmt::Display for GraphqlReadServerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for GraphqlReadServerError {}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct GraphqlAccessContext {
    pub session_mode: Option<SessionMode>,
}

impl GraphqlAccessContext {
    pub const fn with_session_mode(session_mode: Option<SessionMode>) -> Self {
        Self { session_mode }
    }
}

struct GraphqlDpopContext {
    key_material: DpopKeyMaterial,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Login2faState {
    pub enabled: Option<bool>,
    pub has_approved_session: Option<bool>,
}

impl GraphqlDpopContext {
    fn from_runtime_options(options: &DpopRuntimeOptions) -> Result<Self> {
        let key_material = DpopKeyMaterial::load_existing_for_options(options)
            .with_context(session_key_relogin_message)?;
        Ok(Self { key_material })
    }

    #[cfg(test)]
    fn with_key_material_for_tests(key_material: DpopKeyMaterial) -> Self {
        Self { key_material }
    }
}

pub(crate) const LOCAL_READ_ONLY_ERROR_PREFIX: &str = "LOCAL_READ_ONLY:";
pub(crate) const BROKER_TRANSACTION_NOT_FOUND_ERROR_PREFIX: &str = "Broker transaction not found:";

pub fn execute_graphql<T: Serialize>(
    endpoint: &str,
    token: &str,
    query: &str,
    variables: &T,
    operation_name: Option<&str>,
    access_context: GraphqlAccessContext,
    dpop_options: &DpopRuntimeOptions,
) -> Result<Value> {
    execute_graphql_with_headers(
        endpoint,
        token,
        query,
        variables,
        operation_name,
        access_context,
        &[],
        dpop_options,
    )
}

pub(crate) fn execute_graphql_typed<R: DeserializeOwned, T: Serialize>(
    endpoint: &str,
    token: &str,
    query: &str,
    variables: &T,
    operation_name: Option<&str>,
    access_context: GraphqlAccessContext,
    dpop_options: &DpopRuntimeOptions,
) -> Result<R> {
    let dpop = GraphqlDpopContext::from_runtime_options(dpop_options)?;
    execute_graphql_with_headers_with_retry_policy(
        endpoint,
        token,
        query,
        variables,
        operation_name,
        access_context,
        &[],
        &dpop,
        true,
    )
}

/// Executes exactly one GraphQL HTTP request with additional headers.
/// Mutations that may have a non-idempotent effect use this instead of the
/// normal nonce-retrying path.
#[allow(clippy::too_many_arguments)]
pub(crate) fn execute_graphql_once_with_headers<T: Serialize>(
    endpoint: &str,
    token: &str,
    query: &str,
    variables: &T,
    operation_name: Option<&str>,
    access_context: GraphqlAccessContext,
    headers: &[(&str, &str)],
    dpop_options: &DpopRuntimeOptions,
) -> Result<Value> {
    let dpop = GraphqlDpopContext::from_runtime_options(dpop_options)?;
    execute_graphql_with_headers_with_retry_policy(
        endpoint,
        token,
        query,
        variables,
        operation_name,
        access_context,
        headers,
        &dpop,
        false,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn execute_graphql_with_headers<T: Serialize>(
    endpoint: &str,
    token: &str,
    query: &str,
    variables: &T,
    operation_name: Option<&str>,
    access_context: GraphqlAccessContext,
    headers: &[(&str, &str)],
    dpop_options: &DpopRuntimeOptions,
) -> Result<Value> {
    let dpop = GraphqlDpopContext::from_runtime_options(dpop_options)?;
    execute_graphql_with_headers_with_context(
        endpoint,
        token,
        query,
        variables,
        operation_name,
        access_context,
        headers,
        &dpop,
    )
}

#[allow(clippy::too_many_arguments)]
fn execute_graphql_with_headers_with_context<T: Serialize>(
    endpoint: &str,
    token: &str,
    query: &str,
    variables: &T,
    operation_name: Option<&str>,
    access_context: GraphqlAccessContext,
    headers: &[(&str, &str)],
    dpop: &GraphqlDpopContext,
) -> Result<Value> {
    execute_graphql_with_headers_with_retry_policy(
        endpoint,
        token,
        query,
        variables,
        operation_name,
        access_context,
        headers,
        dpop,
        true,
    )
}

#[allow(clippy::too_many_arguments)]
fn execute_graphql_with_headers_with_retry_policy<T: Serialize, R: DeserializeOwned>(
    endpoint: &str,
    token: &str,
    query: &str,
    variables: &T,
    operation_name: Option<&str>,
    access_context: GraphqlAccessContext,
    headers: &[(&str, &str)],
    dpop: &GraphqlDpopContext,
    retry_dpop_nonce: bool,
) -> Result<R> {
    let (_, response) = send_graphql(
        endpoint,
        token,
        query,
        variables,
        operation_name,
        access_context,
        headers,
        dpop,
        retry_dpop_nonce,
    )?;
    decode_graphql_data(response, operation_name, query)
}

/// Opt-in for reads with independently nullable fields. The caller must
/// recognize every error and verify the corresponding nulls before recovery.
/// Otherwise, use the same error handling as any other GraphQL operation.
#[allow(clippy::too_many_arguments)]
pub(crate) fn execute_graphql_partial_read<T: Serialize>(
    endpoint: &str,
    token: &str,
    query: &str,
    variables: &T,
    operation_name: &str,
    access_context: GraphqlAccessContext,
    dpop_options: &DpopRuntimeOptions,
    recover: impl FnOnce(&RawValue, &Value) -> Option<Vec<String>>,
) -> Result<(Box<RawValue>, Vec<String>)> {
    let dpop = GraphqlDpopContext::from_runtime_options(dpop_options)?;
    let (status, response) = send_graphql(
        endpoint,
        token,
        query,
        variables,
        Some(operation_name),
        access_context,
        &[],
        &dpop,
        true,
    )?;
    if status == reqwest::StatusCode::OK
        && let (Some(data), Some(errors)) = (&response.data, &response.errors)
        && let Some(warnings) = recover(data, errors)
    {
        return Ok((response.data.expect("checked above"), warnings));
    }
    Ok((
        decode_graphql_data(response, Some(operation_name), query)?,
        Vec::new(),
    ))
}

#[allow(clippy::too_many_arguments)]
fn send_graphql<T: Serialize>(
    endpoint: &str,
    token: &str,
    query: &str,
    variables: &T,
    operation_name: Option<&str>,
    access_context: GraphqlAccessContext,
    headers: &[(&str, &str)],
    dpop: &GraphqlDpopContext,
    retry_dpop_nonce: bool,
) -> Result<(reqwest::StatusCode, GraphqlResponse)> {
    enforce_graphql_access_policy(query, operation_name, access_context)?;
    let validated_endpoint = validate_https_url(endpoint, "graphql_url")
        .with_context(|| format!("Invalid GraphQL endpoint URL: {endpoint}"))?
        .to_string();
    let client = build_blocking_client_https_only_with_timeout(GRAPHQL_HTTP_TIMEOUT)?;

    let body = GraphqlRequest {
        query,
        variables,
        operation_name,
    };

    let mut nonce = None::<String>;
    for attempt in 0..=usize::from(retry_dpop_nonce) {
        let mut request = client
            .post(&validated_endpoint)
            .header(CONTENT_TYPE, "application/json");
        let proof = dpop
            .key_material
            .proof_for_request("POST", &validated_endpoint, nonce.as_deref(), Some(token))
            .context("Failed generating DPoP proof for GraphQL request")?;
        request = request
            .header(AUTHORIZATION, format!("DPoP {token}"))
            .header("DPoP", proof);
        request = request.json(&body);
        for (name, value) in headers {
            request = request.header(*name, *value);
        }

        let response = request.send().context("Failed to call GraphQL endpoint")?;
        reject_redirect(response.status(), "GraphQL")?;

        if !response.status().is_success() {
            let status = response.status();
            let retry_nonce = dpop_nonce_from_headers(response.headers());
            if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
                bail!(
                    "{}",
                    graphql_rate_limited_message(operation_name, response.headers())
                );
            }
            let text = response.text().unwrap_or_default();
            if retry_dpop_nonce
                && attempt == 0
                && should_retry_with_dpop_nonce(status, retry_nonce.as_deref(), &text)
            {
                nonce = retry_nonce;
                continue;
            }

            let mut message = format!("GraphQL HTTP error {}", status.as_u16());
            if let Some(name) = operation_name {
                message.push_str(&format!(" during {name}"));
            }
            if let Some(code) = graphql_http_error_code(&text) {
                message.push_str(&format!(" ({code})"));
            }
            if let Some(hint) = dpop_troubleshooting_hint(status, &text) {
                message.push_str(". ");
                message.push_str(hint);
            }
            bail!("{message}");
        }

        let status = response.status();
        let mut parsed = response
            .json::<GraphqlResponse>()
            .context("Failed to parse GraphQL JSON response")?;

        parsed.nonce_retried = attempt != 0;
        return Ok((status, parsed));
    }

    unreachable!("GraphQL retry loop should always return");
}

fn decode_graphql_data<R: DeserializeOwned>(
    response: GraphqlResponse,
    operation_name: Option<&str>,
    query: &str,
) -> Result<R> {
    if let Some(errors) = response.errors {
        let message = graphql_application_error_message(operation_name, &errors);
        let query = query.trim_start();
        let is_read = query.starts_with("query") || query.starts_with('{');
        let codes = errors
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|error| error.get("extensions")?.get("code")?.as_str())
            .collect::<Vec<_>>();
        if is_read
            && message.starts_with("GraphQL returned errors")
            && codes.contains(&"INTERNAL_SERVER_ERROR")
            && !codes
                .iter()
                .any(|code| matches!(*code, "UNAUTHENTICATED" | "FORBIDDEN"))
        {
            return Err(GraphqlReadServerError(message).into());
        }
        return Err(GraphqlApplicationError {
            data: response.data,
            errors,
            nonce_retried: response.nonce_retried,
            message,
        }
        .into());
    }
    let data = response.data.context("GraphQL response missing data")?;
    serde_json::from_str(data.get()).context("Failed to parse GraphQL JSON response data")
}

pub(crate) fn enforce_graphql_access_policy(
    query: &str,
    operation_name: Option<&str>,
    access_context: GraphqlAccessContext,
) -> Result<()> {
    if access_context.session_mode != Some(SessionMode::LocalReadOnly) {
        return Ok(());
    }

    if !is_graphql_mutation(query) {
        return Ok(());
    }

    let operation_name = operation_name
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| anyhow::anyhow!(
            "{LOCAL_READ_ONLY_ERROR_PREFIX} local read-only mode blocks write operations without an explicit allowlisted operation name"
        ))?;

    if is_local_read_only_allowed_mutation(operation_name) {
        return Ok(());
    }

    bail!(
        "{LOCAL_READ_ONLY_ERROR_PREFIX} local read-only mode blocks write operation '{operation_name}'. Re-login without --local-read-only to perform write operations."
    );
}

fn is_graphql_mutation(query: &str) -> bool {
    query.trim_start().starts_with("mutation")
}

fn is_local_read_only_allowed_mutation(operation_name: &str) -> bool {
    matches!(
        operation_name,
        "Start2faOnLogin" | "Validate2faOnLogin" | "revokeAuthAccessToken"
    )
}

fn graphql_rate_limited_message(operation_name: Option<&str>, headers: &HeaderMap) -> String {
    let mut message = String::from("RATE_LIMITED: backend rate limit exceeded");
    if let Some(name) = operation_name {
        message.push_str(&format!(" during {name}"));
    }

    if let Some(seconds) = retry_after_delta_seconds(headers) {
        message.push_str(&format!("; retry after {seconds}s"));
    } else {
        message.push_str("; retry later");
    }

    message
}

fn retry_after_delta_seconds(headers: &HeaderMap) -> Option<u64> {
    headers
        .get(RETRY_AFTER)
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .and_then(|value| value.parse::<u64>().ok())
}

fn graphql_http_error_code(body: &str) -> Option<String> {
    serde_json::from_str::<Value>(body).ok().and_then(|value| {
        value
            .get("error")
            .and_then(Value::as_str)
            .map(str::to_owned)
    })
}

fn graphql_application_error_message(operation_name: Option<&str>, errors: &Value) -> String {
    if let Some(message) = broker_graphql_application_error_message(operation_name, errors) {
        return message;
    }

    let mut message = String::from("GraphQL returned errors");
    if let Some(name) = operation_name {
        message.push_str(&format!(" for {name}"));
    }
    if let Some(code) = graphql_error_code(errors) {
        message.push_str(&format!(" (code: {code})"));
    }
    message
}

fn broker_graphql_application_error_message(
    operation_name: Option<&str>,
    errors: &Value,
) -> Option<String> {
    let validation_error_code = graphql_validation_error_code(errors);
    match operation_name {
        Some(
            "BrokerSavingsPlanConfig"
            | "BrokerSavingsPlanByIsin"
            | "BrokerSavingsPlanExAnteCost"
            | "BrokerCreateOrUpdateSavingsPlan"
            | "BrokerRemoveSavingsPlan",
        ) if graphql_error_code(errors).as_deref() == Some("BAD_USER_INPUT")
            && graphql_error_message_text(errors).as_deref() == Some("Invalid ISIN provided") =>
        {
            Some("SAVINGS_PLAN_INPUT_INVALID: field 'isin' must be a valid ISIN".to_string())
        }
        Some("BrokerQuote")
            if graphql_error_code(errors).as_deref() == Some("BAD_USER_INPUT")
                && graphql_error_message_text(errors).as_deref()
                    == Some("Invalid ISIN provided") =>
        {
            Some("Broker input invalid: field 'isin' must be a valid ISIN".to_string())
        }
        Some("BrokerTransactionDetails")
            if validation_error_code.as_deref() == Some("TransactionNotFound") =>
        {
            Some("Broker transaction not found: field 'transaction_id' was not found".to_string())
        }
        Some(
            "BrokerCreatePortfolioGroup"
            | "BrokerUpdatePortfolioGroup"
            | "BrokerDeletePortfolioGroup"
            | "BrokerReorderPortfolioGroups"
            | "BrokerAssignPortfolioGroupItems"
            | "BrokerUnassignPortfolioGroupItems",
        ) => portfolio_groups_graphql_application_error_message(
            validation_error_code.as_deref(),
            errors,
            graphql_error_message_text(errors).as_deref(),
        ),
        _ => None,
    }
}

fn portfolio_groups_graphql_application_error_message(
    validation_error_code: Option<&str>,
    errors: &Value,
    backend_message: Option<&str>,
) -> Option<String> {
    let backend_message = backend_message.unwrap_or("Backend rejected the portfolio group request");
    match validation_error_code {
        Some("PortfolioGroupNotFound") => Some(format!(
            "{} field 'group_id' was not found",
            crate::broker_shared::BROKER_PORTFOLIO_GROUP_NOT_FOUND_ERROR_PREFIX
        )),
        Some("PortfolioGroupDisallowedCharacters") => {
            let field = graphql_validation_error_detail(errors, "field")
                .unwrap_or_else(|| "<unspecified>".to_string());
            let disallowed_characters =
                graphql_validation_error_detail(errors, "disallowedCharacters")
                    .unwrap_or_else(|| "<unspecified>".to_string());
            Some(format!(
                "{} field '{field}', disallowed_characters '{disallowed_characters}': {backend_message}",
                crate::broker_shared::BROKER_PORTFOLIO_GROUP_INVALID_CHARACTERS_ERROR_PREFIX
            ))
        }
        Some("PortfolioGroupValidation") => {
            Some(format!("Broker input invalid: {backend_message}"))
        }
        Some("PortfolioGroupsQuotaExceeded") => Some(format!(
            "{} {backend_message}",
            crate::broker_shared::BROKER_PORTFOLIO_GROUPS_QUOTA_EXCEEDED_ERROR_PREFIX
        )),
        Some("PortfolioGroupsLimitReached") => Some(format!(
            "{} {backend_message}",
            crate::broker_shared::BROKER_PORTFOLIO_GROUPS_LIMIT_REACHED_ERROR_PREFIX
        )),
        Some("GroupAlreadyExists") => Some(format!(
            "{} {backend_message}",
            crate::broker_shared::BROKER_PORTFOLIO_GROUP_ALREADY_EXISTS_ERROR_PREFIX
        )),
        Some("PortfolioGroupCannotBeRemoved") => Some(format!(
            "{} {backend_message}",
            crate::broker_shared::BROKER_PORTFOLIO_GROUP_CANNOT_BE_REMOVED_ERROR_PREFIX
        )),
        Some("BAD_REQUEST") => Some(format!("Broker input invalid: {backend_message}")),
        _ => None,
    }
}

fn graphql_validation_error_detail(errors: &Value, key: &str) -> Option<String> {
    let first = errors.as_array().and_then(|items| items.first())?;
    let validation_errors = first.get("validationErrors").or_else(|| {
        first
            .get("extensions")
            .and_then(|extensions| extensions.get("validationErrors"))
    })?;
    extract_validation_error_detail(validation_errors, key)
}

fn extract_validation_error_detail(value: &Value, key: &str) -> Option<String> {
    match value {
        Value::Object(map) => map
            .get(key)
            .and_then(Value::as_str)
            .map(str::to_string)
            .or_else(|| {
                map.values()
                    .find_map(|value| extract_validation_error_detail(value, key))
            }),
        Value::Array(items) => items.iter().find_map(|item| {
            item.get("field")
                .filter(|field| field.as_str() == Some(key))
                .and_then(|item| item.get("code"))
                .and_then(Value::as_str)
                .map(str::to_string)
                .or_else(|| extract_validation_error_detail(item, key))
        }),
        _ => None,
    }
}

fn graphql_error_code(errors: &Value) -> Option<String> {
    errors
        .as_array()
        .and_then(|items| items.first())
        .and_then(|first| first.get("extensions"))
        .and_then(|ext| ext.get("code"))
        .and_then(Value::as_str)
        .map(str::to_owned)
}

fn graphql_error_message_text(errors: &Value) -> Option<String> {
    errors
        .as_array()
        .and_then(|items| items.first())
        .and_then(|first| first.get("message"))
        .and_then(Value::as_str)
        .map(str::to_owned)
}

fn graphql_validation_error_code(errors: &Value) -> Option<String> {
    let first = errors.as_array().and_then(|items| items.first())?;
    extract_validation_error_code(first.get("validationErrors")).or_else(|| {
        first
            .get("extensions")
            .and_then(|extensions| extensions.get("validationErrors"))
            .and_then(|value| extract_validation_error_code(Some(value)))
    })
}

fn extract_validation_error_code(value: Option<&Value>) -> Option<String> {
    match value? {
        Value::Object(map) => map
            .get("errorCode")
            .and_then(Value::as_str)
            .map(str::to_owned),
        Value::Array(items) => items.iter().find_map(|item| {
            item.get("errorCode")
                .and_then(Value::as_str)
                .map(str::to_owned)
        }),
        _ => None,
    }
}

fn dpop_nonce_from_headers(headers: &HeaderMap) -> Option<String> {
    headers
        .get("DPoP-Nonce")
        .or_else(|| headers.get("dpop-nonce"))
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToString::to_string)
}

fn should_retry_with_dpop_nonce(
    status: reqwest::StatusCode,
    nonce: Option<&str>,
    body: &str,
) -> bool {
    let Some(nonce_value) = nonce else {
        return false;
    };
    if nonce_value.is_empty() {
        return false;
    }

    let lower_body = body.to_lowercase();
    status == reqwest::StatusCode::UNAUTHORIZED
        || lower_body.contains("use_dpop_nonce")
        || lower_body.contains("invalid_dpop_proof")
}

fn dpop_troubleshooting_hint(status: reqwest::StatusCode, body: &str) -> Option<&'static str> {
    if status != reqwest::StatusCode::UNAUTHORIZED {
        return None;
    }

    let lower_body = body.to_lowercase();
    if lower_body.contains("use_dpop_nonce")
        || lower_body.contains("invalid_dpop_proof")
        || lower_body.contains("\"dpop")
    {
        return Some("DPoP validation failed; verify your system clock is in sync and retry");
    }

    None
}

pub fn run_whoami_query(
    endpoint: &str,
    token: &str,
    person_id: &str,
    dpop_options: &DpopRuntimeOptions,
) -> Result<Value> {
    execute_graphql(
        endpoint,
        token,
        WHOAMI_QUERY,
        &json!({ "id": person_id }),
        Some("WhoAmI"),
        GraphqlAccessContext::default(),
        dpop_options,
    )
}

pub fn fetch_login_2fa_state(
    endpoint: &str,
    token: &str,
    user_id: &str,
    dpop_options: &DpopRuntimeOptions,
) -> Result<Login2faState> {
    let query = r#"
query Is2faOnLoginEnabled($input: Is2faOnLoginEnabledInput!) {
  is2faOnLoginEnabled(input: $input) {
    enabled
    hasApprovedSession
  }
}
"#;

    let data = execute_graphql(
        endpoint,
        token,
        query,
        &json!({ "input": { "userId": user_id } }),
        Some("Is2faOnLoginEnabled"),
        GraphqlAccessContext::default(),
        dpop_options,
    )?;

    let response = data.get("is2faOnLoginEnabled");
    let enabled = response
        .and_then(|v| v.get("enabled"))
        .and_then(Value::as_bool);
    let has_approved_session = response
        .and_then(|v| v.get("hasApprovedSession"))
        .and_then(Value::as_bool);

    Ok(Login2faState {
        enabled,
        has_approved_session,
    })
}

pub fn start_2fa_on_login(
    endpoint: &str,
    token: &str,
    user_id: &str,
    dpop_options: &DpopRuntimeOptions,
) -> Result<Option<String>> {
    let mutation = r#"
mutation Start2faOnLogin($input: Start2faOnLoginInput!) {
  start2faOnLogin(input: $input) {
    mfaSessionId
  }
}
"#;

    let device_type = match std::env::consts::OS {
        "macos" => "macOS",
        "linux" => "Linux",
        "windows" => "Windows",
        os => os,
    };

    let data = execute_graphql(
        endpoint,
        token,
        mutation,
        &json!({ "input": { "userId": user_id, "deviceName": "CLI", "deviceType": device_type } }),
        Some("Start2faOnLogin"),
        GraphqlAccessContext::default(),
        dpop_options,
    )?;

    let session_id = data
        .get("start2faOnLogin")
        .and_then(|v| v.get("mfaSessionId"))
        .and_then(Value::as_str)
        .map(ToString::to_string);

    Ok(session_id)
}

pub fn validate_2fa_on_login(
    endpoint: &str,
    token: &str,
    user_id: &str,
    mfa_session_id: &str,
    dpop_options: &DpopRuntimeOptions,
) -> Result<Option<String>> {
    let mutation = r#"
mutation Validate2faOnLogin($input: Validate2faOnLoginInput!) {
  validate2faOnLogin(input: $input) {
    status
  }
}
"#;

    let data = execute_graphql(
        endpoint,
        token,
        mutation,
        &json!({ "input": { "userId": user_id, "mfaSessionId": mfa_session_id } }),
        Some("Validate2faOnLogin"),
        GraphqlAccessContext::default(),
        dpop_options,
    )?;

    let status = data
        .get("validate2faOnLogin")
        .and_then(|v| v.get("status"))
        .and_then(Value::as_str)
        .map(ToString::to_string);

    Ok(status)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::DpopKeyBackend;
    use crate::platform::dpop::DpopKeyMaterial;
    use crate::transport_security::tests::redirect_response;
    use mockito::Matcher;
    use mockito::Matcher::PartialJson;
    use mockito::Server;

    struct EnvGuard {
        key: &'static str,
        original: Option<String>,
    }

    impl EnvGuard {
        fn set(key: &'static str, value: String) -> Self {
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

    fn test_dpop_options() -> DpopRuntimeOptions {
        DpopRuntimeOptions {
            key_backend: DpopKeyBackend::File,
            pkcs11: None,
        }
    }

    fn ensure_runtime_dpop_key() {
        DpopKeyMaterial::load_or_create_for_options(&test_dpop_options())
            .expect("create runtime dpop key");
    }

    #[test]
    fn graphql_rejects_redirects_without_forwarding_or_nonce_retry() {
        for retry_nonce in [true, false] {
            for (status, method) in [(302, "GET"), (307, "POST"), (308, "POST"), (304, "GET")] {
                let mut origin = Server::new();
                let mut target = Server::new();
                let unexpected = target.mock(method, Matcher::Any).expect(0).create();
                let redirect = redirect_response(
                    origin
                        .mock("POST", "/graphql")
                        .match_header("authorization", "DPoP synthetic-access-token")
                        .match_header("dpop", Matcher::Regex(".+".to_string())),
                    &target,
                    status,
                )
                .create();
                let dpop = GraphqlDpopContext::with_key_material_for_tests(
                    DpopKeyMaterial::from_private_scalar_bytes([3; 32]).expect("key"),
                );
                let result: Result<Value> = execute_graphql_with_headers_with_retry_policy(
                    &format!("{}/graphql", origin.url()),
                    "synthetic-access-token",
                    "query Example { viewer { id } }",
                    &json!({"secret": "synthetic-body-secret"}),
                    Some("Example"),
                    GraphqlAccessContext::default(),
                    &[],
                    &dpop,
                    retry_nonce,
                );
                let message = result.expect_err("redirect must fail GraphQL").to_string();
                assert!(message.contains("GraphQL"), "{message}");
                assert!(message.contains("redirect"), "{message}");
                assert!(message.contains(&status.to_string()), "{message}");
                assert!(message.contains("HTTPS"), "{message}");
                assert!(!message.contains("synthetic-"), "{message}");
                redirect.assert();
                unexpected.assert();
            }
        }
    }

    #[test]
    fn partial_data_is_retained_as_a_sanitized_error_until_a_feature_accepts_it() {
        for (query, operation, code) in [
            ("mutation Write { write }", "Write", "INTERNAL_SERVER_ERROR"),
            ("mutation Write { write }", "Write", "UNAUTHENTICATED"),
            ("query Read { read }", "Read", "FORBIDDEN"),
            ("query Read { read }", "Read", "UNEXPECTED"),
        ] {
            let errors =
                json!([{"message": "sensitive backend detail", "extensions": {"code": code}}]);
            let response: GraphqlResponse = serde_json::from_value(json!({
                "data": {"write": {"id": "sensitive-order-id"}},
                "errors": errors,
            }))
            .unwrap();
            let error = decode_graphql_data::<Value>(response, Some(operation), query).unwrap_err();
            let data = error.downcast_ref::<GraphqlApplicationError>().unwrap();
            assert!(
                data.data
                    .as_ref()
                    .unwrap()
                    .get()
                    .contains("sensitive-order-id")
            );
            assert!(error.to_string().contains(code));
            for rendered in [
                format!("{error:#}"),
                format!("{error:?}"),
                format!("{data:?}"),
            ] {
                assert!(!rendered.contains("sensitive"), "{rendered}");
            }
            let original = decode_graphql_data::<Value>(
                GraphqlResponse {
                    data: None,
                    errors: Some(errors),
                    nonce_retried: false,
                },
                Some(operation),
                query,
            )
            .unwrap_err();
            assert_eq!(format!("{error:#}"), format!("{original:#}"));
            assert_eq!(
                crate::machine::human_error_message(&error),
                crate::machine::human_error_message(&original)
            );
            assert_eq!(
                crate::machine::user_error_message(&error),
                crate::machine::user_error_message(&original)
            );
            assert_eq!(
                crate::machine::classify_error(&error),
                crate::machine::classify_error(&original)
            );
        }
    }

    #[test]
    fn execute_graphql_typed_preserves_raw_numeric_tokens() {
        let _lock = crate::lock_test_env();
        let tmp = tempfile::tempdir().expect("tempdir");
        let _cfg_guard = EnvGuard::set("SC_CONFIG_DIR", tmp.path().to_string_lossy().to_string());
        ensure_runtime_dpop_key();
        let mut server = Server::new();
        let raw_data = r#"{"price":123.123456789012345678901,"small":1.2e-19}"#;
        let mock = server
            .mock("POST", "/graphql")
            .match_header("authorization", "DPoP token-1")
            .match_header("dpop", Matcher::Regex(".+".to_string()))
            .with_status(200)
            .with_body(format!(r#"{{"data":{raw_data}}}"#))
            .create();

        let result: Box<RawValue> = execute_graphql_typed(
            &format!("{}/graphql", server.url()),
            "token-1",
            "query Prices { price small }",
            &json!({}),
            Some("Prices"),
            GraphqlAccessContext::default(),
            &test_dpop_options(),
        )
        .expect("typed graphql call should succeed");

        assert_eq!(result.get(), raw_data);
        mock.assert();
    }

    fn application_failure(query: &str, operation: &str, codes: &[&str]) -> anyhow::Error {
        let response: GraphqlResponse = serde_json::from_value(json!({
            "data": {"partial": true},
            "errors": codes.iter().map(|code| json!({"extensions": {"code": code}})).collect::<Vec<_>>()
        })).unwrap();
        decode_graphql_data::<Value>(response, Some(operation), query).unwrap_err()
    }

    #[test]
    fn read_server_errors_keep_more_specific_classifications() {
        let read_error = || application_failure("query Q { ok }", "Q", &["INTERNAL_SERVER_ERROR"]);
        for (context, code, exit) in [
            (
                "REFRESH_RETRYABLE: session preserved",
                "refresh_retryable",
                30,
            ),
            (
                "REFRESH_RELOGIN_REQUIRED: login required",
                "refresh_relogin_required",
                20,
            ),
            ("RATE_LIMITED: retry later", "rate_limited", 30),
            ("GraphQL HTTP error 403", "backend_http_error", 30),
            (
                "Broker input invalid: invalid isin",
                "broker_input_invalid",
                10,
            ),
            (
                "ORDER_SUBMISSION_FAILED: inspect transactions",
                "order_submission_failed",
                30,
            ),
            (
                "SAVINGS_PLAN_SUBMISSION_UNKNOWN: inspect plans",
                "savings_plan_submission_unknown",
                30,
            ),
            (
                "SAVINGS_PLAN_SUBMISSION_FAILED: rejected",
                "savings_plan_submission_failed",
                30,
            ),
        ] {
            let classified = crate::machine::classify_error(&read_error().context(context));
            assert_eq!(
                (classified.code, classified.exit_code),
                (code, exit),
                "{context}"
            );
        }
    }

    #[test]
    fn read_server_error_keeps_human_recovery_through_legacy_adapter() {
        let error = application_failure("query Q { ok }", "Q", &["INTERNAL_SERVER_ERROR"]);
        let error = crate::machine::preserve_legacy_human_error(error);
        assert_eq!(crate::machine::print_human_error(&error), 30);
        assert_eq!(
            crate::machine::human_error_message(&error),
            "GraphQL returned errors for Q (code: INTERNAL_SERVER_ERROR)"
        );
        assert_eq!(
            crate::machine::classify_error(&error).hints,
            ["The backend could not complete the read. Retry later."]
        );
    }

    #[test]
    fn only_structured_read_server_errors_get_backend_classification() {
        for (query, codes, expected, exit) in [
            (
                "query Q { ok }",
                vec!["INTERNAL_SERVER_ERROR"],
                "backend_graphql_error",
                30,
            ),
            (
                "{ ok }",
                vec!["INTERNAL_SERVER_ERROR"],
                "backend_graphql_error",
                30,
            ),
            (
                "query Q { ok }",
                vec!["UNKNOWN", "INTERNAL_SERVER_ERROR"],
                "backend_graphql_error",
                30,
            ),
            (
                "query Q { ok }",
                vec!["BAD_USER_INPUT"],
                "internal_error",
                1,
            ),
            ("query Q { ok }", vec!["FORBIDDEN"], "internal_error", 1),
            (
                "query Q { ok }",
                vec!["INTERNAL_SERVER_ERROR", "FORBIDDEN"],
                "internal_error",
                1,
            ),
            (
                "query Q { ok }",
                vec!["UNAUTHENTICATED", "INTERNAL_SERVER_ERROR"],
                "internal_error",
                1,
            ),
            (
                "mutation M { write }",
                vec!["INTERNAL_SERVER_ERROR"],
                "internal_error",
                1,
            ),
        ] {
            let error = application_failure(query, "Q", &codes);
            let classified = crate::machine::classify_error(&error);
            assert_eq!(
                (classified.code, classified.exit_code),
                (expected, exit),
                "{query}: {codes:?}"
            );
        }
        let error = anyhow::anyhow!("GraphQL returned errors for Q (code: INTERNAL_SERVER_ERROR)");
        assert_eq!(
            crate::machine::classify_error(&error).code,
            "internal_error",
            "unstructured text must not claim a structured read failure"
        );
    }

    #[test]
    fn decode_graphql_data_preserves_exact_value_numbers_and_checksums() {
        let response =
            serde_json::from_str(r#"{"data":{"day_of_month":1,"amount":1.2e-1,"quantity":1.0}}"#)
                .expect("graphql envelope");
        let result: Value =
            decode_graphql_data(response, None, "query Q { ok }").expect("graphql data");
        let expected: Value =
            serde_json::from_str(r#"{"day_of_month":1,"amount":1.2e-1,"quantity":1.0}"#)
                .expect("exact graphql data");

        assert_eq!(result["day_of_month"].to_string(), "1");
        assert_eq!(result["amount"].to_string(), "1.2e-1");
        assert_eq!(result, expected);
        assert_eq!(
            crate::payload_fingerprint::checksum_for_payload(&result),
            crate::payload_fingerprint::checksum_for_payload(&expected)
        );
    }

    #[test]
    fn decode_graphql_data_reports_errors_before_deserializing_partial_data() {
        let response = serde_json::from_str(
            r#"{"data":{"unexpected":"shape"},"errors":[{"extensions":{"code":"UNAUTHENTICATED"}}]}"#,
        )
        .expect("graphql envelope");
        let err = decode_graphql_data::<u64>(response, Some("Prices"), "query Prices { ok }")
            .expect_err("graphql errors take precedence over invalid typed data");

        assert_eq!(
            err.to_string(),
            "GraphQL returned errors for Prices (code: UNAUTHENTICATED)"
        );
    }

    #[test]
    fn decode_graphql_data_rejects_null_or_missing_data() {
        for body in [r#"{"data":null}"#, "{}"] {
            let response = serde_json::from_str(body).expect("graphql envelope");
            let err = decode_graphql_data::<Value>(response, None, "query Q { ok }")
                .expect_err("graphql data must be present");

            assert_eq!(err.to_string(), "GraphQL response missing data");
        }
    }

    #[test]
    fn local_read_only_allows_queries() {
        let result = enforce_graphql_access_policy(
            "query BrokerOverview { ok }",
            Some("BrokerOverview"),
            GraphqlAccessContext::with_session_mode(Some(
                crate::session::SessionMode::LocalReadOnly,
            )),
        );

        assert!(result.is_ok());
    }

    #[test]
    fn local_read_only_allows_explicit_allowlisted_mutations() {
        for operation_name in [
            "Start2faOnLogin",
            "Validate2faOnLogin",
            "revokeAuthAccessToken",
        ] {
            let result = enforce_graphql_access_policy(
                "mutation AllowedMutation { ok }",
                Some(operation_name),
                GraphqlAccessContext::with_session_mode(Some(
                    crate::session::SessionMode::LocalReadOnly,
                )),
            );

            assert!(result.is_ok(), "{operation_name} should be allowlisted");
        }
    }

    #[test]
    fn local_read_only_blocks_non_allowlisted_mutations() {
        let err = enforce_graphql_access_policy(
            "mutation BrokerAddToWatchlist { ok }",
            Some("BrokerAddToWatchlist"),
            GraphqlAccessContext::with_session_mode(Some(
                crate::session::SessionMode::LocalReadOnly,
            )),
        )
        .expect_err("mutation should be blocked");

        assert!(err.to_string().contains(LOCAL_READ_ONLY_ERROR_PREFIX));
        assert!(err.to_string().contains("BrokerAddToWatchlist"));
    }

    #[test]
    fn local_read_only_blocks_mutations_without_operation_name() {
        let err = enforce_graphql_access_policy(
            "mutation { ok }",
            None,
            GraphqlAccessContext::with_session_mode(Some(
                crate::session::SessionMode::LocalReadOnly,
            )),
        )
        .expect_err("unnamed mutation should be blocked");

        assert!(err.to_string().contains(LOCAL_READ_ONLY_ERROR_PREFIX));
        assert!(
            err.to_string()
                .contains("explicit allowlisted operation name")
        );
    }

    #[test]
    fn local_read_only_guard_runs_before_endpoint_validation_or_http() {
        let dpop = GraphqlDpopContext::with_key_material_for_tests(
            DpopKeyMaterial::from_private_scalar_bytes([3_u8; 32]).expect("fixed dpop key"),
        );
        let err = execute_graphql_with_headers_with_context(
            "not-a-valid-url",
            "token-1",
            "mutation BrokerAddToWatchlist { ok }",
            &json!({}),
            Some("BrokerAddToWatchlist"),
            GraphqlAccessContext::with_session_mode(Some(
                crate::session::SessionMode::LocalReadOnly,
            )),
            &[],
            &dpop,
        )
        .expect_err("local read-only should block before endpoint validation");

        assert!(err.to_string().contains(LOCAL_READ_ONLY_ERROR_PREFIX));
        assert!(!err.to_string().contains("Invalid GraphQL endpoint URL"));
    }

    #[test]
    fn execute_graphql_with_headers_includes_custom_header() {
        let mut server = Server::new();
        let mock = server
            .mock("POST", "/graphql")
            .match_header("authorization", "DPoP token-1")
            .match_header("dpop", Matcher::Regex(".+".to_string()))
            .match_header("x-sc-idempotency-id", "idem-123")
            .with_status(200)
            .with_body(r#"{"data":{"ok":true}}"#)
            .create();

        let dpop = GraphqlDpopContext::with_key_material_for_tests(
            DpopKeyMaterial::from_private_scalar_bytes([4_u8; 32]).expect("fixed dpop key"),
        );
        let result = execute_graphql_with_headers_with_context(
            &format!("{}/graphql", server.url()),
            "token-1",
            "query Q { ok }",
            &json!({}),
            Some("Q"),
            GraphqlAccessContext::default(),
            &[("x-sc-idempotency-id", "idem-123")],
            &dpop,
        )
        .expect("graphql call should succeed");

        assert_eq!(result["ok"], true);
        mock.assert();
    }

    #[test]
    fn execute_graphql_with_headers_uses_dpop_when_enabled() {
        let mut server = Server::new();
        let mock = server
            .mock("POST", "/graphql")
            .match_header("authorization", "DPoP token-1")
            .match_header("dpop", Matcher::Regex(".+".to_string()))
            .with_status(200)
            .with_body(r#"{"data":{"ok":true}}"#)
            .create();

        let dpop = GraphqlDpopContext::with_key_material_for_tests(
            DpopKeyMaterial::from_private_scalar_bytes([5_u8; 32]).expect("fixed dpop key"),
        );
        let result = execute_graphql_with_headers_with_context(
            &format!("{}/graphql", server.url()),
            "token-1",
            "query Q { ok }",
            &json!({}),
            Some("Q"),
            GraphqlAccessContext::default(),
            &[],
            &dpop,
        )
        .expect("graphql call should succeed");

        assert_eq!(result["ok"], true);
        mock.assert();
    }

    #[test]
    fn execute_graphql_with_headers_retries_once_on_dpop_nonce_challenge() {
        let mut server = Server::new();
        let first = server
            .mock("POST", "/graphql")
            .match_header("authorization", "DPoP token-1")
            .match_header("dpop", Matcher::Regex(".+".to_string()))
            .with_status(401)
            .with_header("DPoP-Nonce", "nonce-1")
            .with_body(r#"{"error":"use_dpop_nonce"}"#)
            .expect(1)
            .create();
        let second = server
            .mock("POST", "/graphql")
            .match_header("authorization", "DPoP token-1")
            .match_header("dpop", Matcher::Regex(".+".to_string()))
            .with_status(200)
            .with_body(r#"{"data":{"ok":true}}"#)
            .expect(1)
            .create();

        let dpop = GraphqlDpopContext::with_key_material_for_tests(
            DpopKeyMaterial::from_private_scalar_bytes([6_u8; 32]).expect("fixed dpop key"),
        );
        let result = execute_graphql_with_headers_with_context(
            &format!("{}/graphql", server.url()),
            "token-1",
            "query Q { ok }",
            &json!({}),
            Some("Q"),
            GraphqlAccessContext::default(),
            &[("x-sc-idempotency-id", "idem-123")],
            &dpop,
        )
        .expect("graphql call should succeed after nonce retry");

        assert_eq!(result["ok"], true);
        first.assert();
        second.assert();
    }

    #[test]
    fn non_replaying_graphql_path_does_not_retry_dpop_nonce_challenge() {
        let _lock = crate::lock_test_env();
        let tmp = tempfile::tempdir().expect("tempdir");
        let _cfg_guard = EnvGuard::set("SC_CONFIG_DIR", tmp.path().to_string_lossy().to_string());
        ensure_runtime_dpop_key();
        let mut server = Server::new();
        let first = server
            .mock("POST", "/graphql")
            .match_header("x-sc-order-origin", "CLI")
            .with_status(401)
            .with_header("DPoP-Nonce", "nonce-1")
            .with_body(r#"{"error":"use_dpop_nonce"}"#)
            .expect(1)
            .create();
        let err = execute_graphql_once_with_headers(
            &format!("{}/graphql", server.url()),
            "token-1",
            "mutation OneShot { ok }",
            &json!({}),
            Some("OneShot"),
            GraphqlAccessContext::default(),
            &[("X-SC-Order-Origin", "CLI")],
            &test_dpop_options(),
        )
        .expect_err("one-shot mutation must not replay nonce challenges");

        assert!(err.to_string().contains("GraphQL HTTP error 401"));
        first.assert();
    }

    #[test]
    fn execute_graphql_with_headers_adds_dpop_clock_hint_when_proof_is_rejected() {
        let mut server = Server::new();
        let first = server
            .mock("POST", "/graphql")
            .match_header("authorization", "DPoP token-1")
            .match_header("dpop", Matcher::Regex(".+".to_string()))
            .with_status(401)
            .with_body(r#"{"error":"invalid_dpop_proof"}"#)
            .expect(1)
            .create();

        let dpop = GraphqlDpopContext::with_key_material_for_tests(
            DpopKeyMaterial::from_private_scalar_bytes([7_u8; 32]).expect("fixed dpop key"),
        );
        let err = execute_graphql_with_headers_with_context(
            &format!("{}/graphql", server.url()),
            "token-1",
            "query Q { ok }",
            &json!({}),
            Some("Q"),
            GraphqlAccessContext::default(),
            &[],
            &dpop,
        )
        .expect_err("graphql call should fail with dpop troubleshooting hint");

        let msg = err.to_string();
        assert!(msg.contains("GraphQL HTTP error 401"));
        assert!(msg.contains("system clock is in sync"));
        first.assert();
    }

    #[test]
    fn execute_graphql_requires_existing_dpop_key_for_authenticated_session() {
        let _lock = crate::lock_test_env();
        let tmp = tempfile::tempdir().expect("tempdir");
        let _cfg_guard = EnvGuard::set("SC_CONFIG_DIR", tmp.path().to_string_lossy().to_string());

        let err = execute_graphql_with_headers(
            "https://example.com/graphql",
            "token-1",
            "query Q { ok }",
            &json!({}),
            Some("Q"),
            GraphqlAccessContext::default(),
            &[],
            &test_dpop_options(),
        )
        .expect_err("missing dpop key should fail before graphql request");

        assert_eq!(err.to_string(), session_key_relogin_message());
    }

    #[test]
    fn execute_graphql_http_error_does_not_echo_response_body() {
        let _lock = crate::lock_test_env();
        let tmp = tempfile::tempdir().expect("tempdir");
        let _cfg_guard = EnvGuard::set("SC_CONFIG_DIR", tmp.path().to_string_lossy().to_string());
        ensure_runtime_dpop_key();
        let mut server = Server::new();
        let marker = "LEAK_SECRET_HTTP_1";
        let _mock = server
            .mock("POST", "/graphql")
            .with_status(500)
            .with_body(format!(
                r#"{{"error":"internal_error","access_token":"{marker}"}}"#
            ))
            .create();

        let err = execute_graphql_with_headers(
            &format!("{}/graphql", server.url()),
            "token-1",
            "query Q { ok }",
            &json!({}),
            Some("Q"),
            GraphqlAccessContext::default(),
            &[],
            &test_dpop_options(),
        )
        .expect_err("graphql call should fail");

        let msg = err.to_string();
        assert!(msg.contains("GraphQL HTTP error 500"));
        assert!(msg.contains("internal_error"));
        assert!(!msg.contains(marker));
    }

    #[test]
    fn execute_graphql_rate_limit_error_includes_retry_after_seconds() {
        let _lock = crate::lock_test_env();
        let tmp = tempfile::tempdir().expect("tempdir");
        let _cfg_guard = EnvGuard::set("SC_CONFIG_DIR", tmp.path().to_string_lossy().to_string());
        ensure_runtime_dpop_key();
        let mut server = Server::new();
        let marker = "LEAK_SECRET_RATE_LIMIT_1";
        let _mock = server
            .mock("POST", "/graphql")
            .with_status(429)
            .with_header("Retry-After", "30")
            .with_body(format!(r#"rate limited {marker}"#))
            .create();

        let err = execute_graphql_with_headers(
            &format!("{}/graphql", server.url()),
            "token-1",
            "query Q { ok }",
            &json!({}),
            Some("BrokerOverview"),
            GraphqlAccessContext::default(),
            &[],
            &test_dpop_options(),
        )
        .expect_err("graphql call should fail");

        let msg = err.to_string();
        assert_eq!(
            msg,
            "RATE_LIMITED: backend rate limit exceeded during BrokerOverview; retry after 30s"
        );
        assert!(!msg.contains(marker));
        assert!(!msg.contains("GraphQL HTTP error 429"));
    }

    #[test]
    fn execute_graphql_rate_limit_error_falls_back_to_retry_later_without_valid_retry_after() {
        let _lock = crate::lock_test_env();
        let tmp = tempfile::tempdir().expect("tempdir");
        let _cfg_guard = EnvGuard::set("SC_CONFIG_DIR", tmp.path().to_string_lossy().to_string());
        ensure_runtime_dpop_key();
        let mut server = Server::new();
        let marker = "LEAK_SECRET_RATE_LIMIT_2";
        let _mock = server
            .mock("POST", "/graphql")
            .with_status(429)
            .with_header("Retry-After", "Wed, 21 Oct 2015 07:28:00 GMT")
            .with_body(format!(
                r#"{{"error":"waf_rate_limit","token":"{marker}"}}"#
            ))
            .create();

        let err = execute_graphql_with_headers(
            &format!("{}/graphql", server.url()),
            "token-1",
            "query Q { ok }",
            &json!({}),
            None,
            GraphqlAccessContext::default(),
            &[],
            &test_dpop_options(),
        )
        .expect_err("graphql call should fail");

        let msg = err.to_string();
        assert_eq!(
            msg,
            "RATE_LIMITED: backend rate limit exceeded; retry later"
        );
        assert!(!msg.contains(marker));
    }

    #[test]
    fn execute_graphql_application_error_does_not_echo_response_body() {
        let _lock = crate::lock_test_env();
        let tmp = tempfile::tempdir().expect("tempdir");
        let _cfg_guard = EnvGuard::set("SC_CONFIG_DIR", tmp.path().to_string_lossy().to_string());
        ensure_runtime_dpop_key();
        let mut server = Server::new();
        let marker = "LEAK_SECRET_GQL_2";
        let _mock = server
            .mock("POST", "/graphql")
            .with_status(200)
            .with_body(format!(
                r#"{{"errors":[{{"message":"token: {marker}","extensions":{{"code":"UNAUTHENTICATED"}}}}]}}"#
            ))
            .create();

        let err = execute_graphql_with_headers(
            &format!("{}/graphql", server.url()),
            "token-1",
            "query Q { ok }",
            &json!({}),
            Some("WhoAmI"),
            GraphqlAccessContext::default(),
            &[],
            &test_dpop_options(),
        )
        .expect_err("graphql call should fail");

        let msg = err.to_string();
        assert!(msg.contains("GraphQL returned errors"));
        assert!(msg.contains("code: UNAUTHENTICATED"));
        assert!(!msg.contains(marker));
    }

    #[test]
    fn graphql_application_error_message_maps_broker_quote_bad_user_input() {
        let message = graphql_application_error_message(
            Some("BrokerQuote"),
            &json!([{
                "message": "Invalid ISIN provided",
                "extensions": {
                    "code": "BAD_USER_INPUT"
                }
            }]),
        );

        assert_eq!(
            message,
            "Broker input invalid: field 'isin' must be a valid ISIN"
        );
    }

    #[test]
    fn graphql_application_error_message_maps_savings_plan_bad_user_input() {
        for operation_name in [
            "BrokerSavingsPlanConfig",
            "BrokerSavingsPlanByIsin",
            "BrokerCreateOrUpdateSavingsPlan",
            "BrokerRemoveSavingsPlan",
        ] {
            let message = graphql_application_error_message(
                Some(operation_name),
                &json!([{
                    "message": "Invalid ISIN provided",
                    "extensions": {
                        "code": "BAD_USER_INPUT"
                    }
                }]),
            );

            assert_eq!(
                message,
                "SAVINGS_PLAN_INPUT_INVALID: field 'isin' must be a valid ISIN"
            );
        }
    }

    #[test]
    fn graphql_application_error_message_preserves_generic_broker_quote_bad_user_input_without_isin_marker()
     {
        let message = graphql_application_error_message(
            Some("BrokerQuote"),
            &json!([{
                "message": "Some other quote validation failure",
                "extensions": {
                    "code": "BAD_USER_INPUT"
                }
            }]),
        );

        assert_eq!(
            message,
            "GraphQL returned errors for BrokerQuote (code: BAD_USER_INPUT)"
        );
    }

    #[test]
    fn graphql_application_error_message_maps_transaction_not_found_marker() {
        let message = graphql_application_error_message(
            Some("BrokerTransactionDetails"),
            &json!([{
                "message": "Transaction with ID tx-1 not found",
                "extensions": {
                    "code": "BAD_REQUEST"
                },
                "validationErrors": {
                    "errorCode": "TransactionNotFound"
                }
            }]),
        );

        assert_eq!(
            message,
            "Broker transaction not found: field 'transaction_id' was not found"
        );
    }

    #[test]
    fn graphql_application_error_message_maps_portfolio_group_validation_codes() {
        let cases = [
            (
                "PortfolioGroupNotFound",
                "field 'group_id' was not found",
                "Broker portfolio group not found: field 'group_id' was not found",
            ),
            (
                "PortfolioGroupDisallowedCharacters",
                "name contains '@'",
                "Broker portfolio group invalid characters: field '<unspecified>', disallowed_characters '<unspecified>': name contains '@'",
            ),
            (
                "PortfolioGroupValidation",
                "name is invalid",
                "Broker input invalid: name is invalid",
            ),
            (
                "PortfolioGroupsQuotaExceeded",
                "offer does not allow another group",
                "Broker portfolio groups quota exceeded: offer does not allow another group",
            ),
            (
                "PortfolioGroupsLimitReached",
                "technical maximum reached",
                "Broker portfolio groups limit reached: technical maximum reached",
            ),
            (
                "GroupAlreadyExists",
                "Group already exists",
                "Broker portfolio group already exists: Group already exists",
            ),
            (
                "PortfolioGroupCannotBeRemoved",
                "The portfolio group cannot be removed",
                "Broker portfolio group cannot be removed: The portfolio group cannot be removed",
            ),
            (
                "BAD_REQUEST",
                "Bad Request",
                "Broker input invalid: Bad Request",
            ),
        ];

        for operation_name in [
            "BrokerCreatePortfolioGroup",
            "BrokerReorderPortfolioGroups",
            "BrokerAssignPortfolioGroupItems",
            "BrokerUnassignPortfolioGroupItems",
        ] {
            for (error_code, backend_message, expected) in cases {
                let message = graphql_application_error_message(
                    Some(operation_name),
                    &json!([{
                        "message": backend_message,
                        "extensions": {"validationErrors": {"errorCode": error_code}},
                    }]),
                );
                assert_eq!(message, expected);
            }
        }
    }

    #[test]
    fn graphql_application_error_message_surfaces_portfolio_group_character_details() {
        let message = graphql_application_error_message(
            Some("BrokerUpdatePortfolioGroup"),
            &json!([{
                "message": "The `name` has invalid characters.",
                "validationErrors": {
                    "errorCode": "PortfolioGroupDisallowedCharacters",
                    "field": "name",
                    "disallowedCharacters": "123!@"
                }
            }]),
        );

        assert_eq!(
            message,
            "Broker portfolio group invalid characters: field 'name', disallowed_characters '123!@': The `name` has invalid characters."
        );
    }

    #[test]
    fn graphql_application_error_message_preserves_generic_bad_request_for_other_broker_queries() {
        let message = graphql_application_error_message(
            Some("BrokerTransactions"),
            &json!([{
                "message": "Some other bad request",
                "extensions": {
                    "code": "BAD_REQUEST"
                }
            }]),
        );

        assert_eq!(
            message,
            "GraphQL returned errors for BrokerTransactions (code: BAD_REQUEST)"
        );
    }

    #[test]
    fn fetch_login_2fa_state_parses_enabled_and_approved_session() {
        let _lock = crate::lock_test_env();
        let tmp = tempfile::tempdir().expect("tempdir");
        let _cfg_guard = EnvGuard::set("SC_CONFIG_DIR", tmp.path().to_string_lossy().to_string());
        ensure_runtime_dpop_key();
        let mut server = Server::new();
        let mock = server
            .mock("POST", "/graphql")
            .match_body(PartialJson(serde_json::json!({
                "operation_name": "Is2faOnLoginEnabled",
                "variables": {
                    "input": {
                        "userId": "p-1"
                    }
                }
            })))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{"data":{"is2faOnLoginEnabled":{"enabled":true,"hasApprovedSession":true}}}"#,
            )
            .expect(1)
            .create();

        let state = fetch_login_2fa_state(
            &format!("{}/graphql", server.url()),
            "token",
            "p-1",
            &test_dpop_options(),
        )
        .expect("2fa state should parse");

        assert_eq!(
            state,
            Login2faState {
                enabled: Some(true),
                has_approved_session: Some(true),
            }
        );
        mock.assert();
    }

    #[test]
    fn fetch_login_2fa_state_tolerates_missing_flags() {
        let _lock = crate::lock_test_env();
        let tmp = tempfile::tempdir().expect("tempdir");
        let _cfg_guard = EnvGuard::set("SC_CONFIG_DIR", tmp.path().to_string_lossy().to_string());
        ensure_runtime_dpop_key();
        let mut server = Server::new();
        let mock = server
            .mock("POST", "/graphql")
            .match_body(PartialJson(serde_json::json!({
                "operation_name": "Is2faOnLoginEnabled",
                "variables": {
                    "input": {
                        "userId": "p-1"
                    }
                }
            })))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(r#"{"data":{"is2faOnLoginEnabled":{}}}"#)
            .expect(1)
            .create();

        let state = fetch_login_2fa_state(
            &format!("{}/graphql", server.url()),
            "token",
            "p-1",
            &test_dpop_options(),
        )
        .expect("2fa state should parse");

        assert_eq!(
            state,
            Login2faState {
                enabled: None,
                has_approved_session: None,
            }
        );
        mock.assert();
    }
}
