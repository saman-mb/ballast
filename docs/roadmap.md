# Roadmap

Each phase ends with the engine still refusing to do the next phase's job. Live trading is last, and it stays behind a reviewed change to `enforce_scaffold_mode`.

## 1. Scaffold

This tree. Rust stubs compile under `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, and `cargo test --all-targets`. JSON Schemas parse and the examples validate. gitleaks runs from the open-source CLI. The binary prints paper mode, an engaged kill switch, and `submission_implemented=false`, then exits.

## 2. Phase 1: Paper deterministic engine & soak

- Load `config/risk.example.yaml`, `config/allowlist.example.yaml`, and `config/fees.example.yaml`, and fail closed if they do not match the reviewed ceilings.
- Append signals, rejections, orders, fills, and kill-switch events to the SQLite ledger (`db/schema.sql`).
- Implement `PaperBroker` as a local fill simulator using public market-data HTTP/WebSocket feeds only. No private order endpoints.
- When `assess` returns `DailyDrawdown`, engage the kill switch and write the audit event.
- Run as a supervised 24/7 paper-only daemon for the 14–30 day Kraken soak.
- Keep live mode disabled (`enforce_scaffold_mode` returns `ConfigError::LiveModeDisabled`).

## 3. Agent layer

- An in-repo strategy or optional OpenAI-compatible API client writes `schemas/signal.schema.json` documents into a spool.
- Prompts stay free of numeric limits. A fixture test rejects a prompt that contains the scaffold ceilings.
- The engine reads the spool, runs `validate_signal` and `assess`, and records the result. Broker keys stay out of the agent process.

## 4. Paper soak

Run the paper engine unattended on the Mac for two to four weeks.

- Turn on launchd `KeepAlive` only after the process is a real loop, and only via a reviewed plist with the placeholders filled in.
- Review rejections, simulated fills, and kill-switch events on a schedule.
- Leave live keys off the machine for this phase.

## 5. Tiny-cap live

A separate change, after the soak review.

- A ring-fenced sub-account funded at or below the £1000 gross exposure cap.
- Trade-only Kraken or Coinbase Advanced keys, withdrawals disabled at the exchange, stored in the macOS Keychain.
- The kill switch still starts engaged. An operator clear is logged.
- `enforce_scaffold_mode` gains a live path only in that reviewed change, with tests that still reject an uncleared switch and an over-cap order.
