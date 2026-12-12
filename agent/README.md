# Agent layer

The agent layer emits structured JSON signals. It is the slow loop. The Rust engine in `engine/` is the only component that may accept or reject those signals, and it is the only component that may eventually call a broker.

Two signal sources are reserved, and both must write the same document:

- `cuttle/` for a local model process
- `api/` for a hosted model API

Output goes to `agent/examples/signal.example.json` as the shape reference, and later to a spool directory the engine will read. A signal may include `suggested_notional_quote` and a `rationale`. Those fields are advisory. Numeric risk limits, the allowlist, and kill-switch thresholds stay in `engine/src/risk.rs` and the reviewed files under `config/`.

The agent process must not hold broker credentials, import a broker client, or call an order endpoint.
