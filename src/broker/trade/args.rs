use clap::{Args, Subcommand, ValueEnum};

use crate::platform::EXECUTABLE_NAME;

#[derive(Debug, Args)]
pub struct BrokerTradeArgs {
    #[command(subcommand)]
    pub command: BrokerTradeCommand,
}

#[derive(Debug, Subcommand)]
pub enum BrokerTradeCommand {
    #[command(about = "Inspect or reset the saved local trade confirmation")]
    Reset(BrokerTradeResetArgs),
    #[command(about = "Start BUY trade flow (checks, disclosure, and submit)")]
    Buy(BrokerTradeBuyArgs),
    #[command(about = "Start SELL trade flow (checks, disclosure, and submit)")]
    Sell(BrokerTradeSellArgs),
    #[command(
        about = "Cancel a pending broker order",
        after_help = format!("Note:\n  The order ID returned by {EXECUTABLE_NAME} broker trade buy or {EXECUTABLE_NAME} broker trade sell\n  is the same transaction ID shown as id in {EXECUTABLE_NAME} broker transactions.")
    )]
    Cancel(BrokerTradeCancelArgs),
}

#[derive(Debug, Args)]
pub struct BrokerTradeResetArgs {
    #[arg(
        long,
        help = "Reset the exact local record shown by running this command without --attempt"
    )]
    pub attempt: Option<String>,
    #[arg(long, help = "Print compact JSON")]
    pub json: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum BrokerTradeOrderType {
    Market,
    Limit,
    Stop,
    StopLimit,
    /// Sell with a stop that follows favourable price movements.
    TrailingStop,
}

#[derive(Debug, Args)]
pub struct BrokerTradeBuyArgs {
    #[arg(
        long,
        help = "Portfolio id override; repeat the same value with --confirm"
    )]
    pub portfolio_id: Option<String>,

    #[arg(long, help = "Security ISIN (required for phase 1 and phase 2)")]
    pub isin: Option<String>,

    #[arg(
        long,
        help = "Intended order amount in account currency (positive decimal, mutually exclusive with --shares)"
    )]
    pub amount: Option<String>,

    #[arg(
        long,
        help = "Shares to buy (positive decimal; fractional shares require eligible EIX instrument/portfolio; mutually exclusive with --amount)"
    )]
    pub shares: Option<String>,

    #[arg(long, value_enum, default_value_t = BrokerTradeOrderType::Market, help = "Order type")]
    pub order_type: BrokerTradeOrderType,

    #[arg(
        long,
        help = "Execution price limit (required for --order-type limit or stop-limit)"
    )]
    pub limit_price: Option<String>,

    #[arg(
        long,
        help = "Activation trigger price (required for --order-type stop or stop-limit)"
    )]
    pub stop_price: Option<String>,

    #[arg(long, help = crate::trade_venue::VENUE_OVERRIDE_HELP)]
    pub venue: Option<String>,

    #[arg(
        long,
        help = "Phase 2 confirmation id from phase 1 preview output; run phase 1 args plus --confirm to submit"
    )]
    pub confirm: Option<String>,

    #[arg(
        long,
        alias = "accept-unsuitable",
        requires = "confirm",
        help = "Acknowledge the appropriateness warning when required by the phase 1 preview (phase 2 only)"
    )]
    pub acknowledge_appropriateness_warning: bool,

    #[arg(long, help = "Print compact JSON")]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct BrokerTradeSellArgs {
    #[arg(
        long,
        help = "Portfolio id override; repeat the same value with --confirm"
    )]
    pub portfolio_id: Option<String>,

    #[arg(long, help = "Security ISIN (required for phase 1 and phase 2)")]
    pub isin: Option<String>,

    #[arg(
        long,
        help = "Shares to sell (positive decimal; EIX fractional shares require eligibility; required for phase 1 and phase 2)"
    )]
    pub shares: Option<String>,

    #[arg(long, value_enum, default_value_t = BrokerTradeOrderType::Market, help = "Order type")]
    pub order_type: BrokerTradeOrderType,

    #[arg(
        long,
        help = "Execution price limit (required for --order-type limit or stop-limit)"
    )]
    pub limit_price: Option<String>,

    #[arg(
        long,
        help = "Activation trigger price (required for --order-type stop or stop-limit)"
    )]
    pub stop_price: Option<String>,

    #[arg(
        long,
        conflicts_with = "trail_percent",
        help = "Trailing-stop distance in EUR; use exactly one of --trail-amount or --trail-percent"
    )]
    pub trail_amount: Option<String>,

    #[arg(
        long,
        conflicts_with = "trail_amount",
        help = "Trailing-stop distance in percent (5 means 5%); minimum 0.5%"
    )]
    pub trail_percent: Option<String>,

    #[arg(long, help = crate::trade_venue::VENUE_OVERRIDE_HELP)]
    pub venue: Option<String>,

    #[arg(
        long,
        help = "Phase 2 confirmation id from phase 1 preview output; run phase 1 args plus --confirm to submit"
    )]
    pub confirm: Option<String>,

    #[arg(long, help = "Print compact JSON")]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct BrokerTradeCancelArgs {
    #[arg(
        long,
        help = format!("Order ID returned by trade placement; same transaction ID shown as id in {EXECUTABLE_NAME} broker transactions")
    )]
    pub order_id: String,

    #[arg(long, help = "Portfolio id override")]
    pub portfolio_id: Option<String>,

    #[arg(long, help = "Print compact JSON")]
    pub json: bool,
}

#[cfg(test)]
mod tests {
    use crate::cli::Cli;
    use clap::Parser;

    #[test]
    fn trade_buy_and_sell_accept_portfolio_override_in_both_phases() {
        for side in ["buy", "sell"] {
            for confirmed in [false, true] {
                let mut argv = vec![
                    "sc",
                    "broker",
                    "trade",
                    side,
                    "--isin",
                    "DE0007100000",
                    "--shares",
                    "2",
                    "--portfolio-id",
                    "portfolio-2",
                ];
                if confirmed {
                    argv.extend(["--confirm", "scb1_test"]);
                }
                Cli::try_parse_from(argv).expect("per-order portfolio selection");
            }
        }
    }
}
