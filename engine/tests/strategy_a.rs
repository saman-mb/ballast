use ballast_engine::regime::Regime;
use ballast_engine::strategy::trend_breakout::{TrendBreakoutConfig, TrendBreakoutStrategy};
use ballast_engine::strategy::{ClosedCandle, IntentKind, Strategy};
use ballast_engine::{CandleInterval, OrderType, Symbol};
use chrono::{Duration, TimeZone, Utc};
use rust_decimal::Decimal;

fn make_h1_candle(idx: i64, close: i64) -> ClosedCandle {
    let t0 = Utc.with_ymd_and_hms(2026, 12, 1, 0, 0, 0).unwrap() + Duration::hours(idx);
    ClosedCandle {
        symbol: Symbol::parse("BTC/GBP").unwrap(),
        interval: CandleInterval::H1,
        open_time: t0,
        close_time: t0 + Duration::hours(1),
        open: Decimal::from(close - 5),
        high: Decimal::from(close + 10),
        low: Decimal::from(close - 10),
        close: Decimal::from(close),
        volume: Decimal::new(10, 0),
    }
}

#[test]
fn strategy_a_deterministic_replay_regime_gating_and_exits() {
    let cfg = TrendBreakoutConfig {
        fast_lookback: 5,
        slow_lookback: 10,
        adx_period: 5,
        adx_min: Decimal::new(10, 0),
        atr_period: 5,
        max_hold_bars: 3,
        ..TrendBreakoutConfig::default()
    };

    let run_once = || {
        let mut s = TrendBreakoutStrategy::new(cfg.clone());
        let mut intents = Vec::new();
        let mut pos = Decimal::ZERO;
        for i in 0..12 {
            let c = make_h1_candle(i, 50_000 + i * 100);
            if let Some(intent) = s.on_closed_candle(&c, Regime::Trend, pos, Decimal::new(1000, 0))
            {
                if intent.kind == IntentKind::EnterLong {
                    assert_eq!(intent.order_type, OrderType::Limit);
                    assert!(intent.post_only);
                    assert!(intent.quantity * c.close <= Decimal::new(500, 0));
                    pos = intent.quantity;
                } else {
                    pos = Decimal::ZERO;
                }
                intents.push(intent);
            }
        }
        intents
    };

    let r1 = run_once();
    let r2 = run_once();
    assert_eq!(r1, r2);
    assert!(r1.iter().any(|i| i.kind == IntentKind::EnterLong));
    assert!(r1.iter().any(|i| i.kind == IntentKind::ExitLong));

    // Must not enter outside Trend regime.
    let mut s_range = TrendBreakoutStrategy::new(cfg);
    for i in 0..12 {
        let c = make_h1_candle(i, 50_000 + i * 100);
        assert!(s_range
            .on_closed_candle(&c, Regime::Range, Decimal::ZERO, Decimal::new(1000, 0))
            .is_none());
    }
}
