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
                if intent.kind == IntentKind::EnterLong {
                    // Entries stay maker-only.
                    assert_eq!(intent.order_type, OrderType::Limit);
                    assert!(intent.post_only);
                    pos = intent.quantity;
                } else {
                    // Protective exits are marketable, never a post-only limit
                    // priced at the candle close.
                    assert_eq!(intent.order_type, OrderType::Market);
                    assert!(!intent.post_only);
                    assert_eq!(intent.limit_price, None);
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

#[test]
fn strategy_b_conjunction_regime_guards_and_reject_recovery() {
    use ballast_engine::signal::Side;
    use ballast_engine::strategy::IntentKind;

    let mut strat = RangeMeanReversionStrategy::default();
    let sym = Symbol::parse("BTC/GBP").unwrap();
    let t0 = Utc::now();

    for r in [
        Regime::Chaos,
        Regime::Illiquid,
        Regime::Stale,
        Regime::Trend,
    ] {
        let c = ClosedCandle {
            symbol: sym.clone(),
            interval: CandleInterval::M5,
            open_time: t0,
            close_time: t0 + Duration::minutes(5),
            open: Decimal::new(50_000, 0),
            high: Decimal::new(50_100, 0),
            low: Decimal::new(49_900, 0),
            close: Decimal::new(50_000, 0),
            volume: Decimal::ONE,
        };
        assert!(strat
            .on_closed_candle(&c, r, Decimal::ZERO, Decimal::new(1000, 0))
            .is_none());
    }

    // Conjunction: flat/rising candles have RSI >= 30, so no entry fires even in Range.
    for i in 0..25 {
        let c = ClosedCandle {
            symbol: sym.clone(),
            interval: CandleInterval::M5,
            open_time: t0 + Duration::minutes(5 * i),
            close_time: t0 + Duration::minutes(5 * (i + 1)),
            open: Decimal::new(50_000 + i * 10, 0),
            high: Decimal::new(50_020 + i * 10, 0),
            low: Decimal::new(49_980 + i * 10, 0),
            close: Decimal::new(50_010 + i * 10, 0),
            volume: Decimal::ONE,
        };
        assert!(strat
            .on_closed_candle(&c, Regime::Range, Decimal::ZERO, Decimal::new(1000, 0))
            .is_none());
    }

    strat.on_reject(&sym, IntentKind::EnterLong);
    strat.on_fill(&sym, Side::Buy, Decimal::new(50_000, 0), Decimal::new(1, 2));
    strat.on_fill(&sym, Side::Sell, Decimal::new(50_100, 0), Decimal::ZERO);
}

fn make_m5_candle_on(symbol: &Symbol, idx: i64, close: i64) -> ClosedCandle {
    let t0 = Utc.with_ymd_and_hms(2026, 12, 1, 0, 0, 0).unwrap() + Duration::minutes(idx * 5);
    ClosedCandle {
        symbol: symbol.clone(),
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
fn strategy_b_per_symbol_state_isolation() {
    use ballast_engine::signal::Side;

    let cfg = RangeMeanReversionConfig {
        bb_period: 5,
        rsi_period: 5,
        max_hold_bars: 3,
        ..RangeMeanReversionConfig::default()
    };
    let btc = Symbol::parse("BTC/GBP").unwrap();
    let eth = Symbol::parse("ETH/GBP").unwrap();
    let mut s = RangeMeanReversionStrategy::new(cfg);

    // BTC dip emits a BTC entry; pending-entry is set for BTC only.
    let mut btc_entry = None;
    for (i, &p) in [50_000, 50_000, 50_000, 50_000, 50_000, 50_000, 48_000]
        .iter()
        .enumerate()
    {
        let c = make_m5_candle_on(&btc, i as i64, p);
        btc_entry = s
            .on_closed_candle(&c, Regime::Range, Decimal::ZERO, Decimal::new(1000, 0))
            .or(btc_entry);
    }
    assert_eq!(
        btc_entry.expect("BTC entry intent").kind,
        IntentKind::EnterLong
    );
    assert!(s.symbol_state(&btc).expect("BTC state").pending_entry);

    // ETH's own dip must still fire while BTC's entry is pending.
    let mut eth_entry = None;
    for (i, &p) in [3_000, 3_000, 3_000, 3_000, 3_000, 3_000, 2_800]
        .iter()
        .enumerate()
    {
        let c = make_m5_candle_on(&eth, i as i64, p);
        eth_entry = s
            .on_closed_candle(&c, Regime::Range, Decimal::ZERO, Decimal::new(1000, 0))
            .or(eth_entry);
    }
    assert_eq!(
        eth_entry
            .expect("ETH entry intent must be independent of BTC state")
            .kind,
        IntentKind::EnterLong
    );
    assert!(s.symbol_state(&eth).expect("ETH state").pending_entry);
    assert_eq!(s.symbol_state(&eth).unwrap().entry_price, None);

    // Fills on one symbol must not mutate the other symbol's state.
    s.on_fill(&eth, Side::Buy, Decimal::new(2_800, 0), Decimal::ONE);
    assert_eq!(
        s.symbol_state(&eth).unwrap().entry_price,
        Some(Decimal::new(2_800, 0))
    );
    assert_eq!(s.symbol_state(&btc).unwrap().entry_price, None);
    assert!(s.symbol_state(&btc).unwrap().pending_entry);

    // A flat ETH sell must not clear BTC's pending-entry state.
    s.on_fill(&eth, Side::Sell, Decimal::new(2_800, 0), Decimal::ZERO);
    assert!(s.symbol_state(&btc).unwrap().pending_entry);
}

#[test]
fn strategy_b_sizes_non_gbp_notional_in_gbp() {
    let sol = Symbol::parse("SOL/USD").unwrap();
    let fx_rate = Decimal::new(4, 1); // 0.4 GBP per USD
    let mut fx = ballast_engine::fx::GbpFxRates::new();
    fx.set(sol.clone(), fx_rate);

    let cfg = RangeMeanReversionConfig {
        bb_period: 5,
        rsi_period: 5,
        max_hold_bars: 3,
        ..RangeMeanReversionConfig::default()
    };
    let mut s = RangeMeanReversionStrategy::new_with_fx(cfg, fx);

    let mut entry = None;
    let mut close = Decimal::ZERO;
    for (i, &p) in [100, 100, 100, 100, 100, 100, 80].iter().enumerate() {
        let c = make_m5_candle_on(&sol, i as i64, p);
        close = c.close;
        if let Some(intent) =
            s.on_closed_candle(&c, Regime::Range, Decimal::ZERO, Decimal::new(1000, 0))
        {
            entry = Some(intent);
            break;
        }
    }
    let intent = entry.expect("SOL entry intent");
    assert_eq!(intent.kind, IntentKind::EnterLong);

    // Target notional is 25% of equity (£250) in GBP, not in USD.
    let gbp_notional = intent.quantity * close * fx_rate;
    assert_eq!(gbp_notional, Decimal::new(250, 0));
    // The USD notional is larger than the GBP target, proving conversion.
    assert!(intent.quantity * close > Decimal::new(250, 0));
}

#[test]
fn strategy_b_intra_bar_hard_stop_exits_without_waiting_for_the_close() {
    use ballast_engine::signal::Side;

    let sym = Symbol::parse("BTC/GBP").unwrap();
    let mut s = RangeMeanReversionStrategy::default();
    let t0 = Utc.with_ymd_and_hms(2026, 12, 1, 0, 0, 0).unwrap();

    // Position opened at 50,000: the 2% hard stop sits at 49,000.
    s.on_fill(&sym, Side::Buy, Decimal::new(50_000, 0), Decimal::new(1, 2));

    // A tick above the stop inside an open bar does nothing.
    assert!(s
        .on_tick(
            &sym,
            Decimal::new(49_500, 0),
            Decimal::new(1, 2),
            t0 + Duration::minutes(3)
        )
        .is_none());

    // A tick through the hard stop emits a marketable exit before any close.
    let intent = s
        .on_tick(
            &sym,
            Decimal::new(48_900, 0),
            Decimal::new(1, 2),
            t0 + Duration::minutes(4),
        )
        .expect("intra-bar hard-stop breach must exit");
    assert_eq!(intent.kind, IntentKind::ExitLong);
    assert_eq!(intent.order_type, OrderType::Market);
    assert!(!intent.post_only);
    assert_eq!(intent.limit_price, None);
    assert_eq!(intent.quantity, Decimal::new(1, 2));

    // The exit is now pending: no second intent is stacked.
    assert!(s
        .on_tick(
            &sym,
            Decimal::new(48_000, 0),
            Decimal::new(1, 2),
            t0 + Duration::minutes(5)
        )
        .is_none());
    assert!(s.has_pending_exit(&sym));
}

#[test]
fn strategy_b_rehydrated_state_keeps_hard_and_time_stops_without_warmup() {
    use ballast_engine::strategy::SymbolTradeState;

    let sym = Symbol::parse("BTC/GBP").unwrap();
    let t0 = Utc.with_ymd_and_hms(2026, 12, 1, 0, 0, 0).unwrap();
    let base_state = SymbolTradeState {
        entry_price: Some(Decimal::new(50_000, 0)),
        peak_since_entry: None,
        pending_entry: false,
        pending_exit: false,
        bars_held: 5,
    };
    let mut s = RangeMeanReversionStrategy::new(RangeMeanReversionConfig::default());
    s.rehydrate_symbol_states(vec![(sym.clone(), base_state.clone())]);
    assert_eq!(s.symbol_states().len(), 1);
    assert_eq!(
        s.symbol_state(&sym).unwrap().entry_price,
        Some(Decimal::new(50_000, 0))
    );
    assert_eq!(s.symbol_state(&sym).unwrap().bars_held, 5);

    let below_stop = ClosedCandle {
        symbol: sym.clone(),
        interval: CandleInterval::M5,
        open_time: t0,
        close_time: t0 + Duration::minutes(5),
        open: Decimal::new(49_000, 0),
        high: Decimal::new(49_100, 0),
        low: Decimal::new(48_000, 0),
        close: Decimal::new(48_400, 0),
        volume: Decimal::ONE,
    };
    let intent = s
        .on_closed_candle(
            &below_stop,
            Regime::Range,
            Decimal::new(1, 2),
            Decimal::new(1000, 0),
        )
        .expect("rehydrated hard stop must exit on the first post-restart candle");
    assert_eq!(intent.kind, IntentKind::ExitLong);

    let above_stop = ClosedCandle {
        open_time: t0 + Duration::minutes(5),
        close_time: t0 + Duration::minutes(10),
        open: Decimal::new(49_600, 0),
        high: Decimal::new(49_800, 0),
        low: Decimal::new(49_500, 0),
        close: Decimal::new(49_700, 0),
        ..below_stop.clone()
    };
    let mut s2 = RangeMeanReversionStrategy::new(RangeMeanReversionConfig::default());
    s2.rehydrate_symbol_states(vec![(sym.clone(), base_state.clone())]);
    assert!(s2
        .on_closed_candle(
            &above_stop,
            Regime::Range,
            Decimal::new(1, 2),
            Decimal::new(1000, 0),
        )
        .is_none());

    let aged_state = SymbolTradeState {
        bars_held: 17,
        ..base_state.clone()
    };
    let mut s3 = RangeMeanReversionStrategy::new(RangeMeanReversionConfig::default());
    s3.rehydrate_symbol_states(vec![(sym.clone(), aged_state)]);
    let time_exit = s3
        .on_closed_candle(
            &above_stop,
            Regime::Range,
            Decimal::new(1, 2),
            Decimal::new(1000, 0),
        )
        .expect("time stop must survive restart");
    assert_eq!(time_exit.kind, IntentKind::ExitLong);

    let pending_state = SymbolTradeState {
        pending_exit: true,
        ..base_state
    };
    let mut s4 = RangeMeanReversionStrategy::new(RangeMeanReversionConfig::default());
    s4.rehydrate_symbol_states(vec![(sym.clone(), pending_state)]);
    assert!(s4.has_pending_exit(&sym));
    assert!(s4
        .on_tick(
            &sym,
            Decimal::new(47_000, 0),
            Decimal::new(1, 2),
            t0 + Duration::minutes(10)
        )
        .is_none());
}

/// Strategy B's expected move is the reversion distance to the band mid, in
/// whole basis points, computed from the same close the gate will price.
#[test]
fn strategy_b_expected_move_is_the_band_mid_reversion_distance() {
    use ballast_engine::regime::Regime;
    use ballast_engine::strategy::range_mean_reversion::{
        RangeMeanReversionConfig, RangeMeanReversionStrategy,
    };
    use ballast_engine::strategy::{ClosedCandle, IntentKind, Strategy};
    use ballast_engine::{CandleInterval, Symbol};
    use chrono::{Duration, TimeZone, Utc};
    use rust_decimal::Decimal;

    let cfg = RangeMeanReversionConfig {
        bb_period: 5,
        rsi_period: 5,
        max_hold_bars: 3,
        ..RangeMeanReversionConfig::default()
    };
    let mut s = RangeMeanReversionStrategy::new(cfg);
    let t0 = Utc.with_ymd_and_hms(2026, 12, 1, 0, 0, 0).unwrap();
    let mut entry = None;
    for (i, close) in [100i64, 100, 100, 100, 100, 96].into_iter().enumerate() {
        let open_time = t0 + Duration::minutes(i as i64 * 5);
        let c = ClosedCandle {
            symbol: Symbol::parse("BTC/GBP").unwrap(),
            interval: CandleInterval::M5,
            open_time,
            close_time: open_time + Duration::minutes(5),
            open: Decimal::from(close),
            high: Decimal::from(close) + Decimal::new(1, 1),
            low: Decimal::from(close) - Decimal::new(1, 1),
            close: Decimal::from(close),
            volume: Decimal::new(5, 0),
        };
        if let Some(intent) =
            s.on_closed_candle(&c, Regime::Range, Decimal::ZERO, Decimal::new(1000, 0))
        {
            if intent.kind == IntentKind::EnterLong {
                entry = Some(intent.expected_move_bps);
            }
        }
    }
    let expected_move = entry.expect("dip below the lower band emits an entry");
    // Last five closes: [100,100,100,100,96] -> mid 99.2, stdev 1.6, lower 96.0.
    // (99.2 - 96) / 96 * 10,000 = 333.33 bps -> truncated to 333.
    assert_eq!(expected_move, 333);
}

fn fixture_b_candles(raw: &str) -> Vec<ClosedCandle> {
    use ballast_engine::adapter::mock::FixtureMockAdapter;
    use ballast_engine::strategy::CandleAggregator;
    use ballast_engine::MarketDataAdapter;
    let adapter = FixtureMockAdapter::new();
    raw.lines()
        .filter(|l| !l.trim().is_empty())
        .flat_map(|line| adapter.parse_ws_message(line).unwrap())
        .filter_map(|ev| CandleAggregator::accept(&ev))
        .collect()
}

#[test]
fn strategy_b_fixture_drives_entry_and_exit() {
    let cfg = RangeMeanReversionConfig {
        bb_period: 5,
        rsi_period: 5,
        max_hold_bars: 3,
        ..RangeMeanReversionConfig::default()
    };
    let candles = fixture_b_candles(include_str!("fixtures/strategy_b/range_entry_exit.jsonl"));
    assert_eq!(candles.len(), 8);
    let mut s = RangeMeanReversionStrategy::new(cfg);
    let mut pos = Decimal::ZERO;
    let mut kinds = Vec::new();
    for c in &candles {
        if let Some(intent) = s.on_closed_candle(c, Regime::Range, pos, Decimal::new(1000, 0)) {
            kinds.push(intent.kind);
            pos = if intent.kind == IntentKind::EnterLong {
                intent.quantity
            } else {
                Decimal::ZERO
            };
        }
    }
    assert!(kinds.contains(&IntentKind::EnterLong));
    assert!(kinds.contains(&IntentKind::ExitLong));
}

#[test]
fn strategy_b_exit_uses_separate_fixture_without_entry_warmup() {
    use ballast_engine::strategy::SymbolTradeState;

    let sym = Symbol::parse("BTC/GBP").unwrap();
    let state = SymbolTradeState {
        entry_price: Some(Decimal::new(50_000, 0)),
        peak_since_entry: Some(Decimal::new(50_000, 0)),
        pending_entry: false,
        pending_exit: false,
        bars_held: 0,
    };
    let mut s = RangeMeanReversionStrategy::new(RangeMeanReversionConfig::default());
    s.rehydrate_symbol_states(vec![(sym.clone(), state)]);
    let candles = fixture_b_candles(include_str!("fixtures/strategy_b/range_exit_only.jsonl"));
    assert_eq!(candles.len(), 1);
    let intent = s
        .on_closed_candle(
            &candles[0],
            Regime::Range,
            Decimal::new(1, 2),
            Decimal::new(1000, 0),
        )
        .expect("rehydrated position must exit on the exit-only fixture without entry warmup");
    assert_eq!(intent.kind, IntentKind::ExitLong);
    assert_eq!(intent.order_type, OrderType::Market);
}

#[test]
fn strategy_b_chaos_and_illiquid_with_open_position_hold_and_still_protect() {
    use ballast_engine::signal::Side;

    let sym = Symbol::parse("BTC/GBP").unwrap();
    let t0 = Utc.with_ymd_and_hms(2026, 12, 1, 0, 0, 0).unwrap();
    for regime in [Regime::Chaos, Regime::Illiquid] {
        let mut s = RangeMeanReversionStrategy::new(RangeMeanReversionConfig::default());
        s.on_fill(&sym, Side::Buy, Decimal::new(50_000, 0), Decimal::new(1, 2));

        let benign = ClosedCandle {
            symbol: sym.clone(),
            interval: CandleInterval::M5,
            open_time: t0,
            close_time: t0 + Duration::minutes(5),
            open: Decimal::new(50_000, 0),
            high: Decimal::new(50_050, 0),
            low: Decimal::new(49_950, 0),
            close: Decimal::new(50_000, 0),
            volume: Decimal::ONE,
        };
        assert!(
            s.on_closed_candle(&benign, regime, Decimal::new(1, 2), Decimal::new(1000, 0))
                .is_none(),
            "stress regime must not add to an open position"
        );

        let crash = ClosedCandle {
            open_time: t0 + Duration::minutes(5),
            close_time: t0 + Duration::minutes(10),
            open: Decimal::new(49_000, 0),
            high: Decimal::new(49_050, 0),
            low: Decimal::new(47_990, 0),
            close: Decimal::new(48_000, 0),
            ..benign.clone()
        };
        let intent = s
            .on_closed_candle(&crash, regime, Decimal::new(1, 2), Decimal::new(1000, 0))
            .expect("protective hard stop must still fire in a stress regime");
        assert_eq!(intent.kind, IntentKind::ExitLong);
    }
}

#[test]
fn strategy_b_unclosed_dip_bar_is_rejected_on_the_strategy_path() {
    use ballast_engine::domain::MarketEvent;
    use ballast_engine::strategy::CandleAggregator;
    use chrono::{Duration as ChronoDur, TimeZone};

    let cfg = RangeMeanReversionConfig {
        bb_period: 5,
        rsi_period: 5,
        max_hold_bars: 3,
        ..RangeMeanReversionConfig::default()
    };
    let mut s = RangeMeanReversionStrategy::new(cfg);
    let sym = Symbol::parse("BTC/GBP").unwrap();
    let t0 = Utc.with_ymd_and_hms(2026, 12, 1, 0, 0, 0).unwrap();
    let event = |idx: i64, close: i64, closed: bool| MarketEvent::Candle {
        symbol: sym.clone(),
        interval: CandleInterval::M5,
        open_time: t0 + ChronoDur::minutes(idx * 5),
        close_time: t0 + ChronoDur::minutes((idx + 1) * 5),
        open: Decimal::from(close),
        high: Decimal::from(close + 1),
        low: Decimal::from(close - 1),
        close: Decimal::from(close),
        volume: Decimal::new(5, 0),
        closed,
    };

    for i in 0..5i64 {
        let ev = event(i, 100, true);
        let candle = CandleAggregator::accept(&ev).expect("closed warmup candle");
        assert!(s
            .on_closed_candle(&candle, Regime::Range, Decimal::ZERO, Decimal::new(1000, 0))
            .is_none());
    }

    let unclosed = event(5, 90, false);
    assert!(
        CandleAggregator::accept(&unclosed).is_none(),
        "CandleAggregator must reject the forming dip bar"
    );
    let closed = event(5, 90, true);
    let candle = CandleAggregator::accept(&closed).expect("closed dip bar");
    let intent = s
        .on_closed_candle(&candle, Regime::Range, Decimal::ZERO, Decimal::new(1000, 0))
        .expect("closed dip bar emits an entry");
    assert_eq!(intent.kind, IntentKind::EnterLong);
}

#[test]
fn strategy_b_cost_gate_rejects_shallow_dip_and_accepts_deep_dip_at_2_5x() {
    use ballast_engine::audit::AuditEvent;
    use ballast_engine::domain::{BookLevel, MarketEvent};
    use ballast_engine::paper_broker::{PaperFillBroker, VenueFeeSchedule};
    use ballast_engine::risk::{DailyControlsConfig, RiskManager};
    use ballast_engine::strategy::{route_intent_to_paper_broker, Intent};
    use ballast_engine::{Allowlist, KillSwitch, MemoryAuditLog, RiskLimits};
    use chrono::TimeZone;

    assert_eq!(
        DailyControlsConfig::default().cost_gate_multiplier_tenths,
        25,
        "cost gate must stay at 2.5x round-trip cost"
    );
    let fee = VenueFeeSchedule {
        maker_bps: Decimal::new(40, 0),
        taker_bps: Decimal::new(80, 0),
        default_slippage_bps: Decimal::new(5, 0),
    };
    let round_trip = fee.round_trip_cost_bps();
    assert_eq!(round_trip, 180);

    let cfg = RangeMeanReversionConfig {
        bb_period: 5,
        rsi_period: 5,
        max_hold_bars: 3,
        ..RangeMeanReversionConfig::default()
    };
    let build = |dip: i64| -> Intent {
        let mut s = RangeMeanReversionStrategy::new(cfg.clone());
        let prices = [100, 100, 100, 100, 100, dip];
        let mut found = None;
        for (i, &p) in prices.iter().enumerate() {
            let c = make_m5_candle(i as i64, p);
            if let Some(intent) =
                s.on_closed_candle(&c, Regime::Range, Decimal::ZERO, Decimal::new(1000, 0))
            {
                if intent.kind == IntentKind::EnterLong {
                    found = Some(intent);
                }
            }
        }
        found.expect("dip emits a range entry")
    };
    let shallow = build(96);
    let deep = build(90);
    assert!(
        (300..350).contains(&shallow.expected_move_bps),
        "shallow dip move {} should be ~333 bps",
        shallow.expected_move_bps
    );
    assert!(
        shallow.expected_move_bps < 450,
        "shallow dip must not clear the 2.5x gate"
    );
    assert!(
        deep.expected_move_bps > 450,
        "deep dip move {} must clear the 2.5x gate",
        deep.expected_move_bps
    );

    let sym = Symbol::parse("BTC/GBP").unwrap();
    let t0 = Utc.with_ymd_and_hms(2026, 12, 1, 0, 0, 0).unwrap();
    let broker = PaperFillBroker::new("kraken", Decimal::new(1000, 0), fee);
    broker.set_latency_ms(0);
    broker.on_market_event(&MarketEvent::BookSnapshot {
        symbol: sym,
        timestamp: t0,
        bids: vec![BookLevel {
            price: Decimal::new(50, 0),
            quantity: Decimal::ONE,
        }],
        asks: vec![BookLevel {
            price: Decimal::new(200, 0),
            quantity: Decimal::ONE,
        }],
        sequence: 1,
    });

    let allowlist = Allowlist::example_liquid_crypto();
    let ks = KillSwitch::clear("cost gate").unwrap();
    let mut rm = RiskManager::new(
        RiskLimits::scaffold_defaults(),
        DailyControlsConfig::default(),
        chrono::NaiveDate::from_ymd_opt(2026, 12, 1).unwrap(),
    );
    let mut audit = MemoryAuditLog::new();
    assert!(rm
        .check_cost_gate(449, round_trip, "below", &mut audit, "t")
        .is_err());
    assert!(rm
        .check_cost_gate(450, round_trip, "at-boundary", &mut audit, "t")
        .is_ok());

    let err = route_intent_to_paper_broker(
        &shallow, &allowlist, &ks, &mut rm, &broker, &mut audit, round_trip, 0, 30_000, 0,
    )
    .unwrap_err();
    assert!(err.contains("cost gate"), "unexpected rejection: {err}");
    assert!(audit.events().iter().any(|e| matches!(
        e,
        AuditEvent::RiskRejection { code, .. } if code == "cost_gate"
    )));

    let oid = route_intent_to_paper_broker(
        &deep, &allowlist, &ks, &mut rm, &broker, &mut audit, round_trip, 0, 30_000, 0,
    )
    .expect("deep dip clears the cost gate");
    assert!(oid.starts_with("paper-"));
}
