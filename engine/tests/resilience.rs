use ballast_engine::{
    audit::MemoryAuditLog,
    domain::{CandleInterval, MarketEvent, Symbol},
    fx::GbpFxRates,
    regime::Regime,
    risk::{DailyControlsConfig, RiskLimits, RiskManager},
    signal::Side,
    strategy::{library::build_strategy, ClosedCandle, Intent, IntentKind, Strategy},
};
use chrono::{Duration, TimeZone, Utc};
use rust_decimal::Decimal;

#[test]
fn cost_math_cannot_wrap() {
    let rm = RiskManager::new(
        RiskLimits::scaffold_defaults(),
        DailyControlsConfig::default(),
        Utc::now().date_naive(),
    );
    assert!(rm
        .check_cost_gate(i64::MAX, i64::MAX, "x", &mut MemoryAuditLog::new(), "now")
        .is_err());
}

#[test]
fn expanding_atr_cannot_relax_existing_stop() {
    let mut s = build_strategy("trend_breakout", GbpFxRates::new()).unwrap();
    let sym = Symbol::parse("BTC/GBP").unwrap();
    let now = Utc::now();
    let mut bar = ClosedCandle {
        symbol: sym.clone(),
        interval: CandleInterval::H1,
        open_time: now,
        close_time: now + Duration::hours(1),
        open: 110.into(),
        high: 111.into(),
        low: 109.into(),
        close: 110.into(),
        volume: 1.into(),
    };
    for _ in 0..20 {
        s.warmup_candle(&bar);
    }
    s.on_fill(&sym, Side::Buy, 100.into(), Decimal::ONE);
    s.on_closed_candle(&bar, Regime::Trend, Decimal::ONE, 1000.into());
    bar.low = 90.into();
    s.on_closed_candle(&bar, Regime::Trend, Decimal::ONE, 1000.into());
    assert!(s.on_tick(&sym, 106.into(), Decimal::ONE, now).is_some());
}

#[derive(Default)]
struct Probe {
    bars: usize,
}
impl Strategy for Probe {
    fn id(&self) -> &'static str {
        "probe"
    }
    fn parameters_summary(&self) -> String {
        String::new()
    }
    fn on_closed_candle(
        &mut self,
        c: &ClosedCandle,
        _: Regime,
        _: Decimal,
        _: Decimal,
    ) -> Option<Intent> {
        self.bars += 1;
        Some(Intent {
            intent_id: format!("probe-{}", self.bars),
            symbol: c.symbol.clone(),
            kind: IntentKind::EnterLong,
            order_type: ballast_engine::broker::OrderType::Limit,
            limit_price: Some(c.close),
            post_only: false,
            quantity: 1.into(),
            expected_move_bps: 800,
            candle_close_utc: c.close_time,
        })
    }
}
#[test]
fn replay_deduplicates_and_rolls_up_closed_bars() {
    let sym = Symbol::parse("BTC/GBP").unwrap();
    let mut events = Vec::new();
    for i in 0..12 {
        let start = Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap() + Duration::minutes(i * 5);
        let event = MarketEvent::Candle {
            symbol: sym.clone(),
            interval: CandleInterval::M5,
            open_time: start,
            close_time: start + Duration::minutes(5),
            open: 100.into(),
            high: 101.into(),
            low: 99.into(),
            close: 100.into(),
            volume: 1.into(),
            closed: true,
        };
        events.extend([event.clone(), event]);
    }
    let mut probe = Probe::default();
    let (_, rows) = ballast_engine::backtest::run_deterministic_replay(
        &events,
        &mut probe,
        1000.into(),
        Default::default(),
        &GbpFxRates::new(),
    );
    assert_eq!(probe.bars, 13);
    assert!(rows.iter().all(|row| !row.accepted), "no executable quotes");
}

#[test]
fn minute_rewind_cannot_reopen_the_budget() {
    use ballast_engine::risk::ExposureSnapshot;
    let mut rm = RiskManager::new(
        RiskLimits::scaffold_defaults(),
        DailyControlsConfig::default(),
        Utc::now().date_naive(),
    );
    let snap = ExposureSnapshot {
        order_notional_gbp_pence: 100,
        open_gross_exposure_gbp_pence: 0,
        day_drawdown_bps: 0,
    };
    rm.check_new_entry(snap, 20).unwrap();
    assert!(rm.check_new_entry(snap, 19).is_err());
    assert_eq!(rm.last_order_minute, 20);
}

#[test]
fn expiry_drops_only_old_bids_even_after_a_restart() {
    use ballast_engine::broker::{Broker, OrderRequest, OrderType, TimeInForce};
    use ballast_engine::paper_broker::PaperFillBroker;
    let broker = PaperFillBroker::new("fixture", 1000.into(), Default::default());
    let now = Utc::now();
    for (name, age) in [("old", 300), ("new", 1)] {
        let mut bid = OrderRequest::market(name, "BTC/GBP", Side::Buy, "1");
        bid.time_in_force = TimeInForce::Gtc;
        bid.created_at_utc = Some(now - Duration::seconds(age));
        bid.order_type = OrderType::Limit;
        bid.limit_price = Some(100.into());
        broker.submit(&bid).unwrap();
    }
    broker.expire_entries(now);
    let open = broker.open_orders().unwrap();
    assert_eq!(open.len(), 1);
    assert_eq!(open[0].client_order_id, "new");
    assert_eq!(broker.take_cancelled_orders()[0].client_order_id, "old");
}
