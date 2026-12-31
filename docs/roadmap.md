# Roadmap

Each phase ends with the engine still refusing to do the next phase's job. Live trading is last, and it stays behind the reviewed `--live` preflight gate (`engine/src/live.rs`) plus a reviewed change to `enforce_scaffold_mode`.

See the [paper redesign](superpowers/specs/2026-12-31-paper-decisions-design.md) and [incremental plan](superpowers/plans/2026-12-31-paper-decisions.md) for decision coverage, execution evidence and weekly scoring.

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

A separate change, after the soak review, and only through the live credential boundary and preflight gate in `engine/src/live.rs`.

- Credentials load fail-closed inside the engine only, from environment variables or the OS keychain (service `ballast`, accounts `kraken-trade-only` and `coinbase-advanced-trade-only`). They are never logged, written to SQLite or audit events, passed to `agent/`, or placed in a config file, plist, or systemd unit.
- `--live` is explicit. Startup preflight requires a recorded Phase 1 soak pass (#22, `config/soak-review.yaml`), readable non-empty credentials, a trade-only key scope query (unqueryable scope fails closed), and an engaged kill switch at process start. `ballast-engine preflight` reports the same checklist.
- Paper stays the default. The kill switch still starts engaged; `--live` and preflight never clear it, and live `submit` stays refused until an audited `clear --reason` with a non-empty trimmed reason.
- `enforce_scaffold_mode` still returns `ConfigError::LiveModeDisabled` for live in this tree; flipping live routing is a separately reviewed change with tests that still reject an uncleared switch and an over-cap order.
- A ring-fenced sub-account funded at or below the £1000 gross exposure cap, and trade-only Kraken or Coinbase Advanced keys with withdrawals disabled at the exchange, remain preconditions for that reviewed change.
- The micro-capital canary profile (`RiskLimits::canary_defaults`) is stricter than the paper scaffold defaults, and a recorded clean paper-vs-live drift summary (`engine/src/drift.rs`, `config/canary.example.yaml`) is required before any canary go decision. Live routing stays refused in this tree.
