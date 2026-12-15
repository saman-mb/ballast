//! Deterministic replay and walk-forward backtest harness.
//!
//! Drives the real `CandleAggregator` -> `RegimeRouter` -> `Strategy` ->
//! `validate_signal` -> `RiskManager` -> `PaperFillBroker` pipeline with
//! mark-to-market equity, live gross exposure, and daily loss/profit-lock controls.
//! Results are indicative only and use the paper fill model.
//!
//! The walk-forward harness separates three windows: `train` (only window used
//! to pick a candidate config), `validation` (sanity read of the frozen config),
//! and `locked_out_of_sample` (evaluated once, never used for any selection).
//! Fees and slippage are charged on every fill through the venue fee schedule,
//! and a fee/slippage sensitivity ladder re-prices the frozen config on OOS.

use crate::agent_client::FeatureSnapshotV1;
use crate::audit::MemoryAuditLog;
use crate::domain::{FeedStatus, MarketEvent, Symbol, UtcTimestamp};
use crate::fx::GbpFxRates;
use crate::indicators::{
    atr_bps, decimal_text, feature_indicators_map, push_capped, spread_bps, OhlcBar,
};
use crate::kill_switch::KillSwitch;
use crate::paper_broker::{PaperFillBroker, VenueFeeSchedule};
use crate::regime::{Regime, RegimeRouter};
use crate::risk::{Allowlist, DailyControlsConfig, RiskLimits, RiskManager};
use crate::strategy::{
    route_intent_to_paper_broker, strategy_configured_event, CandleAggregator, IntentKind, Strategy,
};
use chrono::NaiveDate;
use rust_decimal::prelude::ToPrimitive;
use rust_decimal::{Decimal, MathematicalOps};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};

/// Completed round-trip trade statistics, net of fees and slippage.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct TradeKpis {
    pub round_trips: usize,
    pub winning_trades: usize,
    pub losing_trades: usize,
    pub gross_profit_gbp: Decimal,
    pub gross_loss_gbp: Decimal,
    pub expectancy_gbp: Decimal,
    /// Gross profit / gross loss; `None` when no round trip lost money.
    pub profit_factor: Option<Decimal>,
}

/// Daily-return risk statistics measured from UTC day-end equity marks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ReturnKpis {
    pub return_days: usize,
    pub avg_daily_return_bps: Decimal,
    pub max_drawdown_bps: i64,
    /// Annualised (365-day) Sharpe ratio; `None` with <2 days or zero variance.
    pub sharpe: Option<Decimal>,
    /// Annualised (365-day) Sortino ratio; `None` without a down day.
    pub sortino: Option<Decimal>,
}

/// Round trips attributed to the regime router state at entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct RegimeKpis {
    pub trend_round_trips: usize,
    pub range_round_trips: usize,
    pub chaos_round_trips: usize,
    pub trend_net_pnl_gbp: Decimal,
    pub range_net_pnl_gbp: Decimal,
    pub chaos_net_pnl_gbp: Decimal,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BacktestKpis {
    pub total_events: usize,
    pub total_fills: usize,
    pub ending_cash_gbp: Decimal,
    pub ending_equity_gbp: Decimal,
    pub net_pnl_gbp: Decimal,
    pub total_fees_gbp: Decimal,
    pub green_days: usize,
    pub red_days: usize,
    pub flat_days: usize,
    pub trades: TradeKpis,
    pub returns: ReturnKpis,
    pub regimes: RegimeKpis,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FeatureTrainingRow {
    pub snapshot: FeatureSnapshotV1,
    pub accepted: bool,
}

/// Open long inventory carried through a replay for round-trip accounting.
#[derive(Debug, Clone)]
struct OpenTrip {
    qty: Decimal,
    /// GBP cost basis of the open quantity, including entry fees.
    cost_gbp: Decimal,
    realized_gbp: Decimal,
    regime: Option<Regime>,
}

/// Accumulates round trips, regime attribution, and gross profit/loss.
#[derive(Debug, Default)]
struct TradeBook {
    open: HashMap<String, OpenTrip>,
    trades: TradeKpis,
    regimes: RegimeKpis,
}

impl TradeBook {
    fn on_buy_fill(&mut self, fill: &crate::paper_broker::PaperFill, fx: &GbpFxRates) {
        let rate = quote_to_gbp_rate(&fill.symbol, fx);
        let cost = (fill.quantity * fill.price + fill.fee_amount) * rate;
        let regime = self.open.get(&fill.symbol).and_then(|trip| trip.regime);
        let trip = self.open.entry(fill.symbol.clone()).or_insert(OpenTrip {
            qty: Decimal::ZERO,
            cost_gbp: Decimal::ZERO,
            realized_gbp: Decimal::ZERO,
            regime,
        });
        trip.qty += fill.quantity;
        trip.cost_gbp += cost;
    }

    fn on_sell_fill(&mut self, fill: &crate::paper_broker::PaperFill, fx: &GbpFxRates) {
        let Some(trip) = self.open.get_mut(&fill.symbol) else {
            return;
        };
        if trip.qty <= Decimal::ZERO {
            return;
        }
        let rate = quote_to_gbp_rate(&fill.symbol, fx);
        let sold = fill.quantity.min(trip.qty);
        let allocated_cost = trip.cost_gbp * sold / trip.qty;
        let proceeds = sold * fill.price * rate - fill.fee_amount * rate;
        trip.realized_gbp += proceeds - allocated_cost;
        trip.cost_gbp -= allocated_cost;
        trip.qty -= sold;
        if trip.qty > Decimal::ZERO {
            return;
        }
        let completed = self.open.remove(&fill.symbol).unwrap_or(OpenTrip {
            qty: Decimal::ZERO,
            cost_gbp: Decimal::ZERO,
            realized_gbp: Decimal::ZERO,
            regime: None,
        });
        self.record_round_trip(completed);
    }

    fn record_round_trip(&mut self, trip: OpenTrip) {
        let pnl = trip.realized_gbp;
        self.trades.round_trips += 1;
        if pnl > Decimal::ZERO {
            self.trades.winning_trades += 1;
            self.trades.gross_profit_gbp += pnl;
        } else if pnl < Decimal::ZERO {
            self.trades.losing_trades += 1;
            self.trades.gross_loss_gbp += -pnl;
        }
        match trip.regime {
            Some(Regime::Trend) => {
                self.regimes.trend_round_trips += 1;
                self.regimes.trend_net_pnl_gbp += pnl;
            }
            Some(Regime::Range) => {
                self.regimes.range_round_trips += 1;
                self.regimes.range_net_pnl_gbp += pnl;
            }
            Some(Regime::Chaos) => {
                self.regimes.chaos_round_trips += 1;
                self.regimes.chaos_net_pnl_gbp += pnl;
            }
            _ => {}
        }
    }

    fn finish(mut self) -> (TradeKpis, RegimeKpis) {
        if self.trades.round_trips > 0 {
            let net = self.trades.gross_profit_gbp - self.trades.gross_loss_gbp;
            self.trades.expectancy_gbp =
                (net / Decimal::from(self.trades.round_trips as u64)).round_dp(4);
        }
        self.trades.profit_factor = if self.trades.gross_loss_gbp > Decimal::ZERO {
            Some((self.trades.gross_profit_gbp / self.trades.gross_loss_gbp).round_dp(4))
        } else {
            None
        };
        let regimes = RegimeKpis {
            trend_net_pnl_gbp: self.regimes.trend_net_pnl_gbp.round_dp(4),
            range_net_pnl_gbp: self.regimes.range_net_pnl_gbp.round_dp(4),
            chaos_net_pnl_gbp: self.regimes.chaos_net_pnl_gbp.round_dp(4),
            ..self.regimes
        };
        (self.trades, regimes)
    }
}

fn event_date(ev: &MarketEvent) -> NaiveDate {
    let ts = match ev {
        MarketEvent::Candle { close_time, .. } => *close_time,
        MarketEvent::Tick { timestamp, .. }
        | MarketEvent::Trade { timestamp, .. }
        | MarketEvent::BookSnapshot { timestamp, .. }
        | MarketEvent::BookDelta { timestamp, .. }
        | MarketEvent::Heartbeat { timestamp }
        | MarketEvent::Status { timestamp, .. } => *timestamp,
    };
    ts.date_naive()
}

/// First UTC day present in the replay, used to seed the risk manager.
fn first_event_date(events: &[MarketEvent]) -> Option<NaiveDate> {
    events.first().map(event_date)
}

fn quote_to_gbp_rate(symbol: &str, fx: &GbpFxRates) -> Decimal {
    Symbol::parse(symbol)
        .map(|sym| fx.gbp_per_quote_unit(&sym))
        .unwrap_or(Decimal::ONE)
}

/// Daily-return statistics from UTC day-end equity marks.
fn return_kpis(
    starting_equity_gbp: Decimal,
    day_end_equity: &BTreeMap<NaiveDate, Decimal>,
) -> ReturnKpis {
    let mut returns = Vec::new();
    let mut prev = starting_equity_gbp;
    let mut peak = starting_equity_gbp;
    let mut max_drawdown_bps = 0i64;
    for equity in day_end_equity.values() {
        if prev > Decimal::ZERO {
            returns.push((*equity - prev) / prev);
        }
        if *equity > peak {
            peak = *equity;
        }
        if peak > Decimal::ZERO {
            let dd_bps = ((peak - *equity) * Decimal::new(10_000, 0) / peak)
                .to_i64()
                .unwrap_or(0)
                .max(0);
            max_drawdown_bps = max_drawdown_bps.max(dd_bps);
        }
        prev = *equity;
    }

    let n = returns.len();
    if n == 0 {
        return ReturnKpis::default();
    }
    let n_dec = Decimal::from(n as u64);
    let mean = returns.iter().copied().sum::<Decimal>() / n_dec;
    let variance = returns
        .iter()
        .map(|r| {
            let d = *r - mean;
            d * d
        })
        .sum::<Decimal>()
        / n_dec;
    let std_dev = variance.sqrt().unwrap_or(Decimal::ZERO);
    let downside = (returns
        .iter()
        .map(|r| {
            if *r < Decimal::ZERO {
                *r * *r
            } else {
                Decimal::ZERO
            }
        })
        .sum::<Decimal>()
        / n_dec)
        .sqrt()
        .unwrap_or(Decimal::ZERO);
    let annualiser = Decimal::from(365).sqrt().unwrap_or(Decimal::ONE);

    let sharpe = if n >= 2 && std_dev > Decimal::ZERO {
        Some((mean / std_dev * annualiser).round_dp(4))
    } else {
        None
    };
    let sortino = if downside > Decimal::ZERO {
        Some((mean / downside * annualiser).round_dp(4))
    } else {
        None
    };

    ReturnKpis {
        return_days: n,
        avg_daily_return_bps: (mean * Decimal::new(10_000, 0)).round_dp(4),
        max_drawdown_bps,
        sharpe,
        sortino,
    }
}

pub fn run_deterministic_replay(
    events: &[MarketEvent],
    strategy: &mut dyn Strategy,
    starting_equity_gbp: Decimal,
    fee_schedule: VenueFeeSchedule,
    fx: &GbpFxRates,
) -> (BacktestKpis, Vec<FeatureTrainingRow>) {
    let (kpis, rows, _audit) = run_deterministic_replay_with_audit(
        events,
        strategy,
        starting_equity_gbp,
        fee_schedule,
        fx,
    );
    (kpis, rows)
}

/// Same as [`run_deterministic_replay`], returning the audit log the replay
/// produced (strategy configuration, risk rejections, fills, kill-switch trips).
pub fn run_deterministic_replay_with_audit(
    events: &[MarketEvent],
    strategy: &mut dyn Strategy,
    starting_equity_gbp: Decimal,
    fee_schedule: VenueFeeSchedule,
    fx: &GbpFxRates,
) -> (BacktestKpis, Vec<FeatureTrainingRow>, MemoryAuditLog) {
    let broker = PaperFillBroker::new("paper", starting_equity_gbp, fee_schedule.clone());
    broker.set_latency_ms(0);
    broker.set_gbp_fx_rates(fx.clone());
    let allowlist = Allowlist::example_liquid_crypto();
    let mut kill_switch = KillSwitch::clear("backtest replay").unwrap();
    // The risk manager starts on the replay's own first day so UTC rollovers,
    // the daily loss halt, and the profit lock reset on the data's calendar
    // (a hardcoded date would freeze multi-year runs on their first day).
    let mut rm = RiskManager::new(
        RiskLimits::scaffold_defaults(),
        DailyControlsConfig::default(),
        first_event_date(events)
            .unwrap_or_else(|| NaiveDate::from_ymd_opt(2026, 12, 1).expect("valid fallback date")),
    );
    // Regime is judged per symbol: one router and one spread sample each.
    let mut routers: HashMap<Symbol, RegimeRouter> = HashMap::new();
    let mut spreads: HashMap<Symbol, Decimal> = HashMap::new();
    let mut feed_stale = false;
    let mut audit = MemoryAuditLog::new();
    let mut bars: HashMap<(crate::domain::Symbol, crate::domain::CandleInterval), Vec<OhlcBar>> =
        HashMap::new();
    let mut last_prices: HashMap<String, Decimal> = HashMap::new();
    let mut day_end_equity: BTreeMap<NaiveDate, Decimal> = BTreeMap::new();
    let mut training_rows = Vec::new();
    let mut trade_book = TradeBook::default();
    // Regime that admitted the most recent accepted entry, consumed by the
    // next buy fill for round-trip attribution.
    let mut pending_entry_regimes: HashMap<String, Regime> = HashMap::new();
    audit.append(strategy_configured_event(
        strategy,
        chrono::Utc::now().to_rfc3339(),
    ));

    for ev in events {
        let fills = broker.on_market_event(ev);
        for f in fills {
            match f.side {
                crate::signal::Side::Buy => {
                    trade_book.on_buy_fill(&f, fx);
                    if let Some(trip) = trade_book.open.get_mut(&f.symbol) {
                        if trip.regime.is_none() {
                            trip.regime = pending_entry_regimes.remove(&f.symbol);
                        }
                    }
                }
                crate::signal::Side::Sell => trade_book.on_sell_fill(&f, fx),
            }
            let pos = broker.position_qty(&f.symbol);
            if let Ok(sym) = crate::domain::Symbol::parse(&f.symbol) {
                strategy.on_fill(&sym, f.side, f.price, pos);
            }
        }

        match ev {
            MarketEvent::Tick {
                symbol,
                bid,
                ask,
                last,
                ..
            } => {
                last_prices.insert(symbol.as_str().to_owned(), *last);
                if let Some(sp) = spread_bps(*bid, *ask) {
                    spreads.insert(symbol.clone(), sp);
                }
            }
            MarketEvent::Trade { symbol, price, .. } => {
                last_prices.insert(symbol.as_str().to_owned(), *price);
            }
            MarketEvent::BookSnapshot {
                symbol, bids, asks, ..
            }
            | MarketEvent::BookDelta {
                symbol, bids, asks, ..
            } => {
                if let (Some(best_bid), Some(best_ask)) = (bids.first(), asks.first()) {
                    if let Some(sp) = spread_bps(best_bid.price, best_ask.price) {
                        spreads.insert(symbol.clone(), sp);
                    }
                }
            }
            MarketEvent::Status { status, .. } => {
                // Feed health gates the regime: stale feeds yield Regime::Stale.
                feed_stale = !matches!(status, FeedStatus::Connected);
                continue;
            }
            _ => {}
        }

        if let Some(candle) = CandleAggregator::accept(ev) {
            last_prices.insert(candle.symbol.as_str().to_owned(), candle.close);
            let date = candle.close_time.date_naive();

            let open_exposure_gbp: Decimal = last_prices
                .iter()
                .map(|(s, px)| quote_to_gbp_rate(s, fx) * broker.position_qty(s) * *px)
                .sum();
            let current_equity = broker.quote_cash() + open_exposure_gbp;
            // The UTC rollover stores the equity mark as the new day's open;
            // day P&L, the daily loss halt, and the profit lock all measure
            // from it instead of the original funded stake.
            rm.on_utc_date(date, current_equity);
            rm.update_equity(
                current_equity,
                &mut kill_switch,
                &mut audit,
                &candle.close_time.to_rfc3339(),
            );
            day_end_equity.insert(date, current_equity);

            let iv_bars = bars
                .entry((candle.symbol.clone(), candle.interval))
                .or_default();
            push_capped(iv_bars, candle.as_bar());
            let adx_val = crate::indicators::adx(iv_bars, 5).unwrap_or(Decimal::new(20, 0));
            let atr_val = atr_bps(iv_bars, 5).unwrap_or(Decimal::ZERO); // unknown ATR is warmup, not chaos
            let spread_val = spreads
                .get(&candle.symbol)
                .copied()
                .unwrap_or(Decimal::ZERO); // unknown spread is warmup, not illiquid
            let router = routers.entry(candle.symbol.clone()).or_default();
            let regime = router.update(adx_val, atr_val, spread_val, feed_stale);
            let pos = broker.position_qty(candle.symbol.as_str());

            if let Some(intent) = strategy.on_closed_candle(&candle, regime, pos, current_equity) {
                let round_trip_cost_bps = fee_schedule.round_trip_cost_bps();

                let snap = FeatureSnapshotV1 {
                    feature_schema_version: 1,
                    symbol: candle.symbol.as_str().to_owned(),
                    regime,
                    strategy_id: strategy.id().to_owned(),
                    candle_close_utc: candle.close_time.to_rfc3339(),
                    spread_bps: decimal_text(spread_val),
                    expected_move_bps: intent.expected_move_bps,
                    round_trip_cost_bps,
                    day_pnl_bps: 0,
                    open_positions: usize::from(pos > Decimal::ZERO),
                    indicators: feature_indicators_map(iv_bars),
                };

                let open_gross_pence = (open_exposure_gbp * Decimal::new(100, 0))
                    .to_i64()
                    .unwrap_or(0)
                    .max(0);
                let notional_pence = fx
                    .gbp_pence(&candle.symbol, intent.quantity, candle.close)
                    .unwrap_or(i64::MAX)
                    .max(1);

                let dd_bps = rm.max_intraday_drawdown_bps;
                let accepted = route_intent_to_paper_broker(
                    &intent,
                    &allowlist,
                    &kill_switch,
                    &mut rm,
                    &broker,
                    &mut audit,
                    round_trip_cost_bps,
                    open_gross_pence,
                    notional_pence,
                    dd_bps,
                )
                .is_ok();
                if accepted {
                    if intent.kind == IntentKind::EnterLong {
                        pending_entry_regimes.insert(candle.symbol.as_str().to_owned(), regime);
                    }
                } else {
                    strategy.on_reject(&intent.symbol, intent.kind);
                }

                training_rows.push(FeatureTrainingRow {
                    snapshot: snap,
                    accepted,
                });
            }
        }
    }

    let fills = broker.fills();
    let total_fees: Decimal = fills.iter().map(|f| f.fee_amount).sum();
    let ending_cash = broker.quote_cash();
    let inventory_mtm: Decimal = last_prices
        .iter()
        .map(|(s, px)| quote_to_gbp_rate(s, fx) * broker.position_qty(s) * *px)
        .sum();
    let ending_equity = ending_cash + inventory_mtm;
    let net_pnl = ending_equity - starting_equity_gbp;

    let mut green_days = 0usize;
    let mut red_days = 0usize;
    let mut flat_days = 0usize;
    let mut prev_eq = starting_equity_gbp;
    for eq in day_end_equity.values() {
        let day_pnl = *eq - prev_eq;
        if day_pnl > Decimal::ZERO {
            green_days += 1;
        } else if day_pnl < Decimal::ZERO {
            red_days += 1;
        } else {
            flat_days += 1;
        }
        prev_eq = *eq;
    }

    let (trades, regimes) = trade_book.finish();
    let kpis = BacktestKpis {
        total_events: events.len(),
        total_fills: fills.len(),
        ending_cash_gbp: ending_cash,
        ending_equity_gbp: ending_equity,
        net_pnl_gbp: net_pnl,
        total_fees_gbp: total_fees,
        green_days,
        red_days,
        flat_days,
        trades,
        returns: return_kpis(starting_equity_gbp, &day_end_equity),
        regimes,
    };
    (kpis, training_rows, audit)
}

#[derive(Debug, Clone, Copy)]
pub struct WalkForwardSplit {
    pub in_sample_start: UtcTimestamp,
    pub in_sample_end: UtcTimestamp,
    pub out_of_sample_start: UtcTimestamp,
    pub out_of_sample_end: UtcTimestamp,
}

/// Slice events strictly by UTC timestamp so in-sample fitting never sees out-of-sample bars.
#[must_use]
pub fn slice_events(
    events: &[MarketEvent],
    start: UtcTimestamp,
    end: UtcTimestamp,
) -> Vec<MarketEvent> {
    events
        .iter()
        .filter(|ev| match ev {
            MarketEvent::Candle { close_time, .. } => *close_time >= start && *close_time < end,
            MarketEvent::Tick { timestamp, .. }
            | MarketEvent::Trade { timestamp, .. }
            | MarketEvent::BookSnapshot { timestamp, .. }
            | MarketEvent::BookDelta { timestamp, .. }
            | MarketEvent::Heartbeat { timestamp }
            | MarketEvent::Status { timestamp, .. } => *timestamp >= start && *timestamp < end,
        })
        .cloned()
        .collect()
}

/// Evaluate candidate configs strictly on in-sample, freeze best config, and
/// evaluate on a fresh strategy + broker over out-of-sample (zero leakage).
pub fn run_walk_forward<C, F>(
    events: &[MarketEvent],
    split: WalkForwardSplit,
    candidates: &[C],
    starting_equity_gbp: Decimal,
    fee_schedule: VenueFeeSchedule,
    fx: &GbpFxRates,
    mut build_strategy: F,
) -> Option<(C, BacktestKpis, BacktestKpis)>
where
    C: Clone,
    F: FnMut(&C) -> Box<dyn Strategy>,
{
    let is_events = slice_events(events, split.in_sample_start, split.in_sample_end);
    let oos_events = slice_events(events, split.out_of_sample_start, split.out_of_sample_end);
    let mut best: Option<(C, BacktestKpis)> = None;

    for cfg in candidates {
        let mut strat = build_strategy(cfg);
        let (kpis, _) = run_deterministic_replay(
            &is_events,
            strat.as_mut(),
            starting_equity_gbp,
            fee_schedule.clone(),
            fx,
        );
        if best
            .as_ref()
            .is_none_or(|(_, b)| kpis.net_pnl_gbp > b.net_pnl_gbp)
        {
            best = Some((cfg.clone(), kpis));
        }
    }

    let (frozen_cfg, is_kpis) = best?;
    let mut oos_strat = build_strategy(&frozen_cfg);
    let (oos_kpis, _) = run_deterministic_replay(
        &oos_events,
        oos_strat.as_mut(),
        starting_equity_gbp,
        fee_schedule,
        fx,
    );
    Some((frozen_cfg, is_kpis, oos_kpis))
}

/// One time window of the walk-forward plan: `[start, end)` in UTC.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SplitWindow {
    pub start: UtcTimestamp,
    pub end: UtcTimestamp,
}

/// Train / validation / locked out-of-sample windows. Only `train` may inform
/// which candidate config is chosen; `locked_out_of_sample` is read once.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WalkForwardPlan {
    pub train: SplitWindow,
    pub validation: SplitWindow,
    pub locked_out_of_sample: SplitWindow,
}

/// Split `[start, end)` into train, validation, and locked out-of-sample
/// windows by day counts. Returns `None` when the windows do not fit.
#[must_use]
pub fn plan_windows(
    start: chrono::DateTime<chrono::Utc>,
    end: chrono::DateTime<chrono::Utc>,
    train_days: i64,
    validation_days: i64,
) -> Option<WalkForwardPlan> {
    if train_days <= 0 || validation_days <= 0 || start >= end {
        return None;
    }
    let train_end = start.checked_add_signed(chrono::Duration::days(train_days))?;
    let validation_end = train_end.checked_add_signed(chrono::Duration::days(validation_days))?;
    if validation_end >= end {
        return None;
    }
    Some(WalkForwardPlan {
        train: SplitWindow {
            start,
            end: train_end,
        },
        validation: SplitWindow {
            start: train_end,
            end: validation_end,
        },
        locked_out_of_sample: SplitWindow {
            start: validation_end,
            end,
        },
    })
}

/// Fee/slippage sensitivity ladder: label and multiplier in tenths.
pub const FEE_SENSITIVITY_TIERS: [(&str, u32); 3] = [("1.0x", 10), ("1.5x", 15), ("2.0x", 20)];

/// Scale a venue fee schedule's maker, taker, and slippage allowance.
#[must_use]
pub fn scaled_fee_schedule(schedule: &VenueFeeSchedule, multiple: Decimal) -> VenueFeeSchedule {
    VenueFeeSchedule {
        maker_bps: schedule.maker_bps * multiple,
        taker_bps: schedule.taker_bps * multiple,
        default_slippage_bps: schedule.default_slippage_bps * multiple,
    }
}

/// Out-of-sample KPIs re-priced at one fee/slippage tier.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FeeTierKpis {
    pub label: String,
    pub fee_multiple: Decimal,
    pub kpis: BacktestKpis,
}

/// A frozen strategy config evaluated across all three windows, plus the
/// fee/slippage sensitivity ladder on the locked out-of-sample slice.
#[derive(Debug, Clone)]
pub struct WalkForwardResult<C> {
    pub selected: C,
    pub train_kpis: BacktestKpis,
    pub validation_kpis: BacktestKpis,
    pub locked_out_of_sample_kpis: BacktestKpis,
    pub fee_sensitivity: Vec<FeeTierKpis>,
}

/// True walk-forward with a locked out-of-sample slice.
///
/// Candidates are scored on `plan.train` only (first candidate wins ties).
/// The frozen config is then replayed on fresh strategies/brokers over
/// `plan.validation` and `plan.locked_out_of_sample`, and re-priced on the
/// fee/slippage ladder over the locked slice. Nothing in the validation or
/// locked slice affects which config is selected.
pub fn run_locked_walk_forward<C, F>(
    events: &[MarketEvent],
    plan: WalkForwardPlan,
    candidates: &[C],
    starting_equity_gbp: Decimal,
    fee_schedule: VenueFeeSchedule,
    fx: &GbpFxRates,
    mut build_strategy: F,
) -> Option<WalkForwardResult<C>>
where
    C: Clone,
    F: FnMut(&C) -> Box<dyn Strategy>,
{
    let train_events = slice_events(events, plan.train.start, plan.train.end);
    let validation_events = slice_events(events, plan.validation.start, plan.validation.end);
    let locked_events = slice_events(
        events,
        plan.locked_out_of_sample.start,
        plan.locked_out_of_sample.end,
    );
    if train_events.is_empty() || validation_events.is_empty() || locked_events.is_empty() {
        return None;
    }

    // Selection: train window only, deterministic first-wins tie-break.
    let mut best: Option<(C, BacktestKpis)> = None;
    for cfg in candidates {
        let mut strat = build_strategy(cfg);
        let (kpis, _) = run_deterministic_replay(
            &train_events,
            strat.as_mut(),
            starting_equity_gbp,
            fee_schedule.clone(),
            fx,
        );
        if best
            .as_ref()
            .is_none_or(|(_, b)| kpis.net_pnl_gbp > b.net_pnl_gbp)
        {
            best = Some((cfg.clone(), kpis));
        }
    }
    let (selected, train_kpis) = best?;

    let mut validation_strat = build_strategy(&selected);
    let (validation_kpis, _) = run_deterministic_replay(
        &validation_events,
        validation_strat.as_mut(),
        starting_equity_gbp,
        fee_schedule.clone(),
        fx,
    );

    let mut locked_strat = build_strategy(&selected);
    let (locked_out_of_sample_kpis, _) = run_deterministic_replay(
        &locked_events,
        locked_strat.as_mut(),
        starting_equity_gbp,
        fee_schedule.clone(),
        fx,
    );

    let mut fee_sensitivity = Vec::with_capacity(FEE_SENSITIVITY_TIERS.len());
    for (label, tenths) in FEE_SENSITIVITY_TIERS {
        let multiple = Decimal::new(i64::from(tenths), 1);
        let scaled = scaled_fee_schedule(&fee_schedule, multiple);
        let mut strat = build_strategy(&selected);
        let (kpis, _) = run_deterministic_replay(
            &locked_events,
            strat.as_mut(),
            starting_equity_gbp,
            scaled,
            fx,
        );
        fee_sensitivity.push(FeeTierKpis {
            label: label.to_owned(),
            fee_multiple: multiple,
            kpis,
        });
    }

    Some(WalkForwardResult {
        selected,
        train_kpis,
        validation_kpis,
        locked_out_of_sample_kpis,
        fee_sensitivity,
    })
}
