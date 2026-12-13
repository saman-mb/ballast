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

#[test]
fn strategy_a_regime_guards_and_reject_recovery() {
    use ballast_engine::signal::Side;
    use ballast_engine::strategy::{CandleAggregator, IntentKind};

    let mut strat = TrendBreakoutStrategy::default();
    let sym = Symbol::parse("BTC/GBP").unwrap();
    let t0 = Utc::now();

    // Unclosed candle ignored by CandleAggregator.
    let unclosed = ballast_engine::domain::MarketEvent::Candle {
        symbol: sym.clone(),
        interval: CandleInterval::H1,
        open_time: t0,
        close_time: t0 + Duration::hours(1),
        open: Decimal::new(50_000, 0),
        high: Decimal::new(51_000, 0),
        low: Decimal::new(49_500, 0),
        close: Decimal::new(50_800, 0),
        volume: Decimal::ONE,
        closed: false,
    };
    assert!(CandleAggregator::accept(&unclosed).is_none());

    // Chaos / Illiquid / Stale regimes never emit entries.
    for r in [Regime::Chaos, Regime::Illiquid, Regime::Stale] {
        let c = ClosedCandle {
            symbol: sym.clone(),
            interval: CandleInterval::H1,
            open_time: t0,
            close_time: t0 + Duration::hours(1),
            open: Decimal::new(50_000, 0),
            high: Decimal::new(51_000, 0),
            low: Decimal::new(49_500, 0),
            close: Decimal::new(50_800, 0),
            volume: Decimal::ONE,
        };
        assert!(strat
            .on_closed_candle(&c, r, Decimal::ZERO, Decimal::new(1000, 0))
            .is_none());
    }

    // Warm up Strategy A with rising H1 candles until it emits EnterLong.
    let mut emitted_entry = false;
    let mut bar_idx = 1i64;
    for i in 1..=50 {
        bar_idx = i;
        let c = ClosedCandle {
            symbol: sym.clone(),
            interval: CandleInterval::H1,
            open_time: t0 + Duration::hours(i),
            close_time: t0 + Duration::hours(i + 1),
            open: Decimal::new(50_000 + i * 50, 0),
            high: Decimal::new(50_100 + i * 50, 0),
            low: Decimal::new(49_950 + i * 50, 0),
            close: Decimal::new(50_080 + i * 50, 0),
            volume: Decimal::ONE,
        };
        if let Some(intent) =
            strat.on_closed_candle(&c, Regime::Trend, Decimal::ZERO, Decimal::new(1000, 0))
        {
            assert_eq!(intent.kind, IntentKind::EnterLong);
            emitted_entry = true;
            break;
        }
    }
    assert!(
        emitted_entry,
        "expected TrendBreakoutStrategy to emit EnterLong"
    );

    // Next breakout candle while pending_entry == true must return None.
    bar_idx += 1;
    let blocked_c = ClosedCandle {
        symbol: sym.clone(),
        interval: CandleInterval::H1,
        open_time: t0 + Duration::hours(bar_idx),
        close_time: t0 + Duration::hours(bar_idx + 1),
        open: Decimal::new(50_000 + bar_idx * 100, 0),
        high: Decimal::new(50_200 + bar_idx * 100, 0),
        low: Decimal::new(49_950 + bar_idx * 100, 0),
        close: Decimal::new(50_180 + bar_idx * 100, 0),
        volume: Decimal::ONE,
    };
    assert!(strat
        .on_closed_candle(
            &blocked_c,
            Regime::Trend,
            Decimal::ZERO,
            Decimal::new(1000, 0)
        )
        .is_none());

    // on_reject clears pending_entry so subsequent breakout emits EnterLong again.
    strat.on_reject(&sym, IntentKind::EnterLong);
    bar_idx += 1;
    let retry_c = ClosedCandle {
        symbol: sym.clone(),
        interval: CandleInterval::H1,
        open_time: t0 + Duration::hours(bar_idx),
        close_time: t0 + Duration::hours(bar_idx + 1),
        open: Decimal::new(50_000 + bar_idx * 100, 0),
        high: Decimal::new(50_200 + bar_idx * 100, 0),
        low: Decimal::new(49_950 + bar_idx * 100, 0),
        close: Decimal::new(50_180 + bar_idx * 100, 0),
        volume: Decimal::ONE,
    };
    let retry_intent = strat
        .on_closed_candle(
            &retry_c,
            Regime::Trend,
            Decimal::ZERO,
            Decimal::new(1000, 0),
        )
        .expect("on_reject must clear pending_entry");
    assert_eq!(retry_intent.kind, IntentKind::EnterLong);

    // Fill entry, then drop below 3% hard stop -> ExitLong; reject exit -> hard stop still fires.
    strat.on_fill(&sym, Side::Buy, Decimal::new(50_000, 0), Decimal::new(1, 2));
    bar_idx += 1;
    let drop_c = ClosedCandle {
        symbol: sym.clone(),
        interval: CandleInterval::H1,
        open_time: t0 + Duration::hours(bar_idx),
        close_time: t0 + Duration::hours(bar_idx + 1),
        open: Decimal::new(48_000, 0),
        high: Decimal::new(48_100, 0),
        low: Decimal::new(46_900, 0),
        close: Decimal::new(47_000, 0),
        volume: Decimal::ONE,
    };
    let exit_intent = strat
        .on_closed_candle(
            &drop_c,
            Regime::Trend,
            Decimal::new(1, 2),
            Decimal::new(1000, 0),
        )
        .expect("hard stop must emit ExitLong");
    assert_eq!(exit_intent.kind, IntentKind::ExitLong);

    strat.on_reject(&sym, IntentKind::ExitLong);
    bar_idx += 1;
    let drop_c2 = ClosedCandle {
        open_time: t0 + Duration::hours(bar_idx),
        close_time: t0 + Duration::hours(bar_idx + 1),
        ..drop_c
    };
    let exit_intent2 = strat
        .on_closed_candle(
            &drop_c2,
            Regime::Trend,
            Decimal::new(1, 2),
            Decimal::new(1000, 0),
        )
        .expect("rejected exit must preserve entry_price/hard stop");
    assert_eq!(exit_intent2.kind, IntentKind::ExitLong);
    strat.on_fill(&sym, Side::Sell, Decimal::new(47_000, 0), Decimal::ZERO);
}
