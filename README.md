<p align="center">
  <img src="docs/assets/readme-header.jpg" alt="Technical nautical illustration of a brass ship hull and weighted ballast keel cutting through dark slate waves beside the ballast wordmark" width="100%">
</p>

<p align="center">
  <a href="https://github.com/saman-mb/ballast/actions/workflows/ci.yml"><img src="https://github.com/saman-mb/ballast/actions/workflows/ci.yml/badge.svg" alt="CI"></a>
  <a href="https://www.rust-lang.org/"><img src="https://img.shields.io/badge/rust-1.89-orange.svg" alt="Rust 1.89"></a>
  <img src="https://img.shields.io/badge/status-scaffold-yellow.svg" alt="Status: scaffold">
  <img src="https://img.shields.io/badge/mode-paper--first-blue.svg" alt="Mode: paper-first">
  <img src="https://img.shields.io/badge/market-crypto%2024%2F7-teal.svg" alt="Market: crypto 24/7">
</p>

<p align="center"><strong>Paper-first 24/7 trading scaffold. The Rust engine owns risk; the agent layer only emits signals.</strong></p>

24/7 trading scaffold for always-on hosts. A deterministic Rust engine owns risk limits, the kill switch, broker calls, and the audit log. A slower agent layer may only emit structured JSON signals. The first market is crypto on Kraken and Coinbase Advanced, and the default mode is paper.

This repository is the skeleton. The engine binary prints its safe defaults and exits. It does not open a socket, read the Keychain, or submit an order. `ops/launchd/` and the Keychain notes are macOS-oriented today; the crate builds and runs on Linux and other platforms CI covers.

## Safety invariants

- The process starts in paper mode. `enforce_scaffold_mode` rejects live mode.
- The kill switch starts engaged. A cleared switch only unlocks in-memory signal validation.
- `PaperBroker::submit` returns "not implemented".
- Risk ceilings live in `engine/src/risk.rs`. The agent prompt is not a place for those numbers.
- The broker trait has no withdraw, transfer, or key-export method.
- Broker and model secrets belong in the macOS Keychain. Example env files hold labels only.
- Trade-only exchange keys, with withdrawals disabled at the venue, are the intended live credential. A ring-fenced sub-account comes before any live order.
- Fill records carry UTC timestamps, asset quantities, fees, and GBP value plus FX rate so a later export can support UK CGT matching.

## Repository layout

| Path | Role |
| --- | --- |
| `engine/` | Rust crate. Config, risk, signal validation, broker trait, kill switch, in-memory audit log. |
| `agent/` | Signal-layer contract (`schemas/signal.schema.json`) and optional OpenAI-compatible client docs. |
| `schemas/` | JSON Schemas for signals, orders, risk config, and audit events. |
| `config/` | Example env, risk ceilings, and the liquid-pair allowlist. |
| `ops/launchd/` | macOS launchd template and a non-destructive install stub. |
| `db/` | SQLite audit schema. The engine does not open it yet. |
| `backtest/` | Placeholder for a paper replay harness. |
| `tests/` | Schema sanity check for the JSON Schemas and example documents. |
| `docs/` | Architecture, risk, brokers, observability, and the roadmap. |

## Local setup

Rust is pinned to 1.89.0 in `rust-toolchain.toml`, with rustfmt and clippy. Schema checks need Python 3 and the packages in `tests/requirements.txt`. The secret scan needs the open-source [gitleaks](https://github.com/gitleaks/gitleaks) CLI at 8.30.1 (a binary from the GitHub release; no license key).

```sh
python3 -m pip install -r tests/requirements.txt
make check
```

Run the stub binary:

```sh
cargo run --manifest-path engine/Cargo.toml
```

Expected line:

```text
ballast-engine scaffold: mode=paper kill_switch_engaged=true broker=paper submission_implemented=false
```

## Paper-trading-first workflow

1. Keep `BALLAST_MODE=paper`. Copy `config/.env.example` only if you need a local, gitignored env file, and leave secrets out of it.
2. Treat `config/risk.example.yaml` and `config/allowlist.example.yaml` as the documented twin of the Rust defaults. The loader is not implemented, so `RiskLimits::scaffold_defaults` and `Allowlist::example_liquid_crypto` are what the process enforces.
3. The agent layer, when it exists, writes documents that match `schemas/signal.schema.json`. `agent/examples/signal.example.json` is the sample.
4. `validate_signal` rejects every signal while the kill switch is engaged, rejects non-paper venues, and rejects symbols outside the allowlist.
5. `assess` applies the position, exposure, and daily-drawdown ceilings. A drawdown equal to the cap is a breach. Position and gross exposure are still allowed when they land exactly on the cap.
6. No adapter submits the order. Launchd stays unloaded: `ops/launchd/install.sh` prints instructions and does not call `launchctl`.

## Make targets

| Target | Action |
| --- | --- |
| `make fmt` | `cargo fmt` for `engine/` |
| `make lint` | `cargo clippy --all-targets -- -D warnings` |
| `make test` | schema sanity check, then `cargo test --all-targets` |
| `make secret-scan` | gitleaks over git history and the working tree |
| `make check` | format check, lint, test, and secret scan |

`AGENTS.md` is the contributor rule set. `docs/roadmap.md` is the phase order from this scaffold through a tiny-cap live account.
