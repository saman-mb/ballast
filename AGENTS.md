# Contributor rules

These rules apply to every change in this repository, including agent-assisted edits.

## Risk stays in the engine

- Keep numeric risk limits, drawdown thresholds, and the ticker allowlist in `engine/src/risk.rs` and the reviewed files under `config/`.
- Do not put those limits in prompts, agent instructions, or signal `rationale` text.
- `suggested_notional_quote` on a signal is advisory. The engine may ignore it.
- A change that loosens a ceiling, the allowlist, or the kill-switch default needs a failing test that would catch the looser behavior, then an update to the test and to `docs/risk-and-security.md`.

## The agent layer does not trade

- `agent/` emits JSON that matches `schemas/signal.schema.json`. That is its whole output.
- Do not import a broker client, exchange SDK, or order HTTP client into `agent/`.
- Do not give the agent process broker credentials. Model credentials, when a hosted API is used, stay in the macOS Keychain and stay separate from broker keys.
- The engine validates every signal in `validate_signal` and `assess` before any broker trait call.

## Paper first

- Default mode is paper. `enforce_scaffold_mode` rejects live mode in this scaffold.
- Do not add exchange HTTP, a real paper fill simulator, or a long-running daemon in a drive-by change. Those are later roadmap phases.
- `PaperBroker::submit` stays unimplemented until the paper-engine phase.
- The broker trait must not grow a withdraw, transfer, or key-export method.
- Leave `RunAtLoad` and `KeepAlive` false in `ops/launchd/dev.ballast.engine.plist` until the binary is a real long-running process. `ops/launchd/install.sh` must not copy a plist or call `launchctl`.

## Secrets

- Do not commit `.env` files, private keys, certificates, SQLite databases, or logs. `.gitignore` already blocks them.
- `config/.env.example` contains labels only. Do not paste real key material into it, into docs, or into fixtures.
- Store future broker keys as trade-only credentials with withdrawals disabled at the exchange. Store them in the macOS Keychain under the `ballast` service.

## Review workflow

- Do all work on a branch. Open a pull request into `main`.
- Do not push directly to `main`. Do not merge your own pull request without review.
- CI must be green: `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test --all-targets`, the schema check, and gitleaks.
