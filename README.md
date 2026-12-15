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

Use `run` for the paper daemon and `weekly-report` for complete UTC weeks. The [Kraken study](docs/market-study.md) found insufficient evidence for dependable weekly profit. See [architecture](docs/architecture.md) and the [local model experiment](docs/context-pilot.md) before interpreting comparisons.

## Safety invariants

- The process starts in paper mode. `enforce_scaffold_mode` rejects live mode.
- A new paper ledger starts halted. Only an audited operator clear can release the global switch.
- The daemon uses `PaperFillBroker`. Private order routing remains unavailable.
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

## Paper workflow

Build both crates and run an isolated validation from the repository root.

```sh
cargo build --locked --release --manifest-path engine/Cargo.toml
cargo build --locked --release --manifest-path tui/Cargo.toml
python3 ops/paper_validation.py --seconds 130
```

The script creates a new paper ledger under `engine/target/`, records a reason to clear that fixture only, and enables experimental portfolios there. Omit the duration for a 24-hour check. It stops its own processes and writes a report. Load a trained adapter with the [Cutter-LM instructions](docs/context-pilot.md).

Use the read-only commands below on a migrated paper ledger. The explicit benchmark checks resident local providers without changing runtime preferences.

```sh
engine/target/release/ballast-engine weekly-report --db PATH
engine/target/release/ballast-engine benchmark-context --config config/agent.example.yaml
```

The daemon loads reviewed files under `config/`. Keep `BALLAST_MODE=paper`. Context steering defaults off and can only change shadow portfolios. Live routing remains disabled. The launchd helper prints instructions only.

## Make targets

| Target | Action |
| --- | --- |
| `make fmt` | `cargo fmt` for `engine/` |
| `make lint` | `cargo clippy --all-targets -- -D warnings` |
| `make test` | schema sanity check, then `cargo test --all-targets` |
| `make secret-scan` | gitleaks over git history and the working tree |
| `make check` | format check, lint, test, and secret scan |

`AGENTS.md` is the contributor rule set. `docs/roadmap.md` is the phase order from this scaffold through a tiny-cap live account.

## Ballast Desktop

Use `make desktop-demo` for the simulated portfolio or `make desktop-run` for the native paper workstation. [Desktop guide](docs/desktop.md) covers local sessions, monitoring an existing engine, settings, the tray, and platform builds. The TUI remains independent.
