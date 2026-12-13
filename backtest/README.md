# Paper replay harness

This directory holds the deterministic replay and walk-forward backtest harness.
The harness drives the real engine pipeline (`CandleAggregator` -> `RegimeRouter` -> `Strategy` -> `validate_signal` -> `RiskManager` -> `PaperFillBroker`) using public market data only.

**Important:** Backtest outputs are indicative only, use the paper fill model, and are not a live-trading result.
