# Observability and UK CGT records

The audit trail is the operational record and the tax record. `engine/src/audit.rs` holds it in memory. `db/schema.sql` defines the base tables and the ledger applies versioned migrations. `schemas/audit-event.schema.json` is the document shape.

Nothing in the scaffold opens the database or sends an alert. Callers can append to `MemoryAuditLog` and read the events back. `run_scaffold` does not append.

## Tables

| Table | Contents |
| --- | --- |
| `signals` | Received signal id, UTC time, source (`strategy` or `api`), venue, canonical symbol, base and quote assets, side, intent, confidence, horizon, rationale, and the raw JSON. |
| `risk_rejections` | Signal id, UTC time, machine code, and a short detail string. |
| `orders` | Order id, signal id, UTC time, paper or live mode, venue, symbol, assets, side, type, time in force, quantity, limit price, status. |
| `fills` | Fill id, order id, UTC time, base and quote assets, quantity, price, fee amount, fee asset, `gbp_value`, `gbp_fx_rate`, optional `gbp_fx_source`. |
| `kill_switch_events` | Event id, UTC time, engaged flag, reason, and actor. |
| `setup_features` | Entry snapshot id, signal id, account id, symbol, UTC time, `feature_schema_version`, v1 snapshot JSON, optional meta-filter JSON, close time, and realized post-fee `net_pnl_gbp` decimal text. See [`trade-feature-dataset.md`](trade-feature-dataset.md). |

Quantities, prices, fees, and sterling amounts are `TEXT` decimal strings. Timestamps are UTC ISO-8601. Indexes exist on each event time column. Foreign keys tie rejections and orders to signals, and fills to orders.

## Decision journal

Use the **same database** as the process under investigation. This command opens it read-only. Version 9 adds three tables from [decision_evidence.sql](../db/decision_evidence.sql) on normal writable open. Older databases remain readable and report unavailable decision history. Opening one for a report does not migrate it or reconstruct reasons for silent periods.

```sh
ballast-engine decision-report --db "$DB" \
  --from 2026-12-07T00:00:00Z --until 2026-12-14T00:00:00Z
```

* `ledger_all_time` reconciles entry signals, cost and other refusals, paper orders, fills and the first and last marks across the **whole ledger**. These totals include exits in orders and fills and can include additional accounts. The legacy cost refusal may be stored under a generic risk code. A mark is evidence of accounting activity only.
* With both dates set, the report groups closes **after** the first instant and **through** the second. Omit both for all recorded history. Each scheduled close belongs to a single venue, market and interval, even across restarts. An interval without a durable observation is missing. Missing can mean downtime, unavailable market data or lost evidence. It does not establish an empty market or a deliberate strategy choice. The denominator is unknown before instrumented coverage or when the declared schedule is inconsistent.
* `first_missing_close_utc` locates the first missing boundary. `longest_missing_run` gives the first and last missing closes, both inclusive, and the number of consecutive slots. Ties show the earliest gap. This includes missing time at either end of the window. Late and recovered records interrupt a gap even though they cannot trigger entries. Off-grid records do not. Unbounded reports leave both fields null. In a bounded report with null gaps, check `scheduled` and `missing` to distinguish full observation from an unknown schedule. Match gaps to the session stops and service logs before inferring downtime.
* `decision_sessions` records start and optional clean stop, a session ID, starting controls, binary and configuration digests, clock source, validation counters and a fault flag. Reported session counters span the entire session. A null stop alone does not prove that the daemon is running. A test using a simulated event clock is separate from a wall-clock observation.
* `decision_closes` links the scheduled time to the transport receipt, processing and optional evaluation. Queue delay and publication delay refer to the most recent recorded slot. The last actual evaluation can be older. An evaluated slot can still be warming up, have a stale quote or lack a strategy setup. A recovered or late slot is history only. Malformed frames rejected by the adapter before the runtime are visible in transport diagnostics, outside the session counters.
* `decision_evaluations` identifies each control and active strategy, its result and, for proposals, the account-scoped signal and estimated costs when applicable. The report follows linked rejections, orders and fills to their current states. Later fills can update a past proposal's outcome. Protective exits between closes and experimental accounts belong to the ledger. A missing evaluation or an unreconciled action is an evidence failure. Never infer a fill, cost or profit from a candidate.

A journal fault latches for the session. New entries are suspended and pending bids are cancelled. Risk-reducing exits remain available while the accounting transaction is valid. If SQLite rolls back the transaction itself, the process fails before further paper writes. Check the health response and logs as well as the database. Storage failure can prevent a fault from recording itself.

### From closes to actual entries

For one control, match its `strategies` row to the same venue, symbol and interval in `intervals`. Start with scheduled, missing and evaluated closes. A history repair can fill a gap in the record without creating a decision. Off-grid records cannot satisfy the schedule. Do not sum the same scheduled close across accounts.

The strategy’s `entry_checks` counts only evaluations on UTC boundaries for that interval. Compare the following counts with `outcomes`, which retains all recorded evaluations, including off-grid ones.

* `with_fresh_quote` counts checks with a fresh price that reached regime selection, no setup, an invalid size, an unavailable conversion rate or an entry proposal. Warm-up, position management, pending orders and checks for another interval are excluded. A quote alone cannot establish executable depth.
* `proposals` counts actual entry intents, including those without fresh pricing. `priced_proposals` is the subset with a fresh quote. Either can be zero while prices and model output keep changing.
* `cost_refusals`, `other_refusals`, `ordered` and `unreconciled` partition those proposals. A missing or contradictory link stays unreconciled. `filled` counts ordered entry proposals with at least one fill. Partial fills count once here. The separate `fill_events` includes individual fills and exits.

These links follow orders originating at those closes. A fill or rejection can arrive later than the selected close window. Reproduce a historical review from the same frozen snapshot. For the price and coverage caveats see the [paper runbook](paper-soak-runbook.md).

### Replaying an interrupted paper session

The engine checkpoints each observed price time in `paper_price_clock`. A restored price can value inventory provisionally. It cannot establish fresh coverage until the engine observes a newer price. Older ledgers use the last position update as a lower bound where available. The two accounts sharing printed volume also share a per-symbol restart cutoff. Experimental accounts cannot consume a control account's volume.

A late trade can still supply volume to an earlier resting bid if a newer ticker arrived first. Only a current price can trigger a new protective order. Public decisions use processing time, and replay time advances only on accepted events. Old replay candles warm indicators without updating the valuation or creating orders. This protects order chronology. It cannot reconstruct market depth or trading opportunities lost while the program was stopped.

## Reading the operator display

A healthy feed, an advancing strategy and a profitable account are separate questions. In an instrumented session, `/health` returns `session_id`, `kill_switch_engaged`, `feed_stale`, `journal_fault` and `decision_intervals`. Feed status is unknown until observed. A journal problem can make the overall status stale while the feed remains connected. Each interval reports history depth, history close, last evaluated close, regime and latest control outcome where known. A later recovery can advance history without advancing the evaluation. Outcomes in the display describe the evaluation at that point in time. Use the report to reconcile fills and final order status.

## Alerting hooks

The intended hooks, once a writer exists, are new rows of three kinds:

- a fill
- a risk rejection or engine error
- a kill-switch transition

A notifier would read those rows and page the operator. It is not implemented. The in-memory variants `AuditEvent::Fill`, `AuditEvent::RiskRejection`, and `AuditEvent::KillSwitch` are the stand-in so the payload is fixed before the transport is.

Logs from a future launchd job go to `~/Library/Logs/ballast/`, outside the repository. `*.log` and `logs/` are gitignored.

## Daily Consistency Report & Health Endpoint

- Structured JSON logs include a `trace_id` for a processing step. Use persisted signal and order IDs to join decisions and later fills.
- Localhost-only health endpoint (`/health`, `/metrics`) refuses non-loopback bind addresses.
- UTC-daily consistency reports are emitted in JSON and Markdown (including both UTC and `Europe/London` civil dates).
- Per-account report fields include `net_pnl_after_fees_gbp`, `estimated_api_cost_gbp`, and `net_pnl_after_api_cost_gbp` as decimal text; flat days remain counted separately.

## UK CGT export

This is a record layout, not tax advice. UK individuals can owe capital gains tax on cryptoasset disposals. HMRC applies the share matching rules to cryptoassets: same-day acquisitions, the 30-day rule, and the Section 104 pool. Computing those pools needs each acquisition and disposal with a time, an asset, a quantity, proceeds, and costs.

The fill row is aimed at that export:

- `filled_at_utc` orders same-day and 30-day matching. Store UTC, and convert to UK local time in the export, so a late-evening UTC fill lands on the correct UK date.
- `base_asset` is the asset being acquired or disposed of. `quote_asset` is what it was priced in.
- `quantity` and `price` reconstruct the consideration in the quote asset.
- `gbp_value` is the sterling value of that consideration. `gbp_fx_rate` is the sterling value of one quote-asset unit, and `gbp_fx_source` names the rate source. For a GBP quote, the rate is `1`. A later export can check `gbp_value` against quantity × price × `gbp_fx_rate`.
- `fee_amount` and `fee_asset` keep the fee off to the side so allowable costs can include it, in sterling once the fee asset is converted.

The export itself is a later tool over `fills`. The scaffold's job is to make a fill that lacks a sterling value invalid in `schemas/audit-event.schema.json`, which the schema check covers.
