//! Coinbase Advanced live execution adapter behind the #29 credential boundary.
//!
//! This module implements the private Coinbase Advanced Trade spot REST
//! order-routing surface and the authenticated user WebSocket stream using the
//! Coinbase Developer Platform (CDP) ES256 JWT scheme. It is constructed only
//! from a [`LiveAuthorization`] produced by the live preflight, starts with the
//! kill switch engaged, and keeps [`crate::config::enforce_scaffold_mode`]
//! refusing live routing. The adapter has no withdraw, transfer, or key-export
//! method.
//!
//! Each REST call and each private WebSocket connection is authenticated with
//! a freshly minted short-lived ES256 JWT signed by the CDP ECDSA P-256 private
//! key. Credentials, private keys, and JWTs are held in redacted wrapper types;
//! raw frames, tokens, keys, and signatures are never logged, serialized, or
//! written to SQLite. Monetary values stay decimal text; this module contains
//! no binary floating-point conversions.

use crate::broker::{
    Broker, BrokerError, CancelAck, OpenOrder, OrderAck, OrderRequest, OrderStatus, OrderType,
    TimeInForce,
};
use crate::kill_switch::KillSwitch;
use crate::ledger::PaperLedger;
use crate::live::{LiveAuthorization, LiveVenue, SecretString, VenueCredentials};
use crate::paper_broker::VenueFeeSchedule;
use crate::risk::Allowlist;
use crate::signal::Side;
use crate::transport::BackoffPolicy;
use base64::Engine as _;
use chrono::{DateTime, Utc};
use futures_util::{SinkExt, StreamExt};
use p256::ecdsa::signature::Signer;
use p256::ecdsa::{Signature, SigningKey};
use p256::pkcs8::DecodePrivateKey;
use p256::SecretKey;
use rust_decimal::Decimal;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::{mpsc, watch};
use tokio::time::Instant as TokioInstant;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::header::AUTHORIZATION;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::{connect_async, tungstenite::Message};

/// Stable broker id reported by [`Broker::name`].
pub const COINBASE_BROKER_NAME: &str = "coinbase_advanced";
/// Coinbase Advanced REST base URL.
pub const COINBASE_REST_BASE_URL: &str = "https://api.coinbase.com";
/// Host bound into the CDP JWT `uri` claim.
pub const COINBASE_REST_HOST: &str = "api.coinbase.com";
/// Coinbase Advanced REST API prefix.
pub const COINBASE_API_PREFIX: &str = "/api/v3/brokerage";
/// Coinbase authenticated user WebSocket endpoint.
pub const COINBASE_PRIVATE_WS_URL: &str = "wss://advanced-trade-ws-user.coinbase.com";
/// CDP JWT lifetime in seconds (documented maximum is two minutes).
pub const COINBASE_JWT_TTL_SECS: i64 = 120;
/// Refresh a private WebSocket JWT this long before its expiry.
pub const COINBASE_JWT_REFRESH_MARGIN_SECS: i64 = 30;
/// Coinbase `client_order_id` length limit.
pub const COINBASE_MAX_CLIENT_ORDER_ID_LEN: usize = 32;

const COINBASE_NATIVE_PAIRS: &[(&str, &str)] = &[
    ("BTC/USD", "BTC-USD"),
    ("BTC/GBP", "BTC-GBP"),
    ("ETH/USD", "ETH-USD"),
    ("ETH/GBP", "ETH-GBP"),
    ("SOL/USD", "SOL-USD"),
];

/// Closed Coinbase adapter failure set. No variant carries key material,
/// JWT text, signature bytes, or a raw request/response body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CoinbaseError {
    InvalidSecretKey,
    WrongVenue { venue: LiveVenue },
    Transport(String),
    AuthenticationRejected,
    JwtExpired,
    ExchangeRejected(String),
    InvalidResponse(String),
    SymbolNotAllowed(String),
    InvalidOrder(String),
    KillSwitchEngaged,
    ReconciliationMismatch(String),
    WebSocket(String),
    TokenUnavailable,
    LedgerUnreadable,
}

impl fmt::Display for CoinbaseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidSecretKey => {
                f.write_str("coinbase api secret is not a valid EC private key")
            }
            Self::WrongVenue { venue } => {
                write!(f, "live authorization is for venue {venue}, not coinbase")
            }
            Self::Transport(msg) => write!(f, "coinbase transport error: {msg}"),
            Self::AuthenticationRejected => f.write_str("coinbase authentication rejected"),
            Self::JwtExpired => f.write_str("coinbase jwt is expired or about to expire"),
            Self::ExchangeRejected(msg) => write!(f, "coinbase rejected request: {msg}"),
            Self::InvalidResponse(msg) => write!(f, "coinbase response invalid: {msg}"),
            Self::SymbolNotAllowed(symbol) => {
                write!(f, "symbol not allowed on coinbase: {symbol}")
            }
            Self::InvalidOrder(msg) => write!(f, "invalid coinbase order: {msg}"),
            Self::KillSwitchEngaged => f.write_str("live submit refused: kill switch is engaged"),
            Self::ReconciliationMismatch(msg) => {
                write!(f, "coinbase reconciliation mismatch: {msg}")
            }
            Self::WebSocket(msg) => write!(f, "coinbase websocket error: {msg}"),
            Self::TokenUnavailable => f.write_str("coinbase websocket jwt unavailable"),
            Self::LedgerUnreadable => f.write_str("ledger state unreadable for reconciliation"),
        }
    }
}

impl std::error::Error for CoinbaseError {}

/// Short-lived CDP ES256 JWT. Debug is redacted and there is no Display or
/// serde implementation, so the token cannot be printed or persisted by
/// accident. Callers expose it only to the Authorization header and private
/// WebSocket subscribe frame.
#[derive(Clone)]
pub struct CoinbaseJwt {
    token: SecretString,
    nbf: i64,
    exp: i64,
}

impl CoinbaseJwt {
    #[must_use]
    pub fn expose(&self) -> &str {
        self.token.expose()
    }

    #[must_use]
    pub const fn nbf(&self) -> i64 {
        self.nbf
    }

    #[must_use]
    pub const fn exp(&self) -> i64 {
        self.exp
    }
}

impl fmt::Debug for CoinbaseJwt {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CoinbaseJwt")
            .field("token", &"[REDACTED]")
            .field("nbf", &self.nbf)
            .field("exp", &self.exp)
            .finish()
    }
}

/// Fail closed unless `jwt` is inside its validity window and has more than
/// `margin_secs` remaining before expiry.
pub fn ensure_jwt_usable_at(
    jwt: &CoinbaseJwt,
    now_unix: i64,
    margin_secs: i64,
) -> Result<(), CoinbaseError> {
    if now_unix < jwt.nbf {
        return Err(CoinbaseError::JwtExpired);
    }
    if now_unix.saturating_add(margin_secs.max(0)) >= jwt.exp {
        return Err(CoinbaseError::JwtExpired);
    }
    Ok(())
}

/// Redacted Authorization header value. Debug never prints the bearer token.
#[derive(Clone)]
pub struct CoinbaseAuthHeaders {
    jwt: CoinbaseJwt,
}

impl CoinbaseAuthHeaders {
    #[must_use]
    pub fn token(&self) -> &str {
        self.jwt.expose()
    }

    #[must_use]
    pub fn authorization(&self) -> String {
        format!("Bearer {}", self.jwt.expose())
    }
}

impl fmt::Debug for CoinbaseAuthHeaders {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CoinbaseAuthHeaders")
            .field("authorization", &"[REDACTED]")
            .finish()
    }
}

/// One signed private REST request ready for the transport. Debug redacts the
/// body and auth headers.
#[derive(Clone)]
pub struct SignedCoinbaseRequest {
    method: String,
    path: String,
    headers: CoinbaseAuthHeaders,
}

impl SignedCoinbaseRequest {
    #[must_use]
    pub fn method(&self) -> &str {
        &self.method
    }

    #[must_use]
    pub fn path(&self) -> &str {
        &self.path
    }

    #[must_use]
    pub fn headers(&self) -> &CoinbaseAuthHeaders {
        &self.headers
    }
}

impl fmt::Debug for SignedCoinbaseRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SignedCoinbaseRequest")
            .field("method", &self.method)
            .field("path", &self.path)
            .field("headers", &self.headers)
            .finish()
    }
}

/// Wall-clock source for JWT minting and freshness checks.
#[derive(Clone)]
pub struct CoinbaseClock {
    now: Arc<dyn Fn() -> i64 + Send + Sync>,
}

impl CoinbaseClock {
    #[must_use]
    pub fn system() -> Self {
        Self {
            now: Arc::new(current_unix),
        }
    }

    #[must_use]
    pub fn fixed(unix_secs: i64) -> Self {
        Self {
            now: Arc::new(move || unix_secs),
        }
    }

    #[must_use]
    pub fn now_unix(&self) -> i64 {
        (self.now)()
    }
}

impl Default for CoinbaseClock {
    fn default() -> Self {
        Self::system()
    }
}

impl fmt::Debug for CoinbaseClock {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("CoinbaseClock")
    }
}

fn current_unix() -> i64 {
    Utc::now().timestamp()
}

/// Per-process unique JWT header nonce source. Clones share the counter.
#[derive(Clone)]
pub struct CoinbaseNonceSource {
    prefix: u64,
    next: Arc<AtomicU64>,
}

impl fmt::Debug for CoinbaseNonceSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CoinbaseNonceSource")
            .field("prefix", &self.prefix)
            .finish()
    }
}

impl CoinbaseNonceSource {
    /// Process-wide nonce source seeded from the wall clock and a v4 UUID.
    #[must_use]
    pub fn process_default() -> Self {
        static PROCESS_NONCE: OnceLock<Arc<AtomicU64>> = OnceLock::new();
        let cell = PROCESS_NONCE.get_or_init(|| {
            let seed = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos() as u64)
                .unwrap_or(1)
                .max(1);
            Arc::new(AtomicU64::new(seed))
        });
        let uuid = uuid::Uuid::new_v4().as_u128();
        Self {
            prefix: (uuid >> 64) as u64,
            next: Arc::clone(cell),
        }
    }

    /// Deterministic 32-hex-digit nonce source for fixtures and tests.
    #[must_use]
    pub fn starting_at(start: u64) -> Self {
        Self {
            prefix: 0,
            next: Arc::new(AtomicU64::new(start)),
        }
    }

    /// Next unique 32-hex-digit JWT nonce for this process.
    #[must_use]
    pub fn next(&self) -> String {
        let counter = self.next.fetch_add(1, Ordering::SeqCst);
        format!("{:016x}{:016x}", self.prefix, counter)
    }
}

fn normalize_private_key(raw: &str) -> String {
    raw.replace("\\n", "\n")
        .replace("\\r", "")
        .replace("\r\n", "\n")
        .trim()
        .to_owned()
}

fn parse_signing_key(raw: &str) -> Result<SigningKey, CoinbaseError> {
    let normalized = normalize_private_key(raw);
    let secret = SecretKey::from_sec1_pem(&normalized)
        .or_else(|_| SecretKey::from_pkcs8_pem(&normalized))
        .map_err(|_| CoinbaseError::InvalidSecretKey)?;
    Ok(SigningKey::from(secret))
}

fn base64url_encode(bytes: &[u8]) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

fn sign_coinbase_jwt_with_key(
    api_key_id: &str,
    signing_key: &SigningKey,
    uri: Option<&str>,
    now_unix: i64,
    nonce: &str,
) -> Result<CoinbaseJwt, CoinbaseError> {
    if api_key_id.trim().is_empty() {
        return Err(CoinbaseError::InvalidSecretKey);
    }
    if nonce.trim().is_empty() {
        return Err(CoinbaseError::InvalidOrder(
            "jwt nonce must not be empty".to_owned(),
        ));
    }
    let header = json!({
        "alg": "ES256",
        "kid": api_key_id,
        "nonce": nonce,
        "typ": "JWT",
    });
    let mut claims = Map::new();
    claims.insert("iss".to_owned(), Value::String("cdp".to_owned()));
    claims.insert("sub".to_owned(), Value::String(api_key_id.to_owned()));
    claims.insert("nbf".to_owned(), Value::from(now_unix));
    claims.insert(
        "exp".to_owned(),
        Value::from(now_unix.saturating_add(COINBASE_JWT_TTL_SECS)),
    );
    if let Some(uri) = uri {
        claims.insert("uri".to_owned(), Value::String(uri.to_owned()));
    }
    let header_b64 = base64url_encode(header.to_string().as_bytes());
    let claims_b64 = base64url_encode(Value::Object(claims).to_string().as_bytes());
    let signing_input = format!("{header_b64}.{claims_b64}");
    let signature: Signature = signing_key.sign(signing_input.as_bytes());
    let signature_b64 = base64url_encode(&signature.to_bytes());
    let token = SecretString::new(format!("{signing_input}.{signature_b64}"))
        .map_err(|_| CoinbaseError::InvalidSecretKey)?;
    Ok(CoinbaseJwt {
        token,
        nbf: now_unix,
        exp: now_unix.saturating_add(COINBASE_JWT_TTL_SECS),
    })
}

/// Deterministic CDP ES256 JWT builder for fixed vectors and tests. When
/// `uri` is `None` the token is the WebSocket variant without a `uri` claim.
pub fn sign_coinbase_jwt(
    api_key_id: &str,
    private_key_pem: &str,
    uri: Option<&str>,
    now_unix: i64,
    nonce: &str,
) -> Result<CoinbaseJwt, CoinbaseError> {
    let signing_key = parse_signing_key(private_key_pem)?;
    sign_coinbase_jwt_with_key(api_key_id, &signing_key, uri, now_unix, nonce)
}

/// Holds the CDP key id, decoded ECDSA P-256 private key, clock, and nonce
/// source for one Coinbase account. Debug is intentionally redacted.
#[derive(Clone)]
pub struct CoinbaseJwtSigner {
    api_key_id: SecretString,
    signing_key: Arc<SigningKey>,
    clock: CoinbaseClock,
    nonces: CoinbaseNonceSource,
}

impl CoinbaseJwtSigner {
    pub fn new(credentials: &VenueCredentials) -> Result<Self, CoinbaseError> {
        Self::with_clock_and_nonce(
            credentials,
            CoinbaseClock::system(),
            CoinbaseNonceSource::process_default(),
        )
    }

    pub fn with_clock_and_nonce(
        credentials: &VenueCredentials,
        clock: CoinbaseClock,
        nonces: CoinbaseNonceSource,
    ) -> Result<Self, CoinbaseError> {
        let api_key_id = credentials.api_key().clone();
        let signing_key = parse_signing_key(credentials.api_secret().expose())?;
        Ok(Self {
            api_key_id,
            signing_key: Arc::new(signing_key),
            clock,
            nonces,
        })
    }

    /// Mint a fresh REST JWT bound to `METHOD host path?query`.
    pub fn sign_request(
        &self,
        method: &str,
        path_and_query: &str,
    ) -> Result<SignedCoinbaseRequest, CoinbaseError> {
        let method = method.trim().to_ascii_uppercase();
        if method != "GET" && method != "POST" {
            return Err(CoinbaseError::InvalidOrder(
                "unsupported coinbase http method".to_owned(),
            ));
        }
        if !path_and_query.starts_with('/') {
            return Err(CoinbaseError::InvalidOrder(
                "coinbase request path must be absolute".to_owned(),
            ));
        }
        let uri = format!("{method} {COINBASE_REST_HOST}{path_and_query}");
        let now = self.clock.now_unix();
        let nonce = self.nonces.next();
        let jwt = sign_coinbase_jwt_with_key(
            self.api_key_id.expose(),
            &self.signing_key,
            Some(&uri),
            now,
            &nonce,
        )?;
        ensure_jwt_usable_at(&jwt, now, 0)?;
        Ok(SignedCoinbaseRequest {
            method,
            path: path_and_query.to_owned(),
            headers: CoinbaseAuthHeaders { jwt },
        })
    }

    /// Mint a fresh WebSocket JWT without a `uri` claim.
    pub fn sign_websocket(&self) -> Result<CoinbaseJwt, CoinbaseError> {
        let now = self.clock.now_unix();
        let nonce = self.nonces.next();
        let jwt = sign_coinbase_jwt_with_key(
            self.api_key_id.expose(),
            &self.signing_key,
            None,
            now,
            &nonce,
        )?;
        ensure_jwt_usable_at(&jwt, now, 0)?;
        Ok(jwt)
    }
}

impl fmt::Debug for CoinbaseJwtSigner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CoinbaseJwtSigner")
            .field("api_key_id", &"[REDACTED]")
            .field("signing_key", &"[REDACTED]")
            .finish()
    }
}

/// Synchronous HTTP transport used by the broker trait. Implementations must
/// send the supplied method, path, body, and headers verbatim and return
/// parsed JSON. Authentication status codes map to `AuthenticationRejected`.
pub trait CoinbaseRestTransport: Send + Sync + 'static {
    fn send(
        &self,
        method: &str,
        path: &str,
        body: Option<&str>,
        headers: &CoinbaseAuthHeaders,
    ) -> Result<Value, CoinbaseError>;
}

/// Blocking reqwest transport for the private REST endpoints.
pub struct ReqwestCoinbaseTransport {
    base_url: String,
    client: reqwest::blocking::Client,
}

impl ReqwestCoinbaseTransport {
    pub fn new(base_url: impl Into<String>) -> Result<Self, CoinbaseError> {
        let client = reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(15))
            // One fresh connection per signed request: no pooled state carries
            // across a per-call JWT boundary.
            .pool_max_idle_per_host(0)
            .build()
            .map_err(|_| CoinbaseError::Transport("http client init failed".to_owned()))?;
        Ok(Self {
            base_url: base_url.into().trim_end_matches('/').to_owned(),
            client,
        })
    }

    pub fn production() -> Result<Self, CoinbaseError> {
        Self::new(COINBASE_REST_BASE_URL)
    }
}

impl CoinbaseRestTransport for ReqwestCoinbaseTransport {
    fn send(
        &self,
        method: &str,
        path: &str,
        body: Option<&str>,
        headers: &CoinbaseAuthHeaders,
    ) -> Result<Value, CoinbaseError> {
        let url = format!("{}{}", self.base_url, path);
        let authorization = headers.authorization();
        let request = match method {
            "GET" => self.client.get(&url).header("Authorization", authorization),
            "POST" => self
                .client
                .post(&url)
                .header("Authorization", authorization)
                .header("Content-Type", "application/json")
                .body(body.unwrap_or("{}").to_owned()),
            _ => {
                return Err(CoinbaseError::Transport(
                    "unsupported http method".to_owned(),
                ))
            }
        };
        let response = request
            .send()
            .map_err(|_| CoinbaseError::Transport("request failed".to_owned()))?;
        let status = response.status();
        if status.as_u16() == 401 || status.as_u16() == 403 {
            return Err(CoinbaseError::AuthenticationRejected);
        }
        if !status.is_success() {
            return Err(CoinbaseError::Transport(format!(
                "http status {}",
                status.as_u16()
            )));
        }
        response
            .json::<Value>()
            .map_err(|_| CoinbaseError::InvalidResponse("invalid json response".to_owned()))
    }
}

fn sanitize_venue_error(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .take(160)
        .collect();
    cleaned.trim().to_owned()
}

fn reject_error_envelope(value: &Value) -> Result<(), CoinbaseError> {
    let Some(object) = value.as_object() else {
        return Ok(());
    };
    if object.get("success").and_then(Value::as_bool) == Some(false) {
        if let Some(reason) = object
            .get("failure_reason")
            .and_then(Value::as_str)
            .map(sanitize_venue_error)
            .filter(|text| !text.is_empty())
        {
            return Err(CoinbaseError::ExchangeRejected(reason));
        }
        if let Some(error) = object.get("error_response").and_then(Value::as_object) {
            let code = error
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            let details = error
                .get("error_details")
                .and_then(Value::as_str)
                .or_else(|| error.get("message").and_then(Value::as_str))
                .unwrap_or("");
            let text = sanitize_venue_error(&format!("{code} {details}"));
            return Err(CoinbaseError::ExchangeRejected(text));
        }
        return Err(CoinbaseError::ExchangeRejected("order rejected".to_owned()));
    }
    if let Some(error) = object
        .get("error")
        .and_then(Value::as_str)
        .map(sanitize_venue_error)
        .filter(|text| !text.is_empty())
    {
        return Err(CoinbaseError::ExchangeRejected(error));
    }
    Ok(())
}

/// Private Coinbase REST client. Debug never prints credentials or JWTs.
pub struct CoinbasePrivateRestClient<T: CoinbaseRestTransport> {
    signer: CoinbaseJwtSigner,
    transport: T,
}

impl<T: CoinbaseRestTransport> CoinbasePrivateRestClient<T> {
    pub fn new(credentials: &VenueCredentials, transport: T) -> Result<Self, CoinbaseError> {
        Ok(Self {
            signer: CoinbaseJwtSigner::new(credentials)?,
            transport,
        })
    }

    pub fn with_clock_and_nonce(
        credentials: &VenueCredentials,
        transport: T,
        clock: CoinbaseClock,
        nonces: CoinbaseNonceSource,
    ) -> Result<Self, CoinbaseError> {
        Ok(Self {
            signer: CoinbaseJwtSigner::with_clock_and_nonce(credentials, clock, nonces)?,
            transport,
        })
    }

    #[must_use]
    pub fn signer(&self) -> &CoinbaseJwtSigner {
        &self.signer
    }

    /// Sign and send one private request, returning the parsed JSON envelope
    /// after rejecting in-band error responses.
    pub fn request(
        &self,
        method: &str,
        path_and_query: &str,
        body: Option<&Value>,
    ) -> Result<Value, CoinbaseError> {
        let signed = self.signer.sign_request(method, path_and_query)?;
        let body_text = match body {
            Some(value) => Some(serde_json::to_string(value).map_err(|_| {
                CoinbaseError::InvalidOrder("request body encode failed".to_owned())
            })?),
            None => None,
        };
        let raw = self.transport.send(
            signed.method(),
            signed.path(),
            body_text.as_deref(),
            signed.headers(),
        )?;
        reject_error_envelope(&raw)?;
        Ok(raw)
    }
}

impl<T: CoinbaseRestTransport> fmt::Debug for CoinbasePrivateRestClient<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CoinbasePrivateRestClient")
            .field("signer", &"[REDACTED]")
            .finish()
    }
}

/// Source of short-lived WebSocket JWTs.
pub trait CoinbaseJwtProvider: Send + Sync {
    fn fetch_websocket_jwt(&self) -> Result<CoinbaseJwt, CoinbaseError>;
}

impl<T: CoinbaseRestTransport> CoinbaseJwtProvider for CoinbasePrivateRestClient<T> {
    fn fetch_websocket_jwt(&self) -> Result<CoinbaseJwt, CoinbaseError> {
        self.signer.sign_websocket()
    }
}

/// Canonical `BASE/QUOTE` symbol to Coinbase native `BASE-QUOTE` symbol.
pub fn to_native_symbol(symbol: &str) -> Result<String, CoinbaseError> {
    COINBASE_NATIVE_PAIRS
        .iter()
        .find(|(canonical, _)| *canonical == symbol)
        .map(|(_, native)| (*native).to_owned())
        .ok_or_else(|| CoinbaseError::SymbolNotAllowed(symbol.to_owned()))
}

/// Coinbase native `BASE-QUOTE` symbol back to canonical `BASE/QUOTE`.
pub fn from_native_symbol(native: &str) -> Result<String, CoinbaseError> {
    let upper = native.trim().to_ascii_uppercase();
    COINBASE_NATIVE_PAIRS
        .iter()
        .find(|(_, venue)| *venue == upper)
        .map(|(canonical, _)| (*canonical).to_owned())
        .ok_or_else(|| CoinbaseError::SymbolNotAllowed(native.to_owned()))
}

/// Deterministic Coinbase `client_order_id` for an engine client order id.
/// Coinbase limits the field to 32 characters; longer or unsafe ids hash
/// deterministically to 32 hex characters so a retry reuses the same id.
pub fn venue_client_order_id(client_order_id: &str) -> Result<String, CoinbaseError> {
    use std::fmt::Write as _;
    let trimmed = client_order_id.trim();
    if trimmed.is_empty() {
        return Err(CoinbaseError::InvalidOrder(
            "client_order_id must not be empty".to_owned(),
        ));
    }
    if trimmed.len() <= COINBASE_MAX_CLIENT_ORDER_ID_LEN
        && trimmed
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
    {
        return Ok(trimmed.to_owned());
    }
    let mut hasher = Sha256::new();
    hasher.update(trimmed.as_bytes());
    let digest = hasher.finalize();
    let mut out = String::new();
    for byte in digest.iter().take(16) {
        let _ = write!(out, "{byte:02x}");
    }
    Ok(out)
}

fn parse_decimal_text(value: &Value, field: &str) -> Result<Decimal, CoinbaseError> {
    let text = value.as_str().ok_or_else(|| {
        CoinbaseError::InvalidResponse(format!("coinbase {field} must be decimal text"))
    })?;
    let decimal = Decimal::from_str(text.trim()).map_err(|_| {
        CoinbaseError::InvalidResponse(format!("invalid coinbase decimal in {field}"))
    })?;
    Ok(decimal)
}

fn string_field<'a>(map: &'a Map<String, Value>, field: &str) -> Result<&'a str, CoinbaseError> {
    map.get(field)
        .and_then(Value::as_str)
        .ok_or_else(|| CoinbaseError::InvalidResponse(format!("missing coinbase field {field}")))
}

fn parse_timestamp(value: Option<&Value>) -> Result<String, CoinbaseError> {
    let Some(value) = value else {
        return Err(CoinbaseError::InvalidResponse(
            "missing coinbase timestamp".to_owned(),
        ));
    };
    let Some(text) = value.as_str() else {
        return Err(CoinbaseError::InvalidResponse(
            "coinbase timestamp must be text".to_owned(),
        ));
    };
    let parsed = DateTime::parse_from_rfc3339(text)
        .map_err(|_| CoinbaseError::InvalidResponse("invalid coinbase timestamp".to_owned()))?;
    Ok(parsed.with_timezone(&Utc).to_rfc3339())
}

fn parse_side(text: &str) -> Result<Side, CoinbaseError> {
    match text {
        "BUY" => Ok(Side::Buy),
        "SELL" => Ok(Side::Sell),
        _ => Err(CoinbaseError::InvalidResponse(
            "invalid coinbase order side".to_owned(),
        )),
    }
}

fn parse_status(
    text: &str,
    filled: Decimal,
    quantity: Decimal,
) -> Result<OrderStatus, CoinbaseError> {
    match text {
        "PENDING" | "QUEUED" => Ok(OrderStatus::Pending),
        "OPEN" => {
            if filled > Decimal::ZERO && filled < quantity {
                Ok(OrderStatus::PartiallyFilled)
            } else {
                Ok(OrderStatus::Open)
            }
        }
        "FILLED" => Ok(OrderStatus::Filled),
        "CANCELLED" | "CANCEL_QUEUED" | "EXPIRED" => Ok(OrderStatus::Cancelled),
        "FAILED" => Ok(OrderStatus::Rejected),
        _ => Err(CoinbaseError::InvalidResponse(
            "unknown coinbase order status".to_owned(),
        )),
    }
}

fn parse_order_configuration(
    configuration: &Map<String, Value>,
) -> Result<(OrderType, Decimal, Option<Decimal>), CoinbaseError> {
    let base_size = |inner: &Map<String, Value>| -> Result<Decimal, CoinbaseError> {
        let value = inner.get("base_size").ok_or_else(|| {
            CoinbaseError::InvalidResponse("missing coinbase base_size".to_owned())
        })?;
        let quantity = parse_decimal_text(value, "base_size")?;
        if quantity <= Decimal::ZERO {
            return Err(CoinbaseError::InvalidResponse(
                "coinbase base_size must be positive".to_owned(),
            ));
        }
        Ok(quantity)
    };
    let limit_price = |inner: &Map<String, Value>| -> Result<Decimal, CoinbaseError> {
        let value = inner.get("limit_price").ok_or_else(|| {
            CoinbaseError::InvalidResponse("missing coinbase limit_price".to_owned())
        })?;
        let price = parse_decimal_text(value, "limit_price")?;
        if price <= Decimal::ZERO {
            return Err(CoinbaseError::InvalidResponse(
                "coinbase limit_price must be positive".to_owned(),
            ));
        }
        Ok(price)
    };
    if configuration.len() != 1 {
        return Err(CoinbaseError::InvalidResponse(
            "coinbase order_configuration must contain one configuration".to_owned(),
        ));
    }
    if let Some(inner) = configuration
        .get("limit_limit_gtc")
        .or_else(|| configuration.get("limit_limit_gtd"))
        .or_else(|| configuration.get("limit_limit_fok"))
        .or_else(|| configuration.get("sor_limit_ioc"))
        .and_then(Value::as_object)
    {
        return Ok((
            OrderType::Limit,
            base_size(inner)?,
            Some(limit_price(inner)?),
        ));
    }
    if let Some(inner) = configuration
        .get("market_market_ioc")
        .or_else(|| configuration.get("market_market_fok"))
        .and_then(Value::as_object)
    {
        return Ok((OrderType::Market, base_size(inner)?, None));
    }
    Err(CoinbaseError::InvalidResponse(
        "unsupported coinbase order_configuration".to_owned(),
    ))
}

/// Order-state update from the private `user` stream or REST open orders.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoinbaseOrderUpdate {
    pub broker_order_id: String,
    pub client_order_id: Option<String>,
    pub symbol: String,
    pub side: Side,
    pub order_type: OrderType,
    pub status: OrderStatus,
    pub quantity: String,
    pub filled_quantity: String,
    pub limit_price: Option<String>,
    pub average_filled_price: String,
    pub total_fees: String,
    pub updated_at_utc: String,
}

/// Fill derived from private stream order updates. Amounts are decimal text
/// and the fee tier snapshot is decimal text for the v1 feature snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoinbaseFill {
    pub trade_id: String,
    pub broker_order_id: String,
    pub client_order_id: String,
    pub symbol: String,
    pub side: Side,
    pub quantity: String,
    pub price: String,
    pub fee_amount: String,
    pub fee_asset: String,
    pub is_maker: bool,
    pub filled_at_utc: String,
    pub fee_tier_text: String,
}

/// Stop reason for the private feed parser.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CoinbasePrivateEvent {
    Subscribed { channel: String },
    OrderUpdate(CoinbaseOrderUpdate),
    Error(String),
}

fn parse_order_value(
    value: &Value,
    envelope_timestamp: Option<&Value>,
    key_hint: Option<&str>,
) -> Result<(CoinbaseOrderUpdate, Option<String>), CoinbaseError> {
    let Some(map) = value.as_object() else {
        return Err(CoinbaseError::InvalidResponse(
            "coinbase order entry is not an object".to_owned(),
        ));
    };
    let broker_order_id = match map.get("order_id") {
        Some(Value::String(text)) if !text.trim().is_empty() => text.clone(),
        _ => key_hint
            .filter(|id| !id.trim().is_empty())
            .map(str::to_owned)
            .ok_or_else(|| {
                CoinbaseError::InvalidResponse("missing coinbase order_id".to_owned())
            })?,
    };
    let product_id = string_field(map, "product_id")?;
    let symbol = from_native_symbol(product_id).map_err(|_| {
        CoinbaseError::InvalidResponse("unknown coinbase product in order".to_owned())
    })?;
    let side = parse_side(string_field(map, "side")?)?;
    let configuration = map
        .get("order_configuration")
        .and_then(Value::as_object)
        .ok_or_else(|| {
            CoinbaseError::InvalidResponse("missing coinbase order_configuration".to_owned())
        })?;
    let (order_type, quantity, limit_price) = parse_order_configuration(configuration)?;
    let filled_quantity = match map.get("filled_size") {
        Some(value) => parse_decimal_text(value, "filled_size")?,
        None => Decimal::ZERO,
    };
    if filled_quantity < Decimal::ZERO || filled_quantity > quantity {
        return Err(CoinbaseError::InvalidResponse(
            "coinbase filled_size out of range".to_owned(),
        ));
    }
    if let Some(configured) = map.get("order_type").and_then(Value::as_str) {
        let declared = match configured {
            "LIMIT" => OrderType::Limit,
            "MARKET" => OrderType::Market,
            _ => {
                return Err(CoinbaseError::InvalidResponse(
                    "unsupported coinbase order type".to_owned(),
                ))
            }
        };
        if declared != order_type {
            return Err(CoinbaseError::InvalidResponse(
                "coinbase order_type conflicts with configuration".to_owned(),
            ));
        }
    }
    let status = parse_status(string_field(map, "status")?, filled_quantity, quantity)?;
    let average_filled_price = match map.get("average_filled_price") {
        Some(value) => parse_decimal_text(value, "average_filled_price")?.to_string(),
        None => Decimal::ZERO.to_string(),
    };
    let total_fees = match map.get("total_fees") {
        Some(value) => parse_decimal_text(value, "total_fees")?,
        None => Decimal::ZERO,
    };
    if total_fees < Decimal::ZERO {
        return Err(CoinbaseError::InvalidResponse(
            "coinbase total_fees must not be negative".to_owned(),
        ));
    }
    let timestamp = map
        .get("last_fill_time")
        .filter(|value| !value.is_null())
        .or_else(|| map.get("created_time"))
        .or(envelope_timestamp);
    let updated_at_utc = parse_timestamp(timestamp)?;
    let client_order_id = map
        .get("client_order_id")
        .and_then(Value::as_str)
        .filter(|text| !text.trim().is_empty())
        .map(str::to_owned);
    let update = CoinbaseOrderUpdate {
        broker_order_id,
        client_order_id: client_order_id.clone(),
        symbol,
        side,
        order_type,
        status,
        quantity: quantity.to_string(),
        filled_quantity: filled_quantity.to_string(),
        limit_price: limit_price.map(|price| price.to_string()),
        average_filled_price,
        total_fees: total_fees.to_string(),
        updated_at_utc,
    };
    Ok((update, client_order_id))
}

/// Parse one private user WebSocket frame. Raw frames are never included in
/// error text so a JWT or account payload cannot leak through a rejection.
pub fn parse_private_ws_message(raw: &str) -> Result<Vec<CoinbasePrivateEvent>, CoinbaseError> {
    let value: Value = serde_json::from_str(raw)
        .map_err(|_| CoinbaseError::InvalidResponse("invalid private ws json".to_owned()))?;
    let Some(object) = value.as_object() else {
        return Err(CoinbaseError::InvalidResponse(
            "unexpected private ws frame shape".to_owned(),
        ));
    };
    let channel = object
        .get("channel")
        .and_then(Value::as_str)
        .ok_or_else(|| CoinbaseError::InvalidResponse("missing private ws channel".to_owned()))?;
    match channel {
        "subscriptions" => {
            let subscribed = object
                .get("events")
                .and_then(Value::as_array)
                .map(|events| {
                    events.iter().any(|event| {
                        event
                            .get("subscriptions")
                            .and_then(Value::as_object)
                            .map(|subscriptions| subscriptions.contains_key("user"))
                            .unwrap_or(false)
                    })
                })
                .unwrap_or(false);
            if subscribed {
                Ok(vec![CoinbasePrivateEvent::Subscribed {
                    channel: "user".to_owned(),
                }])
            } else {
                Err(CoinbaseError::InvalidResponse(
                    "unknown private ws subscription acknowledgement".to_owned(),
                ))
            }
        }
        "error" => Ok(vec![CoinbasePrivateEvent::Error(
            "coinbase private subscription error".to_owned(),
        )]),
        "heartbeats" => Ok(Vec::new()),
        "user" => {
            let envelope_timestamp = object.get("timestamp");
            let events = object
                .get("events")
                .and_then(Value::as_array)
                .ok_or_else(|| {
                    CoinbaseError::InvalidResponse("missing private ws events".to_owned())
                })?;
            let mut parsed = Vec::new();
            for event in events {
                let Some(event_map) = event.as_object() else {
                    return Err(CoinbaseError::InvalidResponse(
                        "private ws event is not an object".to_owned(),
                    ));
                };
                match event_map.get("type").and_then(Value::as_str) {
                    Some("snapshot") | Some("update") => {}
                    Some(_) => {
                        return Err(CoinbaseError::InvalidResponse(
                            "unknown private ws event type".to_owned(),
                        ))
                    }
                    None => {
                        return Err(CoinbaseError::InvalidResponse(
                            "missing private ws event type".to_owned(),
                        ))
                    }
                }
                if let Some(orders) = event_map.get("orders") {
                    let Some(orders) = orders.as_array() else {
                        return Err(CoinbaseError::InvalidResponse(
                            "private ws orders is not an array".to_owned(),
                        ));
                    };
                    for order in orders {
                        let (update, _) = parse_order_value(order, envelope_timestamp, None)?;
                        parsed.push(CoinbasePrivateEvent::OrderUpdate(update));
                    }
                }
                if let Some(positions) = event_map.get("positions") {
                    if !positions.is_null() && !positions.is_object() && !positions.is_array() {
                        return Err(CoinbaseError::InvalidResponse(
                            "private ws positions shape invalid".to_owned(),
                        ));
                    }
                }
            }
            Ok(parsed)
        }
        _ => Err(CoinbaseError::InvalidResponse(
            "unknown private ws channel".to_owned(),
        )),
    }
}

/// Build the authenticated subscribe frame for the private `user` channel. The
/// JWT appears only in the returned in-memory frame.
#[must_use]
pub fn private_ws_subscribe_frame(jwt: &CoinbaseJwt) -> String {
    json!({
        "type": "subscribe",
        "channel": "user",
        "jwt": jwt.expose(),
    })
    .to_string()
}

/// Authenticated private user WebSocket client configuration.
#[derive(Debug, Clone)]
pub struct CoinbasePrivateWsConfig {
    pub url: String,
    pub refresh_margin: Duration,
    /// Optional upper bound on JWT age before proactive reconnect. `None`
    /// reconnects at the token expiry minus `refresh_margin`.
    pub max_token_age: Option<Duration>,
    pub reconnect: BackoffPolicy,
}

impl Default for CoinbasePrivateWsConfig {
    fn default() -> Self {
        Self {
            url: COINBASE_PRIVATE_WS_URL.to_owned(),
            refresh_margin: Duration::from_secs(COINBASE_JWT_REFRESH_MARGIN_SECS as u64),
            max_token_age: None,
            reconnect: BackoffPolicy::default(),
        }
    }
}

/// Authenticated private user WebSocket client. The current JWT lives only in
/// memory and is cleared on refresh, disconnect, and shutdown; it is never
/// logged or persisted.
#[derive(Clone)]
pub struct CoinbasePrivateWsClient {
    config: CoinbasePrivateWsConfig,
    jwt_provider: Arc<dyn CoinbaseJwtProvider>,
    jwt: Arc<Mutex<Option<CoinbaseJwt>>>,
}

enum ConnectedOutcome {
    Shutdown,
    Refresh,
    Reconnect,
}

impl CoinbasePrivateWsClient {
    #[must_use]
    pub fn new(
        config: CoinbasePrivateWsConfig,
        jwt_provider: Arc<dyn CoinbaseJwtProvider>,
    ) -> Self {
        Self {
            config,
            jwt_provider,
            jwt: Arc::new(Mutex::new(None)),
        }
    }

    /// Whether a WebSocket JWT is currently held in memory.
    #[must_use]
    pub fn jwt_loaded(&self) -> bool {
        self.jwt.lock().unwrap_or_else(|e| e.into_inner()).is_some()
    }

    fn set_jwt(&self, jwt: Option<CoinbaseJwt>) {
        *self.jwt.lock().unwrap_or_else(|e| e.into_inner()) = jwt;
    }

    fn refresh_delay(&self, jwt: &CoinbaseJwt) -> Duration {
        if let Some(max_age) = self.config.max_token_age {
            return max_age;
        }
        let margin = self.config.refresh_margin.as_secs() as i64;
        let remaining = jwt
            .exp()
            .saturating_sub(current_unix())
            .saturating_sub(margin);
        Duration::from_secs(remaining.max(0) as u64).max(Duration::from_millis(100))
    }

    /// Run until `shutdown` fires or an unrecoverable JWT error occurs.
    pub async fn run(
        self,
        events: mpsc::Sender<CoinbasePrivateEvent>,
        mut shutdown: watch::Receiver<bool>,
    ) -> Result<(), CoinbaseError> {
        let mut attempt = 0_u32;
        loop {
            if *shutdown.borrow() {
                self.set_jwt(None);
                return Ok(());
            }
            let jwt = match self.jwt_provider.fetch_websocket_jwt() {
                Ok(jwt) => jwt,
                Err(err) => {
                    self.set_jwt(None);
                    return Err(err);
                }
            };
            let margin = self.config.refresh_margin.as_secs() as i64;
            if let Err(err) = ensure_jwt_usable_at(&jwt, current_unix(), margin) {
                self.set_jwt(None);
                return Err(err);
            }
            self.set_jwt(Some(jwt.clone()));
            let outcome = self.run_connected(jwt, &events, &mut shutdown).await;
            self.set_jwt(None);
            match outcome {
                ConnectedOutcome::Shutdown => return Ok(()),
                ConnectedOutcome::Refresh => {
                    attempt = 0;
                    tracing::info!(
                        venue = "coinbase_advanced",
                        "coinbase private websocket refreshing jwt"
                    );
                }
                ConnectedOutcome::Reconnect => {
                    let delay = self.config.reconnect.delay_for_attempt(attempt, 17);
                    attempt = attempt.saturating_add(1);
                    tokio::select! {
                        _ = tokio::time::sleep(delay) => {}
                        changed = shutdown.changed() => {
                            if changed.is_err() || *shutdown.borrow() {
                                return Ok(());
                            }
                        }
                    }
                }
            }
        }
    }

    async fn run_connected(
        &self,
        jwt: CoinbaseJwt,
        events: &mpsc::Sender<CoinbasePrivateEvent>,
        shutdown: &mut watch::Receiver<bool>,
    ) -> ConnectedOutcome {
        let mut request = match self.config.url.as_str().into_client_request() {
            Ok(request) => request,
            Err(_) => {
                tracing::warn!(
                    venue = "coinbase_advanced",
                    "coinbase private websocket url invalid"
                );
                return ConnectedOutcome::Reconnect;
            }
        };
        let bearer = format!("Bearer {}", jwt.expose());
        let Ok(value) = HeaderValue::from_str(&bearer) else {
            return ConnectedOutcome::Reconnect;
        };
        request.headers_mut().insert(AUTHORIZATION, value);
        let Ok((mut ws, _)) = connect_async(request).await else {
            tracing::warn!(
                venue = "coinbase_advanced",
                "coinbase private websocket connect failed"
            );
            return ConnectedOutcome::Reconnect;
        };
        let frame = private_ws_subscribe_frame(&jwt);
        if ws.send(Message::Text(frame.into())).await.is_err() {
            return ConnectedOutcome::Reconnect;
        }
        tracing::info!(
            venue = "coinbase_advanced",
            channel = "user",
            "coinbase private websocket subscribed"
        );
        let refresh_at = TokioInstant::now() + self.refresh_delay(&jwt);
        loop {
            tokio::select! {
                changed = shutdown.changed() => {
                    if changed.is_err() || *shutdown.borrow() {
                        self.set_jwt(None);
                        let _ = ws.close(None).await;
                        tracing::info!(
                            venue = "coinbase_advanced",
                            "coinbase private websocket closed"
                        );
                        return ConnectedOutcome::Shutdown;
                    }
                }
                _ = tokio::time::sleep_until(refresh_at) => {
                    let _ = ws.close(None).await;
                    return ConnectedOutcome::Refresh;
                }
                message = ws.next() => {
                    match message {
                        Some(Ok(Message::Text(text))) => {
                            match parse_private_ws_message(&text) {
                                Ok(parsed) => {
                                    for event in parsed {
                                        if matches!(event, CoinbasePrivateEvent::Error(_)) {
                                            tracing::warn!(
                                                venue = "coinbase_advanced",
                                                "coinbase private websocket subscription error"
                                            );
                                        }
                                        if events.send(event).await.is_err() {
                                            let _ = ws.close(None).await;
                                            return ConnectedOutcome::Shutdown;
                                        }
                                    }
                                }
                                Err(_) => {
                                    tracing::warn!(
                                        venue = "coinbase_advanced",
                                        "coinbase private websocket frame rejected"
                                    );
                                }
                            }
                        }
                        Some(Ok(Message::Ping(payload))) => {
                            let _ = ws.send(Message::Pong(payload)).await;
                        }
                        Some(Ok(Message::Close(_))) | None => {
                            tracing::warn!(
                                venue = "coinbase_advanced",
                                "coinbase private websocket disconnected"
                            );
                            return ConnectedOutcome::Reconnect;
                        }
                        Some(Ok(_)) => {}
                        Some(Err(_)) => {
                            tracing::warn!(
                                venue = "coinbase_advanced",
                                "coinbase private websocket error"
                            );
                            return ConnectedOutcome::Reconnect;
                        }
                    }
                }
            }
        }
    }
}

/// Decimal-text account fee tier synced from Coinbase `transaction_summary`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoinbaseFeeTier {
    pub maker_bps: Decimal,
    pub taker_bps: Decimal,
    pub fee_tier_text: String,
}

/// Coinbase spot asset balance derived from private `accounts`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoinbasePosition {
    pub asset: String,
    pub quantity: Decimal,
}

/// Result of startup reconciliation against the SQLite ledger.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ReconciliationReport {
    pub adopted_orders: Vec<OpenOrder>,
    pub matched_balances: BTreeMap<String, Decimal>,
}

#[derive(Debug, Clone)]
struct LocalOrder {
    client_order_id: String,
    broker_order_id: String,
    request: OrderRequest,
    status: OrderStatus,
    filled_quantity: Decimal,
}

#[derive(Debug, Default)]
struct CoinbaseAccountState {
    orders: BTreeMap<String, LocalOrder>,
    by_broker: BTreeMap<String, String>,
    positions: BTreeMap<String, Decimal>,
    fills: Vec<CoinbaseFill>,
    seen_trades: BTreeSet<String>,
    order_filled: BTreeMap<String, Decimal>,
    order_fees: BTreeMap<String, Decimal>,
}

struct VenueOpenOrder {
    order: OpenOrder,
    venue_cl_ord_id: Option<String>,
}

/// Coinbase Advanced spot execution adapter selected only after the #29
/// preflight.
pub struct CoinbaseExecutionBroker<T: CoinbaseRestTransport> {
    authorization: LiveAuthorization,
    rest: Arc<CoinbasePrivateRestClient<T>>,
    allowlist: Allowlist,
    kill_switch: Mutex<KillSwitch>,
    fee_schedule: Mutex<VenueFeeSchedule>,
    state: Mutex<CoinbaseAccountState>,
}

impl<T: CoinbaseRestTransport> fmt::Debug for CoinbaseExecutionBroker<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let engaged = self
            .kill_switch
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_engaged();
        f.debug_struct("CoinbaseExecutionBroker")
            .field("venue", &self.authorization.venue())
            .field("kill_switch_engaged", &engaged)
            .field("credentials", &"[REDACTED]")
            .finish()
    }
}

impl<T: CoinbaseRestTransport> CoinbaseExecutionBroker<T> {
    /// Build the Coinbase adapter from a passing #29 live authorization.
    pub fn new(auth: LiveAuthorization, transport: T) -> Result<Self, CoinbaseError> {
        Self::with_allowlist(auth, transport, Allowlist::example_liquid_crypto())
    }

    pub fn with_allowlist(
        auth: LiveAuthorization,
        transport: T,
        allowlist: Allowlist,
    ) -> Result<Self, CoinbaseError> {
        if auth.venue() != LiveVenue::CoinbaseAdvanced {
            return Err(CoinbaseError::WrongVenue {
                venue: auth.venue(),
            });
        }
        let rest = Arc::new(CoinbasePrivateRestClient::new(
            auth.credentials(),
            transport,
        )?);
        Ok(Self {
            authorization: auth,
            rest,
            allowlist,
            kill_switch: Mutex::new(KillSwitch::engaged_by_default()),
            fee_schedule: Mutex::new(VenueFeeSchedule::default()),
            state: Mutex::new(CoinbaseAccountState::default()),
        })
    }

    /// Deterministic constructor used by tests to pin clock and nonces.
    pub fn with_clock_and_nonce(
        auth: LiveAuthorization,
        transport: T,
        clock: CoinbaseClock,
        nonces: CoinbaseNonceSource,
    ) -> Result<Self, CoinbaseError> {
        Self::with_clock_nonce_and_allowlist(
            auth,
            transport,
            clock,
            nonces,
            Allowlist::example_liquid_crypto(),
        )
    }

    pub fn with_clock_nonce_and_allowlist(
        auth: LiveAuthorization,
        transport: T,
        clock: CoinbaseClock,
        nonces: CoinbaseNonceSource,
        allowlist: Allowlist,
    ) -> Result<Self, CoinbaseError> {
        if auth.venue() != LiveVenue::CoinbaseAdvanced {
            return Err(CoinbaseError::WrongVenue {
                venue: auth.venue(),
            });
        }
        let rest = Arc::new(CoinbasePrivateRestClient::with_clock_and_nonce(
            auth.credentials(),
            transport,
            clock,
            nonces,
        )?);
        Ok(Self {
            authorization: auth,
            rest,
            allowlist,
            kill_switch: Mutex::new(KillSwitch::engaged_by_default()),
            fee_schedule: Mutex::new(VenueFeeSchedule::default()),
            state: Mutex::new(CoinbaseAccountState::default()),
        })
    }

    #[must_use]
    pub fn rest_client(&self) -> Arc<CoinbasePrivateRestClient<T>> {
        Arc::clone(&self.rest)
    }

    /// Apply the audited ledger-backed kill-switch state to this adapter.
    pub fn apply_kill_switch(&self, switch: &KillSwitch) {
        *self.kill_switch.lock().unwrap_or_else(|e| e.into_inner()) = switch.clone();
    }

    #[must_use]
    pub fn kill_switch(&self) -> KillSwitch {
        self.kill_switch
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    #[must_use]
    pub fn fee_schedule(&self) -> VenueFeeSchedule {
        self.fee_schedule
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    #[must_use]
    pub fn fee_tier_text(&self) -> String {
        self.fee_schedule().fee_tier_text()
    }

    /// Sync the account fee tier from Coinbase `transaction_summary`. Rates are
    /// decimal fractions; they convert to basis points without binary floating
    /// point.
    pub fn sync_fee_tier(&self) -> Result<CoinbaseFeeTier, CoinbaseError> {
        let result = self.rest.request(
            "GET",
            &format!("{COINBASE_API_PREFIX}/transaction_summary"),
            None,
        )?;
        let object = result.as_object().ok_or_else(|| {
            CoinbaseError::InvalidResponse("transaction summary is not an object".to_owned())
        })?;
        let fee_tier = object
            .get("fee_tier")
            .and_then(Value::as_object)
            .ok_or_else(|| {
                CoinbaseError::InvalidResponse("missing coinbase fee_tier".to_owned())
            })?;
        let maker_rate = parse_decimal_text(
            fee_tier.get("maker_fee_rate").ok_or_else(|| {
                CoinbaseError::InvalidResponse("missing coinbase maker_fee_rate".to_owned())
            })?,
            "maker_fee_rate",
        )?;
        let taker_rate = parse_decimal_text(
            fee_tier.get("taker_fee_rate").ok_or_else(|| {
                CoinbaseError::InvalidResponse("missing coinbase taker_fee_rate".to_owned())
            })?,
            "taker_fee_rate",
        )?;
        if maker_rate < Decimal::ZERO || taker_rate < Decimal::ZERO {
            return Err(CoinbaseError::InvalidResponse(
                "coinbase fee tier must not be negative".to_owned(),
            ));
        }
        let maker_bps = (maker_rate * Decimal::from(10_000)).normalize();
        let taker_bps = (taker_rate * Decimal::from(10_000)).normalize();
        let mut schedule = self.fee_schedule.lock().unwrap_or_else(|e| e.into_inner());
        schedule.maker_bps = maker_bps;
        schedule.taker_bps = taker_bps;
        let fee_tier_text = schedule.fee_tier_text();
        Ok(CoinbaseFeeTier {
            maker_bps,
            taker_bps,
            fee_tier_text,
        })
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, CoinbaseAccountState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn guard_submit(&self) -> Result<(), CoinbaseError> {
        let switch = self.kill_switch();
        self.authorization
            .guard_submit(&switch)
            .map_err(|_| CoinbaseError::KillSwitchEngaged)
    }

    fn order_body(
        &self,
        order: &OrderRequest,
        native_symbol: &str,
        venue_client_id: &str,
    ) -> Result<(Value, Decimal), CoinbaseError> {
        let quantity = Decimal::from_str(order.quantity.trim())
            .map_err(|_| CoinbaseError::InvalidOrder("quantity must be decimal text".to_owned()))?;
        if quantity <= Decimal::ZERO {
            return Err(CoinbaseError::InvalidOrder(
                "quantity must be positive".to_owned(),
            ));
        }
        let side = match order.side {
            Side::Buy => "BUY",
            Side::Sell => "SELL",
        };
        let configuration = match order.order_type {
            OrderType::Limit => {
                let price = order.limit_price.ok_or_else(|| {
                    CoinbaseError::InvalidOrder("limit order requires limit_price".to_owned())
                })?;
                if price <= Decimal::ZERO {
                    return Err(CoinbaseError::InvalidOrder(
                        "limit_price must be positive".to_owned(),
                    ));
                }
                match order.time_in_force {
                    TimeInForce::Gtc => json!({
                        "limit_limit_gtc": {
                            "base_size": quantity.to_string(),
                            "limit_price": price.to_string(),
                            "post_only": order.post_only,
                        }
                    }),
                    TimeInForce::Ioc => {
                        if order.post_only {
                            return Err(CoinbaseError::InvalidOrder(
                                "post_only requires a GTC limit order".to_owned(),
                            ));
                        }
                        json!({
                            "sor_limit_ioc": {
                                "base_size": quantity.to_string(),
                                "limit_price": price.to_string(),
                            }
                        })
                    }
                    TimeInForce::Fok => {
                        if order.post_only {
                            return Err(CoinbaseError::InvalidOrder(
                                "post_only requires a GTC limit order".to_owned(),
                            ));
                        }
                        json!({
                            "limit_limit_fok": {
                                "base_size": quantity.to_string(),
                                "limit_price": price.to_string(),
                            }
                        })
                    }
                }
            }
            OrderType::Market => {
                if order.limit_price.is_some() {
                    return Err(CoinbaseError::InvalidOrder(
                        "market order must not carry limit_price".to_owned(),
                    ));
                }
                if order.post_only {
                    return Err(CoinbaseError::InvalidOrder(
                        "post_only requires a limit order".to_owned(),
                    ));
                }
                match order.time_in_force {
                    TimeInForce::Ioc => json!({
                        "market_market_ioc": {"base_size": quantity.to_string()}
                    }),
                    TimeInForce::Fok => json!({
                        "market_market_fok": {"base_size": quantity.to_string()}
                    }),
                    TimeInForce::Gtc => {
                        return Err(CoinbaseError::InvalidOrder(
                            "Coinbase market orders do not support GTC".to_owned(),
                        ))
                    }
                }
            }
        };
        let body = json!({
            "client_order_id": venue_client_id,
            "product_id": native_symbol,
            "side": side,
            "order_configuration": configuration,
        });
        Ok((body, quantity))
    }

    fn submit_checked(&self, order: &OrderRequest) -> Result<OrderAck, CoinbaseError> {
        self.guard_submit()?;
        if !self.allowlist.contains(&order.symbol) {
            return Err(CoinbaseError::SymbolNotAllowed(order.symbol.clone()));
        }
        let native_symbol = to_native_symbol(&order.symbol)?;
        let venue_client_id = venue_client_order_id(&order.client_order_id)?;
        let (body, quantity) = self.order_body(order, &native_symbol, &venue_client_id)?;

        {
            let state = self.lock_state();
            if let Some(existing) = state.orders.get(&order.client_order_id) {
                if !same_order_params(&existing.request, order, quantity) {
                    return Err(CoinbaseError::InvalidOrder(
                        "client_order_id conflict with different order parameters".to_owned(),
                    ));
                }
                return Ok(OrderAck {
                    broker_order_id: existing.broker_order_id.clone(),
                    client_order_id: existing.client_order_id.clone(),
                    status: existing.status,
                });
            }
            if order.side == Side::Sell {
                let position = state
                    .positions
                    .get(&order.symbol)
                    .copied()
                    .unwrap_or(Decimal::ZERO);
                if quantity > position {
                    return Err(CoinbaseError::InvalidOrder(format!(
                        "sell quantity {quantity} exceeds open long position {position}"
                    )));
                }
            }
        }

        let result = self.rest.request(
            "POST",
            &format!("{COINBASE_API_PREFIX}/orders"),
            Some(&body),
        )?;
        let success = result
            .get("success")
            .and_then(Value::as_bool)
            .ok_or_else(|| {
                CoinbaseError::InvalidResponse("missing coinbase success flag".to_owned())
            })?;
        if !success {
            reject_error_envelope(&result)?;
            return Err(CoinbaseError::ExchangeRejected("order rejected".to_owned()));
        }
        let broker_order_id = result
            .get("success_response")
            .and_then(|value| value.get("order_id"))
            .or_else(|| result.get("order_id"))
            .and_then(Value::as_str)
            .filter(|text| !text.trim().is_empty())
            .ok_or_else(|| CoinbaseError::InvalidResponse("missing coinbase order_id".to_owned()))?
            .to_owned();

        let mut state = self.lock_state();
        if let Some(existing) = state.orders.get(&order.client_order_id) {
            if same_order_params(&existing.request, order, quantity) {
                return Ok(OrderAck {
                    broker_order_id: existing.broker_order_id.clone(),
                    client_order_id: existing.client_order_id.clone(),
                    status: existing.status,
                });
            }
            return Err(CoinbaseError::InvalidOrder(
                "client_order_id conflict with different order parameters".to_owned(),
            ));
        }
        state.orders.insert(
            order.client_order_id.clone(),
            LocalOrder {
                client_order_id: order.client_order_id.clone(),
                broker_order_id: broker_order_id.clone(),
                request: order.clone(),
                status: OrderStatus::Open,
                filled_quantity: Decimal::ZERO,
            },
        );
        state
            .by_broker
            .insert(broker_order_id.clone(), order.client_order_id.clone());
        Ok(OrderAck {
            broker_order_id,
            client_order_id: order.client_order_id.clone(),
            status: OrderStatus::Open,
        })
    }

    fn cancel_checked(&self, broker_order_id: &str) -> Result<CancelAck, BrokerError> {
        if broker_order_id.trim().is_empty() {
            return Err(BrokerError::NotFound(broker_order_id.to_owned()));
        }
        let body = json!({"order_ids": [broker_order_id]});
        let result = self
            .rest
            .request(
                "POST",
                &format!("{COINBASE_API_PREFIX}/orders/batch_cancel"),
                Some(&body),
            )
            .map_err(|err| BrokerError::Rejected(err.to_string()))?;
        let entry = result
            .get("results")
            .and_then(Value::as_array)
            .and_then(|results| results.first())
            .and_then(Value::as_object)
            .ok_or_else(|| {
                BrokerError::Rejected(
                    CoinbaseError::InvalidResponse("missing coinbase cancel result".to_owned())
                        .to_string(),
                )
            })?;
        if entry.get("success").and_then(Value::as_bool) != Some(true) {
            let reason = entry
                .get("failure_reason")
                .and_then(Value::as_str)
                .map(sanitize_venue_error)
                .unwrap_or_default();
            if reason.contains("NOT_FOUND") {
                return Err(BrokerError::NotFound(broker_order_id.to_owned()));
            }
            return Err(BrokerError::Rejected(format!(
                "coinbase cancel rejected: {reason}"
            )));
        }
        let mut state = self.lock_state();
        if let Some(client_id) = state.by_broker.get(broker_order_id).cloned() {
            if let Some(local) = state.orders.get_mut(&client_id) {
                local.status = OrderStatus::Cancelled;
            }
        }
        Ok(CancelAck {
            broker_order_id: broker_order_id.to_owned(),
            status: OrderStatus::Cancelled,
        })
    }

    fn fetch_venue_open_orders(&self) -> Result<Vec<VenueOpenOrder>, CoinbaseError> {
        let mut orders = Vec::new();
        let mut cursor: Option<String> = None;
        for _ in 0..20 {
            let path = match &cursor {
                Some(cursor) => format!(
                    "{COINBASE_API_PREFIX}/orders/historical/batch?order_status=OPEN&limit=250&cursor={}",
                    form_encode(cursor)
                ),
                None => format!(
                    "{COINBASE_API_PREFIX}/orders/historical/batch?order_status=OPEN&limit=250"
                ),
            };
            let result = self.rest.request("GET", &path, None)?;
            let object = result.as_object().ok_or_else(|| {
                CoinbaseError::InvalidResponse("open orders response is not an object".to_owned())
            })?;
            let entries = object
                .get("orders")
                .and_then(Value::as_array)
                .ok_or_else(|| {
                    CoinbaseError::InvalidResponse("missing coinbase orders array".to_owned())
                })?;
            for entry in entries {
                orders.push(parse_rest_open_order(entry)?);
            }
            let has_next = object
                .get("has_next")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if !has_next {
                return Ok(orders);
            }
            let next_cursor = object
                .get("cursor")
                .and_then(Value::as_str)
                .filter(|text| !text.trim().is_empty())
                .ok_or_else(|| {
                    CoinbaseError::InvalidResponse("coinbase pagination cursor missing".to_owned())
                })?;
            if cursor.as_deref() == Some(next_cursor) {
                return Err(CoinbaseError::InvalidResponse(
                    "coinbase pagination cursor did not advance".to_owned(),
                ));
            }
            cursor = Some(next_cursor.to_owned());
        }
        Err(CoinbaseError::InvalidResponse(
            "coinbase pagination limit exceeded".to_owned(),
        ))
    }

    fn fetch_open_orders_checked(&self) -> Result<Vec<OpenOrder>, CoinbaseError> {
        let mut orders = self.fetch_venue_open_orders()?;
        let state = self.lock_state();
        for venue_order in &mut orders {
            if let Some(client_id) = state.by_broker.get(&venue_order.order.broker_order_id) {
                venue_order.order.client_order_id = client_id.clone();
            } else if venue_order.order.client_order_id.is_empty() {
                if let Some(venue_cl) = &venue_order.venue_cl_ord_id {
                    venue_order.order.client_order_id = venue_cl.clone();
                }
            }
        }
        Ok(orders.into_iter().map(|entry| entry.order).collect())
    }

    /// Account balances keyed by currency, parsed from decimal text. Total per
    /// currency is available balance plus funds held for open orders.
    pub fn balances(&self) -> Result<BTreeMap<String, Decimal>, CoinbaseError> {
        let mut balances = BTreeMap::new();
        let mut cursor: Option<String> = None;
        for _ in 0..20 {
            let path = match &cursor {
                Some(cursor) => format!(
                    "{COINBASE_API_PREFIX}/accounts?limit=250&cursor={}",
                    form_encode(cursor)
                ),
                None => format!("{COINBASE_API_PREFIX}/accounts?limit=250"),
            };
            let result = self.rest.request("GET", &path, None)?;
            let object = result.as_object().ok_or_else(|| {
                CoinbaseError::InvalidResponse("accounts response is not an object".to_owned())
            })?;
            let accounts = object
                .get("accounts")
                .and_then(Value::as_array)
                .ok_or_else(|| {
                    CoinbaseError::InvalidResponse("missing coinbase accounts array".to_owned())
                })?;
            for account in accounts {
                let Some(map) = account.as_object() else {
                    return Err(CoinbaseError::InvalidResponse(
                        "coinbase account entry is not an object".to_owned(),
                    ));
                };
                if map.get("active").and_then(Value::as_bool) == Some(false) {
                    continue;
                }
                let currency = string_field(map, "currency")?.trim().to_ascii_uppercase();
                if currency.is_empty() {
                    return Err(CoinbaseError::InvalidResponse(
                        "coinbase account currency is empty".to_owned(),
                    ));
                }
                let available = map
                    .get("available_balance")
                    .and_then(Value::as_object)
                    .ok_or_else(|| {
                        CoinbaseError::InvalidResponse(
                            "missing coinbase available_balance".to_owned(),
                        )
                    })?;
                let available_value = parse_decimal_text(
                    available.get("value").ok_or_else(|| {
                        CoinbaseError::InvalidResponse(
                            "missing coinbase available_balance value".to_owned(),
                        )
                    })?,
                    "available_balance",
                )?;
                let hold_value = match map.get("hold") {
                    Some(Value::Object(hold)) => match hold.get("value") {
                        Some(value) => parse_decimal_text(value, "hold")?,
                        None => Decimal::ZERO,
                    },
                    Some(Value::Null) | None => Decimal::ZERO,
                    Some(_) => {
                        return Err(CoinbaseError::InvalidResponse(
                            "coinbase hold must be an object".to_owned(),
                        ))
                    }
                };
                if available_value < Decimal::ZERO || hold_value < Decimal::ZERO {
                    return Err(CoinbaseError::InvalidResponse(
                        "coinbase balance must not be negative".to_owned(),
                    ));
                }
                let total = available_value + hold_value;
                balances.insert(currency, total);
            }
            let has_next = object
                .get("has_next")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if !has_next {
                return Ok(balances);
            }
            let next_cursor = object
                .get("cursor")
                .and_then(Value::as_str)
                .filter(|text| !text.trim().is_empty())
                .ok_or_else(|| {
                    CoinbaseError::InvalidResponse("coinbase pagination cursor missing".to_owned())
                })?;
            if cursor.as_deref() == Some(next_cursor) {
                return Err(CoinbaseError::InvalidResponse(
                    "coinbase pagination cursor did not advance".to_owned(),
                ));
            }
            cursor = Some(next_cursor.to_owned());
        }
        Err(CoinbaseError::InvalidResponse(
            "coinbase pagination limit exceeded".to_owned(),
        ))
    }

    /// Long spot positions derived from non-zero venue base-asset balances.
    pub fn positions(&self) -> Result<Vec<CoinbasePosition>, CoinbaseError> {
        let balances = self.balances()?;
        Ok(balances
            .into_iter()
            .filter(|(asset, quantity)| {
                *quantity > Decimal::ZERO && matches!(asset.as_str(), "BTC" | "ETH" | "SOL")
            })
            .map(|(asset, quantity)| CoinbasePosition { asset, quantity })
            .collect())
    }

    /// Engage the kill switch: cancel all open Coinbase orders for this
    /// account, then refuse new submits. The switch is set engaged before the
    /// cancel request so a cancel-all failure still leaves submission refused.
    pub fn engage_kill_switch(&self, reason: &str) -> Result<u64, CoinbaseError> {
        let switch = KillSwitch::engage(reason).map_err(|_| {
            CoinbaseError::InvalidOrder("kill switch reason must not be empty".to_owned())
        })?;
        *self.kill_switch.lock().unwrap_or_else(|e| e.into_inner()) = switch;
        let open_orders = self.fetch_venue_open_orders()?;
        let order_ids: Vec<String> = open_orders
            .iter()
            .map(|entry| entry.order.broker_order_id.clone())
            .collect();
        let cancelled = if order_ids.is_empty() {
            0_u64
        } else {
            let body = json!({"order_ids": order_ids});
            let result = self.rest.request(
                "POST",
                &format!("{COINBASE_API_PREFIX}/orders/batch_cancel"),
                Some(&body),
            )?;
            let results = result
                .get("results")
                .and_then(Value::as_array)
                .ok_or_else(|| {
                    CoinbaseError::InvalidResponse(
                        "missing coinbase batch cancel results".to_owned(),
                    )
                })?;
            results
                .iter()
                .filter(|entry| entry.get("success").and_then(Value::as_bool) == Some(true))
                .count() as u64
        };
        let mut state = self.lock_state();
        for local in state.orders.values_mut() {
            if matches!(
                local.status,
                OrderStatus::Open | OrderStatus::PartiallyFilled | OrderStatus::Pending
            ) {
                local.status = OrderStatus::Cancelled;
            }
        }
        Ok(cancelled)
    }

    /// Record a parsed private event. Order updates advance local state and
    /// derive one decimal-text fill per new cumulative fill increment; fills
    /// are deduplicated by order id and cumulative filled size.
    pub fn apply_private_event(&self, event: &CoinbasePrivateEvent) -> Result<(), CoinbaseError> {
        match event {
            CoinbasePrivateEvent::OrderUpdate(update) => self.apply_order_update(update),
            CoinbasePrivateEvent::Subscribed { .. } | CoinbasePrivateEvent::Error(_) => Ok(()),
        }
    }

    fn apply_order_update(&self, update: &CoinbaseOrderUpdate) -> Result<(), CoinbaseError> {
        let quantity = Decimal::from_str(update.quantity.trim())
            .map_err(|_| CoinbaseError::InvalidResponse("invalid order quantity".to_owned()))?;
        let filled = Decimal::from_str(update.filled_quantity.trim())
            .map_err(|_| CoinbaseError::InvalidResponse("invalid filled quantity".to_owned()))?;
        if quantity <= Decimal::ZERO || filled < Decimal::ZERO || filled > quantity {
            return Err(CoinbaseError::InvalidResponse(
                "coinbase order fill state out of range".to_owned(),
            ));
        }
        let total_fees = Decimal::from_str(update.total_fees.trim())
            .map_err(|_| CoinbaseError::InvalidResponse("invalid total fees".to_owned()))?;
        if total_fees < Decimal::ZERO {
            return Err(CoinbaseError::InvalidResponse(
                "coinbase total fees must not be negative".to_owned(),
            ));
        }
        let fee_tier_text = self.fee_tier_text();
        let mut state = self.lock_state();
        let previous_filled = state
            .order_filled
            .get(&update.broker_order_id)
            .copied()
            .unwrap_or(Decimal::ZERO);
        let previous_fees = state
            .order_fees
            .get(&update.broker_order_id)
            .copied()
            .unwrap_or(Decimal::ZERO);

        let client_order_id = update.client_order_id.clone().or_else(|| {
            state
                .by_broker
                .get(&update.broker_order_id)
                .and_then(|client_id| state.orders.get(client_id))
                .map(|local| local.client_order_id.clone())
        });
        if let Some(client_id) = state.by_broker.get(&update.broker_order_id).cloned() {
            if let Some(local) = state.orders.get_mut(&client_id) {
                local.status = update.status;
                local.filled_quantity = filled;
            }
        } else if let Some(client_id) = update.client_order_id.clone() {
            if let Some(local) = state.orders.get_mut(&client_id) {
                local.broker_order_id = update.broker_order_id.clone();
                local.status = update.status;
                local.filled_quantity = filled;
                state
                    .by_broker
                    .insert(update.broker_order_id.clone(), client_id);
            }
        }

        if filled > previous_filled {
            let delta = filled - previous_filled;
            let fee_delta = total_fees - previous_fees;
            if fee_delta < Decimal::ZERO {
                return Err(CoinbaseError::InvalidResponse(
                    "coinbase cumulative fees decreased".to_owned(),
                ));
            }
            let price = Decimal::from_str(update.average_filled_price.trim())
                .map_err(|_| CoinbaseError::InvalidResponse("invalid fill price".to_owned()))?;
            if price <= Decimal::ZERO {
                return Err(CoinbaseError::InvalidResponse(
                    "coinbase fill price must be positive".to_owned(),
                ));
            }
            let trade_id = format!("{}:{}", update.broker_order_id, filled.normalize());
            if state.seen_trades.insert(trade_id.clone()) {
                let fill = CoinbaseFill {
                    trade_id,
                    broker_order_id: update.broker_order_id.clone(),
                    client_order_id: client_order_id.unwrap_or_default(),
                    symbol: update.symbol.clone(),
                    side: update.side,
                    quantity: delta.to_string(),
                    price: price.to_string(),
                    fee_amount: fee_delta.to_string(),
                    fee_asset: quote_asset(&update.symbol),
                    is_maker: false,
                    filled_at_utc: update.updated_at_utc.clone(),
                    fee_tier_text,
                };
                let entry = state
                    .positions
                    .entry(fill.symbol.clone())
                    .or_insert(Decimal::ZERO);
                match fill.side {
                    Side::Buy => *entry += delta,
                    Side::Sell => *entry -= delta,
                }
                state.fills.push(fill);
            }
        }
        state
            .order_filled
            .insert(update.broker_order_id.clone(), filled);
        state
            .order_fees
            .insert(update.broker_order_id.clone(), total_fees);
        Ok(())
    }

    #[must_use]
    pub fn fills(&self) -> Vec<CoinbaseFill> {
        self.lock_state().fills.clone()
    }

    #[must_use]
    pub fn position(&self, symbol: &str) -> Decimal {
        self.lock_state()
            .positions
            .get(symbol)
            .copied()
            .unwrap_or(Decimal::ZERO)
    }

    /// Reconcile venue open orders and balances against the SQLite ledger.
    ///
    /// A venue open order matching a ledger open order by `client_order_id` or
    /// broker order id is adopted once into the idempotency index. Any
    /// unexplained balance or order difference engages the kill switch
    /// (cancel-all) and sends no corrective order.
    pub fn reconcile_against_ledger(
        &self,
        ledger: &PaperLedger,
        account_id: &str,
    ) -> Result<ReconciliationReport, CoinbaseError> {
        let venue_orders = self.fetch_venue_open_orders()?;
        let venue_balances = self.balances()?;
        let recovered = ledger
            .recover()
            .map_err(|_| CoinbaseError::LedgerUnreadable)?;
        let mut ledger_balances = ledger
            .balances_for_account(account_id)
            .map_err(|_| CoinbaseError::LedgerUnreadable)?;
        if let Some((_, cash)) = recovered.accounts.iter().find(|(id, _)| id == account_id) {
            ledger_balances.entry("GBP".to_owned()).or_insert(*cash);
        }
        for (acct, symbol, quantity) in &recovered.positions {
            if acct != account_id {
                continue;
            }
            if let Some(base) = symbol.split('/').next() {
                ledger_balances.entry(base.to_owned()).or_insert(*quantity);
            }
        }

        let mut balance_keys: BTreeSet<String> = ledger_balances.keys().cloned().collect();
        balance_keys.extend(venue_balances.keys().cloned());
        for asset in balance_keys {
            let expected = ledger_balances
                .get(&asset)
                .copied()
                .unwrap_or(Decimal::ZERO);
            let actual = venue_balances.get(&asset).copied().unwrap_or(Decimal::ZERO);
            if expected != actual {
                self.engage_on_mismatch("balance mismatch");
                return Err(CoinbaseError::ReconciliationMismatch(format!(
                    "balance mismatch for {asset}"
                )));
            }
        }

        let ledger_orders: Vec<_> = recovered
            .open_orders
            .iter()
            .filter(|order| order.account_id == account_id)
            .collect();
        let mut matched_ledger = BTreeSet::new();
        let mut matches = Vec::new();
        for venue_order in &venue_orders {
            let venue_cl = venue_order.venue_cl_ord_id.clone().unwrap_or_default();
            let found = ledger_orders.iter().enumerate().find(|(_, lo)| {
                lo.broker_order_id == venue_order.order.broker_order_id
                    || venue_client_order_id(&lo.client_order_id)
                        .map(|id| id == venue_cl)
                        .unwrap_or(false)
            });
            let Some((index, ledger_order)) = found else {
                self.engage_on_mismatch("unexplained venue order");
                return Err(CoinbaseError::ReconciliationMismatch(
                    "unexplained venue open order".to_owned(),
                ));
            };
            if !matched_ledger.insert(index) {
                self.engage_on_mismatch("duplicate venue order match");
                return Err(CoinbaseError::ReconciliationMismatch(
                    "venue order matched more than one ledger order".to_owned(),
                ));
            }
            let mismatch = ledger_order.symbol != venue_order.order.symbol
                || ledger_order.side != venue_order.order.side
                || ledger_order.order_type != venue_order.order.order_type
                || ledger_order.quantity != venue_order.order.quantity
                || ledger_order.filled_quantity != venue_order.order.filled_quantity
                || ledger_order.limit_price != venue_order.order.limit_price;
            if mismatch {
                self.engage_on_mismatch("order parameter mismatch");
                return Err(CoinbaseError::ReconciliationMismatch(format!(
                    "order mismatch for {}",
                    ledger_order.client_order_id
                )));
            }
            matches.push((ledger_order, venue_order));
        }
        if matched_ledger.len() != ledger_orders.len() {
            self.engage_on_mismatch("ledger order missing on venue");
            return Err(CoinbaseError::ReconciliationMismatch(
                "ledger open order missing on venue".to_owned(),
            ));
        }

        let mut report = ReconciliationReport {
            adopted_orders: Vec::new(),
            matched_balances: venue_balances,
        };
        let mut state = self.lock_state();
        for (ledger_order, venue_order) in matches {
            if state.orders.contains_key(&ledger_order.client_order_id) {
                continue;
            }
            let request = OrderRequest {
                client_order_id: ledger_order.client_order_id.clone(),
                symbol: ledger_order.symbol.clone(),
                side: ledger_order.side,
                order_type: ledger_order.order_type,
                time_in_force: ledger_order.time_in_force,
                quantity: ledger_order.quantity.to_string(),
                limit_price: ledger_order.limit_price,
                post_only: ledger_order.post_only,
                created_at_utc: Some(ledger_order.created_at_utc),
            };
            state.orders.insert(
                ledger_order.client_order_id.clone(),
                LocalOrder {
                    client_order_id: ledger_order.client_order_id.clone(),
                    broker_order_id: venue_order.order.broker_order_id.clone(),
                    request,
                    status: venue_order.order.status,
                    filled_quantity: venue_order.order.filled_quantity,
                },
            );
            state.by_broker.insert(
                venue_order.order.broker_order_id.clone(),
                ledger_order.client_order_id.clone(),
            );
            report.adopted_orders.push(venue_order.order.clone());
        }
        for (acct, symbol, quantity) in recovered.positions {
            if acct == account_id {
                state.positions.insert(symbol, quantity);
            }
        }
        Ok(report)
    }

    fn engage_on_mismatch(&self, reason: &str) {
        if let Err(err) = self.engage_kill_switch(reason) {
            tracing::warn!(
                venue = "coinbase_advanced",
                code = "cancel_all_failed",
                error = %err,
                "coinbase reconciliation mismatch cancel-all failed"
            );
        }
    }
}

fn quote_asset(symbol: &str) -> String {
    symbol.split('/').nth(1).unwrap_or("USD").to_owned()
}

fn form_encode(raw: &str) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(raw.len());
    for byte in raw.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(char::from(byte));
            }
            other => {
                let _ = write!(out, "%{other:02X}");
            }
        }
    }
    out
}

fn same_order_params(
    existing: &OrderRequest,
    incoming: &OrderRequest,
    incoming_qty: Decimal,
) -> bool {
    let existing_qty = Decimal::from_str(existing.quantity.trim()).unwrap_or(Decimal::ZERO);
    existing.symbol == incoming.symbol
        && existing.side == incoming.side
        && existing.order_type == incoming.order_type
        && existing.time_in_force == incoming.time_in_force
        && existing_qty == incoming_qty
        && existing.limit_price == incoming.limit_price
        && existing.post_only == incoming.post_only
}

fn parse_rest_open_order(value: &Value) -> Result<VenueOpenOrder, CoinbaseError> {
    let (update, venue_cl_ord_id) = parse_order_value(value, None, None)?;
    let quantity = Decimal::from_str(update.quantity.trim())
        .map_err(|_| CoinbaseError::InvalidResponse("invalid coinbase quantity".to_owned()))?;
    let filled_quantity = Decimal::from_str(update.filled_quantity.trim())
        .map_err(|_| CoinbaseError::InvalidResponse("invalid coinbase filled size".to_owned()))?;
    let limit_price = match &update.limit_price {
        Some(text) => Some(
            Decimal::from_str(text)
                .map_err(|_| CoinbaseError::InvalidResponse("invalid coinbase price".to_owned()))?,
        ),
        None => None,
    };
    let order = OpenOrder {
        broker_order_id: update.broker_order_id.clone(),
        client_order_id: venue_cl_ord_id.clone().unwrap_or_default(),
        symbol: update.symbol.clone(),
        side: update.side,
        order_type: update.order_type,
        quantity,
        filled_quantity,
        limit_price,
        status: update.status,
    };
    Ok(VenueOpenOrder {
        order,
        venue_cl_ord_id,
    })
}

impl<T: CoinbaseRestTransport> Broker for CoinbaseExecutionBroker<T> {
    fn name(&self) -> &'static str {
        COINBASE_BROKER_NAME
    }

    fn submit(&self, order: &OrderRequest) -> Result<OrderAck, BrokerError> {
        self.submit_checked(order)
            .map_err(|err| BrokerError::Rejected(err.to_string()))
    }

    fn cancel(&self, broker_order_id: &str) -> Result<CancelAck, BrokerError> {
        self.cancel_checked(broker_order_id)
    }

    fn open_orders(&self) -> Result<Vec<OpenOrder>, BrokerError> {
        self.fetch_open_orders_checked()
            .map_err(|err| BrokerError::Rejected(err.to_string()))
    }
}
