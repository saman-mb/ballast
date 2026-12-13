# Phase 1 Charter

## Vision & North Star
Ballast Phase 1 is a standalone, 24/7 spot, long-only paper trading engine using **public market data only**.

- **North star:** Maximize the share of net-positive days after retail fees and slippage, treating flat days as acceptable and hard-capping downside (default `-2%` daily loss halt).
- **Non-goals:** No live trading keys, no private exchange order endpoints, no leverage/margin/shorting, no LLM in the execution loop (`agent/` stays reserved/off by default).

## Definition of Done & Soak Gates
Phase 1 concludes with a 14–30 day unattended Kraken public-data paper soak (plus 72-hour Coinbase Advanced and Binance public-data smoke runs) evaluated against eight quantitative gates:

1. **Net PnL > 0** (after retail fees and slippage)
2. **Green active days ≥ 55%**
3. **Non-red days ≥ 80%** (green + flat days)
4. **Worst day ≥ -2.0%**
5. **Profit factor ≥ 1.3**
6. **Fee drag ≤ 35%** of gross edge
7. **Uptime ≥ 99%**
8. **Zero panics**

**Passing these gates does not enable live trading.** `TradingMode::Live` remains refused by `enforce_scaffold_mode` until a separate, reviewed live-phase change.

## Toolchain & Dependency Policy
- **Rust MSRV:** `1.85.0` (pinned in `rust-toolchain.toml`, `engine/Cargo.toml`, `.github/workflows/ci.yml`, and `README.md`).
- **Allowlisted Phase 1 Crates:** `tokio`, `tokio-tungstenite`, `futures-util`, `reqwest` (rustls), `rust_decimal` (fixed-point math, no `f32`/`f64` in domain), `serde`, `serde_json`, `serde_yaml`, `rusqlite` (bundled), `chrono`, `chrono-tz`, `tracing`, `tracing-subscriber`, `crc32fast`, `uuid`, `clap`, plus `proptest` and `tempfile` for tests.
- **Supply Chain:** Enforced in CI via `cargo-deny` (`engine/deny.toml`) and `gitleaks`.
