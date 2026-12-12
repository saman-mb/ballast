# Risk and security

The engine is the authority for limits. Prompts, signal rationale, and `suggested_notional_quote` do not set them.

## Hard-coded ceilings

`RiskLimits::scaffold_defaults` in `engine/src/risk.rs` is the enforced set. `config/risk.example.yaml` repeats the same numbers for operators. The YAML loader is not implemented, so a drift between the file and the constants would not change runtime behavior. `tests/check_schemas.py` checks that the example file still contains these lines, and `scaffold_risk_caps_match_the_documented_defaults` locks the constants.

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

## Kill switch

The switch starts engaged, with the reason `scaffold default: trading disabled until an operator clears the kill switch`. Empty reasons are rejected. While it is engaged, signal validation fails before venue and allowlist checks. The daily-drawdown result is a separate `RiskReject` today. Wiring that result into an automatic engage is a paper-engine task, described in `docs/architecture.md`.

## macOS Keychain

Secret values are not environment-file material. `config/.env.example` records the service name `ballast` and the account labels `kraken-trade-only` and `coinbase-advanced-trade-only`. A later engine phase will read those items with the macOS `security` tool, or an equivalent Keychain API, at the moment of use.

Rules for that later code:

- Read the secret inside the engine process only.
- Do not log it, put it in the audit database, or pass it to `agent/`.
- Do not write it to a plist `EnvironmentVariables` entry. The launchd template sets `BALLAST_MODE` to `paper` and nothing else.

## Trade-only keys

When a live phase is reviewed, the Kraken and Coinbase Advanced keys used by the engine are trade-only. Withdrawals are disabled on the key at the exchange. The `Broker` trait has `name` and `submit` only, so the engine has no method that could request a withdrawal even if a key were over-permissioned.

## Sub-account ring fence

Live trading, once it exists, uses a dedicated sub-account whose funding cap is at or below the £1000 gross exposure ceiling. The main account is not the trading account. The scaffold refuses live mode in code, so this ring fence is a precondition for the tiny-cap phase rather than a switch that can be flipped here.
