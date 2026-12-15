# 24/7 Paper Soak Runbook

## Scope
- **Primary soak:** 14 to 30 days unattended on **Kraken** public market data (`PaperFillBroker` + SQLite `PaperLedger`).
- **Smoke runs:** 72-hour **Coinbase Advanced** public-data smoke and 72-hour **Binance** public-data smoke (USDT capability flag, UK data & paper venue only).
- **Accounts:** Independent £1,000 paper starting equity for **Strategy A** (`strategy_a_trend_breakout`) and **Strategy B** (`strategy_b_range_mean_reversion`, unvalidated hypothesis).
- **Profit-Lock A/B:** Compare Mode 1 (`+0.75%` / `+75 bps` day PnL stop) vs Mode 2 (`40%` giveback from day peak).
- **Phase 2 Agent Track (optional, `mode: off` during baseline):** Deterministic control vs `meta_filter` (net of API cost) using `feature_schema_version: 1` and `ballast-engine check-agent`.

## Pre-Flight
1. Verify `BALLAST_MODE=paper` and zero live keys in environment or plist/systemd unit.
2. Ensure the ledger directory exists (`mkdir -p data`).
3. Clear the engaged kill switch **before** starting the daemon (the daemon holds an exclusive `LedgerLease` while running, so `clear` must run while stopped):
   `ballast-engine clear --db data/ballast.sqlite --reason "phase 1 kraken paper soak"`
4. Start the daemon:
   `ballast-engine run --db data/ballast.sqlite --venue kraken --symbols BTC/GBP`
5. Live `halt` (`ballast-engine halt --db data/ballast.sqlite --reason "..."` or `ballast-tui`) takes effect on the running daemon within 1 second. To resume after a manual or error-streak halt, stop the daemon, run `ballast-engine clear --db data/ballast.sqlite --reason "..."`, and restart (note: daily-loss halts and profit locks reset automatically at UTC midnight rollover).

## Mac mini Unattended 24/7 Notes
- Disable system sleep (`sudo pmset -a sleep 0 disablesleep 1` or System Settings → Energy) so the WebSocket loop and health endpoint are not suspended.
- If using `ops/launchd/dev.ballast.engine.plist`, copy it outside the repo, replace the `__BALLAST_*__` placeholders, and set `RunAtLoad` to `true` only on your local installed copy (`KeepAlive` remains `true`, `BALLAST_MODE=paper`, no secrets).
