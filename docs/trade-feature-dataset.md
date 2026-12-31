# Trade-Feature Snapshots and Dataset Export

The engine records one versioned feature snapshot when an entry order is
accepted, in the same SQLite transaction as the order. When a later sell fill
flattens that position, the ledger joins the snapshot to realized PnL net of
fees. `ballast-engine export-dataset` reads the ledger read-only and writes
those closed trades as JSONL for a local model or tabular classifier.

The snapshot is produced by the deterministic engine. The agent layer does not
read the ledger and does not import a broker or exchange client.

## Missing spreads

A fresh spread is required for new entries and for version 1 replay features. A quote timestamped after its local receipt cannot become eligible just by waiting in a queue. A fresh, in-sequence update can restore pricing. Unpriced history cannot classify the market as illiquid or clear an existing illiquidity hold.

Replay still processes unpriced exits and records entry rejections. It omits feature rows when the quoted spread is unavailable. Use the order and audit identities to reconcile events. A position in the feature array is not an order identifier.

## Snapshot schema version 1

Each row in `setup_features` has `feature_schema_version = 1`. Decimal values
are stored as decimal text; basis points are integers. Binary floats are not
used on the snapshot, close join, or export paths.

| Field | Type | Meaning |
| --- | --- | --- |
| `feature_schema_version` | integer | Schema version, currently `1`. |
| `symbol` | string | Canonical pair, e.g. `BTC/GBP`. |
| `regime` | string | `trend`, `range`, `chaos`, `illiquid`, or `stale`. |
| `strategy_id` | string | Strategy identifier that emitted the entry intent. |
| `candle_close_utc` | UTC timestamp | UTC time of day of the closed candle that triggered entry. |
| `spread_bps` | decimal text | Quoted spread in basis points at decision time. |
| `expected_move_bps` | integer | Expected edge in basis points carried by the intent. |
| `round_trip_cost_bps` | integer | Round-trip cost in basis points the cost gate compared against the edge. |
| `day_pnl_bps` | integer | Account day PnL in basis points at decision time. |
| `open_positions` | integer | Whether the strategy account already held a position (`0` or `1`). |
| `indicators` | object | Decimal-text indicator values listed below. |
| `fee_tier` | decimal-text string | Fee schedule applied to the entry, formatted `maker_bps=<value>;taker_bps=<value>;slippage_bps=<value>`. |

### Indicator fields

All indicator values are decimal text in the `indicators` object:

| Field | Indicator | Period / parameters |
| --- | --- | --- |
| `donchian_upper`, `donchian_lower`, `donchian_mid` | Donchian channel | 20 bars |
| `adx` | ADX | 14 bars |
| `bollinger_upper`, `bollinger_mid`, `bollinger_lower`, `bollinger_std_dev` | Bollinger Bands | 20 bars, 2 standard deviations |
| `atr` | ATR | 14 bars |
| `rsi` | RSI | 14 bars |
| `z_score` | Z-score of close vs Bollinger mean | 20 bars |

Series still warming up serialize as `0` so every v1 snapshot carries the full
indicator set.

## Close-time PnL join

An entry snapshot remains in `setup_features` without `closed_at_utc` or
`net_pnl_gbp` while the position is open. When a sell fill brings the account's
position for that symbol to zero, the ledger computes realized PnL net of fees
from the fills of that round trip and stores it as decimal text in
`net_pnl_gbp`:

- entry cost = buy `gbp_value` + buy fee in GBP
- exit proceeds = sell `gbp_value` - sell fee in GBP
- `net_pnl_gbp` = exit proceeds - entry cost

Fees are converted to GBP using `fee_amount`, `fee_asset`, `quote_asset`,
`gbp_fx_rate`, and (when a fee is in the base asset) the fill price. Open
entries never appear in the trainable export.

## Export command

```sh
ballast-engine export-dataset \
  --db data/ballast.sqlite \
  --out data/dataset.jsonl \
  [--account strategy_a]
```

`--account` optionally filters to one strategy account. Each output line is one
closed trade object: the v1 snapshot fields above plus:

| Field | Type | Meaning |
| --- | --- | --- |
| `feature_id` | string | Snapshot row id. |
| `signal_id` | string | Entry intent/signal id. |
| `account_id` | string | Strategy account id. |
| `closed_at_utc` | UTC timestamp | UTC time of the closing sell fill. |
| `net_pnl_gbp` | decimal text | Realized PnL net of entry and exit fees, in GBP. |

The exporter opens the database with SQLite read-only flags and
`PRAGMA query_only = ON`. It does not migrate or write the database, open a
network socket, call a model, submit orders, or download model weights. A
database newer than the binary's schema version is refused.

`schemas/dataset-export-v1.schema.json` defines the JSONL object. The schema
check validates a fixture and rejects binary floats; decimal fields must be
JSON strings and basis-point fields must be integers.

UK CGT fill record fields stay documented in
[`observability-and-tax.md`](observability-and-tax.md); this dataset is
training input, not tax advice.
