//! Deterministic replay and walk-forward backtest harness.
//!
//! Drives the real `CandleAggregator` -> `RegimeRouter` -> `Strategy` ->
//! `validate_signal` -> `RiskManager` -> `PaperFillBroker` pipeline with
//! mark-to-market equity, live gross exposure, and daily loss/profit-lock controls.
//! Results are indicative only and use the paper fill model.

use crate::agent_client::FeatureSnapshotV1;
use crate::audit::MemoryAuditLog;
use crate::domain::{FeedStatus, MarketEvent, Symbol, UtcTimestamp};
use crate::fx::GbpFxRates;
use crate::indicators::{atr_bps, spread_bps, OhlcBar};
use crate::kill_switch::KillSwitch;
use crate::paper_broker::{PaperFillBroker, VenueFeeSchedule};
use crate::regime::RegimeRouter;
use crate::risk::{Allowlist, DailyControlsConfig, RiskLimits, RiskManager};
use crate::strategy::{route_intent_to_paper_broker, CandleAggregator, Strategy};
use chrono::NaiveDate;
use rust_decimal::prelude::ToPrimitive;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};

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
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FeatureTrainingRow {
    pub snapshot: FeatureSnapshotV1,
    pub accepted: bool,
}

pub fn run_deterministic_replay(
    events: &[MarketEvent],
    strategy: &mut dyn Strategy,
    starting_equity_gbp: Decimal,
    fee_schedule: VenueFeeSchedule,
    fx: &GbpFxRates,
) -> (BacktestKpis, Vec<FeatureTrainingRow>) {
    let broker = PaperFillBroker::new("paper", starting_equity_gbp, fee_schedule.clone());
    broker.set_latency_ms(0);
    broker.set_gbp_fx_rates(fx.clone());
    let allowlist = Allowlist::example_liquid_crypto();
    let mut kill_switch = KillSwitch::clear("backtest replay").unwrap();
    let mut rm = RiskManager::new(
        RiskLimits::scaffold_defaults(),
        DailyControlsConfig::default(),
        NaiveDate::from_ymd_opt(2026, 12, 1).unwrap(),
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
    audit.append(crate::audit::AuditEvent::StrategyConfigured {
        occurred_at_utc: chrono::Utc::now().to_rfc3339(),
        strategy_id: strategy.id().to_owned(),
        parameters: strategy.parameters_summary(),
    });

    for ev in events {
        let fills = broker.on_market_event(ev);
        for f in fills {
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
                .map(|(s, px)| {
                    let fxr = Symbol::parse(s)
                        .map(|sym| fx.gbp_per_quote_unit(&sym))
                        .unwrap_or(Decimal::ONE);
                    broker.position_qty(s) * *px * fxr
                })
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
            iv_bars.push(candle.as_bar());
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
                let round_trip_cost_bps = (fee_schedule.maker_bps * Decimal::TWO)
                    .to_i64()
                    .unwrap_or(50);

                let snap = FeatureSnapshotV1 {
                    feature_schema_version: 1,
                    symbol: candle.symbol.as_str().to_owned(),
                    regime,
                    strategy_id: strategy.id().to_owned(),
                    candle_close_utc: candle.close_time.to_rfc3339(),
                    spread_bps: spread_val.to_string(),
                    expected_move_bps: intent.expected_move_bps,
                    round_trip_cost_bps,
                    day_pnl_bps: 0,
                    open_positions: usize::from(pos > Decimal::ZERO),
                    indicators: BTreeMap::new(),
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
                if !accepted {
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
        .map(|(s, px)| {
            let fxr = Symbol::parse(s)
                .map(|sym| fx.gbp_per_quote_unit(&sym))
                .unwrap_or(Decimal::ONE);
            broker.position_qty(s) * *px * fxr
        })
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
    };
    (kpis, training_rows)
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
