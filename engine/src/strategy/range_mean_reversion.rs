//! Strategy B: Range mean reversion (5m/15m, long-only).
//!
//! **UNVALIDATED HYPOTHESIS:** This strategy is an unvalidated hypothesis to
//! confirm or kill during the paper soak. It is not a proven edge.
//!
//! Entry: `Regime::Range` only, on 5m/15m closed candles, when
//! `(close <= lower_bollinger(20, 2) || z_score < -2) && rsi(14) < 30`.
//! Maker limit entry ONLY (zero taker fallback), subject to the strict cost gate.
//! Protective exits are marketable and additionally run on intra-bar ticks
//! (hard stop) so a crash between candle closes still exits.

use crate::broker::OrderType;
use crate::domain::{CandleInterval, Symbol, UtcTimestamp};
use crate::fx::GbpFxRates;
use crate::indicators::{bollinger, bps_between, push_capped, rsi, z_score};
use crate::regime::Regime;
use crate::signal::Side;
use crate::strategy::{ClosedCandle, Intent, IntentKind, Strategy, SymbolTradeState};
use rust_decimal::Decimal;
use rust_decimal::RoundingStrategy;
use std::collections::HashMap;

#[derive(Debug, Clone)]
pub struct RangeMeanReversionConfig {
    pub bb_period: usize,
    pub bb_std: Decimal,
    pub rsi_period: usize,
    pub rsi_max: Decimal,
    pub z_entry_max: Decimal,
    pub hard_stop_pct: Decimal,
    pub max_hold_bars: usize,
    pub max_position_gbp: Decimal,
}

impl Default for RangeMeanReversionConfig {
    fn default() -> Self {
        Self {
            bb_period: 20,
            bb_std: Decimal::TWO,
            rsi_period: 14,
            rsi_max: Decimal::new(30, 0),
            z_entry_max: Decimal::new(-2, 0),
            hard_stop_pct: Decimal::new(2, 2), // 2%
            max_hold_bars: 18,
            max_position_gbp: Decimal::new(
                crate::risk::RiskLimits::scaffold_defaults().max_position_notional_gbp_pence,
                2,
            ),
        }
    }
}

#[derive(Debug, Clone)]
pub struct RangeMeanReversionStrategy {
    pub config: RangeMeanReversionConfig,
    /// GBP-per-quote-unit rates for sizing non-GBP symbols.
    pub fx: GbpFxRates,
    closes: HashMap<(Symbol, CandleInterval), Vec<Decimal>>,
    /// Trade state keyed per symbol so BTC's entry/exit bookkeeping never
    /// leaks into ETH or SOL decisions.
    states: HashMap<Symbol, SymbolTradeState>,
    seq: u64,
}

impl Default for RangeMeanReversionStrategy {
    fn default() -> Self {
        Self::new(RangeMeanReversionConfig::default())
    }
}

impl RangeMeanReversionStrategy {
    #[must_use]
    pub fn new(config: RangeMeanReversionConfig) -> Self {
        Self::new_with_fx(config, GbpFxRates::new())
    }

    /// Build with explicit GBP FX rates so non-GBP symbols size and cap in
    /// GBP terms.
    #[must_use]
    pub fn new_with_fx(config: RangeMeanReversionConfig, fx: GbpFxRates) -> Self {
        Self {
            config,
            fx,
            closes: HashMap::new(),
            states: HashMap::new(),
            seq: 0,
        }
    }

    /// Per-symbol trade state exposed for persistence and diagnostics.
    #[must_use]
    pub fn symbol_state(&self, symbol: &Symbol) -> Option<&SymbolTradeState> {
        self.states.get(symbol)
    }
}

impl Strategy for RangeMeanReversionStrategy {
    fn id(&self) -> &'static str {
        "strategy_b_range_mean_reversion"
    }

    fn parameters_summary(&self) -> String {
        format!(
            "bb=({},{}) rsi({})<{} z<{} max_hold={} [hypothesis]",
            self.config.bb_period,
            self.config.bb_std,
            self.config.rsi_period,
            self.config.rsi_max,
            self.config.z_entry_max,
            self.config.max_hold_bars
        )
    }

    fn reset_history(&mut self, symbol: &Symbol, interval: CandleInterval) {
        self.closes.remove(&(symbol.clone(), interval));
    }
    fn on_fill(&mut self, symbol: &Symbol, side: Side, fill_price: Decimal, position_qty: Decimal) {
        let state = self.states.entry(symbol.clone()).or_default();
        match side {
            Side::Buy => {
                state.pending_entry = false;
                if state.entry_price.is_none() {
                    state.entry_price = Some(fill_price);
                    state.bars_held = 0;
                }
            }
            Side::Sell if position_qty <= Decimal::ZERO => {
                state.pending_exit = false;
                state.entry_price = None;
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
            let closes = self
                .closes
                .entry((candle.symbol.clone(), candle.interval))
                .or_default();
            push_capped(closes, candle.close);
        }
    }

    /// Intra-bar hard-stop protection: a tick through the hard stop inside an
    /// open bar emits a marketable exit instead of waiting for the close.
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
        let entry_price = self
            .states
            .get(symbol)
            .and_then(|state| state.entry_price)?;
        if self.has_pending_exit(symbol) {
            return None;
        }
        let hard_stop = entry_price * (Decimal::ONE - self.config.hard_stop_pct);
        if last_price > hard_stop {
            return None;
        }
        self.seq += 1;
        self.states.entry(symbol.clone()).or_default().pending_exit = true;
        Some(Intent {
            intent_id: format!("strb-tick-exit-{}", self.seq),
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
        let closes = self
            .closes
            .entry((candle.symbol.clone(), candle.interval))
            .or_default();
        push_capped(closes, candle.close);
        let bb = bollinger(closes, self.config.bb_period, self.config.bb_std);
        let z = z_score(closes, self.config.bb_period);
        let r = rsi(closes, self.config.rsi_period);

        let state = self.states.entry(candle.symbol.clone()).or_default();
        // Open-position stops run before indicator warmup so a rehydrated
        // entry keeps its hard/time stops immediately after restart.
        if position_qty > Decimal::ZERO {
            state.bars_held += 1;
            let hard_stop = state
                .entry_price
                .map(|e| e * (Decimal::ONE - self.config.hard_stop_pct));
            let revert_exit = bb
                .as_ref()
                .zip(z)
                .is_some_and(|(bb, z)| candle.close >= bb.mid || z >= Decimal::ZERO);
            if !state.pending_exit
                && (revert_exit
                    || hard_stop.is_some_and(|stop| candle.close <= stop)
                    || state.bars_held >= self.config.max_hold_bars)
            {
                self.seq += 1;
                state.pending_exit = true;
                // Protective exits are marketable: a post-only limit priced at
                // the candle close can strand the position on adverse ticks.
                return Ok(Intent {
                    intent_id: format!("strb-exit-{}", self.seq),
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

        let bb = bb.ok_or(NoIntent::WarmingUp)?;
        let z = z.ok_or(NoIntent::WarmingUp)?;
        let r = r.ok_or(NoIntent::WarmingUp)?;
        if state.pending_entry {
            return Err(NoIntent::PendingEntry);
        }
        if regime != Regime::Range {
            return Err(NoIntent::RegimeExcluded);
        }
        if candle.close <= Decimal::ZERO {
            return Err(NoIntent::NoSetup);
        }

        // Conjunction: (close <= lower_bb || z < -2) && rsi < 30.
        let band_or_z = candle.close <= bb.lower || z < self.config.z_entry_max;
        if !(band_or_z && r < self.config.rsi_max) {
            return Err(NoIntent::NoSetup);
        }

        // Reversion target: the distance back to the band mid, in whole bps of
        // the entry close. The cost gate prices this against taker fees,
        // slippage, and adverse selection, so a shallow dip is rejected.
        let expected_move_bps = bps_between(candle.close, bb.mid).unwrap_or(0);

        // Non-GBP quotes convert to GBP so the notional target is GBP terms.
        let fx_rate = self
            .fx
            .rate(&candle.symbol)
            .ok_or(NoIntent::UnavailableFx)?;
        let target_notional =
            (account_equity_gbp * Decimal::new(25, 2)).min(self.config.max_position_gbp);
        let qty = (target_notional / (candle.close * fx_rate))
            .round_dp_with_strategy(6, RoundingStrategy::ToZero);
        if qty <= Decimal::ZERO {
            return Err(NoIntent::InvalidSize);
        }

        self.seq += 1;
        state.pending_entry = true;

        // Maker limit entry ONLY (zero taker fallback).
        Ok(Intent {
            intent_id: format!("strb-ent-{}", self.seq),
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
