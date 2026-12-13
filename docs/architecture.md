# Architecture

ballast is two loops on one Mac.

The fast loop is `engine/`, a Rust process that will run under launchd. It owns risk limits, the kill switch, broker calls, and the audit log. The slow loop is `agent/`, an optional in-repo OpenAI-compatible client or spool producer that emits a JSON signal. The engine treats that JSON as untrusted input.

```mermaid
flowchart TD
  operator[Operator]
  strategy[In-repo strategy]
  api[OpenAI-compatible API / spool]
  spool[Signal JSON]
  engine[ballast-engine]
  validate[validate_signal]
  risk[assess]
  kill[Kill switch]
  broker[Broker trait]
  paper[PaperBroker stub]
  audit[In-memory audit log]
  db[(SQLite schema)]
  kraken[Kraken later]
  coinbase[Coinbase Advanced later]

  operator --> engine
  strategy --> spool
  api --> spool
  spool --> validate
  engine --> kill
  validate --> risk
  risk --> kill
  kill --> broker
  broker --> paper
  broker -.-> kraken
  broker -.-> coinbase
  validate --> audit
  risk --> audit
  kill --> audit
  broker --> audit
  audit -.-> db
```

## Data flow

1. The agent writes one document per idea. The document matches `schemas/signal.schema.json`. The sample is `agent/examples/signal.example.json`.
2. The engine parses that document in a later phase. Today the Rust `Signal` type is the decision subset: id, canonical symbol, side, and venue. Rationale is not part of the Rust type, so it cannot move a guardrail.
3. `validate_signal` checks the kill switch, the symbol shape, the paper venue, and the allowlist, in that order.
4. `assess` compares the order notional, gross exposure, and daily drawdown with `RiskLimits::scaffold_defaults`.
5. Only a signal that passes both checks is eligible for `Broker::submit`. In this scaffold `PaperBroker::submit` returns `BrokerError::NotImplemented`, so the path ends there.
6. Audit events use the variants in `engine/src/audit.rs` and the documents in `schemas/audit-event.schema.json`. Persistence will be the tables in `db/schema.sql`. The memory log is what exists now.

Amounts in the risk path are integer pence. Wire documents use decimal strings.

## Kill switch

Current behavior:

- `KillSwitch::engaged_by_default` is the process start state. `run_scaffold` reports that state.
- `validate_signal` returns `KillSwitchEngaged` while the switch is on, including for an allowlisted paper symbol.
- `clear` and `engage` require a non-empty reason. The reason is stored trimmed.
- Clearing the switch does not enable `submit`.

Intended behavior once the paper engine exists:

- A daily drawdown at or beyond `max_daily_drawdown_bps` engages the switch and appends a kill-switch audit event.
- An unreadable risk file or a broker error streak engages the switch.
- An operator clear is an explicit, logged action, and it is paper-only until a reviewed live phase.

The launchd template keeps `RunAtLoad` false and sets `KeepAlive` true for the 24/7 `run` subcommand. `ops/launchd/install.sh` does not copy the plist or call `launchctl`.

## Strategy and the optional model API

Both sources produce the same schema.

- `strategy` is the deterministic in-repo strategy layer. It does not receive broker keys.
- `agent/api/` is the optional OpenAI-compatible client (local or hosted). A model credential, when needed, lives in the macOS Keychain under the `ballast` service, separate from any broker item. The client writes the same JSON and returns.

The engine does not read model credentials into the broker path. Signal source is a label on the document (`strategy` or `api`), which the audit log keeps.

## Phase 1 implemented surface

The engine includes public market-data adapters (Kraken, Coinbase Advanced, Binance vision), the `PaperFillBroker` simulator, SQLite v2 `PaperLedger` with restart recovery, `RiskManager` v2, Strategy A & B, deterministic replay/walk-forward backtest, and the 24/7 supervised paper daemon. Live mode remains refused (`ConfigError::LiveModeDisabled`).
