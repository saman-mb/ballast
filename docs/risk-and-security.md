# Risk and security

The engine is the authority for limits. Prompts, signal rationale, and `suggested_notional_quote` do not set them.

## Hard-coded ceilings

`RiskLimits::scaffold_defaults` in `engine/src/risk.rs` is the hard-coded ceiling set. `config/risk.example.yaml` and `config/allowlist.example.yaml` are loaded and enforced fail-closed at startup via `load_risk_limits_yaml` and `load_allowlist_yaml` in `engine/src/config.rs`, which reject any configuration that loosens the hard-coded ceilings. `tests/check_schemas.py` checks that the example file still contains these lines, and `scaffold_risk_caps_match_the_documented_defaults` locks the constants.

| Limit | Value | Rule in `assess` |
| --- | --- | --- |
| Max position notional | £500.00, stored as 50000 pence | A larger order notional is `PositionTooLarge`. The exact cap is allowed. |
| Max gross exposure | £1000.00, stored as 100000 pence | Open exposure plus the order notional above the cap is `ExposureTooLarge`. The exact cap is allowed. Addition uses `checked_add`. |
| Daily drawdown | 200 basis points, 2% | A drawdown greater than or equal to the cap is `DailyDrawdown`. |
| Notional | Positive pence | Zero or negative notional is `NonPositiveNotional`. Negative exposure or drawdown is `InvalidSnapshot`. |

`TradingMode::scaffold_default` is paper. `enforce_scaffold_mode` returns `LiveModeDisabled` for live.

## Allowlist

`Allowlist::example_liquid_crypto` is an exact, case-sensitive set:

- BTC/USD
- ETH/USD
- BTC/GBP
- ETH/GBP
- SOL/USD

`config/allowlist.example.yaml` lists those pairs for Kraken and for Coinbase Advanced. `DOGE/USD` and `btc/usd` are rejected. Symbols with whitespace are `InvalidSymbol` before the allowlist check. Non-paper venues are `VenueNotPaper` in this scaffold, so naming Kraken on a signal does not reach an adapter.

## GBP conversion

Exposure and signal sizing are GBP-denominated. Non-GBP-quoted symbols convert through a GBP-per-quote-unit rate loaded from `config/fx.example.yaml` via `load_gbp_fx_yaml` in `engine/src/config.rs` (`GbpFxRates` in `engine/src/fx.rs`). GBP-quoted pairs, symbols missing from the map, and zero or negative configured rates all convert 1:1, never to zero. The rates are reviewed paper-phase placeholders, not market data. The daemon wires these rates into the paper broker and ledger so non-GBP fill notional and fees debit/credit GBP cash at the fill's recorded `gbp_fx_rate` (tagged `paper_fx`); GBP-quoted fills stay 1:1 and tagged `native_gbp`.

## Kill switch

- A daily drawdown at or beyond `max_daily_drawdown_bps` (200 bps = -2%) engages the daily loss halt, blocks new entries, appends an audit event, and auto-resets at the next UTC date boundary. Day P&L is measured from the day's opening equity (the mark at the UTC rollover, or the first equity mark of a fresh account), never from the original funded stake; the day's peak equity starts at that open.
- An engaged switch blocks new entries only. Risk-reducing exits (`ExitLong`, `ReduceLong`) still pass `validate_signal` routing with the paper-venue and allowlist checks intact, and the daemon force-flattens open longs (idempotently, without stacking a second exit) when the switch engages.
- Manual halts and error-streak halts persist across restarts and UTC rollovers.
- Daily profit lock supports Mode 1 (+0.75% / 75 bps day PnL) and Mode 2 (40% giveback from day peak).
- Cost gate rejects new entries unless `expected_move_bps >= 2.5 * round_trip_cost_bps`.

## macOS Keychain

Secret values are not environment-file material. `config/.env.example` records the service name `ballast` and the account labels `kraken-trade-only` and `coinbase-advanced-trade-only`. A later engine phase will read those items with the macOS `security` tool, or an equivalent Keychain API, at the moment of use.

Rules for that later code:

- Read the secret inside the engine process only.
- Do not log it, put it in the audit database, or pass it to `agent/`.
- Do not write it to a plist `EnvironmentVariables` entry. The launchd template sets `BALLAST_MODE` to `paper` and nothing else.

## Trade-only keys

When a live phase is reviewed, the Kraken and Coinbase Advanced keys used by the engine are trade-only. Withdrawals are disabled on the key at the exchange. The `Broker` trait has `name`, `submit`, `cancel`, and `open_orders` only, so the engine has no method that could request a withdrawal even if a key were over-permissioned.

## Sub-account ring fence

Live trading, once it exists, uses a dedicated sub-account whose funding cap is at or below the £1000 gross exposure ceiling. The main account is not the trading account. The scaffold refuses live mode in code, so this ring fence is a precondition for the tiny-cap phase rather than a switch that can be flipped here.
