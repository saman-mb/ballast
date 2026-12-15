# Phase 1 Trading Strategies

## Strategy A — Trend Breakout Ensemble (1h / 4h)
- **Regime:** `Trend` only.
- **Signals:** Multi-lookback Donchian breakout (20 & 40 bars) with ADX filter.
- **Execution:** Maker-biased limit entry (taker fallback only when the cost gate passes under taker fees + slippage), ATR volatility-targeted sizing capped by `RiskLimits` (£500 position / £1,000 gross).
- **Exits:** Trailing ATR stop, hard stop, and time stop.

## Strategy B — Range Mean Reversion (5m / 15m, Long-Only)
- **Status:** **Unvalidated hypothesis** pending the 14–30 day paper soak (confirm or kill).
- **Regime:** `Range` only.
- **Signals:** `(close <= lower_bollinger(20, 2) || z_score < -2) && rsi(14) < 30`.
- **Execution:** Maker limit entry **only** (zero taker fallback), gated by `expected_move_bps >= 2.5 * round_trip_cost_bps`.
- **Exits:** Mean reversion (mid band or `z_score >= 0`), time stop, and hard stop.

## Signal economics and expected move

Both strategies feed `expected_move_bps` into the engine's cost gate
(`expected_move_bps >= 2.5 * round_trip_cost_bps`), so the value has to be the
signal's own expectancy, not a constant that clears the gate by construction.

- Strategy A (trend breakout) reports the measured move of the Donchian
  channel it just broke: `(close - channel_lower) / channel_lower` in bps,
  taking the wider of the fast and slow channels when both broke.
- Strategy B (range mean reversion) reports the distance back to the
  Bollinger band mid: `(mid - close) / close` in bps.

`round_trip_cost_bps` is two legs of taker fee plus the venue slippage
allowance plus an adverse-selection buffer (`VenueFeeSchedule::round_trip_cost_bps`).
The multi-year run in `docs/backtest-multi-year.md` shows what this gate
admits at the reviewed retail fee tier.
