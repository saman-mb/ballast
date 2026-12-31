# Observe independent Kraken candle closes

The `kraken_clocks` example compares public five-minute and hourly REST availability. It has separate in-memory histories, writes newline-delimited JSON to stdout and exits. It leaves the paper daemon, WebSocket subscriptions, ledger, strategy state and broker untouched.

From the repository root, choose a pair from the reviewed configuration. This command takes two initial snapshots.

```sh
cargo run --manifest-path engine/Cargo.toml --example kraken_clocks -- --symbol BTC/GBP
```

Add `--slots 2` to observe the next two five-minute boundaries. An hourly request runs only when the same observation window crosses an hour. Each clock can retry a cached response or failed request twice with backoff. A fresh process always starts with history only. Starting in the middle of a bucket makes that first close partial, even if its REST response arrives promptly.

## Reading one record

* `scheduled_utc` is the requested exchange boundary. `latest_committed_utc` is the most recent verified close in the response. A stale cache can make them differ. Kraken [documents the trailing row as uncommitted](https://docs.kraken.com/api-reference/market-data/get-ohlc-data). The probe discards its prices regardless of local time.
* `received_utc` is measured when the body finishes arriving. A transport failure leaves it unset. `processed_utc` follows validation and `checked_utc` records the final availability check. Timeliness uses the engine's existing feed-age guard. Clock uncertainty is unknown. `elapsed_ms` uses monotonic time and includes retries.
* `sequence` orders observations within one process, symbol and interval. `response_sha256` identifies the response text. Earlier attempts retain their own time, reason and digest when a body exists. The probe stores no response bodies.
* `contiguous` counts consecutive verified price rows in the retained window. `occupied` counts the uninterrupted suffix with trades. A zero-volume, zero-trade row must be flat at a verified predecessor's close. An unverifiable empty prefix cannot start a history. An omitted row never becomes an empty one.
* `target` is present for a newly accepted exact close. `history_only` counts new rows that may warm indicators. `candle_available` requires an occupied, on-time close after startup with its own predecessor. A delayed consumer of the Rust API must call `ClockStep::candidate_at` at use time.
* A gap, conflicting revision, malformed response or timeout blocks availability. A later response can restore a contiguous history in order, with the recovery close itself restricted to warm-up. If the predecessor is beyond the retained window, restart the probe for a fresh bootstrap. A correction cannot reopen a missed slot.

A nonzero exit reports failed setup, missing evidence, a late close or a recovery. An expected startup, partial or verified empty row can exit successfully with no available candle. The probe has no synchronized book, spread, strategy decision, order or fill evidence. A timely candle alone cannot establish trade eligibility or performance.
