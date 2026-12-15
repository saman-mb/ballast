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

fn make_h1_candle_on(symbol: &Symbol, idx: i64, close: i64) -> ClosedCandle {
    let t0 = Utc.with_ymd_and_hms(2026, 12, 1, 0, 0, 0).unwrap() + Duration::hours(idx);
    ClosedCandle {
        symbol: symbol.clone(),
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
fn strategy_a_per_symbol_state_isolation() {
    use ballast_engine::signal::Side;

    let cfg = TrendBreakoutConfig {
        fast_lookback: 5,
        slow_lookback: 10,
        adx_period: 5,
        adx_min: Decimal::new(10, 0),
        atr_period: 5,
        max_hold_bars: 3,
        ..TrendBreakoutConfig::default()
    };
    let btc = Symbol::parse("BTC/GBP").unwrap();
    let eth = Symbol::parse("ETH/GBP").unwrap();
    let mut s = TrendBreakoutStrategy::new(cfg);

    // BTC breakout sets BTC-only pending-entry state.
    let mut btc_entry = None;
    for i in 0..12 {
        let c = make_h1_candle_on(&btc, i, 50_000 + i * 100);
        btc_entry = s
            .on_closed_candle(&c, Regime::Trend, Decimal::ZERO, Decimal::new(1000, 0))
            .or(btc_entry);
    }
    assert_eq!(
        btc_entry.expect("BTC entry intent").kind,
        IntentKind::EnterLong
    );
    assert!(s.symbol_state(&btc).expect("BTC state").pending_entry);

    // ETH's own breakout must still fire: BTC's pending/entry state must not
    // block a different symbol.
    let mut eth_entry = None;
    for i in 0..12 {
        let c = make_h1_candle_on(&eth, i, 3_000 + i * 20);
        eth_entry = s
            .on_closed_candle(&c, Regime::Trend, Decimal::ZERO, Decimal::new(1000, 0))
            .or(eth_entry);
    }
    assert_eq!(
        eth_entry
            .expect("ETH entry intent must be independent of BTC state")
            .kind,
        IntentKind::EnterLong
    );
    let eth_state = s.symbol_state(&eth).expect("ETH state");
    assert!(eth_state.pending_entry);
    assert_eq!(eth_state.entry_price, None);
    assert!(s.symbol_state(&btc).unwrap().pending_entry);

    // Fills on one symbol must not mutate the other symbol's state.
    s.on_fill(&eth, Side::Buy, Decimal::new(3_100, 0), Decimal::ONE);
    assert_eq!(
        s.symbol_state(&eth).unwrap().entry_price,
        Some(Decimal::new(3_100, 0))
    );
    assert_eq!(s.symbol_state(&btc).unwrap().entry_price, None);

    s.on_fill(&btc, Side::Buy, Decimal::new(50_100, 0), Decimal::ONE);
    assert_eq!(
        s.symbol_state(&btc).unwrap().entry_price,
        Some(Decimal::new(50_100, 0))
    );

    // A flat ETH sell must not clear BTC's entry state.
    s.on_fill(&eth, Side::Sell, Decimal::new(3_000, 0), Decimal::ZERO);
    assert_eq!(
        s.symbol_state(&btc).unwrap().entry_price,
        Some(Decimal::new(50_100, 0))
    );
}

#[test]
fn strategy_a_sizes_non_gbp_notional_in_gbp() {
    let sol = Symbol::parse("SOL/USD").unwrap();
    let cfg = TrendBreakoutConfig {
        fast_lookback: 5,
        slow_lookback: 10,
        adx_period: 5,
        adx_min: Decimal::new(10, 0),
        atr_period: 5,
        max_hold_bars: 3,
        ..TrendBreakoutConfig::default()
    };
    let fx_rate = Decimal::new(5, 1); // 0.5 GBP per USD
    let mut fx = ballast_engine::fx::GbpFxRates::new();
    fx.set(sol.clone(), fx_rate);

    let mut s = TrendBreakoutStrategy::new_with_fx(cfg, fx);
    let mut entry = None;
    let mut close = Decimal::ZERO;
    for i in 0..12 {
        let t0 = Utc.with_ymd_and_hms(2026, 12, 1, 0, 0, 0).unwrap() + Duration::hours(i);
        let c = ClosedCandle {
            symbol: sol.clone(),
            interval: CandleInterval::H1,
            open_time: t0,
            close_time: t0 + Duration::hours(1),
            open: Decimal::from(100 + i * 2 - 1),
            high: Decimal::from(100 + i * 2 + 1),
            low: Decimal::from(100 + i * 2 - 1),
            close: Decimal::from(100 + i * 2),
            volume: Decimal::ONE,
        };
        close = c.close;
        if let Some(intent) =
            s.on_closed_candle(&c, Regime::Trend, Decimal::ZERO, Decimal::new(1000, 0))
        {
            entry = Some(intent);
            break;
        }
    }
    let intent = entry.expect("SOL entry intent");
    assert_eq!(intent.kind, IntentKind::EnterLong);

    let gbp_notional = intent.quantity * close * fx_rate;
    assert!(gbp_notional > Decimal::ZERO);
    // GBP cap respected after conversion.
    assert!(gbp_notional <= Decimal::new(500, 0));
    // The USD notional exceeds the GBP cap, so the conversion is load-bearing:
    // a 1:1 treatment would size the position at half.
    assert!(intent.quantity * close > Decimal::new(500, 0));
}

#[test]
fn strategy_a_intra_bar_hard_and_trailing_stops_fire_on_ticks() {
    use ballast_engine::signal::Side;

    let sym = Symbol::parse("BTC/GBP").unwrap();
    let t0 = Utc.with_ymd_and_hms(2026, 12, 1, 0, 0, 0).unwrap();
    let mut s = TrendBreakoutStrategy::new(TrendBreakoutConfig {
        atr_period: 4,
        adx_period: 4,
        ..TrendBreakoutConfig::default()
    });

    // Position opened at 50,000: the 3% hard stop sits at 48,500.
    s.on_fill(&sym, Side::Buy, Decimal::new(50_000, 0), Decimal::new(1, 2));

    // Warm the trailing ATR stop on tight closed candles (range 20, so
    // trailing = peak 50,010 - 2*ATR 20 = 50,010 - 40 = 49,970).
    for i in 0..5 {
        let c = make_h1_candle(i, 50_000);
        assert!(s
            .on_closed_candle(&c, Regime::Trend, Decimal::new(1, 2), Decimal::new(1000, 0))
            .is_none());
    }

    // A tick through the trailing stop (but far above the hard stop) exits
    // intra-bar with a marketable order, without waiting for the close.
    let intent = s
        .on_tick(
            &sym,
            Decimal::new(49_950, 0),
            Decimal::new(1, 2),
            t0 + Duration::minutes(125),
        )
        .expect("intra-bar trailing-stop breach must exit");
    assert_eq!(intent.kind, IntentKind::ExitLong);
    assert_eq!(intent.order_type, OrderType::Market);
    assert!(!intent.post_only);

    // Hard stop alone also fires intra-bar on a fresh position.
    let mut s2 = TrendBreakoutStrategy::new(TrendBreakoutConfig::default());
    s2.on_fill(&sym, Side::Buy, Decimal::new(50_000, 0), Decimal::new(1, 2));
    let hard = s2
        .on_tick(
            &sym,
            Decimal::new(48_000, 0),
            Decimal::new(1, 2),
            t0 + Duration::minutes(130),
        )
        .expect("intra-bar hard-stop breach must exit");
    assert_eq!(hard.order_type, OrderType::Market);

    // Above both stops: nothing fires.
    let mut s3 = TrendBreakoutStrategy::new(TrendBreakoutConfig::default());
    s3.on_fill(&sym, Side::Buy, Decimal::new(50_000, 0), Decimal::new(1, 2));
    assert!(s3
        .on_tick(
            &sym,
            Decimal::new(49_900, 0),
            Decimal::new(1, 2),
            t0 + Duration::minutes(135)
        )
        .is_none());
}

#[test]
fn strategy_a_rehydrated_state_keeps_hard_and_time_stops_without_warmup() {
    use ballast_engine::strategy::SymbolTradeState;

    let sym = Symbol::parse("BTC/GBP").unwrap();
    let t0 = Utc.with_ymd_and_hms(2026, 12, 1, 0, 0, 0).unwrap();
    let base_state = SymbolTradeState {
        entry_price: Some(Decimal::new(50_000, 0)),
        peak_since_entry: Some(Decimal::new(50_200, 0)),
        pending_entry: false,
        pending_exit: false,
        bars_held: 5,
    };
    let mut s = TrendBreakoutStrategy::new(TrendBreakoutConfig::default());
    s.rehydrate_symbol_states(vec![(sym.clone(), base_state.clone())]);
    assert_eq!(s.symbol_states().len(), 1);
    assert_eq!(
        s.symbol_state(&sym).unwrap().entry_price,
        Some(Decimal::new(50_000, 0))
    );
    assert_eq!(s.symbol_state(&sym).unwrap().bars_held, 5);

    let below_stop = ClosedCandle {
        symbol: sym.clone(),
        interval: CandleInterval::H1,
        open_time: t0,
        close_time: t0 + Duration::hours(1),
        open: Decimal::new(49_000, 0),
        high: Decimal::new(49_100, 0),
        low: Decimal::new(48_000, 0),
        close: Decimal::new(48_400, 0),
        volume: Decimal::ONE,
    };
    let intent = s
        .on_closed_candle(
            &below_stop,
            Regime::Trend,
            Decimal::new(1, 2),
            Decimal::new(1000, 0),
        )
        .expect("rehydrated hard stop must exit on the first post-restart candle");
    assert_eq!(intent.kind, IntentKind::ExitLong);

    // Above the stored entry's 3% stop: no exit (entry must not fall back to 0).
    let above_stop = ClosedCandle {
        open_time: t0 + Duration::hours(1),
        close_time: t0 + Duration::hours(2),
        open: Decimal::new(49_600, 0),
        high: Decimal::new(49_800, 0),
        low: Decimal::new(49_500, 0),
        close: Decimal::new(49_700, 0),
        ..below_stop.clone()
    };
    let mut s2 = TrendBreakoutStrategy::new(TrendBreakoutConfig::default());
    s2.rehydrate_symbol_states(vec![(sym.clone(), base_state.clone())]);
    assert!(s2
        .on_closed_candle(
            &above_stop,
            Regime::Trend,
            Decimal::new(1, 2),
            Decimal::new(1000, 0),
        )
        .is_none());

    // bars_held survives restart and still triggers the time stop.
    let aged_state = SymbolTradeState {
        bars_held: 23,
        ..base_state.clone()
    };
    let mut s3 = TrendBreakoutStrategy::new(TrendBreakoutConfig::default());
    s3.rehydrate_symbol_states(vec![(sym.clone(), aged_state)]);
    let time_exit = s3
        .on_closed_candle(
            &above_stop,
            Regime::Trend,
            Decimal::new(1, 2),
            Decimal::new(1000, 0),
        )
        .expect("time stop must survive restart");
    assert_eq!(time_exit.kind, IntentKind::ExitLong);

    // Pending flags survive restart.
    let pending_state = SymbolTradeState {
        pending_exit: true,
        pending_entry: true,
        ..base_state
    };
    let mut s4 = TrendBreakoutStrategy::new(TrendBreakoutConfig::default());
    s4.rehydrate_symbol_states(vec![(sym.clone(), pending_state)]);
    assert!(s4.has_pending_exit(&sym));
    assert!(s4.symbol_state(&sym).unwrap().pending_entry);
    assert!(s4
        .on_tick(
            &sym,
            Decimal::new(47_000, 0),
            Decimal::new(1, 2),
            t0 + Duration::hours(2)
        )
        .is_none());
}

fn candle_with(idx: i64, high: i64, low: i64, close: i64) -> ClosedCandle {
    let t0 = Utc.with_ymd_and_hms(2026, 12, 1, 0, 0, 0).unwrap() + Duration::hours(idx);
    ClosedCandle {
        symbol: Symbol::parse("BTC/GBP").unwrap(),
        interval: CandleInterval::H1,
        open_time: t0,
        close_time: t0 + Duration::hours(1),
        open: Decimal::from(close),
        high: Decimal::from(high),
        low: Decimal::from(low),
        close: Decimal::from(close),
        volume: Decimal::new(10, 0),
    }
}

/// `expected_move_bps` must be the breakout's own measured move (the channel
/// it broke, base to close), not a hardcoded 250 that a calm market can
/// "clear" while paying retail taker fees.
#[test]
fn strategy_a_expected_move_is_the_broken_channel_measured_move() {
    let cfg = TrendBreakoutConfig {
        fast_lookback: 5,
        slow_lookback: 10,
        adx_period: 5,
        adx_min: Decimal::new(10, 0),
        atr_period: 5,
        max_hold_bars: 3,
        ..TrendBreakoutConfig::default()
    };
    let mut s = TrendBreakoutStrategy::new(cfg.clone());

    // Ten rising bars, each with a 500-point wick below the close, so the
    // 10-bar Donchian channel spans 49,500..50,910. Early warmup breakouts are
    // rejected so the strategy stays flat into the bar under test.
    for i in 0..10i64 {
        let close = 50_000 + i * 100;
        let c = candle_with(i, close + 10, close - 500, close);
        if let Some(intent) =
            s.on_closed_candle(&c, Regime::Trend, Decimal::ZERO, Decimal::new(1000, 0))
        {
            s.on_reject(&intent.symbol, intent.kind);
        }
    }
    // Breakout bar closes at 50,950 above the 50,910 upper band.
    let breakout = candle_with(10, 50_960, 50_940, 50_950);
    let intent = s
        .on_closed_candle(
            &breakout,
            Regime::Trend,
            Decimal::ZERO,
            Decimal::new(1000, 0),
        )
        .expect("breakout bar emits an entry");
    assert_eq!(intent.kind, IntentKind::EnterLong);
    // (50,950 - 49,500) / 49,500 * 10,000 = 292 bps.
    assert_eq!(intent.expected_move_bps, 292);
    assert_ne!(
        intent.expected_move_bps, 250,
        "the 250 bps placeholder must be gone"
    );
}

/// A calm breakout has a narrow channel and therefore a tiny measured move; a
/// volatile breakout has a wide one. The cost gate can then reject the calm
/// entry against retail fees instead of being handed a fixed 250 bps claim.
#[test]
fn strategy_a_expected_move_scales_with_channel_volatility() {
    let cfg = TrendBreakoutConfig {
        fast_lookback: 5,
        slow_lookback: 10,
        adx_period: 5,
        adx_min: Decimal::new(10, 0),
        atr_period: 5,
        max_hold_bars: 3,
        ..TrendBreakoutConfig::default()
    };
    let run = |wick: i64| -> Option<i64> {
        let mut s = TrendBreakoutStrategy::new(cfg.clone());
        for i in 0..10i64 {
            let close = 50_000 + i * 100;
            let c = candle_with(i, close + 10, close - wick, close);
            if let Some(intent) =
                s.on_closed_candle(&c, Regime::Trend, Decimal::ZERO, Decimal::new(1000, 0))
            {
                s.on_reject(&intent.symbol, intent.kind);
            }
        }
        let breakout = candle_with(10, 50_960, 50_940, 50_950);
        s.on_closed_candle(
            &breakout,
            Regime::Trend,
            Decimal::ZERO,
            Decimal::new(1000, 0),
        )
        .map(|i| i.expected_move_bps)
    };
    let calm = run(20).expect("calm breakout still emits an intent");
    let volatile = run(2_000).expect("volatile breakout still emits an intent");
    // Calm: (50,950 - 49,980) / 49,980 * 10,000 = 194 bps, below the old fixed
    // 250 claim and far below Kraken's 2.5 x 180 bps gate.
    assert!((150..250).contains(&calm), "calm measured move: {calm}");
    // Volatile: (50,950 - 48,000) / 48,000 * 10,000 = 614 bps, which clears it.
    assert!(
        volatile > 450,
        "volatile measured move clears the gate: {volatile}"
    );
    assert!(volatile > calm);
}

fn fixture_a_candles(raw: &str) -> Vec<ClosedCandle> {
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
fn strategy_a_fixture_drives_entry_and_exit() {
    let cfg = TrendBreakoutConfig {
        fast_lookback: 5,
        slow_lookback: 10,
        adx_period: 5,
        adx_min: Decimal::new(10, 0),
        atr_period: 5,
        max_hold_bars: 3,
        ..TrendBreakoutConfig::default()
    };
    let candles = fixture_a_candles(include_str!("fixtures/strategy_a/trend_entry_exit.jsonl"));
    assert_eq!(candles.len(), 12);
    let mut s = TrendBreakoutStrategy::new(cfg);
    let mut pos = Decimal::ZERO;
    let mut kinds = Vec::new();
    for c in &candles {
        if let Some(intent) = s.on_closed_candle(c, Regime::Trend, pos, Decimal::new(1000, 0)) {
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
fn strategy_a_exit_uses_separate_fixture_without_entry_warmup() {
    use ballast_engine::signal::Side;

    let sym = Symbol::parse("BTC/GBP").unwrap();
    let mut s = TrendBreakoutStrategy::default();
    s.on_fill(&sym, Side::Buy, Decimal::new(50_000, 0), Decimal::new(1, 2));
    let candles = fixture_a_candles(include_str!("fixtures/strategy_a/trend_exit_only.jsonl"));
    assert_eq!(candles.len(), 1);
    let intent = s
        .on_closed_candle(
            &candles[0],
            Regime::Trend,
            Decimal::new(1, 2),
            Decimal::new(1000, 0),
        )
        .expect("rehydrated position must exit on the exit-only fixture without entry warmup");
    assert_eq!(intent.kind, IntentKind::ExitLong);
    assert_eq!(intent.order_type, OrderType::Market);
}

#[test]
fn strategy_a_chaos_and_illiquid_with_open_position_hold_and_still_protect() {
    use ballast_engine::signal::Side;

    let sym = Symbol::parse("BTC/GBP").unwrap();
    let t0 = Utc.with_ymd_and_hms(2026, 12, 1, 0, 0, 0).unwrap();
    for regime in [Regime::Chaos, Regime::Illiquid] {
        let mut s = TrendBreakoutStrategy::new(TrendBreakoutConfig::default());
        s.on_fill(&sym, Side::Buy, Decimal::new(50_000, 0), Decimal::new(1, 2));

        let benign = ClosedCandle {
            symbol: sym.clone(),
            interval: CandleInterval::H1,
            open_time: t0,
            close_time: t0 + Duration::hours(1),
            open: Decimal::new(50_000, 0),
            high: Decimal::new(50_100, 0),
            low: Decimal::new(49_900, 0),
            close: Decimal::new(50_000, 0),
            volume: Decimal::ONE,
        };
        assert!(
            s.on_closed_candle(&benign, regime, Decimal::new(1, 2), Decimal::new(1000, 0))
                .is_none(),
            "stress regime must not add to an open position"
        );

        let crash = ClosedCandle {
            open_time: t0 + Duration::hours(1),
            close_time: t0 + Duration::hours(2),
            open: Decimal::new(48_000, 0),
            high: Decimal::new(48_100, 0),
            low: Decimal::new(46_900, 0),
            close: Decimal::new(47_000, 0),
            ..benign.clone()
        };
        let intent = s
            .on_closed_candle(&crash, regime, Decimal::new(1, 2), Decimal::new(1000, 0))
            .expect("protective hard stop must still fire in a stress regime");
        assert_eq!(intent.kind, IntentKind::ExitLong);
    }
}

#[test]
fn strategy_a_unclosed_breakout_bar_is_rejected_on_the_strategy_path() {
    use ballast_engine::domain::MarketEvent;
    use ballast_engine::strategy::CandleAggregator;
    use chrono::TimeZone;

    let cfg = TrendBreakoutConfig {
        fast_lookback: 5,
        slow_lookback: 10,
        adx_period: 5,
        adx_min: Decimal::new(10, 0),
        atr_period: 5,
        max_hold_bars: 3,
        ..TrendBreakoutConfig::default()
    };
    let mut s = TrendBreakoutStrategy::new(cfg);
    let sym = Symbol::parse("BTC/GBP").unwrap();
    let t0 = Utc.with_ymd_and_hms(2026, 12, 1, 0, 0, 0).unwrap();
    let event = |idx: i64, close: i64, low: i64, closed: bool| MarketEvent::Candle {
        symbol: sym.clone(),
        interval: CandleInterval::H1,
        open_time: t0 + Duration::hours(idx),
        close_time: t0 + Duration::hours(idx + 1),
        open: Decimal::from(close),
        high: Decimal::from(close + 10),
        low: Decimal::from(low),
        close: Decimal::from(close),
        volume: Decimal::new(10, 0),
        closed,
    };

    for i in 0..10i64 {
        let close = 50_000 + i * 100;
        let ev = event(i, close, close - 500, true);
        let candle = CandleAggregator::accept(&ev).expect("closed warmup candle");
        if let Some(intent) =
            s.on_closed_candle(&candle, Regime::Trend, Decimal::ZERO, Decimal::new(1000, 0))
        {
            s.on_reject(&intent.symbol, intent.kind);
        }
    }

    // An unclosed breakout bar must never reach the strategy.
    let unclosed = event(10, 50_950, 50_940, false);
    assert!(
        CandleAggregator::accept(&unclosed).is_none(),
        "CandleAggregator must reject the forming bar"
    );
    let closed = event(10, 50_950, 50_940, true);
    let candle = CandleAggregator::accept(&closed).expect("closed breakout bar accepted");
    let intent = s
        .on_closed_candle(&candle, Regime::Trend, Decimal::ZERO, Decimal::new(1000, 0))
        .expect("closed breakout bar emits an entry");
    assert_eq!(intent.kind, IntentKind::EnterLong);
}

#[test]
fn strategy_a_cost_gate_rejects_calm_entry_and_accepts_volatile_at_2_5x() {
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
    assert_eq!(
        round_trip, 180,
        "retail taker round trip incl. slippage+adverse"
    );

    let cfg = TrendBreakoutConfig {
        fast_lookback: 5,
        slow_lookback: 10,
        adx_period: 5,
        adx_min: Decimal::new(10, 0),
        atr_period: 5,
        max_hold_bars: 3,
        ..TrendBreakoutConfig::default()
    };
    let build = |wick: i64| -> Intent {
        let mut s = TrendBreakoutStrategy::new(cfg.clone());
        for i in 0..10i64 {
            let close = 50_000 + i * 100;
            let c = candle_with(i, close + 10, close - wick, close);
            if let Some(intent) =
                s.on_closed_candle(&c, Regime::Trend, Decimal::ZERO, Decimal::new(1000, 0))
            {
                s.on_reject(&intent.symbol, intent.kind);
            }
        }
        let breakout = candle_with(10, 50_960, 50_940, 50_950);
        s.on_closed_candle(
            &breakout,
            Regime::Trend,
            Decimal::ZERO,
            Decimal::new(1000, 0),
        )
        .expect("breakout emits an entry")
    };
    let calm = build(20);
    let volatile = build(2_000);
    assert!(
        calm.expected_move_bps < 450,
        "calm move {} must be below the 2.5x gate",
        calm.expected_move_bps
    );
    assert!(
        volatile.expected_move_bps > 450,
        "volatile move {} must clear the 2.5x gate",
        volatile.expected_move_bps
    );

    let sym = Symbol::parse("BTC/GBP").unwrap();
    let t0 = Utc.with_ymd_and_hms(2026, 12, 1, 0, 0, 0).unwrap();
    let broker = PaperFillBroker::new("kraken", Decimal::new(1000, 0), fee);
    broker.set_latency_ms(0);
    broker.on_market_event(&MarketEvent::BookSnapshot {
        symbol: sym,
        timestamp: t0,
        bids: vec![BookLevel {
            price: Decimal::new(49_000, 0),
            quantity: Decimal::ONE,
        }],
        asks: vec![BookLevel {
            price: Decimal::new(55_000, 0),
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

    // The 2.5x boundary itself: 449 bps fails, 450 bps passes at 180 bps cost.
    assert!(rm
        .check_cost_gate(449, round_trip, "below", &mut audit, "t")
        .is_err());
    assert!(rm
        .check_cost_gate(450, round_trip, "at-boundary", &mut audit, "t")
        .is_ok());

    let err = route_intent_to_paper_broker(
        &calm, &allowlist, &ks, &mut rm, &broker, &mut audit, round_trip, 0, 25_000, 0,
    )
    .unwrap_err();
    assert!(err.contains("cost gate"), "unexpected rejection: {err}");
    assert!(audit.events().iter().any(|e| matches!(
        e,
        AuditEvent::RiskRejection { code, .. } if code == "cost_gate"
    )));

    let oid = route_intent_to_paper_broker(
        &volatile, &allowlist, &ks, &mut rm, &broker, &mut audit, round_trip, 0, 25_000, 0,
    )
    .expect("volatile breakout clears the cost gate");
    assert!(oid.starts_with("paper-"));
}
