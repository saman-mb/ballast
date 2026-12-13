use ballast_engine::regime::Regime;
use ballast_engine::strategy::range_mean_reversion::{
    RangeMeanReversionConfig, RangeMeanReversionStrategy,
};
use ballast_engine::strategy::{ClosedCandle, IntentKind, Strategy};
use ballast_engine::{CandleInterval, OrderType, Symbol};
use chrono::{Duration, TimeZone, Utc};
use rust_decimal::Decimal;

fn make_m5_candle(idx: i64, close: i64) -> ClosedCandle {
    let t0 = Utc.with_ymd_and_hms(2026, 12, 1, 0, 0, 0).unwrap() + Duration::minutes(idx * 5);
    ClosedCandle {
        symbol: Symbol::parse("BTC/GBP").unwrap(),
        interval: CandleInterval::M5,
        open_time: t0,
        close_time: t0 + Duration::minutes(5),
        open: Decimal::from(close),
        high: Decimal::from(close + 5),
        low: Decimal::from(close - 5),
        close: Decimal::from(close),
        volume: Decimal::new(5, 0),
    }
}

#[test]
fn strategy_b_deterministic_range_only_maker_only_and_exits() {
    let cfg = RangeMeanReversionConfig {
        bb_period: 5,
        rsi_period: 5,
        max_hold_bars: 3,
        ..RangeMeanReversionConfig::default()
    };

    let run_once = || {
        let mut s = RangeMeanReversionStrategy::new(cfg.clone());
        let mut intents = Vec::new();
        let mut pos = Decimal::ZERO;
        let prices = [
            50_000, 50_000, 50_000, 50_000, 50_000, 48_000, 48_500, 50_100,
        ];
        for (i, &p) in prices.iter().enumerate() {
            let c = make_m5_candle(i as i64, p);
            if let Some(intent) = s.on_closed_candle(&c, Regime::Range, pos, Decimal::new(1000, 0))
            {
                assert_eq!(intent.order_type, OrderType::Limit);
                assert!(intent.post_only);
                if intent.kind == IntentKind::EnterLong {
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

    // Must not enter in Trend regime.
    let mut s_trend = RangeMeanReversionStrategy::new(cfg);
    for (i, &p) in [50_000, 50_000, 50_000, 50_000, 50_000, 48_000]
        .iter()
        .enumerate()
    {
        let c = make_m5_candle(i as i64, p);
        assert!(s_trend
            .on_closed_candle(&c, Regime::Trend, Decimal::ZERO, Decimal::new(1000, 0))
            .is_none());
    }
}
