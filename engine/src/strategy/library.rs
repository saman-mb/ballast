//! Built-in Strategy Library, plain-English operator explanations, and
//! strategy factory for live hot-swapping across account slots.

use crate::broker::OrderType;
use crate::domain::{Symbol, UtcTimestamp};
use crate::fx::GbpFxRates;
use crate::regime::Regime;
use crate::signal::Side;
use crate::strategy::ema_momentum::{EmaMomentumConfig, EmaMomentumStrategy};
use crate::strategy::range_mean_reversion::{RangeMeanReversionConfig, RangeMeanReversionStrategy};
use crate::strategy::trend_breakout::{TrendBreakoutConfig, TrendBreakoutStrategy};
use crate::strategy::volatility_squeeze::{VolatilitySqueezeConfig, VolatilitySqueezeStrategy};
use crate::strategy::{ClosedCandle, Intent, IntentKind, Strategy, SymbolTradeState};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

pub const ASSIGNABLE_ACCOUNTS: [&str; 2] = ["strategy_a", "strategy_b"];

/// Plain-English specification of a built-in strategy exposed over `/telemetry`
/// and rendered inside `ballast-tui`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StrategySpec {
    pub id: String,
    pub name: String,
    pub tagline: String,
    pub timeframe: String,
    pub regime_requirement: String,
    pub order_style: String,
    pub how_it_works: String,
    pub entry_rules: String,
    pub exit_rules: String,
    pub warmup_bars: String,
    pub parameters_summary: String,
}

/// Paused / Off strategy: never opens new positions, while still protecting any
/// inherited open long with a 3% hard stop.
#[derive(Debug, Clone, Default)]
pub struct PausedStrategy {
    states: HashMap<Symbol, SymbolTradeState>,
    seq: u64,
}

impl PausedStrategy {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

impl Strategy for PausedStrategy {
    fn id(&self) -> &'static str {
        "paused"
    }

    fn parameters_summary(&self) -> String {
        "entries=off protective_hard_stop=3%".to_owned()
    }

    fn evaluate_close(
        &mut self,
        candle: &ClosedCandle,
        regime: Regime,
        position_qty: Decimal,
        account_equity_gbp: Decimal,
    ) -> Result<Intent, super::NoIntent> {
        self.on_closed_candle(candle, regime, position_qty, account_equity_gbp)
            .ok_or(super::NoIntent::Paused)
    }

    fn on_closed_candle(
        &mut self,
        candle: &ClosedCandle,
        _regime: Regime,
        position_qty: Decimal,
        _account_equity_gbp: Decimal,
    ) -> Option<Intent> {
        if position_qty <= Decimal::ZERO {
            return None;
        }
        let state = self.states.entry(candle.symbol.clone()).or_default();
        if state.pending_exit {
            return None;
        }
        let hard_stop = state
            .entry_price
            .map(|e| e * (Decimal::ONE - Decimal::new(3, 2)));
        if hard_stop.is_some_and(|stop| candle.close <= stop) {
            self.seq += 1;
            state.pending_exit = true;
            return Some(Intent {
                intent_id: format!("paused-exit-{}", self.seq),
                symbol: candle.symbol.clone(),
                kind: IntentKind::ExitLong,
                order_type: OrderType::Market,
                limit_price: None,
                post_only: false,
                quantity: position_qty,
                expected_move_bps: 0,
                candle_close_utc: candle.close_time,
            });
        }
        None
    }

    fn on_fill(&mut self, symbol: &Symbol, side: Side, fill_price: Decimal, position_qty: Decimal) {
        let state = self.states.entry(symbol.clone()).or_default();
        match side {
            Side::Buy => {
                state.pending_entry = false;
                if state.entry_price.is_none() {
                    state.entry_price = Some(fill_price);
                    state.peak_since_entry = Some(fill_price);
                    state.bars_held = 0;
                }
            }
            Side::Sell if position_qty <= Decimal::ZERO => {
                state.pending_exit = false;
                state.entry_price = None;
                state.peak_since_entry = None;
                state.bars_held = 0;
            }
            Side::Sell => {
                state.pending_exit = false;
            }
        }
    }

    fn on_reject(&mut self, symbol: &Symbol, kind: IntentKind) {
        let state = self.states.entry(symbol.clone()).or_default();
        match kind {
            IntentKind::EnterLong => state.pending_entry = false,
            IntentKind::ExitLong | IntentKind::ReduceLong => state.pending_exit = false,
        }
    }

    fn on_cancel(&mut self, symbol: &Symbol, kind: IntentKind) {
        let state = self.states.entry(symbol.clone()).or_default();
        match kind {
            IntentKind::EnterLong => state.pending_entry = false,
            IntentKind::ExitLong | IntentKind::ReduceLong => state.pending_exit = false,
        }
    }

    fn on_tick(
        &mut self,
        symbol: &Symbol,
        last_price: Decimal,
        position_qty: Decimal,
        timestamp: UtcTimestamp,
    ) -> Option<Intent> {
        if position_qty <= Decimal::ZERO {
            return None;
        }
        let state = self.states.get(symbol)?;
        if state.pending_exit {
            return None;
        }
        let entry_price = state.entry_price?;
        let hard_stop = entry_price * (Decimal::ONE - Decimal::new(3, 2));
        if last_price > hard_stop {
            return None;
        }
        self.seq += 1;
        self.states.entry(symbol.clone()).or_default().pending_exit = true;
        Some(Intent {
            intent_id: format!("paused-tick-exit-{}", self.seq),
            symbol: symbol.clone(),
            kind: IntentKind::ExitLong,
            order_type: OrderType::Market,
            limit_price: None,
            post_only: false,
            quantity: position_qty,
            expected_move_bps: 0,
            candle_close_utc: timestamp,
        })
    }

    fn has_pending_exit(&self, symbol: &Symbol) -> bool {
        self.states
            .get(symbol)
            .is_some_and(|state| state.pending_exit)
    }

    fn on_force_exit(&mut self, symbol: &Symbol) {
        self.states.entry(symbol.clone()).or_default().pending_exit = true;
    }

    fn symbol_states(&self) -> Vec<(Symbol, SymbolTradeState)> {
        self.states
            .iter()
            .map(|(symbol, state)| (symbol.clone(), state.clone()))
            .collect()
    }

    fn rehydrate_symbol_states(&mut self, states: Vec<(Symbol, SymbolTradeState)>) {
        for (symbol, state) in states {
            self.states.insert(symbol, state);
        }
    }

    fn seed_seq(&mut self, next_seq: u64) {
        self.seq = self.seq.max(next_seq);
    }
}

/// Canonical catalog of all built-in strategies with plain-English operator docs.
#[must_use]
pub fn strategy_catalog() -> Vec<StrategySpec> {
    vec![
        StrategySpec {
            id: "trend_breakout".to_owned(),
            name: "Trend Breakout".to_owned(),
            tagline: "Rides sustained 1h/4h breakouts when ADX confirms a real trend.".to_owned(),
            timeframe: "1h / 4h".to_owned(),
            regime_requirement: "Trend".to_owned(),
            order_style: "Maker post-only limit at close".to_owned(),
            how_it_works: "Waits patiently on hourly candles for price to break above its 20-bar or 40-bar Donchian high while ADX >= 25 confirms trend strength. Sizes positions by ATR volatility (1% equity risk, capped at £500).".to_owned(),
            entry_rules: "Buys when regime is Trend, ADX(14) >= 25, and an H1/H4 candle closes above the prior 20-bar or 40-bar high.".to_owned(),
            exit_rules: "Market exit on 2x ATR trailing stop, 3% hard stop (also watched intra-bar on ticks), or 24-bar time stop.".to_owned(),
            warmup_bars: "21 H1/H4 bars for the fast channel, 41 for both".to_owned(),
            parameters_summary: TrendBreakoutStrategy::default().parameters_summary(),
        },
        StrategySpec {
            id: "range_mean_reversion".to_owned(),
            name: "Range Mean Reversion".to_owned(),
            tagline: "Buys sharp 5m/15m oversold dips inside sideways markets.".to_owned(),
            timeframe: "5m / 15m".to_owned(),
            regime_requirement: "Range".to_owned(),
            order_style: "Maker post-only limit (no taker fallback)".to_owned(),
            how_it_works: "Designed for calm, sideways markets where extremes snap back toward the average. Looks for stretched downside moves on 5-minute candles and places a passive maker bid expecting a bounce to the middle band.".to_owned(),
            entry_rules: "Buys when regime is Range, RSI(14) < 30, and price is at/below the lower Bollinger Band (20, 2) or z-score < -2.".to_owned(),
            exit_rules: "Market exit when price reverts to the Bollinger midline, hits the 2% hard stop (intra-bar), or reaches 18 bars held.".to_owned(),
            warmup_bars: "20 M5 bars".to_owned(),
            parameters_summary: RangeMeanReversionStrategy::default().parameters_summary(),
        },
        StrategySpec {
            id: "ema_momentum".to_owned(),
            name: "EMA Momentum".to_owned(),
            tagline: "Catches fast 5m/15m trend waves on a 9/21 EMA cross.".to_owned(),
            timeframe: "5m / 15m".to_owned(),
            regime_requirement: "Trend".to_owned(),
            order_style: "Maker post-only limit at close".to_owned(),
            how_it_works: "More active than 1h Trend Breakout: tracks the 9-bar and 21-bar exponential moving averages on 5-minute candles and enters when short-term momentum crosses above the slower trend without being overbought.".to_owned(),
            entry_rules: "Buys when regime is Trend, EMA(9) crosses above EMA(21), and RSI(14) is between 50 and 70.".to_owned(),
            exit_rules: "Market exit on 2x ATR trailing stop, 2% hard stop (intra-bar), bearish EMA(9) < EMA(21) cross, or 18 bars held.".to_owned(),
            warmup_bars: "22 M5 bars".to_owned(),
            parameters_summary: EmaMomentumStrategy::default().parameters_summary(),
        },
        StrategySpec {
            id: "volatility_squeeze".to_owned(),
            name: "Volatility Squeeze".to_owned(),
            tagline: "Buys explosive breakouts right after quiet Bollinger compression.".to_owned(),
            timeframe: "5m / 15m".to_owned(),
            regime_requirement: "Trend or Range".to_owned(),
            order_style: "Maker post-only limit at close".to_owned(),
            how_it_works: "Spots periods when Bollinger Bands pinch tight (bandwidth <= 1.2%), signaling coiling energy, then enters when a candle expands and closes cleanly above the upper band with bullish RSI.".to_owned(),
            entry_rules: "Buys in Trend or Range when prior Bollinger bandwidth <= 1.2%, close > upper band, and RSI(14) >= 55.".to_owned(),
            exit_rules: "Market exit on 2x ATR trailing stop, 2.5% hard stop (intra-bar), close below Bollinger midline, or 20 bars held.".to_owned(),
            warmup_bars: "21 M5 bars".to_owned(),
            parameters_summary: VolatilitySqueezeStrategy::default().parameters_summary(),
        },
        StrategySpec {
            id: "paused".to_owned(),
            name: "Paused (Off)".to_owned(),
            tagline: "Stops new entries on this slot while keeping protective stops active.".to_owned(),
            timeframe: "All".to_owned(),
            regime_requirement: "None (idle)".to_owned(),
            order_style: "No new entries".to_owned(),
            how_it_works: "Parks the account slot safely in cash. No new buy orders will be emitted, while any existing open position keeps a 3% protective hard stop and remains manageable by the kill switch.".to_owned(),
            entry_rules: "Never opens new positions.".to_owned(),
            exit_rules: "Market exit if an inherited open position breaches a 3% hard stop.".to_owned(),
            warmup_bars: "0 bars".to_owned(),
            parameters_summary: PausedStrategy::new().parameters_summary(),
        },
    ]
}

/// Normalize legacy or alias strategy IDs to their canonical library ID.
#[must_use]
pub fn normalize_strategy_id(raw: &str) -> Option<&'static str> {
    match raw.trim() {
        "trend_breakout" | "strategy_a" | "strategy_a_trend_breakout" => Some("trend_breakout"),
        "range_mean_reversion" | "strategy_b" | "strategy_b_range_mean_reversion" => {
            Some("range_mean_reversion")
        }
        "ema_momentum" => Some("ema_momentum"),
        "volatility_squeeze" => Some("volatility_squeeze"),
        "paused" | "off" | "none" => Some("paused"),
        _ => None,
    }
}

/// Default canonical strategy ID for an account slot.
#[must_use]
pub fn default_strategy_for_account(account_id: &str) -> &'static str {
    match account_id {
        "strategy_b" | "strategy_b_shadow" => "range_mean_reversion",
        _ => "trend_breakout",
    }
}

/// Look up a `StrategySpec` by canonical ID or legacy alias.
#[must_use]
pub fn resolve_strategy_spec(raw: &str) -> Option<StrategySpec> {
    let canonical = normalize_strategy_id(raw)?;
    strategy_catalog().into_iter().find(|s| s.id == canonical)
}

/// Instantiate a boxed [`Strategy`] from a canonical ID or legacy alias.
pub fn build_strategy(raw: &str, fx: GbpFxRates) -> Result<Box<dyn Strategy>, String> {
    let canonical = normalize_strategy_id(raw)
        .ok_or_else(|| format!("unknown strategy {raw:?}; run `ballast-engine strategies`"))?;
    Ok(match canonical {
        "trend_breakout" => Box::new(TrendBreakoutStrategy::new_with_fx(
            TrendBreakoutConfig::default(),
            fx,
        )),
        "range_mean_reversion" => Box::new(RangeMeanReversionStrategy::new_with_fx(
            RangeMeanReversionConfig::default(),
            fx,
        )),
        "ema_momentum" => Box::new(EmaMomentumStrategy::new_with_fx(
            EmaMomentumConfig::default(),
            fx,
        )),
        "volatility_squeeze" => Box::new(VolatilitySqueezeStrategy::new_with_fx(
            VolatilitySqueezeConfig::default(),
            fx,
        )),
        "paused" => Box::new(PausedStrategy::new()),
        other => return Err(format!("unhandled strategy {other:?}")),
    })
}
