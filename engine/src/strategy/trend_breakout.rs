//! Strategy A: Trend breakout ensemble (1h/4h).
//!
//! Multi-lookback Donchian breakout with ADX filter, ATR volatility-targeted
//! sizing capped by `RiskLimits`, maker-biased limit entry (with cost-gated
//! taker fallback), and trailing ATR + hard + time stops. Runs in `Regime::Trend` only.

use crate::broker::OrderType;
use crate::domain::{CandleInterval, Symbol, UtcTimestamp};
use crate::fx::GbpFxRates;
use crate::indicators::{adx, atr, bps_between, donchian, push_capped, OhlcBar};
use crate::regime::Regime;
use crate::signal::Side;
use crate::strategy::{ClosedCandle, Intent, IntentKind, Strategy, SymbolTradeState};
use rust_decimal::Decimal;
use std::collections::HashMap;

#[derive(Debug, Clone)]
pub struct TrendBreakoutConfig {
    pub fast_lookback: usize,
    pub slow_lookback: usize,
    pub adx_period: usize,
    pub adx_min: Decimal,
    pub atr_period: usize,
    pub atr_trail_mult: Decimal,
    pub hard_stop_pct: Decimal,
    pub max_hold_bars: usize,
    pub taker_fallback_allowed: bool,
    pub max_position_gbp: Decimal,
}

impl Default for TrendBreakoutConfig {
    fn default() -> Self {
        Self {
            fast_lookback: 20,
            slow_lookback: 40,
            adx_period: 14,
            adx_min: Decimal::new(25, 0),
            atr_period: 14,
            atr_trail_mult: Decimal::TWO,
            hard_stop_pct: Decimal::new(3, 2), // 3%
            max_hold_bars: 24,
            taker_fallback_allowed: false,
            max_position_gbp: Decimal::new(
                crate::risk::RiskLimits::scaffold_defaults().max_position_notional_gbp_pence,
                2,
            ),
        }
    }
}

#[derive(Debug, Clone)]
pub struct TrendBreakoutStrategy {
    pub config: TrendBreakoutConfig,
    /// GBP-per-quote-unit rates for sizing non-GBP symbols.
    pub fx: GbpFxRates,
    histories: HashMap<(Symbol, CandleInterval), Vec<OhlcBar>>,
    /// Trade state keyed per symbol so BTC's entry/exit bookkeeping never
    /// leaks into ETH or SOL decisions.
    states: HashMap<Symbol, SymbolTradeState>,
    /// Trailing ATR stop level per symbol, refreshed on each closed candle and
    /// evaluated intra-bar on ticks.
    trailing_stops: HashMap<Symbol, Decimal>,
    seq: u64,
}

impl Default for TrendBreakoutStrategy {
    fn default() -> Self {
        Self::new(TrendBreakoutConfig::default())
    }
}

impl TrendBreakoutStrategy {
    #[must_use]
    pub fn new(config: TrendBreakoutConfig) -> Self {
        Self::new_with_fx(config, GbpFxRates::new())
    }

    /// Build with explicit GBP FX rates so non-GBP symbols size and cap in
    /// GBP terms.
    #[must_use]
    pub fn new_with_fx(config: TrendBreakoutConfig, fx: GbpFxRates) -> Self {
        Self {
            config,
            fx,
            histories: HashMap::new(),
            states: HashMap::new(),
            trailing_stops: HashMap::new(),
            seq: 0,
        }
    }

    /// Per-symbol trade state exposed for persistence and diagnostics.
    #[must_use]
    pub fn symbol_state(&self, symbol: &Symbol) -> Option<&SymbolTradeState> {
        self.states.get(symbol)
    }
}

impl Strategy for TrendBreakoutStrategy {
    fn id(&self) -> &'static str {
        "strategy_a_trend_breakout"
    }

    fn parameters_summary(&self) -> String {
        format!(
            "fast={} slow={} adx>={} atr_trail={}x max_hold={}",
            self.config.fast_lookback,
            self.config.slow_lookback,
            self.config.adx_min,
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
        if matches!(candle.interval, CandleInterval::H1 | CandleInterval::H4) {
            let history = self
                .histories
                .entry((candle.symbol.clone(), candle.interval))
                .or_default();
            push_capped(history, candle.as_bar());
        }
    }

    /// Intra-bar protection: evaluate the hard stop and the cached trailing
    /// ATR stop on the last traded price, so a crash between candle closes
    /// still exits with a marketable order.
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
            intent_id: format!("stra-tick-exit-{}", self.seq),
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

        if !matches!(candle.interval, CandleInterval::H1 | CandleInterval::H4) {
            return Err(NoIntent::OtherInterval);
        }
        let history = self
            .histories
            .entry((candle.symbol.clone(), candle.interval))
            .or_default();
        let prev_len = history.len();
        let prev_dc_fast = if prev_len >= self.config.fast_lookback {
            donchian(history, self.config.fast_lookback)
        } else {
            None
        };
        let prev_dc_slow = if prev_len >= self.config.slow_lookback {
            donchian(history, self.config.slow_lookback)
        } else {
            None
        };

        push_capped(history, candle.as_bar());
        let cur_atr = atr(history, self.config.atr_period);
        let state = self.states.entry(candle.symbol.clone()).or_default();

        // Manage open long exits first, before indicator warmup: a stored
        // entry keeps its hard and time stops even with empty restart history.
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

            if !state.pending_exit
                && (trailing_stop.is_some_and(|stop| candle.close <= stop)
                    || hard_stop.is_some_and(|stop| candle.close <= stop)
                    || state.bars_held >= self.config.max_hold_bars)
            {
                self.seq += 1;
                state.pending_exit = true;
                return Ok(Intent {
                    intent_id: format!("stra-exit-{}", self.seq),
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

        let cur_atr = cur_atr.ok_or(NoIntent::WarmingUp)?;
        let cur_adx = adx(history, self.config.adx_period).ok_or(NoIntent::WarmingUp)?;

        // Entry: Trend regime only, and no pending unfilled entry for this symbol.
        if state.pending_entry {
            return Err(NoIntent::PendingEntry);
        }
        if regime != Regime::Trend {
            return Err(NoIntent::RegimeExcluded);
        }
        if cur_adx < self.config.adx_min {
            return Err(NoIntent::NoSetup);
        }
        let breakout = prev_dc_fast.is_some_and(|d| candle.close > d.upper)
            || prev_dc_slow.is_some_and(|d| candle.close > d.upper);
        if !breakout || candle.close <= Decimal::ZERO {
            return Err(NoIntent::NoSetup);
        }

        // Measured-move target: how far price has travelled off the base of
        // each channel it just broke, in bps of that base. This is the entry's
        // own expectancy estimate, so the cost gate prices a real breakout
        // rather than a fixed claim that any market can satisfy.
        let expected_move_bps = [prev_dc_fast, prev_dc_slow]
            .into_iter()
            .flatten()
            .filter(|channel| candle.close > channel.upper)
            .filter_map(|channel| bps_between(channel.lower, candle.close))
            .max()
            .unwrap_or(0);

        // Volatility-targeted sizing capped by RiskLimits (£500 / 50,000p).
        // Non-GBP quotes convert to GBP so risk budget and cap are GBP terms.
        let fx_rate = self
            .fx
            .rate(&candle.symbol)
            .ok_or(NoIntent::UnavailableFx)?;
        let risk_budget = crate::risk::entry_budget(account_equity_gbp); // 1% equity risk
        let raw_qty = if cur_atr > Decimal::ZERO {
            risk_budget / (cur_atr.max(candle.close * self.config.hard_stop_pct) * fx_rate)
        } else {
            Decimal::ZERO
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

        let (order_type, limit_price, post_only) = if self.config.taker_fallback_allowed {
            (OrderType::Market, None, false)
        } else {
            (OrderType::Limit, Some(candle.close), true)
        };

        Ok(Intent {
            intent_id: format!("stra-ent-{}", self.seq),
            symbol: candle.symbol.clone(),
            kind: IntentKind::EnterLong,
            order_type,
            limit_price,
            post_only,
            quantity: qty,
            expected_move_bps,
            candle_close_utc: candle.close_time,
        })
    }
}
