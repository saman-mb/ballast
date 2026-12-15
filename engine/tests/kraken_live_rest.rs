#![forbid(unsafe_code)]

use ballast_engine::broker::{
    Broker, BrokerError, OrderRequest, OrderStatus, OrderType, TimeInForce,
};
use ballast_engine::config::TradingMode;
use ballast_engine::ledger::PaperLedger;
use ballast_engine::live::kraken::{
    from_native_symbol, parse_private_ws_message, sign_kraken_request, to_native_symbol,
    venue_client_order_id, KrakenError, KrakenExecutionBroker, KrakenNonceSource,
    KrakenPrivateEvent, KrakenWebSocketTokenProvider, ReqwestKrakenTransport,
};
use ballast_engine::live::{
    engine_preflight, live_routing_disabled_message, run_live_preflight, CredentialLabels,
    KeyScope, LiveAuthorization, LiveVenue, PreflightInput, ScopeProbeError, SecretReadError,
    SecretRef, SecretSource, SecretString, TradeOnlyScopeProbe,
};
use ballast_engine::{
    enforce_scaffold_mode, run_scaffold, ConfigError, KillSwitch, MemoryAuditLog,
};
use base64::Engine as _;
use chrono::Utc;
use rust_decimal::Decimal;
use serde_json::json;
use std::collections::BTreeMap;
use std::path::Path;
use std::str::FromStr;
use tempfile::tempdir;

#[path = "support/mock_kraken.rs"]
mod mock_kraken;
use mock_kraken::{verify_kraken_signature, MockKrakenHttpServer};

const KEY_PLACEHOLDER: &str = "placeholder-api-key-not-a-real-secret";
const FIXED_SIGNATURE_BALANCE: &str =
    "1T0N4t9p37HMk7r7mNJYrOqP8IKNGeoFNckPnOhg6fdQri/LgBP/xJmVQGKRudTDxfB2Smk/LJyij9Tb+HXMyg==";
const FIXED_SIGNATURE_ADD_ORDER: &str =
    "zk0TJbZEaEC6yNAT3rs6d//qdAfYPrtMjtvN7EnAsCneNvhkIEpLbHK4/fldBHfPXVCntVwkd8qWwJZxXQQp8g==";

const PASSING_SOAK_YAML: &str = "review_version: 1
decision: pass
gates:
  net_pnl_positive: true
  green_active_days: true
  non_red_days: true
  worst_day: true
  profit_factor: true
  fee_drag: true
  uptime: true
  zero_panics: true
";

fn placeholder_secret_b64() -> String {
    base64::engine::general_purpose::STANDARD.encode("placeholder-api-secret")
}

fn cleared_switch() -> KillSwitch {
    KillSwitch::clear("operator clear after preflight").expect("non-empty reason")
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

struct TradeOnlyProbe;

impl TradeOnlyScopeProbe for TradeOnlyProbe {
    fn query_key_scope(&self, _venue: LiveVenue) -> Result<KeyScope, ScopeProbeError> {
        Ok(KeyScope::trade_only())
    }
}

fn passing_auth(venue: LiveVenue, key: &str, secret_b64: &str) -> LiveAuthorization {
    let dir = tempdir().expect("tempdir");
    let soak = dir.path().join("soak.yaml");
    std::fs::write(&soak, PASSING_SOAK_YAML).expect("write soak");
    let labels = CredentialLabels::default();
    let source = StubSecretSource {
        key: key.to_owned(),
        secret_b64: secret_b64.to_owned(),
    };
    let probe = TradeOnlyProbe;
    let kill_switch = KillSwitch::engaged_by_default();
    let outcome = run_live_preflight(&PreflightInput {
        live_requested: true,
        venue,
        labels: &labels,
        secret_source: &source,
        scope_probe: &probe,
        soak_review_path: &soak,
        kill_switch: Some(&kill_switch),
    });
    outcome
        .authorize()
        .expect("passing preflight authorization")
}

fn broker_for(
    server: &MockKrakenHttpServer,
    key: &str,
    secret_b64: &str,
    start_nonce: u64,
) -> KrakenExecutionBroker<ReqwestKrakenTransport> {
    let transport = ReqwestKrakenTransport::new(server.base_url()).expect("transport");
    let auth = passing_auth(LiveVenue::Kraken, key, secret_b64);
    KrakenExecutionBroker::with_nonce(auth, transport, KrakenNonceSource::starting_at(start_nonce))
        .expect("broker")
}

fn ok_json(value: serde_json::Value) -> (u16, String) {
    (200, value.to_string())
}

fn add_order_fixture(txid: &str) -> (u16, String) {
    ok_json(json!({
        "error": [],
        "result": {
            "descr": {"order": "buy 0.01 XBTUSD @ limit 50000.0"},
            "txid": [txid]
        }
    }))
}

fn limit_order(client_order_id: &str, quantity: &str) -> OrderRequest {
    OrderRequest {
        client_order_id: client_order_id.to_owned(),
        symbol: "BTC/USD".to_owned(),
        side: ballast_engine::Side::Buy,
        order_type: OrderType::Limit,
        time_in_force: TimeInForce::Gtc,
        quantity: quantity.to_owned(),
        limit_price: Some(Decimal::from_str("50000.0").expect("decimal")),
        post_only: false,
        created_at_utc: None,
    }
}

#[test]
fn kraken_signing_matches_fixed_vectors_and_nonces_increase() {
    let secret_b64 = placeholder_secret_b64();
    assert_eq!(
        base64::engine::general_purpose::STANDARD
            .decode(&secret_b64)
            .expect("base64"),
        b"placeholder-api-secret"
    );

    let signed = sign_kraken_request(
        KEY_PLACEHOLDER,
        &secret_b64,
        "/0/private/Balance",
        1_700_000_000_000,
        &BTreeMap::new(),
    )
    .expect("sign balance");
    assert_eq!(signed.path(), "/0/private/Balance");
    assert_eq!(signed.body(), "nonce=1700000000000");
    assert_eq!(signed.headers().api_key(), KEY_PLACEHOLDER);
    assert_eq!(signed.headers().api_sign(), FIXED_SIGNATURE_BALANCE);

    let mut params = BTreeMap::new();
    params.insert("cl_ord_id".to_owned(), "stra-ent-1".to_owned());
    params.insert("ordertype".to_owned(), "limit".to_owned());
    params.insert("pair".to_owned(), "XBTUSD".to_owned());
    params.insert("price".to_owned(), "50000.0".to_owned());
    params.insert("timeinforce".to_owned(), "GTC".to_owned());
    params.insert("type".to_owned(), "buy".to_owned());
    params.insert("volume".to_owned(), "0.01".to_owned());
    let signed = sign_kraken_request(
        KEY_PLACEHOLDER,
        &secret_b64,
        "/0/private/AddOrder",
        1_700_000_000_001,
        &params,
    )
    .expect("sign add order");
    assert_eq!(
        signed.body(),
        "nonce=1700000000001&cl_ord_id=stra-ent-1&ordertype=limit&pair=XBTUSD&price=50000.0&timeinforce=GTC&type=buy&volume=0.01"
    );
    assert_eq!(signed.headers().api_sign(), FIXED_SIGNATURE_ADD_ORDER);

    let debug = format!("{signed:?} {:?}", signed.headers());
    assert!(!debug.contains(KEY_PLACEHOLDER));
    assert!(!debug.contains(&secret_b64));
    assert!(!debug.contains(FIXED_SIGNATURE_ADD_ORDER));

    let err = sign_kraken_request(
        KEY_PLACEHOLDER,
        "not-base64!!",
        "/0/private/Balance",
        1,
        &BTreeMap::new(),
    )
    .unwrap_err();
    assert_eq!(err, KrakenError::InvalidSecret);
    assert!(!err.to_string().contains("not-base64"));

    let nonces = KrakenNonceSource::starting_at(500);
    let clone = nonces.clone();
    assert_eq!(nonces.next(), 500);
    assert_eq!(clone.next(), 501);
    assert_eq!(nonces.next(), 502);

    let process_a = KrakenNonceSource::process_default();
    let process_b = KrakenNonceSource::process_default();
    let first = process_a.next();
    let second = process_b.next();
    assert!(second > first);
    assert!(process_a.next() > second);
}

#[test]
fn mock_rest_accepts_valid_signature_and_retries_idempotently() {
    let secret_b64 = placeholder_secret_b64();
    let server_secret = secret_b64.clone();
    let server = MockKrakenHttpServer::start(move |request| {
        if !verify_kraken_signature(KEY_PLACEHOLDER, &server_secret, request) {
            return ok_json(json!({"error": ["EAPI:Invalid signature"], "result": {}}));
        }
        match request.path.as_str() {
            "/0/private/AddOrder" => add_order_fixture("O-KRAKEN-1"),
            other => ok_json(json!({"error": [format!("unexpected {other}")], "result": {}})),
        }
    });
    let broker = broker_for(&server, KEY_PLACEHOLDER, &secret_b64, 1_700_000_000_000);
    broker.apply_kill_switch(&cleared_switch());
    assert_eq!(broker.name(), "kraken");

    let order = limit_order("stra-ent-1", "0.01");
    let ack = broker.submit(&order).expect("submit");
    assert_eq!(ack.broker_order_id, "O-KRAKEN-1");
    assert_eq!(ack.client_order_id, "stra-ent-1");
    assert_eq!(ack.status, OrderStatus::Open);

    let requests = server.requests_for("/0/private/AddOrder");
    assert_eq!(requests.len(), 1);
    let request = &requests[0];
    assert_eq!(request.method, "POST");
    assert!(verify_kraken_signature(
        KEY_PLACEHOLDER,
        &secret_b64,
        request
    ));
    assert_eq!(
        request.body,
        "nonce=1700000000000&cl_ord_id=stra-ent-1&ordertype=limit&pair=XBTUSD&price=50000.0&timeinforce=GTC&type=buy&volume=0.01"
    );
    assert!(!request.body.contains("leverage"));
    assert!(!request.body.contains("withdraw"));

    let retry = broker.submit(&order).expect("idempotent retry");
    assert_eq!(retry, ack);
    assert_eq!(server.requests_for("/0/private/AddOrder").len(), 1);

    let mut conflicting = order.clone();
    conflicting.quantity = "0.02".to_owned();
    let err = broker.submit(&conflicting).unwrap_err();
    assert!(matches!(err, BrokerError::Rejected(_)));
    assert!(err.to_string().contains("conflict"));
    assert_eq!(server.requests_for("/0/private/AddOrder").len(), 1);
}

#[test]
fn mock_rest_rejects_bad_signature_without_leaking_secrets() {
    let secret_b64 = placeholder_secret_b64();
    let server_secret = secret_b64.clone();
    let server = MockKrakenHttpServer::start(move |request| {
        if !verify_kraken_signature(KEY_PLACEHOLDER, &server_secret, request) {
            return ok_json(json!({"error": ["EAPI:Invalid signature"], "result": {}}));
        }
        add_order_fixture("O-KRAKEN-1")
    });
    let wrong_secret = base64::engine::general_purpose::STANDARD.encode("placeholder-wrong-secret");
    let broker = broker_for(&server, KEY_PLACEHOLDER, &wrong_secret, 1_700_000_000_000);
    broker.apply_kill_switch(&cleared_switch());

    let err = broker
        .submit(&limit_order("stra-ent-1", "0.01"))
        .unwrap_err();
    assert!(matches!(err, BrokerError::Rejected(_)));
    let message = err.to_string();
    assert!(message.contains("authentication rejected"), "{message}");
    assert!(!message.contains(KEY_PLACEHOLDER));
    assert!(!message.contains(&wrong_secret));
    assert!(!message.contains(&secret_b64));

    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    let signature = requests[0]
        .header("api-sign")
        .unwrap_or_default()
        .to_owned();
    assert!(!signature.is_empty());
    assert!(!message.contains(&signature));
    let debug = format!("{broker:?}");
    assert!(!debug.contains(KEY_PLACEHOLDER));
    assert!(!debug.contains(&wrong_secret));
    assert!(!debug.contains(&signature));
}

#[test]
fn symbol_mapping_hits_allowlist_before_rest() {
    assert_eq!(to_native_symbol("BTC/USD").unwrap(), "XBT/USD");
    assert_eq!(to_native_symbol("BTC/GBP").unwrap(), "XBT/GBP");
    assert_eq!(to_native_symbol("ETH/USD").unwrap(), "ETH/USD");
    assert_eq!(to_native_symbol("SOL/USD").unwrap(), "SOL/USD");
    assert_eq!(from_native_symbol("XBT/USD").unwrap(), "BTC/USD");
    assert_eq!(from_native_symbol("XBTUSD").unwrap(), "BTC/USD");
    assert_eq!(from_native_symbol("XBT/GBP").unwrap(), "BTC/GBP");
    assert_eq!(
        to_native_symbol("DOGE/USD").unwrap_err(),
        KrakenError::SymbolNotAllowed("DOGE/USD".to_owned())
    );

    assert_eq!(venue_client_order_id("stra-ent-1").unwrap(), "stra-ent-1");
    let long_a = venue_client_order_id("very-long-engine-client-order-id-0001").unwrap();
    let long_b = venue_client_order_id("very-long-engine-client-order-id-0001").unwrap();
    assert!(long_a.len() <= 18);
    assert_eq!(long_a, long_b);
    assert_ne!(
        long_a,
        venue_client_order_id("very-long-engine-client-order-id-0002").unwrap()
    );

    let server = MockKrakenHttpServer::start(|_| add_order_fixture("O-NEVER"));
    let secret_b64 = placeholder_secret_b64();
    let broker = broker_for(&server, KEY_PLACEHOLDER, &secret_b64, 1);
    broker.apply_kill_switch(&cleared_switch());

    for bad_symbol in ["DOGE/USD", "btc/usd", "BTC/USDT", ""] {
        let mut order = limit_order("stra-ent-bad", "0.01");
        order.symbol = bad_symbol.to_owned();
        let err = broker.submit(&order).unwrap_err();
        assert!(matches!(err, BrokerError::Rejected(_)));
        assert!(err.to_string().contains("not allowed"));
    }
    assert!(
        server.requests().is_empty(),
        "symbols outside the allowlist must never reach the private REST transport"
    );
}

#[test]
fn mock_rest_fee_sync_and_order_quantities_stay_decimal_text() {
    let source = include_str!("../src/live/kraken.rs");
    for forbidden in ["f32", "f64", "as_f64", "as_f32", "to_f64", "to_f32"] {
        assert!(
            !source.contains(forbidden),
            "kraken live adapter must not use {forbidden}"
        );
    }

    let secret_b64 = placeholder_secret_b64();
    let server_secret = secret_b64.clone();
    let server = MockKrakenHttpServer::start(move |request| {
        if !verify_kraken_signature(KEY_PLACEHOLDER, &server_secret, request) {
            return ok_json(json!({"error": ["EAPI:Invalid signature"], "result": {}}));
        }
        match request.path.as_str() {
            "/0/private/TradeVolume" => ok_json(json!({
                "error": [],
                "result": {
                    "fee_maker": "0.16",
                    "fee_taker": "0.26",
                    "fees": {"XBTUSD": {"fee": "0.26"}}
                }
            })),
            "/0/private/AddOrder" => add_order_fixture("O-KRAKEN-1"),
            other => ok_json(json!({"error": [format!("unexpected {other}")], "result": {}})),
        }
    });
    let broker = broker_for(&server, KEY_PLACEHOLDER, &secret_b64, 1_700_000_000_000);
    broker.apply_kill_switch(&cleared_switch());

    let tier = broker.sync_fee_tier("BTC/USD").expect("fee sync");
    assert_eq!(tier.maker_bps, Decimal::from_str("16").unwrap());
    assert_eq!(tier.taker_bps, Decimal::from_str("26").unwrap());
    assert_eq!(
        tier.fee_tier_text,
        "maker_bps=16;taker_bps=26;slippage_bps=5"
    );
    assert_eq!(broker.fee_tier_text(), tier.fee_tier_text);
    let volume_requests = server.requests_for("/0/private/TradeVolume");
    assert_eq!(volume_requests.len(), 1);
    assert!(verify_kraken_signature(
        KEY_PLACEHOLDER,
        &secret_b64,
        &volume_requests[0]
    ));
    assert!(volume_requests[0].body.contains("pair=XBTUSD"));

    let order = limit_order("stra-ent-1", "0.0100");
    broker.submit(&order).expect("submit decimal quantity");
    let add_requests = server.requests_for("/0/private/AddOrder");
    assert_eq!(add_requests.len(), 1);
    assert!(add_requests[0].body.contains("volume=0.0100"));

    let bad_order = limit_order("stra-ent-bad", "NaN");
    let err = broker.submit(&bad_order).unwrap_err();
    assert!(matches!(err, BrokerError::Rejected(_)));
    assert_eq!(server.requests_for("/0/private/AddOrder").len(), 1);

    let frame = r#"[ [ { "trade_id": "T-1", "ordertxid": "O-KRAKEN-1", "pair": "XBT/USD", "time": 1796256005.25, "type": "buy", "ordertype": "limit", "price": "50000.0", "cost": "500.0", "fee": "1.0", "vol": "0.01", "cl_ord_id": "stra-ent-1" } ], "ownTrades", {"sequence": 1} ]"#;
    let events = parse_private_ws_message(frame).expect("parse fill");
    assert_eq!(events.len(), 1);
    let KrakenPrivateEvent::Fill(fill) = &events[0] else {
        panic!("expected fill event");
    };
    assert_eq!(fill.trade_id, "T-1");
    assert_eq!(fill.symbol, "BTC/USD");
    assert_eq!(fill.side, ballast_engine::Side::Buy);
    assert_eq!(fill.quantity, "0.01");
    assert_eq!(fill.price, "50000.0");
    assert_eq!(fill.fee_amount, "1.0");
    assert_eq!(fill.fee_asset, "USD");

    broker.apply_private_event(&events[0]).expect("first fill");
    broker
        .apply_private_event(&events[0])
        .expect("duplicate fill");
    let fills = broker.fills();
    assert_eq!(fills.len(), 1, "a duplicate fill event records once");
    assert_eq!(
        fills[0].fee_tier_text,
        "maker_bps=16;taker_bps=26;slippage_bps=5"
    );
    assert_eq!(fills[0].quantity, "0.01");
    assert_eq!(
        broker.position("BTC/USD"),
        Decimal::from_str("0.01").unwrap()
    );

    let numeric_volume = r#"[ [ { "trade_id": "T-2", "ordertxid": "O-KRAKEN-1", "pair": "XBT/USD", "time": 1796256005, "type": "buy", "ordertype": "limit", "price": "50000", "fee": "1.0", "vol": 0.01 } ], "ownTrades" ]"#;
    assert!(matches!(
        parse_private_ws_message(numeric_volume),
        Err(KrakenError::InvalidResponse(_))
    ));
    assert!(matches!(
        parse_private_ws_message("{not-json"),
        Err(KrakenError::InvalidResponse(_))
    ));
}

struct ReconciliationFixture {
    _dir: tempfile::TempDir,
    ledger: PaperLedger,
}

fn seeded_ledger() -> ReconciliationFixture {
    let dir = tempdir().expect("tempdir");
    let db_path = dir.path().join("ledger.sqlite");
    let ledger = PaperLedger::open(&db_path).expect("ledger");
    ledger
        .ensure_account("kraken-live", Decimal::new(1000, 0))
        .expect("account");
    let mut audit = MemoryAuditLog::new();
    ledger
        .record_order_accepted_full(
            "sig-1",
            "O-KRAKEN-1",
            "stra-ent-1",
            "kraken-live",
            "BTC/USD",
            "buy",
            OrderType::Limit,
            TimeInForce::Gtc,
            Decimal::from_str("0.001").unwrap(),
            Some(Decimal::from_str("50000.0").unwrap()),
            false,
            Utc::now(),
            &mut audit,
        )
        .expect("record open order");
    ReconciliationFixture { _dir: dir, ledger }
}

fn open_orders_fixture() -> serde_json::Value {
    json!({
        "error": [],
        "result": {
            "open": {
                "O-KRAKEN-1": {
                    "status": "open",
                    "vol": "0.001",
                    "vol_exec": "0.0",
                    "price": "50000.0",
                    "descr": {
                        "pair": "XBT/USD",
                        "type": "buy",
                        "ordertype": "limit",
                        "price": "50000.0"
                    },
                    "cl_ord_id": "stra-ent-1"
                }
            }
        }
    })
}

#[test]
fn reconciliation_adopts_known_open_order_once_and_matches_balances() {
    let fixture = seeded_ledger();
    let secret_b64 = placeholder_secret_b64();
    let server_secret = secret_b64.clone();
    let server = MockKrakenHttpServer::start(move |request| {
        if !verify_kraken_signature(KEY_PLACEHOLDER, &server_secret, request) {
            return ok_json(json!({"error": ["EAPI:Invalid signature"], "result": {}}));
        }
        match request.path.as_str() {
            "/0/private/OpenOrders" => ok_json(open_orders_fixture()),
            "/0/private/Balance" => ok_json(json!({
                "error": [],
                "result": {"ZGBP": "1000.0", "XXBT": "0.0"}
            })),
            "/0/private/AddOrder" => add_order_fixture("O-DOUBLE"),
            other => ok_json(json!({"error": [format!("unexpected {other}")], "result": {}})),
        }
    });
    let broker = broker_for(&server, KEY_PLACEHOLDER, &secret_b64, 1_700_000_000_000);
    // Startup reconciliation runs while the process default switch is engaged.
    assert!(broker.kill_switch().is_engaged());

    let report = broker
        .reconcile_against_ledger(&fixture.ledger, "kraken-live")
        .expect("reconcile");
    assert_eq!(report.adopted_orders.len(), 1);
    assert_eq!(report.adopted_orders[0].broker_order_id, "O-KRAKEN-1");
    assert_eq!(report.adopted_orders[0].client_order_id, "stra-ent-1");
    assert_eq!(report.adopted_orders[0].symbol, "BTC/USD");
    assert_eq!(
        report.matched_balances.get("GBP"),
        Some(&Decimal::from_str("1000.0").unwrap())
    );
    assert!(server.requests_for("/0/private/CancelAll").is_empty());
    assert!(server.requests_for("/0/private/AddOrder").is_empty());

    let second = broker
        .reconcile_against_ledger(&fixture.ledger, "kraken-live")
        .expect("reconcile again");
    assert!(
        second.adopted_orders.is_empty(),
        "a known open order is adopted only once"
    );
    assert!(server.requests_for("/0/private/AddOrder").is_empty());

    // After the audited clear, retrying the same engine order reuses the
    // adopted venue client-order id without sending a second AddOrder.
    broker.apply_kill_switch(&cleared_switch());
    let retry_order = OrderRequest {
        client_order_id: "stra-ent-1".to_owned(),
        symbol: "BTC/USD".to_owned(),
        side: ballast_engine::Side::Buy,
        order_type: OrderType::Limit,
        time_in_force: TimeInForce::Gtc,
        quantity: "0.001".to_owned(),
        limit_price: Some(Decimal::from_str("50000.0").unwrap()),
        post_only: false,
        created_at_utc: None,
    };
    let ack = broker.submit(&retry_order).expect("idempotent retry");
    assert_eq!(ack.broker_order_id, "O-KRAKEN-1");
    assert_eq!(ack.client_order_id, "stra-ent-1");
    assert!(server.requests_for("/0/private/AddOrder").is_empty());
}

#[test]
fn reconciliation_engages_kill_switch_on_balance_or_order_mismatch() {
    let secret_b64 = placeholder_secret_b64();

    // Balance mismatch: venue holds base asset not explained by the ledger.
    let fixture = seeded_ledger();
    let server_secret = secret_b64.clone();
    let server = MockKrakenHttpServer::start(move |request| {
        if !verify_kraken_signature(KEY_PLACEHOLDER, &server_secret, request) {
            return ok_json(json!({"error": ["EAPI:Invalid signature"], "result": {}}));
        }
        match request.path.as_str() {
            "/0/private/OpenOrders" => ok_json(open_orders_fixture()),
            "/0/private/Balance" => ok_json(json!({
                "error": [],
                "result": {"ZGBP": "1000.0", "XXBT": "0.002"}
            })),
            "/0/private/CancelAll" => ok_json(json!({"error": [], "result": {"count": 1}})),
            "/0/private/AddOrder" => add_order_fixture("O-NEVER"),
            other => ok_json(json!({"error": [format!("unexpected {other}")], "result": {}})),
        }
    });
    let broker = broker_for(&server, KEY_PLACEHOLDER, &secret_b64, 1_700_000_000_000);
    let err = broker
        .reconcile_against_ledger(&fixture.ledger, "kraken-live")
        .unwrap_err();
    assert!(matches!(err, KrakenError::ReconciliationMismatch(_)));
    assert!(broker.kill_switch().is_engaged());
    assert_eq!(server.requests_for("/0/private/CancelAll").len(), 1);
    assert!(server.requests_for("/0/private/AddOrder").is_empty());
    assert!(server.requests_for("/0/private/CancelOrder").is_empty());
    let err = broker
        .submit(&limit_order("stra-ent-new", "0.001"))
        .unwrap_err();
    assert!(err.to_string().contains("kill switch"));
    assert!(server.requests_for("/0/private/AddOrder").is_empty());

    // Order mismatch: venue reports an open order with no ledger match.
    let fixture = seeded_ledger();
    let server_secret = secret_b64.clone();
    let server = MockKrakenHttpServer::start(move |request| {
        if !verify_kraken_signature(KEY_PLACEHOLDER, &server_secret, request) {
            return ok_json(json!({"error": ["EAPI:Invalid signature"], "result": {}}));
        }
        match request.path.as_str() {
            "/0/private/OpenOrders" => ok_json(json!({
                "error": [],
                "result": {
                    "open": {
                        "O-UNKNOWN": {
                            "status": "open",
                            "vol": "0.5",
                            "vol_exec": "0.0",
                            "price": "100.0",
                            "descr": {
                                "pair": "SOL/USD",
                                "type": "buy",
                                "ordertype": "limit",
                                "price": "100.0"
                            },
                            "cl_ord_id": "unknown-1"
                        }
                    }
                }
            })),
            "/0/private/Balance" => ok_json(json!({
                "error": [],
                "result": {"ZGBP": "1000.0", "XXBT": "0.0"}
            })),
            "/0/private/CancelAll" => ok_json(json!({"error": [], "result": {"count": 1}})),
            "/0/private/AddOrder" => add_order_fixture("O-NEVER"),
            other => ok_json(json!({"error": [format!("unexpected {other}")], "result": {}})),
        }
    });
    let broker = broker_for(&server, KEY_PLACEHOLDER, &secret_b64, 1_700_000_000_000);
    let err = broker
        .reconcile_against_ledger(&fixture.ledger, "kraken-live")
        .unwrap_err();
    assert!(matches!(err, KrakenError::ReconciliationMismatch(_)));
    assert!(broker.kill_switch().is_engaged());
    assert_eq!(server.requests_for("/0/private/CancelAll").len(), 1);
    assert!(server.requests_for("/0/private/AddOrder").is_empty());
    assert!(server.requests_for("/0/private/CancelOrder").is_empty());
}

#[test]
fn kill_switch_engage_cancels_all_then_rejects_submit_and_trait_stays_narrow() {
    let secret_b64 = placeholder_secret_b64();
    let server_secret = secret_b64.clone();
    let server = MockKrakenHttpServer::start(move |request| {
        if !verify_kraken_signature(KEY_PLACEHOLDER, &server_secret, request) {
            return ok_json(json!({"error": ["EAPI:Invalid signature"], "result": {}}));
        }
        match request.path.as_str() {
            "/0/private/CancelAll" => ok_json(json!({"error": [], "result": {"count": 2}})),
            "/0/private/AddOrder" => add_order_fixture("O-NEVER"),
            other => ok_json(json!({"error": [format!("unexpected {other}")], "result": {}})),
        }
    });
    let broker = broker_for(&server, KEY_PLACEHOLDER, &secret_b64, 1_700_000_000_000);
    broker.apply_kill_switch(&cleared_switch());
    assert!(!broker.kill_switch().is_engaged());

    let cancelled = broker
        .engage_kill_switch("operator halt")
        .expect("cancel-all");
    assert_eq!(cancelled, 2);
    let cancel_all = server.requests_for("/0/private/CancelAll");
    assert_eq!(cancel_all.len(), 1);
    assert!(verify_kraken_signature(
        KEY_PLACEHOLDER,
        &secret_b64,
        &cancel_all[0]
    ));
    assert!(broker.kill_switch().is_engaged());

    let err = broker
        .submit(&limit_order("stra-ent-1", "0.01"))
        .unwrap_err();
    assert!(matches!(err, BrokerError::Rejected(_)));
    assert!(err.to_string().contains("kill switch"));
    assert!(server.requests_for("/0/private/AddOrder").is_empty());

    let source = include_str!("../src/broker.rs");
    let start = source.find("pub trait Broker {").expect("Broker trait");
    let rest = &source[start..];
    let end = rest.find("\n}").expect("trait end");
    let block = &rest[..end];
    let methods: Vec<&str> = block
        .lines()
        .filter_map(|line| {
            line.trim()
                .strip_prefix("fn ")
                .map(|method| method.split(['(', '<']).next().unwrap_or("").trim())
        })
        .collect();
    assert_eq!(methods, vec!["name", "submit", "cancel", "open_orders"]);
    let lower = block.to_ascii_lowercase();
    for forbidden in [
        "withdraw",
        "transfer",
        "key_export",
        "export_key",
        "exportkey",
    ] {
        assert!(!lower.contains(forbidden));
    }
}

#[test]
fn long_only_sell_open_orders_and_cancel_map_to_private_rest() {
    let secret_b64 = placeholder_secret_b64();
    let server_secret = secret_b64.clone();
    let server = MockKrakenHttpServer::start(move |request| {
        if !verify_kraken_signature(KEY_PLACEHOLDER, &server_secret, request) {
            return ok_json(json!({"error": ["EAPI:Invalid signature"], "result": {}}));
        }
        match request.path.as_str() {
            "/0/private/AddOrder" => add_order_fixture("O-SELL-1"),
            "/0/private/OpenOrders" => ok_json(json!({
                "error": [],
                "result": {
                    "open": {
                        "O-SELL-1": {
                            "status": "open",
                            "vol": "0.004",
                            "vol_exec": "0.0",
                            "price": "50000.0",
                            "descr": {
                                "pair": "XBT/USD",
                                "type": "sell",
                                "ordertype": "limit",
                                "price": "50000.0"
                            },
                            "cl_ord_id": "stra-ex-1"
                        }
                    }
                }
            })),
            "/0/private/CancelOrder" => ok_json(json!({"error": [], "result": {"count": 1}})),
            other => ok_json(json!({"error": [format!("unexpected {other}")], "result": {}})),
        }
    });
    let broker = broker_for(&server, KEY_PLACEHOLDER, &secret_b64, 1_700_000_000_000);
    broker.apply_kill_switch(&cleared_switch());

    let buy_frame = r#"[ [ { "trade_id": "T-BUY", "ordertxid": "O-BUY", "pair": "XBT/USD", "time": 1796256005, "type": "buy", "ordertype": "market", "price": "50000.0", "cost": "500.0", "fee": "1.0", "vol": "0.01", "cl_ord_id": "stra-ent-0" } ], "ownTrades" ]"#;
    for event in parse_private_ws_message(buy_frame).expect("parse buy fill") {
        broker.apply_private_event(&event).expect("apply buy fill");
    }
    assert_eq!(
        broker.position("BTC/USD"),
        Decimal::from_str("0.01").unwrap()
    );

    let mut oversized = limit_order("stra-ex-oversize", "0.02");
    oversized.side = ballast_engine::Side::Sell;
    let err = broker.submit(&oversized).unwrap_err();
    assert!(err.to_string().contains("exceeds open long position"));
    assert!(server.requests_for("/0/private/AddOrder").is_empty());

    let mut reduce = limit_order("stra-ex-1", "0.004");
    reduce.side = ballast_engine::Side::Sell;
    let ack = broker.submit(&reduce).expect("reducing sell");
    assert_eq!(ack.broker_order_id, "O-SELL-1");
    let add_requests = server.requests_for("/0/private/AddOrder");
    assert_eq!(add_requests.len(), 1);
    assert!(add_requests[0].body.contains("type=sell"));
    assert!(add_requests[0].body.contains("pair=XBTUSD"));
    assert!(add_requests[0].body.contains("volume=0.004"));

    let open = broker.open_orders().expect("open orders");
    assert_eq!(open.len(), 1);
    assert_eq!(open[0].symbol, "BTC/USD");
    assert_eq!(open[0].client_order_id, "stra-ex-1");

    let cancelled = broker.cancel("O-SELL-1").expect("cancel");
    assert_eq!(cancelled.status, OrderStatus::Cancelled);
    let cancel_requests = server.requests_for("/0/private/CancelOrder");
    assert_eq!(cancel_requests.len(), 1);
    assert!(cancel_requests[0].body.contains("txid=O-SELL-1"));
}

#[test]
fn balances_and_positions_parse_decimal_text_assets() {
    let secret_b64 = placeholder_secret_b64();
    let server_secret = secret_b64.clone();
    let server = MockKrakenHttpServer::start(move |request| {
        if !verify_kraken_signature(KEY_PLACEHOLDER, &server_secret, request) {
            return ok_json(json!({"error": ["EAPI:Invalid signature"], "result": {}}));
        }
        match request.path.as_str() {
            "/0/private/Balance" => ok_json(json!({
                "error": [],
                "result": {
                    "ZGBP": "1000.0",
                    "ZUSD": "25.5",
                    "XXBT": "0.01",
                    "XETH": "0.0"
                }
            })),
            other => ok_json(json!({"error": [format!("unexpected {other}")], "result": {}})),
        }
    });
    let broker = broker_for(&server, KEY_PLACEHOLDER, &secret_b64, 1_700_000_000_000);
    let balances = broker.balances().expect("balances");
    assert_eq!(
        balances.get("GBP"),
        Some(&Decimal::from_str("1000.0").unwrap())
    );
    assert_eq!(
        balances.get("USD"),
        Some(&Decimal::from_str("25.5").unwrap())
    );
    assert_eq!(
        balances.get("BTC"),
        Some(&Decimal::from_str("0.01").unwrap())
    );
    let positions = broker.positions().expect("positions");
    assert_eq!(positions.len(), 1);
    assert_eq!(positions[0].asset, "BTC");
    assert_eq!(positions[0].quantity, Decimal::from_str("0.01").unwrap());
}

#[test]
fn paper_state_and_wrong_venue_never_reach_live_kraken_routing() {
    let kill_switch = KillSwitch::engaged_by_default();
    let soak = Path::new("../config/soak-review.yaml");
    for live_requested in [false, true] {
        let outcome = engine_preflight(live_requested, LiveVenue::Kraken, soak, Some(&kill_switch));
        assert!(!outcome.is_live_ready());
        assert!(outcome.authorize().is_err());
    }
    assert_eq!(
        enforce_scaffold_mode(TradingMode::Live),
        Err(ConfigError::LiveModeDisabled)
    );
    assert!(live_routing_disabled_message().contains("live mode is disabled"));
    let scaffold = run_scaffold();
    assert_eq!(scaffold.mode, TradingMode::Paper);
    assert_eq!(scaffold.broker_name, "paper");

    let runtime = include_str!("../src/runtime.rs");
    assert!(!runtime.contains("KrakenExecutionBroker"));
    assert!(!runtime.contains("live::kraken"));

    let secret_b64 = placeholder_secret_b64();
    let wrong_auth = passing_auth(LiveVenue::CoinbaseAdvanced, KEY_PLACEHOLDER, &secret_b64);
    let server = MockKrakenHttpServer::start(|_| add_order_fixture("O-NEVER"));
    let transport = ReqwestKrakenTransport::new(server.base_url()).expect("transport");
    let err = KrakenExecutionBroker::new(wrong_auth, transport).unwrap_err();
    assert_eq!(
        err,
        KrakenError::WrongVenue {
            venue: LiveVenue::CoinbaseAdvanced
        }
    );
    assert!(server.requests().is_empty());

    let auth = passing_auth(LiveVenue::Kraken, KEY_PLACEHOLDER, &secret_b64);
    let transport = ReqwestKrakenTransport::new(server.base_url()).expect("transport");
    let broker = KrakenExecutionBroker::new(auth, transport).expect("broker");
    assert!(broker.kill_switch().is_engaged());
    let err = broker
        .submit(&limit_order("stra-ent-1", "0.01"))
        .unwrap_err();
    assert!(err.to_string().contains("kill switch"));
    assert!(server.requests().is_empty());

    // The token-provider trait is reachable from the broker's REST client only
    // after an authorization has been consumed.
    let provider: std::sync::Arc<dyn KrakenWebSocketTokenProvider> = broker.rest_client();
    let _ = provider;
}
