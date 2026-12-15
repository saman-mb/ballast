# Live Canary Runbook (Micro-Capital)

> **Important:** Live routing is still disabled in this build. `enforce_scaffold_mode(TradingMode::Live)` returns `ConfigError::LiveModeDisabled`, `--live` and preflight never clear the kill switch, and `ballast-engine run --live` refuses before starting the daemon. Nothing in this runbook enables live orders.

## Scope

This runbook covers the micro-capital canary and the paper-vs-live drift monitor. It applies only after the #22 paper soak review is recorded as a pass, the #29 live credential boundary and startup preflight are in place, and a separately reviewed change enables live routing. Paper remains the default.

## Exchange and key hygiene

- **Kraken:** trade-only API key with withdrawals disabled at the exchange, restricted by an IP allowlist to the engine host's egress address. Keychain service `ballast`, account `kraken-trade-only` (`kraken-trade-only-key`, `kraken-trade-only-secret`).
- **Coinbase Advanced:** trade-only API key with withdrawals disabled at the exchange, restricted by an IP allowlist to the engine host's egress address. Keychain service `ballast`, account `coinbase-advanced-trade-only` (`coinbase-advanced-trade-only-key`, `coinbase-advanced-trade-only-secret`).
- **Binance:** market data and paper only. Binance is not a live venue for this engine.
- Never commit keys, `.env` files, plists, systemd units, logs, or SQLite databases. Do not store secrets in `config/`, audit events, logs, or the `agent/` process. Use a ring-fenced sub-account funded at or below the reviewed gross exposure ceiling.

## Drift monitor and reporting

- Every live fill is paired with the paper simulator fill for the same signal and order, then recorded by `DriftMonitor` in `engine/src/drift.rs`. Deltas are stored as decimal text in `drift_samples`: adverse price/slippage divergence in bps, fee divergence in bps, and latency divergence in ms.
- **Note on current build:** `DriftMonitor` daemon wiring is deferred to the separately reviewed live-routing PR (`runtime.rs` currently runs paper-only). Because `canary-check` requires at least 5 recorded clean paired fills in `drift_samples` before returning `GO`, the live-routing PR must also define how those initial 5 bootstrap pairs are recorded.
- Reviewed thresholds from `config/canary.example.yaml`: price divergence 15 bps, fee divergence 5 bps, latency divergence 500 ms. A value at or above a threshold breaches. Three consecutive breaching pairs trip the monitor: it engages the kill switch and writes a `kill_switch_events` audit row with actor `drift_monitor`. Live adapters engaged by that switch cancel all open orders (`engage_kill_switch` / cancel-all) and refuse new submits.
- Observe the UTC-daily drift summary with `ballast-engine drift --db data/ballast.sqlite --venue kraken --date YYYY-MM-DD` (omit `--date` for all recorded samples). The command exits non-zero when any recorded sample breached.
- The monitor's persistence and CLI are read-only observations against the ledger; the CLI never creates a ledger or prints secret values.

## Go-live checklist (after a separate reviewed live-routing change)

- [ ] #22: recorded paper soak pass in `config/soak-review.yaml` (all eight gates true).
- [ ] #29 preflight passes: `ballast-engine preflight --live --venue <kraken|coinbase_advanced> --soak-review config/soak-review.yaml --db data/ballast.sqlite` (explicit `--live`, credentials loaded, trade-only scope, kill switch engaged at process start).
- [ ] Drift monitor has at least 5 recorded clean paired fills for the venue and no recorded breach: `ballast-engine drift` reports `breach_count: 0`.
- [ ] Canary go/no-go decision is GO: `ballast-engine canary-check --live --venue <kraken|coinbase_advanced> --soak-review config/soak-review.yaml --canary-config config/canary.example.yaml --db data/ballast.sqlite`.
- [ ] Canary profile active: only `RiskLimits::canary_defaults` applies (max position £50.00 / 5000 pence, max gross £100.00 / 10000 pence, daily drawdown 100 bps). A looser config is refused.
- [ ] Kill switch is cleared only through the audited operator path with a non-empty trimmed reason: `ballast-engine clear --db data/ballast.sqlite --reason "<reason>"` (the audited `clear --reason` path). Engaged switches refuse every canary submit.
- [ ] Confirm that in the current build `canary-check` still reports `live_routing=disabled` and `run --live` refuses.

## Response to a drift trip or alarm

1. The kill switch engages automatically on sustained drift and the audit row records the reason.
2. Confirm the switch state with `ballast-engine status --db data/ballast.sqlite`; confirm cancel-all completed on the venue adapter.
3. Inspect the UTC-day samples with `ballast-engine drift --db data/ballast.sqlite --venue <venue> --date YYYY-MM-DD`.
4. Do not clear the switch until the divergence cause is understood and reviewed. Any manual halt uses `ballast-engine halt --db data/ballast.sqlite --reason "<reason>"`.
