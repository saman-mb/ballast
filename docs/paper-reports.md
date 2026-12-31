# Reading paper results

Run these commands from the repository root against a paper ledger.

```sh
cargo run --manifest-path engine/Cargo.toml -- report --db data/ballast.sqlite --account strategy_a
cargo run --manifest-path engine/Cargo.toml -- rollup --db data/ballast.sqlite --account strategy_a --days 30
cargo run --manifest-path engine/Cargo.toml -- weekly-report --db data/ballast.sqlite
cargo run --manifest-path engine/Cargo.toml -- weekly-report --db data/ballast.sqlite --account strategy_a
```

These commands open the ledger read-only. The daily Markdown report and JSON rollup show the most recent recorded day and use the latest requested rows in chronological order. A missing file or unreadable row raises an error. The daemon upgrades v7 ledgers on writable open. Historical rows retain their original data and carry a legacy flag when read by these reports. Only trustworthy full days count toward historical percentages and streaks.

## Daily accounting

The starting and ending equity marks determine net paper PnL. Executed prices incorporate simulated market slippage and cash already includes trading fees. Gross edge adds those costs back for attribution. Estimated API spend is subtracted once for the after-cost result and leaves paper cash unchanged. Amounts are decimal strings in GBP.

Committed fills supply quantities, execution prices, maker status, simulated slippage and fill-time FX. Each sale realizes proceeds less exit fees and the proportional cost of the position including entry fees. The daily unrealized component is the change in the open position's value relative to its basis. Together those two components reconcile to the change in equity, including for an overnight holding. An active day contains at least one fill. A completed trade requires a return to zero quantity. Profit factor compares gains with absolute losses on completed trades and is unavailable until a loss is recorded. Its win or loss includes every partial execution in that round trip. The attribution tables group fills and closed results by symbol, entry strategy and entry regime. Missing entry metadata appears as `unknown`.

The daily report separates missing historical attribution from a partial day. Older rows can still show the change in equity, but their fee breakdown and trade counts may be incomplete. The latest day remains visible while it is in progress. Seven-day totals cover the last seven UTC dates. Missing dates break streaks.

## Weekly interpretation

Each JSON summary lists UTC weeks from Monday through Sunday. A complete week needs seven closed dates with full recorded uptime and continuous closing and opening marks. Missing, partial, legacy and discontinuous dates are identified. A week with any such gap has a null outcome. Its observed totals remain visible and are excluded from the summary. Green, flat and red use the sign of net PnL after estimated API spend. An active week contains at least one fill. A null percentage means no weeks qualified for its denominator. The current streak ends at the latest completed week. A gap between completed weeks breaks the streak.

Each account's drawdown uses daily peaks and after-cost closes together with the recorded intraday drawdown. This is an estimate from persisted marks. Combined cohorts use synchronized daily opening and closing marks because their members' intraday peaks can happen at different times. Their uptime and stale seconds are summed account-seconds.

Without an account filter the report pairs slots A and B for the control, regime, news, macro, local model and shadow cohorts whenever both slots have records. Each comparison uses only complete weeks shared by the candidate and its control. The matched Monday dates make the comparison window explicit. A zero matched count means there is no comparison evidence.

## Scheduled weekly score

Use `weekly-score` for a preselected calendar. The example covers four full weeks. Set both dates to the intended observation period before reviewing results. This read-only command leaves `weekly-report` and the frozen paper review unchanged.

```sh
cargo run --manifest-path engine/Cargo.toml -- weekly-score --db data/ballast.sqlite \
  --start 2025-01-06 --end-exclusive 2025-02-03
```

The default portfolio sums the equity of `strategy_a` and `strategy_b` before calculating a return. Shadows and other comparison accounts contribute no capital. Add `--account strategy_a` to inspect a single account in isolation.

**Read coverage first.** Both dates refer to 00:00 UTC. The start is inclusive and the end is exclusive. Weeks begin on Monday. Every scheduled full week stays in the denominator, including absent weeks at either end.

| Week status | Interpretation |
| --- | --- |
| `complete` | All seven closed dates passed the daily accounting checks. The sign of the unrounded net GBP determines the outcome. A week without fills can be flat or change value with carried holdings. |
| `missing` | One or more dates lack a record for at least one selected account. Observed amounts use only dates shared by all selected accounts. |
| `invalid` | Records exist but a check failed. Inspect the flagged dates for open days, stale feeds, legacy attribution, partial uptime or model coverage, inconsistent marks, invalid costs, nonpositive opening capital or a balance jump. |
| `partial` | The selected dates clip a calendar week. Covered days at either edge count toward full-window wealth. These weeks have no weekly outcome. |

Compare `observed_days` with `expected_days`. Each account's opening equity must match its previous close when available, including Mondays. The only field read outside the selected dates is the immediately preceding close for that opening check. An unexplained change in either account invalidates that week even when the other account offsets it. The score also checks that the daily peak covers both marks. Even one recorded stale second excludes a full week. For `local_model_a` and `local_model_b`, missing or insufficient model observations flag the date in `partial_days`. Provisional `observed_*` values remain visible where measurable. A null return means the accounting data cannot support that ratio.

**Read the results.** Returns and drawdowns are decimal fractions. A value of `-0.04` means a 4% loss. The score deducts estimated API costs once and carries them into subsequent opening wealth. Trading costs already affect equity. A gap or invalid cost breaks the series on that date. A balance jump starts a new series at the changed opening. All valid spending since the break carries into Monday, even when the preceding week is incomplete. Any failed date makes `window` null. Otherwise it includes the full linked return and peak-to-trough drawdown across Mondays, using the opening mark and daily closes. A decline from £100 to £95 on Sunday and £90 on Monday gives a 10% drawdown. Intraday lows can be deeper.

- `known_positive_scheduled_pct` is the percentage of all scheduled full weeks with a measured positive result. Read it alongside the missing and invalid counts. Unknown weeks have no sign.
- Downside RMS is the square root of the mean squared loss across **all complete weeks**. Positive and flat weeks contribute zero loss. The worst 5% mean uses the lowest twentieth of complete returns, rounding the number of weeks up.
- Four-week returns use four consecutive complete weeks. A gap breaks both the comparison and any nonpositive run. Undefined ratios are null.

**Which seconds count?** The public paper daemon measures time before applying each new quote. A gap longer than the engine’s feed freshness window contributes no uptime, even when the gap crosses midnight. A shorter pause still counts. At midnight the daemon apportions observed time and stale tails between the two UTC days. It records whole seconds of uptime and rounds any stale fraction up, capped at that uptime. An old ledger may credit a long suspension or discard a stale fraction. Running this command does not repair historical coverage.

**Valuing carried positions.** At UTC midnight the paper daemon checks the valuation price of every held symbol against the engine's feed freshness window. A fresh book alone cannot refresh a price from a tick, trade or closed candle. A missing, nonpositive, future or expired mark flags the closing date and the next opening date in `invalid_mark_days`. A later trade cannot repair the opening. Cash-only accounts need no price. These checks leave equity, quote-staleness counters and trading decisions unchanged.

On a same-day restart, an older checkpoint without opening evidence cannot establish the opening mark from present cash. The new daemon marks that opening invalid. Unmodified earlier rows without this evidence appear in `unchecked_mark_days` and retain their previous eligibility. A complete week with unchecked dates gives no assurance about valuation freshness on those dates. The boundary checks do not establish intraday price coverage or a realizable exit price.

**Evidence limits.** The score describes recorded daily accounting. Full uptime counters alone cannot establish continuous observation, decision readiness, time exposed, complete API usage or fresh executable marks. Daily rows lack the historical bid depth and remaining exit costs needed to price an immediate liquidation. Execution coverage stays unverified and the liquidation return stays null. These figures cannot establish profitability or authorize trading.
