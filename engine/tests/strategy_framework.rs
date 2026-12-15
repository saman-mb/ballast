#[path = "support/paper_depth.rs"]
mod paper_depth;

use ballast_engine::agent_client::{
    read_spool_signals, FeatureSnapshotV1, MetaFilterAction, MetaFilterResponseV1,
    OpenAiMetaFilterClient,
};
use ballast_engine::config::{AgentConfig, AgentMode};
use ballast_engine::indicators::{adx, atr, bollinger, donchian, rsi, z_score, OhlcBar};
use ballast_engine::paper_broker::{PaperFillBroker, VenueFeeSchedule};
use ballast_engine::regime::{Regime, RegimeRouter};
use ballast_engine::risk::{DailyControlsConfig, RiskManager};
use ballast_engine::signal::Side;
use ballast_engine::strategy::{
    route_intent_to_paper_broker, CandleAggregator, Intent, IntentKind, Strategy,
};
use ballast_engine::{
    Allowlist, CandleInterval, KillSwitch, MarketEvent, MemoryAuditLog, OrderType, RiskLimits,
    Symbol,
};
use chrono::{NaiveDate, TimeZone, Utc};
use rust_decimal::Decimal;
use std::collections::BTreeMap;
use tempfile::tempdir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

#[test]
fn indicators_compute_expected_values_without_floats() {
    let bars = vec![
        OhlcBar {
            high: Decimal::new(105, 0),
            low: Decimal::new(95, 0),
            close: Decimal::new(100, 0),
        },
        OhlcBar {
            high: Decimal::new(110, 0),
            low: Decimal::new(98, 0),
            close: Decimal::new(108, 0),
        },
        OhlcBar {
            high: Decimal::new(115, 0),
            low: Decimal::new(102, 0),
            close: Decimal::new(112, 0),
        },
        OhlcBar {
            high: Decimal::new(120, 0),
            low: Decimal::new(105, 0),
            close: Decimal::new(118, 0),
        },
    ];
    let dc = donchian(&bars, 3).unwrap();
    assert_eq!(dc.upper, Decimal::new(120, 0));
    assert_eq!(dc.lower, Decimal::new(98, 0));
    assert_eq!(dc.mid, Decimal::new(109, 0));

    assert!(atr(&bars, 3).unwrap() > Decimal::ZERO);
    assert!(adx(&bars, 3).unwrap() > Decimal::ZERO);

    let closes = vec![
        Decimal::new(10, 0),
        Decimal::new(10, 0),
        Decimal::new(12, 0),
        Decimal::new(12, 0),
    ];
    let bb = bollinger(&closes, 4, Decimal::TWO).unwrap();
    assert_eq!(bb.mid, Decimal::new(11, 0));
    assert_eq!(bb.std_dev, Decimal::ONE);
    assert_eq!(bb.upper, Decimal::new(13, 0));
    assert_eq!(bb.lower, Decimal::new(9, 0));
    assert_eq!(z_score(&closes, 4).unwrap(), Decimal::ONE);

    let r = rsi(&closes, 3).unwrap();
    assert_eq!(r, Decimal::new(100, 0));
}

#[test]
fn regime_router_hysteresis_dwell_and_no_entry_states() {
    let mut router = RegimeRouter::default();
    assert_eq!(router.current(), Regime::Range);

    // Stale & Chaos & Illiquid override immediately and disallow new entries.
    assert_eq!(
        router.update(
            Decimal::new(30, 0),
            Decimal::new(50, 0),
            Decimal::new(5, 0),
            true
        ),
        Regime::Stale
    );
    assert!(!Regime::Stale.allows_new_entries());
    assert!(!Regime::Chaos.allows_new_entries());
    assert!(!Regime::Illiquid.allows_new_entries());

    // Dwell prevents flapping before min_dwell_bars (3).
    router.update(
        Decimal::new(30, 0),
        Decimal::new(50, 0),
        Decimal::new(5, 0),
        false,
    );
    router.update(
        Decimal::new(30, 0),
        Decimal::new(50, 0),
        Decimal::new(5, 0),
        false,
    );
    assert_eq!(
        router.update(
            Decimal::new(30, 0),
            Decimal::new(50, 0),
            Decimal::new(5, 0),
            false
        ),
        Regime::Trend
    );
}

#[test]
fn candle_aggregator_blocks_unclosed_candles_and_intent_requires_risk_and_kill_switch() {
    let sym = Symbol::parse("BTC/GBP").unwrap();
    let t0 = Utc.with_ymd_and_hms(2026, 12, 12, 18, 0, 0).unwrap();
    let forming = MarketEvent::Candle {
        symbol: sym.clone(),
        interval: CandleInterval::M5,
        open_time: t0,
        close_time: t0 + chrono::Duration::minutes(5),
        open: Decimal::new(50_000, 0),
        high: Decimal::new(50_100, 0),
        low: Decimal::new(49_900, 0),
        close: Decimal::new(50_050, 0),
        volume: Decimal::ONE,
        closed: false,
    };
    assert!(CandleAggregator::accept(&forming).is_none());

    let intent = Intent {
        intent_id: "int-1".to_owned(),
        symbol: sym,
        kind: IntentKind::EnterLong,
        order_type: OrderType::Market,
        limit_price: None,
        post_only: false,
        quantity: Decimal::new(1, 2),
        expected_move_bps: 200,
        candle_close_utc: t0,
    };
    let allowlist = Allowlist::example_liquid_crypto();
    let ks_engaged = KillSwitch::engaged_by_default();
    let mut rm = RiskManager::new(
        RiskLimits::scaffold_defaults(),
        DailyControlsConfig::default(),
        NaiveDate::from_ymd_opt(2026, 12, 12).unwrap(),
    );
    let broker = PaperFillBroker::new("kraken", Decimal::new(1000, 0), VenueFeeSchedule::default());
    let mut audit = MemoryAuditLog::new();

    // Engaged kill switch blocks intent before broker.
    assert!(route_intent_to_paper_broker(
        &intent,
        &allowlist,
        &ks_engaged,
        &mut rm,
        &broker,
        &mut audit,
        50,
        0,
        10_000,
        0,
    )
    .is_err());

    // Cleared kill switch + passing cost gate reaches PaperFillBroker.
    let ks_clear = KillSwitch::clear("test").unwrap();
    let oid = route_intent_to_paper_broker(
        &intent, &allowlist, &ks_clear, &mut rm, &broker, &mut audit, 50, 0, 10_000, 0,
    )
    .unwrap();
    assert!(oid.starts_with("paper-kraken-"));
}

#[tokio::test]
async fn agent_meta_filter_client_and_spool_reader() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut buf = [0u8; 2048];
        let _ = stream.read(&mut buf).await;
        let inner = serde_json::json!({
            "feature_schema_version": 1,
            "action": "scale",
            "size_multiplier": "0.5",
            "confidence": "0.8",
            "rationale": "moderate volatility"
        })
        .to_string();
        let body = serde_json::json!({
            "choices": [{"message": {"content": inner}}]
        })
        .to_string();
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
            body.len(),
            body
        );
        let _ = stream.write_all(resp.as_bytes()).await;
    });

    let cfg = AgentConfig {
        mode: AgentMode::MetaFilter,
        base_url: format!("http://{addr}/v1"),
        ..AgentConfig::default()
    };
    let client = OpenAiMetaFilterClient::new(cfg).unwrap();
    let snap = FeatureSnapshotV1 {
        feature_schema_version: 1,
        symbol: "BTC/GBP".to_owned(),
        regime: Regime::Trend,
        strategy_id: "strategy_a".to_owned(),
        candle_close_utc: "2026-12-12T18:00:00Z".to_owned(),
        spread_bps: "5".to_owned(),
        expected_move_bps: 200,
        round_trip_cost_bps: 50,
        day_pnl_bps: 0,
        open_positions: 0,
        indicators: BTreeMap::new(),
    };
    let res: MetaFilterResponseV1 = client.evaluate(&snap).await.unwrap();
    assert_eq!(res.action, MetaFilterAction::Scale);
    assert_eq!(res.validated_multiplier().unwrap(), Decimal::new(5, 1));

    // Spool mode test.
    let dir = tempdir().unwrap();
    std::fs::write(
        dir.path().join("sig1.json"),
        include_str!("../../agent/examples/signal.example.json"),
    )
    .unwrap();
    let sigs = read_spool_signals(dir.path()).unwrap();
    assert_eq!(sigs.len(), 1);
    assert_eq!(sigs[0].symbol, "BTC/USD");
}

#[test]
fn atr_bps_and_spread_bps_derive_from_live_bars_and_quotes() {
    use ballast_engine::indicators::{atr_bps, spread_bps};

    // One full bar of range 2 on a 100 close is 200 bps of ATR.
    let bars = vec![
        OhlcBar {
            high: Decimal::new(101, 0),
            low: Decimal::new(99, 0),
            close: Decimal::new(100, 0),
        },
        OhlcBar {
            high: Decimal::new(101, 0),
            low: Decimal::new(99, 0),
            close: Decimal::new(100, 0),
        },
    ];
    assert_eq!(atr_bps(&bars, 1), Some(Decimal::new(200, 0)));

    // Degenerate/invalid inputs return None instead of inventing a value.
    let zero_close = vec![
        OhlcBar {
            high: Decimal::new(101, 0),
            low: Decimal::new(99, 0),
            close: Decimal::ZERO,
        },
        OhlcBar {
            high: Decimal::new(101, 0),
            low: Decimal::new(99, 0),
            close: Decimal::ZERO,
        },
    ];
    assert_eq!(atr_bps(&zero_close, 1), None);
    assert_eq!(atr_bps(&bars, 99), None);

    // Bid/ask spread in bps off the mid.
    assert_eq!(
        spread_bps(Decimal::new(99, 0), Decimal::new(101, 0)),
        Some(Decimal::new(200, 0))
    );
    assert_eq!(
        spread_bps(Decimal::new(50_000, 0), Decimal::new(50_000, 0)),
        Some(Decimal::ZERO)
    );
    assert_eq!(spread_bps(Decimal::ZERO, Decimal::ZERO), None);
}

#[test]
fn gbp_fx_rates_require_explicit_conversion_for_non_gbp() {
    use ballast_engine::fx::GbpFxRates;

    let gbp = Symbol::parse("BTC/GBP").unwrap();
    let sol = Symbol::parse("SOL/USD").unwrap();

    // Only sterling has a native rate.
    let identity = GbpFxRates::new();
    assert_eq!(identity.rate(&gbp), Some(Decimal::ONE));
    assert_eq!(identity.to_gbp(&sol, Decimal::ONE), None);
    assert_eq!(identity.gbp_pence(&sol, Decimal::ONE, Decimal::ONE), None);

    let mut fx = GbpFxRates::new();
    fx.set(sol.clone(), Decimal::new(4, 1)); // 0.4 GBP per USD
    assert_eq!(fx.rate(&gbp), Some(Decimal::ONE));
    assert_eq!(
        fx.gbp_pence(&gbp, Decimal::new(1, 3), Decimal::ONE),
        Some(1)
    );
    assert_eq!(fx.rate(&sol), Some(Decimal::new(4, 1)));

    // A $150 SOL position counts as £60, not £150.
    assert_eq!(
        fx.to_gbp(&sol, Decimal::new(150, 0)),
        Some(Decimal::new(60, 0))
    );
    assert_eq!(
        fx.gbp_pence(&sol, Decimal::ONE, Decimal::new(150, 0)),
        Some(6_000)
    );

    // Exposure pence for GBP pairs pass through unchanged.
    assert_eq!(
        fx.gbp_pence(&gbp, Decimal::new(2, 0), Decimal::new(250, 0)),
        Some(50_000)
    );

    // Overflow must be None (callers treat it as a refusal), never a wrap.
    assert_eq!(
        fx.gbp_pence(&sol, Decimal::new(i64::MAX, 0), Decimal::new(i64::MAX, 0)),
        None
    );

    // Invalid entries must fail closed.
    let mut bad = GbpFxRates::new();
    bad.set(sol.clone(), Decimal::ZERO);
    assert_eq!(bad.gbp_pence(&sol, Decimal::ONE, Decimal::ONE), None);
}

#[test]
fn kill_switch_engaged_blocks_entries_but_allows_exits_and_reductions() {
    use ballast_engine::strategy::range_mean_reversion::RangeMeanReversionStrategy;

    let sym = Symbol::parse("BTC/GBP").unwrap();
    let t0 = Utc.with_ymd_and_hms(2026, 12, 12, 18, 0, 0).unwrap();
    let allowlist = Allowlist::example_liquid_crypto();
    let broker = PaperFillBroker::new("kraken", Decimal::new(1000, 0), VenueFeeSchedule::default());
    let mut rm = RiskManager::new(
        RiskLimits::scaffold_defaults(),
        DailyControlsConfig::default(),
        NaiveDate::from_ymd_opt(2026, 12, 12).unwrap(),
    );
    let mut audit = MemoryAuditLog::new();
    let mut strat = RangeMeanReversionStrategy::default();

    let enter = Intent {
        intent_id: "ks-enter-1".to_owned(),
        symbol: sym.clone(),
        kind: IntentKind::EnterLong,
        order_type: OrderType::Market,
        limit_price: None,
        post_only: false,
        quantity: Decimal::new(1, 2),
        expected_move_bps: 250,
        candle_close_utc: t0,
    };

    // Open a long while the switch is clear.
    let ks_clear = KillSwitch::clear("test").unwrap();
    route_intent_to_paper_broker(
        &enter, &allowlist, &ks_clear, &mut rm, &broker, &mut audit, 50, 0, 10_000, 0,
    )
    .unwrap();
    broker.on_market_event(&paper_depth::snapshot("BTC/GBP", t0, 49_990, 50_000));
    let trade_open = MarketEvent::Trade {
        symbol: sym.clone(),
        timestamp: t0 + chrono::Duration::seconds(10),
        price: Decimal::new(50_000, 0),
        quantity: Decimal::ONE,
        is_buyer_maker: false,
    };
    let fill = broker.on_market_event(&trade_open).remove(0);
    strat.on_fill(&sym, Side::Buy, fill.price, broker.position_qty("BTC/GBP"));
    let pos = broker.position_qty("BTC/GBP");
    assert!(pos > Decimal::ZERO);

    // The switch trips mid-position.
    let ks_engaged = KillSwitch::engage("daily loss halt").unwrap();
    assert!(route_intent_to_paper_broker(
        &enter,
        &allowlist,
        &ks_engaged,
        &mut rm,
        &broker,
        &mut audit,
        50,
        0,
        10_000,
        0,
    )
    .is_err());

    // A full exit still routes through the engaged switch.
    let exit = Intent {
        intent_id: "ks-exit-1".to_owned(),
        symbol: sym.clone(),
        kind: IntentKind::ExitLong,
        order_type: OrderType::Market,
        limit_price: None,
        post_only: false,
        quantity: pos,
        expected_move_bps: 0,
        candle_close_utc: t0 + chrono::Duration::seconds(20),
    };
    let exit_id = route_intent_to_paper_broker(
        &exit,
        &allowlist,
        &ks_engaged,
        &mut rm,
        &broker,
        &mut audit,
        50,
        0,
        0,
        0,
    )
    .unwrap();

    // Cancel the full reservation before checking an alternative reduction.
    ballast_engine::Broker::cancel(&broker, &exit_id).unwrap();
    let reduce = Intent {
        intent_id: "ks-reduce-1".to_owned(),
        symbol: sym.clone(),
        kind: IntentKind::ReduceLong,
        order_type: OrderType::Market,
        limit_price: None,
        post_only: false,
        quantity: pos / Decimal::TWO,
        expected_move_bps: 0,
        candle_close_utc: t0 + chrono::Duration::seconds(25),
    };
    route_intent_to_paper_broker(
        &reduce,
        &allowlist,
        &ks_engaged,
        &mut rm,
        &broker,
        &mut audit,
        50,
        0,
        0,
        0,
    )
    .unwrap();
}

#[test]
fn force_flatten_is_idempotent_when_an_exit_is_already_pending() {
    use ballast_engine::fx::GbpFxRates;
    use ballast_engine::runtime::force_flatten_account;
    use ballast_engine::strategy::range_mean_reversion::RangeMeanReversionStrategy;
    use ballast_engine::strategy::IntentKind;
    use ballast_engine::{KillSwitch, PaperLedger, Symbol};

    let dir = tempdir().unwrap();
    let ledger = PaperLedger::open(&dir.path().join("flatten.sqlite")).unwrap();
    ledger
        .ensure_account("strategy_a", Decimal::new(1000, 0))
        .unwrap();

    let sym = Symbol::parse("BTC/GBP").unwrap();
    let t0 = Utc.with_ymd_and_hms(2026, 12, 12, 18, 0, 0).unwrap();
    let allowlist = Allowlist::example_liquid_crypto();
    let broker = PaperFillBroker::new_for_account(
        "strategy_a",
        "kraken",
        Decimal::new(1000, 0),
        VenueFeeSchedule::default(),
    );
    let mut rm = RiskManager::new(
        RiskLimits::scaffold_defaults(),
        DailyControlsConfig::default(),
        NaiveDate::from_ymd_opt(2026, 12, 12).unwrap(),
    );
    let mut strat = RangeMeanReversionStrategy::default();
    let mut audit = MemoryAuditLog::new();

    // Open a long: market buy, filled by a trade.
    let enter = Intent {
        intent_id: "ff-enter-1".to_owned(),
        symbol: sym.clone(),
        kind: IntentKind::EnterLong,
        order_type: OrderType::Market,
        limit_price: None,
        post_only: false,
        quantity: Decimal::new(1, 2),
        expected_move_bps: 250,
        candle_close_utc: t0,
    };
    let ks_clear = KillSwitch::clear("test").unwrap();
    route_intent_to_paper_broker(
        &enter, &allowlist, &ks_clear, &mut rm, &broker, &mut audit, 50, 0, 10_000, 0,
    )
    .unwrap();
    broker.on_market_event(&paper_depth::snapshot("BTC/GBP", t0, 49_990, 50_000));
    let trade_open = MarketEvent::Trade {
        symbol: sym.clone(),
        timestamp: t0 + chrono::Duration::seconds(10),
        price: Decimal::new(50_000, 0),
        quantity: Decimal::ONE,
        is_buyer_maker: false,
    };
    let fill = broker.on_market_event(&trade_open).remove(0);
    strat.on_fill(&sym, Side::Buy, fill.price, broker.position_qty("BTC/GBP"));
    assert!(broker.position_qty("BTC/GBP") > Decimal::ZERO);

    // The strategy's own intra-bar stop fires first and marks an exit pending.
    let ks_engaged = KillSwitch::engage("intraday drawdown halt").unwrap();
    let stop_tick = strat
        .on_tick(
            &sym,
            Decimal::new(48_500, 0),
            broker.position_qty("BTC/GBP"),
            t0 + chrono::Duration::seconds(30),
        )
        .expect("intra-bar hard stop must emit an exit");
    assert_eq!(stop_tick.kind, IntentKind::ExitLong);
    assert!(strat.has_pending_exit(&sym));

    // Force-flatten on the engage transition does not double-submit.
    let fx = GbpFxRates::new();
    assert_eq!(
        force_flatten_account(
            "strategy_a",
            std::slice::from_ref(&sym),
            &allowlist,
            &ks_engaged,
            &mut rm,
            &broker,
            &mut strat,
            &ledger,
            &mut audit,
            t0 + chrono::Duration::seconds(35),
            &fx,
            50,
        ),
        0
    );

    // With no exit working, the flatten submits exactly one marketable exit...
    strat.on_cancel(&sym, IntentKind::ExitLong);
    assert_eq!(
        force_flatten_account(
            "strategy_a",
            std::slice::from_ref(&sym),
            &allowlist,
            &ks_engaged,
            &mut rm,
            &broker,
            &mut strat,
            &ledger,
            &mut audit,
            t0 + chrono::Duration::seconds(40),
            &fx,
            50,
        ),
        1
    );
    assert!(strat.has_pending_exit(&sym));

    // ...and a second flatten call stays at zero (no stacked exits).
    assert_eq!(
        force_flatten_account(
            "strategy_a",
            std::slice::from_ref(&sym),
            &allowlist,
            &ks_engaged,
            &mut rm,
            &broker,
            &mut strat,
            &ledger,
            &mut audit,
            t0 + chrono::Duration::seconds(45),
            &fx,
            50,
        ),
        0
    );

    // The flatten exit fills on the next tick and the book is flat.
    let crash_tick = MarketEvent::Tick {
        symbol: sym.clone(),
        timestamp: t0 + chrono::Duration::seconds(50),
        bid: Decimal::new(48_400, 0),
        ask: Decimal::new(48_410, 0),
        last: Decimal::new(48_405, 0),
    };
    let fills = broker.on_market_event(&crash_tick);
    assert!(!fills.is_empty());
    assert_eq!(broker.position_qty("BTC/GBP"), Decimal::ZERO);
}

#[test]
fn both_strategies_publish_strategy_configured_audit_event() {
    use ballast_engine::audit::AuditEvent;
    use ballast_engine::strategy::range_mean_reversion::RangeMeanReversionStrategy;
    use ballast_engine::strategy::strategy_configured_event;
    use ballast_engine::strategy::trend_breakout::TrendBreakoutStrategy;

    let trend = TrendBreakoutStrategy::default();
    let range = RangeMeanReversionStrategy::default();
    let cases: [(&dyn Strategy, &str); 2] = [
        (&trend, "strategy_a_trend_breakout"),
        (&range, "strategy_b_range_mean_reversion"),
    ];
    for (strat, expected_id) in cases {
        let event = strategy_configured_event(strat, "2026-12-12T18:00:00Z".to_owned());
        match event {
            AuditEvent::StrategyConfigured {
                occurred_at_utc,
                strategy_id,
                parameters,
            } => {
                assert_eq!(occurred_at_utc, "2026-12-12T18:00:00Z");
                assert_eq!(strategy_id, expected_id);
                assert!(!parameters.is_empty());
                assert_eq!(parameters, strat.parameters_summary());
            }
            other => panic!("expected StrategyConfigured, got {other:?}"),
        }
    }
}

#[test]
fn meta_filter_quantity_never_increases_and_api_cost_is_decimal() {
    use ballast_engine::agent_client::{
        estimate_api_cost_gbp, filtered_quantity, MetaFilterAction, MetaFilterResponseV1,
        TokenUsage,
    };
    use rust_decimal::Decimal;

    let response = |action, mult: &str| MetaFilterResponseV1 {
        feature_schema_version: 1,
        action,
        size_multiplier: mult.to_owned(),
        confidence: "1".to_owned(),
        rationale: "test".to_owned(),
    };
    let original = Decimal::new(9433, 6);
    assert_eq!(
        filtered_quantity(original, &response(MetaFilterAction::Approve, "1")).unwrap(),
        Some(original)
    );
    assert_eq!(
        filtered_quantity(original, &response(MetaFilterAction::Veto, "0")).unwrap(),
        None
    );
    assert_eq!(
        filtered_quantity(original, &response(MetaFilterAction::Scale, "0.5")).unwrap(),
        Some(Decimal::new(47165, 7))
    );
    assert_eq!(
        filtered_quantity(original, &response(MetaFilterAction::Scale, "0")).unwrap(),
        None
    );
    assert!(
        filtered_quantity(original, &response(MetaFilterAction::Scale, "1.5")).is_err(),
        "a scale-up response must be rejected, never increase quantity"
    );

    let usage = TokenUsage {
        prompt_tokens: 1_000,
        completion_tokens: 500,
    };
    let cost = estimate_api_cost_gbp(usage, Decimal::new(2, 5));
    assert_eq!(cost, Decimal::new(3, 2));
    assert_eq!(cost.to_string(), "0.03");
    assert_eq!(estimate_api_cost_gbp(usage, Decimal::ZERO), Decimal::ZERO);
}

#[test]
fn fx_loader_rejects_invalid_rates_and_covers_paper_usd_pairs() {
    use ballast_engine::config::load_gbp_fx_yaml;
    let file = tempfile::NamedTempFile::new().unwrap();
    for line in ["SOL/USD: 0", "BTC/USD: -1", "BTC/GBP: 0.5"] {
        std::fs::write(file.path(), format!("gbp_fx:\n  {line}\n")).unwrap();
        assert!(load_gbp_fx_yaml(file.path()).is_err(), "{line}");
    }
    let fx = load_gbp_fx_yaml(std::path::Path::new("../config/fx.example.yaml")).unwrap();
    for s in ["BTC/USD", "ETH/USD", "SOL/USD"] {
        assert!(fx.configured_rate(&Symbol::parse(s).unwrap()).is_some());
    }
}
