use ballast_engine::adapter::mock::FixtureMockAdapter;
use ballast_engine::transport::{
    run_public_ws_loop, BackoffPolicy, PublicHttpClient, WsTransportConfig,
};
use ballast_engine::{AdapterError, FeedStatus, MarketEvent};
use futures_util::{SinkExt, StreamExt};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::{mpsc, watch};
use tokio_tungstenite::accept_async;
use tokio_tungstenite::tungstenite::Message;

#[tokio::test]
async fn transport_handles_disconnect_malformed_frames_and_book_resync() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let conn_num = Arc::new(AtomicUsize::new(0));
    let conn_num_srv = Arc::clone(&conn_num);

    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let n = conn_num_srv.fetch_add(1, Ordering::SeqCst);
            tokio::spawn(async move {
                let mut ws = accept_async(stream).await.unwrap();
                let _sub = ws.next().await;

                if n == 0 {
                    // Send malformed frame, then a delta BEFORE snapshot (must be dropped), then disconnect.
                    let _ = ws.send(Message::Text("{bad-json".into())).await;
                    let delta = r#"{"event_type":"book_delta","symbol":"BTC/USD","timestamp":"2026-12-12T18:00:00Z","bids":[],"asks":[],"sequence":1}"#;
                    let _ = ws.send(Message::Text(delta.into())).await;
                    let _ = ws.close(None).await;
                } else {
                    // Second connection: send snapshot, then delta.
                    let snap = r#"{"event_type":"book_snapshot","symbol":"BTC/USD","timestamp":"2026-12-12T18:00:01Z","bids":[{"price":"95000","quantity":"1"}],"asks":[{"price":"95010","quantity":"1"}],"sequence":2}"#;
                    let delta = r#"{"event_type":"book_delta","symbol":"BTC/USD","timestamp":"2026-12-12T18:00:02Z","bids":[],"asks":[],"sequence":3}"#;
                    let _ = ws.send(Message::Text(snap.into())).await;
                    let _ = ws.send(Message::Text(delta.into())).await;
                    tokio::time::sleep(Duration::from_millis(200)).await;
                }
            });
        }
    });

    let (tx, mut rx) = mpsc::channel(32);
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let cfg = WsTransportConfig {
        url: format!("ws://{addr}"),
        subscribe_frames: vec![r#"{"op":"subscribe"}"#.to_owned()],
        ping_frame: None,
        backoff: BackoffPolicy {
            base: Duration::from_millis(20),
            max: Duration::from_millis(50),
            max_jitter_ms: 5,
        },
        ping_interval: Duration::from_secs(5),
        stale_timeout: Duration::from_secs(5),
        require_book_resync: true,
        book_resync: None,
        max_session_duration: None,
    };

    let adapter = Arc::new(FixtureMockAdapter::new());
    let handle = tokio::spawn(run_public_ws_loop(cfg, adapter, tx, shutdown_rx));

    let mut saw_snapshot = false;
    let mut saw_delta = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < deadline {
        if let Ok(Some(ev)) = tokio::time::timeout(Duration::from_millis(500), rx.recv()).await {
            match ev {
                MarketEvent::BookDelta { sequence, .. } => {
                    assert_eq!(sequence, 3, "delta before snapshot must be gated out");
                    saw_delta = true;
                    break;
                }
                MarketEvent::BookSnapshot { .. } => {
                    saw_snapshot = true;
                }
                _ => {}
            }
        }
    }

    let _ = shutdown_tx.send(true);
    let _ = handle.await;
    assert!(saw_snapshot);
    assert!(saw_delta);
    assert!(conn_num.load(Ordering::SeqCst) >= 2);
}

#[tokio::test]
async fn transport_marks_silent_feed_stale_and_reconnects() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    tokio::spawn(async move {
        for _ in 0..2 {
            if let Ok((stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut ws = accept_async(stream).await.unwrap();
                    let _ = ws.next().await;
                    tokio::time::sleep(Duration::from_secs(2)).await;
                });
            }
        }
    });

    let (tx, mut rx) = mpsc::channel(16);
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let cfg = WsTransportConfig {
        url: format!("ws://{addr}"),
        subscribe_frames: vec![r#"{"op":"subscribe"}"#.to_owned()],
        ping_frame: None,
        backoff: BackoffPolicy {
            base: Duration::from_millis(10),
            max: Duration::from_millis(20),
            max_jitter_ms: 0,
        },
        ping_interval: Duration::from_secs(5),
        stale_timeout: Duration::from_millis(80),
        require_book_resync: false,
        book_resync: None,
        max_session_duration: None,
    };

    let adapter = Arc::new(FixtureMockAdapter::new());
    let handle = tokio::spawn(run_public_ws_loop(cfg, adapter, tx, shutdown_rx));

    let mut saw_stale = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while tokio::time::Instant::now() < deadline {
        if let Ok(Some(MarketEvent::Status {
            status: FeedStatus::Stale,
            ..
        })) = tokio::time::timeout(Duration::from_millis(300), rx.recv()).await
        {
            saw_stale = true;
            break;
        }
    }

    let _ = shutdown_tx.send(true);
    let _ = handle.await;
    assert!(saw_stale);
}

#[tokio::test]
async fn http_429_retry_after_delays_next_request() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_srv = Arc::clone(&hits);

    tokio::spawn(async move {
        loop {
            if let Ok((mut stream, _)) = listener.accept().await {
                let n = hits_srv.fetch_add(1, Ordering::SeqCst);
                tokio::spawn(async move {
                    let mut buf = [0u8; 512];
                    let _ = stream.read(&mut buf).await;
                    let resp = if n == 0 {
                        "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 1\r\nContent-Length: 0\r\n\r\n"
                    } else {
                        "HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok"
                    };
                    let _ = stream.write_all(resp.as_bytes()).await;
                });
            }
        }
    });

    let client = PublicHttpClient::new(10).unwrap();
    let url = format!("http://{addr}/test");
    let t0 = tokio::time::Instant::now();
    let first = client.get_text(&url).await;
    assert!(matches!(
        first,
        Err(AdapterError::RateLimited {
            retry_after: Some(d),
            ..
        }) if d >= Duration::from_secs(1)
    ));

    let second = client.get_text(&url).await.unwrap();
    assert_eq!(second, "ok");
    assert!(t0.elapsed() >= Duration::from_millis(950));
}

#[tokio::test]
async fn transport_emits_disconnected_on_repeated_connection_drops() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                if let Ok(mut ws) = accept_async(stream).await {
                    let _ = tokio::time::timeout(Duration::from_millis(20), ws.next()).await;
                    let _ = ws.close(None).await;
                }
            });
        }
    });

    let (tx, mut rx) = mpsc::channel(32);
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let cfg = WsTransportConfig {
        url: format!("ws://{addr}"),
        subscribe_frames: vec![r#"{"op":"subscribe"}"#.to_owned()],
        ping_frame: None,
        backoff: BackoffPolicy {
            base: Duration::from_millis(10),
            max: Duration::from_millis(20),
            max_jitter_ms: 0,
        },
        ping_interval: Duration::from_secs(5),
        stale_timeout: Duration::from_secs(5),
        require_book_resync: false,
        book_resync: None,
        max_session_duration: None,
    };

    let adapter = Arc::new(FixtureMockAdapter::new());
    let handle = tokio::spawn(run_public_ws_loop(cfg, adapter, tx, shutdown_rx));

    let mut disconnects = 0usize;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while tokio::time::Instant::now() < deadline && disconnects < 2 {
        if let Ok(Some(MarketEvent::Status {
            status: FeedStatus::Disconnected,
            ..
        })) = tokio::time::timeout(Duration::from_millis(400), rx.recv()).await
        {
            disconnects += 1;
        }
    }

    let _ = shutdown_tx.send(true);
    let _ = handle.await;
    assert!(
        disconnects >= 2,
        "expected repeated Disconnected statuses, saw {disconnects}"
    );
}

#[tokio::test]
async fn book_resync_gates_deltas_per_symbol_until_snapshot() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        if let Ok((stream, _)) = listener.accept().await {
            let mut ws = accept_async(stream).await.unwrap();
            let _sub = ws.next().await;
            let frames = [
                r#"{"event_type":"book_delta","symbol":"ETH/USD","timestamp":"2026-12-12T18:00:00Z","bids":[{"price":"3000","quantity":"1"}],"asks":[],"sequence":1}"#.to_owned(),
                r#"{"event_type":"book_snapshot","symbol":"BTC/USD","timestamp":"2026-12-12T18:00:01Z","bids":[{"price":"95000","quantity":"1"}],"asks":[{"price":"95010","quantity":"1"}],"sequence":2}"#.to_owned(),
                r#"{"event_type":"book_delta","symbol":"ETH/USD","timestamp":"2026-12-12T18:00:02Z","bids":[{"price":"3001","quantity":"1"}],"asks":[],"sequence":3}"#.to_owned(),
                r#"{"event_type":"book_snapshot","symbol":"ETH/USD","timestamp":"2026-12-12T18:00:03Z","bids":[{"price":"3000","quantity":"1"}],"asks":[],"sequence":4}"#.to_owned(),
                r#"{"event_type":"book_delta","symbol":"ETH/USD","timestamp":"2026-12-12T18:00:04Z","bids":[{"price":"3002","quantity":"1"}],"asks":[],"sequence":5}"#.to_owned(),
            ];
            for f in frames {
                let _ = ws.send(Message::Text(f.into())).await;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    });

    let (tx, mut rx) = mpsc::channel(32);
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let cfg = WsTransportConfig {
        url: format!("ws://{addr}"),
        subscribe_frames: vec![r#"{"op":"subscribe"}"#.to_owned()],
        ping_frame: None,
        backoff: BackoffPolicy {
            base: Duration::from_millis(20),
            max: Duration::from_millis(50),
            max_jitter_ms: 5,
        },
        ping_interval: Duration::from_secs(5),
        stale_timeout: Duration::from_secs(5),
        require_book_resync: true,
        book_resync: None,
        max_session_duration: None,
    };
    let adapter = Arc::new(FixtureMockAdapter::new());
    let handle = tokio::spawn(run_public_ws_loop(cfg, adapter, tx, shutdown_rx));

    let mut eth_deltas = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while tokio::time::Instant::now() < deadline && eth_deltas.is_empty() {
        if let Ok(Some(MarketEvent::BookDelta {
            symbol, sequence, ..
        })) = tokio::time::timeout(Duration::from_millis(300), rx.recv()).await
        {
            if symbol.as_str() == "ETH/USD" {
                eth_deltas.push(sequence);
            }
        }
    }
    let _ = shutdown_tx.send(true);
    let _ = handle.await;
    assert_eq!(
        eth_deltas,
        vec![5],
        "ETH/USD deltas must stay gated until ETH/USD has its own snapshot"
    );
}

#[tokio::test]
async fn book_resync_hook_seeds_after_subscribing_on_every_connection() {
    use ballast_engine::transport::BookResync;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let conns = Arc::new(AtomicUsize::new(0));
    let conns_srv = Arc::clone(&conns);
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            conns_srv.fetch_add(1, Ordering::SeqCst);
            tokio::spawn(async move {
                if let Ok(mut ws) = accept_async(stream).await {
                    let _sub = ws.next().await;
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    let _ = ws.close(None).await;
                }
            });
        }
    });

    let hook_calls = Arc::new(AtomicUsize::new(0));
    let sessions = conns.clone();
    let hook_calls_c = Arc::clone(&hook_calls);
    let resync = BookResync::new(move || {
        let calls = Arc::clone(&hook_calls_c);
        assert!(
            sessions.load(Ordering::SeqCst) > calls.load(Ordering::SeqCst),
            "the WebSocket must be open before snapshots so intervening depth can be buffered"
        );
        async move {
            let n = calls.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                Err("seed failed once".to_owned())
            } else {
                Ok(vec![MarketEvent::BookSnapshot {
                    symbol: ballast_engine::Symbol::parse("BTC/USD").unwrap(),
                    timestamp: chrono::Utc::now(),
                    bids: vec![ballast_engine::BookLevel {
                        price: rust_decimal::Decimal::new(95_000, 0),
                        quantity: rust_decimal::Decimal::new(1, 0),
                    }],
                    asks: vec![],
                    sequence: u64::try_from(n).unwrap(),
                }])
            }
        }
    });

    let (tx, mut rx) = mpsc::channel(32);
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let cfg = WsTransportConfig {
        url: format!("ws://{addr}"),
        subscribe_frames: vec![r#"{"op":"subscribe"}"#.to_owned()],
        ping_frame: None,
        backoff: BackoffPolicy {
            base: Duration::from_millis(20),
            max: Duration::from_millis(50),
            max_jitter_ms: 5,
        },
        ping_interval: Duration::from_secs(5),
        stale_timeout: Duration::from_secs(5),
        require_book_resync: true,
        book_resync: Some(resync),
        max_session_duration: None,
    };
    let adapter = Arc::new(FixtureMockAdapter::new());
    let handle = tokio::spawn(run_public_ws_loop(cfg, adapter, tx, shutdown_rx));

    let mut snapshots = 0usize;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < deadline && snapshots < 2 {
        if let Ok(Some(MarketEvent::BookSnapshot { .. })) =
            tokio::time::timeout(Duration::from_millis(300), rx.recv()).await
        {
            snapshots += 1;
        }
    }
    let _ = shutdown_tx.send(true);
    let _ = handle.await;
    assert_eq!(
        snapshots, 2,
        "each successful resync must publish its snapshot"
    );
    assert!(hook_calls.load(Ordering::SeqCst) >= 3);
    assert!(conns.load(Ordering::SeqCst) >= 2);
}

#[tokio::test]
async fn heartbeat_and_malformed_frames_do_not_sustain_market_freshness() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut ws = accept_async(stream).await.unwrap();
        loop {
            for frame in [
                r#"{"event_type":"heartbeat","timestamp":"2026-12-15T00:00:00Z"}"#,
                "{bad",
            ] {
                if ws.send(Message::Text(frame.into())).await.is_err() {
                    return;
                }
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    });
    let (tx, mut rx) = mpsc::channel(32);
    let (stop, shutdown) = watch::channel(false);
    let cfg = WsTransportConfig {
        url: format!("ws://{addr}"),
        subscribe_frames: vec![],
        ping_frame: None,
        backoff: BackoffPolicy::default(),
        ping_interval: Duration::from_secs(5),
        stale_timeout: Duration::from_millis(100),
        require_book_resync: false,
        book_resync: None,
        max_session_duration: None,
    };
    let client = tokio::spawn(run_public_ws_loop(
        cfg,
        Arc::new(FixtureMockAdapter::new()),
        tx,
        shutdown,
    ));
    let stale = tokio::time::timeout(Duration::from_secs(1), async {
        while let Some(ev) = rx.recv().await {
            if let MarketEvent::Status { status, .. } = ev {
                assert_ne!(status, FeedStatus::Connected);
                if status == FeedStatus::Stale {
                    return true;
                }
            }
        }
        false
    })
    .await;
    let _ = stop.send(true);
    let _ = client.await;
    server.abort();
    assert_eq!(stale.ok(), Some(true));
}
