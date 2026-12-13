use ballast_engine::backtest::{
    run_deterministic_replay, run_walk_forward, slice_events, BacktestKpis, WalkForwardSplit,
};
use ballast_engine::paper_broker::VenueFeeSchedule;
use ballast_engine::strategy::trend_breakout::{TrendBreakoutConfig, TrendBreakoutStrategy};
use ballast_engine::{CandleInterval, MarketEvent, Symbol};
use chrono::{Duration, TimeZone, Utc};
use rust_decimal::Decimal;

fn sample_events() -> Vec<MarketEvent> {
    let sym = Symbol::parse("BTC/GBP").unwrap();
    let t0 = Utc.with_ymd_and_hms(2026, 12, 1, 0, 0, 0).unwrap();
    let mut out = Vec::new();
    for i in 0..16 {
        let open_time = t0 + Duration::hours(i);
        let close_time = open_time + Duration::hours(1);
        let price = Decimal::from(50_000 + i * 150);
        out.push(MarketEvent::Candle {
            symbol: sym.clone(),
            interval: CandleInterval::H1,
            open_time,
            close_time,
            open: price - Decimal::new(20, 0),
            high: price + Decimal::new(30, 0),
            low: price - Decimal::new(30, 0),
            close: price,
            volume: Decimal::new(10, 0),
            closed: true,
        });
        out.push(MarketEvent::Tick {
            symbol: sym.clone(),
            timestamp: close_time + Duration::seconds(1),
            bid: price - Decimal::ONE,
            ask: price + Decimal::ONE,
            last: price,
        });
    }
    out
}

#[test]
fn replay_is_deterministic_and_walks_forward_without_leakage() {
    let events = sample_events();
    let cfg = TrendBreakoutConfig {
        fast_lookback: 4,
        slow_lookback: 8,
        adx_period: 4,
        adx_min: Decimal::new(10, 0),
        atr_period: 4,
        max_hold_bars: 3,
        ..TrendBreakoutConfig::default()
    };

    let mut s1 = TrendBreakoutStrategy::new(cfg.clone());
    let (k1, rows1) = run_deterministic_replay(
        &events,
        &mut s1,
        Decimal::new(1000, 0),
        VenueFeeSchedule::default(),
    );

    let mut s2 = TrendBreakoutStrategy::new(cfg.clone());
    let (k2, rows2) = run_deterministic_replay(
        &events,
        &mut s2,
        Decimal::new(1000, 0),
        VenueFeeSchedule::default(),
    );

    assert_eq!(k1, k2);
    assert_eq!(rows1, rows2);

    let t0 = Utc.with_ymd_and_hms(2026, 12, 1, 0, 0, 0).unwrap();
    let split = WalkForwardSplit {
        in_sample_start: t0,
        in_sample_end: t0 + Duration::hours(8),
        out_of_sample_start: t0 + Duration::hours(8),
        out_of_sample_end: t0 + Duration::hours(17),
    };
    let is_events = slice_events(&events, split.in_sample_start, split.in_sample_end);
    let oos_events = slice_events(&events, split.out_of_sample_start, split.out_of_sample_end);
    assert!(!is_events.is_empty());
    assert!(!oos_events.is_empty());

    let mut s_wf = TrendBreakoutStrategy::new(cfg);
    let (k_is, _) = run_deterministic_replay(
        &is_events,
        &mut s_wf,
        Decimal::new(1000, 0),
        VenueFeeSchedule::default(),
    );
    let (k_oos, _) = run_deterministic_replay(
        &oos_events,
        &mut s_wf,
        Decimal::new(1000, 0),
        VenueFeeSchedule::default(),
    );
    assert_eq!(k_is.total_events, is_events.len());
    assert_eq!(k_oos.total_events, oos_events.len());

    // Golden KPI fixture check.
    let fixture_raw = include_str!("../../backtest/fixtures/sample_market.jsonl");
    let fixture_events: Vec<MarketEvent> = fixture_raw
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let mut s_gold = TrendBreakoutStrategy::new(TrendBreakoutConfig {
        fast_lookback: 4,
        slow_lookback: 8,
        adx_period: 4,
        adx_min: Decimal::new(10, 0),
        atr_period: 4,
        ..TrendBreakoutConfig::default()
    });
    let (k_gold, _) = run_deterministic_replay(
        &fixture_events,
        &mut s_gold,
        Decimal::new(1000, 0),
        VenueFeeSchedule::default(),
    );
    let expected_gold: BacktestKpis =
        serde_json::from_str(include_str!("../../backtest/fixtures/golden_kpis.json")).unwrap();
    assert_eq!(k_gold, expected_gold);

    // True walk-forward with fresh strategy + broker per candidate & OOS leg.
    let candidates = vec![
        TrendBreakoutConfig {
            fast_lookback: 3,
            slow_lookback: 6,
            adx_period: 3,
            adx_min: Decimal::new(10, 0),
            atr_period: 3,
            ..TrendBreakoutConfig::default()
        },
        TrendBreakoutConfig {
            fast_lookback: 4,
            slow_lookback: 8,
            adx_period: 4,
            adx_min: Decimal::new(10, 0),
            atr_period: 4,
            ..TrendBreakoutConfig::default()
        },
    ];
    let wf = run_walk_forward(
        &events,
        split,
        &candidates,
        Decimal::new(1000, 0),
        VenueFeeSchedule::default(),
        |c| Box::new(TrendBreakoutStrategy::new(c.clone())),
    );
    assert!(wf.is_some());
}
