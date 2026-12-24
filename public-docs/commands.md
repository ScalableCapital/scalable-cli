# Command reference

Examples and behavior notes for Scalable CLI. Run `sc <command> --help` for all
available flags. Use `--json` for scripts and integrations.

[Scalable CLI](https://github.com/ScalableCapital/scalable-cli) · [Automation](automation.md) · [Configuration](configuration.md)

## Contents

- [Identity and session](#identity-and-session)
- [Broker context](#broker-context)
- [Quotes](#quotes)
- [Portfolio and market data](#portfolio-and-market-data)
- [Cash and buying power](#cash-and-buying-power)
- [Overnight savings](#overnight-savings)
- [Fixed-Term savings](#fixed-term-savings)
- [Wealth portfolios and valuation](#wealth-portfolios-and-valuation)
- [Retirement overview](#retirement-overview)
- [Watchlist, alerts and savings plans](#watchlist-alerts-and-savings-plans)
- [Trading](#trading)
- [Trade submission recovery](#recovering-from-a-failed-submission)

## Identity and session

```bash
sc whoami
sc logout
```

`sc whoami` also reports `session.local_read_only`. JSON output includes the
boolean at `data.session.local_read_only`.

For session limits, refresh, and revocation, see the
[automation guide](automation.md#session-lifetimes-and-refresh).

## Broker context

```bash
sc broker portfolios
sc broker context show
sc broker context select --portfolio-id <PORTFOLIO_ID>
```

`sc broker portfolios` discovers supported personal broker portfolio IDs without
changing the saved context. The result reports `none_available`,
`auto_resolved`, or `selection_required`. Persist an explicit choice only with
`sc broker context select --portfolio-id <PORTFOLIO_ID>`.

## Quotes

```bash
sc quotes --isin US0378331005,IE00B4L5Y983 --json
sc quotes --isin US0378331005 --isin IE00B4L5Y983 --quote-source gettex
```

`sc quotes` requires login but no portfolio selection. Pass up to **100 distinct ISINs**
using commas or repeated `--isin` flags. Each ISIN appears once, in first-seen
order. `--quote-source` applies to the entire batch.

JSON reports `data.requested_quote_source` and a status per entry in `data.items`:
`ok`, `not_found` (unknown ISIN), or `quote_unavailable` (no quote from that
source). Prices are decimal strings. Check `quote.venue` for the actual venue.
Use `sc broker quote` for portfolio-aware performance.

`quote.is_outdated` passes through the backend flag unchanged. It follows
trading-calendar rules: quotes from the current or previous trading day can have
`is_outdated: false`, subject to trading-day and overnight checks. It does not
guarantee a maximum quote age. Use `quote.timestamp_utc` to assess quote age.

The same semantics apply to `quote_is_outdated` in `sc broker quote`, `holdings`,
`watchlist`, and `search` (use `quote_timestamp_utc` for age), and to
`market_quote.is_outdated` in order previews (use `market_quote.timestamp_utc`).

`sc broker quote --isin <ISIN>` fails for an unknown instrument with
`broker_instrument_not_found` in JSON output and exit code `10`. A known
instrument without an available quote still succeeds with null quote fields.
Lookup failures and invalid backend responses are errors, not not-found results.

### Quote sources

`--quote-source` accepts `consolidated` (default), `gettex`/`MUNC`, `eix`/`SEIX`,
and `vestima`/`XVES`, case-insensitively. The CLI never substitutes another source.

Use it with `sc quotes` or these `sc broker` commands: `quote`, `holdings`,
`watchlist` (listing), `candlesticks`, and `performance-matrix`.
`sc broker search` always uses consolidated quotes.

## Portfolio and market data

Portfolio analytics (`sc broker analytics`) is unavailable in this
version. Portfolio overview, holdings, and transaction history remain available.

```bash
sc broker overview
sc broker cash-breakdown
sc broker transactions
sc broker transactions --crypto-ticker BTC --crypto-cursor <CURSOR>
sc broker transaction details --transaction-id <TRANSACTION_ID>
sc broker holdings
sc broker order-venues
sc broker portfolio-groups
sc broker portfolio-groups --group-id <GROUP_ID>
sc broker chart --timeframe 1y
sc broker chart --portfolio-id <PORTFOLIO_ID> --timeframe ytd --json
sc broker chart --isin US0378331005 --timeframe 1m
sc broker candlesticks --isin US0378331005 --timeframe one_month
sc broker candlesticks --isin US0378331005 --timeframe one_month --quote-source eix --json
sc broker quote --isin US0378331005
sc broker watchlist
sc broker search "apple"
sc broker derivatives search --underlying US0378331005 --type knockout --strategy long
sc broker security-news --isin US0378331005 --locale en_DE
```

Holdings output keeps securities in `items` and lists crypto coin positions in
`crypto_items`, including every backing ETP ISIN. Transactions use the same
separation: broker activity is in `items`, while crypto activity and its
independent pagination cursor are in `crypto.items` and `crypto.cursor`.
`--isin` selects securities only; `--crypto-ticker` selects crypto only. With
both filters, each stream returns its matching instrument. Without either,
both streams are included. Crypto supports a subset of transaction types and
statuses. If none of the selected types or statuses apply to crypto,
`crypto.items` is empty. Reinvestment filters select securities activity.
Continue each stream with `--cursor` or `--crypto-cursor` while preserving the
same filters. Transaction lists and details do not include document links.
View transaction documents in the Scalable app.

For `sc broker transaction details --transaction-id <TRANSACTION_ID> --json`,
prefer `result.history[].timestamp_utc` when interpreting event times. It is an
RFC 3339 timestamp in UTC ending in `Z`, or `null` when an unambiguous instant
is unavailable. The existing `timestamp` retains the original value and may
omit a timezone; do not assume it is UTC.

`sc broker chart --timeframe <TIMEFRAME>` returns historical portfolio valuation
and monetary absolute return. It uses your saved broker context or the sole
accessible portfolio. Use `--portfolio-id` to override the portfolio, or `--isin`
for a security price chart. These two flags are mutually exclusive.

Timeframes: `1d`, `7d`, `1m`, `3m`, `6m`, `ytd`, `1y`, `max`.
Use `--json` for all points and the separate closing reference point. Portfolio
JSON includes account/portfolio resolution and a `target: "portfolio"` result.
Monetary fields can be numbers or decimal strings. A series may contain only a
closing reference and zero data points. Charts contain historical data only,
with no live updates or calculated percentage returns.

`sc broker overview` reports the absolute return (`simpleAbsoluteReturn`) for
each available timeframe. It does not report a relative return percentage.

`sc broker chart` reports `broker_chart_data_unavailable` when the requested
timeframe is absent from a valid response. Try another timeframe or security.
The command does not substitute a different chart series. Malformed responses
report `broker_response_invalid`.

For cash and buying power, see [Cash and buying power](#cash-and-buying-power).

Use `sc broker performance-matrix --isin US0378331005` to get monthly,
quarterly and yearly performance. Select one group with
`--granularity monthly|quarterly|yearly` or choose a [quote source](#quote-sources).
Each entry contains its year, its month or quarter where applicable, and
absolute and relative performance as decimal strings. The matrix currency
applies to absolute values. Relative
performance is a ratio: `0.05` means a 5% gain. Completed periods use their
calendar-end close; the current month, quarter, or year uses the latest
available quote and is not a final period return.
An unavailable matrix is returned as `matrix: null`. Use `--json` for automation.

`sc broker candlesticks` returns open, high, low, and close decimal strings and
UTC interval bounds. It preserves backend values and order without generating
or correcting candles. Supported timeframes are `intraday`, `two_days`,
`one_week`, `one_month`, `three_months`, `six_months`, `year_to_date`, `one_year`,
and `max`.

Availability varies by [quote source](#quote-sources), security, and timeframe.
Empty history in a present series returns `candlesticks: []`. Missing or
malformed series report `broker_response_invalid`.

`--include-year-to-date` on holdings, watchlist listing, or search adds
`quote_performances` (`YEAR_TO_DATE` market return) and `quote_performance_date`.
`performance` is a ratio (`0.05` = 5%); `simple_absolute_return` uses
`quote_currency`. Unavailable returns use `[]`; unavailable dates use `null`.

`sc broker order-venues` lists the supported venues currently enabled for the
resolved portfolio. Its `venue` values (`gettex`, `xetra`, or `eix`) are valid
inputs for trade previews with `--venue`. The list does not prove that a
particular security or order is tradable. Run a fresh trade preview to validate
the selected venue and order inputs.

`sc broker portfolio-groups` returns all groups, their items, group-level since-buy
performance, and ungrouped holdings. Add `--group-id <GROUP_ID>` to narrow the
result to one existing group. Filtered reads keep the same JSON shape but return
an empty `ungrouped_items` list.

Manage group metadata with lifecycle commands. `update` changes only the supplied
fields. Use `--clear-description` to remove an existing description.

```bash
sc broker portfolio-groups create --name "AI portfolio" --description "tracked by agent"
sc broker portfolio-groups update --group-id <GROUP_ID> --name "Long-term portfolio"
sc broker portfolio-groups update --group-id <GROUP_ID> --clear-description
sc broker portfolio-groups reorder --group-ids group-c,group-a,group-b
sc broker portfolio-groups delete --group-id <GROUP_ID>
sc broker portfolio-groups assign --group-id <GROUP_ID> --isin US0378331005 --isin IE00B4ND3602
sc broker portfolio-groups unassign --group-id <GROUP_ID> --isin US0378331005
```

`assign` moves each supplied holding into the target group, automatically removing it
from any other group. `unassign` removes holdings from the named group and returns them
to the ungrouped holdings list. Assigning a holding already in the target group, or
unassigning one that is not in it, returns a validation error.

`reorder` sets the complete group order. Supply every current group ID exactly
once, including empty groups. IDs are case-sensitive, and surrounding whitespace
is ignored. Read `sc broker portfolio-groups` for the current IDs. Missing,
unknown, blank, or duplicate IDs return a validation error without changing the
order. An unchanged order succeeds without a write. The command returns the
current group state after a successful reorder. A concurrent change can still
cause the backend to reject the request.

`sc broker derivatives search` supports derivative discovery for a known
underlying ISIN. The selected derivative ISIN can then be quoted with
`sc broker quote --isin ...`. The CLI also verifies trade buy phase-1 input
acceptance for derivative-style ISINs.

### Transaction pagination and counts

For Broker and Overnight transaction results (`data.result` with `--json`),
`count` is the number of items returned by the CLI. `total` is the legacy,
deprecated upstream page count, preserved unchanged; it is **not** an all-pages
count. `count` and `total` may differ; the same applies to `crypto.count` and `crypto.total`.

Follow `cursor` with `--cursor` until `null`, keeping the same account and filters.
Broker securities and crypto paginate independently: follow `crypto.cursor` with
`--crypto-cursor` for crypto. Do not infer completion from `total` or page length.

## Cash and buying power

```bash
sc broker cash-breakdown
sc broker cash-breakdown --json
```

View cash, buying power, credit, and derivatives availability for the selected
broker portfolio in one compact response.

Key fields include:

- `cash_balance`: broker cash balance.
- `buying_power`: amount available to invest, including available credit.
- `buying_power_without_credit`: amount available to invest without credit.
- `available_credit_line` and `loaned`: available credit line and borrowing.

The response also includes pending buy-order amounts, estimated taxes, and
derivatives-specific availability. Values unavailable from the backend are
returned as `null`. Do not interpret them as zero.

## Overnight savings

```bash
sc overnight
sc overnight --savings-account-id <SAVINGS_ACCOUNT_ID>
sc overnight transactions --page-size 50 --type-filter interest
sc overnight transactions --savings-account-id <SAVINGS_ACCOUNT_ID> --json
```

`sc overnight` shows the dedicated overnight savings summary for supported
personal accounts. It auto-resolves the savings account when exactly one active
account is accessible. Otherwise, provide `--savings-account-id`.

`sc overnight transactions` lists the deposits, withdrawals, interest, and
other cash transactions for the selected overnight account. It supports cursor
pagination, repeatable `--type-filter`, text search, and time-window filters.
See [Transaction pagination and counts](#transaction-pagination-and-counts)
for `count`, deprecated `total`, and cursor continuation rules.
Transaction documents are available in the Scalable app and are not exposed by
the CLI. Run `sc overnight transactions --help` for all available filters.

## Fixed-Term savings

```bash
sc fixed-term list
sc fixed-term list --json
sc fixed-term details --fixed-term-account-id <FIXED_TERM_ACCOUNT_ID>
sc fixed-term details --fixed-term-account-id <FIXED_TERM_ACCOUNT_ID> --json
```

List your supported personal accounts, then use a returned ID to view the deposit,
term, rates, maturity, accrued gross interest, estimated payout, auto-renewal setting,
and available trustee allocation. Amounts and rates are decimal strings in JSON.
Unavailable values are `null` (shown as `<unavailable>` in text).

Supported states are `PENDING`, `ACTIVE`, and `CANCELLATION_REQUESTED`. Junior
accounts and unfinished onboarding (`CREATED` / `DOI_ACCEPTED`) are excluded,
including when an ID is supplied directly. The backend does not currently return
terminal accounts. Estimated payout is the backend estimate, not a guaranteed
amount. These commands only read data. They do not create, cancel, withdraw from,
or change auto-renewal for an account.

Unrecognized ownership or state values are reported as invalid backend responses.

## Watchlist, alerts and savings plans

```bash
sc broker watchlist add --isin US0378331005
sc broker watchlist remove --isin US0378331005
sc broker price-alerts --active-only
sc broker price-alerts add --isin US0378331005 --price 180.00
sc broker price-alerts add --ticker BTC --price 45000.00
sc broker price-alerts update --alert-id <ALERT_ID> --price 185.00
sc broker price-alerts remove --alert-id <ALERT_ID>
sc broker savings-plans
sc broker savings-plans config --isin US0378331005
# Phase 1: preview. This does not create or update a plan.
sc broker savings-plans add --isin US0378331005 --amount 100
# Phase 2: run only after a separate affirmative client confirmation.
sc broker savings-plans add --isin US0378331005 --amount 100 --confirm <CONFIRMATION_ID>
sc broker savings-plans remove --isin US0378331005
```

Price-alert updates preserve the alert ID and work for security and crypto alerts.
Updating an inactive alert reactivates it; `--price` is always required, even to
reuse the same target price. Reactivation is subject to active-alert limits.

Savings-plan additions and updates are intentionally two-step. Phase 1 returns
the full ex-ante cost disclosure calculated for `SEIX`, together with a
short-lived confirmation ID. Present every value in that disclosure to the
client, obtain an explicit affirmative response in a separate interaction,
then repeat the exact arguments with `--confirm <CONFIRMATION_ID>`.
Savings-plan confirmation is bound to the disclosed cost snapshot. Changes to
that snapshot require a new preview and confirmation, including numeric-format
changes that alter its checksum.

When `--day-of-month` is supplied without `--year-month`, the CLI selects the
earliest available execution month for that specific day. Supplying
`--year-month` remains an explicit override and must be available for the
selected day.

If phase 2 has an unknown outcome, do not retry it. Run
`sc broker savings-plans` for the same account and portfolio to inspect the
result. Start the list after the submission has ended. A successful list,
including an empty list, clears the local safety gate only if the same unresolved
submission remains unchanged and is inactive when the list starts and completes.
A list started before or during submission cannot clear its gate; run a fresh
list before creating a deliberately new preview.

## Trading

Buy and sell flows are intentionally two-step.

Run the command once to preview the order and receive a confirmation ID:

```bash
sc broker trade buy --isin US0378331005 --amount 500 --order-type market
sc broker trade buy --isin US0378331005 --shares 2 --order-type market
```

Review the preview and obtain an explicit affirmative client response in a
separate interaction. Then submit the exact same order with `--confirm` to
place it:

```bash
sc broker trade buy --isin US0378331005 --amount 500 --order-type market \
  --confirm <CONFIRMATION_ID>
sc broker trade buy --isin US0378331005 --shares 2 --order-type market \
  --confirm <CONFIRMATION_ID>
```

Use `--portfolio-id` on buy or sell to choose a supported personal portfolio for
that order without changing the saved Broker context. Repeat the same option in
the confirmation command:

```bash
sc broker trade buy --portfolio-id <PORTFOLIO_ID> --isin US0378331005 --amount 500
# After reviewing the preview and receiving separate client confirmation:
sc broker trade buy --portfolio-id <PORTFOLIO_ID> --isin US0378331005 --amount 500 \
  --confirm <CONFIRMATION_ID>
```

Confirmation must repeat the portfolio option used for the preview. To target a
different portfolio, request a new preview. Without `--portfolio-id`, the saved
context and automatic portfolio selection work as usual.

If phase 1 explicitly requires acknowledgement of an appropriateness warning for
the buy order, set `--acknowledge-appropriateness-warning` only after reviewing
the warning and confirming that you understand the risks and want to proceed.

Buy orders require exactly one sizing input: `--amount` or `--shares`.
Amount-based buys continue to calculate whole shares.

Eligible portfolios and instruments support fractional `--shares` buys and
sells on EIX. Enter a plain decimal with up to six meaningful decimal places and
a minimum quantity of **0.000001**. For example, `1.234567` remains `1.234567`
through preview, ex-ante costs, confirmation and submission. Quantities are not
rounded. Repeat the **original input** with `--confirm`.

```bash
sc broker trade buy --isin US0378331005 --shares 1.234567 --venue eix
# After reviewing the preview and separately confirming:
sc broker trade buy --isin US0378331005 --shares 1.234567 --venue eix \
  --confirm <CONFIRMATION_ID>
```

Fractional buys must meet the instrument's minimum order value (currently EUR 1).
The minimum is evaluated without rounding the quantity or value into eligibility.
No EUR 1 minimum is imposed on sells. Zero quantities and quantities exceeding
sellable holdings are rejected. The eligible EIX calculation accepts up to six
meaningful decimal places, subject to the numeric bounds below. It preserves
positive tiny order values in ex-ante cost requests. Full-position liquidation
and SELL requests with unavailable eligibility remain subject to those same
submission bounds and backend validation. The CLI never silently adjusts the quantity to liquidate a
residual. Eligibility and holdings are checked again at confirmation.

Trade numeric inputs must be positive, below `1000000000`, and contain at most
15 significant digits. Insignificant trailing zeros do not count toward precision.

| Input | Maximum fractional digits |
| --- | --- |
| BUY `--amount` | 2 |
| BUY `--shares` | 6 for eligible EIX fractional orders; otherwise 0 |
| SELL `--shares` | 6 |
| `--limit-price`, `--stop-price` | 4 |
| `--trail-amount`, `--trail-percent` | 10 |

Excess precision and values outside these bounds are rejected before preview;
prices and quantities are never silently rounded. Quotes used for trading must
also be positive, below `1000000000`, with at most ten fractional and 15 significant
digits. BUY amounts always size whole shares using the exact floor at the current
ask, including stop orders: `10.20 / 0.10` gives `102`, `30.15 / 10.05` gives `3`,
and `30.14 / 10.05` gives `2`. A calculated quantity outside the supported range
fails. A refreshed quote that changes the quantity requires a new preview.

Eligible EIX fractional orders preserve exact positive estimated notionals,
including values below `0.0001`, through cost disclosure and local value caps.
Other estimated notionals round half-even once to four decimal places before
disclosure. Derived initial trailing stops also round half-even once to four
decimal places and retain that approved stop during confirmation. Calculated
notionals and stops must be positive and below `1000000000`; a rounded initial
stop must remain below the bid. If eligibility changes an exact calculation to
a rounded one, confirmation requires a new preview. These numeric bounds do not
guarantee acceptance by the venue or replace tick-size rules.

Buy amounts below one share at the current ask price return
`order_size_below_one_share` in JSON output with exit code `10`.

To request a specific execution venue for a trade, use `--venue`. The following
names and MICs are accepted: `gettex` or `MUNC`, `xetra` or `XETR`, and `eix`
or `SEIX`. The selected execution venue is also used for the trade preview.

The same confirmation model applies to sell orders:

```bash
sc broker trade sell --isin US0378331005 --shares 1 --order-type market
sc broker trade cancel --order-id <ORDER_ID>
```

SELL quantities are compared exactly against the selected venue's sellable
holdings and preserved through the cost request, preview, confirmation and order
request. When the portfolio explicitly disables partial fractional trading, a
fractional sale below those holdings returns `trade_fractional_sell_unsupported`
with exit code `10`, before creating a preview or submitting an order.

Full-position sales and requests with enabled or unavailable fractional-trading
policy continue to backend validation. A preview does not guarantee acceptance:
holdings and policy are checked again when confirming. If you change the quantity
or venue after a rejection, request and review a new preview before confirming.

Supported order types:

- `market`
- `limit`
- `stop`
- `stop-limit` (requires both `--stop-price` and `--limit-price`)
- `trailing-stop` (sell only, with either `--trail-amount` or `--trail-percent`)

For stop-limit orders, the stop triggers activation and the limit constrains the
execution price. Execution depends on market prices and available liquidity.
Preview either side first:

```bash
sc broker trade buy --isin US0378331005 --shares 2 --order-type stop-limit \
  --stop-price 190.00 --limit-price 191.00
sc broker trade sell --isin US0378331005 --shares 1 --order-type stop-limit \
  --stop-price 170.00 --limit-price 169.00
```

After reviewing the preview and obtaining a separate affirmative client response,
repeat its exact inputs with the confirmation ID returned by that preview:

```bash
sc broker trade buy --isin US0378331005 --shares 2 --order-type stop-limit \
  --stop-price 190.00 --limit-price 191.00 --confirm <CONFIRMATION_ID>
sc broker trade sell --isin US0378331005 --shares 1 --order-type stop-limit \
  --stop-price 170.00 --limit-price 169.00 --confirm <CONFIRMATION_ID>
```

For a trailing stop loss sell on EIX or gettex, set either a distance in EUR or a
percentage distance. `--trail-percent 5` means 5%, not 0.05%. The minimum distance
is 0.5% of the bid price. The distance must produce a positive initial stop below
the bid price, so 100% is invalid. Inputs support up to 10 fractional digits.
Do not combine a trailing distance with `--stop-price` or `--limit-price`.

```bash
sc broker trade sell --isin US0378331005 --shares 1 --order-type trailing-stop \
  --trail-amount 5 --venue eix
sc broker trade sell --isin US0378331005 --shares 1 --order-type trailing-stop \
  --trail-percent 5 --venue gettex
```

The preview shows the distance, initial stop, venue and costs. Review the preview,
then repeat its inputs with `--confirm <CONFIRMATION_ID>` after a separate
confirmation. The confirmed initial stop stays fixed during submission. If it
becomes invalid, request a new preview. Once placed, the Broker moves the stop
when the price rises. The stop triggers a market sell, whose execution price may
be below the stop price.

`sc broker transaction details --transaction-id <ORDER_ID>` shows the trail and
latest available stop with its timestamp. When a refresh is unavailable, the
output retains the initial or last-known stop and identifies its source. This
value is not a guaranteed live quote. Use the existing cancellation command to
cancel a pending trailing order.

Trade cancellation is a separate single-step command for pending orders. Use
the `order_id` returned by `sc broker trade buy` or `sc broker trade sell`. It
is the same ID shown in `sc broker transactions`.

You can configure [local trade controls](configuration.md#local-trade-controls)
to restrict CLI-based trading. These do not change backend trading permissions.

### Recovering from a failed submission

`order_rejected` (exit 30) reports a confirmed rejection. After successful local
cleanup, you can request a fresh preview. A rejection of a later retry does not
resolve an earlier unknown outcome.

Other failed trade commands may still have created an order. Before retrying, check
`sc broker transactions` or your Scalable app orders for the original portfolio.
The CLI cannot verify this check for you or your automation.

- If the order exists, do not submit it again.
- If you cannot tell whether the order exists, do not retry automatically. An
  empty recent transaction list does not prove that no order was created.
- If you have confirmed that no order was created, you may repeat the exact
  command with the same `--confirm` ID before it expires (15 minutes after the
  preview), if the CLI allows the retry.

Retrying the same confirmation keeps its duplicate protection, even after a
restart. A new preview represents a separate order, even with identical details.
Duplicate protection checks only the latest order in the portfolio. If another
order was placed since the original attempt, retrying could create a duplicate.

Do not retry automatically if you cannot tell whether an order was created or
you get `trade_submission_busy` (exit 30). A busy call sends no order. Check the
result of the trade already running before trying again.

If the order was submitted but the CLI warns that it could not save the result,
keep the `order_id` and do not submit again. In JSON, the warning is
`data.result.order_submission.persistence_warning`.

<a id="resuming-after-manual-reconciliation"></a>

#### If trading stays blocked

`trade_reconciliation_required` (exit 30) means you need to check whether the
earlier order was created. New previews stay blocked even after you log out or
the confirmation expires.

Inspect the saved local record and its attempt reference:

```bash
sc broker trade reset --json
```

This command does not change the record. To discard the displayed local
confirmation and allow new previews, pass its attempt reference:

```bash
sc broker trade reset --attempt <ATTEMPT_REF> --json
```

Reset works offline, including with expired or damaged state. If the record has
changed, inspect it again. If no record exists, reset does nothing. Omit `--json`
for human output.

Reset does not place or cancel an order, or verify its outcome. Check the original
order before placing a replacement. Any new order needs a fresh preview and
separate confirmation. If another CLI trade is running, wait for its result.

## Wealth portfolios and valuation

```bash
sc wealth portfolios --json
sc wealth overview
sc wealth overview --portfolio-id <WEALTH_PORTFOLIO_ID> --json
```

These authenticated reads work in local read-only sessions. Discovery lists
accessible personal Wealth portfolios. An empty list succeeds. Overview selects
a sole portfolio automatically. With multiple portfolios, pass an ID from
`wealth portfolios`. Wealth selection is independent of saved Broker context.

Overview returns current valuation, absolute and simple/time-weighted returns,
and the original timestamp without timezone conversion. JSON financial values
are decimal strings. Rates are fractions (`"0.05"` means 5%). Monetary amounts
are in EUR, and human output renders rates as percentages.

`valuation_status` is `available` for a valid snapshot, including genuine zeros,
and `unavailable` for a null snapshot. Unavailable values and optional missing
returns stay `null`. Malformed responses fail. Holdings, history and Wealth
mutations are outside these commands.

## Retirement overview

```bash
sc retirement overview
sc retirement overview --product-id <PRODUCT_ID> --json
```

View your personal Standard or Self-Directed Retirement account without
changing your Broker context. The CLI checks available accounts on each call
and selects a sole account automatically. If several accounts are available
or your ID is no longer available, choose a `product_id` from the list and
run the command again with `--product-id`.

In JSON, check `data.status`: `select_account` returns choices in
`data.accounts`, `no_retirement_account` means no eligible account was found,
and `account_opening` shows opening status without balances.

An `overview` shows the total **including cash**, invested value, cash balance,
returns by period and payout dates. The two valuations can have different
currencies and timestamps. Cash has no separate currency or timestamp.
Self-Directed shows cash available to invest. Standard shows the saved strategy
and target equity allocation. Negative month offsets refer to dates after
payouts start. The command does not estimate payout amounts.

JSON amounts and rates are decimal strings. A time-weighted return of `"0.05"`
means 5%, while an equity allocation of `"60"` means 60%. A `null` field is
unavailable or does not apply; `"0"` is zero and `[]` is an empty list.
Check `data.unavailable_sections` for details when part of an overview fails
to load.
