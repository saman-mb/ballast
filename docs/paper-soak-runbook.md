# 24/7 Paper Soak Runbook

## Scope
- **Primary soak:** 14 to 30 days unattended on **Kraken** public market data (`PaperFillBroker` + SQLite `PaperLedger`).
- **Smoke runs:** 72-hour **Coinbase Advanced** public-data smoke and 72-hour **Binance** public-data smoke (USDT capability flag, UK data & paper venue only).
- **Accounts:** Independent £1,000 paper starting equity for **Strategy A** (`strategy_a_trend_breakout`) and **Strategy B** (`strategy_b_range_mean_reversion`, unvalidated hypothesis).
- **Profit-Lock A/B:** Compare Mode 1 (`+0.75%` / `+75 bps` day PnL stop) vs Mode 2 (`40%` giveback from day peak).
- **Phase 2 Agent Track (optional, `mode: off` during baseline):** Deterministic control vs `meta_filter` (net of API cost) using `feature_schema_version: 1` and `ballast-engine check-agent`.

## Pre-Flight
1. Verify `BALLAST_MODE=paper` and zero live keys in environment or plist/systemd unit.
2. Start `ballast-engine run --db data/ballast.sqlite`.
3. Clear the engaged kill switch explicitly: `ballast-engine clear --db data/ballast.sqlite --reason "phase 1 kraken paper soak"`.
