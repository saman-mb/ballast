//! Deterministic replay and walk-forward backtest harness.
//!
//! Drives the real `CandleAggregator` -> `RegimeRouter` -> `Strategy` ->
//! `validate_signal` -> `RiskManager` -> `PaperFillBroker` pipeline.
//! Results are indicative only and use the paper fill model.

use crate::agent_client::FeatureSnapshotV1;
use crate::audit::MemoryAuditLog;
use crate::domain::{MarketEvent, UtcTimestamp};
use crate::indicators::OhlcBar;
use crate::kill_switch::KillSwitch;
use crate::paper_broker::{PaperFillBroker, VenueFeeSchedule};
use crate::regime::{Regime, RegimeRouter};
use crate::risk::{Allowlist, DailyControlsConfig, RiskLimits, RiskManager};
use crate::strategy::{route_intent_to_paper_broker, CandleAggregator, Strategy};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BacktestKpis {
    pub total_events: usize,
    pub total_fills: usize,
    pub ending_cash_gbp: Decimal,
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
) -> (BacktestKpis, Vec<FeatureTrainingRow>) {
    let broker = PaperFillBroker::new("paper", starting_equity_gbp, fee_schedule.clone());
    broker.set_latency_ms(0);
    let allowlist = Allowlist::example_liquid_crypto();
    let kill_switch = KillSwitch::clear("backtest replay").unwrap();
    let mut rm = RiskManager::new(
        RiskLimits::scaffold_defaults(),
        DailyControlsConfig::default(),
        chrono::NaiveDate::from_ymd_opt(2026, 12, 1).unwrap(),
    );
    let mut router = RegimeRouter::default();
    let mut audit = MemoryAuditLog::new();
    let mut bars: Vec<OhlcBar> = Vec::new();
    let mut training_rows = Vec::new();

    for ev in events {
        broker.on_market_event(ev);
        if let Some(candle) = CandleAggregator::accept(ev) {
            rm.on_utc_date(candle.close_time.date_naive());
            bars.push(candle.as_bar());
            let adx_val = crate::indicators::adx(&bars, 5).unwrap_or(Decimal::new(20, 0));
            let regime = router.update(adx_val, Decimal::new(50, 0), Decimal::new(5, 0), false);
            let pos = broker.position_qty(candle.symbol.as_str());

            if let Some(intent) =
                strategy.on_closed_candle(&candle, regime, pos, starting_equity_gbp)
            {
                let round_trip_cost_bps = (fee_schedule.maker_bps * Decimal::TWO)
                    .to_string()
                    .split('.')
                    .next()
                    .and_then(|s| s.parse::<i64>().ok())
                    .unwrap_or(50);

                let snap = FeatureSnapshotV1 {
                    feature_schema_version: 1,
                    symbol: candle.symbol.as_str().to_owned(),
                    regime,
                    strategy_id: strategy.id().to_owned(),
                    candle_close_utc: candle.close_time.to_rfc3339(),
                    spread_bps: "5".to_owned(),
                    expected_move_bps: intent.expected_move_bps,
                    round_trip_cost_bps,
                    day_pnl_bps: 0,
                    open_positions: usize::from(pos > Decimal::ZERO),
                    indicators: BTreeMap::new(),
                };

                let notional_pence = (intent.quantity * candle.close * Decimal::new(100, 0))
                    .to_string()
                    .split('.')
                    .next()
                    .and_then(|s| s.parse::<i64>().ok())
                    .unwrap_or(10_000)
                    .max(1);

                let accepted = route_intent_to_paper_broker(
                    &intent,
                    &allowlist,
                    &kill_switch,
                    &mut rm,
                    &broker,
                    &mut audit,
                    round_trip_cost_bps,
                    0,
                    notional_pence,
                    0,
                )
                .is_ok();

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
    let net_pnl = ending_cash - starting_equity_gbp;

    let _ = Regime::Trend;
    let kpis = BacktestKpis {
        total_events: events.len(),
        total_fills: fills.len(),
        ending_cash_gbp: ending_cash,
        net_pnl_gbp: net_pnl,
        total_fees_gbp: total_fees,
        green_days: usize::from(net_pnl > Decimal::ZERO),
        red_days: usize::from(net_pnl < Decimal::ZERO),
        flat_days: usize::from(net_pnl == Decimal::ZERO),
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
