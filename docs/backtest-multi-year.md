# Multi-year out-of-sample backtest

Harness: `run_locked_walk_forward` in `engine/src/backtest.rs`.
Test: `multi_year_locked_out_of_sample_reports_trade_and_risk_kpis` and
`locked_out_of_sample_never_informs_config_selection` in
`engine/tests/backtest_tests.rs`.
Reproduce the tables with:

```
cargo test --manifest-path engine/Cargo.toml --test backtest_tests -- --nocapture multi_year_locked
```

The walk-forward test selects on train, freezes the candidate, and starts each subsequent window with fresh state. A second test mutates the locked interval and checks that it cannot affect selection. Data are synthetic. See [the Kraken study](market-study.md) for historical observations.

## Fixture provenance

`engine/tests/support/synthetic_history.rs` generates every bar from a seeded
64-bit LCG (`next = state * 6364136223846793005 + 1442695040888963407`), so the
series is identical on every machine and run. No vendor data, no network, no
clock dependency.

- 4h bars over two years, 4,380 bars per instrument starting on 1 January 2024. The last bar closes at midnight starting 31 December 2025.
- Three 30-day phases repeat: bull (+8 bps/bar drift, ~60% annualised vol),
  chop (0 drift, ~1.1% vol per bar), bear (-8 bps/bar drift, higher vol).
  Volatility is calibrated to crypto H4 bars rather than to a clean ramp, so
  most breakouts whipsaw.
- Each bar emits a tight book (10 bps spread, 25 units per side), the closed
  candle, a print at the close, and a tick one second later, so a post-only
  entry at the close can fill and a marketable exit can fill on the same bar.
- Instruments: BTC/GBP (start 42,000, seed 11), ETH/GBP (2,100, seed 23), SOL/USD (95, seed 37, converted at the 0.79 GBP/USD
  placeholder in `config/fx.example.yaml`).

## Setup and measured results

The 731-day split calendar uses 460 training days, 90 validation days and 181 held-out days from 4 July through 31 December 2025. Two trend-breakout lookback pairs compete on train. Each instrument starts with an independent £1,000. The replay uses the paper broker latency and the configured Kraken fee scenario. SOL/USD uses fixed GBP conversion. All net figures include simulated execution costs and marked inventory.

| Locked instrument | Lookbacks | Closed trips | Wins | Fees | Net P&L | Max drawdown | Net at 1.5× costs | Net at 2× costs |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| BTC/GBP | 10/30 | 9 | 5 | £36.93 | +£18.65 | 315 bps | −£2.36 | −£20.32 |
| ETH/GBP | 20/40 | 17 | 7 | £69.20 | −£21.72 | 535 bps | −£50.21 | −£75.43 |
| SOL/USD | 10/30 | 13 | 6 | £35.58 | −£6.01 | 302 bps | −£22.41 | −£33.32 |

The three independent runs had 78 fills and 39 closed round trips. Summing the unrounded net changes gives **−£9.08** over the locked window. The sensitivity runs also reapply the cost gate, so order counts change.

Exactly 25 Monday–Sunday UTC weeks had seven day-end changes for every instrument. Summing their changes gave **12 positive, 12 negative and one flat week**, with +£4.16 net and a worst week of −£29.09. Excluding partial boundary weeks changes the sign. This aggregation assumes separate funding for every instrument. It cannot establish the return of a single portfolio with shared risk and liquidity.

Repeated evaluation of this fixture is useful for regression testing. It does not validate an edge. Parameter choices made after reading these results require fresh forward evidence.
