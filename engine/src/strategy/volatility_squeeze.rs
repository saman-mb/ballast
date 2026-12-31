//! Volatility Squeeze strategy (5m/15m, long-only).
//!
//! Watches for Bollinger Band compression (`(upper - lower) / mid <= 1.2%`)
//! followed by an expansion close strictly above the upper Bollinger Band with
//! RSI(14) >= 55. Runs in `Regime::Trend` or `Regime::Range` with maker limit
//! entries and ATR trailing + 2.5% hard + mid-band + 20-bar time exits.

use crate::broker::OrderType;
use crate::domain::{CandleInterval, Symbol, UtcTimestamp};
use crate::fx::GbpFxRates;
use crate::indicators::{atr, bollinger, bps_between, push_capped, rsi, OhlcBar};
use crate::regime::Regime;
use crate::signal::Side;
use crate::strategy::{ClosedCandle, Intent, IntentKind, Strategy, SymbolTradeState};
use rust_decimal::Decimal;
use std::collections::HashMap;

#[derive(Debug, Clone)]
pub struct VolatilitySqueezeConfig {
    pub bb_period: usize,
    pub bb_std: Decimal,
    pub max_bandwidth_pct: Decimal,
    pub rsi_period: usize,
    pub rsi_min: Decimal,
    pub atr_period: usize,
    pub atr_trail_mult: Decimal,
    pub hard_stop_pct: Decimal,
    pub max_hold_bars: usize,
    pub max_position_gbp: Decimal,
}

impl Default for VolatilitySqueezeConfig {
    fn default() -> Self {
        Self {
            bb_period: 20,
            bb_std: Decimal::TWO,
            max_bandwidth_pct: Decimal::new(12, 3), // 0.012 = 1.2%
            rsi_period: 14,
            rsi_min: Decimal::new(55, 0),
            atr_period: 14,
            atr_trail_mult: Decimal::TWO,
            hard_stop_pct: Decimal::new(25, 3), // 0.025 = 2.5%
            max_hold_bars: 20,
            max_position_gbp: Decimal::new(
                crate::risk::RiskLimits::scaffold_defaults().max_position_notional_gbp_pence,
                2,
            ),
        }
    }
}

#[derive(Debug, Clone)]
pub struct VolatilitySqueezeStrategy {
    pub config: VolatilitySqueezeConfig,
    pub fx: GbpFxRates,
    histories: HashMap<(Symbol, CandleInterval), Vec<OhlcBar>>,
    states: HashMap<Symbol, SymbolTradeState>,
    trailing_stops: HashMap<Symbol, Decimal>,
    seq: u64,
}

impl Default for VolatilitySqueezeStrategy {
    fn default() -> Self {
        Self::new(VolatilitySqueezeConfig::default())
    }
}

impl VolatilitySqueezeStrategy {
    #[must_use]
    pub fn new(config: VolatilitySqueezeConfig) -> Self {
        Self::new_with_fx(config, GbpFxRates::new())
    }

    #[must_use]
    pub fn new_with_fx(config: VolatilitySqueezeConfig, fx: GbpFxRates) -> Self {
        Self {
            config,
            fx,
            histories: HashMap::new(),
            states: HashMap::new(),
            trailing_stops: HashMap::new(),
            seq: 0,
        }
    }
}

impl Strategy for VolatilitySqueezeStrategy {
    fn id(&self) -> &'static str {
        "volatility_squeeze"
    }

    fn parameters_summary(&self) -> String {
        format!(
            "bb=({},{}) bw<={} rsi>={} atr_trail={}x hard_stop=2.5% max_hold={}",
            self.config.bb_period,
            self.config.bb_std,
            self.config.max_bandwidth_pct,
            self.config.rsi_min,
            self.config.atr_trail_mult,
            self.config.max_hold_bars
        )
    }

    fn reset_history(&mut self, symbol: &Symbol, interval: CandleInterval) {
        self.histories.remove(&(symbol.clone(), interval));
    }
    fn trailing_stop(&self, symbol: &Symbol) -> Option<Decimal> {
        self.trailing_stops.get(symbol).copied()
    }
    fn restore_trailing_stop(&mut self, symbol: Symbol, stop: Decimal) {
        self.trailing_stops.insert(symbol, stop);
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
                self.trailing_stops.remove(symbol);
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

    fn warmup_candle(&mut self, candle: &ClosedCandle) {
        if matches!(candle.interval, CandleInterval::M5 | CandleInterval::M15) {
            let history = self
                .histories
                .entry((candle.symbol.clone(), candle.interval))
                .or_default();
            push_capped(history, candle.as_bar());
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
        let hard_stop = entry_price * (Decimal::ONE - self.config.hard_stop_pct);
        let trailing_stop = self.trailing_stops.get(symbol).copied();
        let stop_hit =
            last_price <= hard_stop || trailing_stop.is_some_and(|stop| last_price <= stop);
        if !stop_hit {
            return None;
        }
        self.seq += 1;
        self.states.entry(symbol.clone()).or_default().pending_exit = true;
        Some(Intent {
            intent_id: format!("sqz-tick-exit-{}", self.seq),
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

    fn on_closed_candle(
        &mut self,
        candle: &ClosedCandle,
        regime: Regime,
        position_qty: Decimal,
        account_equity_gbp: Decimal,
    ) -> Option<Intent> {
        self.evaluate_close(candle, regime, position_qty, account_equity_gbp)
            .ok()
    }

    fn evaluate_close(
        &mut self,
        candle: &ClosedCandle,
        regime: Regime,
        position_qty: Decimal,
        account_equity_gbp: Decimal,
    ) -> Result<Intent, super::NoIntent> {
        use super::NoIntent;

        if !matches!(candle.interval, CandleInterval::M5 | CandleInterval::M15) {
            return Err(NoIntent::OtherInterval);
        }
        let history = self
            .histories
            .entry((candle.symbol.clone(), candle.interval))
            .or_default();
        let prev_closes: Vec<Decimal> = history.iter().map(|b| b.close).collect();
        let prev_bb = bollinger(&prev_closes, self.config.bb_period, self.config.bb_std);

        push_capped(history, candle.as_bar());
        let closes: Vec<Decimal> = history.iter().map(|b| b.close).collect();
        let cur_bb = bollinger(&closes, self.config.bb_period, self.config.bb_std);
        let cur_atr = atr(history, self.config.atr_period);

        let state = self.states.entry(candle.symbol.clone()).or_default();
        if position_qty > Decimal::ZERO {
            state.bars_held += 1;
            let peak = state
                .peak_since_entry
                .map_or(candle.high, |p| p.max(candle.high));
            state.peak_since_entry = Some(peak);

            let trailing_stop = if let Some(atr_v) = cur_atr {
                let stop = peak - (self.config.atr_trail_mult * atr_v);
                let stop = self
                    .trailing_stops
                    .get(&candle.symbol)
                    .copied()
                    .map_or(stop, |old| old.max(stop));
                self.trailing_stops.insert(candle.symbol.clone(), stop);
                Some(stop)
            } else {
                self.trailing_stops.get(&candle.symbol).copied()
            };
            let hard_stop = state
                .entry_price
                .map(|e| e * (Decimal::ONE - self.config.hard_stop_pct));
            let below_mid = cur_bb.is_some_and(|b| candle.close < b.mid);

            if !state.pending_exit
                && (trailing_stop.is_some_and(|stop| candle.close <= stop)
                    || hard_stop.is_some_and(|stop| candle.close <= stop)
                    || below_mid
                    || state.bars_held >= self.config.max_hold_bars)
            {
                self.seq += 1;
                state.pending_exit = true;
                return Ok(Intent {
                    intent_id: format!("sqz-exit-{}", self.seq),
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
            return Err(NoIntent::ManagingPosition);
        }

        if state.pending_entry {
            return Err(NoIntent::PendingEntry);
        }
        if !matches!(regime, Regime::Trend | Regime::Range) {
            return Err(NoIntent::RegimeExcluded);
        }
        if candle.close <= Decimal::ZERO {
            return Err(NoIntent::NoSetup);
        }

        let (Some(p_bb), Some(c_bb)) = (prev_bb, cur_bb) else {
            return Err(NoIntent::WarmingUp);
        };
        if p_bb.mid <= Decimal::ZERO {
            return Err(NoIntent::NoSetup);
        }
        let prev_bw = (p_bb.upper - p_bb.lower) / p_bb.mid;
        if prev_bw > self.config.max_bandwidth_pct || candle.close <= c_bb.upper {
            return Err(NoIntent::NoSetup);
        }

        let cur_rsi = rsi(&closes, self.config.rsi_period).ok_or(NoIntent::WarmingUp)?;
        if cur_rsi < self.config.rsi_min {
            return Err(NoIntent::NoSetup);
        }

        let expected_move_bps = cur_atr
            .and_then(|a| bps_between(candle.close, candle.close + a * Decimal::TWO))
            .unwrap_or(90)
            .max(1);

        let fx_rate = self
            .fx
            .rate(&candle.symbol)
            .ok_or(NoIntent::UnavailableFx)?;
        let risk_budget = crate::risk::entry_budget(account_equity_gbp);
        let raw_qty = match cur_atr {
            Some(a) if a > Decimal::ZERO => {
                risk_budget / (a.max(candle.close * self.config.hard_stop_pct) * fx_rate)
            }
            _ => return Err(NoIntent::WarmingUp),
        };
        let max_qty = self.config.max_position_gbp / (candle.close * fx_rate);
        let qty = raw_qty
            .min(max_qty)
            .round_dp_with_strategy(6, rust_decimal::RoundingStrategy::ToZero);
        if qty <= Decimal::ZERO {
            return Err(NoIntent::InvalidSize);
        }

        self.seq += 1;
        state.pending_entry = true;
        Ok(Intent {
            intent_id: format!("sqz-ent-{}", self.seq),
            symbol: candle.symbol.clone(),
            kind: IntentKind::EnterLong,
            order_type: OrderType::Limit,
            limit_price: Some(candle.close),
            post_only: true,
            quantity: qty,
            expected_move_bps,
            candle_close_utc: candle.close_time,
        })
    }
}
