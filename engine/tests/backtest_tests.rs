use ballast_engine::backtest::{
    plan_windows, run_deterministic_replay, run_locked_walk_forward, run_walk_forward,
    slice_events, BacktestKpis, WalkForwardSplit,
};
use ballast_engine::config::{load_fees_yaml, load_gbp_fx_yaml};
use ballast_engine::paper_broker::VenueFeeSchedule;
use ballast_engine::strategy::trend_breakout::{TrendBreakoutConfig, TrendBreakoutStrategy};
use ballast_engine::{CandleInterval, MarketEvent, Symbol};
use chrono::{DateTime, Duration, TimeZone, Utc};
use rust_decimal::Decimal;
use std::path::Path;

#[path = "support/synthetic_history.rs"]
mod synthetic_history;

fn sample_events() -> Vec<MarketEvent> {
    let sym = Symbol::parse("BTC/GBP").unwrap();
    let t0 = Utc.with_ymd_and_hms(2026, 12, 1, 0, 0, 0).unwrap();
    let mut out = Vec::new();
    for i in 0..36 {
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
        &ballast_engine::fx::GbpFxRates::new(),
    );

    let mut s2 = TrendBreakoutStrategy::new(cfg.clone());
    let (k2, rows2) = run_deterministic_replay(
        &events,
        &mut s2,
        Decimal::new(1000, 0),
        VenueFeeSchedule::default(),
        &ballast_engine::fx::GbpFxRates::new(),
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
        &ballast_engine::fx::GbpFxRates::new(),
    );
    let (k_oos, _) = run_deterministic_replay(
        &oos_events,
        &mut s_wf,
        Decimal::new(1000, 0),
        VenueFeeSchedule::default(),
        &ballast_engine::fx::GbpFxRates::new(),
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
        &ballast_engine::fx::GbpFxRates::new(),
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
        &ballast_engine::fx::GbpFxRates::new(),
        |c| Box::new(TrendBreakoutStrategy::new(c.clone())),
    );
    assert!(wf.is_some());
}

/// H1 candle helper with explicit OHLC for hand-crafted regime scenarios.
fn h1_candle(
    symbol: &Symbol,
    idx: i64,
    open: Decimal,
    high: Decimal,
    low: Decimal,
    close: Decimal,
) -> MarketEvent {
    let t0 = Utc.with_ymd_and_hms(2026, 12, 1, 0, 0, 0).unwrap();
    let open_time = t0 + Duration::hours(idx);
    MarketEvent::Candle {
        symbol: symbol.clone(),
        interval: CandleInterval::H1,
        open_time,
        close_time: open_time + Duration::hours(1),
        open,
        high,
        low,
        close,
        volume: Decimal::new(10, 0),
        closed: true,
    }
}

fn tight_tick(symbol: &Symbol, idx: i64, price: Decimal) -> MarketEvent {
    let t0 = Utc.with_ymd_and_hms(2026, 12, 1, 0, 0, 0).unwrap();
    MarketEvent::Tick {
        symbol: symbol.clone(),
        timestamp: t0 + Duration::hours(idx + 1) + Duration::seconds(1),
        bid: price * Decimal::new(999, 3),  // 0.999
        ask: price * Decimal::new(1001, 3), // 1.001
        last: price,
    }
}

/// Order book centered on `price` with a tight 20 bps spread, so post-only
/// maker entries below the ask are accepted by the paper broker.
fn tight_book(symbol: &Symbol, idx: i64, price: Decimal) -> MarketEvent {
    let t0 = Utc.with_ymd_and_hms(2026, 12, 1, 0, 0, 0).unwrap();
    MarketEvent::BookSnapshot {
        symbol: symbol.clone(),
        timestamp: t0 + Duration::hours(idx + 1) - Duration::seconds(1),
        bids: vec![ballast_engine::BookLevel {
            price: price * Decimal::new(999, 3), // 0.999
            quantity: Decimal::from(10),
        }],
        asks: vec![ballast_engine::BookLevel {
            price: price * Decimal::new(1001, 3), // 1.001
            quantity: Decimal::from(10),
        }],
        sequence: u64::try_from(idx + 10).unwrap() + 1,
    }
}

fn status_event(idx: i64, status: ballast_engine::FeedStatus) -> MarketEvent {
    let t0 = Utc.with_ymd_and_hms(2026, 12, 1, 0, 0, 0).unwrap();
    MarketEvent::Status {
        timestamp: t0 + Duration::hours(idx) + Duration::seconds(15),
        status,
        detail: "test harness".to_owned(),
    }
}

fn trend_cfg() -> TrendBreakoutConfig {
    TrendBreakoutConfig {
        fast_lookback: 4,
        slow_lookback: 8,
        adx_period: 4,
        adx_min: Decimal::new(10, 0),
        atr_period: 4,
        max_hold_bars: 3,
        ..TrendBreakoutConfig::default()
    }
}

#[test]
fn replay_routes_regime_per_symbol_not_globally() {
    // BTC/GBP trends calmly; SOL/USD trends with wild 20% intrabar ranges
    // (ATR >> 500 bps). Regime must be judged per symbol: BTC entries are
    // allowed while SOL never leaves Chaos, regardless of BTC's regime.
    let btc = Symbol::parse("BTC/GBP").unwrap();
    let sol = Symbol::parse("SOL/USD").unwrap();
    let mut events = Vec::new();
    for i in 0..36 {
        // 420 GBP/bar keeps the fast Donchian channel wide enough that the
        // measured move clears the real 2.5 x round-trip cost gate, while ATR
        // stays well below the 500 bps chaos cutoff.
        let btc_close = Decimal::from(50_000 + i * 420);
        // Books post before each candle so a post-only entry priced at the
        // candle close never crosses a stale top of book.
        events.push(tight_book(&btc, i, btc_close));
        events.push(h1_candle(
            &btc,
            i,
            btc_close - Decimal::new(20, 0),
            btc_close + Decimal::new(30, 0),
            btc_close - Decimal::new(30, 0),
            btc_close,
        ));
        events.push(tight_tick(&btc, i, btc_close));

        let sol_close = Decimal::from(100 + i * 10);
        // SOL's book never matters: its own ATR keeps it in Chaos.
        events.push(tight_book(&sol, i, sol_close));
        events.push(h1_candle(
            &sol,
            i,
            sol_close - Decimal::ONE,
            sol_close + Decimal::new(2, 0),
            sol_close * Decimal::new(8, 1), // 0.8 * close
            sol_close,
        ));
        events.push(tight_tick(&sol, i, sol_close));
    }

    let fx = ballast_engine::fx::GbpFxRates::new();
    let mut s = TrendBreakoutStrategy::new(trend_cfg());
    let (kpis, rows) = run_deterministic_replay(
        &events,
        &mut s,
        Decimal::new(1000, 0),
        VenueFeeSchedule::default(),
        &fx,
    );

    // BTC trend entries still fire with live ATR/spread inputs.
    let btc_rows: Vec<_> = rows
        .iter()
        .filter(|r| r.snapshot.symbol == "BTC/GBP")
        .collect();
    assert!(
        btc_rows.iter().any(|r| r.accepted),
        "BTC trend entries must survive real regime inputs"
    );
    // SOL must be blocked by its own chaotic ATR, not enabled by BTC's trend.
    assert!(
        rows.iter().all(|r| r.snapshot.symbol != "SOL/USD"),
        "SOL/USD must never emit an intent while its own ATR is chaos-level"
    );
    assert_eq!(kpis.total_events, events.len());
}

#[test]
fn replay_feed_stale_blocks_new_entries_until_reconnected() {
    use ballast_engine::strategy::range_mean_reversion::{
        RangeMeanReversionConfig, RangeMeanReversionStrategy,
    };
    let btc = Symbol::parse("BTC/GBP").unwrap();
    // Tight-range candles (0.2 absolute range) so a close-only dip moves the
    // price series without tripping the router's Chaos ATR (>= 500 bps) or a
    // Trend ADX spike.
    let m5 = |idx: i64, close: i64| {
        let t0 = Utc.with_ymd_and_hms(2026, 12, 1, 0, 0, 0).unwrap();
        let open_time = t0 + Duration::minutes(idx * 5);
        let close_dec = Decimal::from(close);
        MarketEvent::Candle {
            symbol: btc.clone(),
            interval: CandleInterval::M5,
            open_time,
            close_time: open_time + Duration::minutes(5),
            open: close_dec,
            high: close_dec + Decimal::new(1, 1), // +0.1
            low: close_dec - Decimal::new(1, 1),  // -0.1
            close: close_dec,
            volume: Decimal::ONE,
            closed: true,
        }
    };

    // Warmup flats, a dip that lands while the feed is STALE (must be
    // ignored), reconnect + dwell, then a second dip that must fire.
    let mut events = Vec::new();
    for i in 0..6i64 {
        events.push(m5(i, 100));
    }
    events.push(status_event(0, ballast_engine::FeedStatus::Stale));
    // Post-only maker entries need an active book; centered on 100 it sits
    // above both dip limit prices (50 and 90) without crossing.
    let mut stale_book = tight_book(&btc, 6, Decimal::from(100));
    if let MarketEvent::BookSnapshot { timestamp, .. } = &mut stale_book {
        *timestamp = Utc.with_ymd_and_hms(2026, 12, 1, 0, 34, 59).unwrap();
    }
    events.push(stale_book);
    events.push(m5(6, 50)); // dip during stale feed: must NOT emit
                            // Ten flat bars of dwell so the dip1 spike decays out of ADX and the
                            // dip2 bar itself keeps ADX below the trend-enter threshold.
    let mut connected = status_event(7, ballast_engine::FeedStatus::Connected);
    if let MarketEvent::Status { timestamp, .. } = &mut connected {
        *timestamp = Utc.with_ymd_and_hms(2026, 12, 1, 0, 35, 1).unwrap();
    }
    events.push(connected);
    for i in 7..17i64 {
        events.push(m5(i, 100));
    }
    for i in 17..67 {
        events.push(m5(i, 100));
    }
    let mut book = tight_book(&btc, 7, 100.into());
    if let MarketEvent::BookSnapshot { timestamp, .. } = &mut book {
        *timestamp = Utc.with_ymd_and_hms(2026, 12, 1, 5, 39, 59).unwrap();
    }
    events.push(book);
    events.push(m5(67, 90)); // dip after reconnect: must emit

    let cfg = RangeMeanReversionConfig {
        bb_period: 5,
        rsi_period: 5,
        max_hold_bars: 3,
        ..RangeMeanReversionConfig::default()
    };
    let fx = ballast_engine::fx::GbpFxRates::new();
    let mut s = RangeMeanReversionStrategy::new(cfg);
    let (_, rows) = run_deterministic_replay(
        &events,
        &mut s,
        Decimal::new(1000, 0),
        VenueFeeSchedule::default(),
        &fx,
    );

    let t0 = Utc.with_ymd_and_hms(2026, 12, 1, 0, 0, 0).unwrap();
    let stale_dip_close = (t0 + Duration::minutes(7 * 5)).to_rfc3339();
    assert!(
        rows.iter()
            .all(|r| r.snapshot.candle_close_utc != stale_dip_close),
        "no entry may fire while the feed is stale"
    );
    assert_eq!(rows.len(), 1, "exactly one entry, after reconnect");
    assert_eq!(rows[0].snapshot.symbol, "BTC/GBP");
    assert!(rows[0].accepted);
}

#[test]
fn replay_converts_non_gbp_notional_for_risk_and_sizing() {
    let sol = Symbol::parse("SOL/USD").unwrap();
    let mut events = Vec::new();
    for i in 0..15i64 {
        let close = Decimal::from(100 + i * 2);
        events.push(tight_book(&sol, i, close));
        events.push(h1_candle(
            &sol,
            i,
            close - Decimal::ONE,
            close + Decimal::ONE,
            close - Decimal::ONE,
            close,
        ));
        events.push(tight_tick(&sol, i, close));
    }
    events.push(MarketEvent::Trade {
        symbol: sol.clone(),
        timestamp: Utc.with_ymd_and_hms(2026, 12, 1, 15, 0, 30).unwrap(),
        price: Decimal::from(128),
        quantity: Decimal::from(1000),
        is_buyer_maker: true,
    });

    // 0.4 GBP per USD: the same £500 position cap buys 2.5x more SOL.
    let mut fx = ballast_engine::fx::GbpFxRates::new();
    fx.set(sol.clone(), Decimal::new(4, 1));
    let mut s_fx = TrendBreakoutStrategy::new_with_fx(trend_cfg(), fx.clone());
    let (kpis_fx, rows_fx) = run_deterministic_replay(
        &events,
        &mut s_fx,
        Decimal::new(10_000, 0),
        VenueFeeSchedule::default(),
        &fx,
    );

    let identity = ballast_engine::fx::GbpFxRates::new();
    let mut s_ident = TrendBreakoutStrategy::new(trend_cfg());
    let (kpis_ident, rows_ident) = run_deterministic_replay(
        &events,
        &mut s_ident,
        Decimal::new(10_000, 0),
        VenueFeeSchedule::default(),
        &identity,
    );

    assert_eq!(rows_fx.len(), 1);
    assert_eq!(rows_fx[0].snapshot.symbol, "SOL/USD");
    // Accepted only because the order notional was converted to GBP:
    // the raw USD notional (125,000 pence) exceeds the £500 position cap.
    assert!(rows_fx[0].accepted);
    assert!(rows_ident.is_empty());

    assert_eq!(kpis_fx.total_fills, 1);
    assert_eq!(kpis_ident.total_fills, 0);
    assert_eq!(kpis_fx.total_fees_gbp, Decimal::new(125, 2));
    // The FX-converted run buys more units for the same GBP cap.
    assert!(kpis_fx.ending_cash_gbp < kpis_ident.ending_cash_gbp);
}

/// The replay's cost gate prices taker fees, venue slippage, and adverse
/// selection on both legs. A 303 bps measured-move breakout clears a legacy
/// maker-only placeholder but is rejected against Kraken's 40/80 bps book.
#[test]
fn replay_cost_gate_prices_taker_fees_slippage_and_adverse_selection() {
    let btc = Symbol::parse("BTC/GBP").unwrap();
    let mut events = Vec::new();
    for i in -10..11i64 {
        let close = Decimal::from(50_000 + i * 100);
        let low = if i < 10 {
            close - Decimal::new(500, 0)
        } else {
            close - Decimal::new(20, 0)
        };
        // Book first so the post-only entry at the candle close is accepted by
        // the broker (it only reaches submit once the risk gates pass).
        events.push(tight_book(&btc, i, close));
        events.push(h1_candle(
            &btc,
            i,
            close - Decimal::new(20, 0),
            close + Decimal::new(10, 0),
            low,
            close,
        ));
        events.push(tight_tick(&btc, i, close));
    }
    let fx = ballast_engine::fx::GbpFxRates::new();
    // 10-bar slow channel so the breakout's measured move is 303 bps: above
    // the legacy 125 bps gate and below the retail 450 bps gate.
    let cfg = TrendBreakoutConfig {
        fast_lookback: 4,
        slow_lookback: 10,
        adx_period: 4,
        adx_min: Decimal::new(10, 0),
        atr_period: 4,
        max_hold_bars: 3,
        ..TrendBreakoutConfig::default()
    };

    let legacy_placeholder = VenueFeeSchedule {
        maker_bps: Decimal::new(25, 0),
        taker_bps: Decimal::ZERO,
        default_slippage_bps: Decimal::ZERO,
    };
    let mut s_legacy = TrendBreakoutStrategy::new(cfg.clone());
    let (_, rows_legacy) = run_deterministic_replay(
        &events,
        &mut s_legacy,
        Decimal::new(1000, 0),
        legacy_placeholder,
        &fx,
    );
    let legacy_entry = rows_legacy
        .first()
        .expect("the wide-channel breakout emits an intent");
    assert_eq!(legacy_entry.snapshot.expected_move_bps, 306);
    assert!(legacy_entry.accepted);

    let retail = VenueFeeSchedule {
        maker_bps: Decimal::new(40, 0),
        taker_bps: Decimal::new(80, 0),
        default_slippage_bps: Decimal::new(5, 0),
    };
    let mut s_retail = TrendBreakoutStrategy::new(cfg);
    let (_, rows_retail) =
        run_deterministic_replay(&events, &mut s_retail, Decimal::new(1000, 0), retail, &fx);
    let retail_entry = rows_retail
        .iter()
        .find(|r| r.snapshot.expected_move_bps >= 300)
        .expect("the 10-bar breakout still emits an intent");
    assert_eq!(retail_entry.snapshot.expected_move_bps, 306);
    // 2 * (80 taker + 5 slippage + 5 adverse selection) = 180 bps.
    assert_eq!(retail_entry.snapshot.round_trip_cost_bps, 180);
    assert!(
        !retail_entry.accepted,
        "306 bps must not clear 2.5 x 180 bps retail round trip"
    );
}

fn event_time(ev: &MarketEvent) -> DateTime<Utc> {
    match ev {
        MarketEvent::Candle { close_time, .. } => *close_time,
        MarketEvent::Tick { timestamp, .. }
        | MarketEvent::Trade { timestamp, .. }
        | MarketEvent::BookSnapshot { timestamp, .. }
        | MarketEvent::BookDelta { timestamp, .. }
        | MarketEvent::Heartbeat { timestamp }
        | MarketEvent::Status { timestamp, .. } => *timestamp,
    }
}

/// The three instruments of the multi-year run: symbol, start price, LCG seed.
const MULTI_YEAR_INSTRUMENTS: [(&str, i64, u64); 3] = [
    ("BTC/GBP", 42_000, 11),
    ("ETH/GBP", 2_100, 23),
    ("SOL/USD", 95, 37),
];

/// Two years of 4h bars.
const MULTI_YEAR_BARS: usize = 2 * 365 * 6;

fn multi_year_start() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2024, 1, 1, 0, 0, 0).unwrap()
}

fn multi_year_end() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap()
}

/// Deterministic two-year, three-symbol synthetic history (see
/// `tests/support/synthetic_history.rs` for provenance): BTC/GBP, ETH/GBP, and
/// SOL/USD on H4 bars, merged chronologically so UTC day marks roll forward.
fn multi_year_history() -> Vec<MarketEvent> {
    let mut events = Vec::new();
    for (symbol, price, seed) in MULTI_YEAR_INSTRUMENTS {
        events.extend(
            synthetic_history::synthetic_history(
                symbol,
                price,
                multi_year_start(),
                MULTI_YEAR_BARS,
                seed,
            )
            .events,
        );
    }
    events.sort_by_key(event_time);
    events
}

fn kraken_fees() -> VenueFeeSchedule {
    load_fees_yaml(Path::new("../config/fees.example.yaml"))
        .unwrap()
        .remove("kraken")
        .expect("kraken tier is reviewed config")
}

fn multi_year_candidates() -> Vec<TrendBreakoutConfig> {
    vec![
        TrendBreakoutConfig {
            fast_lookback: 20,
            slow_lookback: 40,
            ..TrendBreakoutConfig::default()
        },
        TrendBreakoutConfig {
            fast_lookback: 10,
            slow_lookback: 30,
            ..TrendBreakoutConfig::default()
        },
    ]
}

fn print_kpi_table(instrument: &str, window: &str, k: &BacktestKpis) {
    eprintln!(
        "{instrument:8} {window:11} events={:6} fills={:4} trades={:3} win={:3} loss={:3} pf={:?} exp={} net={} fees={} dd_bps={} sharpe={:?} sortino={:?} days={}/{}/{} regimes={}/{}/{}",
        k.total_events,
        k.total_fills,
        k.trades.round_trips,
        k.trades.winning_trades,
        k.trades.losing_trades,
        k.trades.profit_factor,
        k.trades.expectancy_gbp,
        k.net_pnl_gbp.round_dp(4),
        k.total_fees_gbp.round_dp(4),
        k.returns.max_drawdown_bps,
        k.returns.sharpe,
        k.returns.sortino,
        k.green_days,
        k.red_days,
        k.flat_days,
        k.regimes.trend_round_trips,
        k.regimes.range_round_trips,
        k.regimes.chaos_round_trips,
    );
}

/// Two years of deterministic H4 history for BTC/GBP, ETH/GBP, and SOL/USD,
/// walked forward with train / validation / locked out-of-sample windows and
/// re-priced on a fee/slippage ladder. Net P&L, fees, round trips, Sharpe,
/// Sortino, drawdown, and green/red/flat days are reported per instrument.
#[test]
fn multi_year_locked_out_of_sample_reports_trade_and_risk_kpis() {
    let start = multi_year_start();
    let end = multi_year_end();
    // 15 months train, 3 months validation, the remaining 181 days locked OOS.
    let plan = plan_windows(start, end, 460, 90).expect("windows fit in two years");
    assert!(plan.train.end == plan.validation.start);
    assert!(plan.validation.end == plan.locked_out_of_sample.start);
    assert_eq!(plan.locked_out_of_sample.end, end);

    let fees = kraken_fees();
    let fx = load_gbp_fx_yaml(Path::new("../config/fx.example.yaml")).unwrap();
    let candidates = multi_year_candidates();

    let mut weeks = std::collections::BTreeMap::<chrono::NaiveDate, (usize, Decimal)>::new();
    let mut total_locked_trades = 0usize;
    let mut total_locked_round_trips = 0usize;
    for (instrument, start_price, seed) in MULTI_YEAR_INSTRUMENTS {
        let series = synthetic_history::synthetic_history(
            instrument,
            start_price,
            start,
            MULTI_YEAR_BARS,
            seed,
        );
        let mut instrument_events = series.events;
        instrument_events.sort_by_key(event_time);

        let result = run_locked_walk_forward(
            &instrument_events,
            plan,
            &candidates,
            Decimal::new(1000, 0),
            fees.clone(),
            &fx,
            |c| Box::new(TrendBreakoutStrategy::new_with_fx(c.clone(), fx.clone())),
        )
        .unwrap_or_else(|| panic!("{instrument} (seed {seed}) produced a walk-forward result"));

        eprintln!(
            "{instrument:8} selected fast={} slow={}",
            result.selected.fast_lookback, result.selected.slow_lookback
        );
        print_kpi_table(instrument, "train", &result.train_kpis);
        print_kpi_table(instrument, "validation", &result.validation_kpis);
        print_kpi_table(instrument, "locked_oos", &result.locked_out_of_sample_kpis);
        for tier in &result.fee_sensitivity {
            eprintln!(
                "{instrument:8} fee {:4}  trades={:3} net={} fees={}",
                tier.label,
                tier.kpis.trades.round_trips,
                tier.kpis.net_pnl_gbp.round_dp(4),
                tier.kpis.total_fees_gbp.round_dp(4),
            );
        }

        // Every window was evaluated, and the KPI struct is complete.
        assert!(result.train_kpis.total_events > 0);
        assert!(result.validation_kpis.total_events > 0);
        let locked = &result.locked_out_of_sample_kpis;
        assert!(locked.total_events > 0);
        assert!(
            locked.returns.return_days > 100,
            "six months of daily marks"
        );
        assert!(locked.returns.max_drawdown_bps >= 0);
        assert_eq!(
            locked.trades.round_trips,
            locked.trades.winning_trades + locked.trades.losing_trades
        );

        // Fee/slippage ladder: three tiers over the same locked window. Net
        // P&L is not monotone because scaling costs also changes which entries
        // clear the gate and where exits land, but a tier that trades at least
        // as much must pay strictly more in fees.
        assert_eq!(result.fee_sensitivity.len(), 3);
        assert_eq!(result.fee_sensitivity[0].label, "1.0x");
        assert_eq!(result.fee_sensitivity[1].label, "1.5x");
        assert_eq!(result.fee_sensitivity[2].label, "2.0x");
        assert_eq!(result.fee_sensitivity[0].fee_multiple, Decimal::ONE);
        assert_eq!(result.fee_sensitivity[1].fee_multiple, Decimal::new(15, 1));
        assert_eq!(result.fee_sensitivity[2].fee_multiple, Decimal::TWO);
        for tier in &result.fee_sensitivity {
            assert_eq!(tier.kpis.total_events, locked.total_events);
        }
        let base_tier = &result.fee_sensitivity[0];
        let double_tier = &result.fee_sensitivity[2];
        if double_tier.kpis.trades.round_trips >= base_tier.kpis.trades.round_trips {
            assert!(double_tier.kpis.total_fees_gbp > base_tier.kpis.total_fees_gbp);
        }

        // Each instrument runs independently. Add changes in marked equity,
        // including unrealized PnL, rather than pooling order budgets.
        let mut prior = Decimal::from(1000);
        for (day, equity) in &locked.day_end_equity_gbp {
            use chrono::Datelike;
            let monday = *day - Duration::days(day.weekday().num_days_from_monday().into());
            let (count, net) = weeks.entry(monday).or_default();
            *count += 1;
            *net += *equity - prior;
            prior = *equity;
        }
        total_locked_trades += locked.total_fills;
        total_locked_round_trips += locked.trades.round_trips;

        // Determinism: the same inputs produce identical KPIs.
        let repeat = run_locked_walk_forward(
            &instrument_events,
            plan,
            &candidates,
            Decimal::new(1000, 0),
            fees.clone(),
            &fx,
            |c| Box::new(TrendBreakoutStrategy::new_with_fx(c.clone(), fx.clone())),
        )
        .unwrap();
        assert_eq!(repeat.selected.fast_lookback, result.selected.fast_lookback);
        assert_eq!(repeat.selected.slow_lookback, result.selected.slow_lookback);
        assert_eq!(repeat.train_kpis, result.train_kpis);
        assert_eq!(&repeat.locked_out_of_sample_kpis, locked);
    }
    let full: Vec<_> = weeks
        .values()
        .filter(|(n, _)| *n == 7 * MULTI_YEAR_INSTRUMENTS.len())
        .map(|(_, net)| *net)
        .collect();
    assert_eq!(full.len(), 25);
    let green = full
        .iter()
        .filter(|v| v.is_sign_positive() && !v.is_zero())
        .count();
    let flat = full.iter().filter(|v| v.is_zero()).count();
    eprintln!(
        "full UTC weeks={} green={green} red={} flat={flat} net={} worst={}",
        full.len(),
        full.len() - green - flat,
        full.iter().sum::<Decimal>().round_dp(4),
        full.iter().min().unwrap().round_dp(4)
    );
    eprintln!(
        "locked OOS totals: fills={total_locked_trades} round_trips={total_locked_round_trips}"
    );
    assert!(
        total_locked_round_trips > 0,
        "the multi-year locked OOS run must complete at least one round trip"
    );
}

/// The locked out-of-sample window is read once: replacing it with different
/// bars changes the OOS KPIs but must not change the selected config or the
/// train/validation KPIs.
#[test]
fn locked_out_of_sample_never_informs_config_selection() {
    let events = multi_year_history();
    let start = multi_year_start();
    let end = multi_year_end();
    let plan = plan_windows(start, end, 460, 90).unwrap();
    let fees = kraken_fees();
    let fx = load_gbp_fx_yaml(Path::new("../config/fx.example.yaml")).unwrap();
    let candidates = multi_year_candidates();
    let run = |evs: &[MarketEvent]| {
        run_locked_walk_forward(
            evs,
            plan,
            &candidates,
            Decimal::new(1000, 0),
            fees.clone(),
            &fx,
            |c| Box::new(TrendBreakoutStrategy::new_with_fx(c.clone(), fx.clone())),
        )
        .unwrap()
    };
    let baseline = run(&events);

    // Replace every locked OOS event with a different synthetic series that
    // starts at the locked boundary.
    let locked_start = plan.locked_out_of_sample.start;
    let mut tampered: Vec<MarketEvent> = events
        .iter()
        .filter(|ev| event_time(ev) < locked_start)
        .cloned()
        .collect();
    let alt = synthetic_history::synthetic_history("BTC/GBP", 7_000, start, MULTI_YEAR_BARS, 99);
    tampered.extend(
        alt.events
            .into_iter()
            .filter(|ev| event_time(ev) >= locked_start && event_time(ev) < end),
    );
    tampered.sort_by_key(event_time);
    let perturbed = run(&tampered);

    assert_eq!(
        baseline.selected.fast_lookback, perturbed.selected.fast_lookback,
        "locked OOS bars must not change the selected config"
    );
    assert_eq!(baseline.train_kpis, perturbed.train_kpis);
    assert_eq!(baseline.validation_kpis, perturbed.validation_kpis);
    assert_ne!(
        baseline.locked_out_of_sample_kpis,
        perturbed.locked_out_of_sample_kpis
    );
}

#[test]
fn deterministic_replay_records_strategy_configured_audit_event() {
    use ballast_engine::audit::AuditEvent;
    use ballast_engine::backtest::run_deterministic_replay_with_audit;

    let mut s = TrendBreakoutStrategy::new(trend_cfg());
    let (_kpis, _rows, audit) = run_deterministic_replay_with_audit(
        &sample_events(),
        &mut s,
        Decimal::new(1000, 0),
        VenueFeeSchedule::default(),
        &ballast_engine::fx::GbpFxRates::new(),
    );
    let configured = audit.events().iter().find_map(|e| match e {
        AuditEvent::StrategyConfigured {
            strategy_id,
            parameters,
            ..
        } => Some((strategy_id.clone(), parameters.clone())),
        _ => None,
    });
    let (strategy_id, parameters) = configured.expect("replay must audit StrategyConfigured");
    assert_eq!(strategy_id, "strategy_a_trend_breakout");
    assert!(parameters.contains("fast="), "params: {parameters}");
}

#[test]
fn only_a_valid_wide_quote_can_suppress_a_later_fresh_range_entry() {
    use ballast_engine::{
        backtest::run_deterministic_replay_with_audit, risk::DailyControlsConfig,
        strategy::library::build_strategy, AuditEvent, GbpFxRates,
    };
    let sym = Symbol::parse("BTC/GBP").unwrap();
    let fees = kraken_fees();
    let start = Utc.with_ymd_and_hms(2026, 12, 7, 0, 0, 0).unwrap();
    let second = Duration::seconds(1);
    let before = Duration::nanoseconds(1);
    let stale = Duration::seconds(DailyControlsConfig::default().stale_feed_halt_seconds) + before;
    // Twenty flat bars followed by a deep dip. Only the penultimate bar's book
    // is wide. No subsequent quote should inherit illiquidity from stale data.
    let enters = |prior_age: Option<Duration>, current_age: Duration| {
        let mut events = Vec::new();
        for i in 1..=21 {
            let close_time = start + Duration::minutes(i * 5);
            let price = Decimal::from(if i == 21 { 90 } else { 100 });
            let book_age = match i {
                20 => prior_age,
                21 => Some(current_age),
                _ => None,
            };
            if let Some(age) = book_age {
                let mut book = tight_book(&sym, i, price);
                if let MarketEvent::BookSnapshot {
                    timestamp, bids, ..
                } = &mut book
                {
                    *timestamp = close_time - age;
                    if i == 20 {
                        bids[0].price -= Decimal::from(5);
                    }
                }
                events.push(book);
            }
            events.push(MarketEvent::Candle {
                symbol: sym.clone(),
                interval: CandleInterval::M5,
                open_time: close_time - Duration::minutes(5),
                close_time,
                open: price,
                high: price + Decimal::ONE,
                low: price - Decimal::ONE,
                close: price,
                volume: Decimal::ONE,
                closed: true,
            });
        }
        let fx = GbpFxRates::new();
        let mut strategy = build_strategy("range_mean_reversion", fx.clone()).unwrap();
        let (_, rows, audit) = run_deterministic_replay_with_audit(
            &events,
            strategy.as_mut(),
            Decimal::from(1000),
            fees.clone(),
            &fx,
        );
        if current_age == stale || current_age < Duration::zero() {
            assert!(!audit.events().iter().any(|event| matches!(
                event,
                AuditEvent::SignalReceived { signal_id, .. } if signal_id.starts_with("strb-ent-")
            )));
            assert!(
                rows.is_empty(),
                "an unpriced intent cannot produce a priced training row"
            );
        }
        rows.iter().any(|r| r.accepted)
    };
    assert!(enters(None, second));
    assert!(!enters(Some(second), second));
    for invalid_age in [stale, -before] {
        assert!(!enters(None, invalid_age));
        assert!(enters(Some(invalid_age), second), "{invalid_age}");
    }
}
