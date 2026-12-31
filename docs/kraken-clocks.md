# Observe independent Kraken candle closes

The `kraken_clocks` example compares public five-minute and hourly REST availability. It has separate in-memory histories, writes newline-delimited JSON to stdout and exits. It leaves the paper daemon, WebSocket subscriptions, ledger, strategy state and broker untouched.

From the repository root, choose a pair from the reviewed configuration. This command takes two initial snapshots.

```sh
cargo run --manifest-path engine/Cargo.toml --example kraken_clocks -- --symbol BTC/GBP
```

Add `--slots 2` to observe the next two five-minute boundaries. An hourly request runs only when the same observation window crosses an hour. Each clock can retry a cached response or failed request twice with backoff. A fresh process always starts with history only. Starting in the middle of a bucket makes the first observation partial. The probe excludes any fragment seen after startup from both history and availability. Only a committed REST row covering the whole interval, from its aligned open through the exact scheduled close, can replace that fragment for warm-up. Even a verified replacement cannot make the first partial observation eligible. A missing or truncated replacement interrupts readiness until the entire gap is verified.

## Reading one record

* `scheduled_utc` is the requested exchange boundary. `latest_committed_utc` is the most recent verified close in the response. A stale cache can make them differ. Kraken [documents the trailing row as uncommitted](https://docs.kraken.com/api-reference/market-data/get-ohlc-data). The probe discards its prices regardless of local time.
* `received_utc` is measured when the body finishes arriving. A transport failure leaves it unset. `processed_utc` follows validation and `checked_utc` records the final availability check. Timeliness uses the engine's existing feed-age guard. Clock uncertainty is unknown. `elapsed_ms` uses monotonic time and includes retries.
* `sequence` orders observations within one process, symbol and interval. `response_sha256` identifies the response text. Earlier attempts retain their own time, reason and digest when a body exists. A clock reversal between attempts invalidates the observation even if the last response appears timely. The probe stores no response bodies.
* `contiguous` counts consecutive verified price rows in the retained window. `occupied` counts the uninterrupted suffix with trades. A zero-volume, zero-trade row must be flat at a verified predecessor's close. An unverifiable empty prefix cannot start a history. An omitted row never becomes an empty one.
* `target` is present for a newly accepted exact close. `history_only` counts new rows that may warm indicators. `candle_available` requires an occupied, on-time close after startup with its own predecessor. A delayed consumer of the Rust API must call `ClockStep::candidate_at` at use time.
* A gap, conflicting revision, malformed response or timeout blocks availability. A later response can restore a contiguous history in order, with the recovery close itself restricted to warm-up. If the predecessor is beyond the retained window, restart the probe for a fresh bootstrap. A correction cannot reopen a missed slot.

The probe sets `observation_complete` for each record and exits nonzero on failed setup or any incomplete observation. Only the historical bootstrap is exempt from the deadline. A late partial remains labelled `partial` but fails the observation. A candle that expires between processing and the final check also fails, even if processing was timely. An expected startup, partial or verified empty row can exit successfully with no available candle. The probe has no synchronized book, spread, strategy decision, order or fill evidence. A timely candle alone cannot establish trade eligibility or performance.

## Record a matched comparison

The finite `record_clocks` example uses only public Kraken data. It does not start the engine or open its ledger. Run it manually from the repository root with a fresh destination. The example below needs Python 3 for the metadata check.

```sh
set -eu
umask 077
export BALLAST_MODE=paper
DIR=$(mktemp -d)
printf 'Recording in %s\n' "$DIR"
SYMBOLS=BTC/GBP,ETH/GBP
TAPE="$DIR/market.tsv"
META="$DIR/capture.jsonl"
BASE="$DIR/received.json"
DELAYED="$DIR/delayed.json"
cargo build --locked --release --manifest-path engine/Cargo.toml --example record_clocks
rc=0
engine/target/release/examples/record_clocks --symbols "$SYMBOLS" --slots 30 --output "$TAPE" 2>"$META" || rc=$?
python3 - "$META" "$TAPE" "$rc" <<'PY' >"$DIR/window"
import hashlib, json, sys
with open(sys.argv[1]) as src:
    meta = json.loads(src.readlines()[-1])
digest = hashlib.sha256()
with open(sys.argv[2], 'rb') as src:
    for block in iter(lambda: src.read(1024 * 1024), b''):
        digest.update(block)
if (not meta.get('window_captured') or meta.get('error') or meta['remaining']
        or meta['sha256'] != digest.hexdigest()):
    raise SystemExit('Interrupted observation or digest mismatch')
diagnostic = meta.get('future_books') == 'withhold'
incomplete = diagnostic or bool(meta['unavailable']) or bool(meta.get('withheld_book_events'))
if int(sys.argv[3]) != int(incomplete) or meta['complete'] != (not incomplete):
    raise SystemExit('Unexpected recorder status')
if not meta['complete']:
    print('Diagnostic or incomplete targets. Keep exclusions visible.', file=sys.stderr)
print(meta['cutover'], meta['through'])
PY
read -r CUTOVER THROUGH <"$DIR/window"
```

`--slots` counts full five-minute periods after the opening partial period. Hourly targets use the same UTC end time. Start with enough time left in the current five-minute period to get both books, all acknowledgements and both histories per market. The recorder makes one REST request per target after its close. A response may still be cached. The recorder waits beyond the last boundary for delayed events and reports failures on standard error. Keep the metadata with the tape. The recorder never overwrites a file.

The default recorder stops on a disconnect, a failed data check, a dropped input, a backwards clock or its byte limit. The recorder reports two different outcomes.

* `window_captured` requires the observation to reach its deadline, a response or explicit failure for each scheduled request, and a successful file flush. A false or missing flag leaves the window unverified. Preserve the partial tape for diagnosis. Never append another segment or infer an empty market from a gap.
* `complete` also requires every target to be usable, including timely delivery of the partial opening rows. The recorder exits unsuccessfully on any missing or late target. Keep observed timeouts and late responses in the comparison when the window was captured and the hash verified. Discarding those windows would select only periods when REST succeeded. Neither flag proves the strategies were ready.

### Diagnose an exchange clock ahead of receipt

Both examples reject future book updates by default. Even a small clock disagreement prevents the strict comparison from proving quote availability. Record the failure and keep the partial tape separate.

For a **separate diagnostic run** add `--withhold-future-books` to both examples. This allows the recorder to retain verified depth changes for sequence continuity. A future quote stays unavailable until a subsequent verified update has an exchange timestamp at or before its own receipt. A processing delay alone cannot restore it. No clock is shifted. Future trade frames still stop the recorder. A bad checksum, backwards sequence or missing snapshot still invalidates the book.

A diagnostic recorder always reports `complete=false` and exits with status 1, even for a clean tape. The verifier above recognizes that mode from `future_books`. Keep the deadline, error, remaining-request and digest checks. Both diagnostic comparisons must report the same `withheld_book_events` count as the recorder. Never use a diagnostic result to claim a strict pass, fill or return.

## Compare decisions from the same market observations

The offline `compare_clocks` example measures whether a proposal was possible. It runs each GBP market through the same control strategies, under the same fee schedule, with equal initial paper equity and no inventory. It checks the existing cost gate and then releases each proposal. It cannot submit orders or infer fills, fees paid or returns. A `cost_survivor` still needs signal validation, portfolio checks and an execution test.

Continue in the same shell from the repository root. The tape determines the markets and observation window. The cutover follows the last common bootstrap receipt. The end is the final scheduled UTC boundary. Keep input files and outputs outside the repository.

```sh
export BALLAST_MODE=paper
cargo run --locked --release --manifest-path engine/Cargo.toml --example compare_clocks -- \
  --symbols "$SYMBOLS" --cutover "$CUTOVER" --through "$THROUGH" < "$TAPE" > "$BASE"
cargo run --locked --release --manifest-path engine/Cargo.toml --example compare_clocks -- \
  --symbols "$SYMBOLS" --cutover "$CUTOVER" --through "$THROUGH" --delay-ms 5000 < "$TAPE" > "$DELAYED"
```

The baseline uses local receipt time as the earliest possible evaluation time. The second run applies a uniform queue delay to the same ordered inputs. No later messages can affect an earlier decision. Neither run measures the actual runtime queue. Preserve the input digest, the build and fee file, clock accuracy if known and any interruption record alongside both outputs.

### Input contract

Each UTF-8 line has three fields separated by literal tabs. They are local UTC receipt time in Unix nanoseconds, a message kind and a one-line JSON payload. Use acquisition order and preserve decimal tokens in raw messages. Backwards time, unrecognized inputs, duplicate scheduled results, invalid books or missing bootstraps fail the comparison.

| Kind | Payload |
|---|---|
| `rest` | An object with canonical `symbol`, `interval_seconds`, Unix `close_epoch` and the public OHLC JSON object in `response`. Write `null` for an unavailable response. The initial response per market and interval must contain at least 60 verified committed bars ending at the boundary just before or at cutover. |
| `book` | Original Kraken v2 depth-ten snapshot or update, including timestamp and checksum. |
| `ohlc` | A v2 five-minute OHLC update. Do not use snapshots as decisions. |
| `trade` | Optional public trade update. Counted for provenance only. |
| `book_reset`, `ohlc_reset` | A JSON `null` on disconnection and again when observation resumes. A new synchronized snapshot is required before relying on book prices. An older exchange timestamp remains invalid across a reconnect. An interrupted five-minute bucket cannot be evaluated. |

### Read the comparison

* `rollup` publishes an occupied five-minute bucket on the next occupied update. It uses the engine's hourly rollup. Periodic historical hour repair, ticker updates, trading and model activity are outside this controlled experiment.
* `rest` checks independently observed committed five-minute and hourly buckets. Only verified, fully observed, timely and occupied rows with a fresh book can be evaluated. Checked empty or recovered rows can advance history. They cannot create a past decision.
* Both paths start with the last 60 verified bars per interval. Partial opening buckets are excluded from the calendar. They can warm price history without carrying the opening spread into a later regime decision. A complete five-minute close can still use its own quote when the enclosing hour was partial. Each later full slot appears exactly once per path. A missing observation remains unknown. An unreported trade count does not mean zero. Timing, occupancy, quote age, history resets, regime and the strategy result are separate fields.
* A healthy observation can yield `warming_up`, `regime_excluded` or `no_setup`. Compare those reasons alongside proposals and cost refusals. A uniform processing delay preserves receipt order and may cause a candidate to expire while queued. Expired REST candidates can warm history only. Check the original capture covers the entire window, including the final receipt deadline. A valid analysis of truncated data cannot establish uninterrupted coverage.
