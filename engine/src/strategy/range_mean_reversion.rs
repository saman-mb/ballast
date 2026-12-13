//! Strategy B: Range mean reversion (5m/15m, long-only).
//!
//! **UNVALIDATED HYPOTHESIS:** This strategy is an unvalidated hypothesis to
//! confirm or kill during the paper soak. It is not a proven edge.
//!
//! Entry: `Regime::Range` only, on 5m/15m closed candles, when
//! `(close <= lower_bollinger(20, 2) || z_score < -2) && rsi(14) < 30`.
//! Maker limit entry ONLY (zero taker fallback), subject to the strict cost gate.

use crate::broker::OrderType;
use crate::domain::{CandleInterval, Symbol};
use crate::indicators::{bollinger, rsi, z_score};
use crate::regime::Regime;
use crate::signal::Side;
use crate::strategy::{ClosedCandle, Intent, IntentKind, Strategy};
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
            max_position_gbp: Decimal::new(500, 0),
        }
    }
}

#[derive(Debug, Clone)]
pub struct RangeMeanReversionStrategy {
    pub config: RangeMeanReversionConfig,
    closes: HashMap<(Symbol, CandleInterval), Vec<Decimal>>,
    entry_price: Option<Decimal>,
    pending_entry: bool,
    pending_exit: bool,
    bars_held: usize,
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
        Self {
            config,
            closes: HashMap::new(),
            entry_price: None,
            pending_entry: false,
            pending_exit: false,
            bars_held: 0,
            seq: 0,
        }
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

    fn on_fill(
        &mut self,
        _symbol: &Symbol,
        side: Side,
        fill_price: Decimal,
        position_qty: Decimal,
    ) {
        match side {
            Side::Buy => {
                self.pending_entry = false;
                if self.entry_price.is_none() {
                    self.entry_price = Some(fill_price);
                    self.bars_held = 0;
                }
            }
            Side::Sell if position_qty <= Decimal::ZERO => {
                self.pending_exit = false;
                self.entry_price = None;
                self.bars_held = 0;
            }
            Side::Sell => {
                self.pending_exit = false;
            }
        }
    }

    fn on_reject(&mut self, _symbol: &Symbol, kind: IntentKind) {
        match kind {
            IntentKind::EnterLong => self.pending_entry = false,
            IntentKind::ExitLong | IntentKind::ReduceLong => self.pending_exit = false,
        }
    }

    fn on_cancel(&mut self, _symbol: &Symbol, kind: IntentKind) {
        match kind {
            IntentKind::EnterLong => self.pending_entry = false,
            IntentKind::ExitLong | IntentKind::ReduceLong => self.pending_exit = false,
        }
    }

    fn on_closed_candle(
        &mut self,
        candle: &ClosedCandle,
        regime: Regime,
        position_qty: Decimal,
        account_equity_gbp: Decimal,
    ) -> Option<Intent> {
        if !matches!(candle.interval, CandleInterval::M5 | CandleInterval::M15) {
            return None;
        }
        let closes = self
            .closes
            .entry((candle.symbol.clone(), candle.interval))
            .or_default();
        closes.push(candle.close);
        let bb = bollinger(closes, self.config.bb_period, self.config.bb_std)?;
        let z = z_score(closes, self.config.bb_period)?;
        let r = rsi(closes, self.config.rsi_period)?;

        if position_qty > Decimal::ZERO {
            self.bars_held += 1;
            let hard_stop = self.entry_price.map_or(Decimal::ZERO, |e| {
                e * (Decimal::ONE - self.config.hard_stop_pct)
            });
            if !self.pending_exit
                && (candle.close >= bb.mid
                    || z >= Decimal::ZERO
                    || candle.close <= hard_stop
                    || self.bars_held >= self.config.max_hold_bars)
            {
                self.seq += 1;
                self.pending_exit = true;
                return Some(Intent {
                    intent_id: format!("strb-exit-{}", self.seq),
                    symbol: candle.symbol.clone(),
                    kind: IntentKind::ExitLong,
                    order_type: OrderType::Limit,
                    limit_price: Some(candle.close),
                    post_only: true,
                    quantity: position_qty,
                    expected_move_bps: 0,
                    candle_close_utc: candle.close_time,
                });
            }
            return None;
        }

        if self.pending_entry || regime != Regime::Range || candle.close <= Decimal::ZERO {
            return None;
        }

        // Conjunction: (close <= lower_bb || z < -2) && rsi < 30.
        let band_or_z = candle.close <= bb.lower || z < self.config.z_entry_max;
        if !(band_or_z && r < self.config.rsi_max) {
            return None;
        }

        let expected_move_bps = (((bb.mid - candle.close) / candle.close)
            * Decimal::new(10_000, 0))
        .to_string()
        .split('.')
        .next()
        .and_then(|s| s.parse::<i64>().ok())
        .unwrap_or(0);

        let target_notional =
            (account_equity_gbp * Decimal::new(25, 2)).min(self.config.max_position_gbp);
        let qty =
            (target_notional / candle.close).round_dp_with_strategy(6, RoundingStrategy::ToZero);
        if qty <= Decimal::ZERO {
            return None;
        }

        self.seq += 1;
        self.pending_entry = true;

        // Maker limit entry ONLY (zero taker fallback).
        Some(Intent {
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
