# 24/7 Paper Soak Runbook

## Scope
- **Primary soak:** 14 to 30 days unattended on **Kraken** public market data (`PaperFillBroker` + SQLite `PaperLedger`).
- **Smoke runs:** 72-hour **Coinbase Advanced** public-data smoke and 72-hour **Binance** public-data smoke (USDT capability flag, UK data & paper venue only).
- **Accounts:** Independent £1,000 paper starting equity for **Strategy A** (`strategy_a_trend_breakout`) and **Strategy B** (`strategy_b_range_mean_reversion`, unvalidated hypothesis).
- **Profit-Lock A/B:** Compare Mode 1 (`+0.75%` / `+75 bps` day PnL stop) vs Mode 2 (`40%` giveback from day peak).
- **Phase 2 Agent Track (optional, `mode: off` during baseline):** Deterministic control vs `meta_filter` (net of API cost) using `feature_schema_version: 1` and `ballast-engine check-agent`.

## Pre-Flight
1. Verify `BALLAST_MODE=paper` and zero live keys in environment or plist/systemd unit.
2. Ensure the ledger directory exists (`mkdir -p data`).
3. Clear the engaged kill switch **before** starting the daemon (the daemon holds an exclusive `LedgerLease` while running, so `clear` must run while stopped):
   `ballast-engine clear --db data/ballast.sqlite --reason "phase 1 kraken paper soak"`
4. Start the daemon:
   `ballast-engine run --db data/ballast.sqlite --venue kraken --symbols BTC/GBP`
5. Live `halt` (`ballast-engine halt --db data/ballast.sqlite --reason "..."` or `ballast-tui`) takes effect on the running daemon within 1 second. To resume after a manual or error-streak halt, stop the daemon, run `ballast-engine clear --db data/ballast.sqlite --reason "..."`, and restart (note: daily-loss halts and profit locks reset automatically at UTC midnight rollover).

## Investigate a quiet run

1. Identify the process, build, ledger path, UTC start and loopback port for the intended run. Match the session ID to its decision report. A different process on another port cannot establish the health of a stopped service. Keep trial results and historical ledgers separate.
2. Read status, close timing, then calendar returns. Set `DB` and `HEALTH_URL` to the existing ledger and its loopback health URL. The dates below illustrate one UTC week.

   ```sh
   ballast-tui --plain --db "$DB" --health-url "$HEALTH_URL"
   ballast-engine decision-report --db "$DB" \
     --from 2026-12-07T00:00:00Z --until 2026-12-14T00:00:00Z
   ballast-engine weekly-score --db "$DB" \
     --start 2026-12-07 --end-exclusive 2026-12-14
   ```

3. Start with the earliest gap. Check the process log, sleep or reboot history, connection resets and last synchronized book. Compare each interval with its own schedule. If quotes advance while history or evaluations are overdue, inspect late arrivals, gaps, independently [observed Kraken closes](kraken-clocks.md) and resets. A full history vector can be old.
4. For advancing evaluations, distinguish a warm-up or no setup from a cost refusal, a blocked entry, an open order and a fill. Follow the [decision journal](observability-and-tax.md#decision-journal) into the paper ledger. Keep flat weeks, missing weeks and partial weeks distinct in the [weekly score](paper-reports.md).
5. Preserve a failed run, including its original errors. Resolve the underlying issue before any restart. Verify the new session ID, ledger path, inventory, switch state, feed and per-interval progress. A chart, shadow heartbeat or successful observation alone cannot confirm those checks.

The disposable `ops/paper_validation.py` trial requires the matching engine build. It waits for a registered session before measuring its time window. A startup journal fault remains a fault even if a later poll is healthy. It records interval states alongside samples, carries forward any observed journal fault to the result and resets its progress comparison across breaks. Read the sample coverage next to the pass flag. This is an operational test. It can finish without a trade and does not demonstrate a weekly return.

### Read the trial after shutdown

The isolated validation stores a `trial_id`, executable digest and five configuration digests in `trial.json` before sampling. The source revision identifies the checkout at launch. Rebuild from a clean checkout to associate that revision with the executable. Copy the entire finished folder before cleaning build artifacts.

1. In `result.json`, check `issues` and the sampled health history in `decision_coverage`. A true `trial_verified` means that the starting and observed session IDs, UTC clock, executable and copied configurations matched a single recorded session. A mismatch fails the check. Null means there was no recorded session to verify. An otherwise successful legacy health check with missing evidence cannot establish the identity of a run. The legacy `decisions` counter measures context updates. It can increase for hours while a strategy receives no usable close.
2. Compare `review.scheduled_closes`, `missing_closes` and `dispositions` with `decision-report.json`. The intended window counts closes strictly after the declared start through the due time, including a boundary whose observation period began before startup. The monitor stops at the due time, so it can miss a final publication that arrives later. A null calendar count means the schedule could not be established. Check `off_grid_closes` before reconciling the totals. Off-grid records have a disposition but cannot satisfy a scheduled close. An evaluation can still lack a fresh quote. Compare `stale_quote_closes` with the evaluated total and inspect the per-interval report before attributing inactivity to the entry rule.
3. Inspect `review.outcomes` and the per-strategy [entry checks](observability-and-tax.md#from-closes-to-actual-entries) in `decision-report.json`. The review excludes checks routed to a different interval. Its `entry_checks` sums the on-grid control counts. The observed counts remain available even when the full schedule is unknown. A null count means that the reader lacked the necessary evidence. With missing evaluations, zero recorded proposals cannot establish zero opportunities. Account checks and physical closes have different denominators. Missing evaluations, warm-up and regime exclusions have different remedies. `review.paper_ledger` counts the entire fresh paper ledger, including experimental activity and exits. Never subtract those counts from strategy outcomes.
4. Open `weekly-score.json` for the control portfolio and `weekly.json` for the account reports. The score covers all UTC dates touched by the requested trial and stops short of an exact midnight endpoint. A partial or stale week cannot establish a weekly return. `review.calendar` reports coverage separately from the operational pass.


## Mac mini Unattended 24/7 Notes
- Disable system sleep (`sudo pmset -a sleep 0 disablesleep 1` or System Settings → Energy) so the WebSocket loop and health endpoint are not suspended.
- If using `ops/launchd/dev.ballast.engine.plist`, copy it outside the repo, replace the `__BALLAST_*__` placeholders, and set `RunAtLoad` to `true` only on your local installed copy (`KeepAlive` remains `true`, `BALLAST_MODE=paper`, no secrets).
