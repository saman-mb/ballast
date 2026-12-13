# Phase 1 Go / No-Go Review Template

> **Important:** Passing these gates **does not** enable `TradingMode::Live`, **does not** add live keys, and **does not** weaken `enforce_scaffold_mode`.

## Run Metadata
- **Primary Venue:** Kraken (14–30d) | **Smoke Venues:** Coinbase Advanced (72h), Binance (72h, USDT data/paper only)
- **Profit-Lock Mode Tested:** `[ ] Mode 1 (+0.75% stop)` | `[ ] Mode 2 (40% peak giveback)`
- **Strategy A Account (£1,000):** `net_pnl=___` | `green_active_pct=___`
- **Strategy B Account (£1,000, unvalidated hypothesis — confirm or kill):** `net_pnl=___` | `green_active_pct=___`

## Phase 1 Gates (from Daily Consistency Report)
| Gate | Threshold | Observed | Pass? |
| --- | --- | --- | --- |
| Net PnL (after fees & slippage) | `> £0.00` | | |
| Green active days | `>= 55%` | | |
| Non-red days (green + flat) | `>= 80%` | | |
| Worst day | `>= -2.0%` | | |
| Profit factor | `>= 1.3` | | |
| Fee drag (% of gross edge) | `<= 35%` | | |
| Uptime | `>= 99%` | | |
| Panics | `0` | | |

## Day Breakdown & Controls
- **Green / Red / Flat days:** `___ / ___ / ___`
- **Halt events / Profit-lock events / Stale-feed minutes / Cost-gate rejections:** `___ / ___ / ___ / ___`
- **Decision:** `[ ] GO (proceed to Phase 2 review)` | `[ ] NO-GO`
