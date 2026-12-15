# Broker adapters

The engine talks to venues through `Broker` in `engine/src/broker.rs`. One implementation exists: `PaperBroker`. It returns `BrokerError::NotImplemented` from `submit` and does not record a fill.

```rust
pub trait Broker {
    fn name(&self) -> &'static str;
    fn submit(&self, order: &OrderRequest) -> Result<OrderAck, BrokerError>;
}
```

`OrderRequest` carries a canonical symbol, a side, and a decimal quantity string. `OrderAck` is reserved for a later adapter that can return a venue order id.

## Contract

- Adapters receive an order only after `validate_signal` and `assess` have accepted the idea. The scaffold never reaches that call with a successful submit.
- Canonical symbols are `BASE/QUOTE`, matching the allowlist. Adapters translate them into venue-native names.
- The trait must not gain `withdraw`, internal transfer, or key-export methods.
- Credentials come from the macOS Keychain inside the engine. Adapters do not read `agent/` files for secrets.
- Every accepted submit, fill, and rejection is an audit event. The paper stub emits none, because it does not submit.

Later methods that fit this contract: cancel, open orders, balances, and positions. They are out of scope for the scaffold.

## Paper broker

`PaperBroker` is the first adapter and the only one this tree builds. A later paper phase can record a simulated acknowledgement in the audit log without opening a socket. Until that phase, callers get `NotImplemented`.

## Kraken and Coinbase Advanced

These are the primary live venues, both 24/7 spot crypto.

| Venue | Canonical example | Native symbol the adapter will map |
| --- | --- | --- |
| Kraken | BTC/USD, BTC/GBP | XBT/USD, XBT/GBP where Kraken uses XBT |
| Coinbase Advanced | BTC/USD, ETH/GBP | BTC-USD, ETH-GBP |

The allowlist in `config/allowlist.example.yaml` is the same five pairs on both venues: BTC/USD, ETH/USD, BTC/GBP, ETH/GBP, SOL/USD. Keys are trade-only, with withdrawals disabled. The scaffold's `validate_signal` still rejects `Venue::Kraken` and `Venue::CoinbaseAdvanced`, so a signal cannot select those venues yet.

### Kraken live execution adapter

`engine/src/live/kraken.rs` holds the Kraken spot execution adapter behind the live credential boundary in `engine/src/live.rs`. It constructs only from a `LiveAuthorization` produced by a passing live preflight, starts with the kill switch engaged, and is not wired into the paper daemon. Live routing remains refused by `enforce_scaffold_mode(TradingMode::Live)`.

- Private REST requests sign the documented Kraken base (request path plus SHA-256 of the nonce and urlencoded body) with HMAC-SHA512 using the base64-decoded trade-only secret. Nonces increase per process. Keys, signatures, and WebSocket tokens have redacted `Debug` output and are never logged or persisted.
- The authenticated WebSocket client obtains a short-lived token from `GetWebSocketsToken`, subscribes to `openOrders` and `ownTrades`, refreshes the token before expiry, and clears it on refresh, disconnect, and shutdown.
- Startup reconciliation compares venue open orders and balances with the SQLite ledger. Matching open orders are adopted once by `client_order_id`; an unexplained mismatch engages the kill switch (cancel-all) and sends no corrective order.
- Kill-switch engage calls Kraken `CancelAll` before refusing new submits. `cancel` maps to `CancelOrder`; the adapter adds no withdraw, transfer, or key-export method.
- Symbols are translated between canonical `BASE/QUOTE` and Kraken native names (`BTC/USD` to `XBT/USD`), sells are limited to reducing an open long, and fee tiers and order quantities stay decimal text.

### Coinbase Advanced live execution adapter

`engine/src/live/coinbase.rs` holds the Coinbase Advanced Trade spot execution adapter behind the live credential boundary in `engine/src/live.rs`. It constructs only from a `LiveAuthorization` produced by a passing live preflight, starts with the kill switch engaged, and is not wired into the paper daemon. Live routing remains refused by `enforce_scaffold_mode(TradingMode::Live)`.

- The key is the trade-only credential item labeled `coinbase-advanced-trade-only`: a CDP API key id plus an ECDSA P-256 private key loaded only by the engine. Each REST call and each private user WebSocket connection mints a new short-lived ES256 JWT with `kid` set to the key id, a random `nonce`, `sub`, `iss`, `nbf`/`exp`, and a `uri` binding the HTTP method, host, path, and query. Keys, JWTs, and signatures have redacted `Debug` output and are never logged or persisted.
- The authenticated user WebSocket subscribes to the `user` channel with the JWT, reconnects with a fresh JWT before expiry, and drops in-memory JWT material on refresh, disconnect, and shutdown.
- Startup reconciliation compares venue open orders and balances with the SQLite ledger. Matching open orders are adopted once by `client_order_id`; an unexplained mismatch engages the kill switch (cancel-all) and sends no corrective order.
- Kill-switch engage cancels all open Coinbase orders via `orders/batch_cancel` before refusing new submits. `cancel` maps to `orders/batch_cancel`; the adapter adds no withdraw, transfer, or key-export method.
- Symbols translate between canonical `BASE/QUOTE` and Coinbase native `BASE-QUOTE` (`BTC/USD` to `BTC-USD`), sells are limited to reducing an open long, and prices, quantities, and fees stay decimal text.

This adapter is spot and long-only on Coinbase. It does not trade on Binance; Binance remains data and paper only for UK users.

## Binance (UK data & paper venue only)

Binance is registered solely as a **public market-data and paper-fill venue** for UK operators, using `data-api.binance.vision` and `data-stream.binance.vision` only. It advertises `has_gbp_pairs = false` (`QuotePolicy::UsdtOnly`), emits canonical `BASE/USDT` symbols, and has no private endpoints or live order routing in Phase 1.

## Later equities

Interactive Brokers and Alpaca UK are not part of the 24/7 path. A future equities adapter would need a session calendar, a separate allowlist, and the same rule: no withdraw method, paper before live, engine-owned limits. That work waits until the crypto paper soak in `docs/roadmap.md` has finished.
