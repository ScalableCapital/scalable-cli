//! Fixed-term list/details: arguments, execution, response contracts, and presentation.

use anyhow::{Error, Result};
use clap::{Args, Subcommand};
use serde_json::{Value, json};

use crate::active_session::{load_active_session, resolve_active_env};
use crate::config::AppConfig;
use crate::diagnostic::Diagnostic;
use crate::graphql::execute_graphql;
use crate::identity::session_refresh::execute_with_refresh_retry;
use crate::platform::EXECUTABLE_NAME;
use crate::platform::timestamp::Timestamp;
use crate::session::SessionManager;

#[derive(Debug, Args)]
pub(crate) struct FixedTermArgs {
    #[command(subcommand)]
    pub(crate) command: FixedTermCommand,
}

#[derive(Debug, Subcommand)]
pub(crate) enum FixedTermCommand {
    #[command(about = "List supported personal Fixed-Term accounts")]
    List(FixedTermListArgs),
    #[command(about = "Show a personal Fixed-Term account, including its auto-renewal setting")]
    Details(FixedTermDetailsArgs),
}

#[derive(Debug, Args)]
pub(crate) struct FixedTermListArgs {
    #[arg(long, help = "Print compact JSON")]
    pub(crate) json: bool,
}

#[derive(Debug, Args)]
pub(crate) struct FixedTermDetailsArgs {
    #[arg(long, value_parser = non_empty_trimmed_value, help = "Account id returned by fixed-term list")]
    pub(crate) fixed_term_account_id: String,

    #[arg(long, help = "Print compact JSON")]
    pub(crate) json: bool,
}

pub(crate) const COMMAND_NAMES: [&str; 2] = ["fixed-term.list", "fixed-term.details"];

impl FixedTermCommand {
    pub(crate) fn name(&self) -> &'static str {
        match self {
            Self::List(_) => COMMAND_NAMES[0],
            Self::Details(_) => COMMAND_NAMES[1],
        }
    }
}

fn non_empty_trimmed_value(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("value must not be blank".to_string());
    }
    Ok(trimmed.to_string())
}

pub(crate) fn execute(
    command: FixedTermCommand,
    config: &AppConfig,
    session_manager: &mut SessionManager,
) -> Result<Value> {
    let dpop_options = crate::channel::current_dpop_runtime_options(config);
    let env = resolve_active_env(session_manager)?;
    let env_cfg = crate::channel::current_env_config();
    let loaded = load_active_session(session_manager, env, &env_cfg, &dpop_options)?;
    let mut session = loaded.session;
    let mut variables = json!({"accountId": session.person_id});
    let (query, operation_name) = match &command {
        FixedTermCommand::List(_) => (LIST_QUERY, "ListFixedTermAccounts"),
        FixedTermCommand::Details(args) => {
            variables["fixedTermAccountId"] = json!(args.fixed_term_account_id);
            (DETAILS_QUERY, "GetFixedTermAccount")
        }
    };
    let response = execute_with_refresh_retry(
        session_manager,
        env,
        &env_cfg,
        &mut session,
        loaded.access_context,
        &dpop_options,
        |token| {
            execute_graphql(
                &env_cfg.graphql_url,
                token,
                query,
                &variables,
                Some(operation_name),
                loaded.access_context,
                &dpop_options,
            )
        },
    )?;
    match command {
        FixedTermCommand::List(_) => project_list(&response),
        FixedTermCommand::Details(args) => project_details(&response, &args.fixed_term_account_id),
    }
}

pub(crate) fn render(payload: &Value) -> Vec<String> {
    let accounts = match payload.get("accounts").and_then(Value::as_array) {
        Some(accounts) if accounts.is_empty() => {
            return vec!["No supported Fixed-Term accounts found.".into()];
        }
        Some(accounts) => accounts.as_slice(),
        None => std::slice::from_ref(payload),
    };
    let mut lines = Vec::new();
    for account in accounts {
        if !lines.is_empty() {
            lines.push(String::new());
        }
        if let Some(fields) = account.as_object() {
            for (name, value) in fields {
                let text = match value {
                    Value::Null => "<unavailable>".to_string(),
                    Value::String(text) => text.clone(),
                    other => other.to_string(),
                };
                lines.push(format!("{name}: {text}"));
            }
        }
    }
    lines
}

const NOT_FOUND: &str = "Fixed-Term account not found: the requested account is not available";

fn project_list(response: &Value) -> Result<Value> {
    let account = required(response, "account")?;
    if account.is_null() {
        return Err(invalid("account"));
    }
    let accounts = required(account, "fixedTermSavingsAccounts")?
        .as_array()
        .ok_or_else(|| invalid("fixedTermSavingsAccounts"))?;
    let mut projected = Vec::new();
    for account in accounts {
        if is_supported(account)? {
            projected.push(summary(account)?);
        }
    }
    projected.sort_by(|left, right| {
        left["fixed_term_account_id"]
            .as_str()
            .cmp(&right["fixed_term_account_id"].as_str())
    });
    Ok(json!({"accounts": projected}))
}

fn project_details(response: &Value, requested_id: &str) -> Result<Value> {
    let account = required(response, "account")?;
    if account.is_null() {
        return Err(not_found());
    }
    let account = required(account, "fixedTermSavingsAccount")?;
    if account.is_null() {
        return Err(not_found());
    }
    if text(account, "id")? != requested_id {
        return Err(response_invalid(
            "account id did not match the requested account",
        ));
    }
    if !is_supported(account)? {
        return Err(not_found());
    }
    let mut output = summary(account)?;
    output["contractual_start_date"] = date(account, "startDate")?;
    for (source, target) in [
        ("effectiveInterestRate", "effective_interest_rate"),
        ("currentAccruedAmount", "current_accrued_gross_interest"),
        ("estimatedPayoutAmount", "estimated_payout_amount"),
    ] {
        output[target] = decimal(account, source, true)?;
    }
    output["auto_renewal_enabled"] = json!(
        required(account, "autoRenewal")?
            .as_bool()
            .ok_or_else(|| invalid("autoRenewal"))?
    );
    let allocation = account
        .get("trusteeBalanceBreakdown")
        .unwrap_or(&Value::Null);
    output["allocation"] = if allocation.is_null() {
        Value::Null
    } else {
        let balances = required(allocation, "balances")?
            .as_array()
            .ok_or_else(|| invalid("trusteeBalanceBreakdown.balances"))?
            .iter()
            .map(|balance| {
                Ok(json!({
                    "trustee_name": text(balance, "trusteeName")?,
                    "amount": decimal(balance, "balance", false)?,
                }))
            })
            .collect::<Result<Vec<_>>>()?;
        json!({
            "balances": balances,
            "snapshot_date_time": timestamp(allocation.get("snapshotDateTime").unwrap_or(&Value::Null))?,
        })
    };
    Ok(output)
}

fn is_supported(account: &Value) -> Result<bool> {
    let is_personal = match text(account, "configuration")? {
        "SINGLE" => true,
        "JUNIOR" => false,
        _ => return Err(invalid("configuration")),
    };
    let is_supported_state = match text(account, "state")? {
        "PENDING" | "ACTIVE" | "CANCELLATION_REQUESTED" => true,
        "CREATED" | "DOI_ACCEPTED" => false,
        _ => return Err(invalid("state")),
    };
    Ok(is_personal && is_supported_state)
}

fn summary(account: &Value) -> Result<Value> {
    let term = account.get("fixedTerm").unwrap_or(&Value::Null);
    if !term.is_null() && term.as_i64().is_none_or(|months| months <= 0) {
        return Err(invalid("fixedTerm"));
    }
    let name = account
        .get("personalizations")
        .and_then(|p| p.get("name"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Fixed Term");
    Ok(json!({
        "fixed_term_account_id": text(account, "id")?,
        "display_name": name,
        "owner_kind": "personal",
        "state": text(account, "state")?,
        "deposit_amount": decimal(account, "totalAmount", false)?,
        "currency": "EUR",
        "fixed_term_months": term,
        "nominal_interest_rate": decimal(account, "interestRate", false)?,
        "maturity_date": date(account, "endDate")?,
    }))
}

fn required<'a>(value: &'a Value, field: &str) -> Result<&'a Value> {
    value.get(field).ok_or_else(|| invalid(field))
}

fn text<'a>(value: &'a Value, field: &str) -> Result<&'a str> {
    required(value, field)?
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| invalid(field))
}

fn not_found() -> Error {
    Error::new(Diagnostic::new(
        "fixed_term_account_not_found",
        10,
        NOT_FOUND,
        vec![format!(
            "Run `{EXECUTABLE_NAME} fixed-term list` and select an available account id."
        )],
    ))
}

fn response_invalid(detail: impl std::fmt::Display) -> Error {
    Error::new(Diagnostic::new(
        "fixed_term_response_invalid",
        30,
        format!("Fixed-Term response invalid: {detail}"),
        vec!["Backend response did not match the Fixed-Term contract.".into()],
    ))
}

fn invalid(field: &str) -> anyhow::Error {
    response_invalid(format!("invalid or missing {field}"))
}

fn decimal(value: &Value, field: &str, nullable: bool) -> Result<Value> {
    let raw = value.get(field).unwrap_or(&Value::Null);
    if nullable && raw.is_null() {
        return Ok(Value::Null);
    }
    let text = match raw {
        Value::String(s) => s.trim().to_string(),
        Value::Number(n) => n.to_string(),
        _ => return Err(invalid(field)),
    };
    // Validate syntax without parsing through floating point or changing precision.
    let unsigned = text.strip_prefix(['+', '-']).unwrap_or(&text);
    let mut parts = unsigned.split(['e', 'E']);
    let mantissa = parts.next().unwrap_or_default();
    let exponent = parts.next();
    let valid_mantissa = mantissa.bytes().all(|b| b.is_ascii_digit() || b == b'.')
        && mantissa.bytes().any(|b| b.is_ascii_digit())
        && mantissa.bytes().filter(|b| *b == b'.').count() <= 1;
    let valid_exponent = exponent.is_none_or(|e| {
        let digits = e.strip_prefix(['+', '-']).unwrap_or(e);
        !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())
    });
    if !valid_mantissa || !valid_exponent || parts.next().is_some() {
        return Err(invalid(field));
    }
    Ok(json!(text))
}

fn date(value: &Value, field: &str) -> Result<Value> {
    match value.get(field) {
        None | Some(Value::Null) => Ok(Value::Null),
        Some(date) => timestamp(required(date, "time")?),
    }
}

fn timestamp(value: &Value) -> Result<Value> {
    if value.is_null() {
        return Ok(Value::Null);
    }
    let raw = value.as_str().ok_or_else(|| invalid("timestamp"))?;
    Timestamp::parse(raw).ok_or_else(|| invalid("timestamp"))?;
    Ok(value.clone())
}

const LIST_QUERY: &str = r#"
query ListFixedTermAccounts($accountId: ID!) {
  account(id: $accountId) {
    fixedTermSavingsAccounts {
      id state fixedTerm interestRate totalAmount configuration
      endDate { time }
      personalizations { name }
    }
  }
}
"#;

const DETAILS_QUERY: &str = r#"
query GetFixedTermAccount($accountId: ID!, $fixedTermAccountId: ID!) {
  account(id: $accountId) {
    fixedTermSavingsAccount(id: $fixedTermAccountId) {
      id state fixedTerm interestRate effectiveInterestRate totalAmount
      currentAccruedAmount estimatedPayoutAmount configuration autoRenewal
      startDate { time }
      endDate { time }
      personalizations { name }
      trusteeBalanceBreakdown {
        balances { trusteeName balance }
        snapshotDateTime
      }
    }
  }
}
"#;

#[cfg(test)]
mod tests;
