#![forbid(unsafe_code)]

use ballast_engine::audit::MemoryAuditLog;
use ballast_engine::kill_switch::KillSwitch;
use ballast_engine::ledger::PaperLedger;
use ballast_engine::live::kraken::{
    parse_private_ws_message, private_ws_subscribe_frames, KrakenError, KrakenPrivateRestClient,
    KrakenPrivateWsClient, KrakenPrivateWsConfig, KrakenWebSocketToken,
    KrakenWebSocketTokenProvider, ReqwestKrakenTransport,
};
use ballast_engine::live::{
    load_venue_credentials, CredentialLabels, LiveVenue, SecretReadError, SecretRef, SecretSource,
    SecretString,
};
use ballast_engine::signal::Side;
use ballast_engine::transport::BackoffPolicy;
use base64::Engine as _;
use futures_util::{SinkExt, StreamExt};
use std::collections::VecDeque;
use std::io;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tempfile::tempdir;
use tokio::net::TcpListener;
use tokio::sync::{mpsc, watch};
use tokio_tungstenite::accept_async;
use tokio_tungstenite::tungstenite::Message;

#[path = "support/mock_kraken.rs"]
mod mock_kraken;
use mock_kraken::{verify_kraken_signature, MockKrakenHttpServer};

const KEY_PLACEHOLDER: &str = "placeholder-api-key-not-a-real-secret";
const TOKEN_ONE: &str = "placeholder-ws-token-one";
const TOKEN_TWO: &str = "placeholder-ws-token-two";
const TOKEN_REST: &str = "placeholder-ws-token-rest-marker";

fn placeholder_secret_b64() -> String {
    base64::engine::general_purpose::STANDARD.encode("placeholder-api-secret")
}

#[derive(Clone)]
struct StubSecretSource {
    key: String,
    secret_b64: String,
}

impl SecretSource for StubSecretSource {
    fn load(&self, reference: &SecretRef) -> Result<SecretString, SecretReadError> {
        let value = if reference.account.ends_with("-key") {
            &self.key
        } else {
            &self.secret_b64
        };
        SecretString::new(value.clone())
    }
}

struct StubTokenProvider {
    tokens: Mutex<VecDeque<Result<KrakenWebSocketToken, KrakenError>>>,
    calls: Arc<AtomicUsize>,
}

impl StubTokenProvider {
    fn new(
        tokens: Vec<Result<KrakenWebSocketToken, KrakenError>>,
        calls: Arc<AtomicUsize>,
    ) -> Self {
        Self {
            tokens: Mutex::new(tokens.into()),
            calls,
        }
    }
}

impl KrakenWebSocketTokenProvider for StubTokenProvider {
    fn fetch_websocket_token(&self) -> Result<KrakenWebSocketToken, KrakenError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.tokens
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pop_front()
            .unwrap_or(Err(KrakenError::TokenUnavailable))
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

#[test]
fn websocket_token_rest_call_is_signed_and_redacted() {
    let secret_b64 = placeholder_secret_b64();
    let server_secret = secret_b64.clone();
    let server = MockKrakenHttpServer::start(move |request| {
        if !verify_kraken_signature(KEY_PLACEHOLDER, &server_secret, request) {
            return (
                200,
                r#"{"error":["EAPI:Invalid signature"],"result":{}}"#.to_owned(),
            );
        }
        match request.path.as_str() {
            "/0/private/GetWebSocketsToken" => (
                200,
                serde_json::json!({
                    "error": [],
                    "result": {"token": TOKEN_REST, "expires": 900}
                })
                .to_string(),
            ),
            other => (
                200,
                serde_json::json!({"error": [format!("unexpected {other}")], "result": {}})
                    .to_string(),
            ),
        }
    });
    let labels = CredentialLabels::default();
    let source = StubSecretSource {
        key: KEY_PLACEHOLDER.to_owned(),
        secret_b64: secret_b64.clone(),
    };
    let credentials = load_venue_credentials(LiveVenue::Kraken, &labels, &source).expect("creds");
    let transport = ReqwestKrakenTransport::new(server.base_url()).expect("transport");
    let client = KrakenPrivateRestClient::new(&credentials, transport).expect("client");

    let buffer = global_log_buffer();
    buffer.0.lock().unwrap_or_else(|e| e.into_inner()).clear();
    let token = client.get_websockets_token().expect("token");
    assert_eq!(token.expose(), TOKEN_REST);
    assert_eq!(token.expires_in_secs(), 900);
    let requests = server.requests_for("/0/private/GetWebSocketsToken");
    assert_eq!(requests.len(), 1);
    assert!(verify_kraken_signature(
        KEY_PLACEHOLDER,
        &secret_b64,
        &requests[0]
    ));
    assert!(requests[0].body.starts_with("nonce="));
    let signature = requests[0]
        .header("api-sign")
        .expect("signature header")
        .to_owned();
    let logs =
        String::from_utf8_lossy(&buffer.0.lock().unwrap_or_else(|e| e.into_inner())).to_string();
    assert!(!logs.contains(TOKEN_REST));
    assert!(!logs.contains(KEY_PLACEHOLDER));
    assert!(!logs.contains(&secret_b64));
    assert!(!logs.contains(&signature));

    let debug = format!("{token:?} {client:?} {credentials:?}");
    assert!(!debug.contains(TOKEN_REST));
    assert!(!debug.contains(KEY_PLACEHOLDER));
    assert!(!debug.contains(&secret_b64));
    assert!(!debug.contains(&signature));

    let dir = tempdir().expect("tempdir");
    let db_path = dir.path().join("token-ledger.sqlite");
    {
        let ledger = PaperLedger::open(&db_path).expect("ledger");
        let mut audit = MemoryAuditLog::new();
        ledger
            .record_kill_switch(&KillSwitch::engaged_by_default(), "token-test", &mut audit)
            .expect("record kill switch");
        let audit_json = serde_json::to_string(audit.events()).expect("audit json");
        assert!(!audit_json.contains(TOKEN_REST));
        assert!(!audit_json.contains(KEY_PLACEHOLDER));
        assert!(!audit_json.contains(&secret_b64));
        assert!(!audit_json.contains(&signature));
    }
    for entry in std::fs::read_dir(dir.path()).expect("read tempdir") {
        let path = entry.expect("dir entry").path();
        if path.is_file() {
            let bytes = std::fs::read(&path).expect("read file");
            let text = String::from_utf8_lossy(&bytes);
            assert!(!text.contains(TOKEN_REST));
            assert!(!text.contains(KEY_PLACEHOLDER));
            assert!(!text.contains(&secret_b64));
            assert!(!text.contains(&signature));
        }
    }

    let subscribe = private_ws_subscribe_frames(&token).join("\n");
    assert!(subscribe.contains(TOKEN_REST));
    assert!(subscribe.contains("openOrders"));
    assert!(subscribe.contains("ownTrades"));

    // Empty token responses fail closed without echoing venue payloads.
    let empty_server = MockKrakenHttpServer::start(|_| {
        (
            200,
            r#"{"error":[],"result":{"token":"","expires":900}}"#.to_owned(),
        )
    });
    let transport = ReqwestKrakenTransport::new(empty_server.base_url()).expect("transport");
    let empty_client = KrakenPrivateRestClient::new(&credentials, transport).expect("client");
    assert_eq!(
        empty_client.get_websockets_token().unwrap_err(),
        KrakenError::TokenUnavailable
    );
}

#[tokio::test]
async fn private_ws_subscribes_with_token_delivers_fill_refreshes_token_and_clears_on_shutdown() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind ws");
    let addr = listener.local_addr().expect("addr");
    let frames = Arc::new(Mutex::new(Vec::<String>::new()));
    let frames_server = Arc::clone(&frames);
    let server = tokio::spawn(async move {
        let Ok((stream, _)) = listener.accept().await else {
            return;
        };
        let Ok(mut ws) = accept_async(stream).await else {
            return;
        };
        loop {
            let next = tokio::time::timeout(Duration::from_secs(5), ws.next()).await;
            let Ok(message) = next else {
                break;
            };
            match message {
                Some(Ok(Message::Text(text))) => {
                    let text = text.to_string();
                    frames_server
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push(text.clone());
                    if text.contains("ownTrades") && text.contains(TOKEN_ONE) {
                        let _ = ws
                            .send(Message::Text(
                                r#"{"channelName":"ownTrades","event":"subscriptionStatus","status":"subscribed","subscription":{"name":"ownTrades"}}"#
                                    .to_owned()
                                    .into(),
                            ))
                            .await;
                        let _ = ws
                            .send(Message::Text(
                                r#"[ [ { "trade_id": "T-1", "ordertxid": "O-KRAKEN-1", "pair": "XBT/USD", "time": 1796256005.25, "type": "buy", "ordertype": "limit", "price": "50000.0", "cost": "500.0", "fee": "1.0", "vol": "0.01", "cl_ord_id": "stra-ent-1" } ], "ownTrades", {"sequence": 1} ]"#
                                    .to_owned()
                                    .into(),
                            ))
                            .await;
                    }
                }
                Some(Ok(Message::Ping(_))) => {}
                Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                _ => {}
            }
        }
    });

    let calls = Arc::new(AtomicUsize::new(0));
    let provider = StubTokenProvider::new(
        vec![
            KrakenWebSocketToken::new(TOKEN_ONE, 900),
            KrakenWebSocketToken::new(TOKEN_TWO, 900),
        ],
        Arc::clone(&calls),
    );
    let config = KrakenPrivateWsConfig {
        url: format!("ws://{addr}"),
        refresh_margin: Duration::from_secs(60),
        max_token_age: Some(Duration::from_millis(60)),
        reconnect: BackoffPolicy {
            base: Duration::from_millis(10),
            max: Duration::from_millis(20),
            max_jitter_ms: 2,
        },
    };
    let client = KrakenPrivateWsClient::new(config, Arc::new(provider));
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
        assert!(!audit_json.contains(TOKEN_ONE));
        assert!(!audit_json.contains(TOKEN_TWO));
    }

    let handle = tokio::spawn(client.clone().run(events_tx, shutdown_rx));

    let mut saw_subscribed = false;
    let mut saw_fill = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < deadline && !(saw_subscribed && saw_fill) {
        if let Ok(Some(event)) =
            tokio::time::timeout(Duration::from_millis(200), events_rx.recv()).await
        {
            match event {
                ballast_engine::live::kraken::KrakenPrivateEvent::Subscribed { channel } => {
                    if channel == "ownTrades" {
                        saw_subscribed = true;
                    }
                }
                ballast_engine::live::kraken::KrakenPrivateEvent::Fill(fill) => {
                    assert_eq!(fill.trade_id, "T-1");
                    assert_eq!(fill.broker_order_id, "O-KRAKEN-1");
                    assert_eq!(fill.client_order_id, "stra-ent-1");
                    assert_eq!(fill.symbol, "BTC/USD");
                    assert_eq!(fill.side, Side::Buy);
                    assert_eq!(fill.quantity, "0.01");
                    assert_eq!(fill.price, "50000.0");
                    assert_eq!(fill.fee_amount, "1.0");
                    assert_eq!(fill.fee_asset, "USD");
                    saw_fill = true;
                }
                _ => {}
            }
        }
    }
    assert!(saw_subscribed, "expected subscription acknowledgement");
    assert!(saw_fill, "expected fill event from private stream");

    // Wait for the proactive token refresh flow to reach the server.
    let refresh_deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        let snapshot = frames.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let saw_token_two = snapshot
            .iter()
            .any(|frame| frame.contains(TOKEN_TWO) && frame.contains("openOrders"))
            && snapshot
                .iter()
                .any(|frame| frame.contains(TOKEN_TWO) && frame.contains("ownTrades"));
        let saw_unsubscribe = snapshot
            .iter()
            .any(|frame| frame.contains("\"event\":\"unsubscribe\""));
        if saw_token_two && saw_unsubscribe {
            break;
        }
        if tokio::time::Instant::now() >= refresh_deadline {
            panic!("token refresh frames were not observed: {snapshot:?}");
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(client.token_loaded());
    assert_eq!(calls.load(Ordering::SeqCst), 2);

    let snapshot = frames.lock().unwrap_or_else(|e| e.into_inner()).clone();
    assert!(snapshot
        .iter()
        .any(|frame| frame.contains(TOKEN_ONE) && frame.contains("openOrders")));
    assert!(snapshot
        .iter()
        .any(|frame| frame.contains(TOKEN_ONE) && frame.contains("ownTrades")));
    assert!(snapshot
        .iter()
        .all(|frame| !{ frame.contains(TOKEN_ONE) && frame.contains(TOKEN_TWO) }));

    let _ = shutdown_tx.send(true);
    handle.await.expect("ws task").expect("ws loop shutdown");
    assert!(
        !client.token_loaded(),
        "websocket token must be dropped on shutdown"
    );
    let _ = tokio::time::timeout(Duration::from_secs(2), server).await;

    let logs =
        String::from_utf8_lossy(&buffer.0.lock().unwrap_or_else(|e| e.into_inner())).to_string();
    assert!(logs.contains("kraken private websocket subscribed"));
    assert!(logs.contains("kraken private websocket token refreshed"));
    assert!(!logs.contains(TOKEN_ONE));
    assert!(!logs.contains(TOKEN_TWO));

    for entry in std::fs::read_dir(dir.path()).expect("read tempdir") {
        let path = entry.expect("dir entry").path();
        if path.is_file() {
            let bytes = std::fs::read(&path).expect("read file");
            let text = String::from_utf8_lossy(&bytes);
            assert!(
                !text.contains(TOKEN_ONE) && !text.contains(TOKEN_TWO),
                "token leaked into {}",
                path.display()
            );
        }
    }
}

#[tokio::test]
async fn private_ws_fails_closed_when_token_fetch_fails() {
    let calls = Arc::new(AtomicUsize::new(0));
    let provider = StubTokenProvider::new(vec![Err(KrakenError::TokenUnavailable)], calls);
    let config = KrakenPrivateWsConfig {
        url: "ws://127.0.0.1:9".to_owned(),
        refresh_margin: Duration::from_secs(60),
        max_token_age: None,
        reconnect: BackoffPolicy::default(),
    };
    let client = KrakenPrivateWsClient::new(config, Arc::new(provider));
    let (events_tx, _events_rx) = mpsc::channel(4);
    let (_shutdown_tx, shutdown_rx) = watch::channel(false);
    let result = client.clone().run(events_tx, shutdown_rx).await;
    assert_eq!(result.unwrap_err(), KrakenError::TokenUnavailable);
    assert!(!client.token_loaded());
}

#[tokio::test]
async fn private_ws_fails_closed_when_token_refresh_fails() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind ws");
    let addr = listener.local_addr().expect("addr");
    let server = tokio::spawn(async move {
        let Ok((stream, _)) = listener.accept().await else {
            return;
        };
        let Ok(mut ws) = accept_async(stream).await else {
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
    let provider = StubTokenProvider::new(
        vec![
            KrakenWebSocketToken::new(TOKEN_ONE, 900),
            Err(KrakenError::TokenUnavailable),
        ],
        Arc::clone(&calls),
    );
    let config = KrakenPrivateWsConfig {
        url: format!("ws://{addr}"),
        refresh_margin: Duration::from_secs(60),
        max_token_age: Some(Duration::from_millis(40)),
        reconnect: BackoffPolicy {
            base: Duration::from_millis(10),
            max: Duration::from_millis(20),
            max_jitter_ms: 2,
        },
    };
    let client = KrakenPrivateWsClient::new(config, Arc::new(provider));
    let (events_tx, _events_rx) = mpsc::channel(4);
    let (_shutdown_tx, shutdown_rx) = watch::channel(false);
    let result = tokio::time::timeout(
        Duration::from_secs(3),
        client.clone().run(events_tx, shutdown_rx),
    )
    .await
    .expect("refresh failure should not hang");
    assert_eq!(result.unwrap_err(), KrakenError::TokenUnavailable);
    assert!(!client.token_loaded());
    assert!(calls.load(Ordering::SeqCst) >= 2);
    let _ = tokio::time::timeout(Duration::from_secs(2), server).await;
}

#[test]
fn private_ws_parser_rejects_malformed_frames_without_echoing_payloads() {
    assert!(matches!(
        parse_private_ws_message("{not-json"),
        Err(KrakenError::InvalidResponse(_))
    ));
    assert!(matches!(
        parse_private_ws_message(r#"["payload", "ownTrades"]"#),
        Ok(events) if events.is_empty()
    ));
    assert!(matches!(
        parse_private_ws_message(r#"["payload", "unknownChannel"]"#),
        Err(KrakenError::InvalidResponse(_))
    ));
    let bad_trade = r#"[ [ { "trade_id": "T-1", "ordertxid": "O-1", "pair": "DOGE/USD", "time": 1796256005, "type": "buy", "ordertype": "limit", "price": "1", "fee": "0", "vol": "1" } ], "ownTrades" ]"#;
    let err = parse_private_ws_message(bad_trade).unwrap_err();
    assert!(!err.to_string().contains("DOGE/USD"));
    let subscription_error = r#"{"event":"subscriptionStatus","status":"error","subscription":{"name":"openOrders"},"errorMessage":"token placeholder-ws-token-one rejected"}"#;
    let events = parse_private_ws_message(subscription_error).expect("error status parses");
    let rendered = format!("{events:?}");
    assert!(!rendered.contains(TOKEN_ONE));
}
