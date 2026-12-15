#[path = "support/paper_depth.rs"]
mod paper_depth;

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
        let book = paper_depth::snapshot("BTC/GBP", t0 - Duration::seconds(1), 50_000, 50_010);
        ws.send(Message::Text(serde_json::to_string(&book).unwrap().into()))
            .await
            .unwrap();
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
        book_resync: None,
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

#[test]
fn chaos_duplicate_fill_and_dual_account_restart_isolation() {
    use ballast_engine::audit::{FillEconomics, MemoryAuditLog};
    use ballast_engine::broker::{OrderType, TimeInForce};
    use ballast_engine::ledger::PaperLedger;
    use ballast_engine::paper_broker::{PaperFill, PaperFillBroker};
    use ballast_engine::signal::Side;
    use chrono::Utc;
    use rust_decimal::Decimal;
    use tempfile::tempdir;

    let dir = tempdir().unwrap();
    let db = dir.path().join("chaos_dup.sqlite");
    let ledger = PaperLedger::open(&db).unwrap();
    ledger
        .ensure_account("strategy_a", Decimal::new(1000, 0))
        .unwrap();
    ledger
        .ensure_account("strategy_b", Decimal::new(1000, 0))
        .unwrap();

    let mut audit = MemoryAuditLog::new();
    let t0 = Utc::now();
    ledger
        .record_order_accepted_full(
            "sig-a",
            "paper-strategy_a-kraken-1",
            "cid-a",
            "strategy_a",
            "BTC/GBP",
            "buy",
            OrderType::Market,
            TimeInForce::Ioc,
            Decimal::new(1, 2),
            None,
            false,
            t0,
            &mut audit,
        )
        .unwrap();

    let fill = PaperFill {
        fill_id: "pfill-strategy_a-2".to_owned(),
        broker_order_id: "paper-strategy_a-kraken-1".to_owned(),
        client_order_id: "cid-a".to_owned(),
        symbol: "BTC/GBP".to_owned(),
        side: Side::Buy,
        quantity: Decimal::new(1, 2),
        price: Decimal::new(50_000, 0),
        fee_amount: Decimal::new(125, 2),
        fee_asset: "GBP".to_owned(),
        slippage_gbp: Decimal::ZERO,
        is_maker: false,
        filled_at_utc: t0,
        economics: FillEconomics {
            filled_at_utc: t0.to_rfc3339(),
            base_asset: "BTC".to_owned(),
            quote_asset: "GBP".to_owned(),
            quantity: "0.01".to_owned(),
            fee_amount: "1.25".to_owned(),
            fee_asset: "GBP".to_owned(),
            gbp_value: "500.00".to_owned(),
            gbp_fx_rate: "1".to_owned(),
            gbp_fx_source: Some("native_gbp".to_owned()),
        },
    };
    assert!(ledger
        .record_fill_idempotent("strategy_a", &fill, &mut audit)
        .unwrap());
    // Duplicate event must be ignored (no double fill).
    assert!(!ledger
        .record_fill_idempotent("strategy_a", &fill, &mut audit)
        .unwrap());

    let rec = ledger.recover().unwrap();
    let brk_a = PaperFillBroker::new_for_account(
        "strategy_a",
        "kraken",
        Decimal::new(1000, 0),
        Default::default(),
    );
    let open_a: Vec<_> = rec
        .open_orders
        .into_iter()
        .filter(|o| o.account_id == "strategy_a")
        .collect();
    brk_a.rehydrate(
        rec.accounts
            .iter()
            .find(|(a, _)| a == "strategy_a")
            .unwrap()
            .1,
        Default::default(),
        open_a,
        rec.next_seq,
    );
    assert_eq!(brk_a.quote_cash(), Decimal::new(49875, 2));
}

#[test]
fn e2e_non_gbp_fill_books_gbp_cash_and_ledger_matches_broker() {
    use ballast_engine::fx::GbpFxRates;
    use ballast_engine::paper_broker::VenueFeeSchedule;
    use ballast_engine::risk::RiskManager;
    use ballast_engine::{Allowlist, KillSwitch, MarketEvent};
    use chrono::Duration;
    use std::str::FromStr;

    let mut fx = GbpFxRates::new();
    let sol = Symbol::parse("SOL/USD").unwrap();
    fx.set(sol.clone(), Decimal::from_str("0.4").unwrap());

    let fees = VenueFeeSchedule {
        maker_bps: Decimal::new(25, 0),
        taker_bps: Decimal::new(40, 0),
        default_slippage_bps: Decimal::ZERO,
    };
    let broker = PaperFillBroker::new("kraken", Decimal::new(1000, 0), fees);
    broker.set_latency_ms(0);
    broker.set_gbp_fx_rates(fx.clone());

    let allowlist = Allowlist::example_liquid_crypto();
    let kill_switch = KillSwitch::clear("e2e fx").unwrap();
    let mut rm = RiskManager::new(
        RiskLimits::scaffold_defaults(),
        DailyControlsConfig::default(),
        NaiveDate::from_ymd_opt(2026, 12, 12).unwrap(),
    );
    let mut audit = MemoryAuditLog::new();
    let t0 = Utc::now();
    let intent = Intent {
        intent_id: "e2e-fx-int".to_owned(),
        symbol: sol.clone(),
        kind: IntentKind::EnterLong,
        order_type: OrderType::Market,
        limit_price: None,
        post_only: false,
        quantity: Decimal::ONE,
        expected_move_bps: 200,
        candle_close_utc: t0,
    };
    let notional_pence = fx
        .gbp_pence(&sol, intent.quantity, Decimal::new(100, 0))
        .unwrap();
    let oid = route_intent_to_paper_broker(
        &intent,
        &allowlist,
        &kill_switch,
        &mut rm,
        &broker,
        &mut audit,
        50,
        0,
        notional_pence,
        0,
    )
    .unwrap();

    let dir = tempdir().unwrap();
    let ledger = PaperLedger::open(&dir.path().join("e2e_fx.sqlite")).unwrap();
    ledger
        .ensure_account("strategy_a", Decimal::new(1000, 0))
        .unwrap();
    ledger
        .record_order_accepted_full(
            "e2e-fx-sig",
            &oid,
            "e2e-fx-int",
            "strategy_a",
            "SOL/USD",
            "buy",
            OrderType::Market,
            ballast_engine::TimeInForce::Ioc,
            Decimal::ONE,
            None,
            false,
            t0,
            &mut audit,
        )
        .unwrap();
    broker.on_market_event(&paper_depth::snapshot("SOL/USD", t0, 99, 100));
    let fills = broker.on_market_event(&MarketEvent::Tick {
        symbol: sol,
        timestamp: t0 + Duration::seconds(1),
        bid: Decimal::new(99, 0),
        ask: Decimal::new(100, 0),
        last: Decimal::new(100, 0),
    });
    assert_eq!(fills.len(), 1);
    let f = &fills[0];
    assert_eq!(f.economics.gbp_fx_source.as_deref(), Some("paper_fx"));
    assert_eq!(f.economics.gbp_fx_rate, "0.4");
    assert_eq!(f.economics.gbp_value, "40.0");
    // £1000 - £40 notional - £0.16 fee = £959.84
    assert_eq!(broker.quote_cash(), Decimal::from_str("959.84").unwrap());

    ledger
        .record_fill_idempotent("strategy_a", f, &mut audit)
        .unwrap();
    let rec = ledger.recover().unwrap();
    let cash = rec
        .accounts
        .iter()
        .find(|(a, _)| a == "strategy_a")
        .unwrap()
        .1;
    assert_eq!(cash, broker.quote_cash());
}

#[tokio::test]
async fn e2e_fake_ws_duplicate_market_event_yields_one_fill_and_one_ledger_row() {
    use ballast_engine::broker::OrderType;
    use ballast_engine::strategy::{Intent, IntentKind};
    use chrono::Utc;
    use rust_decimal::Decimal;
    use tokio::net::TcpListener;
    use tokio::sync::{mpsc, watch};
    use tokio_tungstenite::accept_async;
    use tokio_tungstenite::tungstenite::Message;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut ws = accept_async(stream).await.unwrap();
        let _ = ws.next().await;
        let t0 = Utc::now() + Duration::seconds(2);
        let book = paper_depth::snapshot("BTC/GBP", t0 - Duration::seconds(1), 50_000, 50_010);
        ws.send(Message::Text(serde_json::to_string(&book).unwrap().into()))
            .await
            .unwrap();
        let tick = serde_json::json!({
            "event_type": "tick",
            "symbol": "BTC/GBP",
            "timestamp": t0.to_rfc3339(),
            "bid": "50000",
            "ask": "50010",
            "last": "50005"
        })
        .to_string();
        // The fake server replays the exact same market event frame twice.
        let _ = ws.send(Message::Text(tick.clone().into())).await;
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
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
        book_resync: None,
        max_session_duration: None,
    };
    let adapter = Arc::new(FixtureMockAdapter::new());
    let h = tokio::spawn(run_public_ws_loop(cfg, adapter, tx, srx));

    let broker = PaperFillBroker::new("kraken", Decimal::new(1000, 0), VenueFeeSchedule::default());
    broker.set_latency_ms(0);
    let allowlist = Allowlist::example_liquid_crypto();
    let ks = KillSwitch::clear("e2e duplicate").unwrap();
    let mut rm = RiskManager::new(
        RiskLimits::scaffold_defaults(),
        DailyControlsConfig::default(),
        NaiveDate::from_ymd_opt(2026, 12, 12).unwrap(),
    );
    let mut audit = MemoryAuditLog::new();
    let sym = Symbol::parse("BTC/GBP").unwrap();
    let intent = Intent {
        intent_id: "e2e-dup-int-1".to_owned(),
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
    let db = dir.path().join("e2e_dup.sqlite");
    let ledger = PaperLedger::open(&db).unwrap();
    ledger
        .ensure_account("strategy_a", Decimal::new(1000, 0))
        .unwrap();
    ledger
        .record_signal_and_order_accepted(
            "e2e-dup-sig-1",
            &oid,
            &intent.intent_id,
            "strategy_a",
            "BTC/GBP",
            "buy",
            intent.quantity,
            &mut audit,
        )
        .unwrap();

    let mut fills_seen = 0usize;
    let mut ticks_seen = 0usize;
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
    while ticks_seen < 2 && tokio::time::Instant::now() < deadline {
        match tokio::time::timeout(std::time::Duration::from_millis(500), rx.recv()).await {
            Ok(Some(ev)) => {
                if matches!(ev, MarketEvent::Tick { .. }) {
                    ticks_seen += 1;
                }
                for f in broker.on_market_event(&ev) {
                    fills_seen += 1;
                    ledger
                        .record_fill_idempotent("strategy_a", &f, &mut audit)
                        .unwrap();
                }
            }
            Ok(None) => break,
            Err(_) => {}
        }
    }
    let _ = stx.send(true);
    let _ = h.await;

    assert_eq!(ticks_seen, 2, "the duplicate frame must traverse transport");
    assert_eq!(fills_seen, 1, "one market event must produce one fill");
    assert_eq!(ledger.recover().unwrap().fill_count, 1);
    let conn = rusqlite::Connection::open(&db).unwrap();
    let rows: i64 = conn
        .query_row("SELECT COUNT(*) FROM fills", [], |r| r.get(0))
        .unwrap();
    assert_eq!(rows, 1, "duplicate event must persist one ledger row");
}
