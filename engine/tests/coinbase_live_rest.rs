#![forbid(unsafe_code)]

use ballast_engine::broker::{
    Broker, BrokerError, OrderRequest, OrderStatus, OrderType, TimeInForce,
};
use ballast_engine::config::TradingMode;
use ballast_engine::ledger::PaperLedger;
use ballast_engine::live::coinbase::{
    ensure_jwt_usable_at, from_native_symbol, parse_private_ws_message, sign_coinbase_jwt,
    to_native_symbol, venue_client_order_id, CoinbaseClock, CoinbaseError, CoinbaseExecutionBroker,
    CoinbaseJwtProvider, CoinbaseJwtSigner, CoinbaseNonceSource, CoinbasePrivateEvent,
    CoinbasePrivateRestClient, ReqwestCoinbaseTransport,
};
use ballast_engine::live::{
    engine_preflight, live_routing_disabled_message, load_venue_credentials, run_live_preflight,
    CredentialLabels, KeyScope, LiveAuthorization, LiveVenue, PreflightInput, ScopeProbeError,
    SecretReadError, SecretRef, SecretSource, SecretString, TradeOnlyScopeProbe,
};
use ballast_engine::{
    enforce_scaffold_mode, run_scaffold, ConfigError, KillSwitch, MemoryAuditLog,
};
use chrono::Utc;
use rust_decimal::Decimal;
use serde_json::{json, Value};
use std::path::Path;
use std::str::FromStr;
use tempfile::tempdir;

#[path = "support/mock_coinbase.rs"]
mod mock_coinbase;
use mock_coinbase::{
    fixture_key_pem, fixture_key_pem_escaped, key_body_marker, verify_coinbase_jwt,
    verify_coinbase_rest_request, wrong_fixture_key_pem, MockCoinbaseHttpServer, KEY_NAME,
};

const FIXED_REST_HEADER_B64: &str = "eyJhbGciOiJFUzI1NiIsImtpZCI6Im9yZ2FuaXphdGlvbnMvcGxhY2Vob2xkZXItb3JnL2FwaUtleXMvcGxhY2Vob2xkZXIta2V5Iiwibm9uY2UiOiIwMTIzNDU2Nzg5YWJjZGVmMDEyMzQ1Njc4OWFiY2RlZiIsInR5cCI6IkpXVCJ9";
const FIXED_REST_CLAIMS_B64: &str = "eyJleHAiOjE3MDAwMDAxMjAsImlzcyI6ImNkcCIsIm5iZiI6MTcwMDAwMDAwMCwic3ViIjoib3JnYW5pemF0aW9ucy9wbGFjZWhvbGRlci1vcmcvYXBpS2V5cy9wbGFjZWhvbGRlci1rZXkiLCJ1cmkiOiJHRVQgYXBpLmNvaW5iYXNlLmNvbS9hcGkvdjMvYnJva2VyYWdlL2FjY291bnRzIn0";
const FIXED_REST_SIGNATURE_B64: &str =
    "qaDKegcJbuLTged1C2ItSihjg16-O9mMeeHUCc60tXDpgEd7nPYy8--lgBXDmJNcKUAsmsqlN73mOEpZo0wWow";
const FIXED_WS_CLAIMS_B64: &str = "eyJleHAiOjE3MDAwMDAxMjAsImlzcyI6ImNkcCIsIm5iZiI6MTcwMDAwMDAwMCwic3ViIjoib3JnYW5pemF0aW9ucy9wbGFjZWhvbGRlci1vcmcvYXBpS2V5cy9wbGFjZWhvbGRlci1rZXkifQ";
const FIXED_WS_SIGNATURE_B64: &str =
    "H65_3V7CIOFUcfveoyfdWhLfZDa4gdPfyS7DqeQ6iMMIIcPypv81F9qEeZh8_9xecs5BX0FxOYimoWCKpzllmg";

fn pinned_rest_jwt() -> String {
    format!("{FIXED_REST_HEADER_B64}.{FIXED_REST_CLAIMS_B64}.{FIXED_REST_SIGNATURE_B64}")
}

fn pinned_ws_jwt() -> String {
    format!("{FIXED_REST_HEADER_B64}.{FIXED_WS_CLAIMS_B64}.{FIXED_WS_SIGNATURE_B64}")
}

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

fn cleared_switch() -> KillSwitch {
    KillSwitch::clear("operator clear after preflight").expect("non-empty reason")
}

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

struct TradeOnlyProbe;

impl TradeOnlyScopeProbe for TradeOnlyProbe {
    fn query_key_scope(&self, _venue: LiveVenue) -> Result<KeyScope, ScopeProbeError> {
        Ok(KeyScope::trade_only())
    }
}

fn passing_auth(venue: LiveVenue, key: &str, secret: &str) -> LiveAuthorization {
    let dir = tempdir().expect("tempdir");
    let soak = dir.path().join("soak.yaml");
    std::fs::write(&soak, PASSING_SOAK_YAML).expect("write soak");
    let labels = CredentialLabels::default();
    let source = StubSecretSource {
        key: key.to_owned(),
        secret: secret.to_owned(),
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
    server: &MockCoinbaseHttpServer,
    key: &str,
    secret: &str,
) -> CoinbaseExecutionBroker<ReqwestCoinbaseTransport> {
    let transport = ReqwestCoinbaseTransport::new(server.base_url()).expect("transport");
    let auth = passing_auth(LiveVenue::CoinbaseAdvanced, key, secret);
    CoinbaseExecutionBroker::with_clock_and_nonce(
        auth,
        transport,
        CoinbaseClock::system(),
        CoinbaseNonceSource::starting_at(1),
    )
    .expect("broker")
}

fn ok_json(value: Value) -> (u16, String) {
    (200, value.to_string())
}

fn create_order_fixture(order_id: &str, client_order_id: &str) -> (u16, String) {
    ok_json(json!({
        "success": true,
        "failure_reason": "",
        "order_id": order_id,
        "success_response": {
            "order_id": order_id,
            "product_id": "BTC-USD",
            "side": "BUY",
            "client_order_id": client_order_id
        },
        "error_response": {}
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

fn open_order_value(
    order_id: &str,
    client_order_id: &str,
    product_id: &str,
    side: &str,
    base_size: &str,
    limit_price: &str,
    filled_size: &str,
) -> Value {
    json!({
        "order_id": order_id,
        "product_id": product_id,
        "side": side,
        "order_configuration": {
            "limit_limit_gtc": {
                "base_size": base_size,
                "limit_price": limit_price,
                "post_only": false
            }
        },
        "client_order_id": client_order_id,
        "status": "OPEN",
        "order_type": "LIMIT",
        "filled_size": filled_size,
        "average_filled_price": "0.0",
        "total_fees": "0.0",
        "created_time": "2026-12-12T18:00:00Z"
    })
}

fn open_orders_fixture(orders: Vec<Value>) -> (u16, String) {
    ok_json(json!({
        "orders": orders,
        "sequence": 1,
        "has_next": false,
        "cursor": ""
    }))
}

fn accounts_fixture(accounts: Vec<Value>) -> (u16, String) {
    ok_json(json!({
        "accounts": accounts,
        "has_next": false,
        "cursor": "",
        "size": accounts.len()
    }))
}

fn account_value(currency: &str, available: &str, hold: &str) -> Value {
    json!({
        "uuid": format!("uuid-{currency}"),
        "name": format!("{currency} Wallet"),
        "currency": currency,
        "available_balance": {"value": available, "currency": currency},
        "hold": {"value": hold, "currency": currency},
        "default": false,
        "active": true,
        "type": "ACCOUNT_TYPE_CRYPTO"
    })
}

#[test]
fn coinbase_jwt_signing_matches_fixed_vector_and_exp_window() {
    let key_pem = fixture_key_pem();
    let body_marker = key_body_marker(&key_pem);
    let rest = sign_coinbase_jwt(
        KEY_NAME,
        &key_pem,
        Some("GET api.coinbase.com/api/v3/brokerage/accounts"),
        1_700_000_000,
        "0123456789abcdef0123456789abcdef",
    )
    .expect("sign rest jwt");
    let pinned_rest = pinned_rest_jwt();
    assert_eq!(rest.expose(), pinned_rest);
    assert_eq!(rest.nbf(), 1_700_000_000);
    assert_eq!(rest.exp(), 1_700_000_120);

    let decoded = verify_coinbase_jwt(
        KEY_NAME,
        &key_pem,
        rest.expose(),
        Some("GET api.coinbase.com/api/v3/brokerage/accounts"),
        Some(1_700_000_000),
    )
    .expect("independent verify");
    assert_eq!(decoded.header["alg"], "ES256");
    assert_eq!(decoded.header["kid"], KEY_NAME);
    assert_eq!(decoded.header["typ"], "JWT");
    assert_eq!(decoded.header["nonce"], "0123456789abcdef0123456789abcdef");
    assert_eq!(decoded.claims["sub"], KEY_NAME);
    assert_eq!(decoded.claims["iss"], "cdp");
    assert_eq!(decoded.claims["nbf"], 1_700_000_000);
    assert_eq!(decoded.claims["exp"], 1_700_000_120);
    assert_eq!(
        decoded.claims["uri"],
        "GET api.coinbase.com/api/v3/brokerage/accounts"
    );

    let ws = sign_coinbase_jwt(
        KEY_NAME,
        &key_pem,
        None,
        1_700_000_000,
        "0123456789abcdef0123456789abcdef",
    )
    .expect("sign ws jwt");
    let pinned_ws = pinned_ws_jwt();
    assert_eq!(ws.expose(), pinned_ws);
    verify_coinbase_jwt(KEY_NAME, &key_pem, ws.expose(), None, Some(1_700_000_000))
        .expect("verify ws jwt");

    let other_uri = sign_coinbase_jwt(
        KEY_NAME,
        &key_pem,
        Some("POST api.coinbase.com/api/v3/brokerage/orders"),
        1_700_000_000,
        "0123456789abcdef0123456789abcdef",
    )
    .expect("sign other uri");
    assert_ne!(other_uri.expose(), rest.expose());
    let other_nonce = sign_coinbase_jwt(
        KEY_NAME,
        &key_pem,
        Some("GET api.coinbase.com/api/v3/brokerage/accounts"),
        1_700_000_000,
        "ffffffffffffffffffffffffffffffff",
    )
    .expect("sign other nonce");
    assert_ne!(other_nonce.expose(), rest.expose());

    let escaped = fixture_key_pem_escaped();
    let escaped_jwt = sign_coinbase_jwt(
        KEY_NAME,
        &escaped,
        None,
        1_700_000_000,
        "0123456789abcdef0123456789abcdef",
    )
    .expect("escaped newline pem");
    assert_eq!(escaped_jwt.expose(), pinned_ws);

    for debug in [
        format!("{rest:?}"),
        format!("{ws:?}"),
        format!("{escaped_jwt:?}"),
    ] {
        assert!(!debug.contains(&pinned_rest));
        assert!(!debug.contains(&pinned_ws));
        assert!(!debug.contains(&body_marker));
        assert!(!debug.contains(KEY_NAME));
    }

    let err =
        sign_coinbase_jwt(KEY_NAME, "not-a-private-key", None, 1_700_000_000, "nonce").unwrap_err();
    assert_eq!(err, CoinbaseError::InvalidSecretKey);
    assert!(!err.to_string().contains("not-a-private-key"));

    // Expiry window: valid now, rejected at expiry, about-to-expire with margin,
    // and before nbf, all fail closed without echoing the token.
    assert!(ensure_jwt_usable_at(&rest, 1_700_000_000, 30).is_ok());
    assert!(ensure_jwt_usable_at(&rest, 1_700_000_089, 30).is_ok());
    for (now, margin) in [
        (1_700_000_120 + 1, 0),
        (1_700_000_120, 0),
        (1_700_000_100, 30),
        (1_699_999_999, 0),
    ] {
        let err = ensure_jwt_usable_at(&rest, now, margin).unwrap_err();
        assert_eq!(err, CoinbaseError::JwtExpired);
        assert!(!err.to_string().contains(&pinned_rest));
    }

    // The signer mints a fresh nonce per request and redacts all secrets.
    let labels = CredentialLabels::default();
    let credentials = load_venue_credentials(
        LiveVenue::CoinbaseAdvanced,
        &labels,
        &StubSecretSource {
            key: KEY_NAME.to_owned(),
            secret: key_pem.clone(),
        },
    )
    .expect("credentials");
    let signer = CoinbaseJwtSigner::with_clock_and_nonce(
        &credentials,
        CoinbaseClock::fixed(1_700_000_000),
        CoinbaseNonceSource::starting_at(1),
    )
    .expect("signer");
    let signed = signer
        .sign_request("GET", "/api/v3/brokerage/accounts?limit=250")
        .expect("sign request");
    verify_coinbase_jwt(
        KEY_NAME,
        &key_pem,
        signed.headers().token(),
        Some("GET api.coinbase.com/api/v3/brokerage/accounts?limit=250"),
        Some(1_700_000_000),
    )
    .expect("signed request jwt verifies");
    assert!(signed.headers().authorization().starts_with("Bearer "));
    let debug = format!(
        "{signer:?} {signed:?} {:?} {:?}",
        signed.headers(),
        credentials
    );
    assert!(!debug.contains(&body_marker));
    assert!(!debug.contains(KEY_NAME));
    assert!(!debug.contains(signed.headers().token()));

    let nonces_a = CoinbaseNonceSource::starting_at(5);
    let nonces_b = nonces_a.clone();
    assert_eq!(nonces_a.next(), "00000000000000000000000000000005");
    assert_eq!(nonces_b.next(), "00000000000000000000000000000006");
    assert_eq!(nonces_a.next().len(), 32);
    let process_a = CoinbaseNonceSource::process_default();
    let process_b = CoinbaseNonceSource::process_default();
    assert_ne!(process_a.next(), process_b.next());
}

#[test]
fn mock_rest_signs_each_request_with_fresh_es256_jwt_and_retries_idempotently() {
    let key_pem = fixture_key_pem();
    let server_key = key_pem.clone();
    let server = MockCoinbaseHttpServer::start(move |request| {
        if !verify_coinbase_rest_request(
            KEY_NAME,
            &server_key,
            request,
            Some(Utc::now().timestamp()),
        ) {
            return (401, r#"{"error":"unauthorized"}"#.to_owned());
        }
        match (request.method.as_str(), request.path.as_str()) {
            ("POST", "/api/v3/brokerage/orders") => create_order_fixture("O-CB-1", "stra-ent-1"),
            ("GET", path) if path.starts_with("/api/v3/brokerage/orders/historical/batch") => {
                open_orders_fixture(vec![open_order_value(
                    "O-CB-1",
                    "stra-ent-1",
                    "BTC-USD",
                    "BUY",
                    "0.01",
                    "50000.0",
                    "0.0",
                )])
            }
            ("GET", path) if path.starts_with("/api/v3/brokerage/accounts") => {
                accounts_fixture(vec![account_value("GBP", "1000.0", "0.0")])
            }
            _ => ok_json(json!({"error": "unexpected endpoint"})),
        }
    });
    let broker = broker_for(&server, KEY_NAME, &key_pem);
    broker.apply_kill_switch(&cleared_switch());
    assert_eq!(broker.name(), "coinbase_advanced");

    let order = limit_order("stra-ent-1", "0.01");
    let ack = broker.submit(&order).expect("submit");
    assert_eq!(ack.broker_order_id, "O-CB-1");
    assert_eq!(ack.client_order_id, "stra-ent-1");
    assert_eq!(ack.status, OrderStatus::Open);

    let requests = server.requests_with_prefix("/api/v3/brokerage/orders");
    assert_eq!(requests.len(), 1);
    let request = &requests[0];
    assert_eq!(request.method, "POST");
    assert_eq!(request.path, "/api/v3/brokerage/orders");
    let token = request.bearer_token().expect("bearer token");
    verify_coinbase_jwt(
        KEY_NAME,
        &key_pem,
        token,
        Some("POST api.coinbase.com/api/v3/brokerage/orders"),
        Some(Utc::now().timestamp()),
    )
    .expect("request jwt verifies");
    let body: Value = serde_json::from_str(&request.body).expect("body json");
    assert_eq!(body["client_order_id"], "stra-ent-1");
    assert_eq!(body["product_id"], "BTC-USD");
    assert_eq!(body["side"], "BUY");
    assert_eq!(
        body["order_configuration"]["limit_limit_gtc"]["base_size"],
        "0.01"
    );
    assert_eq!(
        body["order_configuration"]["limit_limit_gtc"]["limit_price"],
        "50000.0"
    );
    assert_eq!(
        body["order_configuration"]["limit_limit_gtc"]["post_only"],
        false
    );
    for forbidden in ["leverage", "margin_type", "withdraw", "transfer"] {
        assert!(
            !request.body.contains(forbidden),
            "body contained {forbidden}"
        );
    }

    let retry = broker.submit(&order).expect("idempotent retry");
    assert_eq!(retry, ack);
    assert_eq!(
        server
            .requests_with_prefix("/api/v3/brokerage/orders")
            .len(),
        1
    );

    let mut conflicting = order.clone();
    conflicting.quantity = "0.02".to_owned();
    let err = broker.submit(&conflicting).unwrap_err();
    assert!(matches!(err, BrokerError::Rejected(_)));
    assert!(err.to_string().contains("conflict"));
    assert_eq!(
        server
            .requests_with_prefix("/api/v3/brokerage/orders")
            .len(),
        1
    );

    // Additional private reads mint a distinct per-request JWT each time.
    let open = broker.open_orders().expect("open orders");
    assert_eq!(open.len(), 1);
    let balances = broker.balances().expect("balances");
    assert_eq!(
        balances.get("GBP"),
        Some(&Decimal::from_str("1000.0").unwrap())
    );

    let all_requests = server.requests();
    assert_eq!(all_requests.len(), 3);
    let mut nonces = std::collections::BTreeSet::new();
    let mut tokens = std::collections::BTreeSet::new();
    for request in &all_requests {
        assert!(
            verify_coinbase_rest_request(KEY_NAME, &key_pem, request, Some(Utc::now().timestamp())),
            "request jwt must bind method, path, and query"
        );
        let token = request.bearer_token().expect("bearer token");
        let decoded = mock_coinbase::decode_coinbase_jwt(token).expect("decode");
        let nonce = decoded.header["nonce"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        assert!(!nonce.is_empty());
        assert!(nonces.insert(nonce), "nonce must be unique per request");
        assert!(
            tokens.insert(token.to_owned()),
            "jwt must be new per request"
        );
    }
    assert_eq!(nonces.len(), 3);
    let open_request = server
        .requests_with_prefix("/api/v3/brokerage/orders/historical/batch")
        .pop()
        .expect("open orders request");
    assert!(open_request.path.contains("order_status=OPEN"));
    let open_claims =
        mock_coinbase::decode_coinbase_jwt(open_request.bearer_token().expect("open token"))
            .expect("decode")
            .claims;
    assert_eq!(
        open_claims["uri"],
        format!("GET api.coinbase.com{}", open_request.path)
    );
}

#[test]
fn mock_rest_rejects_expired_jwt_and_never_leaks_secret_material() {
    let key_pem = fixture_key_pem();
    let body_marker = key_body_marker(&key_pem);
    let server_key = key_pem.clone();
    let server = MockCoinbaseHttpServer::start(move |request| {
        if !verify_coinbase_rest_request(
            KEY_NAME,
            &server_key,
            request,
            Some(Utc::now().timestamp()),
        ) {
            return (401, r#"{"error":"unauthorized"}"#.to_owned());
        }
        create_order_fixture("O-CB-1", "stra-ent-1")
    });

    // A signer whose clock is stale mints an already-expired token; the venue
    // rejects it and the adapter fails closed without echoing the token.
    let expired_transport = ReqwestCoinbaseTransport::new(server.base_url()).expect("transport");
    let expired_auth = passing_auth(LiveVenue::CoinbaseAdvanced, KEY_NAME, &key_pem);
    let expired_broker = CoinbaseExecutionBroker::with_clock_and_nonce(
        expired_auth,
        expired_transport,
        CoinbaseClock::fixed(Utc::now().timestamp() - 600),
        CoinbaseNonceSource::starting_at(1),
    )
    .expect("expired broker");
    expired_broker.apply_kill_switch(&cleared_switch());
    let err = expired_broker
        .submit(&limit_order("stra-ent-expired", "0.01"))
        .unwrap_err();
    assert!(matches!(err, BrokerError::Rejected(_)));
    let message = err.to_string();
    assert!(message.contains("authentication rejected"), "{message}");
    assert!(!message.contains(KEY_NAME));
    assert!(!message.contains(&body_marker));
    assert!(!message.contains("eyJ"));
    let expired_requests = server.requests();
    assert_eq!(expired_requests.len(), 1);
    let expired_token = expired_requests[0]
        .bearer_token()
        .expect("expired token")
        .to_owned();
    assert!(!message.contains(&expired_token));
    let debug = format!("{expired_broker:?}");
    assert!(!debug.contains(KEY_NAME));
    assert!(!debug.contains(&body_marker));
    assert!(!debug.contains(&expired_token));

    // A signature from a different key is also rejected as authentication.
    let wrong_key = wrong_fixture_key_pem();
    let wrong_marker = key_body_marker(&wrong_key);
    let wrong_broker = broker_for(&server, KEY_NAME, &wrong_key);
    wrong_broker.apply_kill_switch(&cleared_switch());
    let err = wrong_broker
        .submit(&limit_order("stra-ent-wrong", "0.01"))
        .unwrap_err();
    assert!(matches!(err, BrokerError::Rejected(_)));
    let message = err.to_string();
    assert!(message.contains("authentication rejected"), "{message}");
    assert!(!message.contains(KEY_NAME));
    assert!(!message.contains(&body_marker));
    assert!(!message.contains(&wrong_marker));
    assert!(!message.contains("eyJ"));

    // The private key and JWTs stay out of audit events, SQLite, and files.
    let dir = tempdir().expect("tempdir");
    let db_path = dir.path().join("coinbase-ledger.sqlite");
    let signer = CoinbaseJwtSigner::with_clock_and_nonce(
        &load_venue_credentials(
            LiveVenue::CoinbaseAdvanced,
            &CredentialLabels::default(),
            &StubSecretSource {
                key: KEY_NAME.to_owned(),
                secret: key_pem.clone(),
            },
        )
        .expect("credentials"),
        CoinbaseClock::fixed(1_700_000_000),
        CoinbaseNonceSource::starting_at(1),
    )
    .expect("signer");
    let fresh_jwt = signer.sign_websocket().expect("jwt");
    {
        let ledger = PaperLedger::open(&db_path).expect("ledger");
        let mut audit = MemoryAuditLog::new();
        ledger
            .record_kill_switch(
                &KillSwitch::engaged_by_default(),
                "coinbase-test",
                &mut audit,
            )
            .expect("record kill switch");
        let audit_json = serde_json::to_string(audit.events()).expect("audit json");
        for secret in [KEY_NAME, body_marker.as_str(), fresh_jwt.expose()] {
            assert!(!audit_json.contains(secret));
        }
    }
    for entry in std::fs::read_dir(dir.path()).expect("read tempdir") {
        let path = entry.expect("dir entry").path();
        if path.is_file() {
            let bytes = std::fs::read(&path).expect("read file");
            let text = String::from_utf8_lossy(&bytes);
            for secret in [KEY_NAME, body_marker.as_str(), fresh_jwt.expose()] {
                assert!(
                    !text.contains(secret),
                    "secret leaked into {}",
                    path.display()
                );
            }
        }
    }
}

#[test]
fn symbol_mapping_and_allowlist_blocks_before_rest() {
    assert_eq!(to_native_symbol("BTC/USD").unwrap(), "BTC-USD");
    assert_eq!(to_native_symbol("BTC/GBP").unwrap(), "BTC-GBP");
    assert_eq!(to_native_symbol("ETH/USD").unwrap(), "ETH-USD");
    assert_eq!(to_native_symbol("ETH/GBP").unwrap(), "ETH-GBP");
    assert_eq!(to_native_symbol("SOL/USD").unwrap(), "SOL-USD");
    assert_eq!(from_native_symbol("BTC-USD").unwrap(), "BTC/USD");
    assert_eq!(from_native_symbol("ETH-GBP").unwrap(), "ETH/GBP");
    assert_eq!(
        to_native_symbol("DOGE/USD").unwrap_err(),
        CoinbaseError::SymbolNotAllowed("DOGE/USD".to_owned())
    );

    assert_eq!(venue_client_order_id("stra-ent-1").unwrap(), "stra-ent-1");
    let long_a = venue_client_order_id("very-long-engine-client-order-id-0001").unwrap();
    let long_b = venue_client_order_id("very-long-engine-client-order-id-0001").unwrap();
    assert!(long_a.len() <= 32);
    assert_eq!(long_a, long_b);
    assert_ne!(
        long_a,
        venue_client_order_id("very-long-engine-client-order-id-0002").unwrap()
    );

    let key_pem = fixture_key_pem();
    let server = MockCoinbaseHttpServer::start(|_| create_order_fixture("O-NEVER", "never"));
    let broker = broker_for(&server, KEY_NAME, &key_pem);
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
fn order_mapping_long_only_cancel_open_orders_and_decimal_text() {
    let source = include_str!("../src/live/coinbase.rs");
    for forbidden in ["f32", "f64", "as_f64", "as_f32", "to_f64", "to_f32"] {
        assert!(
            !source.contains(forbidden),
            "coinbase live adapter must not use {forbidden}"
        );
    }

    let key_pem = fixture_key_pem();
    let server_key = key_pem.clone();
    let server = MockCoinbaseHttpServer::start(move |request| {
        if !verify_coinbase_rest_request(
            KEY_NAME,
            &server_key,
            request,
            Some(Utc::now().timestamp()),
        ) {
            return (401, r#"{"error":"unauthorized"}"#.to_owned());
        }
        match (request.method.as_str(), request.path.as_str()) {
            ("GET", "/api/v3/brokerage/transaction_summary") => ok_json(json!({
                "total_volume": "0.0",
                "total_fees": "0.0",
                "fee_tier": {
                    "pricing_tier": "0",
                    "usd_from": "0",
                    "usd_to": "1000",
                    "maker_fee_rate": "0.0025",
                    "taker_fee_rate": "0.0050"
                }
            })),
            ("GET", path) if path.starts_with("/api/v3/brokerage/orders/historical/batch") => {
                open_orders_fixture(vec![open_order_value(
                    "O-SELL-1",
                    "stra-ex-1",
                    "BTC-USD",
                    "SELL",
                    "0.004",
                    "50000.0",
                    "0.0",
                )])
            }
            ("POST", "/api/v3/brokerage/orders") => {
                let body: Value = serde_json::from_str(&request.body).unwrap_or_default();
                let client_id = body
                    .get("client_order_id")
                    .and_then(Value::as_str)
                    .unwrap_or("stra-ex-1");
                create_order_fixture(
                    if body["side"] == "SELL" {
                        "O-SELL-1"
                    } else {
                        "O-MKT-1"
                    },
                    client_id,
                )
            }
            ("POST", "/api/v3/brokerage/orders/batch_cancel") => ok_json(json!({
                "results": [{
                    "success": true,
                    "failure_reason": "",
                    "order_id": "O-SELL-1"
                }]
            })),
            _ => ok_json(json!({"error": "unexpected endpoint"})),
        }
    });
    let broker = broker_for(&server, KEY_NAME, &key_pem);
    broker.apply_kill_switch(&cleared_switch());

    let tier = broker.sync_fee_tier().expect("fee sync");
    assert_eq!(tier.maker_bps, Decimal::from_str("25").unwrap());
    assert_eq!(tier.taker_bps, Decimal::from_str("50").unwrap());
    assert_eq!(
        tier.fee_tier_text,
        "maker_bps=25;taker_bps=50;slippage_bps=5"
    );
    assert_eq!(broker.fee_tier_text(), tier.fee_tier_text);
    let fee_requests = server.requests_with_prefix("/api/v3/brokerage/transaction_summary");
    assert_eq!(fee_requests.len(), 1);
    assert!(verify_coinbase_rest_request(
        KEY_NAME,
        &key_pem,
        &fee_requests[0],
        Some(Utc::now().timestamp())
    ));

    // One fill on the private user stream, replayed twice, records once.
    let fill_frame = json!({
        "channel": "user",
        "timestamp": "2026-12-12T18:00:01Z",
        "sequence_num": 1,
        "events": [{
            "type": "update",
            "orders": [{
                "order_id": "O-BUY-1",
                "product_id": "BTC-USD",
                "side": "BUY",
                "order_configuration": {
                    "limit_limit_gtc": {
                        "base_size": "0.0100",
                        "limit_price": "50000.0",
                        "post_only": false
                    }
                },
                "client_order_id": "stra-ent-0",
                "status": "FILLED",
                "order_type": "LIMIT",
                "filled_size": "0.0100",
                "average_filled_price": "50000.0",
                "total_fees": "1.25"
            }]
        }]
    })
    .to_string();
    let events = parse_private_ws_message(&fill_frame).expect("parse fill frame");
    assert_eq!(events.len(), 1);
    let CoinbasePrivateEvent::OrderUpdate(update) = &events[0] else {
        panic!("expected order update");
    };
    assert_eq!(update.filled_quantity, "0.0100");
    assert_eq!(update.status, OrderStatus::Filled);
    broker.apply_private_event(&events[0]).expect("apply fill");
    broker.apply_private_event(&events[0]).expect("replay fill");
    let fills = broker.fills();
    assert_eq!(
        fills.len(),
        1,
        "a duplicate user stream update records once"
    );
    assert_eq!(fills[0].broker_order_id, "O-BUY-1");
    assert_eq!(fills[0].client_order_id, "stra-ent-0");
    assert_eq!(fills[0].symbol, "BTC/USD");
    assert_eq!(fills[0].side, ballast_engine::Side::Buy);
    assert_eq!(fills[0].quantity, "0.0100");
    assert_eq!(fills[0].price, "50000.0");
    assert_eq!(fills[0].fee_amount, "1.25");
    assert_eq!(fills[0].fee_asset, "USD");
    assert_eq!(fills[0].filled_at_utc, "2026-12-12T18:00:01+00:00");
    assert_eq!(
        fills[0].fee_tier_text,
        "maker_bps=25;taker_bps=50;slippage_bps=5"
    );
    assert_eq!(
        broker.position("BTC/USD"),
        Decimal::from_str("0.01").unwrap()
    );

    // Long-only: sells beyond the open long never reach REST.
    let mut oversized = limit_order("stra-ex-oversize", "0.02");
    oversized.side = ballast_engine::Side::Sell;
    let err = broker.submit(&oversized).unwrap_err();
    assert!(err.to_string().contains("exceeds open long position"));
    assert!(server
        .requests_with_prefix("/api/v3/brokerage/orders")
        .is_empty());

    let mut reduce = limit_order("stra-ex-1", "0.004");
    reduce.side = ballast_engine::Side::Sell;
    let ack = broker.submit(&reduce).expect("reducing sell");
    assert_eq!(ack.broker_order_id, "O-SELL-1");
    let order_requests: Vec<_> = server
        .requests()
        .into_iter()
        .filter(|request| request.path == "/api/v3/brokerage/orders" && request.method == "POST")
        .collect();
    assert_eq!(order_requests.len(), 1);
    let body: Value = serde_json::from_str(&order_requests[0].body).expect("body json");
    assert_eq!(body["product_id"], "BTC-USD");
    assert_eq!(body["side"], "SELL");
    assert_eq!(
        body["order_configuration"]["limit_limit_gtc"]["base_size"],
        "0.004"
    );
    assert!(!order_requests[0].body.contains("leverage"));

    // Market orders map to market_market_ioc with base_size decimal text.
    let market = OrderRequest::market("stra-mkt-1", "BTC/USD", ballast_engine::Side::Buy, "0.0100");
    let ack = broker.submit(&market).expect("market buy");
    assert_eq!(ack.broker_order_id, "O-MKT-1");
    let market_request = server
        .requests()
        .into_iter()
        .find(|request| {
            request.path == "/api/v3/brokerage/orders"
                && request.method == "POST"
                && request.body.contains("stra-mkt-1")
        })
        .expect("market request");
    let body: Value = serde_json::from_str(&market_request.body).expect("body json");
    assert_eq!(
        body["order_configuration"]["market_market_ioc"]["base_size"],
        "0.0100"
    );
    assert!(body["order_configuration"].get("limit_limit_gtc").is_none());

    // Unsupported combinations fail before REST.
    let before = server.requests().len();
    let mut market_gtc =
        OrderRequest::market("stra-bad-gtc", "BTC/USD", ballast_engine::Side::Buy, "0.01");
    market_gtc.time_in_force = TimeInForce::Gtc;
    assert!(broker.submit(&market_gtc).is_err());
    let mut bad_limit = limit_order("stra-bad-limit", "0.01");
    bad_limit.order_type = OrderType::Market;
    assert!(broker.submit(&bad_limit).is_err());
    let mut post_only_ioc = limit_order("stra-bad-ioc", "0.01");
    post_only_ioc.time_in_force = TimeInForce::Ioc;
    post_only_ioc.post_only = true;
    assert!(broker.submit(&post_only_ioc).is_err());
    let bad_qty = limit_order("stra-bad-qty", "NaN");
    assert!(broker.submit(&bad_qty).is_err());
    assert_eq!(
        server.requests().len(),
        before,
        "invalid orders must not reach REST"
    );

    let open = broker.open_orders().expect("open orders");
    assert_eq!(open.len(), 1);
    assert_eq!(open[0].symbol, "BTC/USD");
    assert_eq!(open[0].client_order_id, "stra-ex-1");
    assert_eq!(open[0].quantity, Decimal::from_str("0.004").unwrap());
    assert_eq!(
        open[0].limit_price,
        Some(Decimal::from_str("50000.0").unwrap())
    );
    let open_request = server
        .requests_with_prefix("/api/v3/brokerage/orders/historical/batch")
        .pop()
        .expect("open orders request");
    assert!(open_request.path.contains("order_status=OPEN"));
    assert!(verify_coinbase_rest_request(
        KEY_NAME,
        &key_pem,
        &open_request,
        Some(Utc::now().timestamp())
    ));

    let cancelled = broker.cancel("O-SELL-1").expect("cancel");
    assert_eq!(cancelled.status, OrderStatus::Cancelled);
    let cancel_requests = server.requests_with_prefix("/api/v3/brokerage/orders/batch_cancel");
    assert_eq!(cancel_requests.len(), 1);
    let cancel_body: Value = serde_json::from_str(&cancel_requests[0].body).expect("cancel body");
    assert_eq!(cancel_body["order_ids"], json!(["O-SELL-1"]));

    // Malformed frames with numeric fields fail closed without echoing values.
    let numeric_frame = json!({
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
                        "base_size": "0.01",
                        "limit_price": "50000.0",
                        "post_only": false
                    }
                },
                "status": "OPEN",
                "filled_size": 0.01
            }]
        }]
    })
    .to_string();
    assert!(matches!(
        parse_private_ws_message(&numeric_frame),
        Err(CoinbaseError::InvalidResponse(_))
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
        .ensure_account("coinbase-live", Decimal::new(1000, 0))
        .expect("account");
    let mut audit = MemoryAuditLog::new();
    ledger
        .record_order_accepted_full(
            "sig-1",
            "O-CB-1",
            "stra-ent-1",
            "coinbase-live",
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

fn known_open_order_fixture() -> (u16, String) {
    open_orders_fixture(vec![open_order_value(
        "O-CB-1",
        "stra-ent-1",
        "BTC-USD",
        "BUY",
        "0.001",
        "50000.0",
        "0.0",
    )])
}

#[test]
fn reconciliation_adopts_known_open_order_once_and_matches_balances() {
    let fixture = seeded_ledger();
    let key_pem = fixture_key_pem();
    let server_key = key_pem.clone();
    let server = MockCoinbaseHttpServer::start(move |request| {
        if !verify_coinbase_rest_request(
            KEY_NAME,
            &server_key,
            request,
            Some(Utc::now().timestamp()),
        ) {
            return (401, r#"{"error":"unauthorized"}"#.to_owned());
        }
        match (request.method.as_str(), request.path.as_str()) {
            ("GET", path) if path.starts_with("/api/v3/brokerage/orders/historical/batch") => {
                known_open_order_fixture()
            }
            ("GET", path) if path.starts_with("/api/v3/brokerage/accounts") => {
                accounts_fixture(vec![
                    account_value("GBP", "1000.0", "0.0"),
                    account_value("BTC", "0.0", "0.0"),
                ])
            }
            ("POST", "/api/v3/brokerage/orders") => create_order_fixture("O-DOUBLE", "stra-ent-1"),
            ("POST", "/api/v3/brokerage/orders/batch_cancel") => ok_json(json!({
                "results": [{"success": true, "failure_reason": "", "order_id": "O-CB-1"}]
            })),
            _ => ok_json(json!({"error": "unexpected endpoint"})),
        }
    });
    let broker = broker_for(&server, KEY_NAME, &key_pem);
    assert!(broker.kill_switch().is_engaged());

    let report = broker
        .reconcile_against_ledger(&fixture.ledger, "coinbase-live")
        .expect("reconcile");
    assert_eq!(report.adopted_orders.len(), 1);
    assert_eq!(report.adopted_orders[0].broker_order_id, "O-CB-1");
    assert_eq!(report.adopted_orders[0].client_order_id, "stra-ent-1");
    assert_eq!(report.adopted_orders[0].symbol, "BTC/USD");
    assert_eq!(
        report.matched_balances.get("GBP"),
        Some(&Decimal::from_str("1000.0").unwrap())
    );
    assert!(server
        .requests_with_prefix("/api/v3/brokerage/orders/batch_cancel")
        .is_empty());
    assert!(server
        .requests()
        .iter()
        .all(|request| request.path != "/api/v3/brokerage/orders"));

    let second = broker
        .reconcile_against_ledger(&fixture.ledger, "coinbase-live")
        .expect("reconcile again");
    assert!(
        second.adopted_orders.is_empty(),
        "a known open order is adopted only once"
    );
    assert!(server
        .requests()
        .iter()
        .all(|request| request.path != "/api/v3/brokerage/orders"));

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
    assert_eq!(ack.broker_order_id, "O-CB-1");
    assert_eq!(ack.client_order_id, "stra-ent-1");
    assert!(server
        .requests()
        .iter()
        .all(|request| request.path != "/api/v3/brokerage/orders"));
}

#[test]
fn reconciliation_engages_kill_switch_on_balance_or_order_mismatch() {
    let key_pem = fixture_key_pem();

    // Balance mismatch: venue holds base asset not explained by the ledger.
    let fixture = seeded_ledger();
    let server_key = key_pem.clone();
    let server = MockCoinbaseHttpServer::start(move |request| {
        if !verify_coinbase_rest_request(
            KEY_NAME,
            &server_key,
            request,
            Some(Utc::now().timestamp()),
        ) {
            return (401, r#"{"error":"unauthorized"}"#.to_owned());
        }
        match (request.method.as_str(), request.path.as_str()) {
            ("GET", path) if path.starts_with("/api/v3/brokerage/orders/historical/batch") => {
                known_open_order_fixture()
            }
            ("GET", path) if path.starts_with("/api/v3/brokerage/accounts") => {
                accounts_fixture(vec![
                    account_value("GBP", "1000.0", "0.0"),
                    account_value("BTC", "0.002", "0.0"),
                ])
            }
            ("POST", "/api/v3/brokerage/orders/batch_cancel") => ok_json(json!({
                "results": [{"success": true, "failure_reason": "", "order_id": "O-CB-1"}]
            })),
            ("POST", "/api/v3/brokerage/orders") => {
                create_order_fixture("O-NEVER", "stra-ent-never")
            }
            _ => ok_json(json!({"error": "unexpected endpoint"})),
        }
    });
    let broker = broker_for(&server, KEY_NAME, &key_pem);
    let err = broker
        .reconcile_against_ledger(&fixture.ledger, "coinbase-live")
        .unwrap_err();
    assert!(matches!(err, CoinbaseError::ReconciliationMismatch(_)));
    assert!(broker.kill_switch().is_engaged());
    let cancel_requests = server.requests_with_prefix("/api/v3/brokerage/orders/batch_cancel");
    assert_eq!(cancel_requests.len(), 1);
    let cancel_body: Value = serde_json::from_str(&cancel_requests[0].body).expect("cancel body");
    assert_eq!(cancel_body["order_ids"], json!(["O-CB-1"]));
    assert!(server.requests().iter().all(|request| {
        !(request.method == "POST" && request.path == "/api/v3/brokerage/orders")
    }));
    let err = broker
        .submit(&limit_order("stra-ent-new", "0.001"))
        .unwrap_err();
    assert!(err.to_string().contains("kill switch"));
    assert!(server.requests().iter().all(|request| {
        !(request.method == "POST" && request.path == "/api/v3/brokerage/orders")
    }));

    // Order mismatch: venue reports an open order with no ledger match.
    let fixture = seeded_ledger();
    let server_key = key_pem.clone();
    let server = MockCoinbaseHttpServer::start(move |request| {
        if !verify_coinbase_rest_request(
            KEY_NAME,
            &server_key,
            request,
            Some(Utc::now().timestamp()),
        ) {
            return (401, r#"{"error":"unauthorized"}"#.to_owned());
        }
        match (request.method.as_str(), request.path.as_str()) {
            ("GET", path) if path.starts_with("/api/v3/brokerage/orders/historical/batch") => {
                open_orders_fixture(vec![open_order_value(
                    "O-UNKNOWN",
                    "unknown-1",
                    "SOL-USD",
                    "BUY",
                    "0.5",
                    "100.0",
                    "0.0",
                )])
            }
            ("GET", path) if path.starts_with("/api/v3/brokerage/accounts") => {
                accounts_fixture(vec![
                    account_value("GBP", "1000.0", "0.0"),
                    account_value("BTC", "0.0", "0.0"),
                    account_value("SOL", "0.0", "0.0"),
                ])
            }
            ("POST", "/api/v3/brokerage/orders/batch_cancel") => ok_json(json!({
                "results": [{"success": true, "failure_reason": "", "order_id": "O-UNKNOWN"}]
            })),
            ("POST", "/api/v3/brokerage/orders") => {
                create_order_fixture("O-NEVER", "stra-ent-never")
            }
            _ => ok_json(json!({"error": "unexpected endpoint"})),
        }
    });
    let broker = broker_for(&server, KEY_NAME, &key_pem);
    let err = broker
        .reconcile_against_ledger(&fixture.ledger, "coinbase-live")
        .unwrap_err();
    assert!(matches!(err, CoinbaseError::ReconciliationMismatch(_)));
    assert!(broker.kill_switch().is_engaged());
    let cancel_requests = server.requests_with_prefix("/api/v3/brokerage/orders/batch_cancel");
    assert_eq!(cancel_requests.len(), 1);
    let cancel_body: Value = serde_json::from_str(&cancel_requests[0].body).expect("cancel body");
    assert_eq!(cancel_body["order_ids"], json!(["O-UNKNOWN"]));
    assert!(server.requests().iter().all(|request| {
        !(request.method == "POST" && request.path == "/api/v3/brokerage/orders")
    }));
}

#[test]
fn kill_switch_engage_cancels_all_then_rejects_submit_and_trait_stays_narrow() {
    let key_pem = fixture_key_pem();
    let server_key = key_pem.clone();
    let server = MockCoinbaseHttpServer::start(move |request| {
        if !verify_coinbase_rest_request(
            KEY_NAME,
            &server_key,
            request,
            Some(Utc::now().timestamp()),
        ) {
            return (401, r#"{"error":"unauthorized"}"#.to_owned());
        }
        match (request.method.as_str(), request.path.as_str()) {
            ("GET", path) if path.starts_with("/api/v3/brokerage/orders/historical/batch") => {
                open_orders_fixture(vec![
                    open_order_value(
                        "O-CB-1",
                        "stra-ent-1",
                        "BTC-USD",
                        "BUY",
                        "0.001",
                        "50000.0",
                        "0.0",
                    ),
                    open_order_value(
                        "O-CB-2",
                        "stra-ent-2",
                        "ETH-GBP",
                        "SELL",
                        "0.002",
                        "2500.0",
                        "0.0",
                    ),
                ])
            }
            ("POST", "/api/v3/brokerage/orders/batch_cancel") => ok_json(json!({
                "results": [
                    {"success": true, "failure_reason": "", "order_id": "O-CB-1"},
                    {"success": true, "failure_reason": "", "order_id": "O-CB-2"}
                ]
            })),
            ("POST", "/api/v3/brokerage/orders") => {
                create_order_fixture("O-NEVER", "stra-ent-never")
            }
            _ => ok_json(json!({"error": "unexpected endpoint"})),
        }
    });
    let broker = broker_for(&server, KEY_NAME, &key_pem);
    assert!(broker.kill_switch().is_engaged());
    let err = broker
        .submit(&limit_order("stra-ent-first", "0.001"))
        .unwrap_err();
    assert!(err.to_string().contains("kill switch"));
    assert!(server.requests().is_empty());

    broker.apply_kill_switch(&cleared_switch());
    assert!(!broker.kill_switch().is_engaged());

    let cancelled = broker
        .engage_kill_switch("operator halt")
        .expect("cancel-all");
    assert_eq!(cancelled, 2);
    let cancel_requests = server.requests_with_prefix("/api/v3/brokerage/orders/batch_cancel");
    assert_eq!(cancel_requests.len(), 1);
    let cancel_body: Value = serde_json::from_str(&cancel_requests[0].body).expect("cancel body");
    assert_eq!(cancel_body["order_ids"], json!(["O-CB-1", "O-CB-2"]));
    assert!(broker.kill_switch().is_engaged());

    let err = broker
        .submit(&limit_order("stra-ent-after", "0.001"))
        .unwrap_err();
    assert!(err.to_string().contains("kill switch"));
    assert!(server.requests().iter().all(|request| {
        !(request.method == "POST" && request.path == "/api/v3/brokerage/orders")
    }));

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
fn balances_and_positions_parse_decimal_text_assets() {
    let key_pem = fixture_key_pem();
    let server_key = key_pem.clone();
    let server = MockCoinbaseHttpServer::start(move |request| {
        if !verify_coinbase_rest_request(
            KEY_NAME,
            &server_key,
            request,
            Some(Utc::now().timestamp()),
        ) {
            return (401, r#"{"error":"unauthorized"}"#.to_owned());
        }
        accounts_fixture(vec![
            account_value("GBP", "1000.0", "0.0"),
            account_value("USD", "25.5", "0.0"),
            account_value("BTC", "0.015", "0.005"),
            account_value("ETH", "0.0", "0.0"),
            account_value("SOL", "0.5", "0.0"),
        ])
    });
    let broker = broker_for(&server, KEY_NAME, &key_pem);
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
        Some(&Decimal::from_str("0.02").unwrap())
    );
    let positions = broker.positions().expect("positions");
    assert_eq!(positions.len(), 2);
    assert_eq!(positions[0].asset, "BTC");
    assert_eq!(positions[0].quantity, Decimal::from_str("0.02").unwrap());
    assert_eq!(positions[1].asset, "SOL");
    assert_eq!(positions[1].quantity, Decimal::from_str("0.5").unwrap());
    assert_eq!(
        broker.position("BTC/USD"),
        Decimal::ZERO,
        "positions only populate from fills or reconciliation"
    );

    // Numeric JSON values are refused; balances must be decimal text.
    let numeric_server = MockCoinbaseHttpServer::start(|_| {
        ok_json(json!({
            "accounts": [{
                "currency": "BTC",
                "available_balance": {"value": 0.01, "currency": "BTC"}
            }],
            "has_next": false
        }))
    });
    let broker = broker_for(&numeric_server, KEY_NAME, &key_pem);
    assert!(matches!(
        broker.balances(),
        Err(CoinbaseError::InvalidResponse(_))
    ));
}

#[test]
fn paper_state_and_wrong_venue_never_reach_live_coinbase_routing() {
    let kill_switch = KillSwitch::engaged_by_default();
    let soak = Path::new("../config/soak-review.yaml");
    for live_requested in [false, true] {
        let outcome = engine_preflight(
            live_requested,
            LiveVenue::CoinbaseAdvanced,
            soak,
            Some(&kill_switch),
        );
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
    assert!(!runtime.contains("CoinbaseExecutionBroker"));
    assert!(!runtime.contains("live::coinbase"));

    let key_pem = fixture_key_pem();
    let wrong_auth = passing_auth(LiveVenue::Kraken, KEY_NAME, &key_pem);
    let server = MockCoinbaseHttpServer::start(|_| create_order_fixture("O-NEVER", "never"));
    let transport = ReqwestCoinbaseTransport::new(server.base_url()).expect("transport");
    let err = CoinbaseExecutionBroker::new(wrong_auth, transport).unwrap_err();
    assert_eq!(
        err,
        CoinbaseError::WrongVenue {
            venue: LiveVenue::Kraken
        }
    );
    assert!(server.requests().is_empty());

    let auth = passing_auth(LiveVenue::CoinbaseAdvanced, KEY_NAME, &key_pem);
    let transport = ReqwestCoinbaseTransport::new(server.base_url()).expect("transport");
    let broker = CoinbaseExecutionBroker::new(auth, transport).expect("broker");
    assert!(broker.kill_switch().is_engaged());
    let err = broker
        .submit(&limit_order("stra-ent-paper", "0.001"))
        .unwrap_err();
    assert!(err.to_string().contains("kill switch"));
    assert!(server.requests().is_empty());

    // The JWT provider is reachable from the broker's REST client only after
    // an authorization has been consumed.
    let provider: std::sync::Arc<dyn CoinbaseJwtProvider> = broker.rest_client();
    let jwt = provider.fetch_websocket_jwt().expect("ws jwt");
    verify_coinbase_jwt(
        KEY_NAME,
        &key_pem,
        jwt.expose(),
        None,
        Some(Utc::now().timestamp()),
    )
    .expect("provider mints a valid ws jwt");

    let _: Option<CoinbasePrivateRestClient<ReqwestCoinbaseTransport>> = None;
}
