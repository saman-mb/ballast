# Risk and security

The engine is the authority for limits. Prompts, signal rationale, and `suggested_notional_quote` do not set them.

## Hard-coded ceilings

`RiskLimits::scaffold_defaults` in `engine/src/risk.rs` is the hard-coded ceiling set. `config/risk.example.yaml` and `config/allowlist.example.yaml` are loaded and enforced fail-closed at startup via `load_risk_limits_yaml` and `load_allowlist_yaml` in `engine/src/config.rs`, which reject any configuration that loosens the hard-coded ceilings. `tests/check_schemas.py` checks that the example file still contains these lines, and `scaffold_risk_caps_match_the_documented_defaults` locks the constants.

| Limit | Value | Rule in `assess` |
| --- | --- | --- |
| Max position notional | £500.00, stored as 50000 pence | A larger order notional is `PositionTooLarge`. The exact cap is allowed. |
| Max gross exposure | £1000.00, stored as 100000 pence | Open exposure plus the order notional above the cap is `ExposureTooLarge`. The exact cap is allowed. Addition uses `checked_add`. |
| Daily drawdown | 200 basis points, 2% | A drawdown greater than or equal to the cap is `DailyDrawdown`. |
| Notional | Positive pence | Zero or negative notional is `NonPositiveNotional`. Negative exposure or drawdown is `InvalidSnapshot`. |

`TradingMode::scaffold_default` is paper. `enforce_scaffold_mode` returns `LiveModeDisabled` for live.

## Allowlist

`Allowlist::example_liquid_crypto` is an exact, case-sensitive set:

- BTC/USD
- ETH/USD
- BTC/GBP
- ETH/GBP
- SOL/USD

`config/allowlist.example.yaml` lists those pairs for Kraken and for Coinbase Advanced. `DOGE/USD` and `btc/usd` are rejected. Symbols with whitespace are `InvalidSymbol` before the allowlist check. Non-paper venues are `VenueNotPaper` in this scaffold, so naming Kraken on a signal does not reach an adapter.

## GBP conversion

Exposure and signal sizing are GBP-denominated. Non-GBP-quoted symbols convert through a GBP-per-quote-unit rate loaded from `config/fx.example.yaml` via `load_gbp_fx_yaml` in `engine/src/config.rs` (`GbpFxRates` in `engine/src/fx.rs`). GBP-quoted pairs, symbols missing from the map, and zero or negative configured rates all convert 1:1, never to zero. The rates are reviewed paper-phase placeholders, not market data. The daemon wires these rates into the paper broker and ledger so non-GBP fill notional and fees debit/credit GBP cash at the fill's recorded `gbp_fx_rate` (tagged `paper_fx`); GBP-quoted fills stay 1:1 and tagged `native_gbp`.

## Kill switch

- A daily drawdown at or beyond `max_daily_drawdown_bps` (200 bps = -2%) engages the daily loss halt, blocks new entries, appends an audit event, and auto-resets at the next UTC date boundary. Day P&L is measured from the day's opening equity (the mark at the UTC rollover, or the first equity mark of a fresh account), never from the original funded stake; the day's peak equity starts at that open.
- An engaged switch blocks new entries only. Risk-reducing exits (`ExitLong`, `ReduceLong`) still pass `validate_signal` routing with the paper-venue and allowlist checks intact, and the daemon force-flattens open longs (idempotently, without stacking a second exit) when the switch engages.
- Manual halts and error-streak halts persist across restarts and UTC rollovers.
- Daily profit lock supports Mode 1 (+0.75% / 75 bps day PnL) and Mode 2 (40% giveback from day peak). Kept at +0.75% / -2.0% after the multi-year out-of-sample backtest (`docs/backtest-multi-year.md`): locked out-of-sample net P&L was negative across the three instruments (BTC/GBP +£12.82, ETH/GBP -£52.37, SOL/USD -£82.52 on £1,000 starting equity), so nothing in the evidence justifies loosening either control.
- Cost gate rejects new entries unless `expected_move_bps >= 2.5 * round_trip_cost_bps`. `round_trip_cost_bps` is charged by `VenueFeeSchedule::round_trip_cost_bps` in `engine/src/paper_broker.rs` as two legs of taker fee + the venue slippage allowance + a 5 bps adverse-selection buffer per leg, so a marketable round trip is priced in, not a maker-only best case. Both the daemon (`engine/src/runtime.rs`) and the backtest harness use it.
- `expected_move_bps` comes from the signal itself: Strategy A reports the measured move of the Donchian channel it just broke (close minus channel base, in bps) and Strategy B reports the distance back to the Bollinger mid. Neither strategy submits a fixed 250 bps claim.

## Fees and fill realism

`config/fees.example.yaml` carries reviewed retail spot entry tiers: Kraken Pro starter 40 bps maker / 80 bps taker, Coinbase Advanced UK entry 25 / 50, Binance standard spot 10 / 10, and `paper` mirrors `kraken`. `tests/check_schemas.py` fails CI if a tier drifts back to a cheaper book; `fee_schedule_examples_match_published_retail_tiers` in `engine/tests/risk_v2.rs` asserts the same values.

The paper fill model (`engine/src/paper_broker.rs`) charges a resting limit fill only after the book quantity queued ahead of it at or better than its price has traded through, and then caps the fill at 50% of the remaining print. Marketable fills pay the venue slippage floor scaled by realized volatility (EWMA of print-to-print returns) and by the share of top-of-book depth consumed, capped at 5x the floor; a zero-slippage fixture stays at zero.

## Out-of-sample backtest evidence

`docs/backtest-multi-year.md` records the two-year walk-forward run over BTC/GBP, ETH/GBP, and SOL/USD on synthetic H4 history priced at the Kraken tier. Train, validation, and locked out-of-sample windows are disjoint, the locked window never informs config selection, and fees and slippage are charged on every fill. The result is a harness for judging strategy edges, not a live-performance claim: the fixture is generated, not vendor data.

## macOS Keychain

Secret values are not environment-file material. `config/.env.example` records the service name `ballast` and the account labels `kraken-trade-only` and `coinbase-advanced-trade-only`. A later engine phase will read those items with the macOS `security` tool, or an equivalent Keychain API, at the moment of use.

Rules for that later code:

- Read the secret inside the engine process only.
- Do not log it, put it in the audit database, or pass it to `agent/`.
- Do not write it to a plist `EnvironmentVariables` entry. The launchd template sets `BALLAST_MODE` to `paper` and nothing else.

## Trade-only keys

When a live phase is reviewed, the Kraken and Coinbase Advanced keys used by the engine are trade-only. Withdrawals are disabled on the key at the exchange. The `Broker` trait has `name`, `submit`, `cancel`, and `open_orders` only, so the engine has no method that could request a withdrawal even if a key were over-permissioned.

## Sub-account ring fence

Live trading, once it exists, uses a dedicated sub-account whose funding cap is at or below the £1000 gross exposure ceiling. The main account is not the trading account. The scaffold refuses live mode in code, so this ring fence is a precondition for the tiny-cap phase rather than a switch that can be flipped here.

## Live credential boundary and preflight gate

`engine/src/live.rs` implements the boundary that the Kraken and Coinbase Advanced live adapters plug into. Live order routing stays disabled: `enforce_scaffold_mode(TradingMode::Live)` still returns `ConfigError::LiveModeDisabled`, paper remains the default, and `KillSwitch::engaged_by_default` remains the process start state.

Credential loading:

- Credentials are read inside the engine process only, at the moment of use, from environment variables (`BALLAST_KRAKEN_API_KEY` / `BALLAST_KRAKEN_API_SECRET` or `BALLAST_COINBASE_API_KEY` / `BALLAST_COINBASE_API_SECRET`) or the OS keychain. macOS uses the `security` CLI under service `ballast` (`BALLAST_KEYCHAIN_SERVICE`) with account labels `kraken-trade-only` and `coinbase-advanced-trade-only`; each label maps to `<label>-key` and `<label>-secret`. Linux uses `secret-tool`; an unavailable secret service fails closed. `config/.env.example` stays labels only.
- A missing, empty, or unreadable secret refuses live startup. Secrets are `SecretString` values with redacted `Debug` and no `Display` or serde implementation; errors carry only venue, field, and a closed error kind, never values or raw keychain output.
- Credentials are never logged, written to SQLite or audit events, passed to `agent/`, or read from a config file, a plist `EnvironmentVariables` entry, git, or a fixture. `ops/launchd/dev.ballast.engine.plist` and `ops/systemd/ballast-engine.service` stay paper and secret-free.

Startup preflight (`ballast-engine preflight`, and `run --live`):

- Explicit `--live` is required; without it `LiveModeDisabled` stands.
- A recorded Phase 1 soak pass (#22) is required at `config/soak-review.yaml`; `config/soak-review.example.yaml` is a non-passing template. A missing, unreadable, invalid, pending, or failing review refuses live mode. A recorded pass alone does not enable live trading.
- Venue credentials must load non-empty, and the key scope must be queryable and trade-only. Withdrawal or transfer scope fails preflight; an unqueryable scope fails closed until the venue adapter provides the probe (the engine default `UnqueryableScopeProbe` fails closed).
- The kill switch must be engaged at process start; a persisted non-engaged switch fails preflight. `--live` and preflight never clear the switch, and guarded live `submit` stays refused until an audited `clear --reason` with a non-empty trimmed reason.
- `Broker` still exposes only `name`, `submit`, `cancel`, and `open_orders`; no withdraw, transfer, or key-export method.
- The Kraken live execution adapter (`engine/src/live/kraken.rs`) plugs into this boundary but is not selected by the paper runtime. It requires a passing preflight authorization, starts engaged, signs private REST with HMAC-SHA512, keeps keys, signatures, and WebSocket tokens out of logs, SQLite, and audit events, and reconciles open orders and balances against the ledger fail-closed.
- The Coinbase Advanced live execution adapter (`engine/src/live/coinbase.rs`) plugs into this boundary but is not selected by the paper runtime. It requires a passing preflight authorization, starts engaged, mints a fresh short-lived ES256 ECDSA P-256 JWT for each REST call and private user WebSocket connection from the trade-only `coinbase-advanced-trade-only` key, keeps keys, JWTs, and signatures out of logs, SQLite, and audit events, cancels all open orders on kill-switch engage, and reconciles open orders and balances against the ledger fail-closed.


## Micro-capital canary and paper-vs-live drift monitor

`RiskLimits::canary_defaults` in `engine/src/risk.rs` is the micro-capital canary profile: max position notional £50.00 (5000 pence), max gross exposure £100.00 (10000 pence), and daily drawdown 100 bps (1%). Every ceiling is strictly tighter than `RiskLimits::scaffold_defaults`; paper mode keeps the scaffold defaults, and only the canary authorization path may reference the canary profile. `config/canary.example.yaml` carries the same reviewed values and is loaded fail-closed by `load_canary_config_yaml` in `engine/src/config.rs`; any looser or unknown value is refused.

The paper-vs-live drift monitor (`engine/src/drift.rs`) pairs fills for the same signal/order from the paper simulator and the live venue. It computes adverse price/slippage divergence in bps, fee divergence in bps, and latency divergence in ms as decimal text (no binary floats). Reviewed thresholds in `config/canary.example.yaml` are not part of `RiskLimits`: price divergence 15 bps, fee divergence 5 bps, latency divergence 500 ms, a sustained window of 3 consecutive breaching paired fills, and 5 clean paired fills required before a canary go decision. A value exactly at a threshold breaches. Each paired fill is persisted to the SQLite `drift_samples` table (schema v7, decimal text columns). On a sustained breach the monitor engages the kill switch with a `KillSwitch` audit event in the `kill_switch_events` table (actor `drift_monitor`). Missing, malformed, mismatched-asset, or unreadable input fails closed before any write.

The micro-capital canary go/no-go gate (`engine/src/canary.rs`, `ballast-engine canary-check --live`) requires the #29 live preflight pass (explicit `--live`, recorded #22 soak pass, fail-closed credentials, trade-only key scope, kill switch engaged at process start) plus a recorded clean drift summary at or above the minimum pair count. A go decision authorizes only `RiskLimits::canary_defaults`; the audited kill-switch clear path (`ballast-engine clear --reason`) remains mandatory, and `enforce_scaffold_mode(TradingMode::Live)` still returns `ConfigError::LiveModeDisabled`, so live routing stays refused end-to-end in this build. See `docs/live-canary-runbook.md` for the operator checklist.
