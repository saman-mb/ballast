# Multi-year out-of-sample backtest

Harness: `run_locked_walk_forward` in `engine/src/backtest.rs`.
Test: `multi_year_locked_out_of_sample_reports_trade_and_risk_kpis` and
`locked_out_of_sample_never_informs_config_selection` in
`engine/tests/backtest_tests.rs`.
Reproduce the tables with:

```
cargo test --manifest-path engine/Cargo.toml --test backtest_tests -- --nocapture multi_year_locked
```

## What it proves and what it does not

It proves the harness separates in-sample from out-of-sample work: candidates
are scored on `train` only, the frozen config is replayed on fresh
strategies/brokers over `validation` and `locked_out_of_sample`, the locked
slice never changes the selected config (asserted by tampering with it), and
every metric is net of venue fees and fill-model slippage.

It does **not** claim a tradable edge. No real historical market data is
checked into this repository, so the price series is generated (see
"Fixture provenance"). The numbers below show what the strategies do on a
realistic-volatility regime cycle at a retail fee tier, not what they did in
2023-2024.

## Fixture provenance

`engine/tests/support/synthetic_history.rs` generates every bar from a seeded
64-bit LCG (`next = state * 6364136223846793005 + 1442695040888963407`), so the
series is identical on every machine and run. No vendor data, no network, no
clock dependency.

- 4h bars over two years, 2024-01-01 to 2026-01-01 (4,380 bars per instrument).
- Three 30-day phases repeat: bull (+8 bps/bar drift, ~60% annualised vol),
  chop (0 drift, ~1.1% vol per bar), bear (-8 bps/bar drift, higher vol).
  Volatility is calibrated to crypto H4 bars rather than to a clean ramp, so
  most breakouts whipsaw.
- Each bar emits a tight book (10 bps spread, 25 units per side), the closed
  candle, a print at the close, and a tick one second later, so a post-only
  entry at the close can fill and a marketable exit can fill on the same bar.
- Instruments: BTC/GBP (start 42,000, seed `0xBA11A57`), ETH/GBP (2,100, seed
  `0xE7A701`), SOL/USD (95, seed `0x501001`; converted at the 0.79 GBP/USD
  placeholder in `config/fx.example.yaml`).

## Setup

- Strategy: `TrendBreakoutStrategy`, default risk/sizing configuration.
- Candidates scored on train: `fast=20 slow=40` and `fast=10 slow=30`.
- Windows: train 15 months (2024-01-01 .. 2025-03-07), validation 3 months,
  locked out-of-sample ~9 months ending 2026-01-01.
- Fees: `config/fees.example.yaml` `kraken` tier (40 bps maker / 80 bps taker,
  5 bps slippage floor). `VenueFeeSchedule::round_trip_cost_bps` is 2 x (80
  taker + 5 slippage + 5 adverse selection) = 180 bps, so the 2.5x cost gate
  admits an entry only when the broken channel's measured move is at least
  450 bps.
- Starting equity £1,000 per instrument, paper broker latency 0.

## Locked out-of-sample results

~9 months, frozen config, one pass.

| Instrument | Selected | Trades (W/L) | PF | Expectancy | Fees | Net P&L | Max DD | Sharpe | Sortino | Green/Red/Flat days |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| BTC/GBP | fast 10 / slow 30 | 14 (7/7) | 1.17 | +£0.92 | £84.77 | +£12.82 | 650 bps | 0.35 | 0.49 | 30 / 23 / 128 |
| ETH/GBP | fast 20 / slow 40 | 11 (4/7) | 0.39 | -£4.77 | £68.11 | -£52.37 | 600 bps | -1.42 | -1.81 | 19 / 25 / 137 |
| SOL/USD | fast 20 / slow 40 | 15 (4/11) | 0.33 | -£5.50 | £95.02 | -£82.52 | 993 bps | -2.27 | -2.83 | 21 / 35 / 125 |

Locked OOS aggregate: 94 fills, 40 round trips, -£122.06 net, £247.90 fees.
38 of the 40 round trips are attributed to `Regime::Trend`; the other 2 had no
recorded entry regime. None entered in Range or Chaos.
Profit factor is gross profit / gross loss. Variance is 0 where no round trip
lost money. Sharpe and Sortino annualise daily returns from UTC day-end equity
marks with a 365-day scale; all days (including flat ones) enter the mean and
the downside deviation.

## Train and validation (for reference)

| Window | Instrument | Trades (W/L) | PF | Net P&L | Fees | Max DD | Sharpe | Sortino |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| Train (15m) | BTC/GBP | 33 (9/24) | 0.31 | -£189.43 | £198.06 | 2075 bps | -2.13 | -2.61 |
| Train (15m) | ETH/GBP | 27 (7/20) | 0.19 | -£192.87 | £161.75 | 1931 bps | -2.16 | -2.60 |
| Train (15m) | SOL/USD | 30 (14/16) | 0.84 | -£31.04 | £191.09 | 1210 bps | -0.34 | -0.46 |
| Validation (3m) | BTC/GBP | 10 (4/6) | 0.81 | -£13.28 | £60.37 | 470 bps | -0.50 | -0.66 |
| Validation (3m) | ETH/GBP | 2 (0/2) | 0.00 | -£14.36 | £11.98 | 231 bps | -1.58 | -1.75 |
| Validation (3m) | SOL/USD | 11 (5/6) | 0.92 | -£3.34 | £53.56 | 267 bps | -0.19 | -0.25 |

The train window selected `fast=10/slow=30` for BTC/GBP and `fast=20/slow=40`
for ETH/GBP and SOL/USD on train net P&L.

## Fee/slippage sensitivity (locked OOS)

Fees, slippage, and adverse-selection allowances are re-priced together on the
frozen config over the same locked window.

| Instrument | Tier | Trades | Net P&L | Fees |
| --- | --- | --- | --- | --- |
| BTC/GBP | 1.0x | 14 | +£12.82 | £84.77 |
| BTC/GBP | 1.5x | 10 | -£33.87 | £90.67 |
| BTC/GBP | 2.0x | 4 | +£10.33 | £48.94 |
| ETH/GBP | 1.0x | 11 | -£52.37 | £68.11 |
| ETH/GBP | 1.5x | 9 | -£86.78 | £80.93 |
| ETH/GBP | 2.0x | 2 | -£12.82 | £24.18 |
| SOL/USD | 1.0x | 15 | -£82.52 | £95.02 |
| SOL/USD | 1.5x | 11 | -£73.68 | £108.65 |
| SOL/USD | 2.0x | 9 | -£124.58 | £125.90 |

Net P&L is not monotone in the fee tier because higher costs also change which
entries clear the 2.5x cost gate and where exits print; the active tier path is
re-simulated. Fee totals rise with the tier whenever the trade count holds.

## Keep-or-change decisions

- **Profit lock +0.75% (75 bps)** and **daily loss halt -2.0% (200 bps)**:
  KEEP. Locked OOS is net negative on two of three instruments and aggregate
  net is -£122.06; a third of days are flat or small. Loosening the loss halt
  or raising the profit lock is not supported by this evidence.
- **Cost gate 2.5x round trip**: KEEP. At the realistic 180 bps round trip the
  gate admits only wide measured-move breakouts, and those still lose net of
  fees (fees are £247.90 against -£122.06 net). Lowering the multiplier would
  only admit weaker breakouts.
- No risk ceiling, allowlist entry, or kill-switch default was loosened by
  this change.

## Bounded indicator history

`indicators::MAX_INDICATOR_BARS` (128) caps the bar/close history held by the
regime router, both strategies, and the backtest harness. Wilder ATR/ADX seeded
128 bars back is indistinguishable from a full-history seed at the 5-40 bar
periods used here, and it keeps a 24/7 daemon and a multi-year backtest
bounded instead of quadratic in bars seen.
