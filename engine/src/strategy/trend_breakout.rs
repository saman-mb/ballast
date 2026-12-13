//! Strategy A: Trend breakout ensemble (1h/4h).
//!
//! Multi-lookback Donchian breakout with ADX filter, ATR volatility-targeted
//! sizing capped by `RiskLimits`, maker-biased limit entry (with cost-gated
//! taker fallback), and trailing ATR + hard + time stops. Runs in `Regime::Trend` only.

use crate::broker::OrderType;
use crate::domain::{CandleInterval, Symbol};
use crate::indicators::{adx, atr, donchian, OhlcBar};
use crate::regime::Regime;
use crate::signal::Side;
use crate::strategy::{ClosedCandle, Intent, IntentKind, Strategy};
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
            max_position_gbp: Decimal::new(500, 0),
        }
    }
}

#[derive(Debug, Clone)]
pub struct TrendBreakoutStrategy {
    pub config: TrendBreakoutConfig,
    histories: HashMap<(Symbol, CandleInterval), Vec<OhlcBar>>,
    entry_price: Option<Decimal>,
    peak_since_entry: Option<Decimal>,
    pending_entry: bool,
    pending_exit: bool,
    bars_held: usize,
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
        Self {
            config,
            histories: HashMap::new(),
            entry_price: None,
            peak_since_entry: None,
            pending_entry: false,
            pending_exit: false,
            bars_held: 0,
            seq: 0,
        }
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
                    self.peak_since_entry = Some(fill_price);
                    self.bars_held = 0;
                }
            }
            Side::Sell if position_qty <= Decimal::ZERO => {
                self.pending_exit = false;
                self.entry_price = None;
                self.peak_since_entry = None;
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
        if !matches!(candle.interval, CandleInterval::H1 | CandleInterval::H4) {
            return None;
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

        history.push(candle.as_bar());
        let cur_atr = atr(history, self.config.atr_period)?;
        let cur_adx = adx(history, self.config.adx_period)?;

        // Manage open long exits first.
        if position_qty > Decimal::ZERO {
            self.bars_held += 1;
            let peak = self
                .peak_since_entry
                .map_or(candle.high, |p| p.max(candle.high));
            self.peak_since_entry = Some(peak);

            let trailing_stop = peak - (self.config.atr_trail_mult * cur_atr);
            let hard_stop = self.entry_price.map_or(Decimal::ZERO, |e| {
                e * (Decimal::ONE - self.config.hard_stop_pct)
            });

            if !self.pending_exit
                && (candle.close <= trailing_stop
                    || candle.close <= hard_stop
                    || self.bars_held >= self.config.max_hold_bars)
            {
                self.seq += 1;
                self.pending_exit = true;
                return Some(Intent {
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
            return None;
        }

        // Entry: Trend regime only, and no pending unfilled entry.
        if self.pending_entry || regime != Regime::Trend || cur_adx < self.config.adx_min {
            return None;
        }
        let breakout = prev_dc_fast.is_some_and(|d| candle.close > d.upper)
            || prev_dc_slow.is_some_and(|d| candle.close > d.upper);
        if !breakout || candle.close <= Decimal::ZERO {
            return None;
        }

        // Volatility-targeted sizing capped by RiskLimits (£500 / 50,000p).
        let risk_budget = account_equity_gbp * Decimal::new(1, 2); // 1% equity risk
        let raw_qty = if cur_atr > Decimal::ZERO {
            risk_budget / cur_atr
        } else {
            Decimal::ZERO
        };
        let max_qty = self.config.max_position_gbp / candle.close;
        let qty = raw_qty
            .min(max_qty)
            .round_dp_with_strategy(6, rust_decimal::RoundingStrategy::ToZero);
        if qty <= Decimal::ZERO {
            return None;
        }

        self.seq += 1;
        self.pending_entry = true;

        let (order_type, limit_price, post_only) = if self.config.taker_fallback_allowed {
            (OrderType::Market, None, false)
        } else {
            (OrderType::Limit, Some(candle.close), true)
        };

        Some(Intent {
            intent_id: format!("stra-ent-{}", self.seq),
            symbol: candle.symbol.clone(),
            kind: IntentKind::EnterLong,
            order_type,
            limit_price,
            post_only,
            quantity: qty,
            expected_move_bps: 250,
            candle_close_utc: candle.close_time,
        })
    }
}
