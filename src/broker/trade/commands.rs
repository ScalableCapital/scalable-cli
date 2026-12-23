use super::confirmation::ConfirmationPhase1Input;
use crate::platform::EXECUTABLE_NAME;

fn shell_argument(value: &str) -> String {
    if !value.is_empty()
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
    {
        value.to_string()
    } else {
        format!("'{}'", value.replace('\'', "'\"'\"'"))
    }
}

fn append_phase1_sizing_argument(cmd: &mut String, phase1_input: &ConfirmationPhase1Input) {
    if let Some(amount) = phase1_input.amount.as_deref() {
        cmd.push_str(&format!(" --amount {amount}"));
    } else if let Some(shares) = phase1_input.shares.as_deref() {
        cmd.push_str(&format!(" --shares {shares}"));
    }
}

pub(crate) fn build_phase2_command_template(
    confirmation_id: &str,
    phase1_input: &ConfirmationPhase1Input,
    requires_appropriateness_warning_acknowledgement: bool,
    json_mode: bool,
) -> String {
    let mut cmd = build_phase1_command_template(phase1_input, false);
    cmd.push_str(&format!(" --confirm {confirmation_id}"));
    if requires_appropriateness_warning_acknowledgement {
        cmd.push_str(" --acknowledge-appropriateness-warning");
    }
    if json_mode {
        cmd.push_str(" --json");
    }
    cmd
}

pub(crate) fn build_phase1_command_template(
    phase1_input: &ConfirmationPhase1Input,
    json_mode: bool,
) -> String {
    let mut cmd = format!(
        "{EXECUTABLE_NAME} broker trade {} --isin {} --order-type {}",
        phase1_input.side, phase1_input.isin, phase1_input.order_type
    );
    append_phase1_sizing_argument(&mut cmd, phase1_input);
    if let Some(portfolio_id) = phase1_input.portfolio_id.as_deref() {
        cmd.push_str(&format!(" --portfolio-id {}", shell_argument(portfolio_id)));
    }
    if let Some(venue) = phase1_input.venue.as_deref() {
        cmd.push_str(&format!(" --venue {venue}"));
    }
    if let Some(limit_price) = phase1_input.limit_price.as_deref() {
        cmd.push_str(&format!(" --limit-price {limit_price}"));
    }
    if let Some(stop_price) = phase1_input.stop_price.as_deref() {
        cmd.push_str(&format!(" --stop-price {stop_price}"));
    }
    if let Some(trailing) = &phase1_input.trailing_stop {
        cmd.push_str(&format!(" {} {}", trailing.flag(), trailing.offset_str()));
    }
    if json_mode {
        cmd.push_str(" --json");
    }
    cmd
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_phase1_input(side: &str) -> ConfirmationPhase1Input {
        let (amount, shares) = match side {
            "buy" => (Some("500".to_string()), None),
            "sell" => (None, Some("9".to_string())),
            other => panic!("unsupported sample side {other}"),
        };
        ConfirmationPhase1Input {
            portfolio_id: None,
            side: side.to_string(),
            isin: "DE0007100000".to_string(),
            amount,
            shares,
            venue: Some("SEIX".to_string()),
            order_type: "stop-limit".to_string(),
            limit_price: Some("48.50".to_string()),
            stop_price: Some("47.00".to_string()),
            trailing_stop: None,
            initial_stop_price: None,
        }
    }

    fn sample_phase1_input_buy_shares() -> ConfirmationPhase1Input {
        ConfirmationPhase1Input {
            portfolio_id: None,
            side: "buy".to_string(),
            isin: "DE0007100000".to_string(),
            amount: None,
            shares: Some("9".to_string()),
            venue: Some("SEIX".to_string()),
            order_type: "stop-limit".to_string(),
            limit_price: Some("48.50".to_string()),
            stop_price: Some("47.00".to_string()),
            trailing_stop: None,
            initial_stop_price: None,
        }
    }

    #[test]
    fn phase1_command_template_places_json_at_end() {
        let template = build_phase1_command_template(&sample_phase1_input("buy"), true);

        assert_eq!(
            template,
            format!(
                "{EXECUTABLE_NAME} broker trade buy --isin DE0007100000 --order-type stop-limit --amount 500 --venue SEIX --limit-price 48.50 --stop-price 47.00 --json"
            )
        );
    }

    #[test]
    fn phase2_command_template_includes_confirm_before_json() {
        let template =
            build_phase2_command_template("scb1_test", &sample_phase1_input("sell"), false, true);

        assert_eq!(
            template,
            format!(
                "{EXECUTABLE_NAME} broker trade sell --isin DE0007100000 --order-type stop-limit --shares 9 --venue SEIX --limit-price 48.50 --stop-price 47.00 --confirm scb1_test --json"
            )
        );
    }

    #[test]
    fn phase2_command_template_includes_acknowledge_appropriateness_warning_when_required() {
        let template =
            build_phase2_command_template("scb1_test", &sample_phase1_input("buy"), true, true);

        assert_eq!(
            template,
            format!(
                "{EXECUTABLE_NAME} broker trade buy --isin DE0007100000 --order-type stop-limit --amount 500 --venue SEIX --limit-price 48.50 --stop-price 47.00 --confirm scb1_test --acknowledge-appropriateness-warning --json"
            )
        );
    }

    #[test]
    fn phase1_command_template_uses_buy_shares_when_present() {
        let template = build_phase1_command_template(&sample_phase1_input_buy_shares(), true);

        assert_eq!(
            template,
            format!(
                "{EXECUTABLE_NAME} broker trade buy --isin DE0007100000 --order-type stop-limit --shares 9 --venue SEIX --limit-price 48.50 --stop-price 47.00 --json"
            )
        );
    }

    #[test]
    fn follow_up_commands_preserve_explicit_portfolio_selection() {
        for side in ["buy", "sell"] {
            let mut input = sample_phase1_input(side);
            input.portfolio_id = Some("portfolio-2".to_string());
            for json_mode in [false, true] {
                let preview = build_phase1_command_template(&input, json_mode);
                let confirm = build_phase2_command_template("scb1_test", &input, false, json_mode);
                for command in [preview, confirm] {
                    assert!(command.contains(" --portfolio-id portfolio-2 "));
                }
            }
        }
    }

    #[test]
    fn follow_up_commands_quote_portfolio_ids_as_a_single_shell_argument() {
        let mut input = sample_phase1_input("buy");
        input.portfolio_id = Some("portfolio's $(example)".to_string());
        let command = build_phase2_command_template("scb1_test", &input, false, true);
        assert!(command.contains(" --portfolio-id 'portfolio'\"'\"'s $(example)' "));
    }
}
