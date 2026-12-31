use ballast_engine::backtest::run_deterministic_replay_with_audit;
use ballast_engine::regime::Regime;
use ballast_engine::strategy::library::{build_strategy, resolve_strategy_spec};
use ballast_engine::strategy::{ClosedCandle, IntentKind};
use ballast_engine::{
    AuditEvent, BookLevel, CandleInterval, GbpFxRates, MarketEvent, Symbol, VenueFeeSchedule,
};
use chrono::{Duration, TimeZone, Utc};
use rust_decimal::Decimal;

#[test]
fn trend_catalog_matches_first_breakout() {
    let spec = resolve_strategy_spec("trend_breakout").unwrap();
    for interval in [CandleInterval::H1, CandleInterval::H4] {
        let mut strategy = build_strategy(&spec.id, GbpFxRates::new()).unwrap();
        let start = Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap();
        let step = Duration::seconds(interval.seconds());
        for i in 0..=20 {
            let open_time = start + step * i;
            let price = Decimal::from(1000 + i);
            let bar = ClosedCandle {
                symbol: Symbol::parse("BTC/GBP").unwrap(),
                interval,
                open_time,
                close_time: open_time + step,
                open: price,
                high: price,
                low: price,
                close: price,
                volume: Decimal::ONE,
            };
            let intent =
                strategy.on_closed_candle(&bar, Regime::Trend, Decimal::ZERO, Decimal::from(1000));
            assert_eq!(
                intent.map(|x| x.kind),
                (i == 20).then_some(IntentKind::EnterLong)
            );
        }
    }
    assert_eq!(
        spec.warmup_bars,
        "21 H1/H4 bars for the fast channel, 41 for both"
    );
}

#[test]
fn range_readiness_and_paper_lifecycle() {
    let symbol = Symbol::parse("BTC/GBP").unwrap();
    let start = Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap();
    let end = start + Duration::minutes(100);
    let candle = |i: i64, px: i32| MarketEvent::Candle {
        symbol: symbol.clone(),
        interval: CandleInterval::M5,
        open_time: start + Duration::minutes(5 * i),
        close_time: start + Duration::minutes(5 * (i + 1)),
        open: px.into(),
        high: px.into(),
        low: px.into(),
        close: px.into(),
        volume: Decimal::ONE,
        closed: true,
    };
    let book = |seconds: i64, px: i32, sequence| MarketEvent::BookSnapshot {
        symbol: symbol.clone(),
        timestamp: end + Duration::seconds(seconds),
        bids: vec![BookLevel {
            price: (px - 1).into(),
            quantity: Decimal::from(10),
        }],
        asks: vec![BookLevel {
            price: (px + 1).into(),
            quantity: Decimal::from(10),
        }],
        sequence,
    };
    let replay = |events: &[MarketEvent]| {
        let fx = GbpFxRates::new();
        let mut strategy = build_strategy("range_mean_reversion", fx.clone()).unwrap();
        run_deterministic_replay_with_audit(
            events,
            strategy.as_mut(),
            Decimal::from(1000),
            VenueFeeSchedule {
                maker_bps: Decimal::ONE,
                taker_bps: Decimal::from(3),
                default_slippage_bps: Decimal::TWO,
            },
            &fx,
        )
    };
    let mut events: Vec<_> = (0..19).map(|i| candle(i, 1000)).collect();
    let scenario = |px| {
        let mut path = events.clone();
        path.extend([book(-1, px, 1), candle(19, px)]);
        path
    };
    let (flat, rows, _) = replay(&scenario(1000));
    assert!(rows.is_empty());
    assert_eq!(flat.total_fills, 0);

    let (shallow, rows, audit) = replay(&scenario(999));
    assert_eq!(rows.len(), 1);
    assert!(!rows[0].accepted);
    assert!(audit.events().iter().any(|event| matches!(
        event,
        AuditEvent::RiskRejection { code, .. } if code == "cost_gate"
    )));
    assert_eq!(shallow.total_fills, 0);

    // A fresh ticker cannot revive expired depth. Keep the existing warm-up
    // so a timely in-sequence update can enable the same setup.
    let age = ballast_engine::risk::DailyControlsConfig::default().stale_feed_halt_seconds;
    let tick = MarketEvent::Tick {
        symbol: symbol.clone(),
        timestamp: end - Duration::seconds(1),
        bid: 959.into(),
        ask: 961.into(),
        last: 960.into(),
    };
    for restored in [false, true] {
        let mut tape = events.clone();
        tape.extend([book(-age - 1, 960, 1), tick.clone()]);
        if restored {
            tape.push(MarketEvent::BookDelta {
                symbol: symbol.clone(),
                timestamp: end,
                sequence: 2,
                bids: vec![BookLevel {
                    price: 959.into(),
                    quantity: 9.into(),
                }],
                asks: vec![],
            });
        }
        tape.push(candle(19, 960));
        let (_, rows, audit) = replay(&tape);
        assert_eq!(rows.iter().any(|r| r.accepted), restored);
        assert_eq!(
            audit.events().iter().any(|event| matches!(
                event,
                AuditEvent::SignalReceived { signal_id, .. } if signal_id.starts_with("strb-ent-")
            )),
            restored
        );
    }

    events = scenario(960);
    let mut gap = events.clone();
    gap.remove(10);
    assert!(replay(&gap).1.is_empty());
    let (resting, rows, _) = replay(&events);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].snapshot.regime, Regime::Range);
    assert!(rows[0].accepted);
    assert_eq!(resting.total_fills, 0);

    events.push(MarketEvent::Trade {
        symbol: symbol.clone(),
        timestamp: end + Duration::seconds(1),
        price: Decimal::from(960),
        quantity: Decimal::from(2),
        is_buyer_maker: true,
    });
    let (long, _, _) = replay(&events);
    assert_eq!(long.total_fills, 1);
    assert!(long.ending_equity_gbp > long.ending_cash_gbp);
    assert!(long.total_fees_gbp > Decimal::ZERO);

    // A hard stop without a recent quote must still reach the broker. Only
    // the priced entry can contribute a feature row. The exit fills once a
    // fresh book and tick arrive, independently of feature availability.
    let mut unpriced = events.clone();
    unpriced.push(candle(20, 939));
    let (pending, features, audit) = replay(&unpriced);
    assert_eq!(features, rows);
    assert_eq!(pending.total_fills, 1);
    assert!(audit.events().iter().any(|event| matches!(
        event,
        AuditEvent::SignalReceived { signal_id, .. } if signal_id.starts_with("strb-exit-")
    )));
    unpriced.extend([
        book(301, 939, 2),
        MarketEvent::Tick {
            symbol: symbol.clone(),
            timestamp: end + Duration::seconds(302),
            bid: Decimal::from(938),
            ask: Decimal::from(940),
            last: Decimal::from(939),
        },
    ]);
    let (flat, features, _) = replay(&unpriced);
    assert_eq!(features, rows);
    assert_eq!(flat.total_fills, 2);
    assert_eq!(flat.ending_equity_gbp, flat.ending_cash_gbp);

    events.push(book(2, 939, 2));
    for seconds in [3, 4] {
        events.push(MarketEvent::Tick {
            symbol: symbol.clone(),
            timestamp: end + Duration::seconds(seconds),
            bid: Decimal::from(938),
            ask: Decimal::from(940),
            last: Decimal::from(939),
        });
    }
    let (stopping, _, audit) = replay(&events[..events.len() - 1]);
    assert_eq!(stopping.total_fills, 1);
    assert!(audit.events().iter().any(|event| matches!(
        event,
        AuditEvent::SignalReceived { signal_id, .. } if signal_id.starts_with("strb-tick-exit-")
    )));
    let (closed, _, _) = replay(&events);
    assert_eq!(closed.total_fills, 2);
    assert_eq!(closed.regimes.range_round_trips, 1);
    assert_eq!(closed.ending_equity_gbp, closed.ending_cash_gbp);
    assert!(closed.total_fees_gbp > long.total_fees_gbp);
}
