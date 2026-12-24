use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Value, json, value::RawValue};
use std::collections::BTreeMap;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::active_session::load_active_session;
use crate::active_session::resolve_active_env;
use crate::broker::portfolios::resolve_broker_ids;
use crate::broker::trade::commands::{
    build_phase1_command_template, build_phase2_command_template,
};
use crate::broker::trade::confirmation::{
    CONFIRMATION_TTL_SECONDS, ConfirmationFields, ConfirmationPhase1Input, Submission,
    SubmissionState, TradeConfirmation, confirmation_id_from_nonce_and_checksum,
    ensure_preview_allowed, load_confirmation, mark_confirmation_consumed, upsert_confirmation,
};
use crate::broker::trade::controls::TradeControlsPolicy;
use crate::broker::trade::numeric::{self, Decimal, TradeDecimal};
use crate::broker::trade::selection::normalize_portfolio_override;
use crate::broker::trade::state::TradeStateLock;
use crate::broker::trade::{self as sell_trade, SellQuantity, ValidationFailure};
use crate::config::{AppConfig, TargetEnv};
use crate::decimal::{normalize_decimal_str, normalize_numeric_decimal};
use crate::graphql::{execute_graphql, execute_graphql_typed};
use crate::identity::session_refresh::execute_with_refresh_retry;
use crate::payload_fingerprint::checksum_for_payload;
use crate::session::SessionManager;
use crate::trade::{
    NumberOfShares, PlaceOrderFields, SecurityTick, SingleExAnteFields,
    TRADE_APPROPRIATENESS_WARNING_QUERY, TRADE_CANCEL_ORDER_MUTATION, TRADE_SECURITY_TICK_QUERY,
    TRADE_SINGLE_EX_ANTE_COSTS_QUERY, TRADE_TRADABILITY_QUERY, TradeComplianceDecision, TradeSide,
    TradeTradabilityGate, TrailingStop, evaluate_trade_compliance,
    extract_single_trade_ex_ante_costs, parse_appropriateness_warning, parse_cancel_order_result,
    parse_security_issuer_document_links, parse_security_tick, parse_tradability_gate,
    required_non_empty, trade_appropriateness_warning_variables, trade_cancel_order_variables,
    trade_estimated_order_price, trade_place_order_variables, trade_security_tick_variables,
    trade_side_quote_price, trade_single_ex_ante_variables, trade_tradability_variables,
};
use crate::trade_presentation::{
    PHASE1_COMPLIANCE_RULE_ID, PHASE1_PRESENTATION_FORMAT,
    build_phase1_presentation as build_phase1_presentation_from_module,
    build_result_payload as build_result_payload_from_module, build_suitability_payload,
    display_venue_label as display_venue_label_from_module,
    phase1_required_json_paths as phase1_required_json_paths_from_module,
    presentation_section_order_keys as presentation_section_order_keys_from_module,
    render_trade_buy_text as render_trade_buy_text_from_module,
    render_trade_sell_text as render_trade_sell_text_from_module,
};
use crate::trade_venue::normalize_venue_override;

const ORDER_TYPE_MARKET: &str = "market";
const ORDER_TYPE_LIMIT: &str = "limit";
const ORDER_TYPE_STOP: &str = "stop";
const ORDER_TYPE_STOP_LIMIT: &str = "stop-limit";
const ORDER_TYPE_TRAILING_STOP: &str = "trailing-stop";
pub(crate) const ORDER_SIDE_BUY: &str = "buy";
pub(crate) const ORDER_SIDE_SELL: &str = "sell";
const TRADE_WARNING_LOCALE: &str = "en_DE";
const VALUE_NA: &str = "n/a";
#[derive(Debug, Clone)]
pub(crate) struct TradeIntent {
    pub(crate) side: TradeSide,
    pub(crate) isin: String,
    pub(crate) amount: Option<f64>,
    pub(crate) amount_str: Option<String>,
    pub(crate) shares: Option<NumberOfShares>,
    pub(crate) shares_str: Option<String>,
    pub(crate) order_type: String,
    pub(crate) limit_price: Option<f64>,
    pub(crate) stop_price: Option<f64>,
    pub(crate) limit_price_str: Option<String>,
    pub(crate) stop_price_str: Option<String>,
    pub(crate) trailing_stop: Option<TrailingStop>,
    pub(crate) venue_override: Option<String>,
    pub(crate) locale: String,
}

#[derive(Debug, Clone)]
pub(crate) struct PreparedTrade {
    pub(crate) env: TargetEnv,
    pub(crate) account_id: String,
    pub(crate) portfolio_id: String,
    pub(crate) account_source: &'static str,
    pub(crate) portfolio_source: &'static str,
    pub(crate) intent: TradeIntent,
    pub(crate) tradability_gate: TradeTradabilityGate,
    pub(crate) compliance_decision: TradeComplianceDecision,
    pub(crate) warning_json: Value,
    pub(crate) warning_version_for_order: Option<String>,
    pub(crate) appropriateness_id_for_order: Option<String>,
    pub(crate) quote_mid_price_value: f64,
    pub(crate) quote_ask_price_value: Option<f64>,
    pub(crate) quote_bid_price_value: Option<f64>,
    pub(crate) quote_mid_price: String,
    pub(crate) quote_ask_price: Option<String>,
    pub(crate) quote_bid_price: Option<String>,
    pub(crate) quote_currency: String,
    pub(crate) quote_timestamp_utc: Option<String>,
    pub(crate) selected_venue_label: String,
    pub(crate) primary_kid_url: Option<String>,
    pub(crate) secondary_kid_url: Option<String>,
    pub(crate) sizing_price_basis: &'static str,
    pub(crate) sizing_price: String,
    pub(crate) estimate_price_basis: &'static str,
    pub(crate) estimate_price: String,
    pub(crate) number_of_shares: NumberOfShares,
    pub(crate) number_of_shares_str: String,
    pub(crate) is_whole_position_sold: bool,
    pub(crate) estimated_order_volume_raw: f64,
    pub(crate) estimated_order_volume: f64,
    pub(crate) estimated_order_volume_exact: Option<TradeDecimal>,
    pub(crate) ex_ante_costs: Value,
    pub(crate) confirmation_fields: ConfirmationFields,
    pub(crate) snapshot_payload: Value,
    pub(crate) intent_checksum: String,
}

impl TradeIntent {
    pub(crate) fn side_label(&self) -> &'static str {
        match self.side {
            TradeSide::Buy => ORDER_SIDE_BUY,
            TradeSide::Sell => ORDER_SIDE_SELL,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
struct ParsedNumericInput {
    raw: String,
    normalized: String,
    value: f64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ParsedWholeSharesInput {
    raw: String,
    normalized: String,
    value: u64,
}

#[derive(Debug, Clone, PartialEq)]
enum TradeSizingInput {
    Amount(ParsedNumericInput),
    WholeShares(ParsedWholeSharesInput),
    DecimalShares(ParsedNumericInput),
}

impl TradeSizingInput {
    fn amount_raw(&self) -> Option<&str> {
        match self {
            Self::Amount(input) => Some(input.raw.as_str()),
            Self::WholeShares(_) | Self::DecimalShares(_) => None,
        }
    }

    fn shares_raw(&self) -> Option<&str> {
        match self {
            Self::Amount(_) => None,
            Self::WholeShares(input) => Some(input.raw.as_str()),
            Self::DecimalShares(input) => Some(input.raw.as_str()),
        }
    }

    fn amount_normalized(&self) -> Option<&str> {
        match self {
            Self::Amount(input) => Some(input.normalized.as_str()),
            Self::WholeShares(_) | Self::DecimalShares(_) => None,
        }
    }

    fn shares_normalized(&self) -> Option<&str> {
        match self {
            Self::Amount(_) => None,
            Self::WholeShares(input) => Some(input.normalized.as_str()),
            Self::DecimalShares(input) => Some(input.normalized.as_str()),
        }
    }

    fn amount_value(&self) -> Option<f64> {
        match self {
            Self::Amount(input) => Some(input.value),
            Self::WholeShares(_) | Self::DecimalShares(_) => None,
        }
    }

    fn shares_value(&self) -> Option<NumberOfShares> {
        match self {
            Self::Amount(_) => None,
            Self::WholeShares(input) => Some(NumberOfShares::Whole(input.value)),
            Self::DecimalShares(input) => Some(NumberOfShares::Decimal(input.value)),
        }
    }
}

#[derive(Debug, Clone)]
struct Phase2Input {
    portfolio_id: Option<String>,
    trailing_stop: Option<TrailingStop>,
    confirmation_id: String,
    acknowledge_appropriateness_warning: bool,
    isin: String,
    sizing: TradeSizingInput,
    venue: Option<String>,
    order_type: String,
    limit_price: Option<String>,
    stop_price: Option<String>,
    limit_price_value: Option<f64>,
    stop_price_value: Option<f64>,
}

#[derive(Debug, Clone)]
struct ValidatedOrderPrices {
    limit_price: Option<String>,
    stop_price: Option<String>,
    limit_price_value: Option<f64>,
    stop_price_value: Option<f64>,
}

struct TradeIntentBuildInput<'a> {
    side: TradeSide,
    isin: &'a str,
    sizing: &'a TradeSizingInput,
    order_type: &'a str,
    limit_price: &'a Option<String>,
    limit_price_value: Option<f64>,
    stop_price: &'a Option<String>,
    stop_price_value: Option<f64>,
    venue: Option<&'a str>,
}

#[derive(Debug, Clone, PartialEq)]
struct TradeCalculation {
    sizing_price_basis: &'static str,
    sizing_price_value: f64,
    estimate_price_basis: &'static str,
    estimate_price_value: f64,
    number_of_shares: NumberOfShares,
    number_of_shares_str: String,
    is_whole_position_sold: bool,
    estimated_order_volume_raw: f64,
    estimated_order_volume: f64,
    estimated_order_volume_exact: Option<TradeDecimal>,
}

pub(crate) fn execute_broker_trade_buy(
    args: crate::cli::BrokerTradeBuyArgs,
    config: &AppConfig,
    session_manager: &mut SessionManager,
) -> Result<Value> {
    if args.confirm.is_some() {
        execute_trade_buy_phase2(args, config, session_manager)
    } else {
        execute_trade_buy_phase1(args, config, session_manager)
    }
}

pub(crate) fn execute_broker_trade_sell(
    args: crate::cli::BrokerTradeSellArgs,
    config: &AppConfig,
    session_manager: &mut SessionManager,
) -> Result<Value> {
    if args.confirm.is_some() {
        execute_trade_sell_phase2(args, config, session_manager)
    } else {
        execute_trade_sell_phase1(args, config, session_manager)
    }
}

pub(crate) fn execute_broker_trade_cancel(
    args: crate::cli::BrokerTradeCancelArgs,
    config: &AppConfig,
    session_manager: &mut SessionManager,
) -> Result<Value> {
    let order_id = required_non_empty(&args.order_id, "order_id")?;
    let dpop_options = crate::channel::current_dpop_runtime_options(config);
    let dpop_options = &dpop_options;
    let env = resolve_active_env(session_manager)?;
    let env_cfg = crate::channel::current_env_config();
    let loaded = load_active_session(session_manager, env, &env_cfg, dpop_options)?;
    let mut session = loaded.session;
    let access_context = loaded.access_context;
    let ids = resolve_broker_ids(
        session_manager,
        env,
        &env_cfg,
        &mut session,
        access_context,
        config,
        args.portfolio_id.as_deref(),
    )?;
    let variables = trade_cancel_order_variables(&ids.portfolio_id, &order_id)?;
    let response = execute_with_refresh_retry(
        session_manager,
        env,
        &env_cfg,
        &mut session,
        access_context,
        dpop_options,
        |token| {
            execute_graphql(
                &env_cfg.graphql_url,
                token,
                TRADE_CANCEL_ORDER_MUTATION,
                &variables,
                Some("BrokerCancelOrder"),
                access_context,
                dpop_options,
            )
        },
    )?;
    parse_cancel_order_result(&response)?;

    Ok(json!({
        "account_id": ids.account_id,
        "portfolio_id": ids.portfolio_id,
        "resolution": {
            "account": ids.account_source,
            "portfolio": ids.portfolio_source,
        },
        "result": {
            "order_id": order_id,
            "accepted": true,
        },
    }))
}

fn execute_trade_buy_phase1(
    args: crate::cli::BrokerTradeBuyArgs,
    config: &AppConfig,
    session_manager: &mut SessionManager,
) -> Result<Value> {
    let (phase1_input, intent) = parse_phase1_buy(&args)?;
    execute_trade_phase1(
        TradeSide::Buy,
        phase1_input,
        intent,
        args.json,
        config,
        session_manager,
    )
}

fn execute_trade_buy_phase2(
    args: crate::cli::BrokerTradeBuyArgs,
    config: &AppConfig,
    session_manager: &mut SessionManager,
) -> Result<Value> {
    execute_trade_phase2(
        TradeSide::Buy,
        args.confirm.as_deref().unwrap_or_default(),
        parse_phase2_input_buy(&args),
        config,
        session_manager,
    )
}

fn execute_trade_sell_phase1(
    args: crate::cli::BrokerTradeSellArgs,
    config: &AppConfig,
    session_manager: &mut SessionManager,
) -> Result<Value> {
    let phase1_input = parse_phase1_input_for_confirmation_sell(&args)?;
    let intent = parse_phase1_intent_sell(&args)?;
    execute_trade_phase1(
        TradeSide::Sell,
        phase1_input,
        intent,
        args.json,
        config,
        session_manager,
    )
}

fn execute_trade_sell_phase2(
    args: crate::cli::BrokerTradeSellArgs,
    config: &AppConfig,
    session_manager: &mut SessionManager,
) -> Result<Value> {
    execute_trade_phase2(
        TradeSide::Sell,
        args.confirm.as_deref().unwrap_or_default(),
        parse_phase2_input_sell(&args),
        config,
        session_manager,
    )
}

fn execute_trade_phase1(
    side: TradeSide,
    mut phase1_input: ConfirmationPhase1Input,
    intent: TradeIntent,
    json_mode: bool,
    config: &AppConfig,
    session_manager: &mut SessionManager,
) -> Result<Value> {
    {
        let state = TradeStateLock::acquire()?;
        ensure_preview_allowed(&state)?;
    }
    let trade_controls = TradeControlsPolicy::from_app_config(config);
    trade_controls.check_isin(&intent.isin)?;
    let prepared = prepare_trade(
        &intent,
        phase1_input.portfolio_id.as_deref(),
        config,
        session_manager,
    )?;
    check_prepared_order_volume(&trade_controls, &prepared)?;
    ensure_price_warning_quote_legs(
        &prepared.intent,
        &SecurityTick {
            ask_price: prepared.quote_ask_price_value,
            bid_price: prepared.quote_bid_price_value,
            mid_price: prepared.quote_mid_price_value,
            currency: prepared.quote_currency.clone(),
            is_outdated: false,
            timestamp_utc: prepared.quote_timestamp_utc.clone(),
        },
    )?;

    if prepared.intent.trailing_stop.is_some() {
        phase1_input.initial_stop_price = prepared.intent.stop_price_str.clone();
    }
    let now = current_epoch_seconds();
    let nonce = format!("{:032x}", rand::random::<u128>());
    let confirmation_id =
        confirmation_id_from_nonce_and_checksum(&nonce, &prepared.intent_checksum);
    let expires_at_epoch = now
        .checked_add(CONFIRMATION_TTL_SECONDS)
        .ok_or_else(|| anyhow!("Failed to calculate trade confirmation expiry"))?;

    let confirmation = TradeConfirmation {
        confirmation_id: confirmation_id.clone(),
        intent_checksum: prepared.intent_checksum.clone(),
        nonce,
        created_at_epoch: now,
        expires_at_epoch,
        consumed_at_epoch: None,
        submission: Submission::new(),
        env: prepared.env.as_str().to_string(),
        account_id: prepared.account_id.clone(),
        portfolio_id: prepared.portfolio_id.clone(),
        side: side_label(side).to_string(),
        order_type: prepared.intent.order_type.clone(),
        locale: prepared.intent.locale.clone(),
        venue_override: prepared.intent.venue_override.clone(),
        warning_version: prepared.warning_version_for_order.clone(),
        requires_appropriateness_warning_acknowledgement:
            phase1_requires_appropriateness_warning_acknowledgement(&prepared),
        phase1_input: phase1_input.clone(),
        fields: prepared.confirmation_fields.clone(),
        snapshot_payload: prepared.snapshot_payload.clone(),
        ex_ante_costs: prepared.ex_ante_costs.clone(),
    };
    upsert_confirmation(&TradeStateLock::acquire()?, confirmation, now)
        .context("Failed to persist phase 1 confirmation")?;

    let phase1_command_template_json = build_phase1_command_template(&phase1_input, true);
    let requires_appropriateness_warning_acknowledgement =
        phase1_requires_appropriateness_warning_acknowledgement(&prepared);
    let phase2_command_template_json = build_phase2_command_template(
        &confirmation_id,
        &phase1_input,
        requires_appropriateness_warning_acknowledgement,
        true,
    );
    let command_template = build_phase2_command_template(
        &confirmation_id,
        &phase1_input,
        requires_appropriateness_warning_acknowledgement,
        json_mode,
    );

    let result_payload = build_result_payload(&prepared, None);
    let confirmation_payload = json!({
        "id": confirmation_id,
        "intent_checksum": prepared.intent_checksum,
        "expires_at_epoch": expires_at_epoch,
        "required_fields": prepared.confirmation_fields,
        "warning_version": prepared.warning_version_for_order,
        "requires_appropriateness_warning_acknowledgement": requires_appropriateness_warning_acknowledgement,
        "appropriateness_warning_acknowledgement_flag": requires_appropriateness_warning_acknowledgement.then_some("--acknowledge-appropriateness-warning"),
        "command_template": command_template,
        "phase_1_command_template_json": phase1_command_template_json,
        "phase_2_command_template_json": phase2_command_template_json,
    });
    let presentation = build_phase1_presentation(&result_payload, &confirmation_payload)?;
    let required_json_paths = phase1_required_json_paths(side);
    let presentation_section_order = presentation_section_order_keys(side);
    let presentation_required_paths = presentation_required_paths_from_presentation(&presentation)?;

    Ok(json!({
        "account_id": prepared.account_id,
        "portfolio_id": prepared.portfolio_id,
        "resolution": {
            "account": prepared.account_source,
            "portfolio": prepared.portfolio_source,
        },
        "result": result_payload,
        "confirmation": confirmation_payload,
        "compliance": {
            "rule_id": PHASE1_COMPLIANCE_RULE_ID,
            "must_present_all_information": true,
            "instruction": "Before running phase 2, you MUST present all pre-trade information from phase 1 in a human-readable summary (not raw JSON), without omitting or changing any values. After presenting it, you MUST explicitly ask the user whether to proceed and receive an explicit affirmative confirmation from the user in a separate interaction step. You MUST NOT execute phase 2 automatically, implicitly, or in the same step as phase 1 output.",
            "requires_explicit_user_confirmation_between_phases": true,
            "forbid_automatic_phase_2_execution": true,
        "confirmation_must_be_separate_step": true,
        "required_json_paths": required_json_paths,
            "presentation": {
                "format": PHASE1_PRESENTATION_FORMAT,
                "section_order": presentation_section_order,
                "required_leaf_paths": presentation_required_paths,
                "preserve_exact_values": true,
                "display_null_as_literal": true,
                "raw_json_only_on_user_request": true,
            },
            "phase_2_requirement": if requires_appropriateness_warning_acknowledgement {
                "Repeat the phase 1 command with --confirm <id> and --acknowledge-appropriateness-warning only after explicit affirmative user confirmation in a separate interaction step."
            } else {
                "Repeat the phase 1 command with --confirm <id> only after explicit affirmative user confirmation in a separate interaction step."
            }
        },
        "presentation": presentation,
        "next_step": "confirm_with_id"
    }))
}

fn execute_trade_phase2(
    side: TradeSide,
    confirmation_id: &str,
    phase2: Result<Phase2Input>,
    config: &AppConfig,
    session_manager: &mut SessionManager,
) -> Result<Value> {
    let trade_state = TradeStateLock::for_submission()?;

    let stored = load_confirmation(confirmation_id)?;
    let confirmation_id = required_flag_value(Some(confirmation_id), "--confirm")?;
    let Some(stored) = stored else {
        // Preserve input errors when there is no saved submission to recover.
        phase2?;
        bail!(
            "CONFIRMATION_NOT_FOUND: no phase 1 snapshot found for id '{}'; the original submission identity cannot be established. Check orders and transactions for the original portfolio before another preview; do not submit again if an order exists or the outcome is unclear",
            confirmation_id
        );
    };
    let phase2 = match phase2 {
        Err(error) if !stored.submission.unresolved() => return Err(error),
        result => result,
    };

    if let SubmissionState::Submitted { order_id, .. } = &stored.submission.state {
        bail!(
            "CONFIRMATION_ALREADY_USED: confirmation id '{}' was already submitted as order '{}'; check orders and transactions for the original portfolio. No new order was placed",
            confirmation_id,
            order_id
        );
    }
    let submission = &stored.submission;
    submission
        .ensure_dispatchable()
        .map_err(|_| crate::broker::trade::confirmation::reconciliation_required_for(&stored))?;
    stored.ensure_not_expired(current_epoch_seconds())?;

    let phase2 = phase2.map_err(|error| {
        // These parsers produce only local input reasons, without replay advice.
        let reason = error.to_string();
        crate::broker::trade::submission::before_dispatch_error(
            &stored,
            error.context(ValidationFailure::new(
                "Phase-2 input validation failed",
                reason,
            )),
        )
    })?;

    // Correctable input mismatches do not change the saved confirmation.
    assert_phase2_matches_phase1_input(side, &phase2, &stored.phase1_input)
        .map_err(|error| crate::broker::trade::submission::input_mismatch_error(&stored, error))?;
    let (prepared, variables) = (|| -> Result<_> {
        let active_env = resolve_active_env(session_manager)?;
        if stored.env != active_env.as_str() {
            bail!(
                "CONFIRMATION_ENV_MISMATCH: confirmation env '{}' does not match active env '{}'",
                stored.env,
                active_env.as_str()
            );
        }
        crate::broker::portfolios::validate_id(config, &stored.portfolio_id)?;
        let intent = build_phase2_intent(side, &phase2, &stored.phase1_input)?;
        let trade_controls = TradeControlsPolicy::from_app_config(config);
        trade_controls.check_isin(&intent.isin)?;
        let prepared = prepare_trade(
            &intent,
            phase2.portfolio_id.as_deref(),
            config,
            session_manager,
        )?;
        ensure_phase2_submission_requirements(&prepared, &phase2, &stored)?;
        check_prepared_order_volume(&trade_controls, &prepared)?;
        let variables = build_placement_variables(&prepared)?;
        Ok((prepared, variables))
    })()
    .map_err(|error| crate::broker::trade::submission::before_dispatch_error(&stored, error))?;

    let mut order_submission = crate::broker::trade::submission::execute(
        &trade_state,
        &stored,
        &variables,
        config,
        session_manager,
    )?;
    // A known remote success remains success even if local bookkeeping fails.
    let result_saved = order_submission["result_persisted"]
        .as_bool()
        .unwrap_or(false);
    let consumed = if result_saved {
        match mark_confirmation_consumed(
            &trade_state,
            &phase2.confirmation_id,
            current_epoch_seconds(),
        ) {
            Ok(()) => true,
            Err(error) => {
                order_submission["persistence_warning"] = json!(format!(
                    "Order submitted successfully, but confirmation consumption could not be saved. Do not submit again; the saved result prevents another placement for this confirmation. Local persistence error while saving confirmation consumption: {error:#}"
                ));
                false
            }
        }
    } else {
        false
    };

    Ok(json!({
        "account_id": prepared.account_id,
        "portfolio_id": prepared.portfolio_id,
        "resolution": {
            "account": prepared.account_source,
            "portfolio": prepared.portfolio_source,
        },
        "result": build_result_payload(&prepared, Some(order_submission)),
        "confirmation": {
            "id": phase2.confirmation_id,
            "intent_checksum": prepared.intent_checksum,
            "consumed": consumed,
        },
        "next_step": "completed"
    }))
}

fn ensure_price_warning_quote_legs(intent: &TradeIntent, quote: &SecurityTick) -> Result<()> {
    match intent.side {
        TradeSide::Buy
            if intent.limit_price.is_some()
                && intent.stop_price.is_none()
                && quote.ask_price.is_none() =>
        {
            bail!(
                "PRICE_WARNING_UNAVAILABLE: missing askPrice required for buy limit warning evaluation"
            );
        }
        TradeSide::Sell
            if intent.limit_price.is_some()
                && intent.stop_price.is_none()
                && quote.bid_price.is_none() =>
        {
            bail!(
                "PRICE_WARNING_UNAVAILABLE: missing bidPrice required for sell limit warning evaluation"
            );
        }
        _ => {}
    }

    Ok(())
}

fn ensure_phase2_snapshot_matches(
    prepared: &PreparedTrade,
    stored: &TradeConfirmation,
) -> Result<()> {
    if stored
        .snapshot_payload
        .pointer("/calculation/exact_fractional_notional")
        .and_then(Value::as_bool)
        == Some(true)
        && prepared.estimated_order_volume_exact.is_none()
    {
        bail!(ValidationFailure::new(
            "CONFIRMATION_FIELDS_MISMATCH: fractional notional precision changed; rerun phase 1",
            "Fresh fractional notional precision differs from the confirmed snapshot",
        ));
    }
    if prepared.confirmation_fields != stored.fields {
        if let Some((field, phase1_value, fresh_value)) =
            first_confirmation_field_difference(&stored.fields, &prepared.confirmation_fields)
        {
            bail!(ValidationFailure::new(
                format!(
                    "CONFIRMATION_FIELDS_MISMATCH: confirmation field '{field}' changed from phase 1 value '{phase1_value}' to fresh value '{fresh_value}'; rerun phase 1"
                ),
                format!("Fresh confirmation field '{field}' changed"),
            ));
        }
        bail!(ValidationFailure::new(
            "CONFIRMATION_FIELDS_MISMATCH: fresh pre-trade values differ from phase 1 snapshot; rerun phase 1",
            "Fresh pre-trade values differ from the confirmed snapshot",
        ));
    }
    if canonical_ex_ante_amounts(&prepared.ex_ante_costs)
        != canonical_ex_ante_amounts(&stored.ex_ante_costs)
    {
        bail!(ValidationFailure::new(
            "CONFIRMATION_FIELDS_MISMATCH: fresh ex-ante costs differ from phase 1 snapshot; rerun phase 1",
            "Fresh ex-ante costs differ from the confirmed snapshot",
        ));
    }
    if prepared.intent_checksum != stored.intent_checksum {
        bail!(ValidationFailure::new(
            "CONFIRMATION_FIELDS_MISMATCH: fresh intent checksum differs from phase 1 snapshot; rerun phase 1",
            "Fresh intent checksum differs from the confirmed snapshot",
        ));
    }
    if prepared.warning_version_for_order != stored.warning_version {
        bail!(ValidationFailure::new(
            "CONFIRMATION_FIELDS_MISMATCH: fresh warning version differs from phase 1 snapshot; rerun phase 1",
            "The warning version differs from the confirmed snapshot",
        ));
    }
    if phase1_requires_appropriateness_warning_acknowledgement(prepared)
        != stored.requires_appropriateness_warning_acknowledgement
    {
        bail!(ValidationFailure::new(
            "CONFIRMATION_FIELDS_MISMATCH: fresh appropriateness warning acknowledgement requirement differs from phase 1 snapshot; rerun phase 1",
            "The appropriateness warning acknowledgement requirement changed",
        ));
    }

    Ok(())
}

fn first_confirmation_field_difference(
    phase1: &ConfirmationFields,
    fresh: &ConfirmationFields,
) -> Option<(&'static str, String, String)> {
    macro_rules! first_difference {
        ($field:ident) => {
            if phase1.$field != fresh.$field {
                return Some((
                    stringify!($field),
                    phase1.$field.to_string(),
                    fresh.$field.to_string(),
                ));
            }
        };
    }

    first_difference!(isin);
    if phase1.amount != fresh.amount {
        return Some((
            "amount",
            phase1.amount.as_deref().unwrap_or("null").to_string(),
            fresh.amount.as_deref().unwrap_or("null").to_string(),
        ));
    }
    first_difference!(currency);
    first_difference!(venue);
    first_difference!(shares);
    first_difference!(entry_total);
    first_difference!(ongoing_total);
    first_difference!(exit_total);
    first_difference!(five_years_total);
    None
}

fn ensure_phase2_submission_requirements(
    prepared: &PreparedTrade,
    phase2: &Phase2Input,
    stored: &TradeConfirmation,
) -> Result<()> {
    ensure_phase2_snapshot_matches(prepared, stored)?;
    ensure_appropriateness_warning_acknowledgement(phase2, stored)?;
    Ok(())
}

fn canonical_ex_ante_amounts(ex_ante_costs: &Value) -> BTreeMap<String, String> {
    let mut amounts = BTreeMap::new();
    collect_canonical_ex_ante_amounts(ex_ante_costs, "", &mut amounts);
    amounts
}

fn collect_canonical_ex_ante_amounts(
    value: &Value,
    path: &str,
    amounts: &mut BTreeMap<String, String>,
) {
    match value {
        Value::Object(map) => {
            for (key, child) in map {
                let child_path = if path.is_empty() {
                    format!("/{key}")
                } else {
                    format!("{path}/{key}")
                };

                if key == "amount" {
                    amounts.insert(child_path, canonical_cost_from_json(Some(child)));
                } else {
                    collect_canonical_ex_ante_amounts(child, &child_path, amounts);
                }
            }
        }
        Value::Array(items) => {
            for (index, child) in items.iter().enumerate() {
                let child_path = if path.is_empty() {
                    format!("/{index}")
                } else {
                    format!("{path}/{index}")
                };
                collect_canonical_ex_ante_amounts(child, &child_path, amounts);
            }
        }
        _ => {}
    }
}

fn build_phase2_intent(
    side: TradeSide,
    phase2: &Phase2Input,
    phase1: &ConfirmationPhase1Input,
) -> Result<TradeIntent> {
    let mut intent = build_trade_intent(TradeIntentBuildInput {
        side,
        isin: &phase2.isin,
        sizing: &phase2.sizing,
        order_type: &phase2.order_type,
        limit_price: &phase2.limit_price,
        limit_price_value: phase2.limit_price_value,
        stop_price: &phase2.stop_price,
        stop_price_value: phase2.stop_price_value,
        venue: phase2.venue.as_deref(),
    })?;
    intent.trailing_stop = phase2.trailing_stop.clone();
    if intent.trailing_stop.is_some() {
        let stop = phase1.initial_stop_price.as_deref().ok_or_else(|| {
            anyhow!("CONFIRMATION_FIELDS_MISMATCH: missing confirmed initial stop")
        })?;
        intent.stop_price = Some(parse_positive_decimal_from_str(stop, "initial_stop_price")?.0);
        intent.stop_price_str = Some(stop.to_string());
    }
    Ok(intent)
}

#[cfg(test)]
fn parse_phase1_intent_buy(args: &crate::cli::BrokerTradeBuyArgs) -> Result<TradeIntent> {
    parse_phase1_buy(args).map(|(_, intent)| intent)
}

fn parse_phase1_intent_sell(args: &crate::cli::BrokerTradeSellArgs) -> Result<TradeIntent> {
    let isin = canonical_isin(required_input_value(args.isin.as_deref(), "isin")?, "isin")?;
    let shares_raw = required_input_value(args.shares.as_deref(), "shares")?;
    let (shares, shares_str) = parse_positive_decimal_from_str(shares_raw, "shares")?;
    let prices = validate_order_price_flags(
        args.order_type,
        args.limit_price.as_deref(),
        args.stop_price.as_deref(),
    )?;

    let venue_override = normalize_venue_override(args.venue.as_deref());
    Ok(TradeIntent {
        side: TradeSide::Sell,
        isin,
        amount: None,
        amount_str: None,
        shares: Some(NumberOfShares::Decimal(shares)),
        shares_str: Some(shares_str),
        order_type: order_type_label(args.order_type).to_string(),
        limit_price: prices.limit_price_value,
        stop_price: prices.stop_price_value,
        limit_price_str: prices.limit_price,
        stop_price_str: prices.stop_price,
        venue_override,
        locale: TRADE_WARNING_LOCALE.to_string(),
        trailing_stop: parse_sell_trailing(args)?,
    })
}

#[cfg(test)]
fn parse_phase1_input_for_confirmation_buy(
    args: &crate::cli::BrokerTradeBuyArgs,
) -> Result<ConfirmationPhase1Input> {
    parse_phase1_buy(args).map(|(phase1_input, _)| phase1_input)
}

fn parse_phase1_buy(
    args: &crate::cli::BrokerTradeBuyArgs,
) -> Result<(ConfirmationPhase1Input, TradeIntent)> {
    if args.order_type == crate::cli::BrokerTradeOrderType::TrailingStop {
        bail!("Trade input invalid: trailing-stop orders support SELL only");
    }
    let isin = required_input_value(args.isin.as_deref(), "isin")?.to_string();
    let sizing = parse_buy_sizing_input(args.amount.as_deref(), args.shares.as_deref())?;
    let prices = validate_order_price_flags(
        args.order_type,
        args.limit_price.as_deref(),
        args.stop_price.as_deref(),
    )?;
    let order_type = order_type_label(args.order_type).to_string();
    let mut phase1_input = build_confirmation_phase1_input(
        ORDER_SIDE_BUY,
        &isin,
        &sizing,
        &order_type,
        &prices,
        args.venue.as_deref(),
    );
    let intent = build_trade_intent(TradeIntentBuildInput {
        side: TradeSide::Buy,
        isin: &isin,
        sizing: &sizing,
        order_type: &order_type,
        limit_price: &prices.limit_price,
        limit_price_value: prices.limit_price_value,
        stop_price: &prices.stop_price,
        stop_price_value: prices.stop_price_value,
        venue: args.venue.as_deref(),
    })?;

    phase1_input.portfolio_id = normalize_portfolio_override(args.portfolio_id.as_deref())?;
    Ok((phase1_input, intent))
}

fn parse_phase1_input_for_confirmation_sell(
    args: &crate::cli::BrokerTradeSellArgs,
) -> Result<ConfirmationPhase1Input> {
    let isin = required_input_value(args.isin.as_deref(), "isin")?.to_string();
    let sizing = parse_sell_sizing_input(args.shares.as_deref())?;
    let prices = validate_order_price_flags(
        args.order_type,
        args.limit_price.as_deref(),
        args.stop_price.as_deref(),
    )?;

    let mut input = build_confirmation_phase1_input(
        ORDER_SIDE_SELL,
        &isin,
        &sizing,
        order_type_label(args.order_type),
        &prices,
        args.venue.as_deref(),
    );
    input.portfolio_id = normalize_portfolio_override(args.portfolio_id.as_deref())?;
    input.trailing_stop = parse_sell_trailing(args)?;
    Ok(input)
}

fn parse_phase2_input_buy(args: &crate::cli::BrokerTradeBuyArgs) -> Result<Phase2Input> {
    let confirmation_id = required_flag_value(args.confirm.as_deref(), "--confirm")?.to_string();
    if args.order_type == crate::cli::BrokerTradeOrderType::TrailingStop {
        bail!("Trade input invalid: trailing-stop orders support SELL only");
    }
    let isin = required_input_value(args.isin.as_deref(), "isin")?.to_string();
    let sizing = parse_buy_sizing_input(args.amount.as_deref(), args.shares.as_deref())?;
    let prices = validate_order_price_flags(
        args.order_type,
        args.limit_price.as_deref(),
        args.stop_price.as_deref(),
    )?;
    let venue = normalize_venue_override(args.venue.as_deref());
    let order_type = order_type_label(args.order_type).to_string();

    Ok(Phase2Input {
        portfolio_id: normalize_portfolio_override(args.portfolio_id.as_deref())?,
        confirmation_id,
        acknowledge_appropriateness_warning: args.acknowledge_appropriateness_warning,
        isin,
        sizing,
        venue,
        order_type,
        limit_price: prices.limit_price,
        stop_price: prices.stop_price,
        limit_price_value: prices.limit_price_value,
        stop_price_value: prices.stop_price_value,
        trailing_stop: None,
    })
}

fn parse_phase2_input_sell(args: &crate::cli::BrokerTradeSellArgs) -> Result<Phase2Input> {
    let confirmation_id = required_flag_value(args.confirm.as_deref(), "--confirm")?.to_string();
    let isin = required_input_value(args.isin.as_deref(), "isin")?.to_string();
    let sizing = parse_sell_sizing_input(args.shares.as_deref())?;
    let prices = validate_order_price_flags(
        args.order_type,
        args.limit_price.as_deref(),
        args.stop_price.as_deref(),
    )?;
    let venue = normalize_venue_override(args.venue.as_deref());
    let order_type = order_type_label(args.order_type).to_string();

    Ok(Phase2Input {
        portfolio_id: normalize_portfolio_override(args.portfolio_id.as_deref())?,
        confirmation_id,
        acknowledge_appropriateness_warning: false,
        isin,
        sizing,
        venue,
        order_type,
        limit_price: prices.limit_price,
        stop_price: prices.stop_price,
        limit_price_value: prices.limit_price_value,
        stop_price_value: prices.stop_price_value,
        trailing_stop: parse_sell_trailing(args)?,
    })
}

fn parse_sell_trailing(args: &crate::cli::BrokerTradeSellArgs) -> Result<Option<TrailingStop>> {
    let trailing =
        TrailingStop::parse(args.trail_amount.as_deref(), args.trail_percent.as_deref())?;
    if (args.order_type == crate::cli::BrokerTradeOrderType::TrailingStop) != trailing.is_some() {
        bail!(
            "Trade input invalid: --order-type trailing-stop requires exactly one of --trail-amount or --trail-percent; other order types do not allow trailing distance"
        );
    }
    Ok(trailing)
}

fn parse_buy_sizing_input(
    amount_raw: Option<&str>,
    shares_raw: Option<&str>,
) -> Result<TradeSizingInput> {
    match (
        optional_trimmed_string(amount_raw),
        optional_trimmed_string(shares_raw),
    ) {
        (Some(amount), None) => Ok(TradeSizingInput::Amount(parse_positive_numeric_input(
            &amount, "amount",
        )?)),
        (None, Some(shares)) => {
            let normalized = normalize_decimal_str(&shares);
            if !normalized.contains('.') {
                return Ok(TradeSizingInput::WholeShares(
                    parse_positive_whole_shares_input(&shares, "shares")?,
                ));
            }
            let exact = TradeDecimal::parse(&normalized)?;
            exact.eix_quantity()?;
            Ok(TradeSizingInput::DecimalShares(
                parse_positive_numeric_input(&shares, "shares")?,
            ))
        }
        _ => bail!("Trade input invalid: buy requires exactly one of --amount or --shares"),
    }
}

fn parse_sell_sizing_input(shares_raw: Option<&str>) -> Result<TradeSizingInput> {
    let shares = required_input_value(shares_raw, "shares")?;
    Ok(TradeSizingInput::DecimalShares(
        parse_positive_numeric_input(shares, "shares")?,
    ))
}

fn parse_positive_numeric_input(raw: &str, field: &str) -> Result<ParsedNumericInput> {
    let raw = required_input_value(Some(raw), field)?.to_string();
    let (value, normalized) = parse_positive_decimal_from_str(&raw, field)?;
    Ok(ParsedNumericInput {
        raw,
        normalized,
        value,
    })
}

fn parse_positive_whole_shares_input(raw: &str, field: &str) -> Result<ParsedWholeSharesInput> {
    let raw = required_input_value(Some(raw), field)?.to_string();
    let normalized = normalize_decimal_str(&raw);
    let value = normalized.parse::<u64>().map_err(|_| {
        anyhow!(
            "Trade input invalid: field '{}' must be a positive whole number below 1000000000",
            field
        )
    })?;
    if value == 0 || value >= 1_000_000_000 {
        bail!(
            "Trade input invalid: field '{}' must be a positive whole number below 1000000000",
            field
        );
    }
    Ok(ParsedWholeSharesInput {
        raw,
        normalized,
        value,
    })
}

fn build_confirmation_phase1_input(
    side: &str,
    isin: &str,
    sizing: &TradeSizingInput,
    order_type: &str,
    prices: &ValidatedOrderPrices,
    venue: Option<&str>,
) -> ConfirmationPhase1Input {
    ConfirmationPhase1Input {
        portfolio_id: None,
        side: side.to_string(),
        isin: isin.to_string(),
        amount: sizing.amount_raw().map(ToString::to_string),
        shares: sizing.shares_raw().map(ToString::to_string),
        venue: normalize_venue_override(venue),
        order_type: order_type.to_string(),
        limit_price: prices.limit_price.clone(),
        stop_price: prices.stop_price.clone(),
        trailing_stop: None,
        initial_stop_price: None,
    }
}

fn build_trade_intent(input: TradeIntentBuildInput<'_>) -> Result<TradeIntent> {
    Ok(TradeIntent {
        side: input.side,
        isin: canonical_isin(input.isin, "isin")?,
        amount: input.sizing.amount_value(),
        amount_str: input.sizing.amount_normalized().map(ToString::to_string),
        shares: input.sizing.shares_value(),
        shares_str: input.sizing.shares_normalized().map(ToString::to_string),
        order_type: input.order_type.to_string(),
        limit_price: input.limit_price_value,
        stop_price: input.stop_price_value,
        limit_price_str: input.limit_price.clone(),
        stop_price_str: input.stop_price.clone(),
        venue_override: normalize_venue_override(input.venue),
        locale: TRADE_WARNING_LOCALE.to_string(),
        trailing_stop: None,
    })
}

fn ensure_appropriateness_warning_acknowledgement(
    phase2: &Phase2Input,
    stored: &TradeConfirmation,
) -> Result<()> {
    if stored.requires_appropriateness_warning_acknowledgement
        && !phase2.acknowledge_appropriateness_warning
    {
        bail!(
            "CONFIRMATION_APPROPRIATENESS_WARNING_ACK_REQUIRED: phase 1 requires acknowledgement of an appropriateness warning; rerun phase 2 with --acknowledge-appropriateness-warning"
        );
    }
    Ok(())
}

fn assert_phase2_matches_phase1_input(
    side: TradeSide,
    phase2: &Phase2Input,
    phase1: &ConfirmationPhase1Input,
) -> Result<()> {
    if phase2.portfolio_id != phase1.portfolio_id {
        bail!("CONFIRMATION_FIELDS_MISMATCH: --portfolio-id does not match phase 1 input");
    }
    if phase1.side != side_label(side) {
        bail!("CONFIRMATION_FIELDS_MISMATCH: --side does not match phase 1 input");
    }
    if phase2.isin != phase1.isin {
        bail!("CONFIRMATION_FIELDS_MISMATCH: --isin does not match phase 1 input");
    }
    if phase2.sizing.amount_raw().map(str::to_string) != phase1.amount {
        bail!("CONFIRMATION_FIELDS_MISMATCH: --amount does not match phase 1 input");
    }
    if phase2.sizing.shares_raw().map(str::to_string) != phase1.shares {
        bail!("CONFIRMATION_FIELDS_MISMATCH: --shares does not match phase 1 input");
    }
    if phase2.venue != phase1.venue {
        bail!("CONFIRMATION_FIELDS_MISMATCH: --venue does not match phase 1 input");
    }
    if phase2.order_type != phase1.order_type {
        bail!("CONFIRMATION_FIELDS_MISMATCH: --order-type does not match phase 1 input");
    }
    if phase2.limit_price != phase1.limit_price {
        bail!("CONFIRMATION_FIELDS_MISMATCH: --limit-price does not match phase 1 input");
    }
    if phase2.trailing_stop != phase1.trailing_stop {
        bail!("CONFIRMATION_FIELDS_MISMATCH: trailing distance does not match phase 1 input");
    }
    if phase2.stop_price != phase1.stop_price {
        bail!("CONFIRMATION_FIELDS_MISMATCH: --stop-price does not match phase 1 input");
    }
    Ok(())
}

fn prepare_trade(
    intent: &TradeIntent,
    portfolio_id: Option<&str>,
    config: &AppConfig,
    session_manager: &mut SessionManager,
) -> Result<PreparedTrade> {
    let mut intent = intent.clone();
    let dpop_options = crate::channel::current_dpop_runtime_options(config);
    let dpop_options = &dpop_options;
    let env = resolve_active_env(session_manager)?;
    let env_cfg = crate::channel::current_env_config();
    let loaded = load_active_session(session_manager, env, &env_cfg, dpop_options)?;
    let mut session = loaded.session;
    let access_context = loaded.access_context;
    let ids = resolve_broker_ids(
        session_manager,
        env,
        &env_cfg,
        &mut session,
        access_context,
        config,
        portfolio_id,
    )?;

    if portfolio_id.is_some() {
        crate::broker::portfolios::discover(
            session_manager,
            env,
            &env_cfg,
            &mut session,
            access_context,
            config,
            &ids.account_id,
        )?
        .ensure_supported(&ids.account_id, &ids.portfolio_id)?;
    }

    let tradability_variables =
        trade_tradability_variables(&ids.account_id, &ids.portfolio_id, &intent.isin)?;
    let tradability_raw: Box<RawValue> = execute_with_refresh_retry(
        session_manager,
        env,
        &env_cfg,
        &mut session,
        access_context,
        dpop_options,
        |token| {
            execute_graphql_typed(
                &env_cfg.graphql_url,
                token,
                TRADE_TRADABILITY_QUERY,
                &tradability_variables,
                Some("getTradingTradability"),
                access_context,
                dpop_options,
            )
        },
    )?;
    let tradability_response: Value = serde_json::from_str(tradability_raw.get())?;
    let mut tradability_gate = parse_tradability_gate(
        &tradability_response,
        intent.side,
        intent.venue_override.as_deref(),
    )?;
    if !tradability_gate.tradable {
        let reason = tradability_gate
            .selected_venue_unavailability_reason
            .as_deref()
            .unwrap_or("No reason provided by backend");
        bail!(ValidationFailure::new(
            format!(
                "TRADE_NOT_TRADABLE: {} trading is not available on venue '{}' (status={}): {}",
                side_label(intent.side),
                tradability_gate.selected_venue,
                tradability_gate.selected_venue_status,
                reason
            ),
            "The selected venue is unavailable for this trade"
        ));
    }

    if intent.side == TradeSide::Sell {
        tradability_gate.selected_venue_sellable = Some(sell_trade::selected_sellable(
            &tradability_raw,
            &tradability_gate.selected_venue,
        )?);
        resolve_sell_trade_shares(
            intent
                .shares
                .context("Trade input invalid: missing sell shares")?
                .as_f64(),
            intent.shares_str.as_deref(),
            &tradability_gate.selected_venue,
            tradability_gate.selected_venue_sellable.as_ref(),
            tradability_gate.partial_fractional_enabled,
        )?;
    }

    if intent.trailing_stop.is_some()
        && (intent.side.is_buy()
            || !matches!(tradability_gate.selected_venue.as_str(), "SEIX" | "MUNC"))
    {
        bail!(
            "Trade input invalid: trailing-stop SELL orders require EIX or gettex; select --venue EIX or --venue gettex"
        );
    }

    let mut compliance_decision = TradeComplianceDecision::not_required();
    let mut warning_json = Value::Null;
    let mut warning_version_for_order = None::<String>;
    let mut appropriateness_id_for_order = None::<String>;

    if intent.side.is_buy() {
        compliance_decision = evaluate_trade_compliance(
            &tradability_response,
            intent.side,
            tradability_gate.requires_appropriateness,
        )?;
        appropriateness_id_for_order = compliance_decision.submission_appropriateness_id.clone();

        if compliance_decision.questionnaire_required {
            let suitability_type = questionnaire_name_for_error(&compliance_decision);
            let status = compliance_decision.status.as_str();
            let reason = compliance_decision
                .questionnaire_reason
                .unwrap_or("unknown");
            bail!(
                "SUITABILITY_QUESTIONNAIRE_REQUIRED: complete the required {} questionnaire outside the CLI before trading (status={}, reason={})",
                suitability_type,
                status,
                reason,
            );
        }

        if matches!(
            compliance_decision.warning.kind,
            crate::trade::TradeWarningKind::LegacyAppropriatenessWarning
        ) {
            let warning_variables = trade_appropriateness_warning_variables(&intent.locale)?;
            let warning_response = execute_with_refresh_retry(
                session_manager,
                env,
                &env_cfg,
                &mut session,
                access_context,
                dpop_options,
                |token| {
                    execute_graphql(
                        &env_cfg.graphql_url,
                        token,
                        TRADE_APPROPRIATENESS_WARNING_QUERY,
                        &warning_variables,
                        Some("getBrokerAppropriatenessWarning"),
                        access_context,
                        dpop_options,
                    )
                },
            )?;
            let warning = parse_appropriateness_warning(&warning_response)?;
            warning_version_for_order = Some(warning.version.clone());
            warning_json = json!({
                "kind": compliance_decision.warning.kind.as_str(),
                "title": Value::Null,
                "body": warning.prompt_text,
                "locale": warning.locale,
                "version": warning.version,
                "acknowledgement_text": warning.acknowledgement_text,
            });
        } else if !matches!(
            compliance_decision.warning.kind,
            crate::trade::TradeWarningKind::None
        ) {
            warning_json = build_warning_payload(&compliance_decision);
        }
    }

    let quote_variables = trade_security_tick_variables(
        &ids.account_id,
        &ids.portfolio_id,
        &intent.isin,
        &tradability_gate.selected_venue,
    )?;
    let quote_response = execute_with_refresh_retry(
        session_manager,
        env,
        &env_cfg,
        &mut session,
        access_context,
        dpop_options,
        |token| {
            execute_graphql_typed::<Box<RawValue>, _>(
                &env_cfg.graphql_url,
                token,
                TRADE_SECURITY_TICK_QUERY,
                &quote_variables,
                Some("getSecurityTick"),
                access_context,
                dpop_options,
            )
        },
    )?;
    let quote_response = numeric::quote_response(&quote_response)?;
    let quote = parse_security_tick(&quote_response)?;
    if quote.is_outdated {
        bail!(
            "EX_ANTE_COST_UNAVAILABLE: security quote is outdated, cannot continue with ex-ante disclosure"
        );
    }
    if let Some(trailing) = &intent.trailing_stop {
        if matches!(trailing, TrailingStop::Amount(_)) && quote.currency != "EUR" {
            bail!("Trade input invalid: --trail-amount requires an EUR quote");
        }
        let bid = quote.bid_price.ok_or_else(|| {
            anyhow!("Trade input invalid: trailing-stop requires a positive bid price")
        })?;
        let stop = match intent.stop_price {
            Some(stop) => {
                trailing.validate_distance(bid)?;
                stop
            }
            None => trailing.initial_stop(bid)?,
        };
        if !stop.is_finite() || stop <= 0.0 || stop >= bid {
            bail!(
                "CONFIRMATION_FIELDS_MISMATCH: approved initial stop is no longer below the bid price; rerun phase 1"
            );
        }
        intent.stop_price = Some(stop);
        intent.stop_price_str = Some(stop.to_string());
    }
    let issuer_document_links =
        parse_security_issuer_document_links(&quote_response, &intent.locale)?;
    let calculation = calculate_trade_quantities(&intent, &quote, &tradability_gate)?;
    validate_fractional_buy_minimum(&intent, &calculation, &tradability_gate, &quote_response)?;

    let ex_ante_variables = trade_single_ex_ante_variables(SingleExAnteFields {
        person_id: &ids.account_id,
        portfolio_id: &ids.portfolio_id,
        isin: &intent.isin,
        side: intent.side,
        estimated_order_volume: calculation.estimated_order_volume,
        estimated_order_volume_exact: calculation.estimated_order_volume_exact,
        number_of_shares: calculation.number_of_shares,
        venue: &tradability_gate.selected_venue,
        is_whole_position_sold: calculation.is_whole_position_sold,
    })?;
    let ex_ante_variables = sell_trade::cost_variables(
        ex_ante_variables,
        (intent.side == TradeSide::Sell).then_some(calculation.number_of_shares_str.as_str()),
    )?;
    let ex_ante_response = execute_with_refresh_retry(
        session_manager,
        env,
        &env_cfg,
        &mut session,
        access_context,
        dpop_options,
        |token| {
            execute_graphql(
                &env_cfg.graphql_url,
                token,
                TRADE_SINGLE_EX_ANTE_COSTS_QUERY,
                &ex_ante_variables,
                Some("getSingleTradeExAnteCost"),
                access_context,
                dpop_options,
            )
        },
    )?;
    let ex_ante_costs = extract_single_trade_ex_ante_costs(&ex_ante_response)?;
    let quote_mid_price = canonical_decimal_from_f64(quote.mid_price);
    let quote_ask_price = quote.ask_price.map(canonical_decimal_from_f64);
    let quote_bid_price = quote.bid_price.map(canonical_decimal_from_f64);
    let sizing_price_formatted = canonical_decimal_from_f64(calculation.sizing_price_value);
    let estimate_price_formatted = canonical_decimal_from_f64(calculation.estimate_price_value);
    let selected_venue_label = display_venue_label(&tradability_gate.selected_venue);

    let confirmation_fields = ConfirmationFields {
        isin: intent.isin.clone(),
        amount: intent.amount_str.clone(),
        currency: canonical_required_upper(&quote.currency, "currency")?,
        venue: canonical_required_upper(&tradability_gate.selected_venue, "venue")?,
        shares: calculation.number_of_shares_str.clone(),
        entry_total: canonical_cost_from_json(ex_ante_costs.pointer("/entryCosts/total/amount")),
        ongoing_total: canonical_cost_from_json(
            ex_ante_costs.pointer("/ongoingCosts/total/amount"),
        ),
        exit_total: canonical_cost_from_json(ex_ante_costs.pointer("/exitCosts/total/amount")),
        five_years_total: canonical_cost_from_json(ex_ante_costs.pointer("/fiveYearsCosts/amount")),
    };

    let snapshot_payload = json!({
        "env": env.as_str(),
        "account_id": &ids.account_id,
        "portfolio_id": &ids.portfolio_id,
        "intent": {
            "side": side_label(intent.side),
            "isin": &intent.isin,
            "amount": &intent.amount_str,
            "shares": &intent.shares_str,
            "order_type": &intent.order_type,
            "limit_price": &intent.limit_price_str,
            "stop_price": &intent.stop_price_str,
            "trailing_stop": &intent.trailing_stop,
            "venue_override": &intent.venue_override,
            "locale": &intent.locale,
        },
        "market_quote": {
            "mid_price": &quote_mid_price,
            "ask_price": &quote_ask_price,
            "bid_price": &quote_bid_price,
            "currency": &confirmation_fields.currency,
            "is_outdated": quote.is_outdated,
            "timestamp_utc": &quote.timestamp_utc,
        },
        "calculation": {
            "sizing_price_basis": calculation.sizing_price_basis,
            "sizing_price": &sizing_price_formatted,
            "estimate_price_basis": calculation.estimate_price_basis,
            "estimate_price": &estimate_price_formatted,
            "shares": &calculation.number_of_shares_str,
            "estimated_order_volume_raw": format_order_volume(calculation.estimated_order_volume_exact, calculation.estimated_order_volume_raw),
            "estimated_order_volume": format_order_volume(calculation.estimated_order_volume_exact, calculation.estimated_order_volume),
            "exact_fractional_notional": calculation.estimated_order_volume_exact.is_some(),
            "is_whole_position_sold": calculation.is_whole_position_sold,
        },
        "tradability": {
            "status": &tradability_gate.status,
            "selected_venue": &tradability_gate.selected_venue,
            "selected_venue_status": &tradability_gate.selected_venue_status,
            "selected_venue_unavailability_reason": &tradability_gate.selected_venue_unavailability_reason,
            "requires_appropriateness": tradability_gate.requires_appropriateness,
            "tradable": tradability_gate.tradable,
        },
        "suitability": build_suitability_payload(&compliance_decision),
        "warning": &warning_json,
        "warning_version": &warning_version_for_order,
        "ex_ante_costs": &ex_ante_costs,
        "confirmation_fields": &confirmation_fields,
    });
    let intent_checksum = checksum_for_payload(&intent_checksum_payload(IntentChecksumInput {
        env,
        account_id: &ids.account_id,
        portfolio_id: &ids.portfolio_id,
        side: side_label(intent.side),
        order_type: &intent.order_type,
        isin: &intent.isin,
        amount: intent.amount_str.as_deref(),
        shares: intent.shares_str.as_deref(),
        limit_price: intent.limit_price_str.as_deref(),
        stop_price: intent.stop_price_str.as_deref(),
        venue_override: intent.venue_override.as_deref(),
        trailing_stop: intent.trailing_stop.as_ref(),
    }));

    Ok(PreparedTrade {
        env,
        account_id: ids.account_id,
        portfolio_id: ids.portfolio_id,
        account_source: ids.account_source,
        portfolio_source: ids.portfolio_source,
        intent: intent.clone(),
        tradability_gate,
        compliance_decision,
        warning_json,
        warning_version_for_order,
        appropriateness_id_for_order,
        quote_mid_price_value: quote.mid_price,
        quote_ask_price_value: quote.ask_price,
        quote_bid_price_value: quote.bid_price,
        quote_mid_price,
        quote_ask_price,
        quote_bid_price,
        quote_currency: quote.currency,
        quote_timestamp_utc: quote.timestamp_utc,
        selected_venue_label,
        primary_kid_url: issuer_document_links.primary_kid_url,
        secondary_kid_url: issuer_document_links.secondary_kid_url,
        sizing_price_basis: calculation.sizing_price_basis,
        sizing_price: sizing_price_formatted,
        estimate_price_basis: calculation.estimate_price_basis,
        estimate_price: estimate_price_formatted,
        number_of_shares: calculation.number_of_shares,
        number_of_shares_str: calculation.number_of_shares_str,
        is_whole_position_sold: calculation.is_whole_position_sold,
        estimated_order_volume_raw: calculation.estimated_order_volume_raw,
        estimated_order_volume: calculation.estimated_order_volume,
        estimated_order_volume_exact: calculation.estimated_order_volume_exact,
        ex_ante_costs,
        confirmation_fields,
        snapshot_payload,
        intent_checksum,
    })
}

fn calculate_trade_quantities(
    intent: &TradeIntent,
    quote: &SecurityTick,
    tradability_gate: &TradeTradabilityGate,
) -> Result<TradeCalculation> {
    let sizing_price = trade_side_quote_price(intent.side, quote)?;
    let estimate_price = trade_estimated_order_price(
        intent.side,
        &intent.order_type,
        intent.limit_price,
        intent.stop_price,
        quote,
    )?;

    let (number_of_shares, number_of_shares_str, is_whole_position_sold) = match intent.side {
        TradeSide::Buy => {
            if intent.amount.is_some() {
                let amount_str = intent.amount_str.as_deref().unwrap_or(VALUE_NA);
                let shares_u64 = Decimal::parse(amount_str, 2, "amount")?
                    .whole_shares(Decimal::from_f64(sizing_price.price, 10, "askPrice")?)?;
                if shares_u64 == 0 {
                    bail!(
                        "ORDER_SIZE_BELOW_ONE_SHARE: amount {} {} is below one share at current {} {}\n{}",
                        amount_str,
                        quote.currency,
                        pricing_basis_display_name(sizing_price.basis),
                        canonical_decimal_from_f64(sizing_price.price),
                        crate::trade::ORDER_SIZE_BELOW_ONE_SHARE_RECOVERY
                    );
                }
                (
                    NumberOfShares::Whole(shares_u64),
                    shares_u64.to_string(),
                    false,
                )
            } else {
                let shares = intent.shares.ok_or_else(|| {
                    anyhow!(
                        "Trade input invalid: exactly one of 'amount' or 'shares' must be present for buy flow"
                    )
                })?;
                match shares {
                    NumberOfShares::Whole(value) => (
                        NumberOfShares::Whole(value),
                        intent
                            .shares_str
                            .clone()
                            .unwrap_or_else(|| value.to_string()),
                        false,
                    ),
                    NumberOfShares::Decimal(_) | NumberOfShares::Exact(_) => {
                        let quantity = normalize_eix_fractional_quantity(intent, tradability_gate)?;
                        (NumberOfShares::Exact(quantity), quantity.to_string(), false)
                    }
                }
            }
        }
        TradeSide::Sell => {
            let shares = intent.shares.ok_or_else(|| {
                anyhow!("Trade input invalid: field 'shares' must be present for sell flow")
            })?;
            let shares = match shares {
                NumberOfShares::Decimal(value) => value,
                NumberOfShares::Exact(value) => value.as_f64(),
                NumberOfShares::Whole(_) => {
                    bail!("Trade input invalid: sell flow requires decimal share quantity")
                }
            };
            let resolved = resolve_sell_trade_shares(
                shares,
                intent.shares_str.as_deref(),
                &tradability_gate.selected_venue,
                tradability_gate.selected_venue_sellable.as_ref(),
                tradability_gate.partial_fractional_enabled,
            )?;
            let requested = SellQuantity::parse(
                intent
                    .shares_str
                    .as_deref()
                    .ok_or_else(|| anyhow!("Trade input invalid: missing shares"))?,
            )?;
            // Eligibility fallback retains backend validation within the common
            // submission bounds. Inventory comparisons remain lossless.
            let fractional_quantity = if tradability_gate.selected_venue == "SEIX"
                && tradability_gate.partial_fractional_enabled == Some(true)
                && tradability_gate.fractional.instrument_eligible
                && requested.is_fractional()
            {
                Some(TradeDecimal::parse(&requested.to_string())?.eix_quantity()?)
            } else {
                None
            };
            match fractional_quantity {
                Some(quantity) => (
                    NumberOfShares::Exact(quantity),
                    quantity.to_string(),
                    resolved.2,
                ),
                None => resolved,
            }
        }
    };

    let quantity = Decimal::parse(&number_of_shares_str, 6, "shares")?;
    let price = Decimal::from_f64(estimate_price.price, 10, "estimate_price")?;
    let estimated_order_volume_exact = match number_of_shares {
        NumberOfShares::Exact(_) => Some(quantity.exact_notional(price)?),
        _ => None,
    };
    let (estimated_order_volume_raw, estimated_order_volume) = match estimated_order_volume_exact {
        Some(exact) => (exact.as_f64(), exact.as_f64()),
        None => quantity.notional(price)?,
    };
    Ok(TradeCalculation {
        sizing_price_basis: sizing_price.basis,
        sizing_price_value: sizing_price.price,
        estimate_price_basis: estimate_price.basis,
        estimate_price_value: estimate_price.price,
        number_of_shares,
        number_of_shares_str,
        is_whole_position_sold,
        estimated_order_volume_raw,
        estimated_order_volume,
        estimated_order_volume_exact,
    })
}

fn normalize_eix_fractional_quantity(
    intent: &TradeIntent,
    gate: &TradeTradabilityGate,
) -> Result<TradeDecimal> {
    if gate.selected_venue != "SEIX"
        || gate.partial_fractional_enabled != Some(true)
        || !gate.fractional.instrument_eligible
    {
        bail!(
            "FRACTIONAL_TRADING_UNAVAILABLE: fractional orders require EIX and explicit portfolio and instrument eligibility; no venue is selected automatically to enable them"
        );
    }
    let raw = intent
        .shares_str
        .as_deref()
        .ok_or_else(|| anyhow!("Trade input invalid: missing fractional shares"))?;
    TradeDecimal::parse(raw)?.eix_quantity()
}

fn validate_fractional_buy_minimum(
    intent: &TradeIntent,
    calculation: &TradeCalculation,
    gate: &TradeTradabilityGate,
    quote_response: &Value,
) -> Result<()> {
    // BUY uses Exact only for fractional input; never round it into minimum eligibility.
    let NumberOfShares::Exact(quantity) = calculation.number_of_shares else {
        return Ok(());
    };
    if intent.side != TradeSide::Buy {
        return Ok(());
    }
    let minimum = gate.fractional.min_buy_amount.ok_or_else(|| {
        anyhow!("FRACTIONAL_TRADING_UNAVAILABLE: missing valid fractional BUY minimum")
    })?;
    let tick = quote_response
        .pointer("/account/brokerPortfolio/security/quoteTick")
        .ok_or_else(|| anyhow!("Trade response invalid: missing exact quote"))?;
    if tick.get("currency").and_then(Value::as_str) != Some("EUR") {
        bail!("FRACTIONAL_TRADING_UNAVAILABLE: fractional BUY minimum requires an EUR quote");
    }
    // Reproduce the pricing policy using exact operands, before float conversion.
    let mut price = TradeDecimal::from_json(
        tick.get("askPrice")
            .ok_or_else(|| anyhow!("Trade response invalid: missing askPrice"))?,
    )?;
    if matches!(intent.order_type.as_str(), "stop" | "stop-limit") {
        let stop = exact_validated_numeric_input(
            intent
                .stop_price_str
                .as_deref()
                .ok_or_else(|| anyhow!("Trade input invalid: missing stop price"))?,
        )?;
        price = price.max(stop);
    }
    if matches!(intent.order_type.as_str(), "limit" | "stop-limit") {
        let limit = exact_validated_numeric_input(
            intent
                .limit_price_str
                .as_deref()
                .ok_or_else(|| anyhow!("Trade input invalid: missing limit price"))?,
        )?;
        price = price.min(limit);
    }
    if quantity.checked_mul(price)? < minimum {
        bail!("Trade input invalid: fractional BUY order value must be at least {minimum} EUR");
    }
    Ok(())
}

fn exact_validated_numeric_input(raw: &str) -> Result<TradeDecimal> {
    let normalized = if let Some((mantissa, exponent)) = raw.split_once(['e', 'E']) {
        format!("{}e{exponent}", normalize_decimal_str(mantissa))
    } else {
        normalize_decimal_str(raw)
    };
    TradeDecimal::from_json(&Value::String(normalized))
}

fn pricing_basis_display_name(basis: &str) -> &'static str {
    match basis {
        "ask_price" => "askPrice",
        "bid_price" => "bidPrice",
        "limit_price" => "limitPrice",
        "stop_price" => "stopPrice",
        _ => "price",
    }
}

fn build_placement_variables(prepared: &PreparedTrade) -> Result<Box<RawValue>> {
    let place_order_variables = trade_place_order_variables(PlaceOrderFields {
        side: prepared.intent.side,
        portfolio_id: &prepared.portfolio_id,
        isin: &prepared.intent.isin,
        number_of_shares: prepared.number_of_shares,
        currency: &prepared.quote_currency,
        venue: &prepared.confirmation_fields.venue,
        limit_price: prepared.intent.limit_price,
        stop_price: prepared.intent.stop_price,
        appropriateness_id: prepared.appropriateness_id_for_order.as_deref(),
        acknowledged_warning_version: prepared.warning_version_for_order.as_deref(),
        fill_forecast_id: None,
        displayed_fill_probability: None,
        trailing_stop: prepared.intent.trailing_stop.as_ref(),
    })?;
    sell_trade::order_variables(
        place_order_variables,
        (prepared.intent.side == TradeSide::Sell).then_some(prepared.number_of_shares_str.as_str()),
    )
}

fn required_flag_value<'a>(value: Option<&'a str>, flag: &str) -> Result<&'a str> {
    value
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .ok_or_else(|| anyhow!("CONFIRMATION_REQUIRED: missing required flag {}", flag))
}

fn optional_trimmed_string(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(ToString::to_string)
}

fn side_label(side: TradeSide) -> &'static str {
    match side {
        TradeSide::Buy => ORDER_SIDE_BUY,
        TradeSide::Sell => ORDER_SIDE_SELL,
    }
}

fn display_venue_label(selected_venue: &str) -> String {
    display_venue_label_from_module(selected_venue)
}

fn resolve_sell_trade_shares(
    requested_shares: f64,
    requested_shares_str: Option<&str>,
    selected_venue: &str,
    selected_venue_sellable: Option<&SellQuantity>,
    partial_fractional_enabled: Option<bool>,
) -> Result<(NumberOfShares, String, bool)> {
    let requested = requested_shares_str
        .map(ToString::to_string)
        .unwrap_or_else(|| requested_shares.to_string());
    let whole = sell_trade::resolve_sell_quantity(
        &requested,
        selected_venue,
        selected_venue_sellable,
        partial_fractional_enabled,
    )?;
    Ok((
        NumberOfShares::Decimal(requested_shares),
        requested_shares_str
            .map(ToString::to_string)
            .unwrap_or_else(|| canonical_decimal_from_f64(requested_shares)),
        whole,
    ))
}

fn validate_order_price_flags(
    order_type: crate::cli::BrokerTradeOrderType,
    limit_price_raw: Option<&str>,
    stop_price_raw: Option<&str>,
) -> Result<ValidatedOrderPrices> {
    let limit_price = optional_trimmed_string(limit_price_raw);
    let stop_price = optional_trimmed_string(stop_price_raw);

    match order_type {
        crate::cli::BrokerTradeOrderType::Market
        | crate::cli::BrokerTradeOrderType::TrailingStop => {
            if limit_price.is_some() || stop_price.is_some() {
                bail!(
                    "Trade input invalid: --order-type {} does not allow --limit-price or --stop-price",
                    order_type_label(order_type)
                );
            }
        }
        crate::cli::BrokerTradeOrderType::Limit => {
            if limit_price.is_none() {
                bail!("Trade input invalid: --limit-price is required for --order-type limit");
            }
            if stop_price.is_some() {
                bail!("Trade input invalid: --order-type limit does not allow --stop-price");
            }
        }
        crate::cli::BrokerTradeOrderType::Stop => {
            if stop_price.is_none() {
                bail!("Trade input invalid: --stop-price is required for --order-type stop");
            }
            if limit_price.is_some() {
                bail!("Trade input invalid: --order-type stop does not allow --limit-price");
            }
        }
        crate::cli::BrokerTradeOrderType::StopLimit => {
            if limit_price.is_none() {
                bail!("Trade input invalid: --limit-price is required for --order-type stop-limit");
            }
            if stop_price.is_none() {
                bail!("Trade input invalid: --stop-price is required for --order-type stop-limit");
            }
        }
    }

    let limit_price_value = match limit_price.as_deref() {
        Some(value) => Some(parse_positive_decimal_from_str(value, "limit_price")?.0),
        None => None,
    };
    let stop_price_value = match stop_price.as_deref() {
        Some(value) => Some(parse_positive_decimal_from_str(value, "stop_price")?.0),
        None => None,
    };

    Ok(ValidatedOrderPrices {
        limit_price,
        stop_price,
        limit_price_value,
        stop_price_value,
    })
}

fn order_type_label(order_type: crate::cli::BrokerTradeOrderType) -> &'static str {
    match order_type {
        crate::cli::BrokerTradeOrderType::Market => ORDER_TYPE_MARKET,
        crate::cli::BrokerTradeOrderType::Limit => ORDER_TYPE_LIMIT,
        crate::cli::BrokerTradeOrderType::Stop => ORDER_TYPE_STOP,
        crate::cli::BrokerTradeOrderType::StopLimit => ORDER_TYPE_STOP_LIMIT,
        crate::cli::BrokerTradeOrderType::TrailingStop => ORDER_TYPE_TRAILING_STOP,
    }
}

fn required_input_value<'a>(value: Option<&'a str>, field: &str) -> Result<&'a str> {
    value
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .ok_or_else(|| {
            anyhow!(
                "Trade input invalid: field '{}' must be a non-empty string",
                field
            )
        })
}

fn canonical_isin(value: &str, field: &str) -> Result<String> {
    let normalized = value.trim().to_uppercase();
    if normalized.is_empty() {
        return Err(anyhow!(
            "Trade input invalid: field '{}' must be a non-empty string",
            field
        ));
    }
    Ok(normalized)
}

fn canonical_required_upper(value: &str, field: &str) -> Result<String> {
    let normalized = value.trim().to_uppercase();
    if normalized.is_empty() {
        return Err(anyhow!(
            "Trade input invalid: field '{}' must be a non-empty string",
            field
        ));
    }
    Ok(normalized)
}

fn parse_positive_decimal_from_str(raw: &str, field: &str) -> Result<(f64, String)> {
    let normalized = normalize_decimal_str(raw);
    let places = match field {
        "amount" => 2,
        "shares" => 6,
        _ => 4,
    };
    let parsed = Decimal::parse(&normalized, places, field)?.as_f64();
    Ok((parsed, normalized))
}

pub(crate) fn canonical_decimal_from_f64(value: f64) -> String {
    SellQuantity::parse(&value.to_string())
        .map(|v| v.to_string())
        .unwrap_or_else(|_| value.to_string())
}

pub(crate) fn format_order_volume(exact: Option<TradeDecimal>, legacy: f64) -> String {
    exact
        .map(|value| value.to_string())
        .unwrap_or_else(|| canonical_decimal_from_f64(legacy))
}

fn check_prepared_order_volume(
    policy: &TradeControlsPolicy,
    prepared: &PreparedTrade,
) -> Result<()> {
    match prepared.estimated_order_volume_exact {
        Some(value) => policy.check_exact_order_volume(value),
        None => policy.check_estimated_order_volume(prepared.estimated_order_volume),
    }
}

fn canonical_cost_value(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return VALUE_NA.to_string();
    }
    if trimmed.eq_ignore_ascii_case(VALUE_NA) {
        return VALUE_NA.to_string();
    }
    if trimmed.contains(['e', 'E']) {
        return normalize_numeric_decimal(trimmed).unwrap_or_else(|| trimmed.to_string());
    }
    normalize_decimal_str(trimmed)
}

fn canonical_cost_from_json(value: Option<&Value>) -> String {
    match value {
        Some(Value::String(s)) => canonical_cost_value(s),
        Some(Value::Number(n)) => canonical_cost_value(&n.to_string()),
        Some(Value::Null) | None => VALUE_NA.to_string(),
        Some(other) => canonical_cost_value(&other.to_string()),
    }
}

struct IntentChecksumInput<'a> {
    trailing_stop: Option<&'a TrailingStop>,
    env: TargetEnv,
    account_id: &'a str,
    portfolio_id: &'a str,
    side: &'a str,
    order_type: &'a str,
    isin: &'a str,
    amount: Option<&'a str>,
    shares: Option<&'a str>,
    limit_price: Option<&'a str>,
    stop_price: Option<&'a str>,
    venue_override: Option<&'a str>,
}

fn intent_checksum_payload(input: IntentChecksumInput<'_>) -> Value {
    json!({
        "version": "intent_v1",
        "env": input.env.as_str(),
        "account_id": input.account_id,
        "portfolio_id": input.portfolio_id,
        "side": input.side,
        "order_type": input.order_type,
        "isin": input.isin,
        "amount": input.amount,
        "shares": input.shares,
        "limit_price": input.limit_price,
        "stop_price": input.stop_price,
        "trailing_stop": input.trailing_stop,
        "venue_override": input.venue_override,
    })
}

fn build_result_payload(prepared: &PreparedTrade, order_submission: Option<Value>) -> Value {
    build_result_payload_from_module(prepared, order_submission)
}

fn build_warning_payload(decision: &TradeComplianceDecision) -> Value {
    if matches!(decision.warning.kind, crate::trade::TradeWarningKind::None) {
        return Value::Null;
    }

    json!({
        "kind": decision.warning.kind.as_str(),
        "title": decision.warning.title,
        "body": decision.warning.body,
        "locale": decision.warning.locale,
        "version": decision.warning.version_for_order,
        "acknowledgement_text": decision.warning.acknowledgement_text,
    })
}

fn questionnaire_name_for_error(decision: &TradeComplianceDecision) -> &'static str {
    match decision.source_kind {
        crate::trade::TradeComplianceSourceKind::LegacyAppropriatenessFallback => "appropriateness",
        _ => decision
            .suitability_type
            .map(|kind| kind.as_str())
            .unwrap_or("UNKNOWN"),
    }
}

fn phase1_requires_appropriateness_warning_acknowledgement(prepared: &PreparedTrade) -> bool {
    prepared.intent.side.is_buy()
        && prepared
            .compliance_decision
            .requires_appropriateness_warning_acknowledgement
}

fn phase1_required_json_paths(side: TradeSide) -> Vec<&'static str> {
    phase1_required_json_paths_from_module(side)
}

fn presentation_section_order_keys(side: TradeSide) -> Vec<&'static str> {
    presentation_section_order_keys_from_module(side)
}

fn build_phase1_presentation(result: &Value, confirmation: &Value) -> Result<Value> {
    build_phase1_presentation_from_module(result, confirmation)
}

fn presentation_required_paths_from_presentation(presentation: &Value) -> Result<Value> {
    match presentation.get("required_leaf_paths") {
        Some(Value::Array(values)) if values.iter().all(Value::is_string) => {
            Ok(Value::Array(values.clone()))
        }
        Some(Value::Array(_)) => {
            bail!("presentation.required_leaf_paths must contain only string paths")
        }
        Some(_) => bail!("presentation.required_leaf_paths must be an array"),
        None => bail!("presentation.required_leaf_paths is missing from presentation"),
    }
}

pub(crate) fn render_trade_buy_text(payload: &Value) -> Vec<String> {
    render_trade_buy_text_from_module(payload)
}

pub(crate) fn render_trade_sell_text(payload: &Value) -> Vec<String> {
    render_trade_sell_text_from_module(payload)
}

pub(crate) fn render_trade_cancel_text(payload: &Value) -> Vec<String> {
    let order_id = payload
        .pointer("/result/order_id")
        .and_then(Value::as_str)
        .unwrap_or(VALUE_NA);

    vec![
        "Cancellation requested.".to_string(),
        format!("order_id: {order_id}"),
    ]
}

fn current_epoch_seconds() -> i64 {
    let duration = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    i64::try_from(duration.as_secs()).unwrap_or(i64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::{LoginSource, Session, StoredSession};
    use crate::trade_presentation::{
        BUY_EX_ANTE_COSTS_NOTICE, CLIENT_DOCUMENTS_URL, MARKET_DATA_NOTICE,
        PRESENTATION_MAPPING_INCOMPLETE, build_buy_regulatory_disclosures,
        build_sell_regulatory_disclosures, phase1_presentation_sections,
    };
    use mockito::{Matcher, Server};

    use crate::trade_venue::{
        VENUE_LABEL_GETTEX, VENUE_LABEL_SEIX, VENUE_LABEL_XETRA, VENUE_MUNC, VENUE_SEIX,
    };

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

    struct TestChannelGuard {
        _override: crate::channel::TestEnvConfigOverrideGuard,
        _lock: std::sync::MutexGuard<'static, ()>,
    }

    impl TestChannelGuard {
        fn for_server(server: &Server) -> Self {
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

    fn sample_stored_session(env: crate::config::TargetEnv) -> StoredSession {
        StoredSession {
            env,
            session: sample_session(),
            dpop_jwk_thumbprint: Some(current_runtime_dpop_thumbprint()),
            mode: None,
            refresh_recovery_pending: false,
        }
    }

    fn sample_config() -> AppConfig {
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

    fn expected_authorization_header() -> &'static str {
        "DPoP test-token"
    }

    fn graphql_variables_matcher(operation: &str, variables: Value) -> Matcher {
        Matcher::AllOf(vec![
            Matcher::Regex(operation.to_string()),
            Matcher::PartialJson(json!({"variables": variables})),
        ])
    }

    fn ensure_runtime_dpop_key(config: &AppConfig) {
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

    fn trade_preparation_tradability_response(selected_venue: &str) -> String {
        json!({
            "data": {
                "account": {
                    "id": "person-1",
                    "brokerPortfolio": {
                        "id": "portfolio-1",
                        "appropriatenessInfo": null,
                        "suitabilityStatuses": [],
                        "featureFlags": {"knockoutWarnings": false},
                        "security": {
                            "id": "DE0007100000",
                            "requiredSuitability": null,
                            "buyTradabilityForTrading": {
                                "id": "buy-tradability",
                                "tradabilityStatus": "TRADABLE_WITHOUT_APPROPRIATENESS",
                                "venues": [
                                    {
                                        "venue": "MUNC",
                                        "tradabilityStatus": "TRADABLE_WITHOUT_APPROPRIATENESS",
                                        "unavailabilityReason": null
                                    },
                                    {
                                        "venue": "XETR",
                                        "tradabilityStatus": "TRADABLE_WITHOUT_APPROPRIATENESS",
                                        "unavailabilityReason": null
                                    },
                                    {
                                        "venue": "SEIX",
                                        "tradabilityStatus": "TRADABLE_WITHOUT_APPROPRIATENESS",
                                        "unavailabilityReason": null
                                    }
                                ],
                                "primaryVenue": {
                                    "venue": selected_venue,
                                    "status": "TRADABLE_WITHOUT_APPROPRIATENESS"
                                }
                            },
                            "sellTradabilityForTrading": {
                                "id": "sell-tradability",
                                "tradabilityStatus": "TRADABLE_WITHOUT_APPROPRIATENESS",
                                "venues": [
                                    {
                                        "venue": "MUNC",
                                        "tradabilityStatus": "TRADABLE_WITHOUT_APPROPRIATENESS",
                                        "unavailabilityReason": null
                                    },
                                    {
                                        "venue": "XETR",
                                        "tradabilityStatus": "TRADABLE_WITHOUT_APPROPRIATENESS",
                                        "unavailabilityReason": null
                                    },
                                    {
                                        "venue": "SEIX",
                                        "tradabilityStatus": "TRADABLE_WITHOUT_APPROPRIATENESS",
                                        "unavailabilityReason": null
                                    }
                                ],
                                "primaryVenue": {
                                    "venue": selected_venue,
                                    "status": "TRADABLE_WITHOUT_APPROPRIATENESS"
                                }
                            },
                            "inventory": {
                                "position": {
                                    "sellableByVenue": [
                                        {"venue": "MUNC", "sellable": 10.0},
                                        {"venue": "XETR", "sellable": 10.0},
                                        {"venue": "SEIX", "sellable": 10.0}
                                    ]
                                }
                            }
                        }
                    }
                }
            }
        })
        .to_string()
    }

    fn trade_preparation_tick_response(mid_price: f64) -> String {
        json!({
            "data": {
                "account": {
                    "id": "person-1",
                    "brokerPortfolio": {
                        "id": "portfolio-1",
                        "security": {
                            "id": "DE0007100000",
                            "isin": "DE0007100000",
                            "quoteTick": {
                                "venue": "MUNC",
                                "askPrice": mid_price + 1.0,
                                "bidPrice": mid_price - 1.0,
                                "midPrice": mid_price,
                                "currency": "EUR",
                                "isOutdated": false,
                                "timestampUtc": {"time": "2026-09-28T12:00:00Z"}
                            },
                            "issuerLinks": {"kidLinks": []}
                        }
                    }
                }
            }
        })
        .to_string()
    }

    fn eix_tradability_response() -> Value {
        let mut response: Value =
            serde_json::from_str(&trade_preparation_tradability_response("SEIX")).unwrap();
        let portfolio = &mut response["data"]["account"]["brokerPortfolio"];
        portfolio["featureFlags"]["fractionalOrderQuantity"] = json!(true);
        let security = &mut portfolio["security"];
        security["featuresByVenue"] = json!([{"venue": "SEIX", "features": {
            "isFractionalTradingEligible": true, "minBuySingleOrderAmount": 1
        }}]);
        for field in ["buyTradabilityForTrading", "sellTradabilityForTrading"] {
            security[field]["venues"] = json!([{
                "venue": "SEIX", "tradabilityStatus": "TRADABLE_WITHOUT_APPROPRIATENESS"
            }]);
        }
        security["inventory"]["position"]["sellableByVenue"] =
            json!([{"venue": "SEIX", "sellable": 10}]);
        response
    }

    fn fractional_calculation_fixture(
        side: TradeSide,
        shares: &str,
    ) -> (TradeIntent, SecurityTick, TradeTradabilityGate, Value) {
        let mut intent = trade_intent_for_preparation_test(side, Some("eix"));
        intent.amount = None;
        intent.amount_str = None;
        intent.shares = Some(NumberOfShares::Decimal(shares.parse().unwrap()));
        intent.shares_str = Some(shares.into());
        let response = eix_tradability_response();
        let gate = parse_tradability_gate(&response["data"], side, Some("SEIX")).unwrap();
        let quote: Value = serde_json::from_str(&trade_preparation_tick_response(10.0)).unwrap();
        let tick = parse_security_tick(&quote["data"]).unwrap();
        (intent, tick, gate, quote["data"].clone())
    }

    #[test]
    fn eix_fractional_eligibility_fails_closed_for_missing_malformed_or_ambiguous_flags() {
        for invalid in [Value::Null, json!(false), json!("true"), json!(1)] {
            for location in [
                "/data/account/brokerPortfolio/featureFlags/fractionalOrderQuantity",
                "/data/account/brokerPortfolio/security/featuresByVenue/0/features/isFractionalTradingEligible",
            ] {
                let mut response = eix_tradability_response();
                *response.pointer_mut(location).unwrap() = invalid.clone();
                let gate = parse_tradability_gate(&response["data"], TradeSide::Buy, Some("SEIX"))
                    .unwrap();
                let (intent, quote, _, _) = fractional_calculation_fixture(TradeSide::Buy, "1.2");
                assert!(
                    calculate_trade_quantities(&intent, &quote, &gate)
                        .unwrap_err()
                        .to_string()
                        .contains("FRACTIONAL_TRADING_UNAVAILABLE")
                );
            }
        }
        for entries in [
            json!([]),
            json!([{"venue": "XETR", "features": {"isFractionalTradingEligible": true}}]),
            json!([{"venue": "SEIX", "features": {"isFractionalTradingEligible": true}}, {"venue": "SEIX", "features": {"isFractionalTradingEligible": true}}]),
        ] {
            let mut response = eix_tradability_response();
            response["data"]["account"]["brokerPortfolio"]["security"]["featuresByVenue"] = entries;
            let gate =
                parse_tradability_gate(&response["data"], TradeSide::Buy, Some("SEIX")).unwrap();
            assert!(!gate.fractional.instrument_eligible);
        }
    }

    #[test]
    fn eix_fractional_minimum_is_required_only_for_fractional_buys() {
        for (side, shares, allowed) in [
            (TradeSide::Buy, "0.1", false),
            (TradeSide::Buy, "0.999999", false),
            (TradeSide::Sell, "0.01", true),
            (TradeSide::Buy, "1", true),
        ] {
            let (mut intent, quote, mut gate, raw_quote) =
                fractional_calculation_fixture(side, shares);
            if shares == "1" {
                intent.shares = Some(NumberOfShares::Whole(1));
            }
            let calculation = calculate_trade_quantities(&intent, &quote, &gate).unwrap();
            gate.fractional.min_buy_amount = None;
            assert_eq!(
                validate_fractional_buy_minimum(&intent, &calculation, &gate, &raw_quote).is_ok(),
                allowed
            );
        }
    }

    #[test]
    fn eix_fractional_sell_preserves_exact_holdings_and_full_liquidation() {
        for (raw, sellable, expected_whole) in [
            ("1.234567", "1.234567", Some(true)),
            ("1.234567", "1.234566", None),
            ("1.234567", "1.2346", Some(false)),
            ("0.999999", "1", Some(false)),
            ("0.999949", "1", Some(false)),
            ("0.000001", "1", Some(false)),
        ] {
            let (intent, quote, mut gate, _) = fractional_calculation_fixture(TradeSide::Sell, raw);
            gate.selected_venue_sellable = Some(SellQuantity::parse(sellable).unwrap());
            let result = calculate_trade_quantities(&intent, &quote, &gate);
            if let Some(whole) = expected_whole {
                let calculation = result.unwrap();
                assert_eq!(calculation.number_of_shares_str, raw);
                assert_eq!(calculation.is_whole_position_sold, whole);
            } else {
                assert!(result.unwrap_err().to_string().contains("exceed sellable"));
            }
        }
    }

    #[test]
    fn eix_fractional_minimum_checks_exact_threshold_and_order_type_price() {
        for (order_type, shares, ask, stop, limit, allowed) in [
            ("market", "0.1", "9.999999", "11", "10", false),
            ("market", "0.1", "10", "11", "10", true),
            ("market", "0.1", "10.000001", "11", "10", true),
            ("market", "0.999999", "0.999999", "1", "1", false),
            ("market", "0.999999", "1", "1", "1", false),
            ("stop", "0.1", "9", "11", "10", true),
            ("limit", "0.1", "11", "12", "9.5", false),
            ("stop-limit", "0.1", "9", "11", "10", true),
            ("stop-limit", "0.1", "9", "11", "9.5", false),
            ("stop", "0.1", "11", "9", "10", true),
            ("limit", "0.1", "9", "11", "10", false),
            ("stop-limit", "0.1", "9", "+11", "1e1", true),
            ("stop-limit", "0.1", "9", "+.11e2", ".1e2", true),
            ("limit", "0.1", "11", "11", ".5", false),
        ] {
            let (mut intent, mut quote, gate, mut raw_quote) =
                fractional_calculation_fixture(TradeSide::Buy, shares);
            intent.order_type = order_type.into();
            intent.limit_price = Some(limit.parse().unwrap());
            intent.stop_price = Some(stop.parse().unwrap());
            intent.limit_price_str = Some(limit.into());
            intent.stop_price_str = Some(stop.into());
            quote.ask_price = Some(ask.parse().unwrap());
            raw_quote["account"]["brokerPortfolio"]["security"]["quoteTick"]["askPrice"] =
                serde_json::from_str(ask).unwrap();
            let calculation = calculate_trade_quantities(&intent, &quote, &gate).unwrap();
            assert_eq!(
                validate_fractional_buy_minimum(&intent, &calculation, &gate, &raw_quote).is_ok(),
                allowed,
                "{order_type}: {shares} shares at {ask}/{stop}/{limit}"
            );
        }
    }

    #[test]
    fn whole_sell_preserves_accepted_scientific_notation_without_fractional_gate() {
        for raw in ["1e0", "+1e0", ".1e1", "+.1e1"] {
            for venue in ["SEIX", "MUNC", "XETR"] {
                let (intent, quote, mut gate, _) =
                    fractional_calculation_fixture(TradeSide::Sell, raw);
                gate.fractional = Default::default();
                gate.selected_venue = venue.into();
                let calculation = calculate_trade_quantities(&intent, &quote, &gate).unwrap();
                assert_eq!(calculation.number_of_shares_str, raw);
                assert_eq!(calculation.number_of_shares, NumberOfShares::Decimal(1.0));
            }
        }
    }

    #[test]
    fn eix_fractional_precision_matches_preview_confirmation_and_raw_order_requests() {
        for side in [TradeSide::Buy, TradeSide::Sell] {
            for order_type in ["market", "limit", "stop", "stop-limit"] {
                assert_eix_fractional_flow(side, order_type, "1.234567", 10.0, None);
                assert_eix_fractional_flow(side, order_type, "0.000001", 1_000_000.0, None);
            }
        }
        assert_eix_fractional_flow(TradeSide::Sell, "market", "0.000001", 10.0, None);
        assert_eix_fractional_flow(TradeSide::Sell, "market", "0.000001", 0.001, None);
        assert_eix_fractional_flow(TradeSide::Sell, "trailing-stop", "1.234567", 10.0, None);
        assert_eix_fractional_flow(TradeSide::Sell, "trailing-stop", "1.234567", 0.001001, None);
    }

    #[test]
    fn eix_fractional_confirmation_revalidates_eligibility_and_holdings() {
        for (side, path, value, error) in [
            (
                TradeSide::Buy,
                "/featureFlags/fractionalOrderQuantity",
                json!(false),
                "FRACTIONAL_TRADING_UNAVAILABLE",
            ),
            (
                TradeSide::Buy,
                "/security/featuresByVenue/0/features/isFractionalTradingEligible",
                json!(false),
                "FRACTIONAL_TRADING_UNAVAILABLE",
            ),
            (
                TradeSide::Sell,
                "/security/inventory/position/sellableByVenue/0/sellable",
                json!(1.234566),
                "exceed sellable",
            ),
            (
                TradeSide::Buy,
                "/security/featuresByVenue/0/features/minBuySingleOrderAmount",
                json!(20),
                "must be at least",
            ),
        ] {
            assert_eix_fractional_flow(
                side,
                "market",
                "1.234567",
                10.0,
                Some((path, value, error)),
            );
        }
    }

    #[test]
    fn eix_fractional_confirmation_identity_distinguishes_six_decimal_quantities() {
        let checksum = |raw: &str| {
            checksum_for_payload(&intent_checksum_payload(IntentChecksumInput {
                env: crate::channel::current_env(),
                account_id: "person-1",
                portfolio_id: "portfolio-1",
                side: "buy",
                order_type: "market",
                isin: "DE0007100000",
                amount: None,
                shares: Some(raw),
                limit_price: None,
                stop_price: None,
                venue_override: Some("SEIX"),
                trailing_stop: None,
            }))
        };
        let first = checksum("1.234567");
        let second = checksum("1.234568");
        assert_ne!(first, second);
        assert_ne!(
            confirmation_id_from_nonce_and_checksum("same-preview-nonce", &first),
            confirmation_id_from_nonce_and_checksum("same-preview-nonce", &second)
        );
    }

    fn assert_eix_fractional_flow(
        side: TradeSide,
        order_type: &str,
        shares: &str,
        price: f64,
        gate_change: Option<(&str, Value, &str)>,
    ) {
        let tmp = tempfile::tempdir().unwrap();
        let mut server = Server::new();
        let _channel_guard = TestChannelGuard::for_server(&server);
        let _cfg_guard = EnvGuard::set("SC_CONFIG_DIR", tmp.path().to_string_lossy().to_string());
        let config = sample_config();
        ensure_runtime_dpop_key(&config);
        let mut sessions = SessionManager::new(&config).unwrap();
        sessions
            .save_active(&sample_stored_session(crate::channel::current_env()))
            .unwrap();
        let prices = match order_type {
            "limit" => format!(" --limit-price {price}"),
            "stop" => format!(" --stop-price {price}"),
            "stop-limit" => format!(" --stop-price {price} --limit-price {price}"),
            "trailing-stop" => " --trail-percent 5".to_string(),
            _ => String::new(),
        };
        let command = format!(
            "sc broker trade {} --isin DE0007100000 --shares {shares} --venue eix --order-type {order_type}{prices} --json",
            side_label(side)
        );
        let unexpected = server
            .mock("POST", "/")
            .match_body(Matcher::Regex("placeOrder".into()))
            .with_status(500)
            .expect(0)
            .create();
        let mut tradability = eix_tradability_response();
        let mut quote: Value =
            serde_json::from_str(&trade_preparation_tick_response(10.0)).unwrap();
        quote["data"]["account"]["brokerPortfolio"]["security"]["quoteTick"]["askPrice"] =
            json!(price);
        quote["data"]["account"]["brokerPortfolio"]["security"]["quoteTick"]["bidPrice"] =
            json!(price);
        let quantity = TradeDecimal::parse(shares).unwrap();
        let estimate_price = if order_type == "trailing-stop" {
            // Expected submitted stops, including a quote whose old floating
            // calculation produced 0.0009509499999999999.
            match price {
                10.0 => 9.5,
                0.001001 => 0.001,
                _ => panic!("add the expected rounded stop for {price}"),
            }
        } else {
            price
        };
        let volume = quantity
            .checked_mul(TradeDecimal::from_json(&json!(estimate_price)).unwrap())
            .unwrap();
        let mut replay = command;
        for phase in 1..=2 {
            let mut expected_error = None;
            if phase == 2
                && let Some((path, value, error)) = &gate_change
            {
                *tradability["data"]["account"]["brokerPortfolio"]
                    .pointer_mut(path)
                    .unwrap() = value.clone();
                expected_error = Some(*error);
            }
            let blocked = expected_error.is_some();
            let mocks = [
                mock_trade_read(&mut server, "ResolveBrokerIds", json!({"id": "person-1"}),
                    json!({"data": {"account": {"id": "person-1", "brokerPortfolios": [{"id": "portfolio-1", "configuration": "SINGLE"}]}}}).to_string()),
                mock_trade_read(&mut server, "getTradingTradability", json!({"personId": "person-1", "portfolioId": "portfolio-1", "isin": "DE0007100000"}), tradability.to_string()),
                server.mock("POST", "/")
                    .match_header("authorization", expected_authorization_header())
                    .match_body(graphql_variables_matcher("getSecurityTick", json!({"personId": "person-1", "portfolioId": "portfolio-1", "isin": "DE0007100000", "source": "SEIX", "includeYearToDate": false})))
                    .with_status(200).with_header("content-type", "application/json")
                    .with_body(quote.to_string())
                    .expect(usize::from(!blocked || side.is_buy())).create(),
            ];
            let costs = server.mock("POST", "/")
                .match_body(Matcher::AllOf(vec![
                    graphql_variables_matcher("getSingleTradeExAnteCost", json!({
                        "personId": "person-1", "portfolioId": "portfolio-1", "isin": "DE0007100000",
                        "side": side.as_graphql(), "venue": "SEIX", "numberOfShares": quantity,
                        "estimatedOrderVolume": volume, "isWholePositionSold": false
                    })),
                    Matcher::Regex(format!(r#""numberOfShares":{}[,}}]"#, shares.replace('.', r"\."))),
                ]))
                .with_status(200).with_header("content-type", "application/json")
                .with_body(trade_preparation_ex_ante_response()).expect(if blocked { 0 } else { 1 }).create();
            let mut order = json!({"isin": "DE0007100000", "side": side.as_graphql(), "venue": "SEIX", "currency": "EUR", "numberOfShares": quantity});
            if order_type.contains("limit") {
                order["limitPrice"] = json!(price);
            }
            if order_type.contains("stop") {
                order["stopPrice"] = json!(estimate_price);
            }
            if order_type == "trailing-stop" {
                order["trailingStopData"] = json!({"trailType": "PERCENTAGE", "trailOffset": 5.0});
            }
            let placement = server.mock("POST", "/")
                .match_body(Matcher::AllOf(vec![
                    graphql_variables_matcher("placeOrder", json!({"portfolioId": "portfolio-1", "isBuy": side.is_buy(), "input": order})),
                    Matcher::Regex(format!(r#""numberOfShares":{}[,}}]"#, shares.replace('.', r"\."))),
                ]))
                .with_status(200).with_header("content-type", "application/json")
                .with_body(json!({"data": {"placeOrder": {"brokerPortfolio": {"id": "portfolio-1"}, "orderData": {"orderId": "fractional-order", "isMarketable": true}}}}).to_string())
                .expect(usize::from(phase >= 2 && !blocked)).create();
            let result = execute_test_trade_command(&replay, &config, &mut sessions);
            if let Some(expected_error) = expected_error {
                let error = result.unwrap_err().to_string();
                assert!(error.contains(expected_error), "{error}");
            } else {
                let result = result.expect("fractional flow");
                assert_eq!(result["result"]["calculation"]["shares"], shares);
                assert_eq!(result["result"]["intent"]["shares"], shares);
                assert_eq!(
                    result["result"]["calculation"]["estimated_order_volume"],
                    volume.to_string()
                );
                if phase == 1 {
                    let id = result["confirmation"]["id"].as_str().unwrap();
                    let saved = load_confirmation(id).unwrap().unwrap();
                    assert_eq!(saved.fields.shares, shares);
                    assert_eq!(saved.phase1_input.shares.as_deref(), Some(shares));
                    replay = result["confirmation"]["phase_2_command_template_json"]
                        .as_str()
                        .unwrap()
                        .to_string();
                }
            }
            for mock in mocks {
                mock.assert();
                mock.remove();
            }
            costs.assert();
            costs.remove();
            placement.assert();
            placement.remove();
        }
        unexpected.assert();
    }

    fn trade_preparation_ex_ante_response() -> String {
        json!({
            "data": {
                "account": {
                    "id": "person-1",
                    "brokerPortfolio": {
                        "id": "portfolio-1",
                        "singleTradeExAnteCosts": {
                            "id": "cost-id",
                            "entryCosts": null,
                            "ongoingCosts": {
                                "serviceCosts": {"amount": 0.0, "percentage": 0.0},
                                "productCosts": {"amount": 0.0, "percentage": 0.0},
                                "total": {"amount": 0.0, "percentage": 0.0}
                            },
                            "exitCosts": {
                                "serviceCosts": {"amount": 0.0, "percentage": 0.0},
                                "productCosts": {"amount": 0.0, "percentage": 0.0},
                                "total": {"amount": 0.0, "percentage": 0.0}
                            },
                            "effectOnReturn": {
                                "initialYearCosts": null,
                                "followingYearsCosts": null,
                                "finalYearCosts": {"amount": 0.0, "percentage": 0.0}
                            },
                            "fiveYearsCosts": {"amount": 0.0, "percentage": 0.0},
                            "incidentalCosts": {"amount": 0.0, "percentage": 0.0}
                        }
                    }
                }
            }
        })
        .to_string()
    }

    fn trade_intent_for_preparation_test(
        side: TradeSide,
        venue_override: Option<&str>,
    ) -> TradeIntent {
        let (amount, amount_str, shares, shares_str) = match side {
            TradeSide::Buy => (Some(500.0), Some("500".to_string()), None, None),
            TradeSide::Sell => (
                None,
                None,
                Some(NumberOfShares::Decimal(2.0)),
                Some("2".to_string()),
            ),
        };

        TradeIntent {
            side,
            isin: "DE0007100000".to_string(),
            amount,
            amount_str,
            shares,
            shares_str,
            order_type: ORDER_TYPE_MARKET.to_string(),
            limit_price: None,
            stop_price: None,
            limit_price_str: None,
            stop_price_str: None,
            venue_override: venue_override.map(ToString::to_string),
            locale: TRADE_WARNING_LOCALE.to_string(),
            trailing_stop: None,
        }
    }

    fn assert_trade_preparation_uses_selected_venue_quote(
        side: TradeSide,
        venue_override: Option<&str>,
        selected_venue: &str,
        tick_mid_price: f64,
    ) {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut server = Server::new();
        let _channel_guard = TestChannelGuard::for_server(&server);
        let _cfg_guard = EnvGuard::set("SC_CONFIG_DIR", tmp.path().to_string_lossy().to_string());
        let config = sample_config();
        ensure_runtime_dpop_key(&config);
        let mut session_manager = crate::session::SessionManager::new(&config).expect("session");
        session_manager
            .save_active(&sample_stored_session(crate::channel::current_env()))
            .expect("save session");

        let resolve_mock = server
            .mock("POST", "/")
            .match_header("authorization", expected_authorization_header())
            .match_body(graphql_variables_matcher(
                "ResolveBrokerIds",
                json!({"id": "person-1"}),
            ))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                json!({
                    "data": {
                        "account": {
                            "id": "person-1",
                            "brokerPortfolios": [{"id": "portfolio-1", "configuration": "SINGLE"}]
                        }
                    }
                })
                .to_string(),
            )
            .create();
        let tradability_mock = server
            .mock("POST", "/")
            .match_header("authorization", expected_authorization_header())
            .match_body(graphql_variables_matcher(
                "getTradingTradability",
                json!({
                    "personId": "person-1",
                    "portfolioId": "portfolio-1",
                    "isin": "DE0007100000"
                }),
            ))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(trade_preparation_tradability_response(selected_venue))
            .create();
        let tick_mock = server
            .mock("POST", "/")
            .match_header("authorization", expected_authorization_header())
            .match_body(graphql_variables_matcher(
                "getSecurityTick",
                json!({
                    "personId": "person-1",
                    "portfolioId": "portfolio-1",
                    "isin": "DE0007100000",
                    "includeYearToDate": false,
                    "source": selected_venue
                }),
            ))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(trade_preparation_tick_response(tick_mid_price))
            .create();
        let ex_ante_mock = server
            .mock("POST", "/")
            .match_header("authorization", expected_authorization_header())
            .match_body(graphql_variables_matcher(
                "getSingleTradeExAnteCost",
                json!({"venue": selected_venue}),
            ))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(trade_preparation_ex_ante_response())
            .create();

        let prepared = prepare_trade(
            &trade_intent_for_preparation_test(side, venue_override),
            None,
            &config,
            &mut session_manager,
        )
        .expect("trade preparation succeeds");

        assert_eq!(prepared.tradability_gate.selected_venue, selected_venue);
        assert_eq!(prepared.quote_mid_price_value, tick_mid_price);
        let expected_sizing_price = match side {
            TradeSide::Buy => tick_mid_price + 1.0,
            TradeSide::Sell => tick_mid_price - 1.0,
        };
        assert_eq!(
            prepared.sizing_price,
            canonical_decimal_from_f64(expected_sizing_price)
        );

        let result = build_result_payload(&prepared, None);
        assert_eq!(
            result
                .pointer("/intent/venue_override")
                .and_then(Value::as_str),
            venue_override
        );
        assert_eq!(
            result
                .pointer("/regulatory_disclosures/market_data_notice")
                .and_then(Value::as_str),
            Some("Market data: EIX, Börse München (gettex)")
        );
        let confirmation = sample_confirmation_payload();
        let presentation = build_phase1_presentation(&result, &confirmation)
            .expect("preview presentation should build");
        let notice_path = "/result/regulatory_disclosures/market_data_notice";
        assert_eq!(
            find_field(&presentation, notice_path)
                .and_then(|field| field.get("value"))
                .and_then(Value::as_str),
            Some("Market data: EIX, Börse München (gettex)")
        );
        assert!(
            presentation["required_leaf_paths"]
                .as_array()
                .expect("required leaf paths")
                .contains(&json!(notice_path))
        );
        let payload = json!({"result": result, "confirmation": confirmation});
        let lines = match side {
            TradeSide::Buy => render_trade_buy_text(&payload),
            TradeSide::Sell => render_trade_sell_text(&payload),
        };
        assert!(lines.iter().any(|line| {
            line == "market_data_notice: Market data: EIX, Börse München (gettex)"
        }));

        resolve_mock.assert();
        tradability_mock.assert();
        tick_mock.assert();
        ex_ante_mock.assert();
    }

    #[test]
    fn trade_preparation_rejects_unsupported_quote_request_venues() {
        for venue in ["XXXX", "UNKNOWN"] {
            let tmp = tempfile::tempdir().unwrap();
            let mut server = Server::new();
            let _channel_guard = TestChannelGuard::for_server(&server);
            let _cfg_guard =
                EnvGuard::set("SC_CONFIG_DIR", tmp.path().to_string_lossy().to_string());
            let config = sample_config();
            ensure_runtime_dpop_key(&config);
            let mut session_manager = SessionManager::new(&config).unwrap();
            session_manager
                .save_active(&sample_stored_session(crate::channel::current_env()))
                .unwrap();
            let resolve = mock_trade_read(&mut server, "ResolveBrokerIds", json!({"id": "person-1"}),
                json!({"data": {"account": {"id": "person-1", "brokerPortfolios": [{"id": "portfolio-1", "configuration": "SINGLE"}]}}}).to_string());
            let tradability = mock_trade_read(
                &mut server,
                "getTradingTradability",
                json!({"isin": "DE0007100000"}),
                trade_preparation_tradability_response(venue),
            );
            let forbidden = server
                .mock("POST", "/")
                .match_body(Matcher::Regex("getSecurityTick|placeOrder".to_string()))
                .expect(0)
                .with_status(500)
                .create();
            let error = prepare_trade(
                &trade_intent_for_preparation_test(TradeSide::Buy, None),
                None,
                &config,
                &mut session_manager,
            )
            .unwrap_err()
            .to_string();
            assert!(
                error.contains("unsupported venue for quote requests"),
                "{error}"
            );
            resolve.assert();
            tradability.assert();
            forbidden.assert();
        }
    }

    #[test]
    fn trade_preparation_buy_uses_default_selected_venue_for_quote() {
        for venue in ["MUNC", "XETR", "SEIX"] {
            assert_trade_preparation_uses_selected_venue_quote(TradeSide::Buy, None, venue, 50.0);
        }
    }

    #[test]
    fn trade_preparation_buy_uses_explicit_selected_venue_for_quote() {
        for venue in ["MUNC", "XETR", "SEIX"] {
            assert_trade_preparation_uses_selected_venue_quote(
                TradeSide::Buy,
                Some(venue),
                venue,
                80.0,
            );
        }
    }

    #[test]
    fn trade_preparation_sell_uses_default_selected_venue_for_quote() {
        for venue in ["MUNC", "XETR", "SEIX"] {
            assert_trade_preparation_uses_selected_venue_quote(TradeSide::Sell, None, venue, 50.0);
        }
    }

    #[test]
    fn trade_preparation_sell_uses_explicit_selected_venue_for_quote() {
        for venue in ["MUNC", "XETR", "SEIX"] {
            assert_trade_preparation_uses_selected_venue_quote(
                TradeSide::Sell,
                Some(venue),
                venue,
                80.0,
            );
        }
    }

    #[test]
    fn trade_portfolio_override_round_trips_without_changing_context() {
        for (side, sizing, selected, supported_at_confirmation) in [
            ("buy", "--amount 500", true, true),
            ("buy", "--shares 3", false, true),
            ("sell", "--shares 2", true, true),
            ("sell", "--shares 2", false, false),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let mut server = Server::new();
            let _channel = TestChannelGuard::for_server(&server);
            let _config_dir =
                EnvGuard::set("SC_CONFIG_DIR", tmp.path().to_string_lossy().to_string());
            let config = sample_config();
            ensure_runtime_dpop_key(&config);
            let mut sessions = SessionManager::new(&config).unwrap();
            sessions
                .save_active(&sample_stored_session(crate::channel::current_env()))
                .unwrap();
            if selected {
                crate::broker_context::save_context(crate::broker_context::BrokerContext {
                    account_id: "person-1".to_string(),
                    portfolio_id: Some("portfolio-2".to_string()),
                })
                .unwrap();
            }
            let context_path = crate::broker_context::context_file_path().unwrap();
            let context_before = std::fs::read(&context_path).ok();
            let discovery = server
                .mock("POST", "/")
                .match_body(graphql_variables_matcher(
                    "ResolveBrokerIds",
                    json!({"id": "person-1"}),
                ))
                .with_body(
                    json!({"data": {"account": {"id": "person-1", "brokerPortfolios": [
                        {"id": "portfolio-1", "configuration": "SINGLE"},
                        {"id": "portfolio-2", "configuration": "SINGLE"}
                    ]}}})
                    .to_string(),
                )
                .expect(1)
                .create();
            let tradability = server
                .mock("POST", "/")
                .match_body(graphql_variables_matcher(
                    "getTradingTradability",
                    json!({"personId": "person-1", "portfolioId": "portfolio-1"}),
                ))
                .with_body(trade_preparation_tradability_response("XETR"))
                .expect(if supported_at_confirmation { 2 } else { 1 })
                .create();
            let tick = server
                .mock("POST", "/")
                .match_body(graphql_variables_matcher(
                    "getSecurityTick",
                    json!({"personId": "person-1", "portfolioId": "portfolio-1", "source": "XETR"}),
                ))
                .with_body(trade_preparation_tick_response(50.0))
                .expect(if supported_at_confirmation { 2 } else { 1 })
                .create();
            let costs = server
                .mock("POST", "/")
                .match_body(graphql_variables_matcher(
                    "getSingleTradeExAnteCost",
                    json!({"personId": "person-1", "portfolioId": "portfolio-1", "venue": "XETR"}),
                ))
                .with_body(trade_preparation_ex_ante_response())
                .expect(if supported_at_confirmation { 2 } else { 1 })
                .create();
            let no_submit = server
                .mock("POST", "/")
                .match_body(Matcher::Regex("placeOrder".to_string()))
                .expect(0)
                .create();
            let command = format!(
                "sc broker trade {side} --isin DE0007100000 {sizing} --portfolio-id portfolio-1 --json"
            );
            let preview = execute_test_trade_command(&command, &config, &mut sessions).unwrap();
            assert_eq!(preview["portfolio_id"], "portfolio-1");
            assert_eq!(preview["resolution"]["portfolio"], "explicit");
            assert_eq!(std::fs::read(&context_path).ok(), context_before);
            for key in [
                "command_template",
                "phase_1_command_template_json",
                "phase_2_command_template_json",
            ] {
                assert!(
                    preview["confirmation"][key]
                        .as_str()
                        .unwrap()
                        .contains("--portfolio-id portfolio-1")
                );
            }
            let id = preview["confirmation"]["id"].as_str().unwrap();
            assert_eq!(
                load_confirmation(id)
                    .unwrap()
                    .unwrap()
                    .phase1_input
                    .portfolio_id
                    .as_deref(),
                Some("portfolio-1")
            );
            discovery.assert();
            discovery.remove();
            no_submit.assert();
            no_submit.remove();

            crate::broker_context::save_context(crate::broker_context::BrokerContext {
                account_id: "person-1".to_string(),
                portfolio_id: Some("portfolio-3".to_string()),
            })
            .unwrap();
            let context_after_switch = std::fs::read(&context_path).unwrap();
            let confirm = preview["confirmation"]["command_template"]
                .as_str()
                .unwrap();
            let no_requests = server.mock("POST", "/").expect(0).create();
            let confirmation_path = tmp.path().join("trade_confirmation_v2.json");
            let confirmation_before = std::fs::read(&confirmation_path).unwrap();
            let mut restricted = config.clone();
            restricted.access_controls = Some(crate::config::AccessControlsConfig {
                allowed_broker_portfolio_ids: Some(vec!["portfolio-2".into()]),
            });
            let error =
                execute_test_trade_command(confirm, &restricted, &mut sessions).unwrap_err();
            assert_eq!(
                crate::machine::classify_error(&error).code,
                "broker_portfolio_not_allowed"
            );
            assert_eq!(
                std::fs::read(&confirmation_path).unwrap(),
                confirmation_before
            );
            for mismatched in [
                confirm.replace(" --portfolio-id portfolio-1", ""),
                confirm.replace("--portfolio-id portfolio-1", "--portfolio-id portfolio-2"),
            ] {
                let error =
                    execute_test_trade_command(&mismatched, &config, &mut sessions).unwrap_err();
                assert!(
                    error
                        .to_string()
                        .contains("CONFIRMATION_FIELDS_MISMATCH: --portfolio-id"),
                    "{error}"
                );
                assert!(
                    load_confirmation(id)
                        .unwrap()
                        .unwrap()
                        .consumed_at_epoch
                        .is_none()
                );
            }
            no_requests.assert();
            no_requests.remove();
            let discovery = server.mock("POST", "/")
                .match_body(graphql_variables_matcher("ResolveBrokerIds", json!({"id": "person-1"})))
                .with_body(json!({"data": {"account": {"id": "person-1", "brokerPortfolios": [
                    {"id": "portfolio-1", "configuration": if supported_at_confirmation { "SINGLE" } else { "JUNIOR" }}
                ]}}}).to_string()).expect(1).create();
            let submit = server.mock("POST", "/")
                .match_body(graphql_variables_matcher("placeOrder", json!({"portfolioId": "portfolio-1", "input": {"side": side.to_uppercase(), "venue": "XETR"}})))
                .with_body(json!({"data": {"placeOrder": {"brokerPortfolio": {"id": "portfolio-1"}, "orderData": {"orderId": "order-1", "isMarketable": true}}}}).to_string())
                .expect(usize::from(supported_at_confirmation)).create();
            let result = execute_test_trade_command(confirm, &config, &mut sessions);
            if !supported_at_confirmation {
                let error = result.unwrap_err();
                assert!(
                    error
                        .to_string()
                        .contains("accessible supported personal portfolio"),
                    "{error}"
                );
                assert!(
                    load_confirmation(id)
                        .unwrap()
                        .unwrap()
                        .consumed_at_epoch
                        .is_none()
                );
                discovery.assert();
                tradability.assert();
                tick.assert();
                costs.assert();
                submit.assert();
                continue;
            }
            let result = result.unwrap();
            assert_eq!(result["portfolio_id"], "portfolio-1");
            assert_eq!(result["result"]["order_submission"]["order_id"], "order-1");
            assert_eq!(std::fs::read(&context_path).unwrap(), context_after_switch);
            assert!(
                load_confirmation(id)
                    .unwrap()
                    .unwrap()
                    .consumed_at_epoch
                    .is_some()
            );
            discovery.assert();
            tradability.assert();
            tick.assert();
            costs.assert();
            submit.assert();
        }
    }

    #[test]
    fn trade_confirmation_rechecks_current_portfolio_access_without_consuming_preview() {
        let tmp = tempfile::tempdir().unwrap();
        let mut server = Server::new();
        let _channel = TestChannelGuard::for_server(&server);
        let _dir = EnvGuard::set("SC_CONFIG_DIR", tmp.path().to_string_lossy().into());
        let mut config = sample_config();
        ensure_runtime_dpop_key(&config);
        let mut sessions = SessionManager::new(&config).unwrap();
        sessions
            .save_active(&sample_stored_session(crate::channel::current_env()))
            .unwrap();
        crate::broker_context::save_context(crate::broker_context::BrokerContext {
            account_id: "person-1".into(),
            portfolio_id: Some("portfolio-1".into()),
        })
        .unwrap();
        let tradability = server
            .mock("POST", "/")
            .match_body(graphql_variables_matcher(
                "getTradingTradability",
                json!({"portfolioId":"portfolio-1"}),
            ))
            .with_body(trade_preparation_tradability_response("XETR"))
            .expect(1)
            .create();
        let tick = server
            .mock("POST", "/")
            .match_body(graphql_variables_matcher(
                "getSecurityTick",
                json!({"portfolioId":"portfolio-1"}),
            ))
            .with_body(trade_preparation_tick_response(50.0))
            .expect(1)
            .create();
        let costs = server
            .mock("POST", "/")
            .match_body(graphql_variables_matcher(
                "getSingleTradeExAnteCost",
                json!({"portfolioId":"portfolio-1"}),
            ))
            .with_body(trade_preparation_ex_ante_response())
            .expect(1)
            .create();
        let preview = execute_test_trade_command(
            "sc broker trade buy --isin DE0007100000 --amount 500 --json",
            &config,
            &mut sessions,
        )
        .unwrap();
        tradability.assert();
        tradability.remove();
        tick.assert();
        tick.remove();
        costs.assert();
        costs.remove();
        let before = std::fs::read(tmp.path().join("trade_confirmation_v2.json")).unwrap();
        crate::broker_context::save_context(crate::broker_context::BrokerContext {
            account_id: "person-1".into(),
            portfolio_id: Some("portfolio-2".into()),
        })
        .unwrap();
        config.access_controls = Some(crate::config::AccessControlsConfig {
            allowed_broker_portfolio_ids: Some(vec!["portfolio-1".into()]),
        });
        let no_requests = server.mock("POST", "/").expect(0).create();
        let error = execute_test_trade_command(
            preview["confirmation"]["command_template"]
                .as_str()
                .unwrap(),
            &config,
            &mut sessions,
        )
        .unwrap_err();
        assert_eq!(
            crate::machine::classify_error(&error).code,
            "broker_portfolio_not_allowed"
        );
        assert_eq!(
            std::fs::read(tmp.path().join("trade_confirmation_v2.json")).unwrap(),
            before
        );
        no_requests.assert();
    }

    #[test]
    fn trade_portfolio_override_rejects_unsupported_selection_before_preparation() {
        for side in ["buy", "sell"] {
            for portfolios in [
                json!([{"id": "portfolio-1", "configuration": "JUNIOR"}]),
                json!([{"id": "portfolio-1"}]),
                json!([{"id": "another-portfolio", "configuration": "SINGLE"}]),
            ] {
                let tmp = tempfile::tempdir().unwrap();
                let mut server = Server::new();
                let _channel = TestChannelGuard::for_server(&server);
                let _config_dir =
                    EnvGuard::set("SC_CONFIG_DIR", tmp.path().to_string_lossy().to_string());
                let config = sample_config();
                ensure_runtime_dpop_key(&config);
                let mut sessions = SessionManager::new(&config).unwrap();
                sessions
                    .save_active(&sample_stored_session(crate::channel::current_env()))
                    .unwrap();
                let discovery = mock_trade_read(&mut server, "ResolveBrokerIds", json!({"id": "person-1"}),
                    json!({"data": {"account": {"id": "person-1", "brokerPortfolios": portfolios}}}).to_string());
                let forbidden = server
                    .mock("POST", "/")
                    .match_body(Matcher::Regex(
                        "getTradingTradability|getSecurityTick|getSingleTradeExAnteCost|placeOrder"
                            .to_string(),
                    ))
                    .expect(0)
                    .create();
                let command = format!(
                    "sc broker trade {side} --isin DE0007100000 --shares 2 --portfolio-id portfolio-1 --json"
                );
                let error =
                    execute_test_trade_command(&command, &config, &mut sessions).unwrap_err();
                assert!(
                    error
                        .to_string()
                        .contains("accessible supported personal portfolio"),
                    "{error}"
                );
                discovery.assert();
                forbidden.assert();
                assert!(!crate::broker_context::context_file_path().unwrap().exists());
            }
        }
    }

    #[test]
    fn trade_phase2_reprepares_with_a_fresh_selected_venue_quote() {
        assert_phase2_quote_provenance(None);
    }

    #[test]
    fn trade_phase2_rejects_unsupported_or_missing_quote_venues_before_submission() {
        for venue in [json!("XXXX"), Value::Null] {
            assert_phase2_quote_provenance(Some(venue));
        }
    }

    fn assert_phase2_quote_provenance(rejected_venue: Option<Value>) {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut server = Server::new();
        let _channel_guard = TestChannelGuard::for_server(&server);
        let _cfg_guard = EnvGuard::set("SC_CONFIG_DIR", tmp.path().to_string_lossy().to_string());
        let config = sample_config();
        ensure_runtime_dpop_key(&config);
        let mut session_manager = crate::session::SessionManager::new(&config).expect("session");
        session_manager
            .save_active(&sample_stored_session(crate::channel::current_env()))
            .expect("save session");

        let resolve_mock = server
            .mock("POST", "/")
            .match_header("authorization", expected_authorization_header())
            .match_body(graphql_variables_matcher(
                "ResolveBrokerIds",
                json!({"id": "person-1"}),
            ))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                json!({
                    "data": {
                        "account": {
                            "id": "person-1",
                            "brokerPortfolios": [{"id": "portfolio-1", "configuration": "SINGLE"}]
                        }
                    }
                })
                .to_string(),
            )
            .expect(2)
            .create();
        let tradability_mock = server
            .mock("POST", "/")
            .match_header("authorization", expected_authorization_header())
            .match_body(graphql_variables_matcher(
                "getTradingTradability",
                json!({
                    "personId": "person-1",
                    "portfolioId": "portfolio-1",
                    "isin": "DE0007100000"
                }),
            ))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(trade_preparation_tradability_response("XETR"))
            .expect(2)
            .create();

        let phase1_tick_mock = server
            .mock("POST", "/")
            .match_header("authorization", expected_authorization_header())
            .match_body(graphql_variables_matcher(
                "getSecurityTick",
                json!({
                    "personId": "person-1",
                    "portfolioId": "portfolio-1",
                    "isin": "DE0007100000",
                    "includeYearToDate": false,
                    "source": "XETR"
                }),
            ))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(trade_preparation_tick_response(50.0))
            .create();
        let phase1_ex_ante_mock = server
            .mock("POST", "/")
            .match_header("authorization", expected_authorization_header())
            .match_body(graphql_variables_matcher(
                "getSingleTradeExAnteCost",
                json!({"venue": "XETR"}),
            ))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(trade_preparation_ex_ante_response())
            .create();

        let phase1_args = crate::cli::BrokerTradeBuyArgs {
            portfolio_id: None,
            isin: Some("DE0007100000".to_string()),
            amount: None,
            shares: Some("3".to_string()),
            order_type: crate::cli::BrokerTradeOrderType::Market,
            limit_price: None,
            stop_price: None,
            venue: Some("xetra".to_string()),
            confirm: None,
            acknowledge_appropriateness_warning: false,
            json: true,
        };
        let phase1 = execute_broker_trade_buy(phase1_args, &config, &mut session_manager)
            .expect("phase 1 preview");
        let confirmation_id = phase1
            .pointer("/confirmation/id")
            .and_then(Value::as_str)
            .expect("phase 1 confirmation id")
            .to_string();
        assert_eq!(
            phase1.pointer("/result/market_quote/mid_price"),
            Some(&json!("50"))
        );
        phase1_tick_mock.assert();
        phase1_tick_mock.remove();
        phase1_ex_ante_mock.assert();
        phase1_ex_ante_mock.remove();

        let mut phase2_tick: Value =
            serde_json::from_str(&trade_preparation_tick_response(75.0)).unwrap();
        if let Some(venue) = &rejected_venue {
            phase2_tick["data"]["account"]["brokerPortfolio"]["security"]["quoteTick"]["venue"] =
                venue.clone();
        }
        let phase2_tick_mock = server
            .mock("POST", "/")
            .match_header("authorization", expected_authorization_header())
            .match_body(graphql_variables_matcher(
                "getSecurityTick",
                json!({
                    "personId": "person-1",
                    "portfolioId": "portfolio-1",
                    "isin": "DE0007100000",
                    "includeYearToDate": false,
                    "source": "XETR"
                }),
            ))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(phase2_tick.to_string())
            .create();
        let phase2_ex_ante_mock = server
            .mock("POST", "/")
            .match_header("authorization", expected_authorization_header())
            .match_body(graphql_variables_matcher(
                "getSingleTradeExAnteCost",
                json!({"venue": "XETR"}),
            ))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(trade_preparation_ex_ante_response())
            .expect(if rejected_venue.is_some() { 0 } else { 1 })
            .create();
        let place_order_mock = server
            .mock("POST", "/")
            .match_header("authorization", expected_authorization_header())
            .match_body(graphql_variables_matcher(
                "placeOrder",
                json!({
                    "portfolioId": "portfolio-1",
                    "input": {"venue": "XETR"}
                }),
            ))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                json!({
                    "data": {
                        "placeOrder": {
                            "brokerPortfolio": {"id": "portfolio-1"},
                            "orderData": {"orderId": "order-1", "isMarketable": true}
                        }
                    }
                })
                .to_string(),
            )
            .expect(if rejected_venue.is_some() { 0 } else { 1 })
            .create();

        let phase2 = execute_broker_trade_buy(
            crate::cli::BrokerTradeBuyArgs {
                portfolio_id: None,
                isin: Some("DE0007100000".to_string()),
                amount: None,
                shares: Some("3".to_string()),
                order_type: crate::cli::BrokerTradeOrderType::Market,
                limit_price: None,
                stop_price: None,
                venue: Some("XETR".to_string()),
                confirm: Some(confirmation_id),
                acknowledge_appropriateness_warning: false,
                json: true,
            },
            &config,
            &mut session_manager,
        );
        if rejected_venue.is_some() {
            let error = phase2.unwrap_err().to_string();
            assert!(
                error.contains("quote venue is missing or unsupported"),
                "{error}"
            );
            assert!(!error.contains("75"));
            phase2_tick_mock.assert();
            phase2_ex_ante_mock.assert();
            place_order_mock.assert();
            return;
        }
        let phase2 = phase2.expect("phase 2 submission");

        assert_eq!(
            phase2.pointer("/result/tradability/selected_venue"),
            Some(&json!("XETR"))
        );
        assert_eq!(
            phase2.pointer("/result/market_quote/mid_price"),
            Some(&json!("75"))
        );
        assert_eq!(
            phase2.pointer("/result/order_submission/order_id"),
            Some(&json!("order-1"))
        );

        resolve_mock.assert();
        tradability_mock.assert();
        phase2_tick_mock.assert();
        phase2_ex_ante_mock.assert();
        place_order_mock.assert();
    }

    fn execute_test_trade_command(
        command: &str,
        config: &AppConfig,
        session_manager: &mut SessionManager,
    ) -> Result<Value> {
        use clap::Parser;
        let cli =
            crate::cli::Cli::try_parse_from(command.split_whitespace()).expect("parse replay");
        let crate::cli::Commands::Broker(broker) = cli.command else {
            panic!("broker command")
        };
        let crate::cli::BrokerCommand::Trade(trade) = broker.command else {
            panic!("trade command")
        };
        match trade.command {
            crate::cli::BrokerTradeCommand::Buy(args) => {
                execute_broker_trade_buy(args, config, session_manager)
            }
            crate::cli::BrokerTradeCommand::Sell(args) => {
                execute_broker_trade_sell(args, config, session_manager)
            }
            other => panic!("unsupported test command: {other:?}"),
        }
    }

    fn mock_trade_read(
        server: &mut Server,
        operation: &str,
        variables: Value,
        response: String,
    ) -> mockito::Mock {
        server
            .mock("POST", "/")
            .match_header("authorization", expected_authorization_header())
            .match_body(graphql_variables_matcher(operation, variables))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(response)
            .expect(1)
            .create()
    }

    #[cfg(any(unix, windows))]
    fn assert_overlapping_confirmations(
        side: &str,
        unknown_first_outcome: bool,
        fault: Option<&'static str>,
    ) {
        use std::sync::{Arc, Mutex, mpsc};
        use std::time::Duration;

        let tmp = tempfile::tempdir().unwrap();
        let mut server = Server::new();
        let _channel_guard = TestChannelGuard::for_server(&server);
        let _cfg_guard = EnvGuard::set("SC_CONFIG_DIR", tmp.path().to_string_lossy().into());
        let config = sample_config();
        ensure_runtime_dpop_key(&config);
        let mut manager = SessionManager::new(&config).unwrap();
        manager
            .save_active(&sample_stored_session(crate::channel::current_env()))
            .unwrap();
        let reads = if unknown_first_outcome { 3 } else { 2 };
        let read_mocks: Vec<_> = [
            (
                "ResolveBrokerIds",
                json!({"data":{"account":{"id":"person-1","brokerPortfolios":[{"id":"portfolio-1", "configuration": "SINGLE"}]}}}).to_string(),
            ),
            ("getTradingTradability", trade_preparation_tradability_response("MUNC")),
            ("getSecurityTick", trade_preparation_tick_response(100.0)),
            ("getSingleTradeExAnteCost", trade_preparation_ex_ante_response()),
        ].into_iter().map(|(operation, response)| {
            server.mock("POST", "/")
                .match_body(Matcher::PartialJson(json!({"operation_name": operation})))
                .with_header("content-type", "application/json")
                .with_body(response).expect(reads).create()
        }).collect();
        let preview = execute_test_trade_command(
            &format!("sc broker trade {side} --isin DE0007100000 --shares 2 --venue gettex --json"),
            &config,
            &mut manager,
        )
        .unwrap();
        let command = preview["confirmation"]["phase_2_command_template_json"]
            .as_str()
            .unwrap()
            .to_string();
        let confirmation_id = preview["confirmation"]["id"].as_str().unwrap();
        let response = json!({"data":{"placeOrder":{"brokerPortfolio":{"id":"portfolio-1"},"orderData":{"orderId":"order-1","isMarketable":true}}}}).to_string();
        let first_response = if unknown_first_outcome {
            "{".into()
        } else {
            response.clone()
        };
        let (submitted_tx, submitted_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let release_rx = Arc::new(Mutex::new(release_rx));
        let first_order = server
            .mock("POST", "/")
            .match_body(Matcher::PartialJson(json!({"operation_name":"placeOrder"})))
            .with_header("content-type", "application/json")
            .with_chunked_body(move |writer| {
                submitted_tx.send(()).unwrap();
                release_rx
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(10))
                    .unwrap();
                writer.write_all(first_response.as_bytes())
            })
            .expect(1)
            .create();
        let run = |command: String| {
            std::thread::spawn(move || {
                crate::broker::trade::confirmation::FAIL_WRITE.with(|slot| slot.set(fault));
                let config = sample_config();
                let mut manager = SessionManager::new(&config).unwrap();
                execute_test_trade_command(&command, &config, &mut manager)
            })
        };
        let first = run(command.clone());
        submitted_rx.recv_timeout(Duration::from_secs(10)).unwrap();
        let key = load_confirmation(confirmation_id)
            .unwrap()
            .unwrap()
            .submission
            .idempotency_key;
        let contended_order = server
            .mock("POST", "/")
            .match_body(Matcher::PartialJson(json!({"operation_name":"placeOrder"})))
            .match_header("X-SC-Idempotency-Id", key.as_str())
            .with_header("content-type", "application/json")
            .with_body(response.clone())
            .expect(0)
            .create();
        let (started_tx, started_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();
        let contended_command = command.clone();
        let second = std::thread::spawn(move || {
            let config = sample_config();
            let mut manager = SessionManager::new(&config).unwrap();
            started_tx.send(()).unwrap();
            let result = execute_test_trade_command(&contended_command, &config, &mut manager);
            done_tx.send(()).unwrap();
            result
        });
        started_rx.recv_timeout(Duration::from_secs(10)).unwrap();
        let completed_early = done_rx.recv_timeout(Duration::from_secs(5)).is_ok();
        release_tx.send(()).unwrap();
        let first_result = first.join().unwrap();
        let second_result = second.join().unwrap();
        assert!(
            completed_early,
            "a contended confirmation must fail without waiting for the active submission"
        );
        let busy = second_result.unwrap_err();
        assert_eq!(
            crate::machine::classify_error(&busy).code,
            "trade_submission_busy"
        );
        assert!(
            busy.to_string()
                .contains("No placement request was sent in this call")
        );
        contended_order.assert();
        contended_order.remove();
        if unknown_first_outcome {
            assert!(
                first_result
                    .unwrap_err()
                    .to_string()
                    .contains("ORDER_SUBMISSION_FAILED")
            );
            // A distinct later call remains eligible once the caller has reconciled.
            let retry_order = server
                .mock("POST", "/")
                .match_body(Matcher::PartialJson(json!({"operation_name":"placeOrder"})))
                .match_header("X-SC-Idempotency-Id", key.as_str())
                .with_header("content-type", "application/json")
                .with_body(response)
                .expect(1)
                .create();
            let result = execute_test_trade_command(&command, &config, &mut manager).unwrap();
            assert_eq!(result["result"]["order_submission"]["idempotency_key"], key);
            assert_eq!(
                result["result"]["order_submission"]["idempotency_reused"],
                true
            );
            retry_order.assert();
        } else {
            assert_eq!(
                first_result.unwrap()["result"]["order_submission"]["order_id"],
                "order-1"
            );
            let error = execute_test_trade_command(&command, &config, &mut manager).unwrap_err();
            if fault == Some("submitted") {
                assert_eq!(
                    crate::machine::classify_error(&error).code,
                    "trade_reconciliation_required"
                );
            } else {
                assert!(error.to_string().contains("CONFIRMATION_ALREADY_USED"));
            }
        }
        assert_eq!(
            load_confirmation(confirmation_id)
                .unwrap()
                .unwrap()
                .consumed_at_epoch
                .is_some(),
            fault.is_none()
        );
        for mock in read_mocks {
            mock.assert();
        }
        first_order.assert();
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn overlapping_confirmations_submit_once() {
        for side in ["buy", "sell"] {
            assert_overlapping_confirmations(side, false, None);
        }
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn contended_confirmation_cannot_become_a_retry_but_a_later_call_reuses_the_key() {
        for side in ["buy", "sell"] {
            assert_overlapping_confirmations(side, true, None);
        }
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn overlapping_confirmations_do_not_replay_after_known_success_save_failures() {
        for side in ["buy", "sell"] {
            for fault in ["submitted", "consumed"] {
                assert_overlapping_confirmations(side, false, Some(fault));
            }
        }
    }

    #[test]
    fn unsupported_fractional_sell_stops_before_quote_or_confirmation() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut server = Server::new();
        let _channel_guard = TestChannelGuard::for_server(&server);
        let _cfg_guard = EnvGuard::set("SC_CONFIG_DIR", tmp.path().to_string_lossy().to_string());
        let config = sample_config();
        ensure_runtime_dpop_key(&config);
        let mut manager = SessionManager::new(&config).unwrap();
        manager
            .save_active(&sample_stored_session(crate::channel::current_env()))
            .unwrap();
        let resolve = mock_trade_read(
            &mut server,
            "ResolveBrokerIds",
            json!({"id": "person-1"}),
            json!({"data":{"account":{"id":"person-1","brokerPortfolios":[{"id":"portfolio-1", "configuration": "SINGLE"}]}}})
                .to_string(),
        );
        let mut response: Value =
            serde_json::from_str(&trade_preparation_tradability_response("MUNC")).unwrap();
        response["data"]["account"]["brokerPortfolio"]["featureFlags"]["fractionalOrderQuantity"] =
            json!(false);
        let tradability = mock_trade_read(
            &mut server,
            "getTradingTradability",
            json!({"portfolioId":"portfolio-1"}),
            response.to_string(),
        );
        let quote = server
            .mock("POST", "/")
            .match_body(Matcher::Regex("getSecurityTick".into()))
            .expect(0)
            .create();
        let order = server
            .mock("POST", "/")
            .match_body(Matcher::Regex("mutation placeOrder".into()))
            .expect(0)
            .create();
        let error = execute_test_trade_command(
            "sc broker trade sell --isin US0000000001 --shares 1.5 --json",
            &config,
            &mut manager,
        )
        .unwrap_err();
        let classified = crate::machine::classify_error(&error);
        assert_eq!(
            classified.code, "trade_fractional_sell_unsupported",
            "{error:#}"
        );
        assert_eq!(classified.exit_code, 10);
        assert!(!tmp.path().join("trade_confirmation_v2.json").exists());
        resolve.assert();
        tradability.assert();
        quote.assert();
        order.assert();
    }

    fn fractional_sell_response(
        venue: &str,
        sellable: &str,
        flag: Option<Value>,
        instrument_eligible: bool,
    ) -> String {
        let mut response: Value =
            serde_json::from_str(&trade_preparation_tradability_response(venue)).unwrap();
        let portfolio = &mut response["data"]["account"]["brokerPortfolio"];
        portfolio["security"]["id"] = json!("US0000000001");
        if instrument_eligible {
            portfolio["security"]["featuresByVenue"] = json!([{
                "venue": "SEIX", "features": {"isFractionalTradingEligible": true}
            }]);
        }
        if let Some(flag) = flag {
            portfolio["featureFlags"]["fractionalOrderQuantity"] = flag;
        }
        for entry in portfolio["security"]["inventory"]["position"]["sellableByVenue"]
            .as_array_mut()
            .unwrap()
        {
            entry["sellable"] = json!("EXACT_SELLABLE");
        }
        response.to_string().replace("\"EXACT_SELLABLE\"", sellable)
    }

    fn assert_fractional_sell_flow(
        venue: &str,
        shares: &str,
        sellable: &str,
        flag: Option<Value>,
        drift: Option<(&str, Option<Value>)>,
        instrument_eligible: bool,
    ) {
        let tmp = tempfile::tempdir().unwrap();
        let mut server = Server::new();
        let _channel_guard = TestChannelGuard::for_server(&server);
        let _cfg_guard = EnvGuard::set("SC_CONFIG_DIR", tmp.path().to_string_lossy().to_string());
        let config = sample_config();
        ensure_runtime_dpop_key(&config);
        let mut manager = SessionManager::new(&config).unwrap();
        manager
            .save_active(&sample_stored_session(crate::channel::current_env()))
            .unwrap();
        let resolve = server.mock("POST", "/").match_body(Matcher::Regex("ResolveBrokerIds".into()))
            .with_status(200).with_header("content-type", "application/json")
            .with_body(json!({"data":{"account":{"id":"person-1","brokerPortfolios":[{"id":"portfolio-1", "configuration": "SINGLE"}]}}}).to_string())
            .expect(2).create();
        let first = mock_trade_read(
            &mut server,
            "getTradingTradability",
            json!({"portfolioId":"portfolio-1"}),
            fractional_sell_response(venue, sellable, flag.clone(), instrument_eligible),
        );
        let mut tick: Value =
            serde_json::from_str(&trade_preparation_tick_response(100.0)).unwrap();
        tick["data"]["account"]["brokerPortfolio"]["security"]["quoteTick"]["venue"] =
            json!(if venue == "SEIX" { "SEIX" } else { "MUNC" });
        tick["data"]["account"]["brokerPortfolio"]["security"]["id"] = json!("US0000000001");
        tick["data"]["account"]["brokerPortfolio"]["security"]["isin"] = json!("US0000000001");
        let quote = server
            .mock("POST", "/")
            .match_body(Matcher::Regex("getSecurityTick".into()))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(tick.to_string())
            .expect(if drift.is_some() { 1 } else { 2 })
            .create();
        let canonical = SellQuantity::parse(shares).unwrap().to_string();
        let quantity_pattern = format!("\"numberOfShares\":{}[,}}]", canonical.replace('.', "\\."));
        let costs = server
            .mock("POST", "/")
            .match_body(Matcher::AllOf(vec![
                Matcher::Regex("getSingleTradeExAnteCost".into()),
                Matcher::Regex(quantity_pattern.clone()),
            ]))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(trade_preparation_ex_ante_response())
            .expect(if drift.is_some() { 1 } else { 2 })
            .create();
        let order = server.mock("POST", "/").match_body(Matcher::AllOf(vec![Matcher::Regex("mutation placeOrder".into()), Matcher::Regex(quantity_pattern)]))
            .with_status(200).with_header("content-type", "application/json")
            .with_body(json!({"data":{"placeOrder":{"brokerPortfolio":{"id":"portfolio-1"},"orderData":{"orderId":"sell-order","isMarketable":true}}}}).to_string())
            .expect(usize::from(drift.is_none())).create();
        let preview = execute_test_trade_command(
            &format!(
                "sc broker trade sell --isin US0000000001 --shares {shares} --venue {venue} --json"
            ),
            &config,
            &mut manager,
        )
        .unwrap();
        assert_eq!(
            SellQuantity::parse(preview["result"]["calculation"]["shares"].as_str().unwrap())
                .unwrap(),
            SellQuantity::parse(shares).unwrap()
        );
        assert_eq!(
            preview["result"]["calculation"]["is_whole_position_sold"],
            SellQuantity::parse(shares).unwrap() == SellQuantity::parse(sellable).unwrap()
        );
        first.assert();
        first.remove();
        let confirmation_id = preview["confirmation"]["id"].as_str().unwrap();
        let stored = load_confirmation(confirmation_id).unwrap().unwrap();
        assert_eq!(stored.phase1_input.shares.as_deref(), Some(shares));
        let (fresh_sellable, fresh_flag) = drift.clone().unwrap_or((sellable, flag));
        let fresh = mock_trade_read(
            &mut server,
            "getTradingTradability",
            json!({"portfolioId":"portfolio-1"}),
            fractional_sell_response(venue, fresh_sellable, fresh_flag, instrument_eligible),
        );
        let attempt_file = tmp.path().join("trade_confirmation_v2.json");
        let existing_attempt = if drift.is_some() {
            crate::broker::trade::confirmation::record_submission_state(
                &TradeStateLock::acquire().unwrap(),
                confirmation_id,
                SubmissionState::InFlight {},
            )
            .unwrap();
            crate::broker::trade::confirmation::record_submission_state(
                &TradeStateLock::acquire().unwrap(),
                confirmation_id,
                SubmissionState::Retryable {},
            )
            .unwrap();
            Some(std::fs::read(&attempt_file).unwrap())
        } else {
            None
        };
        let result = execute_test_trade_command(
            preview["confirmation"]["phase_2_command_template_json"]
                .as_str()
                .unwrap(),
            &config,
            &mut manager,
        );
        if let Some(bytes) = existing_attempt {
            let error = result.unwrap_err();
            assert_eq!(
                crate::machine::classify_error(&error).code,
                "trade_reconciliation_required",
                "{error:#}"
            );
            let classified = crate::machine::classify_error(&error);
            assert!(classified.hints.join(" ").contains("broker trade reset"));
            assert!(!classified.hints.join(" ").contains("request a new preview"));
            assert!(crate::machine::human_error_message(&error).contains(confirmation_id));
            assert!(
                load_confirmation(confirmation_id)
                    .unwrap()
                    .unwrap()
                    .consumed_at_epoch
                    .is_none()
            );
            assert_eq!(std::fs::read(attempt_file).unwrap(), bytes);
        } else {
            assert_eq!(
                result.unwrap()["result"]["order_submission"]["order_id"],
                "sell-order"
            );
            assert!(
                load_confirmation(confirmation_id)
                    .unwrap()
                    .unwrap()
                    .consumed_at_epoch
                    .is_some()
            );
        }
        resolve.assert();
        fresh.assert();
        quote.assert();
        costs.assert();
        order.assert();
    }

    #[test]
    fn fractional_sell_preserves_liquidation_unknown_policy_and_exact_wire_quantities() {
        for venue in ["MUNC", "SEIX", "XETR"] {
            for (shares, sellable, flag) in [
                ("2.500", "2.5", Some(json!(false))),
                ("2", "2.5", Some(json!(false))),
                ("1.5", "2.5", None),
                ("1.5", "2.5", Some(json!("false"))),
                ("1.000001", "2.50000000000000001", Some(json!(true))),
            ] {
                assert_fractional_sell_flow(venue, shares, sellable, flag, None, false);
            }
        }
    }

    #[test]
    fn eligible_eix_sell_preserves_bounded_liquidation_and_deferred_policy() {
        for (shares, sellable, flag) in [
            ("1.000001", "1.000001", Some(json!(true))),
            ("2.5", "2.5", Some(json!(false))),
            ("1.5", "2.5", None),
            ("1.5", "2.5", Some(json!("false"))),
            ("+.25e1", "2.5", Some(json!(true))),
            ("15e-1", "2.5", Some(json!(true))),
        ] {
            assert_fractional_sell_flow("SEIX", shares, sellable, flag, None, true);
        }
    }

    #[test]
    fn fractional_sell_confirmation_rechecks_capability_and_inventory_without_mutating_state() {
        assert_fractional_sell_flow(
            "SEIX",
            "1.5",
            "2.5",
            Some(json!(true)),
            Some(("2.5", Some(json!(false)))),
            true,
        );
        assert_fractional_sell_flow(
            "MUNC",
            "2.5",
            "2.5",
            Some(json!(false)),
            Some(("3.5", Some(json!(false)))),
            false,
        );
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum StopLimitFlowOutcome {
        Submit,
        LimitMismatch,
        StopMismatch,
        TypeMismatch,
        PriceFormatMismatch,
        SizingFormatMismatch,
        Expired,
        Consumed,
        SizingDrift,
        BelowOneShare,
        CostsDrift,
        ComplianceDrift,
        MissingAcknowledgement,
        PreviewNotionalBlocked,
        ConfirmNotionalBlocked,
        FreshQuoteNotionalBlocked,
        StaleQuote,
    }

    fn assert_stop_limit_flow(
        side: TradeSide,
        amount_buy: bool,
        require_ack: bool,
        full_position: bool,
        outcome: StopLimitFlowOutcome,
    ) {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut server = Server::new();
        let _channel_guard = TestChannelGuard::for_server(&server);
        let _cfg_guard = EnvGuard::set("SC_CONFIG_DIR", tmp.path().to_string_lossy().to_string());
        let mut config = sample_config();
        // The exact estimate passes; this cap deliberately does not bound the limit-priced fill.
        config.trade_controls = Some(crate::config::TradeControlsConfig {
            max_order_notional: Some(if side.is_buy() { "945" } else { "237.5" }.to_string()),
            ..Default::default()
        });
        if outcome == StopLimitFlowOutcome::PreviewNotionalBlocked {
            config.trade_controls.as_mut().unwrap().max_order_notional =
                Some("944.9999".to_string());
        }
        ensure_runtime_dpop_key(&config);
        let mut session_manager = SessionManager::new(&config).expect("session");
        session_manager
            .save_active(&sample_stored_session(crate::channel::current_env()))
            .expect("save session");

        let (sizing, stop, limit, shares, volume) = match side {
            TradeSide::Buy => (
                if amount_buy {
                    "--amount 1000"
                } else {
                    "--shares 9"
                },
                105.0,
                110.0,
                json!(9),
                945.0,
            ),
            TradeSide::Sell => ("--shares 2.5", 95.0, 90.0, json!(2.5), 237.5),
        };
        let command = format!(
            "sc broker trade {} --isin DE0007100000 {sizing} --order-type stop-limit --stop-price {stop} --limit-price {limit} --venue xetra --json",
            side_label(side)
        );
        // Catch any placement, including one with wrong variables or headers.
        let unexpected_placement = server
            .mock("POST", "/")
            .match_body(Matcher::Regex("placeOrder".to_string()))
            .with_status(500)
            .expect(0)
            .create();

        let mut tradability: Value =
            serde_json::from_str(&trade_preparation_tradability_response("XETR")).unwrap();
        if full_position {
            tradability["data"]["account"]["brokerPortfolio"]["security"]["inventory"]["position"]
                ["sellableByVenue"][1]["sellable"] = json!(2.5);
        }
        if require_ack {
            let portfolio = &mut tradability["data"]["account"]["brokerPortfolio"];
            portfolio["suitabilityStatuses"] = json!([{"suitabilityType": "COMPLEX_INSTRUMENT", "result": "UNSUITABLE", "suitabilityId": "suit-ci-1"}]);
            portfolio["security"]["requiredSuitability"] = json!({"suitabilityType": "COMPLEX_INSTRUMENT", "actionWhenUnsuitable": "PROCEED_TO_ORDER_FLOW"});
        }
        let warning_response = json!({"data": {"brokerAppropriatenessWarning": {
            "version": "warning-1", "locale": "en-DE", "promptText": "Please review these risks.", "acknowledgementText": "I understand the risks."
        }}}).to_string();
        let mut tick: Value =
            serde_json::from_str(&trade_preparation_tick_response(100.0)).unwrap();
        if outcome == StopLimitFlowOutcome::StaleQuote {
            tick["data"]["account"]["brokerPortfolio"]["security"]["quoteTick"]["isOutdated"] =
                json!(true);
        }
        let ex_ante_variables = json!({
            "personId": "person-1", "portfolioId": "portfolio-1", "isin": "DE0007100000",
            "side": side.as_graphql(), "venue": "XETR", "numberOfShares": shares,
            "estimatedOrderVolume": volume, "isWholePositionSold": full_position,
        });
        let resolve_response = json!({"data": {"account": {"id": "person-1", "brokerPortfolios": [{"id": "portfolio-1", "configuration": "SINGLE"}]}}}).to_string();
        let mut preview_mocks = vec![
            mock_trade_read(
                &mut server,
                "ResolveBrokerIds",
                json!({"id": "person-1"}),
                resolve_response.clone(),
            ),
            mock_trade_read(
                &mut server,
                "getTradingTradability",
                json!({"personId": "person-1", "portfolioId": "portfolio-1", "isin": "DE0007100000"}),
                tradability.to_string(),
            ),
            mock_trade_read(
                &mut server,
                "getSecurityTick",
                json!({"personId": "person-1", "portfolioId": "portfolio-1", "isin": "DE0007100000", "source": "XETR", "includeYearToDate": false}),
                tick.to_string(),
            ),
        ];
        if require_ack {
            preview_mocks.push(mock_trade_read(
                &mut server,
                "getBrokerAppropriatenessWarning",
                json!({"locale": "en-DE"}),
                warning_response.clone(),
            ));
        }
        let preview_costs = server
            .mock("POST", "/")
            .match_body(graphql_variables_matcher(
                "getSingleTradeExAnteCost",
                ex_ante_variables.clone(),
            ))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(trade_preparation_ex_ante_response())
            .expect(if outcome == StopLimitFlowOutcome::StaleQuote {
                0
            } else {
                1
            })
            .create();
        let preview = execute_test_trade_command(&command, &config, &mut session_manager);
        for mock in preview_mocks {
            mock.assert();
            mock.remove();
        }
        preview_costs.assert();
        preview_costs.remove();
        unexpected_placement.assert();
        if matches!(
            outcome,
            StopLimitFlowOutcome::PreviewNotionalBlocked | StopLimitFlowOutcome::StaleQuote
        ) {
            let message = preview.expect_err("blocked preview").to_string();
            assert!(
                message.contains(if outcome == StopLimitFlowOutcome::StaleQuote {
                    "outdated"
                } else {
                    "LOCAL_TRADE_CONTROL"
                }),
                "{message}"
            );
            return;
        }
        let preview = preview.expect("preview");
        assert_eq!(preview["result"]["intent"]["order_type"], "stop-limit");
        assert_eq!(
            preview["result"]["intent"]["limit_price"],
            limit.to_string()
        );
        assert_eq!(preview["result"]["intent"]["stop_price"], stop.to_string());
        assert_eq!(
            preview["result"]["calculation"]["estimated_order_volume"],
            volume.to_string()
        );
        assert_eq!(
            preview["result"]["calculation"]["estimate_price_basis"],
            "stop_price"
        );
        assert_eq!(
            preview["result"]["calculation"]["is_whole_position_sold"],
            full_position
        );
        assert_eq!(preview["result"]["order_submission"]["submitted"], false);
        assert_eq!(
            preview["confirmation"]["requires_appropriateness_warning_acknowledgement"],
            require_ack
        );
        let confirmation_id = preview["confirmation"]["id"].as_str().unwrap();
        let mut stored = load_confirmation(confirmation_id)
            .unwrap()
            .expect("stored preview");
        assert_eq!(stored.order_type, "stop-limit");
        assert_eq!(
            stored.phase1_input.limit_price.as_deref(),
            Some(limit.to_string().as_str())
        );
        assert_eq!(
            stored.phase1_input.stop_price.as_deref(),
            Some(stop.to_string().as_str())
        );
        let mut replay = preview["confirmation"]["phase_2_command_template_json"]
            .as_str()
            .unwrap()
            .to_string();
        match outcome {
            StopLimitFlowOutcome::LimitMismatch => {
                replay = replay.replace("--limit-price 110", "--limit-price 111")
            }
            StopLimitFlowOutcome::StopMismatch => {
                replay = replay.replace("--stop-price 105", "--stop-price 106")
            }
            StopLimitFlowOutcome::TypeMismatch => {
                replay = replay
                    .replace("--order-type stop-limit", "--order-type stop")
                    .replace(" --limit-price 110", "")
            }
            StopLimitFlowOutcome::PriceFormatMismatch => {
                replay = replay.replace("--limit-price 110", "--limit-price 110.00")
            }
            StopLimitFlowOutcome::SizingFormatMismatch => {
                replay = replay.replace("--amount 1000", "--amount 1000.00")
            }
            StopLimitFlowOutcome::Expired => {
                stored.expires_at_epoch = current_epoch_seconds() - 1;
                stored.created_at_epoch = stored.expires_at_epoch - CONFIRMATION_TTL_SECONDS;
                upsert_confirmation(
                    &TradeStateLock::acquire().unwrap(),
                    stored.clone(),
                    current_epoch_seconds(),
                )
                .unwrap();
            }
            StopLimitFlowOutcome::Consumed => {
                let state = TradeStateLock::acquire().unwrap();
                crate::broker::trade::confirmation::record_submission_state(
                    &state,
                    confirmation_id,
                    SubmissionState::InFlight {},
                )
                .unwrap();
                crate::broker::trade::confirmation::record_submission_state(
                    &state,
                    confirmation_id,
                    SubmissionState::Submitted {
                        order_id: "order-1".into(),
                        is_marketable: None,
                    },
                )
                .unwrap();
                mark_confirmation_consumed(&state, confirmation_id, current_epoch_seconds())
                    .unwrap();
            }
            StopLimitFlowOutcome::MissingAcknowledgement => {
                replay = replay.replace(" --acknowledge-appropriateness-warning", "")
            }
            StopLimitFlowOutcome::ConfirmNotionalBlocked => {
                config.trade_controls.as_mut().unwrap().max_order_notional =
                    Some("944.9999".to_string())
            }
            _ => {}
        }
        let early_rejection = matches!(
            outcome,
            StopLimitFlowOutcome::LimitMismatch
                | StopLimitFlowOutcome::StopMismatch
                | StopLimitFlowOutcome::TypeMismatch
                | StopLimitFlowOutcome::PriceFormatMismatch
                | StopLimitFlowOutcome::SizingFormatMismatch
                | StopLimitFlowOutcome::Expired
                | StopLimitFlowOutcome::Consumed
        );
        let mut confirm_mocks = Vec::new();
        if !early_rejection {
            let mut fresh_tradability = tradability;
            if outcome == StopLimitFlowOutcome::ComplianceDrift {
                fresh_tradability["data"]["account"]["brokerPortfolio"]["suitabilityStatuses"][0]
                    ["result"] = json!("SUITABLE");
            }
            let fresh_mid = match outcome {
                StopLimitFlowOutcome::SizingDrift => 120.0,
                StopLimitFlowOutcome::BelowOneShare => 2000.0,
                StopLimitFlowOutcome::FreshQuoteNotionalBlocked => 106.0,
                _ => 100.0,
            };
            let mut fresh_ex_ante = ex_ante_variables;
            if outcome == StopLimitFlowOutcome::SizingDrift {
                fresh_ex_ante["numberOfShares"] = json!(8);
                fresh_ex_ante["estimatedOrderVolume"] = json!(880.0);
            } else if outcome == StopLimitFlowOutcome::FreshQuoteNotionalBlocked {
                fresh_ex_ante["estimatedOrderVolume"] = json!(963.0);
            }
            let mut costs: Value =
                serde_json::from_str(&trade_preparation_ex_ante_response()).unwrap();
            if outcome == StopLimitFlowOutcome::CostsDrift {
                costs["data"]["account"]["brokerPortfolio"]["singleTradeExAnteCosts"]["ongoingCosts"]
                    ["serviceCosts"]["amount"] = json!(0.1);
            }
            confirm_mocks.extend([
                mock_trade_read(&mut server, "ResolveBrokerIds", json!({"id": "person-1"}), resolve_response),
                mock_trade_read(&mut server, "getTradingTradability", json!({"personId": "person-1", "portfolioId": "portfolio-1", "isin": "DE0007100000"}), fresh_tradability.to_string()),
                mock_trade_read(&mut server, "getSecurityTick", json!({"personId": "person-1", "portfolioId": "portfolio-1", "isin": "DE0007100000", "source": "XETR", "includeYearToDate": false}), trade_preparation_tick_response(fresh_mid)),
            ]);
            if outcome != StopLimitFlowOutcome::BelowOneShare {
                confirm_mocks.push(mock_trade_read(
                    &mut server,
                    "getSingleTradeExAnteCost",
                    fresh_ex_ante,
                    costs.to_string(),
                ));
            }
            if require_ack && outcome != StopLimitFlowOutcome::ComplianceDrift {
                confirm_mocks.push(mock_trade_read(
                    &mut server,
                    "getBrokerAppropriatenessWarning",
                    json!({"locale": "en-DE"}),
                    warning_response,
                ));
            }
        }
        let mut input = json!({"isin": "DE0007100000", "side": side.as_graphql(), "numberOfShares": shares, "currency": "EUR", "venue": "XETR", "limitPrice": limit, "stopPrice": stop});
        if require_ack {
            input["appropriatenessId"] = json!("suit-ci-1");
            input["acknowledgedAppropriatenessWarningVersion"] = json!("warning-1");
        }
        let placement = server.mock("POST", "/")
            .match_header("authorization", expected_authorization_header())
            .match_header("x-sc-order-origin", "CLI")
            .match_header("x-sc-idempotency-id", Matcher::Regex("^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$".to_string()))
            .match_body(graphql_variables_matcher("placeOrder", json!({"portfolioId": "portfolio-1", "isBuy": side.is_buy(), "input": input})))
            .with_status(200).with_header("content-type", "application/json")
            .with_body(json!({"data": {"placeOrder": {"brokerPortfolio": {"id": "portfolio-1"}, "orderData": {"orderId": "order-stop-limit", "isMarketable": false}}}}).to_string())
            .expect(if outcome == StopLimitFlowOutcome::Submit { 1 } else { 0 }).create();
        let confirmed = execute_test_trade_command(&replay, &config, &mut session_manager);
        if outcome == StopLimitFlowOutcome::Submit {
            let confirmed = confirmed.expect("confirmed placement");
            assert_eq!(
                confirmed["result"]["order_submission"]["order_id"],
                "order-stop-limit"
            );
            assert!(
                load_confirmation(confirmation_id)
                    .unwrap()
                    .unwrap()
                    .consumed_at_epoch
                    .is_some()
            );
            let err = execute_test_trade_command(&replay, &config, &mut session_manager)
                .expect_err("cannot reuse confirmation");
            assert!(err.to_string().contains("CONFIRMATION_ALREADY_USED"));
        } else {
            let error = confirmed.expect_err("blocked confirmation");
            let message = error.to_string();
            let expected = match outcome {
                StopLimitFlowOutcome::Expired => "CONFIRMATION_EXPIRED",
                StopLimitFlowOutcome::Consumed => "CONFIRMATION_ALREADY_USED",
                StopLimitFlowOutcome::MissingAcknowledgement => {
                    "CONFIRMATION_APPROPRIATENESS_WARNING_ACK_REQUIRED"
                }
                StopLimitFlowOutcome::ConfirmNotionalBlocked
                | StopLimitFlowOutcome::FreshQuoteNotionalBlocked => "LOCAL_TRADE_CONTROL",
                StopLimitFlowOutcome::BelowOneShare => "ORDER_SIZE_BELOW_ONE_SHARE",
                _ => "CONFIRMATION_FIELDS_MISMATCH",
            };
            assert!(message.contains(expected), "{outcome:?}: {message}");
            if outcome == StopLimitFlowOutcome::BelowOneShare {
                assert_below_one_share_recovery(&error);
                assert_recovery_preview_inputs(&replay, confirmation_id);
                assert!(
                    load_confirmation(confirmation_id)
                        .unwrap()
                        .unwrap()
                        .consumed_at_epoch
                        .is_none()
                );
            }
        }
        for mock in confirm_mocks {
            mock.assert();
        }
        placement.assert();
        unexpected_placement.assert();
    }

    #[test]
    fn confirmation_price_rise_below_one_share_requires_a_new_preview() {
        assert_stop_limit_flow(
            TradeSide::Buy,
            true,
            false,
            false,
            StopLimitFlowOutcome::BelowOneShare,
        );
        assert_stop_limit_flow(
            TradeSide::Buy,
            true,
            true,
            false,
            StopLimitFlowOutcome::BelowOneShare,
        );
    }

    #[test]
    fn stop_limit_preview_and_confirm_cover_amount_shares_and_decimal_sells() {
        assert_stop_limit_flow(
            TradeSide::Buy,
            true,
            false,
            false,
            StopLimitFlowOutcome::Submit,
        );
        assert_stop_limit_flow(
            TradeSide::Buy,
            false,
            true,
            false,
            StopLimitFlowOutcome::Submit,
        );
        assert_stop_limit_flow(
            TradeSide::Sell,
            false,
            false,
            false,
            StopLimitFlowOutcome::Submit,
        );
        assert_stop_limit_flow(
            TradeSide::Sell,
            false,
            false,
            true,
            StopLimitFlowOutcome::Submit,
        );
    }

    #[test]
    fn stop_limit_confirmation_gates_prevent_placement() {
        for outcome in [
            StopLimitFlowOutcome::LimitMismatch,
            StopLimitFlowOutcome::StopMismatch,
            StopLimitFlowOutcome::TypeMismatch,
            StopLimitFlowOutcome::PriceFormatMismatch,
            StopLimitFlowOutcome::SizingFormatMismatch,
            StopLimitFlowOutcome::Expired,
            StopLimitFlowOutcome::Consumed,
            StopLimitFlowOutcome::SizingDrift,
            StopLimitFlowOutcome::CostsDrift,
            StopLimitFlowOutcome::PreviewNotionalBlocked,
            StopLimitFlowOutcome::ConfirmNotionalBlocked,
            StopLimitFlowOutcome::StaleQuote,
        ] {
            assert_stop_limit_flow(TradeSide::Buy, true, false, false, outcome);
        }
        assert_stop_limit_flow(
            TradeSide::Buy,
            false,
            false,
            false,
            StopLimitFlowOutcome::FreshQuoteNotionalBlocked,
        );
        assert_stop_limit_flow(
            TradeSide::Buy,
            false,
            true,
            false,
            StopLimitFlowOutcome::MissingAcknowledgement,
        );
        assert_stop_limit_flow(
            TradeSide::Buy,
            false,
            true,
            false,
            StopLimitFlowOutcome::ComplianceDrift,
        );
    }

    fn sample_result_payload() -> Value {
        json!({
            "intent": {
                "side": "buy",
                "isin": "DE0007100000",
                "amount": "500",
                "order_type": "market",
                "venue_override": Value::Null,
                "locale": "en_DE"
            },
            "market_quote": {
                "ask_price": "50.5000",
                "bid_price": "50.4000",
                "mid_price": "50.4561",
                "currency": "EUR",
                "is_outdated": false,
                "timestamp_utc": "2026-03-10T19:25:29.000Z"
            },
            "calculation": {
                "sizing_price_basis": "ask_price",
                "sizing_price": "50.5000",
                "estimate_price_basis": "ask_price",
                "estimate_price": "50.5000",
                "shares": "9",
                "estimated_order_volume_raw": "454.5000",
                "estimated_order_volume": "454.5000"
            },
            "tradability": {
                "status": "TRADABLE_WITHOUT_APPROPRIATENESS",
                "selected_venue": "SEIX",
                "selected_venue_label": "European Investor Exchange (EIX)",
                "selected_venue_status": "TRADABLE_WITHOUT_APPROPRIATENESS",
                "selected_venue_unavailability_reason": Value::Null,
                "requires_appropriateness": false,
                "tradable": true
            },
            "suitability": {
                "source": "not_required",
                "type": Value::Null,
                "status": "NOT_REQUIRED",
                "action_when_unsuitable": Value::Null,
                "questionnaire_required": false,
                "questionnaire_reason": Value::Null,
                "requires_appropriateness_warning_acknowledgement": false,
                "acknowledgement_flag": Value::Null
            },
            "warning": Value::Null,
            "price_warnings": {
                "items": []
            },
            "ex_ante_costs": {
                "id": "cost-id",
                "entryCosts": {
                    "serviceCosts": {"amount": 0.12, "percentage": 0.00026},
                    "productCosts": {"amount": 0.34, "percentage": 0.00075},
                    "total": {"amount": 0.46, "percentage": 0.00101}
                },
                "ongoingCosts": {
                    "serviceCosts": {"amount": 0.05, "percentage": 0.00011},
                    "productCosts": {"amount": 0.07, "percentage": 0.00015},
                    "total": {"amount": 0.12, "percentage": 0.00026}
                },
                "exitCosts": {
                    "serviceCosts": {"amount": 0.08, "percentage": 0.00018},
                    "productCosts": {"amount": 0.09, "percentage": 0.00019},
                    "total": {"amount": 0.17, "percentage": 0.00037}
                },
                "effectOnReturn": {
                    "initialYearCosts": {"amount": 0.46, "percentage": 0.00101},
                    "followingYearsCosts": {"amount": 0.12, "percentage": 0.00026},
                    "finalYearCosts": {"amount": 0.17, "percentage": 0.00037}
                },
                "incidentalCosts": {"amount": 0.03, "percentage": 0.00007},
                "fiveYearsCosts": {"amount": 2.50, "percentage": 0.00550}
            },
            "regulatory_disclosures": {
                "market_data_notice": MARKET_DATA_NOTICE,
                "execution_instruction": "I instruct Scalable Capital to place this order for execution on European Investor Exchange (EIX) valid for up to 360 days.",
                "ex_ante_costs_notice": BUY_EX_ANTE_COSTS_NOTICE
            },
            "document_links": {
                "client_documents": {
                    "label": "Client documents",
                    "url": CLIENT_DOCUMENTS_URL
                },
                "primary_kid": {
                    "label": "Key information document (KID)",
                    "url": "https://example.test/primary-kid.pdf"
                },
                "secondary_kid": {
                    "label": "Key information document (KID)",
                    "url": "https://example.test/en-kid.pdf"
                }
            }
        })
    }

    fn sample_sell_result_payload() -> Value {
        json!({
            "intent": {
                "side": "sell",
                "isin": "DE0007100000",
                "amount": Value::Null,
                "shares": "9",
                "order_type": "market",
                "venue_override": Value::Null,
                "locale": "en_DE"
            },
            "market_quote": {
                "ask_price": "50.5000",
                "bid_price": "50.4000",
                "mid_price": "50.4561",
                "currency": "EUR",
                "is_outdated": false,
                "timestamp_utc": "2026-03-10T19:25:29.000Z"
            },
            "calculation": {
                "sizing_price_basis": "bid_price",
                "sizing_price": "50.4000",
                "estimate_price_basis": "bid_price",
                "estimate_price": "50.4000",
                "shares": "9",
                "estimated_order_volume_raw": "453.6000",
                "estimated_order_volume": "453.6000",
                "is_whole_position_sold": false
            },
            "tradability": {
                "status": "TRADABLE_WITHOUT_APPROPRIATENESS",
                "selected_venue": "MUNC",
                "selected_venue_label": "Börse München (gettex)",
                "selected_venue_status": "TRADABLE_WITHOUT_APPROPRIATENESS",
                "selected_venue_unavailability_reason": Value::Null,
                "requires_appropriateness": false,
                "tradable": true,
                "selected_venue_sellable": 9.0
            },
            "suitability": {
                "source": "not_required",
                "type": Value::Null,
                "status": "NOT_REQUIRED",
                "action_when_unsuitable": Value::Null,
                "questionnaire_required": false,
                "questionnaire_reason": Value::Null,
                "requires_appropriateness_warning_acknowledgement": false,
                "acknowledgement_flag": Value::Null
            },
            "warning": Value::Null,
            "price_warnings": {
                "items": []
            },
            "ex_ante_costs": {
                "id": "cost-id",
                "entryCosts": {
                    "serviceCosts": {"amount": 0.12, "percentage": 0.00026},
                    "productCosts": {"amount": 0.34, "percentage": 0.00075},
                    "total": {"amount": 0.46, "percentage": 0.00101}
                },
                "ongoingCosts": {
                    "serviceCosts": {"amount": 0.05, "percentage": 0.00011},
                    "productCosts": {"amount": 0.07, "percentage": 0.00015},
                    "total": {"amount": 0.12, "percentage": 0.00026}
                },
                "exitCosts": {
                    "serviceCosts": {"amount": 0.08, "percentage": 0.00018},
                    "productCosts": {"amount": 0.09, "percentage": 0.00019},
                    "total": {"amount": 0.17, "percentage": 0.00037}
                },
                "effectOnReturn": {
                    "initialYearCosts": {"amount": 0.46, "percentage": 0.00101},
                    "followingYearsCosts": {"amount": 0.12, "percentage": 0.00026},
                    "finalYearCosts": {"amount": 0.17, "percentage": 0.00037}
                },
                "incidentalCosts": {"amount": 0.03, "percentage": 0.00007},
                "fiveYearsCosts": {"amount": 2.50, "percentage": 0.00550}
            },
            "regulatory_disclosures": {
                "market_data_notice": MARKET_DATA_NOTICE,
                "execution_instruction": "I instruct Scalable Capital to place this order for execution on Börse München (gettex) valid for up to 360 days."
            },
            "document_links": {
                "client_documents": {
                    "label": "Client documents",
                    "url": CLIENT_DOCUMENTS_URL
                },
                "primary_kid": {
                    "label": "Key information document (KID)",
                    "url": "https://example.test/primary-kid.pdf"
                },
                "secondary_kid": Value::Null
            },
            "order_submission": {
                "submitted": false,
                "reason": "phase_1_preview_only"
            },
            "pre_trade_checks_passed": true
        })
    }

    fn sample_confirmation_payload() -> Value {
        json!({
            "id": "scb1_test",
            "expires_at_epoch": 1_777_777_777
        })
    }

    fn find_field<'a>(presentation: &'a Value, path: &str) -> Option<&'a Value> {
        presentation
            .get("sections")?
            .as_object()?
            .values()
            .find_map(|section| {
                section
                    .get("fields")
                    .and_then(Value::as_array)
                    .and_then(|fields| {
                        fields
                            .iter()
                            .find(|field| field.get("path").and_then(Value::as_str) == Some(path))
                    })
            })
    }

    #[test]
    fn phase1_presentation_has_order_and_schema() {
        let presentation =
            build_phase1_presentation(&sample_result_payload(), &sample_confirmation_payload())
                .expect("presentation should build");

        assert_eq!(
            presentation.get("format").and_then(Value::as_str),
            Some(PHASE1_PRESENTATION_FORMAT)
        );
        assert_eq!(
            presentation
                .get("section_order")
                .and_then(Value::as_array)
                .map(|v| v.len()),
            Some(phase1_presentation_sections(TradeSide::Buy).len())
        );
        let field = find_field(&presentation, "/result/intent/isin").expect("field should exist");
        assert_eq!(field.get("label").and_then(Value::as_str), Some("ISIN"));
        assert_eq!(
            field.get("value").and_then(Value::as_str),
            Some("DE0007100000")
        );
        assert_eq!(
            field.get("value_type").and_then(Value::as_str),
            Some("string")
        );

        let required_leaf_paths = presentation
            .get("required_leaf_paths")
            .and_then(Value::as_array)
            .expect("required leaf paths");
        assert!(
            required_leaf_paths.iter().any(|item| item.as_str()
                == Some("/result/ex_ante_costs/entryCosts/serviceCosts/amount"))
        );
        assert!(
            required_leaf_paths.iter().any(|item| item.as_str()
                == Some("/result/ex_ante_costs/entryCosts/productCosts/amount"))
        );
    }

    #[test]
    fn phase1_presentation_fails_on_missing_required_path() {
        let mut result = sample_result_payload();
        result
            .as_object_mut()
            .expect("object")
            .remove("tradability");

        let err = build_phase1_presentation(&result, &sample_confirmation_payload())
            .expect_err("should fail");
        assert!(err.to_string().contains(PRESENTATION_MAPPING_INCOMPLETE));
    }

    #[test]
    fn phase1_presentation_fails_on_missing_ex_ante_required_leaf() {
        let mut result = sample_result_payload();
        let ex_ante_costs = result
            .as_object_mut()
            .expect("object")
            .get_mut("ex_ante_costs")
            .expect("ex ante costs")
            .as_object_mut()
            .expect("ex ante costs object");
        let ongoing_costs = ex_ante_costs
            .get_mut("ongoingCosts")
            .expect("ongoing costs")
            .as_object_mut()
            .expect("ongoing costs object");
        let service_costs = ongoing_costs
            .get_mut("serviceCosts")
            .expect("service costs")
            .as_object_mut()
            .expect("service costs object");
        service_costs.remove("amount");

        let err = build_phase1_presentation(&result, &sample_confirmation_payload())
            .expect_err("should fail");
        assert!(
            err.to_string()
                .contains("/result/ex_ante_costs/ongoingCosts/serviceCosts/amount")
        );
    }

    #[test]
    fn phase1_presentation_allows_null_entry_costs_in_result_payload() {
        let mut result = sample_result_payload();
        result["ex_ante_costs"]["entryCosts"] = Value::Null;

        let presentation =
            build_phase1_presentation(&result, &sample_confirmation_payload()).expect("build");
        assert!(
            find_field(
                &presentation,
                "/result/ex_ante_costs/entryCosts/serviceCosts/amount",
            )
            .is_none()
        );

        let required_leaf_paths = presentation
            .get("required_leaf_paths")
            .and_then(Value::as_array)
            .expect("required leaf paths");
        assert!(
            !required_leaf_paths.iter().any(|item| item.as_str()
                == Some("/result/ex_ante_costs/entryCosts/serviceCosts/amount"))
        );
    }

    #[test]
    fn phase1_presentation_omits_null_effect_on_return_sell_fields_in_result_payload() {
        let mut result = sample_sell_result_payload();
        result["ex_ante_costs"]["effectOnReturn"]["initialYearCosts"] = Value::Null;
        result["ex_ante_costs"]["effectOnReturn"]["followingYearsCosts"] = Value::Null;

        let presentation =
            build_phase1_presentation(&result, &sample_confirmation_payload()).expect("build");
        assert!(
            find_field(
                &presentation,
                "/result/ex_ante_costs/effectOnReturn/initialYearCosts/amount",
            )
            .is_none()
        );
        assert!(
            find_field(
                &presentation,
                "/result/ex_ante_costs/effectOnReturn/followingYearsCosts/amount",
            )
            .is_none()
        );
        assert!(
            find_field(
                &presentation,
                "/result/ex_ante_costs/effectOnReturn/finalYearCosts/amount",
            )
            .is_some()
        );

        let required_leaf_paths = presentation
            .get("required_leaf_paths")
            .and_then(Value::as_array)
            .expect("required leaf paths");
        assert!(!required_leaf_paths.iter().any(|item| item.as_str()
            == Some("/result/ex_ante_costs/effectOnReturn/initialYearCosts/amount")));
        assert!(!required_leaf_paths.iter().any(|item| item.as_str()
            == Some("/result/ex_ante_costs/effectOnReturn/followingYearsCosts/amount")));
        assert!(required_leaf_paths.iter().any(|item| item.as_str()
            == Some("/result/ex_ante_costs/effectOnReturn/finalYearCosts/amount")));
    }

    #[test]
    fn presentation_required_paths_from_presentation_fails_closed_on_missing_field() {
        let err = presentation_required_paths_from_presentation(&json!({
            "format": PHASE1_PRESENTATION_FORMAT
        }))
        .expect_err("missing required leaf paths should fail");

        assert_eq!(
            err.to_string(),
            "presentation.required_leaf_paths is missing from presentation"
        );
    }

    #[test]
    fn presentation_required_paths_from_presentation_fails_closed_on_non_array() {
        let err = presentation_required_paths_from_presentation(&json!({
            "required_leaf_paths": "nope"
        }))
        .expect_err("non-array required leaf paths should fail");

        assert_eq!(
            err.to_string(),
            "presentation.required_leaf_paths must be an array"
        );
    }

    #[test]
    fn presentation_required_paths_from_presentation_fails_closed_on_non_string_entries() {
        let err = presentation_required_paths_from_presentation(&json!({
            "required_leaf_paths": ["/result/intent/isin", 1]
        }))
        .expect_err("non-string required leaf paths should fail");

        assert_eq!(
            err.to_string(),
            "presentation.required_leaf_paths must contain only string paths"
        );
    }

    #[test]
    fn phase1_presentation_renders_nullable_warning_fields_as_null() {
        let mut result = sample_result_payload();
        result["warning"] = Value::Null;

        let presentation =
            build_phase1_presentation(&result, &sample_confirmation_payload()).expect("build");
        let field = find_field(&presentation, "/result/warning/version")
            .expect("warning field should exist");
        assert_eq!(field.get("value"), Some(&Value::Null));
        assert_eq!(
            field.get("value_type").and_then(Value::as_str),
            Some("null")
        );
        let required_leaf_paths = presentation
            .get("required_leaf_paths")
            .and_then(Value::as_array)
            .expect("required leaf paths");
        assert!(
            required_leaf_paths
                .iter()
                .any(|item| item.as_str() == Some("/result/warning/version"))
        );
    }

    #[test]
    fn phase1_presentation_keeps_intent_locale_when_warning_locale_uses_wire_format() {
        let mut result = sample_result_payload();
        result["warning"]["locale"] = json!("en-DE");

        let presentation =
            build_phase1_presentation(&result, &sample_confirmation_payload()).expect("build");
        let intent_locale = find_field(&presentation, "/result/intent/locale")
            .expect("intent locale field should exist");
        let warning_locale = find_field(&presentation, "/result/warning/locale")
            .expect("warning locale field should exist");

        assert_eq!(
            intent_locale.get("value").and_then(Value::as_str),
            Some("en_DE")
        );
        assert_eq!(
            warning_locale.get("value").and_then(Value::as_str),
            Some("en-DE")
        );
    }

    #[test]
    fn venue_labels_cover_mapped_and_unmapped_values() {
        assert_eq!(display_venue_label("MUNC"), VENUE_LABEL_GETTEX);
        assert_eq!(display_venue_label("XETR"), VENUE_LABEL_XETRA);
        assert_eq!(display_venue_label("SEIX"), VENUE_LABEL_SEIX);
        assert_eq!(display_venue_label("OTCX"), "OTCX");
    }

    #[test]
    fn buy_regulatory_disclosures_include_market_data_notice_for_xetra() {
        let disclosures = build_buy_regulatory_disclosures(VENUE_LABEL_XETRA);

        assert_eq!(
            disclosures.market_data_notice,
            "Market data: EIX, Börse München (gettex)"
        );
        assert_eq!(
            disclosures.execution_instruction,
            "I instruct Scalable Capital to place this order for execution on Xetra valid for up to 360 days."
        );
        assert_eq!(
            disclosures.ex_ante_costs_notice,
            Some(BUY_EX_ANTE_COSTS_NOTICE)
        );
    }

    #[test]
    fn buy_regulatory_disclosures_include_market_data_notice_for_eix() {
        let disclosures = build_buy_regulatory_disclosures(VENUE_LABEL_SEIX);

        assert_eq!(
            disclosures.market_data_notice,
            "Market data: EIX, Börse München (gettex)"
        );
        assert_eq!(
            disclosures.execution_instruction,
            "I instruct Scalable Capital to place this order for execution on European Investor Exchange (EIX) valid for up to 360 days."
        );
        assert_eq!(
            disclosures.ex_ante_costs_notice,
            Some(BUY_EX_ANTE_COSTS_NOTICE)
        );
    }

    #[test]
    fn sell_regulatory_disclosures_include_market_data_notice_and_execution_instruction() {
        let disclosures = build_sell_regulatory_disclosures(VENUE_LABEL_GETTEX);

        assert_eq!(
            disclosures.market_data_notice,
            "Market data: EIX, Börse München (gettex)"
        );
        assert_eq!(
            disclosures.execution_instruction,
            "I instruct Scalable Capital to place this order for execution on Börse München (gettex) valid for up to 360 days."
        );
        assert_eq!(disclosures.ex_ante_costs_notice, None);
    }

    #[test]
    fn buy_presentation_includes_regulatory_disclosures_section_after_ex_ante_costs() {
        let presentation =
            build_phase1_presentation(&sample_result_payload(), &sample_confirmation_payload())
                .expect("presentation should build");

        let section_order = presentation
            .get("section_order")
            .and_then(Value::as_array)
            .expect("section order");
        let ex_ante_idx = section_order
            .iter()
            .position(|item| item.as_str() == Some("ex_ante_costs"))
            .expect("ex-ante section");
        let price_warnings_idx = section_order
            .iter()
            .position(|item| item.as_str() == Some("price_warnings"))
            .expect("price warnings section");
        let disclosures_idx = section_order
            .iter()
            .position(|item| item.as_str() == Some("regulatory_disclosures"))
            .expect("regulatory disclosures section");
        let suitability_idx = section_order
            .iter()
            .position(|item| item.as_str() == Some("suitability"))
            .expect("suitability section");
        let document_links_idx = section_order
            .iter()
            .position(|item| item.as_str() == Some("document_links"))
            .expect("document links section");
        let confirmation_idx = section_order
            .iter()
            .position(|item| item.as_str() == Some("confirmation"))
            .expect("confirmation section");

        assert_eq!(price_warnings_idx + 1, ex_ante_idx);
        assert_eq!(suitability_idx, ex_ante_idx + 1);
        assert_eq!(disclosures_idx, suitability_idx + 1);
        assert_eq!(document_links_idx, disclosures_idx + 1);
        assert_eq!(confirmation_idx, document_links_idx + 1);
        assert!(
            find_field(
                &presentation,
                "/result/regulatory_disclosures/execution_instruction"
            )
            .is_some()
        );
        assert!(find_field(&presentation, "/result/price_warnings/items").is_some());
        assert!(find_field(&presentation, "/result/document_links/client_documents").is_some());
    }

    #[test]
    fn sell_presentation_includes_regulatory_disclosures_section_after_ex_ante_costs() {
        let presentation = build_phase1_presentation(
            &sample_sell_result_payload(),
            &sample_confirmation_payload(),
        )
        .expect("presentation should build");

        let section_order = presentation
            .get("section_order")
            .and_then(Value::as_array)
            .expect("section order");
        let ex_ante_idx = section_order
            .iter()
            .position(|item| item.as_str() == Some("ex_ante_costs"))
            .expect("ex-ante section");
        let price_warnings_idx = section_order
            .iter()
            .position(|item| item.as_str() == Some("price_warnings"))
            .expect("price warnings section");
        let disclosures_idx = section_order
            .iter()
            .position(|item| item.as_str() == Some("regulatory_disclosures"))
            .expect("regulatory disclosures section");
        let suitability_idx = section_order
            .iter()
            .position(|item| item.as_str() == Some("suitability"))
            .expect("suitability section");
        let document_links_idx = section_order
            .iter()
            .position(|item| item.as_str() == Some("document_links"))
            .expect("document links section");
        let confirmation_idx = section_order
            .iter()
            .position(|item| item.as_str() == Some("confirmation"))
            .expect("confirmation section");

        assert_eq!(price_warnings_idx + 1, ex_ante_idx);
        assert_eq!(suitability_idx, ex_ante_idx + 1);
        assert_eq!(disclosures_idx, suitability_idx + 1);
        assert_eq!(document_links_idx, disclosures_idx + 1);
        assert_eq!(confirmation_idx, document_links_idx + 1);
        assert!(
            find_field(
                &presentation,
                "/result/regulatory_disclosures/execution_instruction"
            )
            .is_some()
        );
        assert_eq!(
            find_field(
                &presentation,
                "/result/regulatory_disclosures/execution_instruction"
            )
            .and_then(|field| field.get("value"))
            .and_then(Value::as_str),
            Some(
                "I instruct Scalable Capital to place this order for execution on Börse München (gettex) valid for up to 360 days."
            )
        );
        assert_eq!(
            find_field(&presentation, "/result/document_links/client_documents")
                .and_then(|field| field.get("value"))
                .and_then(|value| value.get("url"))
                .and_then(Value::as_str),
            Some(CLIENT_DOCUMENTS_URL)
        );
        assert_eq!(
            find_field(&presentation, "/result/document_links/secondary_kid")
                .and_then(|field| field.get("value"))
                .and_then(Value::as_null),
            Some(())
        );
    }

    #[test]
    fn render_trade_buy_text_uses_label_and_disclosures() {
        let mut result = sample_result_payload();
        result["price_warnings"] = json!({
            "items": [{
                "code": "limit_buy_immediate_execution",
                "message": "Your LIMIT is above the current price. The order will be executed immediately.",
                "trigger_field": "limit_price",
                "reference_price_type": "ask",
                "reference_price": "50.5000"
            }]
        });
        let payload = json!({
            "result": result,
            "confirmation": sample_confirmation_payload(),
            "compliance": {
                "instruction": "Present values before phase 2."
            },
            "next_step": "confirm_with_id"
        });

        let lines = render_trade_buy_text(&payload);

        assert!(
            lines
                .iter()
                .any(|line| { line == "selected_venue: European Investor Exchange (EIX)" })
        );
        assert!(
            lines
                .iter()
                .any(|line| line == "quote_ask_price: 50.5000 EUR")
        );
        assert!(lines.iter().any(|line| {
            line == "  limit_buy_immediate_execution: Your LIMIT is above the current price. The order will be executed immediately. (reference ask 50.5000)"
        }));
        assert!(lines.iter().any(|line| {
            line == "execution_instruction: I instruct Scalable Capital to place this order for execution on European Investor Exchange (EIX) valid for up to 360 days."
        }));
        assert!(lines.iter().any(|line| {
            *line == format!("client_documents: Client documents - {CLIENT_DOCUMENTS_URL}")
        }));
        assert!(lines.iter().any(|line| {
            line == "primary_kid: Key information document (KID) - https://example.test/primary-kid.pdf"
        }));
        assert!(
            lines.iter().any(|line| {
                *line == format!("ex_ante_costs_notice: {BUY_EX_ANTE_COSTS_NOTICE}")
            })
        );
        assert!(
            lines
                .iter()
                .any(|line| line == "  Five years costs amount: 2.50")
        );
        assert!(lines.iter().any(|line| {
            line == "  Five years costs percentage (raw fraction, 1 = 100%): 0.00550"
        }));
        let ex_ante_idx = lines
            .iter()
            .position(|line| line == "Ex-ante costs")
            .expect("ex-ante block");
        let warnings_idx = lines
            .iter()
            .position(|line| line == "Price warnings")
            .expect("warnings block");
        let confirmation_idx = lines
            .iter()
            .position(|line| line == "confirmation_id: scb1_test")
            .expect("confirmation line");
        let execution_idx = lines
            .iter()
            .position(|line| line.starts_with("execution_instruction: I instruct Scalable Capital"))
            .expect("execution instruction");
        let suitability_idx = lines
            .iter()
            .position(|line| line == "Suitability")
            .expect("suitability block");
        let document_links_idx = lines
            .iter()
            .position(|line| line == "Document links")
            .expect("document links block");

        assert!(warnings_idx < ex_ante_idx);
        assert!(lines[ex_ante_idx - 1].is_empty());
        assert!(lines[confirmation_idx - 1].is_empty());
        assert!(ex_ante_idx < suitability_idx);
        assert!(suitability_idx < execution_idx);
        assert!(execution_idx < document_links_idx);
        assert!(document_links_idx < confirmation_idx);
        assert!(
            lines
                .iter()
                .any(|line| line == "phase_2_acknowledgement_flag: null")
        );
        assert!(lines.iter().any(|line| {
            line == "market_data_notice: Market data: EIX, Börse München (gettex)"
        }));
    }

    #[test]
    fn render_trade_cancel_text_shows_requested_order_id() {
        let lines = render_trade_cancel_text(&json!({
            "result": {
                "order_id": "order-1",
                "accepted": true
            }
        }));

        assert_eq!(lines, vec!["Cancellation requested.", "order_id: order-1"]);
    }

    #[test]
    fn render_trade_buy_text_shows_appropriateness_warning_acknowledgement_section() {
        let mut result = sample_result_payload();
        result["suitability"] = json!({
            "source": "legacy_appropriateness_fallback",
            "type": "LEGACY_FALLBACK",
            "status": "UNSUITABLE",
            "action_when_unsuitable": "PROCEED_TO_ORDER_FLOW",
            "questionnaire_required": false,
            "questionnaire_reason": Value::Null,
            "requires_appropriateness_warning_acknowledgement": true,
            "acknowledgement_flag": "--acknowledge-appropriateness-warning"
        });
        let payload = json!({
            "result": result,
            "confirmation": sample_confirmation_payload(),
            "compliance": {
                "instruction": "Present values before phase 2."
            },
            "next_step": "confirm_with_id"
        });

        let lines = render_trade_buy_text(&payload);
        let suitability_idx = lines
            .iter()
            .position(|line| line == "Suitability")
            .expect("suitability block");

        assert!(lines[suitability_idx + 1] == "source: legacy_appropriateness_fallback");
        assert!(lines[suitability_idx + 3] == "status: UNSUITABLE");
        assert!(
            lines.iter().any(|line| line
                == "phase_2_acknowledgement_flag: --acknowledge-appropriateness-warning")
        );
    }

    #[test]
    fn render_trade_buy_text_shows_knockout_warning_section() {
        let mut result = sample_result_payload();
        result["suitability"] = json!({
            "source": "suitability_service",
            "type": "KNOCKOUT",
            "status": "SUITABLE",
            "action_when_unsuitable": "PROCEED_TO_ORDER_FLOW",
            "questionnaire_required": false,
            "questionnaire_reason": Value::Null,
            "requires_appropriateness_warning_acknowledgement": false,
            "acknowledgement_flag": Value::Null
        });
        result["warning"] = json!({
            "kind": "knockout_risk_warning",
            "title": "Risk warning",
            "body": "On average, 7 out of 10 retail investors incur losses when trading turbo certificates. Turbo certificates are high-risk products and are not suitable for long-term investment strategies.",
            "locale": "en_DE",
            "version": Value::Null,
            "acknowledgement_text": Value::Null
        });
        let payload = json!({
            "result": result,
            "confirmation": sample_confirmation_payload(),
            "compliance": {
                "instruction": "Present values before phase 2."
            },
            "next_step": "confirm_with_id"
        });

        let lines = render_trade_buy_text(&payload);

        assert!(lines.iter().any(|line| line == "Warning"));
        assert!(
            lines
                .iter()
                .any(|line| line == "kind: knockout_risk_warning")
        );
        assert!(lines.iter().any(|line| line == "title: Risk warning"));
        assert!(lines.iter().any(|line| {
            line.starts_with("body: On average, 7 out of 10 retail investors incur losses")
        }));
    }

    #[test]
    fn questionnaire_name_for_error_uses_appropriateness_for_legacy_fallback() {
        let mut decision = crate::trade::TradeComplianceDecision::not_required();
        decision.source_kind =
            crate::trade::TradeComplianceSourceKind::LegacyAppropriatenessFallback;
        decision.suitability_type = Some(crate::trade::TradeSuitabilityType::LegacyFallback);

        assert_eq!(questionnaire_name_for_error(&decision), "appropriateness");
    }

    #[test]
    fn render_trade_sell_text_uses_label_without_buy_disclosures() {
        let payload = json!({
            "result": sample_sell_result_payload(),
            "confirmation": sample_confirmation_payload(),
            "compliance": {
                "instruction": "Present values before phase 2."
            },
            "next_step": "confirm_with_id"
        });

        let lines = render_trade_sell_text(&payload);

        assert!(
            lines
                .iter()
                .any(|line| line == "selected_venue: Börse München (gettex)")
        );
        assert!(
            lines
                .iter()
                .any(|line| line == "quote_bid_price: 50.4000 EUR")
        );
        assert!(!lines.iter().any(|line| line.starts_with("amount: ")));
        let ex_ante_idx = lines
            .iter()
            .position(|line| line == "Ex-ante costs")
            .expect("ex-ante block");
        let confirmation_idx = lines
            .iter()
            .position(|line| line == "confirmation_id: scb1_test")
            .expect("confirmation line");
        let suitability_idx = lines
            .iter()
            .position(|line| line == "Suitability")
            .expect("suitability block");
        let document_links_idx = lines
            .iter()
            .position(|line| line == "Document links")
            .expect("document links block");

        assert!(lines[ex_ante_idx - 1].is_empty());
        assert!(lines[confirmation_idx - 1].is_empty());
        assert!(ex_ante_idx < suitability_idx);
        assert!(suitability_idx < document_links_idx);
        assert!(document_links_idx < confirmation_idx);
        assert!(
            lines.iter().any(|line| {
                line == "execution_instruction: I instruct Scalable Capital to place this order for execution on Börse München (gettex) valid for up to 360 days."
            })
        );
        assert!(lines.iter().any(|line| {
            *line == format!("client_documents: Client documents - {CLIENT_DOCUMENTS_URL}")
        }));
        assert!(lines.iter().any(|line| {
            line == "primary_kid: Key information document (KID) - https://example.test/primary-kid.pdf"
        }));
        assert!(
            lines
                .iter()
                .any(|line| line == "  Five years costs amount: 2.50")
        );
        assert!(lines.iter().any(|line| {
            line == "  Five years costs percentage (raw fraction, 1 = 100%): 0.00550"
        }));
        assert!(lines.iter().any(|line| {
            line == "market_data_notice: Market data: EIX, Börse München (gettex)"
        }));
        assert!(
            !lines
                .iter()
                .any(|line| line.starts_with("ex_ante_costs_notice:"))
        );
        assert!(!lines.iter().any(|line| line == "Price warnings"));
    }

    fn sample_prepared_trade_for_phase2_validation() -> PreparedTrade {
        PreparedTrade {
            env: TargetEnv::Prod,
            account_id: "account-1".to_string(),
            portfolio_id: "portfolio-1".to_string(),
            account_source: "context",
            portfolio_source: "context",
            intent: TradeIntent {
                side: TradeSide::Buy,
                isin: "DE0007100000".to_string(),
                amount: Some(500.0),
                amount_str: Some("500".to_string()),
                shares: None,
                shares_str: None,
                order_type: ORDER_TYPE_LIMIT.to_string(),
                limit_price: Some(48.5),
                stop_price: None,
                limit_price_str: Some("48.50".to_string()),
                stop_price_str: None,
                venue_override: Some("MUNC".to_string()),
                locale: "en_DE".to_string(),
                trailing_stop: None,
            },
            tradability_gate: TradeTradabilityGate {
                status: "TRADABLE_WITHOUT_APPROPRIATENESS".to_string(),
                tradable: true,
                requires_appropriateness: false,
                selected_venue: "MUNC".to_string(),
                selected_venue_status: "TRADABLE_WITHOUT_APPROPRIATENESS".to_string(),
                selected_venue_unavailability_reason: None,
                selected_venue_sellable: None,
                partial_fractional_enabled: None,
                fractional: Default::default(),
            },
            compliance_decision: crate::trade::TradeComplianceDecision::not_required(),
            warning_json: json!({
                "kind": "legacy_appropriateness_warning",
                "title": Value::Null,
                "body": "Prompt",
                "locale": "en_DE",
                "version": "v1",
                "acknowledgement_text": "Ack"
            }),
            warning_version_for_order: Some("v1".to_string()),
            appropriateness_id_for_order: None,
            quote_mid_price_value: 50.4561,
            quote_ask_price_value: Some(50.5000),
            quote_bid_price_value: Some(50.4000),
            quote_mid_price: "50.4561".to_string(),
            quote_ask_price: Some("50.5000".to_string()),
            quote_bid_price: Some("50.4000".to_string()),
            quote_currency: "EUR".to_string(),
            quote_timestamp_utc: Some("2026-03-10T19:25:29.000Z".to_string()),
            selected_venue_label: VENUE_LABEL_GETTEX.to_string(),
            primary_kid_url: Some("https://example.test/primary-kid.pdf".to_string()),
            secondary_kid_url: Some("https://example.test/en-kid.pdf".to_string()),
            sizing_price_basis: "ask_price",
            sizing_price: "50.5000".to_string(),
            estimate_price_basis: "limit_price",
            estimate_price: "48.5000".to_string(),
            number_of_shares: NumberOfShares::Whole(9),
            number_of_shares_str: "9".to_string(),
            is_whole_position_sold: false,
            estimated_order_volume_raw: 454.1049,
            estimated_order_volume: 454.1049,
            estimated_order_volume_exact: None,
            ex_ante_costs: json!({
                "id": "cost-id",
                "entryCosts": {
                    "serviceCosts": {"amount": 0.12, "percentage": 0.00026},
                    "productCosts": {"amount": 0.34, "percentage": 0.00075},
                    "total": {"amount": 0.46, "percentage": 0.00101}
                },
                "ongoingCosts": {
                    "serviceCosts": {"amount": 0.05, "percentage": 0.00011},
                    "productCosts": {"amount": 0.07, "percentage": 0.00015},
                    "total": {"amount": 0.12, "percentage": 0.00026}
                },
                "exitCosts": {
                    "serviceCosts": {"amount": 0.08, "percentage": 0.00018},
                    "productCosts": {"amount": 0.09, "percentage": 0.00019},
                    "total": {"amount": 0.17, "percentage": 0.00037}
                },
                "effectOnReturn": {
                    "initialYearCosts": {"amount": 0.46, "percentage": 0.00101},
                    "followingYearsCosts": {"amount": 0.12, "percentage": 0.00026},
                    "finalYearCosts": {"amount": 0.17, "percentage": 0.00037}
                },
                "incidentalCosts": {"amount": 0.03, "percentage": 0.00007},
                "fiveYearsCosts": {"amount": 2.50, "percentage": 0.00550}
            }),
            confirmation_fields: ConfirmationFields {
                isin: "DE0007100000".to_string(),
                amount: Some("500".to_string()),
                currency: "EUR".to_string(),
                venue: "MUNC".to_string(),
                shares: "9".to_string(),
                entry_total: "0.46".to_string(),
                ongoing_total: "0.12".to_string(),
                exit_total: "0.17".to_string(),
                five_years_total: "2.5".to_string(),
            },
            snapshot_payload: json!({}),
            intent_checksum: "checksum".to_string(),
        }
    }

    fn sample_tradability_gate_for_calculation(side: TradeSide) -> TradeTradabilityGate {
        TradeTradabilityGate {
            status: "TRADABLE_WITHOUT_APPROPRIATENESS".to_string(),
            tradable: true,
            requires_appropriateness: false,
            selected_venue: "MUNC".to_string(),
            selected_venue_status: "TRADABLE_WITHOUT_APPROPRIATENESS".to_string(),
            selected_venue_unavailability_reason: None,
            selected_venue_sellable: matches!(side, TradeSide::Sell)
                .then(|| SellQuantity::parse("5").unwrap()),
            partial_fractional_enabled: None,
            fractional: Default::default(),
        }
    }

    #[test]
    fn buy_amount_below_one_share_has_a_specific_validation_error() {
        let mut intent = TradeIntent {
            side: TradeSide::Buy,
            isin: "DE0007100000".to_string(),
            amount: Some(50.49),
            amount_str: Some("50.49".to_string()),
            shares: None,
            shares_str: None,
            order_type: ORDER_TYPE_MARKET.to_string(),
            limit_price: None,
            stop_price: None,
            limit_price_str: None,
            stop_price_str: None,
            venue_override: None,
            locale: "en_DE".to_string(),
            trailing_stop: None,
        };
        let quote = SecurityTick {
            ask_price: Some(50.5),
            bid_price: Some(50.3),
            mid_price: 50.4,
            currency: "EUR".to_string(),
            is_outdated: false,
            timestamp_utc: None,
        };
        let gate = sample_tradability_gate_for_calculation(TradeSide::Buy);
        let error = calculate_trade_quantities(&intent, &quote, &gate)
            .expect_err("amount below the ask price must fail");
        assert!(
            error
                .to_string()
                .contains("amount 50.49 EUR is below one share")
        );
        assert_below_one_share_recovery(&error);

        intent.amount = Some(50.5);
        intent.amount_str = Some("50.50".to_string());
        let calculation = calculate_trade_quantities(&intent, &quote, &gate)
            .expect("amount equal to the ask price buys one share");
        assert_eq!(calculation.number_of_shares, NumberOfShares::Whole(1));
    }

    fn assert_below_one_share_recovery(error: &anyhow::Error) {
        let classified = crate::machine::classify_error(error);
        assert_eq!(classified.code, "order_size_below_one_share");
        assert_eq!(classified.exit_code, 10);
        let human_message = crate::machine::human_error_message(error);
        let machine_hint = classified.hints.join(" ");
        for guidance in [&human_message, &machine_hint] {
            assert!(
                guidance.contains("new preview without --confirm"),
                "{guidance}"
            );
            assert!(guidance.contains("--amount"), "{guidance}");
            assert!(
                guidance.contains("replace --amount with --shares"),
                "{guidance}"
            );
            assert!(
                guidance.contains("--acknowledge-appropriateness-warning"),
                "{guidance}"
            );
            assert!(guidance.contains("new ID"), "{guidance}");
        }
    }

    fn assert_recovery_preview_inputs(replay: &str, confirmation_id: &str) {
        use clap::Parser;

        let preview = replay
            .replace(&format!(" --confirm {confirmation_id}"), "")
            .replace(" --acknowledge-appropriateness-warning", "");
        for sizing in ["--amount 3000", "--shares 1"] {
            let command = preview.replace("--amount 1000", sizing);
            let cli = crate::cli::Cli::try_parse_from(command.split_whitespace())
                .expect("recovery command must parse without confirmation-only flags");
            let crate::cli::Commands::Broker(broker) = cli.command else {
                panic!("broker command")
            };
            let crate::cli::BrokerCommand::Trade(trade) = broker.command else {
                panic!("trade command")
            };
            let crate::cli::BrokerTradeCommand::Buy(args) = trade.command else {
                panic!("buy command")
            };
            let intent = parse_phase1_intent_buy(&args)
                .expect("recovery must use exactly one valid sizing input");
            assert_eq!(intent.amount.is_some(), sizing.starts_with("--amount"));
            assert_eq!(intent.shares.is_some(), sizing.starts_with("--shares"));
            assert!(args.confirm.is_none());
            assert!(!args.acknowledge_appropriateness_warning);
        }
    }

    #[test]
    fn calculate_trade_quantities_sizes_buy_amount_from_ask_and_estimates_limit_from_limit_price() {
        let intent = TradeIntent {
            side: TradeSide::Buy,
            isin: "DE0007100000".to_string(),
            amount: Some(500.0),
            amount_str: Some("500".to_string()),
            shares: None,
            shares_str: None,
            order_type: ORDER_TYPE_LIMIT.to_string(),
            limit_price: Some(48.5),
            stop_price: None,
            limit_price_str: Some("48.50".to_string()),
            stop_price_str: None,
            venue_override: None,
            locale: "en_DE".to_string(),
            trailing_stop: None,
        };
        let quote = SecurityTick {
            ask_price: Some(50.5),
            bid_price: Some(50.4),
            mid_price: 50.4561,
            currency: "EUR".to_string(),
            is_outdated: false,
            timestamp_utc: None,
        };

        let calculation = calculate_trade_quantities(
            &intent,
            &quote,
            &sample_tradability_gate_for_calculation(TradeSide::Buy),
        )
        .expect("calculation should succeed");

        assert_eq!(calculation.sizing_price_basis, "ask_price");
        assert_eq!(calculation.sizing_price_value, 50.5);
        assert_eq!(calculation.estimate_price_basis, "limit_price");
        assert_eq!(calculation.estimate_price_value, 48.5);
        assert_eq!(calculation.number_of_shares, NumberOfShares::Whole(9));
        assert_eq!(calculation.number_of_shares_str, "9");
        assert_eq!(calculation.estimated_order_volume_raw, 436.5);
        assert_eq!(calculation.estimated_order_volume, 436.5);
    }

    #[test]
    fn calculate_trade_quantities_uses_requested_buy_shares_directly() {
        let intent = TradeIntent {
            side: TradeSide::Buy,
            isin: "DE0007100000".to_string(),
            amount: None,
            amount_str: None,
            shares: Some(NumberOfShares::Whole(3)),
            shares_str: Some("3".to_string()),
            order_type: ORDER_TYPE_MARKET.to_string(),
            limit_price: None,
            stop_price: None,
            limit_price_str: None,
            stop_price_str: None,
            venue_override: None,
            locale: "en_DE".to_string(),
            trailing_stop: None,
        };
        let quote = SecurityTick {
            ask_price: Some(50.5),
            bid_price: Some(50.4),
            mid_price: 50.4561,
            currency: "EUR".to_string(),
            is_outdated: false,
            timestamp_utc: None,
        };

        let calculation = calculate_trade_quantities(
            &intent,
            &quote,
            &sample_tradability_gate_for_calculation(TradeSide::Buy),
        )
        .expect("share-sized buy calculation should succeed");

        assert_eq!(calculation.sizing_price_basis, "ask_price");
        assert_eq!(calculation.estimate_price_basis, "ask_price");
        assert_eq!(calculation.number_of_shares, NumberOfShares::Whole(3));
        assert_eq!(calculation.number_of_shares_str, "3");
        assert_eq!(calculation.estimated_order_volume_raw, 151.5);
        assert_eq!(calculation.estimated_order_volume, 151.5);
        assert!(!calculation.is_whole_position_sold);
    }

    #[test]
    fn calculate_trade_quantities_uses_bid_for_sell_stop_estimate() {
        let intent = TradeIntent {
            side: TradeSide::Sell,
            isin: "DE0007100000".to_string(),
            amount: None,
            amount_str: None,
            shares: Some(NumberOfShares::Decimal(5.0)),
            shares_str: Some("5".to_string()),
            order_type: ORDER_TYPE_STOP.to_string(),
            limit_price: None,
            stop_price: Some(48.0),
            limit_price_str: None,
            stop_price_str: Some("48.00".to_string()),
            venue_override: None,
            locale: "en_DE".to_string(),
            trailing_stop: None,
        };
        let quote = SecurityTick {
            ask_price: Some(50.5),
            bid_price: Some(50.4),
            mid_price: 50.4561,
            currency: "EUR".to_string(),
            is_outdated: false,
            timestamp_utc: None,
        };

        let calculation = calculate_trade_quantities(
            &intent,
            &quote,
            &sample_tradability_gate_for_calculation(TradeSide::Sell),
        )
        .expect("calculation should succeed");

        assert_eq!(calculation.sizing_price_basis, "bid_price");
        assert_eq!(calculation.estimate_price_basis, "stop_price");
        assert_eq!(calculation.number_of_shares, NumberOfShares::Decimal(5.0));
        assert!(calculation.is_whole_position_sold);
        assert_eq!(calculation.estimated_order_volume_raw, 240.0);
        assert_eq!(calculation.estimated_order_volume, 240.0);
    }

    #[test]
    fn calculate_trade_quantities_fails_closed_when_sell_bid_is_missing() {
        let intent = TradeIntent {
            side: TradeSide::Sell,
            isin: "DE0007100000".to_string(),
            amount: None,
            amount_str: None,
            shares: Some(NumberOfShares::Decimal(5.0)),
            shares_str: Some("5".to_string()),
            order_type: ORDER_TYPE_MARKET.to_string(),
            limit_price: None,
            stop_price: None,
            limit_price_str: None,
            stop_price_str: None,
            venue_override: None,
            locale: "en_DE".to_string(),
            trailing_stop: None,
        };
        let quote = SecurityTick {
            ask_price: Some(50.5),
            bid_price: None,
            mid_price: 50.4561,
            currency: "EUR".to_string(),
            is_outdated: false,
            timestamp_utc: None,
        };

        let err = calculate_trade_quantities(
            &intent,
            &quote,
            &sample_tradability_gate_for_calculation(TradeSide::Sell),
        )
        .expect_err("missing bid should fail");

        assert!(err.to_string().contains("missing bidPrice"));
    }

    fn sample_trade_confirmation_for_phase2_validation(
        prepared: &PreparedTrade,
    ) -> TradeConfirmation {
        TradeConfirmation {
            confirmation_id: "scb1_test".to_string(),
            intent_checksum: prepared.intent_checksum.clone(),
            nonce: "nonce".to_string(),
            created_at_epoch: 1,
            expires_at_epoch: 1 + CONFIRMATION_TTL_SECONDS,
            consumed_at_epoch: None,
            submission: Submission::new(),
            env: prepared.env.as_str().to_string(),
            account_id: prepared.account_id.clone(),
            portfolio_id: prepared.portfolio_id.clone(),
            side: ORDER_SIDE_BUY.to_string(),
            order_type: prepared.intent.order_type.clone(),
            locale: prepared.intent.locale.clone(),
            venue_override: prepared.intent.venue_override.clone(),
            warning_version: prepared.warning_version_for_order.clone(),
            requires_appropriateness_warning_acknowledgement: false,
            phase1_input: ConfirmationPhase1Input {
                portfolio_id: None,
                side: ORDER_SIDE_BUY.to_string(),
                isin: prepared.intent.isin.clone(),
                amount: prepared.intent.amount_str.clone(),
                shares: prepared.intent.shares_str.clone(),
                venue: prepared.intent.venue_override.clone(),
                order_type: prepared.intent.order_type.clone(),
                limit_price: prepared.intent.limit_price_str.clone(),
                stop_price: prepared.intent.stop_price_str.clone(),
                trailing_stop: None,
                initial_stop_price: None,
            },
            fields: prepared.confirmation_fields.clone(),
            snapshot_payload: prepared.snapshot_payload.clone(),
            ex_ante_costs: prepared.ex_ante_costs.clone(),
        }
    }

    #[test]
    fn phase2_snapshot_check_rejects_ex_ante_drift_without_total_drift() {
        let mut prepared = sample_prepared_trade_for_phase2_validation();
        let stored = sample_trade_confirmation_for_phase2_validation(&prepared);

        prepared.ex_ante_costs["entryCosts"]["serviceCosts"]["amount"] = json!(0.11);
        prepared.ex_ante_costs["entryCosts"]["productCosts"]["amount"] = json!(0.35);

        let err = ensure_phase2_snapshot_matches(&prepared, &stored)
            .expect_err("ex-ante drift should fail");
        assert!(
            err.to_string()
                .contains("fresh ex-ante costs differ from phase 1 snapshot")
        );
    }

    #[test]
    fn phase2_snapshot_check_reports_changed_confirmation_field_values() {
        let mut prepared = sample_prepared_trade_for_phase2_validation();
        let stored = sample_trade_confirmation_for_phase2_validation(&prepared);
        prepared.confirmation_fields.amount = Some("250.2".to_string());

        let err = ensure_phase2_snapshot_matches(&prepared, &stored)
            .expect_err("changed amount should fail the snapshot check");

        assert!(err.to_string().contains(
            "confirmation field 'amount' changed from phase 1 value '500' to fresh value '250.2'"
        ));
    }

    #[test]
    fn phase2_snapshot_check_allows_percentage_only_ex_ante_drift() {
        let mut prepared = sample_prepared_trade_for_phase2_validation();
        let stored = sample_trade_confirmation_for_phase2_validation(&prepared);

        prepared.ex_ante_costs["entryCosts"]["serviceCosts"]["percentage"] = json!(0.00027);
        prepared.ex_ante_costs["effectOnReturn"]["finalYearCosts"]["percentage"] = json!(0.00038);

        ensure_phase2_snapshot_matches(&prepared, &stored)
            .expect("percentage-only ex-ante drift should be ignored");
    }

    #[test]
    fn phase2_snapshot_check_ignores_non_amount_ex_ante_metadata_drift() {
        let mut prepared = sample_prepared_trade_for_phase2_validation();
        let stored = sample_trade_confirmation_for_phase2_validation(&prepared);

        prepared.ex_ante_costs["id"] = json!("cost-id-updated");

        ensure_phase2_snapshot_matches(&prepared, &stored)
            .expect("non-amount ex-ante metadata drift should be ignored");
    }

    #[test]
    fn phase2_snapshot_check_canonicalizes_ex_ante_amount_formatting() {
        let prepared = sample_prepared_trade_for_phase2_validation();
        let mut stored = sample_trade_confirmation_for_phase2_validation(&prepared);

        stored.ex_ante_costs["entryCosts"]["serviceCosts"]["amount"] = json!("0.1200");
        stored.ex_ante_costs["fiveYearsCosts"]["amount"] = json!("2.5000");

        ensure_phase2_snapshot_matches(&prepared, &stored)
            .expect("equivalent ex-ante amount formatting should be ignored");
    }

    #[test]
    fn phase2_snapshot_check_canonicalizes_exponent_form_costs() {
        let mut prepared = sample_prepared_trade_for_phase2_validation();
        let stored = sample_trade_confirmation_for_phase2_validation(&prepared);
        let exponent_total: Value = serde_json::from_str("4.6e-1").unwrap();
        let exponent_amount: Value = serde_json::from_str("1.2e-1").unwrap();

        prepared.ex_ante_costs["entryCosts"]["total"]["amount"] = exponent_total.clone();
        prepared.ex_ante_costs["entryCosts"]["serviceCosts"]["amount"] = exponent_amount;
        prepared.confirmation_fields.entry_total = canonical_cost_from_json(Some(&exponent_total));

        ensure_phase2_snapshot_matches(&prepared, &stored)
            .expect("equivalent exponent-form costs should match the phase 1 snapshot");
    }

    #[test]
    fn phase2_snapshot_check_allows_matching_absence_of_nullable_effect_on_return_amounts() {
        let mut prepared = sample_prepared_trade_for_phase2_validation();
        let mut stored = sample_trade_confirmation_for_phase2_validation(&prepared);

        prepared.ex_ante_costs["effectOnReturn"]["initialYearCosts"] = Value::Null;
        prepared.ex_ante_costs["effectOnReturn"]["followingYearsCosts"] = Value::Null;
        stored.ex_ante_costs["effectOnReturn"]["initialYearCosts"] = Value::Null;
        stored.ex_ante_costs["effectOnReturn"]["followingYearsCosts"] = Value::Null;

        ensure_phase2_snapshot_matches(&prepared, &stored)
            .expect("matching nullable effect-on-return absence should be allowed");
    }

    #[test]
    fn phase2_snapshot_check_rejects_required_final_year_amount_disappearance() {
        let prepared = sample_prepared_trade_for_phase2_validation();
        let mut stored = sample_trade_confirmation_for_phase2_validation(&prepared);

        stored.ex_ante_costs["effectOnReturn"]["finalYearCosts"]
            .as_object_mut()
            .expect("final year costs object")
            .remove("amount");

        let err = ensure_phase2_snapshot_matches(&prepared, &stored)
            .expect_err("missing final year amount should fail");
        assert!(
            err.to_string()
                .contains("fresh ex-ante costs differ from phase 1 snapshot")
        );
    }

    #[test]
    fn phase2_snapshot_check_rejects_appropriateness_warning_acknowledgement_drift() {
        let mut prepared = sample_prepared_trade_for_phase2_validation();
        let stored = sample_trade_confirmation_for_phase2_validation(&prepared);

        prepared
            .compliance_decision
            .requires_appropriateness_warning_acknowledgement = true;
        prepared.compliance_decision.status = crate::trade::TradeSuitabilityStatus::Unsuitable;

        let err = ensure_phase2_snapshot_matches(&prepared, &stored)
            .expect_err("suitability drift should fail");
        assert!(
            err.to_string()
                .contains("fresh appropriateness warning acknowledgement requirement differs")
        );
    }

    #[test]
    fn phase2_submission_requirements_prefer_snapshot_mismatch_over_ack_error() {
        let prepared = sample_prepared_trade_for_phase2_validation();
        let mut stored = sample_trade_confirmation_for_phase2_validation(&prepared);
        stored.requires_appropriateness_warning_acknowledgement = true;
        let phase2 = Phase2Input {
            portfolio_id: None,
            confirmation_id: "scb1_test".to_string(),
            acknowledge_appropriateness_warning: false,
            isin: "DE0007100000".to_string(),
            sizing: TradeSizingInput::Amount(ParsedNumericInput {
                raw: "500".to_string(),
                normalized: "500".to_string(),
                value: 500.0,
            }),
            venue: None,
            order_type: ORDER_TYPE_MARKET.to_string(),
            limit_price: None,
            stop_price: None,
            limit_price_value: None,
            stop_price_value: None,
            trailing_stop: None,
        };

        let err = ensure_phase2_submission_requirements(&prepared, &phase2, &stored)
            .expect_err("suitability drift should fail before ack requirement");
        assert!(
            err.to_string()
                .contains("fresh appropriateness warning acknowledgement requirement differs")
        );
    }

    #[test]
    fn canonical_cost_from_json_returns_na_for_missing_entry_total() {
        assert_eq!(canonical_cost_from_json(None), "n/a");
        assert_eq!(canonical_cost_from_json(Some(&Value::Null)), "n/a");
    }

    #[test]
    fn build_phase2_intent_uses_phase2_values() {
        let phase2 = Phase2Input {
            portfolio_id: None,
            confirmation_id: "scb1_test".to_string(),
            acknowledge_appropriateness_warning: false,
            isin: "de0007100000".to_string(),
            sizing: TradeSizingInput::Amount(ParsedNumericInput {
                raw: "500.00".to_string(),
                normalized: "500".to_string(),
                value: 500.0,
            }),
            venue: Some(" gettex ".to_string()),
            order_type: ORDER_TYPE_MARKET.to_string(),
            limit_price: None,
            stop_price: None,
            limit_price_value: None,
            stop_price_value: None,
            trailing_stop: None,
        };
        let phase1 = ConfirmationPhase1Input {
            portfolio_id: None,
            side: ORDER_SIDE_BUY.to_string(),
            isin: "de0007100000".to_string(),
            amount: Some("500.00".to_string()),
            shares: None,
            venue: Some(" gettex ".to_string()),
            order_type: ORDER_TYPE_MARKET.to_string(),
            limit_price: None,
            stop_price: None,
            trailing_stop: None,
            initial_stop_price: None,
        };

        let intent =
            build_phase2_intent(TradeSide::Buy, &phase2, &phase1).expect("intent should build");

        assert_eq!(intent.isin, "DE0007100000");
        assert_eq!(intent.amount_str.as_deref(), Some("500"));
        assert_eq!(intent.venue_override.as_deref(), Some("MUNC"));
        assert_eq!(intent.locale, TRADE_WARNING_LOCALE);
    }

    #[test]
    fn phase1_and_phase2_normalize_trailing_zero_amounts_identically() {
        let phase1_args = crate::cli::BrokerTradeBuyArgs {
            portfolio_id: None,
            isin: Some("DE0007100000".to_string()),
            amount: Some("250.20".to_string()),
            shares: None,
            order_type: crate::cli::BrokerTradeOrderType::Limit,
            limit_price: Some("12.50".to_string()),
            stop_price: None,
            venue: None,
            confirm: None,
            acknowledge_appropriateness_warning: false,
            json: true,
        };
        let phase2_args = crate::cli::BrokerTradeBuyArgs {
            portfolio_id: None,
            isin: Some("DE0007100000".to_string()),
            amount: Some("250.20".to_string()),
            shares: None,
            order_type: crate::cli::BrokerTradeOrderType::Limit,
            limit_price: Some("12.50".to_string()),
            stop_price: None,
            venue: None,
            confirm: Some("scb1_test".to_string()),
            acknowledge_appropriateness_warning: false,
            json: true,
        };

        let (phase1_input, phase1_intent) =
            parse_phase1_buy(&phase1_args).expect("phase 1 input should parse");
        let phase2 = parse_phase2_input_buy(&phase2_args).expect("phase 2 input should parse");

        assert_phase2_matches_phase1_input(TradeSide::Buy, &phase2, &phase1_input)
            .expect("repeating the amount should match phase 1");
        let phase2_intent = build_phase2_intent(TradeSide::Buy, &phase2, &phase1_input)
            .expect("phase 2 intent should build");

        assert_eq!(phase1_input.amount.as_deref(), Some("250.20"));
        assert_eq!(phase1_input.limit_price.as_deref(), Some("12.50"));
        assert_eq!(phase1_intent.amount_str.as_deref(), Some("250.2"));
        assert_eq!(phase1_intent.limit_price_str.as_deref(), Some("12.50"));
        assert_eq!(phase1_intent.limit_price, Some(12.5));
        assert_eq!(phase2_intent.amount_str.as_deref(), Some("250.2"));
        assert_eq!(phase2_intent.limit_price_str.as_deref(), Some("12.50"));
        assert_eq!(phase2_intent.limit_price, Some(12.5));
    }

    #[test]
    fn phase1_and_phase2_canonicalize_equivalent_venue_inputs() {
        let buy_args = |venue: &str, confirm: Option<&str>| crate::cli::BrokerTradeBuyArgs {
            portfolio_id: None,
            isin: Some("DE0007100000".to_string()),
            amount: Some("250.20".to_string()),
            shares: None,
            order_type: crate::cli::BrokerTradeOrderType::Market,
            limit_price: None,
            stop_price: None,
            venue: Some(venue.to_string()),
            confirm: confirm.map(ToString::to_string),
            acknowledge_appropriateness_warning: false,
            json: true,
        };

        for (phase1_venue, phase2_venue) in [("eix", "SEIX"), ("SEIX", "eix")] {
            let phase1_args = buy_args(phase1_venue, None);
            let phase2_args = buy_args(phase2_venue, Some("scb1_test"));
            let (phase1_input, phase1_intent) =
                parse_phase1_buy(&phase1_args).expect("phase 1 input should parse");
            let phase2 = parse_phase2_input_buy(&phase2_args).expect("phase 2 input should parse");

            assert_eq!(phase1_input.venue.as_deref(), Some(VENUE_SEIX));
            assert_eq!(phase1_intent.venue_override.as_deref(), Some(VENUE_SEIX));
            assert_eq!(phase2.venue.as_deref(), Some(VENUE_SEIX));
            assert_phase2_matches_phase1_input(TradeSide::Buy, &phase2, &phase1_input)
                .expect("equivalent venue inputs should match");

            let command = build_phase2_command_template("scb1_test", &phase1_input, false, true);
            assert!(command.contains("--venue SEIX"));
        }
    }

    #[test]
    fn build_phase2_intent_supports_buy_shares() {
        let phase2 = Phase2Input {
            portfolio_id: None,
            confirmation_id: "scb1_test".to_string(),
            acknowledge_appropriateness_warning: false,
            isin: "de0007100000".to_string(),
            sizing: TradeSizingInput::WholeShares(ParsedWholeSharesInput {
                raw: "3".to_string(),
                normalized: "3".to_string(),
                value: 3,
            }),
            venue: Some(" gettex ".to_string()),
            order_type: ORDER_TYPE_MARKET.to_string(),
            limit_price: None,
            stop_price: None,
            limit_price_value: None,
            stop_price_value: None,
            trailing_stop: None,
        };
        let phase1 = ConfirmationPhase1Input {
            portfolio_id: None,
            side: ORDER_SIDE_BUY.to_string(),
            isin: "de0007100000".to_string(),
            amount: None,
            shares: Some("3".to_string()),
            venue: Some(" gettex ".to_string()),
            order_type: ORDER_TYPE_MARKET.to_string(),
            limit_price: None,
            stop_price: None,
            trailing_stop: None,
            initial_stop_price: None,
        };

        let intent =
            build_phase2_intent(TradeSide::Buy, &phase2, &phase1).expect("intent should build");

        assert_eq!(intent.isin, "DE0007100000");
        assert_eq!(intent.amount, None);
        assert_eq!(intent.shares, Some(NumberOfShares::Whole(3)));
        assert_eq!(intent.shares_str.as_deref(), Some("3"));
        assert_eq!(intent.venue_override.as_deref(), Some("MUNC"));
    }

    #[test]
    fn build_phase2_intent_normalizes_warning_query_locale_without_mutating_intent_locale() {
        let phase2 = Phase2Input {
            portfolio_id: None,
            confirmation_id: "scb1_test".to_string(),
            acknowledge_appropriateness_warning: false,
            isin: "de0007100000".to_string(),
            sizing: TradeSizingInput::Amount(ParsedNumericInput {
                raw: "500.00".to_string(),
                normalized: "500".to_string(),
                value: 500.0,
            }),
            venue: None,
            order_type: ORDER_TYPE_MARKET.to_string(),
            limit_price: None,
            stop_price: None,
            limit_price_value: None,
            stop_price_value: None,
            trailing_stop: None,
        };
        let phase1 = ConfirmationPhase1Input {
            portfolio_id: None,
            side: ORDER_SIDE_BUY.to_string(),
            isin: "de0007100000".to_string(),
            amount: Some("500.00".to_string()),
            shares: None,
            venue: None,
            order_type: ORDER_TYPE_MARKET.to_string(),
            limit_price: None,
            stop_price: None,
            trailing_stop: None,
            initial_stop_price: None,
        };

        let intent =
            build_phase2_intent(TradeSide::Buy, &phase2, &phase1).expect("intent should build");
        let warning_variables =
            trade_appropriateness_warning_variables(&intent.locale).expect("warning vars");

        assert_eq!(intent.locale, TRADE_WARNING_LOCALE);
        assert_eq!(warning_variables["locale"], "en-DE");
    }

    #[test]
    fn resolve_sell_trade_shares_marks_whole_position_when_shares_match_sellable() {
        let (shares, shares_str, whole) = resolve_sell_trade_shares(
            2.5,
            Some("2.5"),
            "MUNC",
            Some(&SellQuantity::parse("2.5").unwrap()),
            None,
        )
        .expect("shares should resolve");

        assert_eq!(shares, NumberOfShares::Decimal(2.5));
        assert_eq!(shares_str, "2.5");
        assert!(whole);
    }

    #[test]
    fn resolve_sell_trade_shares_marks_partial_sale_when_shares_are_below_sellable() {
        let (shares, shares_str, whole) = resolve_sell_trade_shares(
            1000.0,
            Some("1000"),
            "XETR",
            Some(&SellQuantity::parse("1000.000001").unwrap()),
            None,
        )
        .expect("shares should resolve");

        assert_eq!(shares, NumberOfShares::Decimal(1000.0));
        assert_eq!(shares_str, "1000");
        assert!(!whole);
    }

    #[test]
    fn resolve_sell_trade_shares_rejects_requested_shares_above_sellable() {
        let err = resolve_sell_trade_shares(
            1000.000001,
            Some("1000.000001"),
            "MUNC",
            Some(&SellQuantity::parse("1000").unwrap()),
            None,
        )
        .expect_err("oversell should fail");
        assert!(
            err.to_string()
                .contains("shares 1000.000001 exceed sellable quantity 1000 on venue 'MUNC'")
        );
    }

    #[test]
    fn resolve_sell_trade_shares_rejects_missing_selected_venue_sellable() {
        let err = resolve_sell_trade_shares(2.0, Some("2"), "MUNC", None, None)
            .expect_err("missing sellable should fail");
        assert!(
            err.to_string()
                .contains("missing sellable quantity for selected venue 'MUNC'")
        );
    }

    #[test]
    fn assert_phase2_matches_phase1_rejects_limit_price_mismatch() {
        let phase2 = Phase2Input {
            portfolio_id: None,
            confirmation_id: "scb1_test".to_string(),
            acknowledge_appropriateness_warning: false,
            isin: "DE0007100000".to_string(),
            sizing: TradeSizingInput::Amount(ParsedNumericInput {
                raw: "500".to_string(),
                normalized: "500".to_string(),
                value: 500.0,
            }),
            venue: None,
            order_type: ORDER_TYPE_LIMIT.to_string(),
            limit_price: Some("123.45".to_string()),
            stop_price: None,
            limit_price_value: Some(123.45),
            stop_price_value: None,
            trailing_stop: None,
        };
        let phase1 = ConfirmationPhase1Input {
            portfolio_id: None,
            side: ORDER_SIDE_BUY.to_string(),
            isin: "DE0007100000".to_string(),
            amount: Some("500".to_string()),
            shares: None,
            venue: None,
            order_type: ORDER_TYPE_LIMIT.to_string(),
            limit_price: Some("120".to_string()),
            stop_price: None,
            trailing_stop: None,
            initial_stop_price: None,
        };

        let err = assert_phase2_matches_phase1_input(TradeSide::Buy, &phase2, &phase1)
            .expect_err("limit mismatch should fail");
        assert!(err.to_string().contains("--limit-price does not match"));
    }

    #[test]
    fn assert_phase2_matches_phase1_rejects_stop_price_mismatch() {
        let phase2 = Phase2Input {
            portfolio_id: None,
            confirmation_id: "scb1_test".to_string(),
            acknowledge_appropriateness_warning: false,
            isin: "DE0007100000".to_string(),
            sizing: TradeSizingInput::Amount(ParsedNumericInput {
                raw: "500".to_string(),
                normalized: "500".to_string(),
                value: 500.0,
            }),
            venue: None,
            order_type: ORDER_TYPE_STOP.to_string(),
            limit_price: None,
            stop_price: Some("88.10".to_string()),
            limit_price_value: None,
            stop_price_value: Some(88.10),
            trailing_stop: None,
        };
        let phase1 = ConfirmationPhase1Input {
            portfolio_id: None,
            side: ORDER_SIDE_BUY.to_string(),
            isin: "DE0007100000".to_string(),
            amount: Some("500".to_string()),
            shares: None,
            venue: None,
            order_type: ORDER_TYPE_STOP.to_string(),
            limit_price: None,
            stop_price: Some("87.50".to_string()),
            trailing_stop: None,
            initial_stop_price: None,
        };

        let err = assert_phase2_matches_phase1_input(TradeSide::Buy, &phase2, &phase1)
            .expect_err("stop mismatch should fail");
        assert!(err.to_string().contains("--stop-price does not match"));
    }

    #[test]
    fn appropriateness_warning_acknowledgement_is_required_only_when_stored() {
        let prepared = sample_prepared_trade_for_phase2_validation();
        let mut stored = sample_trade_confirmation_for_phase2_validation(&prepared);
        stored.requires_appropriateness_warning_acknowledgement = true;
        let mut phase2 = Phase2Input {
            portfolio_id: None,
            confirmation_id: "scb1_test".to_string(),
            acknowledge_appropriateness_warning: false,
            isin: "DE0007100000".to_string(),
            sizing: TradeSizingInput::Amount(ParsedNumericInput {
                raw: "500".to_string(),
                normalized: "500".to_string(),
                value: 500.0,
            }),
            venue: None,
            order_type: ORDER_TYPE_MARKET.to_string(),
            limit_price: None,
            stop_price: None,
            limit_price_value: None,
            stop_price_value: None,
            trailing_stop: None,
        };

        let err = ensure_appropriateness_warning_acknowledgement(&phase2, &stored)
            .expect_err("missing ack should fail");
        assert!(
            err.to_string()
                .contains("--acknowledge-appropriateness-warning")
        );

        phase2.acknowledge_appropriateness_warning = true;
        ensure_appropriateness_warning_acknowledgement(&phase2, &stored)
            .expect("explicit acknowledgement should satisfy the warning requirement");

        stored.requires_appropriateness_warning_acknowledgement = false;
        phase2.acknowledge_appropriateness_warning = false;
        ensure_appropriateness_warning_acknowledgement(&phase2, &stored)
            .expect("no acknowledgement should be needed when phase 1 did not require it");
    }

    #[test]
    fn validate_order_price_flags_accepts_limit() {
        let prices = validate_order_price_flags(
            crate::cli::BrokerTradeOrderType::Limit,
            Some("123.45"),
            None,
        )
        .expect("limit prices should validate");
        assert_eq!(prices.limit_price.as_deref(), Some("123.45"));
        assert_eq!(prices.stop_price, None);
    }

    #[test]
    fn parse_phase1_intent_buy_accepts_derivative_isin() {
        let args = crate::cli::BrokerTradeBuyArgs {
            portfolio_id: None,
            isin: Some("DE000HSBC123".to_string()),
            amount: Some("500".to_string()),
            shares: None,
            order_type: crate::cli::BrokerTradeOrderType::Market,
            limit_price: None,
            stop_price: None,
            venue: Some("gettex".to_string()),
            confirm: None,
            acknowledge_appropriateness_warning: false,
            json: true,
        };

        let intent = parse_phase1_intent_buy(&args).expect("phase 1 intent");
        let confirmation =
            parse_phase1_input_for_confirmation_buy(&args).expect("phase 1 confirmation input");

        assert_eq!(intent.isin, "DE000HSBC123");
        assert_eq!(intent.venue_override.as_deref(), Some("MUNC"));
        assert_eq!(confirmation.isin, "DE000HSBC123");
        assert_eq!(confirmation.venue.as_deref(), Some(VENUE_MUNC));
    }

    #[test]
    fn parse_phase1_sell_canonicalizes_gettex_alias_for_intent_and_confirmation() {
        let args = crate::cli::BrokerTradeSellArgs {
            portfolio_id: None,
            isin: Some("DE000HSBC123".to_string()),
            shares: Some("3".to_string()),
            order_type: crate::cli::BrokerTradeOrderType::Market,
            limit_price: None,
            stop_price: None,
            venue: Some("gettex".to_string()),
            confirm: None,
            json: true,
            trail_amount: None,
            trail_percent: None,
        };

        let intent = parse_phase1_intent_sell(&args).expect("phase 1 sell intent");
        let confirmation =
            parse_phase1_input_for_confirmation_sell(&args).expect("phase 1 sell confirmation");

        assert_eq!(intent.venue_override.as_deref(), Some(VENUE_MUNC));
        assert_eq!(confirmation.venue.as_deref(), Some(VENUE_MUNC));
    }

    #[test]
    fn parse_phase1_intent_buy_accepts_shares_input() {
        let args = crate::cli::BrokerTradeBuyArgs {
            portfolio_id: None,
            isin: Some("DE000HSBC123".to_string()),
            amount: None,
            shares: Some("3".to_string()),
            order_type: crate::cli::BrokerTradeOrderType::Market,
            limit_price: None,
            stop_price: None,
            venue: Some("gettex".to_string()),
            confirm: None,
            acknowledge_appropriateness_warning: false,
            json: true,
        };

        let intent = parse_phase1_intent_buy(&args).expect("phase 1 intent");
        let confirmation =
            parse_phase1_input_for_confirmation_buy(&args).expect("phase 1 confirmation input");

        assert_eq!(intent.isin, "DE000HSBC123");
        assert_eq!(intent.amount, None);
        assert_eq!(intent.shares, Some(NumberOfShares::Whole(3)));
        assert_eq!(intent.shares_str.as_deref(), Some("3"));
        assert_eq!(confirmation.amount, None);
        assert_eq!(confirmation.shares.as_deref(), Some("3"));
    }

    #[test]
    fn parse_phase1_intent_buy_rejects_oversized_whole_share_input() {
        let mut args = crate::cli::BrokerTradeBuyArgs {
            portfolio_id: None,
            isin: Some("DE000HSBC123".to_string()),
            amount: None,
            shares: Some("9007199254740993".to_string()),
            order_type: crate::cli::BrokerTradeOrderType::Market,
            limit_price: None,
            stop_price: None,
            venue: None,
            confirm: None,
            acknowledge_appropriateness_warning: false,
            json: true,
        };

        for shares in ["1000000000", "9007199254740993"] {
            args.shares = Some(shares.to_string());
            let error = parse_phase1_intent_buy(&args).unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("positive whole number below 1000000000")
            );
        }
    }

    #[test]
    fn parse_phase1_intent_buy_rejects_both_amount_and_shares() {
        let args = crate::cli::BrokerTradeBuyArgs {
            portfolio_id: None,
            isin: Some("DE000HSBC123".to_string()),
            amount: Some("500".to_string()),
            shares: Some("3".to_string()),
            order_type: crate::cli::BrokerTradeOrderType::Market,
            limit_price: None,
            stop_price: None,
            venue: None,
            confirm: None,
            acknowledge_appropriateness_warning: false,
            json: true,
        };

        let err = parse_phase1_intent_buy(&args).expect_err("xor violation should fail");
        assert!(err.to_string().contains("--amount or --shares"));
    }

    #[test]
    fn parse_phase1_intent_buy_requires_amount_or_shares() {
        let args = crate::cli::BrokerTradeBuyArgs {
            portfolio_id: None,
            isin: Some("DE000HSBC123".to_string()),
            amount: None,
            shares: None,
            order_type: crate::cli::BrokerTradeOrderType::Market,
            limit_price: None,
            stop_price: None,
            venue: None,
            confirm: None,
            acknowledge_appropriateness_warning: false,
            json: true,
        };

        let err = parse_phase1_intent_buy(&args).expect_err("missing sizing should fail");
        assert!(err.to_string().contains("--amount or --shares"));
    }

    #[test]
    fn fractional_buy_parsing_preserves_original_shares_for_confirmation_replay() {
        let (_, quote, gate, _) = fractional_calculation_fixture(TradeSide::Buy, "1.234567");
        for raw in ["1.234567", "+1.234567"] {
            let mut args = crate::cli::BrokerTradeBuyArgs {
                portfolio_id: None,
                isin: Some("DE000HSBC123".to_string()),
                amount: None,
                shares: Some(raw.to_string()),
                order_type: crate::cli::BrokerTradeOrderType::Market,
                limit_price: None,
                stop_price: None,
                venue: Some("eix".to_string()),
                confirm: None,
                acknowledge_appropriateness_warning: false,
                json: true,
            };

            let (phase1, intent) = parse_phase1_buy(&args).expect("fractional shares should parse");
            assert_eq!(phase1.shares.as_deref(), Some(raw));
            args.confirm = Some("scb1_test".to_string());
            let phase2 = parse_phase2_input_buy(&args).unwrap();
            assert_phase2_matches_phase1_input(TradeSide::Buy, &phase2, &phase1).unwrap();
            let replay_intent = build_phase2_intent(TradeSide::Buy, &phase2, &phase1).unwrap();
            for intent in [intent, replay_intent] {
                assert_eq!(intent.shares_str.as_deref(), Some("1.234567"));
                let calculation = calculate_trade_quantities(&intent, &quote, &gate).unwrap();
                assert_eq!(calculation.number_of_shares_str, "1.234567");
            }
            args.shares = Some("1.234568".to_string());
            let changed = parse_phase2_input_buy(&args).unwrap();
            assert!(
                assert_phase2_matches_phase1_input(TradeSide::Buy, &changed, &phase1)
                    .unwrap_err()
                    .to_string()
                    .contains("--shares does not match")
            );
        }
    }

    #[test]
    fn parse_phase1_intent_buy_rejects_zero_and_negative_shares() {
        for shares in ["0", "-1"] {
            let args = crate::cli::BrokerTradeBuyArgs {
                portfolio_id: None,
                isin: Some("DE000HSBC123".to_string()),
                amount: None,
                shares: Some(shares.to_string()),
                order_type: crate::cli::BrokerTradeOrderType::Market,
                limit_price: None,
                stop_price: None,
                venue: None,
                confirm: None,
                acknowledge_appropriateness_warning: false,
                json: true,
            };

            let err = parse_phase1_intent_buy(&args).expect_err("invalid shares should fail");
            assert!(
                err.to_string().contains("positive"),
                "unexpected error for {shares}: {err}"
            );
        }
    }

    #[test]
    fn assert_phase2_matches_phase1_rejects_buy_sizing_mode_mismatch() {
        let phase2 = Phase2Input {
            portfolio_id: None,
            confirmation_id: "scb1_test".to_string(),
            acknowledge_appropriateness_warning: false,
            isin: "DE0007100000".to_string(),
            sizing: TradeSizingInput::WholeShares(ParsedWholeSharesInput {
                raw: "3".to_string(),
                normalized: "3".to_string(),
                value: 3,
            }),
            venue: None,
            order_type: ORDER_TYPE_MARKET.to_string(),
            limit_price: None,
            stop_price: None,
            limit_price_value: None,
            stop_price_value: None,
            trailing_stop: None,
        };
        let phase1 = ConfirmationPhase1Input {
            portfolio_id: None,
            side: ORDER_SIDE_BUY.to_string(),
            isin: "DE0007100000".to_string(),
            amount: Some("500".to_string()),
            shares: None,
            venue: None,
            order_type: ORDER_TYPE_MARKET.to_string(),
            limit_price: None,
            stop_price: None,
            trailing_stop: None,
            initial_stop_price: None,
        };

        let err = assert_phase2_matches_phase1_input(TradeSide::Buy, &phase2, &phase1)
            .expect_err("sizing mode mismatch should fail");
        assert!(err.to_string().contains("--amount does not match"));
    }

    #[test]
    fn stop_limit_replay_trims_prices_but_preserves_numeric_spelling() {
        for amount_buy in [true, false] {
            let args = |confirm| crate::cli::BrokerTradeBuyArgs {
                portfolio_id: None,
                isin: Some(" de0007100000 ".to_string()),
                amount: amount_buy.then(|| " 1000.00 ".to_string()),
                shares: (!amount_buy).then(|| " 09 ".to_string()),
                order_type: crate::cli::BrokerTradeOrderType::StopLimit,
                limit_price: Some(" 110.00 ".to_string()),
                stop_price: Some(" 105.00 ".to_string()),
                venue: Some(" xetra ".to_string()),
                confirm,
                acknowledge_appropriateness_warning: false,
                json: true,
            };
            let (phase1, intent) = parse_phase1_buy(&args(None)).expect("phase 1");
            let mut phase2_args = args(Some("scb1_test".to_string()));
            phase2_args.venue = Some("XETR".to_string());
            let phase2 = parse_phase2_input_buy(&phase2_args).expect("phase 2");
            assert_phase2_matches_phase1_input(TradeSide::Buy, &phase2, &phase1)
                .expect("trimmed replay");
            assert_eq!(phase1.limit_price.as_deref(), Some("110.00"));
            assert_eq!(phase1.stop_price.as_deref(), Some("105.00"));
            assert_eq!(intent.order_type, "stop-limit");
            if amount_buy {
                phase2_args.amount = Some("1000".to_string());
            } else {
                phase2_args.shares = Some("9".to_string());
            }
            let phase2 = parse_phase2_input_buy(&phase2_args).expect("valid numeric spelling");
            assert!(assert_phase2_matches_phase1_input(TradeSide::Buy, &phase2, &phase1).is_err());
        }
    }

    #[test]
    fn stop_limit_prices_and_type_bind_preview_checksum() {
        let hashes = |limit, stop, order_type| {
            checksum_for_payload(&intent_checksum_payload(IntentChecksumInput {
                env: crate::channel::current_env(),
                account_id: "account-1",
                portfolio_id: "portfolio-1",
                side: "buy",
                order_type,
                isin: "DE0007100000",
                amount: Some("1000"),
                shares: None,
                limit_price: Some(limit),
                stop_price: Some(stop),
                venue_override: Some("XETR"),
                trailing_stop: None,
            }))
        };
        let original = hashes("110", "105", "stop-limit");
        for changed in [
            hashes("111", "105", "stop-limit"),
            hashes("110", "106", "stop-limit"),
            hashes("110.00", "105", "stop-limit"),
            hashes("110", "105", "stop"),
        ] {
            assert_ne!(original, changed);
        }
    }

    #[test]
    fn stop_limit_amount_sizing_uses_ask_and_controls_use_rounded_estimate() {
        let mut intent = trade_intent_for_preparation_test(TradeSide::Buy, None);
        intent.amount = Some(1000.0);
        intent.amount_str = Some("1000".to_string());
        intent.order_type = ORDER_TYPE_STOP_LIMIT.to_string();
        intent.stop_price = Some(105.1234569);
        intent.stop_price_str = Some("105.1234569".to_string());
        intent.limit_price = Some(110.0);
        intent.limit_price_str = Some("110".to_string());
        let quote = SecurityTick {
            ask_price: Some(101.0),
            bid_price: Some(99.0),
            mid_price: 100.0,
            currency: "EUR".to_string(),
            is_outdated: false,
            timestamp_utc: None,
        };
        let calculation = calculate_trade_quantities(
            &intent,
            &quote,
            &sample_tradability_gate_for_calculation(TradeSide::Buy),
        )
        .expect("calculate");
        assert_eq!(calculation.number_of_shares, NumberOfShares::Whole(9));
        assert_eq!(calculation.sizing_price_basis, "ask_price");
        assert_eq!(calculation.estimate_price_basis, "stop_price");
        assert_eq!(calculation.estimated_order_volume, 946.1111);
        assert!(calculation.estimated_order_volume_raw > calculation.estimated_order_volume);
        for (cap, passes) in [("946.1111", true), ("946.11109", false)] {
            let policy = TradeControlsPolicy::from_config(&crate::config::TradeControlsConfig {
                max_order_notional: Some(cap.to_string()),
                ..Default::default()
            });
            assert_eq!(
                policy
                    .check_estimated_order_volume(calculation.estimated_order_volume)
                    .is_ok(),
                passes
            );
        }
    }

    #[test]
    fn validate_stop_limit_requires_independent_positive_prices() {
        use crate::cli::BrokerTradeOrderType;
        for invalid in [
            None,
            Some(""),
            Some(" "),
            Some("bad"),
            Some("NaN"),
            Some("inf"),
            Some("-inf"),
            Some("0"),
            Some("-1"),
            Some("1e309"),
        ] {
            assert!(
                validate_order_price_flags(BrokerTradeOrderType::StopLimit, invalid, Some("105"))
                    .is_err()
            );
            assert!(
                validate_order_price_flags(BrokerTradeOrderType::StopLimit, Some("110"), invalid)
                    .is_err()
            );
        }
        for (limit, stop) in [("110", "105"), ("105", "105"), ("90", "105")] {
            let prices = validate_order_price_flags(
                BrokerTradeOrderType::StopLimit,
                Some(limit),
                Some(stop),
            )
            .expect("valid relationship");
            assert_eq!(prices.limit_price.as_deref(), Some(limit));
            assert_eq!(prices.stop_price.as_deref(), Some(stop));
        }
        for order_type in [
            BrokerTradeOrderType::Market,
            BrokerTradeOrderType::Limit,
            BrokerTradeOrderType::Stop,
        ] {
            assert!(validate_order_price_flags(order_type, Some("110"), Some("105")).is_err());
        }
    }

    #[test]
    fn validate_order_price_flags_rejects_market_with_prices() {
        let err = validate_order_price_flags(
            crate::cli::BrokerTradeOrderType::Market,
            Some("123.45"),
            None,
        )
        .expect_err("market with limit should fail");
        assert!(err.to_string().contains("--order-type market"));
    }

    #[test]
    fn validate_order_price_flags_rejects_stop_price_for_limit_order() {
        let err = validate_order_price_flags(
            crate::cli::BrokerTradeOrderType::Limit,
            Some("123.45"),
            Some("120"),
        )
        .expect_err("both prices should fail");
        assert!(
            err.to_string()
                .contains("--order-type limit does not allow --stop-price")
        );
    }

    #[test]
    fn validate_order_price_flags_requires_stop_for_stop_order() {
        let err = validate_order_price_flags(crate::cli::BrokerTradeOrderType::Stop, None, None)
            .expect_err("missing stop should fail");
        assert!(err.to_string().contains("--stop-price is required"));
    }

    #[test]
    fn ensure_price_warning_quote_legs_rejects_buy_limit_without_ask() {
        let intent = TradeIntent {
            side: TradeSide::Buy,
            isin: "DE0007100000".to_string(),
            amount: Some(500.0),
            amount_str: Some("500".to_string()),
            shares: None,
            shares_str: None,
            order_type: ORDER_TYPE_LIMIT.to_string(),
            limit_price: Some(48.5),
            stop_price: None,
            limit_price_str: Some("48.50".to_string()),
            stop_price_str: None,
            venue_override: Some("SEIX".to_string()),
            locale: "en_DE".to_string(),
            trailing_stop: None,
        };
        let quote = SecurityTick {
            ask_price: None,
            bid_price: Some(48.2),
            mid_price: 48.3,
            currency: "EUR".to_string(),
            is_outdated: false,
            timestamp_utc: Some("2026-03-10T19:25:29.000Z".to_string()),
        };

        let err = ensure_price_warning_quote_legs(&intent, &quote)
            .expect_err("missing ask price should fail closed");
        assert_eq!(
            err.to_string(),
            "PRICE_WARNING_UNAVAILABLE: missing askPrice required for buy limit warning evaluation"
        );
    }

    #[test]
    fn ensure_price_warning_quote_legs_rejects_sell_limit_without_bid() {
        let intent = TradeIntent {
            side: TradeSide::Sell,
            isin: "DE0007100000".to_string(),
            amount: None,
            amount_str: None,
            shares: Some(NumberOfShares::Decimal(9.0)),
            shares_str: Some("9".to_string()),
            order_type: ORDER_TYPE_LIMIT.to_string(),
            limit_price: Some(48.5),
            stop_price: None,
            limit_price_str: Some("48.50".to_string()),
            stop_price_str: None,
            venue_override: Some("SEIX".to_string()),
            locale: "en_DE".to_string(),
            trailing_stop: None,
        };
        let quote = SecurityTick {
            ask_price: Some(48.8),
            bid_price: None,
            mid_price: 48.6,
            currency: "EUR".to_string(),
            is_outdated: false,
            timestamp_utc: Some("2026-03-10T19:25:29.000Z".to_string()),
        };

        let err = ensure_price_warning_quote_legs(&intent, &quote)
            .expect_err("missing bid price should fail closed");
        assert_eq!(
            err.to_string(),
            "PRICE_WARNING_UNAVAILABLE: missing bidPrice required for sell limit warning evaluation"
        );
    }

    #[test]
    fn phase2_snapshot_check_ignores_missing_warning_only_quote_legs() {
        let mut prepared = sample_prepared_trade_for_phase2_validation();
        let stored = sample_trade_confirmation_for_phase2_validation(&prepared);

        prepared.quote_ask_price_value = None;
        prepared.quote_ask_price = None;
        prepared.quote_bid_price_value = None;
        prepared.quote_bid_price = None;

        ensure_phase2_snapshot_matches(&prepared, &stored)
            .expect("phase 2 snapshot checks should ignore warning-only quote legs");
    }

    #[test]
    fn execute_broker_trade_cancel_happy_path_returns_acceptance_payload() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut server = Server::new();
        let _channel_guard = TestChannelGuard::for_server(&server);
        let _cfg_guard = EnvGuard::set("SC_CONFIG_DIR", tmp.path().to_string_lossy().to_string());
        let config = sample_config();
        ensure_runtime_dpop_key(&config);
        let mut session_manager = crate::session::SessionManager::new(&config).expect("session");
        session_manager
            .save_active(&sample_stored_session(crate::channel::current_env()))
            .expect("save session");

        let cancel_mock = server
            .mock("POST", "/")
            .match_header("authorization", expected_authorization_header())
            .match_body(Matcher::Regex("BrokerCancelOrder".to_string()))
            .match_body(Matcher::PartialJson(json!({
                "variables": {
                    "portfolioId": "portfolio-1",
                    "orderId": "order-1"
                }
            })))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{
                    "data": {
                        "cancelOrder": {
                            "id": "portfolio-1"
                        }
                    }
                }"#,
            )
            .create();

        let payload = execute_broker_trade_cancel(
            crate::cli::BrokerTradeCancelArgs {
                order_id: " order-1 ".to_string(),
                portfolio_id: Some("portfolio-1".to_string()),
                json: true,
            },
            &config,
            &mut session_manager,
        )
        .expect("cancel payload");

        assert_eq!(
            payload.get("account_id").and_then(Value::as_str),
            Some("person-1")
        );
        assert_eq!(
            payload
                .pointer("/resolution/account")
                .and_then(Value::as_str),
            Some("auto_session_person_id")
        );
        assert_eq!(
            payload
                .pointer("/resolution/portfolio")
                .and_then(Value::as_str),
            Some("explicit")
        );
        assert_eq!(
            payload.pointer("/result/order_id").and_then(Value::as_str),
            Some("order-1")
        );
        assert_eq!(payload.pointer("/result/accepted"), Some(&json!(true)));

        cancel_mock.assert();
    }

    #[test]
    fn execute_broker_trade_cancel_rejects_blank_order_id_before_session_lookup() {
        let _lock = crate::lock_test_env();
        let tmp = tempfile::tempdir().expect("tempdir");
        let _cfg_guard = EnvGuard::set("SC_CONFIG_DIR", tmp.path().to_string_lossy().to_string());
        let config = sample_config();
        let mut session_manager = crate::session::SessionManager::new(&config).expect("session");

        let err = execute_broker_trade_cancel(
            crate::cli::BrokerTradeCancelArgs {
                order_id: "   ".to_string(),
                portfolio_id: None,
                json: true,
            },
            &config,
            &mut session_manager,
        )
        .expect_err("blank order_id should fail before session lookup");

        assert_eq!(
            err.to_string(),
            "Trade input invalid: field 'order_id' must be a non-empty string"
        );
    }
    use crate::trade::round_estimated_order_volume_for_ex_ante;
    include!("trade_execution_trailing_tests.rs");
    include!("broker/trade/numeric_flow_tests.rs");
    include!("broker/trade/fractional_numeric_tests.rs");
    mod submission_flow {
        use super::*;
        include!("broker/trade/submission/flow_tests.rs");
    }
}
