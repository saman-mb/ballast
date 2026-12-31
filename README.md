<p align="center">
  <img src="docs/assets/readme-header.jpg" alt="Technical nautical illustration of a brass ship hull and weighted ballast keel cutting through dark slate waves beside the ballast wordmark" width="100%">
</p>

# Ballast

**Ballast lets you test crypto trading strategies with real market prices and simulated money.** This is called *paper trading*.

Would buying Bitcoin when it breaks above a recent high work better than buying after a sharp dip? Run both strategies side by side, see why each made or skipped a trade, and compare their results after fees.

Ballast runs on your computer and never sends orders to an exchange. You don't need an exchange account, API keys, or an AI model.

[![CI](https://github.com/saman-mb/ballast/actions/workflows/ci.yml/badge.svg)](https://github.com/saman-mb/ballast/actions/workflows/ci.yml)
[![Desktop builds](https://github.com/saman-mb/ballast/actions/workflows/desktop.yml/badge.svg)](https://github.com/saman-mb/ballast/actions/workflows/desktop.yml)

## Try the desktop demo

Install [Rust with rustup](https://rustup.rs/), Make, Git, and the [desktop build tools for your platform](docs/desktop.md#development-and-packaging). Then run this from the repository root.

```sh
make desktop-demo
```

The demo uses simulated data. Hover over the **Portfolio** chart to inspect a fill, click a position to open **Markets**, or search for a decision in **Activity**. Press `⌘ K` on Mac or `Ctrl K` on Windows and Linux to jump to a screen or market.

<picture>
  <source media="(prefers-color-scheme: light)" srcset="docs/assets/desktop-portfolio-light.png">
  <img src="docs/assets/desktop-portfolio.png" alt="Ballast demo showing the balance over time, an open Bitcoin position, fees and recent activity" width="100%">
</picture>

To follow current prices, run `make desktop-run` and create a local paper portfolio. The [desktop guide](docs/desktop.md) walks through setup, monitoring, and stopping a session.

## How paper trading works

1. **Watch the market.** Ballast reads public prices from exchanges such as Kraken and Coinbase Advanced. You can leave it running around the clock.
2. **Check each trade.** Built-in strategies suggest when to buy or sell. The Rust engine checks each suggestion against the risk rules and the kill switch. An optional AI agent can suggest trades but cannot place orders or change the rules.
3. **Simulate the result.** Ballast models fees, delays, and the possibility that only part of an order goes through. It saves decisions and trades in a local SQLite database so you can review them later.

New paper portfolios start with the kill switch on. Clearing it requires a recorded reason. **Live trading is disabled.** See [risk and safety controls](docs/risk-and-security.md) for details.

Simulated results can't predict future returns. The [historical study of Kraken markets](docs/market-study.md) found too little evidence to support a claim of dependable weekly profit.

[Market Lab](docs/market-lab.md) compares 23 direct GBP markets in an isolated simulator. Use the offline browser picker or command line to choose coins or rank candidates automatically. Historical and public-data paper comparisons leave the engine's trading permissions unchanged.

## Run a short trial in the terminal

This trial follows Bitcoin and Ether prices in British pounds on Kraken. You'll need Rust, Python 3, and an internet connection. Run both commands from the repository root.

```sh
cargo build --locked --release --manifest-path engine/Cargo.toml
python3 ops/paper_validation.py --seconds 130
```

The script prints a new folder under `engine/target/`. It clears the kill switch with a recorded reason and enables experimental portfolios only for that disposable trial. It stops the engine after the requested duration. Omitting `--seconds` runs a 24-hour operational check.

Open `result.json` and check `issues` and `trial_verified`. The latter checks that the sampled session, engine and copied settings match the ledger. The `decisions` count measures context activity. A technical pass can coexist with zero trades.

To see why a trial stayed in cash, start with the scheduled and missing closes under `review`. Check `review.outcomes` for warm-up and strategy decisions, then follow `review.entry_checks` from checks with a fresh price through proposals, refusals, orders and fills. A short trial might cover no scheduled closes.

For details, use `decision-report.json` for the two clocks and control outcomes, `weekly-score.json` for calendar coverage and control performance, and `weekly.json` for the existing account reports. See the [paper runbook](docs/paper-soak-runbook.md) for scope and timing.

The [weekly report](docs/paper-reports.md) marks partial weeks as incomplete. To compare weekly results, record a full Monday through Sunday in UTC.

## Explore the project

| I want to… | Start here |
| --- | --- |
| Diagnose a quiet run | [Decision journal](docs/observability-and-tax.md#decision-journal) and [paper redesign](docs/superpowers/plans/2026-12-31-paper-decisions.md) |
| Compare market data timing without orders | [Record and replay both clocks](docs/kraken-clocks.md) |
| Understand the trading rules | [Built-in strategies](docs/strategies.md) |
| Run a longer paper session | [Paper trading runbook](docs/paper-soak-runbook.md) |
| See how trades and risk checks work | [Architecture](docs/architecture.md) and [Rust engine](engine/) |
| Explore the optional model experiments | [Local model study](docs/context-pilot.md) and [signal format](schemas/signal.schema.json) |
| Work on the interface | [Desktop app](desktop/) and [terminal app](tui/) |

## Contributing

Read the [contributor rules](AGENTS.md) before making changes. Ballast uses Rust 1.89.0 for the engine and terminal. The native [Rune desktop app](docs/desktop.md) uses Rust 1.99.1. The Make targets select the right toolchain through rustup. For the engine and terminal checks, install [gitleaks 8.30.1](https://github.com/gitleaks/gitleaks/releases/tag/v8.30.1) and run the following in a Python 3 virtual environment.

```sh
python3 -m pip install -r tests/requirements.txt
make check
```

`make check` checks formatting, runs Clippy and the tests, validates the JSON schemas, and scans for secrets. Use `make desktop-verify` for desktop and shared library changes.
