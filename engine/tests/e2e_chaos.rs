use ballast_engine::adapter::mock::FixtureMockAdapter;
use ballast_engine::paper_broker::{PaperFillBroker, VenueFeeSchedule};
use ballast_engine::regime::Regime;
use ballast_engine::risk::{DailyControlsConfig, RiskManager};
use ballast_engine::strategy::{route_intent_to_paper_broker, Intent, IntentKind};
use ballast_engine::transport::{run_public_ws_loop, BackoffPolicy, WsTransportConfig};
use ballast_engine::{
    enforce_scaffold_mode, AdapterRegistry, Allowlist, ConfigError, KillSwitch, MarketEvent,
    MemoryAuditLog, OrderType, PaperLedger, RiskLimits, Symbol, TradingMode,
};
use chrono::{Duration, NaiveDate, Utc};
use futures_util::{SinkExt, StreamExt};
use rust_decimal::Decimal;
use std::sync::Arc;
use tempfile::tempdir;
use tokio::net::TcpListener;
use tokio::sync::{mpsc, watch};
use tokio_tungstenite::accept_async;
use tokio_tungstenite::tungstenite::Message;

#[tokio::test]
async fn e2e_fake_ws_to_paper_fill_and_sqlite_persistence() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut ws = accept_async(stream).await.unwrap();
        let _ = ws.next().await;
        let t0 = Utc::now() + Duration::seconds(2);
        let tick = serde_json::json!({
            "event_type": "tick",
            "symbol": "BTC/GBP",
            "timestamp": t0.to_rfc3339(),
            "bid": "50000",
            "ask": "50010",
            "last": "50005"
        })
        .to_string();
        let _ = ws.send(Message::Text(tick.into())).await;
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    });

    let (tx, mut rx) = mpsc::channel(16);
    let (stx, srx) = watch::channel(false);
    let cfg = WsTransportConfig {
        url: format!("ws://{addr}"),
        subscribe_frames: vec![r#"{"op":"subscribe"}"#.to_owned()],
        ping_frame: None,
        backoff: BackoffPolicy::default(),
        ping_interval: std::time::Duration::from_secs(5),
        stale_timeout: std::time::Duration::from_secs(5),
        require_book_resync: false,
        max_session_duration: None,
    };
    let adapter = Arc::new(FixtureMockAdapter::new());
    let h = tokio::spawn(run_public_ws_loop(cfg, adapter, tx, srx));

    let broker = PaperFillBroker::new("kraken", Decimal::new(1000, 0), VenueFeeSchedule::default());
    broker.set_latency_ms(0);
    let allowlist = Allowlist::example_liquid_crypto();
    let ks = KillSwitch::clear("e2e").unwrap();
    let mut rm = RiskManager::new(
        RiskLimits::scaffold_defaults(),
        DailyControlsConfig::default(),
        NaiveDate::from_ymd_opt(2026, 12, 12).unwrap(),
    );
    let mut audit = MemoryAuditLog::new();
    let sym = Symbol::parse("BTC/GBP").unwrap();
    let intent = Intent {
        intent_id: "e2e-int-1".to_owned(),
        symbol: sym,
        kind: IntentKind::EnterLong,
        order_type: OrderType::Market,
        limit_price: None,
        post_only: false,
        quantity: Decimal::new(5, 3),
        expected_move_bps: 200,
        candle_close_utc: Utc::now(),
    };
    let oid = route_intent_to_paper_broker(
        &intent, &allowlist, &ks, &mut rm, &broker, &mut audit, 50, 0, 25_000, 0,
    )
    .unwrap();

    let dir = tempdir().unwrap();
    let ledger = PaperLedger::open(&dir.path().join("e2e.sqlite")).unwrap();
    ledger
        .ensure_account("strategy_a", Decimal::new(1000, 0))
        .unwrap();
    ledger
        .record_signal_and_order_accepted(
            "e2e-sig-1",
            &oid,
            &intent.intent_id,
            "strategy_a",
            "BTC/GBP",
            "buy",
            intent.quantity,
            &mut audit,
        )
        .unwrap();

    let mut filled = false;
    while let Ok(Some(ev)) =
        tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv()).await
    {
        let fills = broker.on_market_event(&ev);
        if let Some(f) = fills.first() {
            ledger
                .record_fill_idempotent("strategy_a", f, &mut audit)
                .unwrap();
            filled = true;
            break;
        }
    }
    let _ = stx.send(true);
    let _ = h.await;
    assert!(filled);
    assert_eq!(ledger.recover().unwrap().fill_count, 1);
}

#[test]
fn swap_adapter_proof_and_builtin_registry_construction() {
    let mut reg = AdapterRegistry::with_builtin();
    // Built-in adapters construct cleanly against fixtures without dialing live sockets.
    for name in ["mock", "kraken", "coinbase_advanced", "binance"] {
        assert!(reg.create(name).is_some(), "missing {name}");
    }

    // Swap-adapter proof: register a second mock venue via one registry line.
    reg.register(
        "mock_v2",
        Arc::new(|| Box::new(FixtureMockAdapter::with_name("mock_v2"))),
    );
    let swapped = reg.create("mock_v2").unwrap();
    assert_eq!(swapped.name(), "mock_v2");
    let _ = MarketEvent::Heartbeat {
        timestamp: Utc::now(),
    };
    let _ = Regime::Trend;
    assert_eq!(
        enforce_scaffold_mode(TradingMode::Live),
        Err(ConfigError::LiveModeDisabled)
    );
}
