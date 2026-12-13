use ballast_engine::agent_client::{
    read_spool_signals, FeatureSnapshotV1, MetaFilterAction, MetaFilterResponseV1,
    OpenAiMetaFilterClient,
};
use ballast_engine::config::{AgentConfig, AgentMode};
use ballast_engine::indicators::{adx, atr, bollinger, donchian, rsi, z_score, OhlcBar};
use ballast_engine::paper_broker::{PaperFillBroker, VenueFeeSchedule};
use ballast_engine::regime::{Regime, RegimeRouter};
use ballast_engine::risk::{DailyControlsConfig, RiskManager};
use ballast_engine::strategy::{
    route_intent_to_paper_broker, CandleAggregator, Intent, IntentKind,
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
