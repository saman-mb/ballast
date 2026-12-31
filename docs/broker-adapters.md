# Broker adapters

The engine routes validated paper orders through `Broker` in `engine/src/broker.rs`. Its operations are `submit`, `cancel`, `open_orders` and `name`. The engine owns signal validation, risk assessment and audit persistence. The broker contract excludes withdrawals, transfers and key export. The agent has no broker access.

## Paper fills

`PaperFillBroker` maintains independent cash, inventory and executable depth for each paper account. Execution requires a later event after the configured latency. A tick or trade can trigger a market order. Only fresh displayed depth can fill it. An IOC cancels the unfilled balance. A FOK consumes nothing unless the full size can execute. The fill records fees and the GBP cost of slippage beyond the walked volume-weighted price.

A resting limit joins behind displayed size at its price or better. Only an opposing aggressor can trade through that queue. Eligible orders share the print's participation allowance in price and time order. The simulator conservatively ignores an identical repeated print for the same symbol, since normalized trades carry no exchange trade ID. After restart a resting order waits for a new snapshot and rejoins at the back of the visible queue.

Accepted exits cancel outstanding buys for the same symbol and reserve sell quantity against long inventory. Only an exact paper market close of the available balance may sell a residual below venue lot or minimum size. It still needs executable bids. Feed loss removes cached depth and cancels working entries. The runtime drains broker cancellations into the strategy and ledger.

A new strategy entry needs both a current quote and timely two-sided book depth. This also applies to a deferred shadow decision. Ticker messages can update the displayed quote and marks. They cannot restore executable depth. A future or expired book event at receipt invalidates the affected depth for fills and cancels bids. The engine still tracks validated sequence updates so that a later timely update can restore the book.

Protective sales can still be submitted and retried. They can fill only against usable depth. A missing fill leaves the exposure open. The [decision journal](observability-and-tax.md#decision-journal) reports quote freshness separately from the order outcome.

## Public feed integrity

`MarketIntegrity` applies deltas by price to a per-symbol snapshot. A zero size removes a level. A crossed book or sequence gap invalidates depth until resynchronization. Kraken uses book checksums, Coinbase checks the level2 channel sequence, and Binance checks each update range against the previous update ID. WebSocket heartbeats and ping responses indicate transport activity. Only valid quotes or trades renew market freshness.

Closed candles use an exclusive interval end. The [Kraken WebSocket candle](https://docs.kraken.com/exchange/api-reference/spot-websocket-v2/ohlc) starts at `interval_begin` and closes at the next boundary. The parser drops the uncommitted final row from [Kraken REST history](https://docs.kraken.com/api-reference/market-data/get-ohlc-data). Duplicate and older closes do not advance indicators. A missing interval starts a new warmup.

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
