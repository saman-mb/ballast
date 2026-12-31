# Architecture

The Rust daemon owns market state, strategy execution, the paper broker, risk checks and the SQLite ledger. The default command displays scaffold status. The `run` command uses public data and simulated fills. Live routing is disabled.

## From market data to a paper fill

1. Venue adapters normalize public frames. Transport validates book continuity and reconnects after loss. `session.rs` maintains per-symbol quotes, indicator history by interval, and gap-aware bars shared with replay. Hourly rollups need a complete run of five-minute closes. Kraken can seed history from REST. Warmup cannot submit orders.
2. Built-in strategies propose entries and manage their own exits. The engine checks signal validity, allowlist, fee-adjusted opportunity, switches, rate budgets and exposure. Only explicitly configured FX converts non-GBP quotes. The configured rates are fixed simulation inputs.
3. Each two-slot portfolio shares order budgets, gross exposure and a position limit across quotes of the same base asset. Existing positions and working bids count. Slots draw from one print allowance and book depth in deterministic slot order. Experiments receive independent copies of liquidity so they cannot affect controls.
4. The simulator models latency, queue ahead, side, available volume, venue rounding, partial fills and slippage. Bids expire after five minutes. Feed loss and strategy changes cancel entries. Inventory stays with the original strategy until flat. An engaged switch blocks entries and requests risk-reducing exits. Check `open_positions` on `/health` for residual inventory.
5. A single daemon lease protects the database. Account-scoped IDs, orders, fills, strategy state, stops, risk counters and marks are checkpointed. An accounting write failure aborts processing so recovery starts from committed state. SQLite v9 adds the [decision journal](observability-and-tax.md#decision-journal) and preserves incomplete historical rows as legacy. A diagnostic write failure suspends entries. Existing exits can proceed while the paper transaction remains intact. Recovery requires subscriptions and FX for held or working instruments.

## Controls and experiments

`strategy_a` and `strategy_b` are the operator's controls. The TUI aggregates those balances by default. The optional meta-filter runs on its own shadow pair. The agent cannot change either control or place an order. The external signal spool uses `schemas/signal.schema.json`. The internal [context classifier](context-pilot.md) has a separate, three-action contract.

An opt-in paper comparison adds regime, then news, then macro, then local model context. These experiments have separate capital and risk state. Missing inputs can leave a prior layer in effect. Model failure or expiry pauses its experiment. The daemon records the effective source for each decision. Manual reassignment pauses steering, and the operator preference survives restarts.

`weekly-report` compares matched Monday–Sunday UTC weeks after fees, simulated execution costs and recorded API costs. The report tracks each slot's participation, excludes incomplete and legacy periods from comparisons, and reports layer-to-layer differences as well as differences against controls. Combined drawdown uses synchronized day-end marks. It can miss intraday losses. Daily P&L reconciles to the change in marked equity. Fees and execution slippage already in that change are not deducted twice.

## Limits

Daemon and replay share market data, strategy, portfolio sizing and simulator code. The single-strategy replay uses event time. It cannot reproduce network latency, asynchronous model decisions or competition between accounts without recorded inputs. The [Kraken study](market-study.md) measures candle opportunities only. The [synthetic replay](backtest-multi-year.md) exercises the execution lifecycle. Neither supplies a live-performance estimate.
