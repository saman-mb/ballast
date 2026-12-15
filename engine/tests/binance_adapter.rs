use ballast_engine::adapter::binance::{
    BinanceAdapter, BINANCE_MAX_OUTBOUND_MSGS_PER_SEC, BINANCE_MAX_SESSION_HOURS,
    BINANCE_PING_INTERVAL_SECS,
};
use ballast_engine::transport::TokenBucketRateLimiter;
use ballast_engine::{
    AdapterError, AdapterRegistry, CandleInterval, MarketDataAdapter, QuotePolicy, Symbol, Venue,
};
use std::time::Duration;

#[test]
fn binance_adapter_capabilities_and_no_gbp_policy() {
    let reg = AdapterRegistry::with_builtin();
    let adapter = reg.create("binance").unwrap();
    assert_eq!(adapter.venue(), Venue::Binance);
    assert!(!adapter.capabilities().has_gbp_pairs);
    assert_eq!(adapter.capabilities().quote_policy, QuotePolicy::UsdtOnly);
    assert_eq!(
        adapter.capabilities().max_outbound_msgs_per_sec,
        BINANCE_MAX_OUTBOUND_MSGS_PER_SEC
    );
    assert_eq!(BINANCE_PING_INTERVAL_SECS, 20);
    assert_eq!(BINANCE_MAX_SESSION_HOURS, 24);

    let btc_usdt = Symbol::parse("BTC/USDT").unwrap();
    assert_eq!(adapter.to_native_symbol(&btc_usdt).unwrap(), "btcusdt");
    assert_eq!(adapter.from_native_symbol("BTCUSDT").unwrap(), btc_usdt);

    let btc_gbp = Symbol::parse("BTC/GBP").unwrap();
    assert!(matches!(
        adapter.to_native_symbol(&btc_gbp),
        Err(AdapterError::Unsupported(_))
    ));
}

#[test]
fn binance_parses_combined_streams_and_detects_depth_gap() {
    let mut adapter = BinanceAdapter::new();
    let trade = r#"{"stream":"btcusdt@trade","data":{"e":"trade","E":1765562400000,"s":"BTCUSDT","p":"95000.00","q":"0.01","T":1765562400000,"m":false}}"#;
    let kline = r#"{"stream":"btcusdt@kline_5m","data":{"e":"kline","E":1765562400000,"s":"BTCUSDT","k":{"t":1765562400000,"T":1765562700000,"s":"BTCUSDT","i":"5m","o":"95000","c":"95050","h":"95100","l":"94950","v":"10.5","x":true}}}"#;
    let depth = r#"{"stream":"btcusdt@depth@100ms","data":{"e":"depthUpdate","E":1765562400000,"s":"BTCUSDT","U":100,"u":101,"b":[["95000.00","1.0"]],"a":[["95010.00","1.0"]]}}"#;

    for frame in [trade, kline] {
        assert!(!adapter.parse_ws_message(frame).unwrap().is_empty());
    }

    // depthUpdate before snapshot -> Desync.
    assert!(matches!(
        adapter.parse_ws_message(depth),
        Err(AdapterError::Desync(_))
    ));

    // Seed snapshot -> valid depthUpdate -> stale depthUpdate ignored -> gap Desync.
    adapter.apply_depth_snapshot(&Symbol::parse("BTC/USDT").unwrap(), 99, vec![], vec![]);
    assert_eq!(adapter.parse_ws_message(depth).unwrap().len(), 1);
    assert!(adapter.parse_ws_message(depth).unwrap().is_empty());
    let gap = r#"{"stream":"btcusdt@depth@100ms","data":{"e":"depthUpdate","E":1765562400000,"s":"BTCUSDT","U":105,"u":106,"b":[],"a":[]}}"#;
    assert!(matches!(
        adapter.parse_ws_message(gap),
        Err(AdapterError::Desync(_))
    ));

    let shutdown = r#"{"event":"serverShutdown"}"#;
    assert!(matches!(
        adapter.parse_ws_message(shutdown),
        Err(AdapterError::Reconnect(_))
    ));

    adapter.last_update_id = Some(100);
    assert!(adapter.check_depth_sequence(101, 102).is_ok());
    assert!(matches!(
        adapter.check_depth_sequence(105, 106),
        Err(AdapterError::Desync(_))
    ));

    let subs = adapter
        .subscribe_messages(&[Symbol::parse("BTC/USDT").unwrap()], &[CandleInterval::M5])
        .unwrap();
    assert!(subs[0].contains("btcusdt@kline_5m"));
}

#[test]
fn binance_http_status_mapping() {
    assert!(matches!(
        BinanceAdapter::map_http_status(451, None),
        AdapterError::Unsupported(_)
    ));
    assert!(matches!(
        BinanceAdapter::map_http_status(418, None),
        AdapterError::RateLimited { .. }
    ));
    assert!(matches!(
        BinanceAdapter::map_http_status(429, Some(5)),
        AdapterError::RateLimited {
            retry_after: Some(d),
            ..
        } if d == Duration::from_secs(5)
    ));
}

#[tokio::test]
async fn binance_rate_limiter_delays_sixth_message_in_one_second() {
    let limiter = TokenBucketRateLimiter::new(BINANCE_MAX_OUTBOUND_MSGS_PER_SEC);
    let t0 = tokio::time::Instant::now();
    for _ in 0..6 {
        limiter.acquire().await;
    }
    assert!(t0.elapsed() >= Duration::from_millis(150));
}

#[tokio::test]
async fn binance_usdt_only_depth_seed_exchange_info_and_reconnect() {
    use ballast_engine::adapter::binance::{
        BinanceAdapter, BINANCE_MAX_SESSION_HOURS, BINANCE_PING_INTERVAL_SECS,
    };
    use ballast_engine::adapter::MarketDataAdapter;
    use ballast_engine::domain::{MarketEvent, Symbol};
    use ballast_engine::transport::PublicHttpClient;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    assert_eq!(BINANCE_PING_INTERVAL_SECS, 20);
    assert_eq!(BINANCE_MAX_SESSION_HOURS, 24);

    let adapter = BinanceAdapter::new();
    let usd = Symbol::parse("BTC/USD").unwrap();
    let usdt = Symbol::parse("BTC/USDT").unwrap();
    assert!(adapter.to_native_symbol(&usd).is_err());
    assert!(adapter.from_native_symbol("BTCUSD").is_err());
    assert_eq!(adapter.to_native_symbol(&usdt).unwrap(), "btcusdt");

    let ex_info = r#"{"symbols":[{"symbol":"BTCUSDT","filters":[{"filterType":"PRICE_FILTER","tickSize":"0.01"},{"filterType":"LOT_SIZE","minQty":"0.0001","stepSize":"0.0001"},{"filterType":"NOTIONAL","minNotional":"10.0"}]}]}"#;
    let metas = adapter.parse_instrument_meta(ex_info).unwrap();
    assert_eq!(metas.len(), 1);
    assert_eq!(metas[0].tick_decimals, 2);
    assert_eq!(metas[0].lot_decimals, 4);

    // Local HTTP /depth snapshot server.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        if let Ok((mut sock, _)) = listener.accept().await {
            let mut buf = [0u8; 512];
            let _ = sock.read(&mut buf).await;
            let body =
                r#"{"lastUpdateId":100,"bids":[["50000.0","1.0"]],"asks":[["50010.0","1.0"]]}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = sock.write_all(resp.as_bytes()).await;
        }
    });

    let http = PublicHttpClient::new(5).unwrap();
    let snaps = adapter
        .seed_depth_snapshots(
            &format!("http://{addr}"),
            &http,
            std::slice::from_ref(&usdt),
            100,
        )
        .await
        .unwrap();
    assert!(matches!(
        snaps.as_slice(),
        [MarketEvent::BookSnapshot { sequence: 100, .. }]
    ));

    // Valid depthUpdate after snapshot succeeds; gap triggers Desync.
    let ok_delta = r#"{"stream":"btcusdt@depth","data":{"e":"depthUpdate","E":1700000000000,"s":"BTCUSDT","U":101,"u":102,"b":[["50001.0","1.0"]],"a":[]}}"#;
    assert!(adapter.parse_ws_message(ok_delta).is_ok());
    let gap_delta = r#"{"stream":"btcusdt@depth","data":{"e":"depthUpdate","E":1700000001000,"s":"BTCUSDT","U":105,"u":106,"b":[["50002.0","1.0"]],"a":[]}}"#;
    assert!(adapter.parse_ws_message(gap_delta).is_err());

    // serverShutdown triggers Reconnect.
    let shutdown = r#"{"event":"serverShutdown"}"#;
    assert!(adapter.parse_ws_message(shutdown).is_err());
}

#[tokio::test]
async fn binance_session_duration_cap_reconnects_transport() {
    use ballast_engine::adapter::binance::{BinanceAdapter, BINANCE_MAX_SESSION_HOURS};
    use ballast_engine::adapter::MarketDataAdapter;
    use ballast_engine::transport::{run_public_ws_loop, BackoffPolicy, WsTransportConfig};
    use ballast_engine::{FeedStatus, MarketEvent, Symbol};
    use futures_util::StreamExt;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use tokio::net::TcpListener;
    use tokio::sync::{mpsc, watch};
    use tokio_tungstenite::accept_async;

    assert_eq!(BINANCE_MAX_SESSION_HOURS, 24);
    assert_eq!(BINANCE_PING_INTERVAL_SECS, 20);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let connections = Arc::new(AtomicUsize::new(0));
    let connections_srv = Arc::clone(&connections);
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let connections_srv = Arc::clone(&connections_srv);
            tokio::spawn(async move {
                connections_srv.fetch_add(1, Ordering::SeqCst);
                if let Ok(mut ws) = accept_async(stream).await {
                    while let Some(Ok(_)) = ws.next().await {}
                }
            });
        }
    });

    let adapter: Arc<dyn MarketDataAdapter> = Arc::new(BinanceAdapter::new());
    let subs = adapter
        .subscribe_messages(&[Symbol::parse("BTC/USDT").unwrap()], &[CandleInterval::M5])
        .unwrap();
    let (tx, mut rx) = mpsc::channel(32);
    let (sd_tx, sd_rx) = watch::channel(false);
    let cfg = WsTransportConfig {
        url: format!("ws://{addr}"),
        subscribe_frames: subs,
        ping_frame: None,
        backoff: BackoffPolicy {
            base: Duration::from_millis(10),
            max: Duration::from_millis(30),
            max_jitter_ms: 0,
        },
        ping_interval: Duration::from_millis(15),
        stale_timeout: Duration::from_secs(5),
        require_book_resync: false,
        book_resync: None,
        // Same rollover path the daemon uses for Binance's 24h cap, scaled down.
        max_session_duration: Some(Duration::from_millis(60)),
    };
    let handle = tokio::spawn(run_public_ws_loop(cfg, adapter, tx, sd_rx));

    let mut saw_disconnect = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while tokio::time::Instant::now() < deadline
        && !(connections.load(Ordering::SeqCst) >= 2 && saw_disconnect)
    {
        if let Ok(Some(MarketEvent::Status { status, .. })) =
            tokio::time::timeout(Duration::from_millis(100), rx.recv()).await
        {
            if status == FeedStatus::Disconnected {
                saw_disconnect = true;
            }
        }
    }
    let _ = sd_tx.send(true);
    let _ = handle.await;
    assert!(
        connections.load(Ordering::SeqCst) >= 2,
        "session-duration cap must close and reconnect the socket"
    );
    assert!(saw_disconnect);
}

#[tokio::test]
async fn binance_pings_continue_but_pongs_alone_cannot_mask_a_stale_market() {
    use ballast_engine::adapter::binance::{BinanceAdapter, BINANCE_MAX_SESSION_HOURS};
    use ballast_engine::adapter::MarketDataAdapter;
    use ballast_engine::transport::{run_public_ws_loop, BackoffPolicy, WsTransportConfig};
    use ballast_engine::{FeedStatus, MarketEvent, Symbol};
    use futures_util::{SinkExt, StreamExt};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use tokio::net::TcpListener;
    use tokio::sync::{mpsc, watch};
    use tokio_tungstenite::accept_async;
    use tokio_tungstenite::tungstenite::Message;

    assert_eq!(BINANCE_PING_INTERVAL_SECS, 20);
    assert_eq!(BINANCE_MAX_SESSION_HOURS, 24);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let connections = Arc::new(AtomicUsize::new(0));
    let pings = Arc::new(AtomicUsize::new(0));
    let connections_srv = Arc::clone(&connections);
    let pings_srv = Arc::clone(&pings);
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let connections_srv = Arc::clone(&connections_srv);
            let pings_srv = Arc::clone(&pings_srv);
            tokio::spawn(async move {
                connections_srv.fetch_add(1, Ordering::SeqCst);
                if let Ok(mut ws) = accept_async(stream).await {
                    while let Some(Ok(msg)) = ws.next().await {
                        match msg {
                            Message::Ping(payload) => {
                                pings_srv.fetch_add(1, Ordering::SeqCst);
                                let _ = ws.send(Message::Pong(payload)).await;
                            }
                            Message::Close(_) => break,
                            _ => {}
                        }
                    }
                }
            });
        }
    });

    let adapter: Arc<dyn MarketDataAdapter> = Arc::new(BinanceAdapter::new());
    let subs = adapter
        .subscribe_messages(&[Symbol::parse("BTC/USDT").unwrap()], &[CandleInterval::M5])
        .unwrap();
    let (tx, mut rx) = mpsc::channel(32);
    let (sd_tx, sd_rx) = watch::channel(false);
    let cfg = WsTransportConfig {
        url: format!("ws://{addr}"),
        subscribe_frames: subs,
        ping_frame: None,
        backoff: BackoffPolicy {
            base: Duration::from_millis(10),
            max: Duration::from_millis(30),
            max_jitter_ms: 0,
        },
        // Several successful keepalive exchanges precede the market timeout.
        ping_interval: Duration::from_millis(20),
        stale_timeout: Duration::from_millis(150),
        require_book_resync: false,
        book_resync: None,
        max_session_duration: None,
    };
    let handle = tokio::spawn(run_public_ws_loop(cfg, adapter, tx, sd_rx));

    tokio::time::sleep(Duration::from_millis(260)).await;
    let _ = sd_tx.send(true);
    let _ = handle.await;

    let mut saw_stale = false;
    while let Ok(ev) = rx.try_recv() {
        if matches!(
            ev,
            MarketEvent::Status {
                status: FeedStatus::Stale,
                ..
            }
        ) {
            saw_stale = true;
        }
    }
    assert!(
        pings.load(Ordering::SeqCst) >= 2,
        "expected multiple keepalive pings"
    );
    assert!(
        connections.load(Ordering::SeqCst) >= 2,
        "stale data must force a resubscription"
    );
    assert!(saw_stale);
}

#[test]
fn batched_depth_update_preserves_continuity_and_kline_end_is_exclusive() {
    let adapter = BinanceAdapter::new();
    let symbol = Symbol::parse("BTC/USDT").unwrap();
    let mut state = ballast_engine::adapter::MarketIntegrity::default();
    let snapshot = adapter.apply_depth_snapshot(&symbol, 100, vec![], vec![]);
    state.observe(&snapshot).unwrap();
    let event_ms = chrono::Utc::now().timestamp_millis() + 5;
    let delta = serde_json::json!({"stream":"btcusdt@depth","data":{"e":"depthUpdate","E":event_ms,"s":"BTCUSDT","U":101,"u":104,"b":[["99","1"]],"a":[["101","1"]]}}).to_string();
    state
        .observe(&adapter.parse_ws_message(&delta).unwrap()[0])
        .unwrap();
    assert_eq!(state.best_quote(&symbol), Some((99.into(), 101.into())));
    let kline = r#"{"stream":"btcusdt@kline_5m","data":{"e":"kline","s":"BTCUSDT","k":{"t":1765562400000,"T":1765562699999,"s":"BTCUSDT","i":"5m","o":"100","c":"100","h":"101","l":"99","v":"10","x":true}}}"#;
    state
        .observe(&adapter.parse_ws_message(kline).unwrap()[0])
        .unwrap();
}
