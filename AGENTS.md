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

- Default mode is paper. `enforce_scaffold_mode` rejects live mode.
- Phase 1 explicitly authorizes reviewed deliverables for public market-data HTTP/WebSocket adapters, a local `PaperBroker` fill simulator, SQLite paper ledger, and a 24/7 paper-only daemon. Do not add private order-routing endpoints or live credentials.
- The broker trait must not grow a withdraw, transfer, or key-export method.
- Keep `BALLAST_MODE=paper` and no secrets in `ops/launchd/dev.ballast.engine.plist` and `ops/systemd/ballast-engine.service`. `ops/launchd/install.sh` must not copy a plist or call `launchctl`.

## Secrets

- Do not commit `.env` files, private keys, certificates, SQLite databases, or logs. `.gitignore` already blocks them.
- `config/.env.example` contains labels only. Do not paste real key material into it, into docs, or into fixtures.
- Store future broker keys as trade-only credentials with withdrawals disabled at the exchange. Store them in the macOS Keychain under the `ballast` service.

## Trunk-based workflow

- Use `main` as trunk. Work in small, independently tested increments. Use short-lived local branches or worktrees when isolation helps.
- Fetch the latest `origin/main`, integrate each verified increment into `main` locally and push `main` normally. Do not open pull requests unless the user explicitly asks for one.
- Never force-push `main`. Preserve unrelated work and remove temporary branches and worktrees once their changes are safely on the remote.
- CI must be green: `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test --all-targets`, the schema check, and gitleaks.

## Live credential boundary

- Live mode stays behind the `--live` preflight gate in `engine/src/live.rs`: recorded #22 soak pass, fail-closed credentials, trade-only key scope, and the kill switch engaged at process start. A pass does not enable live routing; `enforce_scaffold_mode(TradingMode::Live)` still returns `ConfigError::LiveModeDisabled`, and the kill switch still starts engaged.
- Broker keys are trade-only with withdrawals disabled, loaded inside the engine only from environment variables or the OS keychain (service `ballast`, accounts `kraken-trade-only` and `coinbase-advanced-trade-only`). Never commit them, put them in `config/.env.example` (labels only), a plist or systemd unit, a log, an audit event, SQLite, or `agent/`.
- `--live` and preflight never clear the kill switch; only an audited `clear --reason` with a non-empty trimmed reason clears it.
