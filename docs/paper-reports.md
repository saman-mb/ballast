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
