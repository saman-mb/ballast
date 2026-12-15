#![forbid(unsafe_code)]

use ballast_engine::audit::MemoryAuditLog;
use ballast_engine::kill_switch::KillSwitch;
use ballast_engine::ledger::PaperLedger;
use ballast_engine::live::coinbase::{
    parse_private_ws_message, private_ws_subscribe_frame, sign_coinbase_jwt, CoinbaseError,
    CoinbaseJwt, CoinbaseJwtProvider, CoinbaseJwtSigner, CoinbaseNonceSource, CoinbasePrivateEvent,
    CoinbasePrivateWsClient, CoinbasePrivateWsConfig,
};
use ballast_engine::live::{
    load_venue_credentials, CredentialLabels, LiveVenue, SecretReadError, SecretRef, SecretSource,
    SecretString,
};
use ballast_engine::signal::Side;
use ballast_engine::transport::BackoffPolicy;
use chrono::Utc;
use futures_util::{SinkExt, StreamExt};
use std::collections::VecDeque;
use std::io;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tempfile::tempdir;
use tokio::net::TcpListener;
use tokio::sync::{mpsc, watch};
use tokio_tungstenite::accept_hdr_async;
use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};
use tokio_tungstenite::tungstenite::Message;

#[path = "support/mock_coinbase.rs"]
mod mock_coinbase;
use mock_coinbase::{fixture_key_pem, key_body_marker, verify_coinbase_jwt, KEY_NAME};

#[derive(Clone)]
struct StubSecretSource {
    key: String,
    secret: String,
}

impl SecretSource for StubSecretSource {
    fn load(&self, reference: &SecretRef) -> Result<SecretString, SecretReadError> {
        let value = if reference.account.ends_with("-key") {
            &self.key
        } else {
            &self.secret
        };
        SecretString::new(value.clone())
    }
}

struct StubJwtProvider {
    tokens: Mutex<VecDeque<Result<CoinbaseJwt, CoinbaseError>>>,
    calls: Arc<AtomicUsize>,
}

impl StubJwtProvider {
    fn new(tokens: Vec<Result<CoinbaseJwt, CoinbaseError>>, calls: Arc<AtomicUsize>) -> Self {
        Self {
            tokens: Mutex::new(tokens.into()),
            calls,
        }
    }
}

impl CoinbaseJwtProvider for StubJwtProvider {
    fn fetch_websocket_jwt(&self) -> Result<CoinbaseJwt, CoinbaseError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.tokens
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pop_front()
            .unwrap_or(Err(CoinbaseError::TokenUnavailable))
    }
}

#[derive(Clone)]
struct SharedLogBuffer(Arc<Mutex<Vec<u8>>>);

impl Default for SharedLogBuffer {
    fn default() -> Self {
        Self(Arc::new(Mutex::new(Vec::new())))
    }
}

struct SharedLogWriter(Arc<Mutex<Vec<u8>>>);

impl io::Write for SharedLogWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for SharedLogBuffer {
    type Writer = SharedLogWriter;

    fn make_writer(&'a self) -> Self::Writer {
        SharedLogWriter(Arc::clone(&self.0))
    }
}

fn global_log_buffer() -> SharedLogBuffer {
    static BUFFER: std::sync::OnceLock<SharedLogBuffer> = std::sync::OnceLock::new();
    BUFFER
        .get_or_init(|| {
            let buffer = SharedLogBuffer::default();
            let subscriber = tracing_subscriber::fmt()
                .json()
                .with_ansi(false)
                .with_max_level(tracing::Level::INFO)
                .with_writer(buffer.clone())
                .finish();
            let _ = tracing::subscriber::set_global_default(subscriber);
            buffer
        })
        .clone()
}

fn fixture_jwt(key_pem: &str, now_unix: i64, nonce: &str) -> CoinbaseJwt {
    sign_coinbase_jwt(KEY_NAME, key_pem, None, now_unix, nonce).expect("fixture jwt")
}

#[test]
fn websocket_jwt_redaction_and_audit_sqlite_absence() {
    let key_pem = fixture_key_pem();
    let body_marker = key_body_marker(&key_pem);
    let credentials = load_venue_credentials(
        LiveVenue::CoinbaseAdvanced,
        &CredentialLabels::default(),
        &StubSecretSource {
            key: KEY_NAME.to_owned(),
            secret: key_pem.clone(),
        },
    )
    .expect("credentials");
    let signer = CoinbaseJwtSigner::with_clock_and_nonce(
        &credentials,
        ballast_engine::live::coinbase::CoinbaseClock::fixed(1_700_000_000),
        CoinbaseNonceSource::starting_at(7),
    )
    .expect("signer");
    let jwt = signer.sign_websocket().expect("ws jwt");
    verify_coinbase_jwt(KEY_NAME, &key_pem, jwt.expose(), None, Some(1_700_000_000))
        .expect("ws jwt verifies without uri claim");

    let frame = private_ws_subscribe_frame(&jwt);
    let frame_json: serde_json::Value = serde_json::from_str(&frame).expect("subscribe json");
    assert_eq!(frame_json["type"], "subscribe");
    assert_eq!(frame_json["channel"], "user");
    assert_eq!(frame_json["jwt"], jwt.expose());
    assert!(frame_json.get("product_ids").is_none());

    let debug = format!("{signer:?} {jwt:?} {credentials:?}");
    assert!(!debug.contains(KEY_NAME));
    assert!(!debug.contains(body_marker.as_str()));
    assert!(!debug.contains(jwt.expose()));

    let dir = tempdir().expect("tempdir");
    let db_path = dir.path().join("coinbase-ws-ledger.sqlite");
    {
        let ledger = PaperLedger::open(&db_path).expect("ledger");
        let mut audit = MemoryAuditLog::new();
        ledger
            .record_kill_switch(&KillSwitch::engaged_by_default(), "ws-test", &mut audit)
            .expect("record kill switch");
        let audit_json = serde_json::to_string(audit.events()).expect("audit json");
        for secret in [KEY_NAME, body_marker.as_str(), jwt.expose()] {
            assert!(!audit_json.contains(secret));
        }
    }
    for entry in std::fs::read_dir(dir.path()).expect("read tempdir") {
        let path = entry.expect("dir entry").path();
        if path.is_file() {
            let bytes = std::fs::read(&path).expect("read file");
            let text = String::from_utf8_lossy(&bytes);
            for secret in [KEY_NAME, body_marker.as_str(), jwt.expose()] {
                assert!(
                    !text.contains(secret),
                    "secret leaked into {}",
                    path.display()
                );
            }
        }
    }
}

#[tokio::test]
async fn private_ws_subscribes_with_jwt_delivers_single_fill_refreshes_jwt_and_clears_on_shutdown()
{
    let key_pem = fixture_key_pem();
    let body_marker = key_body_marker(&key_pem);
    let now = Utc::now().timestamp();
    let token_one = fixture_jwt(&key_pem, now, "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
    let token_two = fixture_jwt(&key_pem, now, "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb");
    assert_ne!(token_one.expose(), token_two.expose());

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind ws");
    let addr = listener.local_addr().expect("addr");
    let auth_headers = Arc::new(Mutex::new(Vec::<String>::new()));
    let subscribe_frames = Arc::new(Mutex::new(Vec::<String>::new()));
    let server_key = key_pem.clone();
    let auth_server = Arc::clone(&auth_headers);
    let frames_server = Arc::clone(&subscribe_frames);
    let server = tokio::spawn(async move {
        for connection_index in 0..2 {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            let auth_capture = Arc::clone(&auth_server);
            let Ok(mut ws) = accept_hdr_async(stream, move |req: &Request, resp: Response| {
                let value = req
                    .headers()
                    .get("authorization")
                    .and_then(|value| value.to_str().ok())
                    .unwrap_or_default()
                    .to_owned();
                auth_capture
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(value);
                Ok(resp)
            })
            .await
            else {
                continue;
            };
            loop {
                match tokio::time::timeout(Duration::from_secs(5), ws.next()).await {
                    Ok(Some(Ok(Message::Text(text)))) => {
                        let text = text.to_string();
                        let parsed: serde_json::Value =
                            serde_json::from_str(&text).unwrap_or_default();
                        let jwt_text = parsed
                            .get("jwt")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or_default()
                            .to_owned();
                        if parsed.get("type").and_then(serde_json::Value::as_str)
                            == Some("subscribe")
                        {
                            frames_server
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .push(text.clone());
                            if verify_coinbase_jwt(
                                KEY_NAME,
                                &server_key,
                                &jwt_text,
                                None,
                                Some(Utc::now().timestamp()),
                            )
                            .is_ok()
                            {
                                let _ = ws
                                    .send(Message::Text(
                                        r#"{"channel":"subscriptions","timestamp":"2026-12-12T18:00:00Z","sequence_num":0,"events":[{"type":"subscriptions","subscriptions":{"user":["BTC-USD"]}}]}"#
                                            .to_owned()
                                            .into(),
                                    ))
                                    .await;
                                if connection_index == 0 {
                                    let fill_frame = serde_json::json!({
                                        "channel": "user",
                                        "timestamp": "2026-12-12T18:00:01Z",
                                        "sequence_num": 1,
                                        "events": [{
                                            "type": "update",
                                            "orders": [{
                                                "order_id": "O-WS-1",
                                                "product_id": "BTC-USD",
                                                "side": "BUY",
                                                "order_configuration": {
                                                    "limit_limit_gtc": {
                                                        "base_size": "0.0010",
                                                        "limit_price": "50000.0",
                                                        "post_only": false
                                                    }
                                                },
                                                "client_order_id": "stra-ws-1",
                                                "status": "FILLED",
                                                "order_type": "LIMIT",
                                                "filled_size": "0.0010",
                                                "average_filled_price": "50000.0",
                                                "total_fees": "0.25"
                                            }]
                                        }]
                                    })
                                    .to_string();
                                    let _ = ws.send(Message::Text(fill_frame.into())).await;
                                }
                            } else {
                                let _ = ws
                                    .send(Message::Text(
                                        r#"{"channel":"error","error":"unauthorized","message":"placeholder-ws-token-rejected"}"#
                                            .to_owned()
                                            .into(),
                                    ))
                                    .await;
                            }
                        }
                    }
                    Ok(Some(Ok(Message::Ping(_)))) => {}
                    Ok(Some(Ok(Message::Close(_)))) | Ok(None) | Ok(Some(Err(_))) | Err(_) => break,
                    _ => {}
                }
            }
        }
    });

    let calls = Arc::new(AtomicUsize::new(0));
    let provider = StubJwtProvider::new(
        vec![Ok(token_one.clone()), Ok(token_two.clone())],
        Arc::clone(&calls),
    );
    let config = CoinbasePrivateWsConfig {
        url: format!("ws://{addr}"),
        refresh_margin: Duration::from_secs(30),
        max_token_age: Some(Duration::from_millis(60)),
        reconnect: BackoffPolicy {
            base: Duration::from_millis(10),
            max: Duration::from_millis(20),
            max_jitter_ms: 2,
        },
    };
    let client = CoinbasePrivateWsClient::new(config, Arc::new(provider));
    let (events_tx, mut events_rx) = mpsc::channel(32);
    let (shutdown_tx, shutdown_rx) = watch::channel(false);

    let buffer = global_log_buffer();
    buffer.0.lock().unwrap_or_else(|e| e.into_inner()).clear();
    let dir = tempdir().expect("tempdir");
    let db_path = dir.path().join("ledger.sqlite");
    {
        let ledger = PaperLedger::open(&db_path).expect("ledger");
        let mut audit = MemoryAuditLog::new();
        ledger
            .record_kill_switch(&KillSwitch::engaged_by_default(), "test", &mut audit)
            .expect("record kill switch");
        let audit_json = serde_json::to_string(audit.events()).expect("audit json");
        assert!(!audit_json.contains(token_one.expose()));
        assert!(!audit_json.contains(token_two.expose()));
    }

    let handle = tokio::spawn(client.clone().run(events_tx, shutdown_rx));

    let mut saw_subscribed = false;
    let mut saw_update = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < deadline && !(saw_subscribed && saw_update) {
        if let Ok(Some(event)) =
            tokio::time::timeout(Duration::from_millis(200), events_rx.recv()).await
        {
            match event {
                CoinbasePrivateEvent::Subscribed { channel } => {
                    if channel == "user" {
                        saw_subscribed = true;
                    }
                }
                CoinbasePrivateEvent::OrderUpdate(update) => {
                    assert_eq!(update.broker_order_id, "O-WS-1");
                    assert_eq!(update.client_order_id.as_deref(), Some("stra-ws-1"));
                    assert_eq!(update.symbol, "BTC/USD");
                    assert_eq!(update.side, Side::Buy);
                    assert_eq!(update.filled_quantity, "0.0010");
                    assert_eq!(update.average_filled_price, "50000.0");
                    assert_eq!(update.total_fees, "0.25");
                    assert_eq!(update.status, ballast_engine::broker::OrderStatus::Filled);
                    saw_update = true;
                }
                CoinbasePrivateEvent::Error(message) => {
                    panic!("unexpected private ws error: {message}");
                }
            }
        }
    }
    assert!(saw_subscribed, "expected subscription acknowledgement");
    assert!(saw_update, "expected user order update from private stream");

    let refresh_deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        let headers = auth_headers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if headers.len() >= 2 && calls.load(Ordering::SeqCst) >= 2 {
            break;
        }
        if tokio::time::Instant::now() >= refresh_deadline {
            panic!("jwt refresh reconnect was not observed: {headers:?}");
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(client.jwt_loaded());

    let headers = auth_headers
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    let first_token = headers[0]
        .strip_prefix("Bearer ")
        .expect("bearer header")
        .to_owned();
    let second_token = headers[1]
        .strip_prefix("Bearer ")
        .expect("bearer header")
        .to_owned();
    assert_ne!(first_token, second_token, "reconnect must use a fresh jwt");
    for token in [&first_token, &second_token] {
        verify_coinbase_jwt(
            KEY_NAME,
            &key_pem,
            token,
            None,
            Some(Utc::now().timestamp()),
        )
        .expect("websocket jwt verifies");
    }
    let frames = subscribe_frames
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    assert_eq!(frames.len(), 2);
    for (index, frame) in frames.iter().enumerate() {
        let parsed: serde_json::Value = serde_json::from_str(frame).expect("frame json");
        assert_eq!(parsed["channel"], "user");
        assert_eq!(
            parsed["jwt"].as_str(),
            Some(headers[index].strip_prefix("Bearer ").unwrap())
        );
    }

    let _ = shutdown_tx.send(true);
    handle.await.expect("ws task").expect("ws loop shutdown");
    assert!(
        !client.jwt_loaded(),
        "websocket jwt must be dropped on shutdown"
    );
    let _ = tokio::time::timeout(Duration::from_secs(2), server).await;

    let logs =
        String::from_utf8_lossy(&buffer.0.lock().unwrap_or_else(|e| e.into_inner())).to_string();
    assert!(logs.contains("coinbase private websocket subscribed"));
    assert!(logs.contains("coinbase private websocket refreshing jwt"));
    assert!(!logs.contains(&first_token));
    assert!(!logs.contains(&second_token));
    assert!(!logs.contains(body_marker.as_str()));
    assert!(!logs.contains(KEY_NAME));

    for entry in std::fs::read_dir(dir.path()).expect("read tempdir") {
        let path = entry.expect("dir entry").path();
        if path.is_file() {
            let bytes = std::fs::read(&path).expect("read file");
            let text = String::from_utf8_lossy(&bytes);
            assert!(
                !text.contains(&first_token)
                    && !text.contains(&second_token)
                    && !text.contains(body_marker.as_str()),
                "secret leaked into {}",
                path.display()
            );
        }
    }
}

#[tokio::test]
async fn private_ws_fails_closed_when_jwt_fetch_fails() {
    let calls = Arc::new(AtomicUsize::new(0));
    let provider = StubJwtProvider::new(vec![Err(CoinbaseError::TokenUnavailable)], calls);
    let config = CoinbasePrivateWsConfig {
        url: "ws://127.0.0.1:9".to_owned(),
        refresh_margin: Duration::from_secs(30),
        max_token_age: None,
        reconnect: BackoffPolicy::default(),
    };
    let client = CoinbasePrivateWsClient::new(config, Arc::new(provider));
    let (events_tx, _events_rx) = mpsc::channel(4);
    let (_shutdown_tx, shutdown_rx) = watch::channel(false);
    let result = client.clone().run(events_tx, shutdown_rx).await;
    assert_eq!(result.unwrap_err(), CoinbaseError::TokenUnavailable);
    assert!(!client.jwt_loaded());
}

#[tokio::test]
async fn private_ws_fails_closed_when_jwt_expired_or_about_to_expire() {
    let key_pem = fixture_key_pem();
    let now = Utc::now().timestamp();
    let expired = fixture_jwt(&key_pem, now - 600, "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
    let about_to_expire = fixture_jwt(&key_pem, now - 100, "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb");
    let future = fixture_jwt(&key_pem, now + 60, "cccccccccccccccccccccccccccccccc");

    for token in [expired, about_to_expire, future] {
        let calls = Arc::new(AtomicUsize::new(0));
        let provider = StubJwtProvider::new(vec![Ok(token)], calls);
        let config = CoinbasePrivateWsConfig {
            url: "ws://127.0.0.1:9".to_owned(),
            refresh_margin: Duration::from_secs(30),
            max_token_age: None,
            reconnect: BackoffPolicy::default(),
        };
        let client = CoinbasePrivateWsClient::new(config, Arc::new(provider));
        let (events_tx, _events_rx) = mpsc::channel(4);
        let (_shutdown_tx, shutdown_rx) = watch::channel(false);
        let result = tokio::time::timeout(
            Duration::from_secs(2),
            client.clone().run(events_tx, shutdown_rx),
        )
        .await
        .expect("expired jwt must fail fast");
        assert_eq!(result.unwrap_err(), CoinbaseError::JwtExpired);
        assert!(!client.jwt_loaded());
    }
}

#[tokio::test]
async fn private_ws_fails_closed_when_jwt_refresh_fails() {
    let key_pem = fixture_key_pem();
    let now = Utc::now().timestamp();
    let token_one = fixture_jwt(&key_pem, now, "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind ws");
    let addr = listener.local_addr().expect("addr");
    let server = tokio::spawn(async move {
        let Ok((stream, _)) = listener.accept().await else {
            return;
        };
        let Ok(mut ws) = accept_hdr_async(stream, |_: &Request, resp: Response| Ok(resp)).await
        else {
            return;
        };
        loop {
            match tokio::time::timeout(Duration::from_secs(5), ws.next()).await {
                Ok(Some(Ok(Message::Text(_)))) | Ok(Some(Ok(Message::Ping(_)))) => {}
                Ok(Some(Ok(Message::Close(_)))) | Ok(None) | Ok(Some(Err(_))) | Err(_) => break,
                _ => {}
            }
        }
    });
    let calls = Arc::new(AtomicUsize::new(0));
    let provider = StubJwtProvider::new(
        vec![Ok(token_one), Err(CoinbaseError::TokenUnavailable)],
        Arc::clone(&calls),
    );
    let config = CoinbasePrivateWsConfig {
        url: format!("ws://{addr}"),
        refresh_margin: Duration::from_secs(30),
        max_token_age: Some(Duration::from_millis(40)),
        reconnect: BackoffPolicy {
            base: Duration::from_millis(10),
            max: Duration::from_millis(20),
            max_jitter_ms: 2,
        },
    };
    let client = CoinbasePrivateWsClient::new(config, Arc::new(provider));
    let (events_tx, _events_rx) = mpsc::channel(4);
    let (_shutdown_tx, shutdown_rx) = watch::channel(false);
    let result = tokio::time::timeout(
        Duration::from_secs(3),
        client.clone().run(events_tx, shutdown_rx),
    )
    .await
    .expect("refresh failure should not hang");
    assert_eq!(result.unwrap_err(), CoinbaseError::TokenUnavailable);
    assert!(!client.jwt_loaded());
    assert!(calls.load(Ordering::SeqCst) >= 2);
    let _ = tokio::time::timeout(Duration::from_secs(2), server).await;
}

#[test]
fn private_ws_parser_rejects_malformed_frames_without_echoing_payloads() {
    assert!(matches!(
        parse_private_ws_message("{not-json"),
        Err(CoinbaseError::InvalidResponse(_))
    ));
    assert!(matches!(
        parse_private_ws_message(r#"["payload", "user"]"#),
        Err(CoinbaseError::InvalidResponse(_))
    ));
    assert!(matches!(
        parse_private_ws_message(r#"{"channel":"unknown","events":[]}"#),
        Err(CoinbaseError::InvalidResponse(_))
    ));
    assert!(matches!(
        parse_private_ws_message(r#"{"channel":"user","events":[]}"#),
        Ok(events) if events.is_empty()
    ));
    assert!(
        parse_private_ws_message(r#"{"channel":"heartbeats","events":[]}"#)
            .expect("heartbeat")
            .is_empty()
    );

    let subscribed = parse_private_ws_message(
        r#"{"channel":"subscriptions","events":[{"type":"subscriptions","subscriptions":{"user":["BTC-USD"]}}]}"#,
    )
    .expect("subscription ack");
    assert_eq!(
        subscribed,
        vec![CoinbasePrivateEvent::Subscribed {
            channel: "user".to_owned()
        }]
    );

    let bad_product = serde_json::json!({
        "channel": "user",
        "timestamp": "2026-12-12T18:00:01Z",
        "events": [{
            "type": "update",
            "orders": [{
                "order_id": "O-BAD",
                "product_id": "DOGE-USD",
                "side": "BUY",
                "order_configuration": {
                    "market_market_ioc": {"base_size": "1"}
                },
                "status": "OPEN",
                "filled_size": "0"
            }]
        }]
    })
    .to_string();
    let err = parse_private_ws_message(&bad_product).unwrap_err();
    assert!(matches!(err, CoinbaseError::InvalidResponse(_)));
    assert!(!err.to_string().contains("DOGE-USD"));

    let numeric_fields = serde_json::json!({
        "channel": "user",
        "timestamp": "2026-12-12T18:00:01Z",
        "events": [{
            "type": "update",
            "orders": [{
                "order_id": "O-BAD",
                "product_id": "BTC-USD",
                "side": "BUY",
                "order_configuration": {
                    "limit_limit_gtc": {
                        "base_size": 0.01,
                        "limit_price": "50000.0",
                        "post_only": false
                    }
                },
                "status": "OPEN",
                "filled_size": "0"
            }]
        }]
    })
    .to_string();
    assert!(matches!(
        parse_private_ws_message(&numeric_fields),
        Err(CoinbaseError::InvalidResponse(_))
    ));

    let bad_event_type = r#"{"channel":"user","timestamp":"2026-12-12T18:00:01Z","events":[{"type":"mystery","orders":[]}]}"#;
    assert!(matches!(
        parse_private_ws_message(bad_event_type),
        Err(CoinbaseError::InvalidResponse(_))
    ));
    let bad_orders = r#"{"channel":"user","timestamp":"2026-12-12T18:00:01Z","events":[{"type":"update","orders":"nope"}]}"#;
    assert!(matches!(
        parse_private_ws_message(bad_orders),
        Err(CoinbaseError::InvalidResponse(_))
    ));

    let secret_marker = "placeholder-ws-token-secret-marker";
    let error_frame = format!(
        r#"{{"channel":"error","error":"unauthorized","message":"jwt {secret_marker} rejected"}}"#
    );
    let events = parse_private_ws_message(&error_frame).expect("error frame parses");
    let rendered = format!("{events:?}");
    assert!(!rendered.contains(secret_marker));
    assert_eq!(
        events,
        vec![CoinbasePrivateEvent::Error(
            "coinbase private subscription error".to_owned()
        )]
    );
}
