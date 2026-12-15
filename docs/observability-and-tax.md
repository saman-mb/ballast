# Observability and UK CGT records

The audit trail is the operational record and the tax record. `engine/src/audit.rs` holds it in memory. `db/schema.sql` is the SQLite shape the engine opens and migrates. `schemas/audit-event.schema.json` is the document shape.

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

## Alerting hooks

The intended hooks, once a writer exists, are new rows of three kinds:

- a fill
- a risk rejection or engine error
- a kill-switch transition

A notifier would read those rows and page the operator. It is not implemented. The in-memory variants `AuditEvent::Fill`, `AuditEvent::RiskRejection`, and `AuditEvent::KillSwitch` are the stand-in so the payload is fixed before the transport is.

Logs from a future launchd job go to `~/Library/Logs/ballast/`, outside the repository. `*.log` and `logs/` are gitignored.

## Daily Consistency Report & Health Endpoint

- Structured JSON logs include a `trace_id` linking market event, intent, risk decision, and paper fill.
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
