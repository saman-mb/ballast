//! Kraken live execution adapter behind the #29 credential boundary.
//!
//! This module implements the private Kraken spot REST order-routing surface
//! and the authenticated WebSocket token flow. It is constructed only from a
//! [`LiveAuthorization`] produced by the live preflight, starts with the kill
//! switch engaged, and keeps [`crate::config::enforce_scaffold_mode`] refusing
//! live routing. The adapter has no withdraw, transfer, or key-export method.
//!
//! Credentials and signatures are held in redacted wrapper types. Raw frames,
//! tokens, keys, and signatures are never logged, serialized, or written to
//! SQLite. Monetary values stay decimal text; this module contains no binary
//! floating-point conversions.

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
use hmac::{Hmac, Mac};
use rust_decimal::prelude::ToPrimitive;
use rust_decimal::Decimal;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256, Sha512};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::{mpsc, watch};
use tokio::time::Instant as TokioInstant;
use tokio_tungstenite::{connect_async, tungstenite::Message};

/// Stable broker id reported by [`Broker::name`].
pub const KRAKEN_BROKER_NAME: &str = "kraken";
/// Kraken REST base URL; private methods live under `/0/private/<method>`.
pub const KRAKEN_REST_BASE_URL: &str = "https://api.kraken.com";
/// Kraken authenticated WebSocket endpoint (private `openOrders`/`ownTrades`).
pub const KRAKEN_PRIVATE_WS_URL: &str = "wss://ws-auth.kraken.com";
/// Kraken's documented `cl_ord_id` length limit.
pub const KRAKEN_MAX_CL_ORD_ID_LEN: usize = 18;
/// Refresh the WebSocket token this long before its reported expiry.
pub const KRAKEN_TOKEN_REFRESH_MARGIN_SECS: u64 = 60;

const KRAKEN_NATIVE_PAIRS: &[(&str, &str, &str)] = &[
    // canonical, native wsname, private REST altname
    ("BTC/USD", "XBT/USD", "XBTUSD"),
    ("BTC/GBP", "XBT/GBP", "XBTGBP"),
    ("ETH/USD", "ETH/USD", "ETHUSD"),
    ("ETH/GBP", "ETH/GBP", "ETHGBP"),
    ("SOL/USD", "SOL/USD", "SOLUSD"),
];

/// Closed Kraken adapter failure set. No variant carries key material,
/// signature bytes, a WebSocket token, or a raw request/response body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KrakenError {
    InvalidSecret,
    WrongVenue { venue: LiveVenue },
    Transport(String),
    AuthenticationRejected,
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

impl fmt::Display for KrakenError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidSecret => f.write_str("kraken api secret is not valid base64"),
            Self::WrongVenue { venue } => {
                write!(f, "live authorization is for venue {venue}, not kraken")
            }
            Self::Transport(msg) => write!(f, "kraken transport error: {msg}"),
            Self::AuthenticationRejected => f.write_str("kraken authentication rejected"),
            Self::ExchangeRejected(msg) => write!(f, "kraken rejected request: {msg}"),
            Self::InvalidResponse(msg) => write!(f, "kraken response invalid: {msg}"),
            Self::SymbolNotAllowed(symbol) => {
                write!(f, "symbol not allowed on kraken: {symbol}")
            }
            Self::InvalidOrder(msg) => write!(f, "invalid kraken order: {msg}"),
            Self::KillSwitchEngaged => f.write_str("live submit refused: kill switch is engaged"),
            Self::ReconciliationMismatch(msg) => {
                write!(f, "kraken reconciliation mismatch: {msg}")
            }
            Self::WebSocket(msg) => write!(f, "kraken websocket error: {msg}"),
            Self::TokenUnavailable => f.write_str("kraken websocket token unavailable"),
            Self::LedgerUnreadable => f.write_str("ledger state unreadable for reconciliation"),
        }
    }
}

impl std::error::Error for KrakenError {}

/// Redacted API-Sign value. Debug never prints the signature.
#[derive(Clone, PartialEq, Eq)]
pub struct KrakenSignature(String);

impl KrakenSignature {
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for KrakenSignature {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("KrakenSignature([REDACTED])")
    }
}

/// Signed REST headers. Debug redacts both the API key and the signature.
#[derive(Clone)]
pub struct KrakenAuthHeaders {
    api_key: String,
    api_sign: KrakenSignature,
}

impl KrakenAuthHeaders {
    #[must_use]
    pub fn api_key(&self) -> &str {
        &self.api_key
    }

    #[must_use]
    pub fn api_sign(&self) -> &str {
        self.api_sign.as_str()
    }
}

impl fmt::Debug for KrakenAuthHeaders {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("KrakenAuthHeaders")
            .field("api_key", &"[REDACTED]")
            .field("api_sign", &"[REDACTED]")
            .finish()
    }
}

/// One signed private REST request ready for the transport. Debug redacts the
/// body (nonce and order parameters) and auth headers.
#[derive(Clone)]
pub struct SignedKrakenRequest {
    method: String,
    path: String,
    body: String,
    headers: KrakenAuthHeaders,
}

impl SignedKrakenRequest {
    #[must_use]
    pub fn method(&self) -> &str {
        &self.method
    }

    #[must_use]
    pub fn path(&self) -> &str {
        &self.path
    }

    #[must_use]
    pub fn body(&self) -> &str {
        &self.body
    }

    #[must_use]
    pub fn headers(&self) -> &KrakenAuthHeaders {
        &self.headers
    }
}

impl fmt::Debug for SignedKrakenRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SignedKrakenRequest")
            .field("method", &self.method)
            .field("path", &self.path)
            .field("body", &"[REDACTED]")
            .field("headers", &self.headers)
            .finish()
    }
}

/// Per-process strictly increasing nonce source. Clones share the counter.
#[derive(Clone)]
pub struct KrakenNonceSource {
    next: Arc<AtomicU64>,
}

impl KrakenNonceSource {
    /// Process-wide monotonic nonce source seeded from the wall clock.
    #[must_use]
    pub fn process_default() -> Self {
        static PROCESS_NONCE: OnceLock<Arc<AtomicU64>> = OnceLock::new();
        let cell = PROCESS_NONCE.get_or_init(|| {
            let seed = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_millis() as u64 * 1000)
                .unwrap_or(1)
                .max(1);
            Arc::new(AtomicU64::new(seed))
        });
        Self {
            next: Arc::clone(cell),
        }
    }

    /// Deterministic nonce source for fixtures and tests.
    #[must_use]
    pub fn starting_at(start: u64) -> Self {
        Self {
            next: Arc::new(AtomicU64::new(start)),
        }
    }

    /// Next strictly increasing nonce for this process.
    #[must_use]
    pub fn next(&self) -> u64 {
        self.next.fetch_add(1, Ordering::SeqCst)
    }
}

fn decode_secret(secret_base64: &str) -> Result<Vec<u8>, KrakenError> {
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(secret_base64.trim().as_bytes())
        .map_err(|_| KrakenError::InvalidSecret)?;
    if decoded.is_empty() {
        return Err(KrakenError::InvalidSecret);
    }
    Ok(decoded)
}

fn signature_for_secret(
    secret: &[u8],
    path: &str,
    body: &str,
) -> Result<KrakenSignature, KrakenError> {
    let mut sha = Sha256::new();
    sha.update(body.as_bytes());
    let digest = sha.finalize();
    let mut mac = Hmac::<Sha512>::new_from_slice(secret).map_err(|_| KrakenError::InvalidSecret)?;
    mac.update(path.as_bytes());
    mac.update(&digest);
    Ok(KrakenSignature(
        base64::engine::general_purpose::STANDARD.encode(mac.finalize().into_bytes()),
    ))
}

fn private_path(method: &str) -> String {
    format!("/0/private/{method}")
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

fn encode_params(params: &BTreeMap<String, String>) -> String {
    let mut encoded = String::new();
    for (index, (key, value)) in params.iter().enumerate() {
        if index > 0 {
            encoded.push('&');
        }
        encoded.push_str(&form_encode(key));
        encoded.push('=');
        encoded.push_str(&form_encode(value));
    }
    encoded
}

fn request_body(nonce: u64, encoded_params: &str) -> String {
    if encoded_params.is_empty() {
        format!("nonce={nonce}")
    } else {
        format!("nonce={nonce}&{encoded_params}")
    }
}

/// Sign a private Kraken request per the documented spot REST scheme:
/// `API-Sign = base64(HMAC-SHA512(decoded_secret, path || SHA256(nonce + params)))`.
pub fn sign_kraken_request(
    api_key: &str,
    secret_base64: &str,
    path: &str,
    nonce: u64,
    params: &BTreeMap<String, String>,
) -> Result<SignedKrakenRequest, KrakenError> {
    let secret = decode_secret(secret_base64)?;
    let encoded = encode_params(params);
    let body = request_body(nonce, &encoded);
    let api_sign = signature_for_secret(&secret, path, &body)?;
    let method = path
        .rsplit('/')
        .next()
        .filter(|part| !part.is_empty())
        .unwrap_or(path)
        .to_owned();
    Ok(SignedKrakenRequest {
        method,
        path: path.to_owned(),
        body,
        headers: KrakenAuthHeaders {
            api_key: api_key.to_owned(),
            api_sign,
        },
    })
}

/// Holds the API key, decoded secret, and nonce source for one Kraken account.
/// Debug is intentionally redacted.
#[derive(Clone)]
pub struct KrakenSigner {
    api_key: SecretString,
    decoded_secret: Vec<u8>,
    nonce: KrakenNonceSource,
}

impl KrakenSigner {
    pub fn new(credentials: &VenueCredentials) -> Result<Self, KrakenError> {
        Self::with_nonce(credentials, KrakenNonceSource::process_default())
    }

    pub fn with_nonce(
        credentials: &VenueCredentials,
        nonce: KrakenNonceSource,
    ) -> Result<Self, KrakenError> {
        let api_key = credentials.api_key().clone();
        let secret_base64 = credentials.api_secret().clone();
        let decoded_secret = decode_secret(secret_base64.expose())?;
        Ok(Self {
            api_key,
            decoded_secret,
            nonce,
        })
    }

    pub fn sign(
        &self,
        method: &str,
        params: &BTreeMap<String, String>,
    ) -> Result<SignedKrakenRequest, KrakenError> {
        let path = private_path(method);
        let encoded = encode_params(params);
        let nonce = self.nonce.next();
        let body = request_body(nonce, &encoded);
        let api_sign = signature_for_secret(&self.decoded_secret, &path, &body)?;
        Ok(SignedKrakenRequest {
            method: method.to_owned(),
            path,
            body,
            headers: KrakenAuthHeaders {
                api_key: self.api_key.expose().to_owned(),
                api_sign,
            },
        })
    }
}

impl fmt::Debug for KrakenSigner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("KrakenSigner")
            .field("api_key", &"[REDACTED]")
            .field("decoded_secret", &"[REDACTED]")
            .finish()
    }
}

/// Synchronous HTTP transport used by the broker trait. Implementations must
/// send the supplied headers/body verbatim and return parsed JSON.
pub trait KrakenRestTransport: Send + Sync + 'static {
    fn post_form(
        &self,
        path: &str,
        headers: &KrakenAuthHeaders,
        body: &str,
    ) -> Result<Value, KrakenError>;
}

/// Blocking reqwest transport for the private REST endpoints. Kept separate
/// from the transport trait so tests can substitute a mock or local server.
pub struct ReqwestKrakenTransport {
    base_url: String,
    client: reqwest::blocking::Client,
}

impl ReqwestKrakenTransport {
    pub fn new(base_url: impl Into<String>) -> Result<Self, KrakenError> {
        let client = reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(15))
            .build()
            .map_err(|_| KrakenError::Transport("http client init failed".to_owned()))?;
        Ok(Self {
            base_url: base_url.into().trim_end_matches('/').to_owned(),
            client,
        })
    }

    pub fn production() -> Result<Self, KrakenError> {
        Self::new(KRAKEN_REST_BASE_URL)
    }
}

impl KrakenRestTransport for ReqwestKrakenTransport {
    fn post_form(
        &self,
        path: &str,
        headers: &KrakenAuthHeaders,
        body: &str,
    ) -> Result<Value, KrakenError> {
        let url = format!("{}{}", self.base_url, path);
        let response = self
            .client
            .post(&url)
            .header("API-Key", headers.api_key())
            .header("API-Sign", headers.api_sign())
            .header("Content-Type", "application/x-www-form-urlencoded")
            .body(body.to_owned())
            .send()
            .map_err(|_| KrakenError::Transport("request failed".to_owned()))?;
        let status = response.status();
        if !status.is_success() {
            return Err(KrakenError::Transport(format!(
                "http status {}",
                status.as_u16()
            )));
        }
        response
            .json::<Value>()
            .map_err(|_| KrakenError::InvalidResponse("invalid json response".to_owned()))
    }
}

fn parse_envelope(raw: Value) -> Result<Value, KrakenError> {
    let Some(object) = raw.as_object() else {
        return Err(KrakenError::InvalidResponse(
            "response is not an object".to_owned(),
        ));
    };
    let errors: Vec<String> = object
        .get("error")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    if !errors.is_empty() {
        let joined = errors.join("; ");
        let lower = joined.to_ascii_lowercase();
        if lower.contains("invalid signature")
            || lower.contains("invalid key")
            || lower.contains("invalid nonce")
        {
            return Err(KrakenError::AuthenticationRejected);
        }
        return Err(KrakenError::ExchangeRejected(joined));
    }
    object
        .get("result")
        .cloned()
        .ok_or_else(|| KrakenError::InvalidResponse("missing result".to_owned()))
}

/// Private Kraken REST client. Debug never prints credentials.
pub struct KrakenPrivateRestClient<T: KrakenRestTransport> {
    signer: KrakenSigner,
    transport: T,
}

impl<T: KrakenRestTransport> KrakenPrivateRestClient<T> {
    pub fn new(credentials: &VenueCredentials, transport: T) -> Result<Self, KrakenError> {
        Ok(Self {
            signer: KrakenSigner::new(credentials)?,
            transport,
        })
    }

    pub fn with_nonce(
        credentials: &VenueCredentials,
        transport: T,
        nonce: KrakenNonceSource,
    ) -> Result<Self, KrakenError> {
        Ok(Self {
            signer: KrakenSigner::with_nonce(credentials, nonce)?,
            transport,
        })
    }

    /// Sign and POST one private method, returning the unwrapped `result`.
    pub fn request(
        &self,
        method: &str,
        params: &BTreeMap<String, String>,
    ) -> Result<Value, KrakenError> {
        let signed = self.signer.sign(method, params)?;
        let raw = self
            .transport
            .post_form(signed.path(), signed.headers(), signed.body())?;
        parse_envelope(raw)
    }

    /// Fetch the short-lived authenticated WebSocket token.
    pub fn get_websockets_token(&self) -> Result<KrakenWebSocketToken, KrakenError> {
        let result = self.request("GetWebSocketsToken", &BTreeMap::new())?;
        let object = result.as_object().ok_or_else(|| {
            KrakenError::InvalidResponse("token result is not an object".to_owned())
        })?;
        let token_raw = object
            .get("token")
            .and_then(Value::as_str)
            .ok_or(KrakenError::TokenUnavailable)?;
        let token = SecretString::new(token_raw).map_err(|_| KrakenError::TokenUnavailable)?;
        let expires = object
            .get("expires")
            .and_then(|value| {
                value
                    .as_u64()
                    .or_else(|| value.as_str().and_then(|s| s.parse::<u64>().ok()))
            })
            .ok_or(KrakenError::TokenUnavailable)?;
        Ok(KrakenWebSocketToken {
            token,
            expires_in_secs: expires,
        })
    }
}

impl<T: KrakenRestTransport> fmt::Debug for KrakenPrivateRestClient<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("KrakenPrivateRestClient")
            .field("signer", &"[REDACTED]")
            .finish()
    }
}

/// Short-lived authenticated WebSocket token. Debug is redacted and there is
/// no Display or serde implementation.
#[derive(Clone)]
pub struct KrakenWebSocketToken {
    token: SecretString,
    expires_in_secs: u64,
}

impl KrakenWebSocketToken {
    pub fn new(token: impl Into<String>, expires_in_secs: u64) -> Result<Self, KrakenError> {
        let token = SecretString::new(token).map_err(|_| KrakenError::TokenUnavailable)?;
        Ok(Self {
            token,
            expires_in_secs,
        })
    }

    #[must_use]
    pub fn expose(&self) -> &str {
        self.token.expose()
    }

    #[must_use]
    pub fn expires_in_secs(&self) -> u64 {
        self.expires_in_secs
    }
}

impl fmt::Debug for KrakenWebSocketToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("KrakenWebSocketToken")
            .field("token", &"[REDACTED]")
            .field("expires_in_secs", &self.expires_in_secs)
            .finish()
    }
}

/// Source of short-lived authenticated WebSocket tokens.
pub trait KrakenWebSocketTokenProvider: Send + Sync {
    fn fetch_websocket_token(&self) -> Result<KrakenWebSocketToken, KrakenError>;
}

impl<T: KrakenRestTransport> KrakenWebSocketTokenProvider for KrakenPrivateRestClient<T> {
    fn fetch_websocket_token(&self) -> Result<KrakenWebSocketToken, KrakenError> {
        self.get_websockets_token()
    }
}

/// Canonical `BASE/QUOTE` symbol to Kraken native `XBT`-style symbol.
pub fn to_native_symbol(symbol: &str) -> Result<String, KrakenError> {
    KRAKEN_NATIVE_PAIRS
        .iter()
        .find(|(canonical, _, _)| *canonical == symbol)
        .map(|(_, native, _)| (*native).to_owned())
        .ok_or_else(|| KrakenError::SymbolNotAllowed(symbol.to_owned()))
}

fn to_rest_pair(symbol: &str) -> Result<&'static str, KrakenError> {
    KRAKEN_NATIVE_PAIRS
        .iter()
        .find(|(canonical, _, _)| *canonical == symbol)
        .map(|(_, _, rest_pair)| *rest_pair)
        .ok_or_else(|| KrakenError::SymbolNotAllowed(symbol.to_owned()))
}

/// Kraken native or REST pair name back to canonical `BASE/QUOTE`.
pub fn from_native_symbol(native: &str) -> Result<String, KrakenError> {
    let compact = native.trim().to_ascii_uppercase().replace('/', "");
    let canonical = match compact.as_str() {
        "XBTUSD" | "XXBTZUSD" => "BTC/USD",
        "XBTGBP" | "XXBTZGBP" => "BTC/GBP",
        "ETHUSD" | "XETHZUSD" => "ETH/USD",
        "ETHGBP" | "XETHZGBP" => "ETH/GBP",
        "SOLUSD" => "SOL/USD",
        _ => return Err(KrakenError::SymbolNotAllowed(native.to_owned())),
    };
    Ok(canonical.to_owned())
}

fn normalize_kraken_asset(asset: &str) -> String {
    match asset.trim().to_ascii_uppercase().as_str() {
        "XXBT" | "XBT" => "BTC".to_owned(),
        "XETH" => "ETH".to_owned(),
        "ZUSD" => "USD".to_owned(),
        "ZGBP" => "GBP".to_owned(),
        other => other.to_owned(),
    }
}

/// Deterministic Kraken `cl_ord_id` for an engine client order id. Kraken
/// limits the field to 18 characters; longer ids hash deterministically so a
/// retry reuses the same venue client-order id.
pub fn venue_client_order_id(client_order_id: &str) -> Result<String, KrakenError> {
    use std::fmt::Write as _;
    let trimmed = client_order_id.trim();
    if trimmed.is_empty() {
        return Err(KrakenError::InvalidOrder(
            "client_order_id must not be empty".to_owned(),
        ));
    }
    if trimmed.len() <= KRAKEN_MAX_CL_ORD_ID_LEN
        && trimmed
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
    {
        return Ok(trimmed.to_owned());
    }
    let mut hasher = Sha256::new();
    hasher.update(trimmed.as_bytes());
    let digest = hasher.finalize();
    let mut out = String::from("b");
    for byte in digest.iter().take(8) {
        let _ = write!(out, "{byte:02x}");
    }
    Ok(out)
}

fn parse_decimal_text(value: &Value, field: &str) -> Result<Decimal, KrakenError> {
    let text = value.as_str().ok_or_else(|| {
        KrakenError::InvalidResponse(format!("kraken {field} must be decimal text"))
    })?;
    Decimal::from_str(text.trim())
        .map_err(|_| KrakenError::InvalidResponse(format!("invalid kraken decimal in {field}")))
}

fn decimal_text_field(map: &Map<String, Value>, field: &str) -> Result<String, KrakenError> {
    let value = map
        .get(field)
        .ok_or_else(|| KrakenError::InvalidResponse(format!("missing kraken field {field}")))?;
    Ok(parse_decimal_text(value, field)?.to_string())
}

fn string_field<'a>(map: &'a Map<String, Value>, field: &str) -> Result<&'a str, KrakenError> {
    map.get(field)
        .and_then(Value::as_str)
        .ok_or_else(|| KrakenError::InvalidResponse(format!("missing kraken field {field}")))
}

fn json_id_text(value: &Value, field: &str) -> Result<String, KrakenError> {
    if let Some(text) = value.as_str() {
        if text.trim().is_empty() {
            return Err(KrakenError::InvalidResponse(format!(
                "empty kraken field {field}"
            )));
        }
        return Ok(text.to_owned());
    }
    if let Some(number) = value.as_u64() {
        return Ok(number.to_string());
    }
    if let Some(number) = value.as_i64() {
        return Ok(number.to_string());
    }
    Err(KrakenError::InvalidResponse(format!(
        "kraken {field} must be an id"
    )))
}

fn epoch_to_rfc3339(timestamp: Decimal) -> Result<String, KrakenError> {
    let seconds = timestamp
        .trunc()
        .to_i64()
        .ok_or_else(|| KrakenError::InvalidResponse("invalid kraken timestamp".to_owned()))?;
    let fraction = timestamp - Decimal::from(seconds);
    let nanos = (fraction * Decimal::from(1_000_000_000_i64))
        .trunc()
        .to_u32()
        .unwrap_or(0);
    DateTime::<Utc>::from_timestamp(seconds, nanos)
        .map(|dt| dt.to_rfc3339())
        .ok_or_else(|| KrakenError::InvalidResponse("invalid kraken timestamp".to_owned()))
}

fn parse_kraken_time(value: &Value) -> Result<String, KrakenError> {
    if let Some(text) = value.as_str() {
        if let Ok(parsed) = DateTime::parse_from_rfc3339(text) {
            return Ok(parsed.with_timezone(&Utc).to_rfc3339());
        }
        if let Ok(dec) = Decimal::from_str(text.trim()) {
            return epoch_to_rfc3339(dec);
        }
        return Err(KrakenError::InvalidResponse(
            "invalid kraken timestamp".to_owned(),
        ));
    }
    if let Some(number) = value.as_u64() {
        return epoch_to_rfc3339(Decimal::from(number));
    }
    if let Some(number) = value.as_i64() {
        return epoch_to_rfc3339(Decimal::from(number));
    }
    if value.is_number() {
        let dec = Decimal::from_str(&value.to_string())
            .map_err(|_| KrakenError::InvalidResponse("invalid kraken timestamp".to_owned()))?;
        return epoch_to_rfc3339(dec);
    }
    Err(KrakenError::InvalidResponse(
        "invalid kraken timestamp".to_owned(),
    ))
}

/// Stop reason for the private feed parser.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KrakenPrivateEvent {
    Subscribed { channel: String },
    Unsubscribed { channel: String },
    OrderUpdate(KrakenOrderUpdate),
    Fill(KrakenFill),
    Error(String),
}

/// Order-state update from the private `openOrders` stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KrakenOrderUpdate {
    pub broker_order_id: String,
    pub client_order_id: Option<String>,
    pub symbol: String,
    pub side: Side,
    pub order_type: OrderType,
    pub status: OrderStatus,
    pub quantity: String,
    pub filled_quantity: String,
    pub limit_price: Option<String>,
}

/// Fill from the private `ownTrades` stream. Amounts are decimal text and the
/// fee tier snapshot is decimal text for the v1 feature snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KrakenFill {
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

/// Build the private subscription frames (`openOrders` and `ownTrades`) for a
/// token. The token appears only in the returned in-memory frames.
#[must_use]
pub fn private_ws_subscribe_frames(token: &KrakenWebSocketToken) -> Vec<String> {
    let token = token.expose();
    vec![
        serde_json::json!({
            "event": "subscribe",
            "subscription": {"name": "openOrders", "token": token}
        })
        .to_string(),
        serde_json::json!({
            "event": "subscribe",
            "subscription": {"name": "ownTrades", "token": token}
        })
        .to_string(),
    ]
}

/// Build unsubscribe frames used before re-subscribing with a refreshed token.
#[must_use]
pub fn private_ws_unsubscribe_frames() -> Vec<String> {
    vec![
        serde_json::json!({
            "event": "unsubscribe",
            "subscription": {"name": "openOrders"}
        })
        .to_string(),
        serde_json::json!({
            "event": "unsubscribe",
            "subscription": {"name": "ownTrades"}
        })
        .to_string(),
    ]
}

fn collect_named_objects<'a>(value: &'a Value, out: &mut Vec<(Option<String>, &'a Value)>) {
    match value {
        Value::Array(items) => {
            for item in items {
                collect_named_objects(item, out);
            }
        }
        Value::Object(map) => {
            let looks_like_trade = map.contains_key("trade_id") || map.contains_key("ordertxid");
            let looks_like_order = map.contains_key("orderid")
                || (map.contains_key("status")
                    && map.contains_key("vol")
                    && map.contains_key("descr"));
            if looks_like_trade || looks_like_order {
                out.push((None, value));
            } else {
                for (key, child) in map {
                    if child.is_object() {
                        out.push((Some(key.clone()), child));
                    } else if child.is_array() {
                        collect_named_objects(child, out);
                    }
                }
            }
        }
        _ => {}
    }
}

fn parse_trade_entry(key: Option<String>, value: &Value) -> Result<KrakenFill, KrakenError> {
    let Some(map) = value.as_object() else {
        return Err(KrakenError::InvalidResponse(
            "trade entry is not an object".to_owned(),
        ));
    };
    let trade_id = match map.get("trade_id") {
        Some(id) => json_id_text(id, "trade_id")?,
        None => {
            key.ok_or_else(|| KrakenError::InvalidResponse("missing kraken trade id".to_owned()))?
        }
    };
    let broker_order_id = string_field(map, "ordertxid")?.to_owned();
    let pair = string_field(map, "pair")?;
    let symbol = from_native_symbol(pair)
        .map_err(|_| KrakenError::InvalidResponse("unknown kraken pair in fill".to_owned()))?;
    let side = match string_field(map, "type")? {
        "buy" => Side::Buy,
        "sell" => Side::Sell,
        _ => {
            return Err(KrakenError::InvalidResponse(
                "invalid kraken fill side".to_owned(),
            ))
        }
    };
    let price = decimal_text_field(map, "price")?;
    let fee_amount = decimal_text_field(map, "fee")?;
    let quantity = decimal_text_field(map, "vol")?;
    let filled_at_utc =
        parse_kraken_time(map.get("time").ok_or_else(|| {
            KrakenError::InvalidResponse("missing kraken field time".to_owned())
        })?)?;
    let client_order_id = map
        .get("cl_ord_id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let is_maker = map.get("maker").and_then(Value::as_bool).unwrap_or(false);
    let fee_asset = symbol.split('/').nth(1).unwrap_or("USD").to_owned();
    Ok(KrakenFill {
        trade_id,
        broker_order_id,
        client_order_id,
        symbol,
        side,
        quantity,
        price,
        fee_amount,
        fee_asset,
        is_maker,
        filled_at_utc,
        fee_tier_text: String::new(),
    })
}

fn parse_side(text: &str) -> Result<Side, KrakenError> {
    match text {
        "buy" => Ok(Side::Buy),
        "sell" => Ok(Side::Sell),
        _ => Err(KrakenError::InvalidResponse(
            "invalid kraken order side".to_owned(),
        )),
    }
}

fn parse_order_type(text: &str) -> Result<OrderType, KrakenError> {
    match text {
        "limit" => Ok(OrderType::Limit),
        "market" => Ok(OrderType::Market),
        _ => Err(KrakenError::InvalidResponse(
            "unsupported kraken order type".to_owned(),
        )),
    }
}

fn parse_order_entry(key: Option<String>, value: &Value) -> Result<KrakenOrderUpdate, KrakenError> {
    let Some(map) = value.as_object() else {
        return Err(KrakenError::InvalidResponse(
            "order entry is not an object".to_owned(),
        ));
    };
    let broker_order_id = match map.get("orderid").and_then(Value::as_str) {
        Some(id) => id.to_owned(),
        None => {
            key.ok_or_else(|| KrakenError::InvalidResponse("missing kraken order id".to_owned()))?
        }
    };
    let descr = map
        .get("descr")
        .and_then(Value::as_object)
        .ok_or_else(|| KrakenError::InvalidResponse("missing kraken descr".to_owned()))?;
    let pair = string_field(descr, "pair")?;
    let symbol = from_native_symbol(pair)
        .map_err(|_| KrakenError::InvalidResponse("unknown kraken pair in order".to_owned()))?;
    let side = parse_side(string_field(descr, "type")?)?;
    let order_type = parse_order_type(string_field(descr, "ordertype")?)?;
    let quantity = decimal_text_field(map, "vol")?;
    let filled_quantity = decimal_text_field(map, "vol_exec")?;
    let qty_dec = Decimal::from_str(&quantity)
        .map_err(|_| KrakenError::InvalidResponse("invalid kraken volume".to_owned()))?;
    let filled_dec = Decimal::from_str(&filled_quantity)
        .map_err(|_| KrakenError::InvalidResponse("invalid kraken filled volume".to_owned()))?;
    let status = match string_field(map, "status")? {
        "open" => {
            if filled_dec > Decimal::ZERO && filled_dec < qty_dec {
                OrderStatus::PartiallyFilled
            } else {
                OrderStatus::Open
            }
        }
        "pending" => OrderStatus::Pending,
        "closed" => OrderStatus::Filled,
        "canceled" | "cancelled" | "expired" => OrderStatus::Cancelled,
        _ => {
            return Err(KrakenError::InvalidResponse(
                "unknown kraken order status".to_owned(),
            ))
        }
    };
    let limit_price = if order_type == OrderType::Limit {
        let price_value = descr
            .get("price")
            .or_else(|| map.get("price"))
            .ok_or_else(|| KrakenError::InvalidResponse("missing kraken limit price".to_owned()))?;
        let price = parse_decimal_text(price_value, "price")?;
        if price <= Decimal::ZERO {
            return Err(KrakenError::InvalidResponse(
                "invalid kraken limit price".to_owned(),
            ));
        }
        Some(price.to_string())
    } else {
        None
    };
    let client_order_id = map
        .get("cl_ord_id")
        .and_then(Value::as_str)
        .map(str::to_owned);
    Ok(KrakenOrderUpdate {
        broker_order_id,
        client_order_id,
        symbol,
        side,
        order_type,
        status,
        quantity,
        filled_quantity,
        limit_price,
    })
}

/// Parse one private WebSocket frame. Raw frames are never included in error
/// text so a token or account payload cannot leak through a rejection.
pub fn parse_private_ws_message(raw: &str) -> Result<Vec<KrakenPrivateEvent>, KrakenError> {
    let value: Value = serde_json::from_str(raw)
        .map_err(|_| KrakenError::InvalidResponse("invalid private ws json".to_owned()))?;
    if let Some(object) = value.as_object() {
        let event = object.get("event").and_then(Value::as_str);
        if event == Some("subscriptionStatus") {
            let channel = object
                .get("subscription")
                .and_then(Value::as_object)
                .and_then(|sub| sub.get("name"))
                .and_then(Value::as_str)
                .or_else(|| object.get("channelName").and_then(Value::as_str))
                .unwrap_or("unknown")
                .to_owned();
            return Ok(match object.get("status").and_then(Value::as_str) {
                Some("subscribed") => vec![KrakenPrivateEvent::Subscribed { channel }],
                Some("unsubscribed") => vec![KrakenPrivateEvent::Unsubscribed { channel }],
                Some("error") => {
                    vec![KrakenPrivateEvent::Error(format!(
                        "{channel} subscription error"
                    ))]
                }
                _ => {
                    return Err(KrakenError::InvalidResponse(
                        "unknown subscription status".to_owned(),
                    ))
                }
            });
        }
        if matches!(
            event,
            Some("systemStatus") | Some("pong") | Some("heartbeat")
        ) {
            return Ok(Vec::new());
        }
        return Ok(Vec::new());
    }
    let Some(items) = value.as_array() else {
        return Err(KrakenError::InvalidResponse(
            "unexpected private ws frame shape".to_owned(),
        ));
    };
    if items.len() < 2 {
        return Err(KrakenError::InvalidResponse(
            "short private ws data frame".to_owned(),
        ));
    }
    let channel = items[1]
        .as_str()
        .ok_or_else(|| KrakenError::InvalidResponse("missing private ws channel".to_owned()))?;
    let mut entries = Vec::new();
    collect_named_objects(&items[0], &mut entries);
    let mut events = Vec::new();
    match channel {
        "ownTrades" => {
            for (key, entry) in entries {
                events.push(KrakenPrivateEvent::Fill(parse_trade_entry(key, entry)?));
            }
        }
        "openOrders" => {
            for (key, entry) in entries {
                events.push(KrakenPrivateEvent::OrderUpdate(parse_order_entry(
                    key, entry,
                )?));
            }
        }
        _ => {
            return Err(KrakenError::InvalidResponse(
                "unknown private ws channel".to_owned(),
            ))
        }
    }
    Ok(events)
}

/// Authenticated private WebSocket client configuration.
#[derive(Debug, Clone)]
pub struct KrakenPrivateWsConfig {
    pub url: String,
    pub refresh_margin: Duration,
    /// Optional upper bound on token age before proactive refresh. `None`
    /// refreshes at the venue-reported expiry minus `refresh_margin`.
    pub max_token_age: Option<Duration>,
    pub reconnect: BackoffPolicy,
}

impl Default for KrakenPrivateWsConfig {
    fn default() -> Self {
        Self {
            url: KRAKEN_PRIVATE_WS_URL.to_owned(),
            refresh_margin: Duration::from_secs(KRAKEN_TOKEN_REFRESH_MARGIN_SECS),
            max_token_age: None,
            reconnect: BackoffPolicy::default(),
        }
    }
}

/// Authenticated private WebSocket client for `openOrders` and `ownTrades`.
/// The current token lives only in memory and is cleared on refresh, shutdown,
/// and disconnect; it is never logged or persisted.
#[derive(Clone)]
pub struct KrakenPrivateWsClient {
    config: KrakenPrivateWsConfig,
    token_provider: Arc<dyn KrakenWebSocketTokenProvider>,
    token: Arc<Mutex<Option<KrakenWebSocketToken>>>,
}

enum ConnectedOutcome {
    Shutdown,
    Reconnect,
}

impl KrakenPrivateWsClient {
    #[must_use]
    pub fn new(
        config: KrakenPrivateWsConfig,
        token_provider: Arc<dyn KrakenWebSocketTokenProvider>,
    ) -> Self {
        Self {
            config,
            token_provider,
            token: Arc::new(Mutex::new(None)),
        }
    }

    /// Whether a WebSocket token is currently held in memory.
    #[must_use]
    pub fn token_loaded(&self) -> bool {
        self.token
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
    }

    fn set_token(&self, token: Option<KrakenWebSocketToken>) {
        *self.token.lock().unwrap_or_else(|e| e.into_inner()) = token;
    }

    fn refresh_delay(&self, token: &KrakenWebSocketToken) -> Duration {
        if let Some(max_age) = self.config.max_token_age {
            return max_age;
        }
        let ttl = Duration::from_secs(token.expires_in_secs());
        ttl.saturating_sub(self.config.refresh_margin)
            .max(Duration::from_millis(100))
    }

    /// Run until `shutdown` fires or an unrecoverable token error occurs.
    pub async fn run(
        self,
        events: mpsc::Sender<KrakenPrivateEvent>,
        mut shutdown: watch::Receiver<bool>,
    ) -> Result<(), KrakenError> {
        let mut attempt = 0_u32;
        loop {
            if *shutdown.borrow() {
                self.set_token(None);
                return Ok(());
            }
            let token = match self.token_provider.fetch_websocket_token() {
                Ok(token) => token,
                Err(err) => {
                    self.set_token(None);
                    return Err(err);
                }
            };
            self.set_token(Some(token.clone()));
            let outcome = self.run_connected(token, &events, &mut shutdown).await;
            self.set_token(None);
            match outcome {
                ConnectedOutcome::Shutdown => return Ok(()),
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
        mut token: KrakenWebSocketToken,
        events: &mpsc::Sender<KrakenPrivateEvent>,
        shutdown: &mut watch::Receiver<bool>,
    ) -> ConnectedOutcome {
        let Ok((mut ws, _)) = connect_async(&self.config.url).await else {
            tracing::warn!(venue = "kraken", "kraken private websocket connect failed");
            return ConnectedOutcome::Reconnect;
        };
        for frame in private_ws_subscribe_frames(&token) {
            if ws.send(Message::Text(frame.into())).await.is_err() {
                return ConnectedOutcome::Reconnect;
            }
        }
        tracing::info!(
            venue = "kraken",
            channels = "openOrders,ownTrades",
            "kraken private websocket subscribed"
        );
        let mut refresh_at = TokioInstant::now() + self.refresh_delay(&token);
        loop {
            tokio::select! {
                changed = shutdown.changed() => {
                    if changed.is_err() || *shutdown.borrow() {
                        self.set_token(None);
                        let _ = ws.close(None).await;
                        tracing::info!(venue = "kraken", "kraken private websocket closed");
                        return ConnectedOutcome::Shutdown;
                    }
                }
                _ = tokio::time::sleep_until(refresh_at) => {
                    match self.token_provider.fetch_websocket_token() {
                        Ok(new_token) => {
                            self.set_token(Some(new_token.clone()));
                            for frame in private_ws_unsubscribe_frames() {
                                if ws.send(Message::Text(frame.into())).await.is_err() {
                                    return ConnectedOutcome::Reconnect;
                                }
                            }
                            for frame in private_ws_subscribe_frames(&new_token) {
                                if ws.send(Message::Text(frame.into())).await.is_err() {
                                    return ConnectedOutcome::Reconnect;
                                }
                            }
                            token = new_token;
                            refresh_at = TokioInstant::now() + self.refresh_delay(&token);
                            tracing::info!(
                                venue = "kraken",
                                channels = "openOrders,ownTrades",
                                "kraken private websocket token refreshed"
                            );
                        }
                        Err(_) => {
                            tracing::warn!(
                                venue = "kraken",
                                "kraken private websocket token refresh failed"
                            );
                            let _ = ws.close(None).await;
                            return ConnectedOutcome::Reconnect;
                        }
                    }
                }
                message = ws.next() => {
                    match message {
                        Some(Ok(Message::Text(text))) => {
                            match parse_private_ws_message(&text) {
                                Ok(parsed) => {
                                    for event in parsed {
                                        if matches!(event, KrakenPrivateEvent::Error(_)) {
                                            tracing::warn!(
                                                venue = "kraken",
                                                "kraken private websocket subscription error"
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
                                        venue = "kraken",
                                        "kraken private websocket frame rejected"
                                    );
                                }
                            }
                        }
                        Some(Ok(Message::Ping(payload))) => {
                            let _ = ws.send(Message::Pong(payload)).await;
                        }
                        Some(Ok(Message::Close(_))) | None => {
                            tracing::warn!(venue = "kraken", "kraken private websocket disconnected");
                            return ConnectedOutcome::Reconnect;
                        }
                        Some(Ok(_)) => {}
                        Some(Err(_)) => {
                            tracing::warn!(venue = "kraken", "kraken private websocket error");
                            return ConnectedOutcome::Reconnect;
                        }
                    }
                }
            }
        }
    }
}

/// Decimal-text account fee tier synced from Kraken `TradeVolume`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KrakenFeeTier {
    pub maker_bps: Decimal,
    pub taker_bps: Decimal,
    pub fee_tier_text: String,
}

/// Kraken spot asset balance derived from private `Balance`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KrakenPosition {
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
struct KrakenAccountState {
    orders: BTreeMap<String, LocalOrder>,
    by_broker: BTreeMap<String, String>,
    positions: BTreeMap<String, Decimal>,
    fills: Vec<KrakenFill>,
    seen_trades: BTreeSet<String>,
}

struct VenueOpenOrder {
    order: OpenOrder,
    venue_cl_ord_id: Option<String>,
}

/// Kraken spot execution adapter selected only after the #29 preflight.
pub struct KrakenExecutionBroker<T: KrakenRestTransport> {
    authorization: LiveAuthorization,
    rest: Arc<KrakenPrivateRestClient<T>>,
    allowlist: Allowlist,
    kill_switch: Mutex<KillSwitch>,
    fee_schedule: Mutex<VenueFeeSchedule>,
    state: Mutex<KrakenAccountState>,
}

impl<T: KrakenRestTransport> fmt::Debug for KrakenExecutionBroker<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let engaged = self
            .kill_switch
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_engaged();
        f.debug_struct("KrakenExecutionBroker")
            .field("venue", &self.authorization.venue())
            .field("kill_switch_engaged", &engaged)
            .field("credentials", &"[REDACTED]")
            .finish()
    }
}

impl<T: KrakenRestTransport> KrakenExecutionBroker<T> {
    /// Build the Kraken adapter from a passing #29 live authorization.
    pub fn new(auth: LiveAuthorization, transport: T) -> Result<Self, KrakenError> {
        Self::with_allowlist(auth, transport, Allowlist::example_liquid_crypto())
    }

    pub fn with_allowlist(
        auth: LiveAuthorization,
        transport: T,
        allowlist: Allowlist,
    ) -> Result<Self, KrakenError> {
        if auth.venue() != LiveVenue::Kraken {
            return Err(KrakenError::WrongVenue {
                venue: auth.venue(),
            });
        }
        let rest = Arc::new(KrakenPrivateRestClient::new(auth.credentials(), transport)?);
        Ok(Self {
            authorization: auth,
            rest,
            allowlist,
            kill_switch: Mutex::new(KillSwitch::engaged_by_default()),
            fee_schedule: Mutex::new(VenueFeeSchedule::default()),
            state: Mutex::new(KrakenAccountState::default()),
        })
    }

    /// Deterministic constructor used by tests to pin the nonce sequence.
    pub fn with_nonce(
        auth: LiveAuthorization,
        transport: T,
        nonce: KrakenNonceSource,
    ) -> Result<Self, KrakenError> {
        Self::with_nonce_and_allowlist(auth, transport, nonce, Allowlist::example_liquid_crypto())
    }

    pub fn with_nonce_and_allowlist(
        auth: LiveAuthorization,
        transport: T,
        nonce: KrakenNonceSource,
        allowlist: Allowlist,
    ) -> Result<Self, KrakenError> {
        if auth.venue() != LiveVenue::Kraken {
            return Err(KrakenError::WrongVenue {
                venue: auth.venue(),
            });
        }
        let rest = Arc::new(KrakenPrivateRestClient::with_nonce(
            auth.credentials(),
            transport,
            nonce,
        )?);
        Ok(Self {
            authorization: auth,
            rest,
            allowlist,
            kill_switch: Mutex::new(KillSwitch::engaged_by_default()),
            fee_schedule: Mutex::new(VenueFeeSchedule::default()),
            state: Mutex::new(KrakenAccountState::default()),
        })
    }

    #[must_use]
    pub fn rest_client(&self) -> Arc<KrakenPrivateRestClient<T>> {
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

    /// Sync the account fee tier from Kraken `TradeVolume` into the decimal
    /// fields used by fills and the v1 feature snapshot.
    pub fn sync_fee_tier(&self, symbol: &str) -> Result<KrakenFeeTier, KrakenError> {
        if !self.allowlist.contains(symbol) {
            return Err(KrakenError::SymbolNotAllowed(symbol.to_owned()));
        }
        let rest_pair = to_rest_pair(symbol)?;
        let mut params = BTreeMap::new();
        params.insert("pair".to_owned(), rest_pair.to_owned());
        let result = self.rest.request("TradeVolume", &params)?;
        let object = result.as_object().ok_or_else(|| {
            KrakenError::InvalidResponse("trade volume result is not an object".to_owned())
        })?;
        let maker_pct = parse_decimal_text(
            object.get("fee_maker").ok_or_else(|| {
                KrakenError::InvalidResponse("missing kraken fee_maker".to_owned())
            })?,
            "fee_maker",
        )?;
        let taker_pct = parse_decimal_text(
            object.get("fee_taker").ok_or_else(|| {
                KrakenError::InvalidResponse("missing kraken fee_taker".to_owned())
            })?,
            "fee_taker",
        )?;
        if maker_pct < Decimal::ZERO || taker_pct < Decimal::ZERO {
            return Err(KrakenError::InvalidResponse(
                "kraken fee tier must not be negative".to_owned(),
            ));
        }
        let maker_bps = (maker_pct * Decimal::from(100)).normalize();
        let taker_bps = (taker_pct * Decimal::from(100)).normalize();
        let mut schedule = self.fee_schedule.lock().unwrap_or_else(|e| e.into_inner());
        schedule.maker_bps = maker_bps;
        schedule.taker_bps = taker_bps;
        let fee_tier_text = schedule.fee_tier_text();
        Ok(KrakenFeeTier {
            maker_bps,
            taker_bps,
            fee_tier_text,
        })
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, KrakenAccountState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn guard_submit(&self) -> Result<(), KrakenError> {
        let switch = self.kill_switch();
        self.authorization
            .guard_submit(&switch)
            .map_err(|_| KrakenError::KillSwitchEngaged)
    }

    fn add_order_params(
        &self,
        order: &OrderRequest,
        rest_pair: &str,
        venue_client_id: &str,
    ) -> Result<(BTreeMap<String, String>, Decimal), KrakenError> {
        let qty = Decimal::from_str(order.quantity.trim())
            .map_err(|_| KrakenError::InvalidOrder("quantity must be decimal text".to_owned()))?;
        if qty <= Decimal::ZERO {
            return Err(KrakenError::InvalidOrder(
                "quantity must be positive".to_owned(),
            ));
        }
        let time_in_force = match order.time_in_force {
            TimeInForce::Gtc => "GTC",
            TimeInForce::Ioc => "IOC",
            TimeInForce::Fok => {
                return Err(KrakenError::InvalidOrder(
                    "Kraken spot API does not support FOK orders".to_owned(),
                ))
            }
        };
        let mut params = BTreeMap::new();
        params.insert("cl_ord_id".to_owned(), venue_client_id.to_owned());
        params.insert("pair".to_owned(), rest_pair.to_owned());
        params.insert(
            "type".to_owned(),
            match order.side {
                Side::Buy => "buy",
                Side::Sell => "sell",
            }
            .to_owned(),
        );
        params.insert("timeinforce".to_owned(), time_in_force.to_owned());
        params.insert("volume".to_owned(), qty.to_string());
        match order.order_type {
            OrderType::Limit => {
                let price = order.limit_price.ok_or_else(|| {
                    KrakenError::InvalidOrder("limit order requires limit_price".to_owned())
                })?;
                if price <= Decimal::ZERO {
                    return Err(KrakenError::InvalidOrder(
                        "limit_price must be positive".to_owned(),
                    ));
                }
                params.insert("ordertype".to_owned(), "limit".to_owned());
                params.insert("price".to_owned(), price.to_string());
                if order.post_only {
                    params.insert("oflags".to_owned(), "post".to_owned());
                }
            }
            OrderType::Market => {
                if order.limit_price.is_some() {
                    return Err(KrakenError::InvalidOrder(
                        "market order must not carry limit_price".to_owned(),
                    ));
                }
                if order.post_only {
                    return Err(KrakenError::InvalidOrder(
                        "post_only requires a limit order".to_owned(),
                    ));
                }
                params.insert("ordertype".to_owned(), "market".to_owned());
            }
        }
        Ok((params, qty))
    }

    fn submit_checked(&self, order: &OrderRequest) -> Result<OrderAck, KrakenError> {
        self.guard_submit()?;
        if !self.allowlist.contains(&order.symbol) {
            return Err(KrakenError::SymbolNotAllowed(order.symbol.clone()));
        }
        let rest_pair = to_rest_pair(&order.symbol)?;
        let venue_client_id = venue_client_order_id(&order.client_order_id)?;
        let (params, qty) = self.add_order_params(order, rest_pair, &venue_client_id)?;

        {
            let state = self.lock_state();
            if let Some(existing) = state.orders.get(&order.client_order_id) {
                if !same_order_params(&existing.request, order, qty) {
                    return Err(KrakenError::InvalidOrder(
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
                if qty > position {
                    return Err(KrakenError::InvalidOrder(format!(
                        "sell quantity {qty} exceeds open long position {position}"
                    )));
                }
            }
        }

        let result = self.rest.request("AddOrder", &params)?;
        let broker_order_id = result
            .get("txid")
            .and_then(Value::as_array)
            .and_then(|ids| ids.first())
            .and_then(Value::as_str)
            .ok_or_else(|| KrakenError::InvalidResponse("missing kraken AddOrder txid".to_owned()))?
            .to_owned();

        let mut state = self.lock_state();
        if let Some(existing) = state.orders.get(&order.client_order_id) {
            let same = same_order_params(&existing.request, order, qty);
            if same {
                return Ok(OrderAck {
                    broker_order_id: existing.broker_order_id.clone(),
                    client_order_id: existing.client_order_id.clone(),
                    status: existing.status,
                });
            }
            return Err(KrakenError::InvalidOrder(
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
        let mut params = BTreeMap::new();
        params.insert("txid".to_owned(), broker_order_id.to_owned());
        let result = self
            .rest
            .request("CancelOrder", &params)
            .map_err(|err| BrokerError::Rejected(err.to_string()))?;
        let count = result.get("count").and_then(Value::as_u64).unwrap_or(0);
        if count == 0 {
            return Err(BrokerError::NotFound(broker_order_id.to_owned()));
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

    fn fetch_venue_open_orders(&self) -> Result<Vec<VenueOpenOrder>, KrakenError> {
        let result = self.rest.request("OpenOrders", &BTreeMap::new())?;
        let object = result.as_object().ok_or_else(|| {
            KrakenError::InvalidResponse("open orders result is not an object".to_owned())
        })?;
        let open = object
            .get("open")
            .and_then(Value::as_object)
            .ok_or_else(|| {
                KrakenError::InvalidResponse("missing kraken open orders map".to_owned())
            })?;
        let mut orders = Vec::with_capacity(open.len());
        for (txid, value) in open {
            orders.push(parse_rest_open_order(txid, value)?);
        }
        Ok(orders)
    }

    fn fetch_open_orders_checked(&self) -> Result<Vec<OpenOrder>, KrakenError> {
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

    /// Account balances keyed by canonical asset name, parsed from decimal text.
    pub fn balances(&self) -> Result<BTreeMap<String, Decimal>, KrakenError> {
        let result = self.rest.request("Balance", &BTreeMap::new())?;
        let object = result.as_object().ok_or_else(|| {
            KrakenError::InvalidResponse("balance result is not an object".to_owned())
        })?;
        let mut balances = BTreeMap::new();
        for (asset, value) in object {
            let amount = parse_decimal_text(value, "balance")?;
            balances.insert(normalize_kraken_asset(asset), amount);
        }
        Ok(balances)
    }

    /// Long spot positions derived from non-zero venue base-asset balances.
    pub fn positions(&self) -> Result<Vec<KrakenPosition>, KrakenError> {
        let balances = self.balances()?;
        Ok(balances
            .into_iter()
            .filter(|(asset, quantity)| {
                *quantity > Decimal::ZERO && matches!(asset.as_str(), "BTC" | "ETH" | "SOL")
            })
            .map(|(asset, quantity)| KrakenPosition { asset, quantity })
            .collect())
    }

    /// Engage the kill switch: cancel all open Kraken orders, then refuse new
    /// submits. The switch is set engaged before the cancel request so a
    /// cancel-all failure still leaves submission refused.
    pub fn engage_kill_switch(&self, reason: &str) -> Result<u64, KrakenError> {
        let switch = KillSwitch::engage(reason).map_err(|_| {
            KrakenError::InvalidOrder("kill switch reason must not be empty".to_owned())
        })?;
        *self.kill_switch.lock().unwrap_or_else(|e| e.into_inner()) = switch;
        let result = self.rest.request("CancelAll", &BTreeMap::new())?;
        let count = result.get("count").and_then(Value::as_u64).unwrap_or(0);
        let mut state = self.lock_state();
        for local in state.orders.values_mut() {
            if matches!(
                local.status,
                OrderStatus::Open | OrderStatus::PartiallyFilled | OrderStatus::Pending
            ) {
                local.status = OrderStatus::Cancelled;
            }
        }
        Ok(count)
    }

    /// Record a parsed private event. Fills are deduplicated by trade id and
    /// carry decimal-text quantities and the current fee-tier text snapshot.
    pub fn apply_private_event(&self, event: &KrakenPrivateEvent) -> Result<(), KrakenError> {
        match event {
            KrakenPrivateEvent::Fill(fill) => self.record_fill(fill.clone()),
            KrakenPrivateEvent::OrderUpdate(update) => {
                let mut state = self.lock_state();
                if let Some(client_id) = state.by_broker.get(&update.broker_order_id).cloned() {
                    if let Some(local) = state.orders.get_mut(&client_id) {
                        local.status = update.status;
                    }
                } else if let Some(client_id) = update.client_order_id.clone() {
                    if let Some(local) = state.orders.get_mut(&client_id) {
                        local.broker_order_id = update.broker_order_id.clone();
                        local.status = update.status;
                        state
                            .by_broker
                            .insert(update.broker_order_id.clone(), client_id);
                    }
                }
                Ok(())
            }
            KrakenPrivateEvent::Subscribed { .. }
            | KrakenPrivateEvent::Unsubscribed { .. }
            | KrakenPrivateEvent::Error(_) => Ok(()),
        }
    }

    fn record_fill(&self, mut fill: KrakenFill) -> Result<(), KrakenError> {
        let qty = Decimal::from_str(fill.quantity.trim())
            .map_err(|_| KrakenError::InvalidResponse("invalid fill quantity".to_owned()))?;
        if qty <= Decimal::ZERO {
            return Err(KrakenError::InvalidResponse(
                "fill quantity must be positive".to_owned(),
            ));
        }
        let fee_tier_text = self.fee_tier_text();
        let mut state = self.lock_state();
        if !state.seen_trades.insert(fill.trade_id.clone()) {
            return Ok(());
        }
        if fill.fee_tier_text.is_empty() {
            fill.fee_tier_text = fee_tier_text;
        }
        let entry = state
            .positions
            .entry(fill.symbol.clone())
            .or_insert(Decimal::ZERO);
        match fill.side {
            Side::Buy => *entry += qty,
            Side::Sell => *entry -= qty,
        }
        let order_key = state.by_broker.get(&fill.broker_order_id).cloned();
        if let Some(client_id) = order_key {
            if let Some(local) = state.orders.get_mut(&client_id) {
                local.filled_quantity += qty;
                let ordered = Decimal::from_str(local.request.quantity.trim()).unwrap_or(qty);
                local.status = if local.filled_quantity >= ordered {
                    OrderStatus::Filled
                } else {
                    OrderStatus::PartiallyFilled
                };
            }
        }
        state.fills.push(fill);
        Ok(())
    }

    #[must_use]
    pub fn fills(&self) -> Vec<KrakenFill> {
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
    /// A venue open order matching a ledger open order by `cl_ord_id` or
    /// broker order id is adopted once into the idempotency index. Any
    /// unexplained balance or order difference engages the kill switch
    /// (cancel-all) and sends no corrective order.
    pub fn reconcile_against_ledger(
        &self,
        ledger: &PaperLedger,
        account_id: &str,
    ) -> Result<ReconciliationReport, KrakenError> {
        let venue_orders = self.fetch_venue_open_orders()?;
        let venue_balances = self.balances()?;
        let recovered = ledger
            .recover()
            .map_err(|_| KrakenError::LedgerUnreadable)?;
        let mut ledger_balances = ledger
            .balances_for_account(account_id)
            .map_err(|_| KrakenError::LedgerUnreadable)?;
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
                return Err(KrakenError::ReconciliationMismatch(format!(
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
                return Err(KrakenError::ReconciliationMismatch(
                    "unexplained venue open order".to_owned(),
                ));
            };
            if !matched_ledger.insert(index) {
                self.engage_on_mismatch("duplicate venue order match");
                return Err(KrakenError::ReconciliationMismatch(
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
                return Err(KrakenError::ReconciliationMismatch(format!(
                    "order mismatch for {}",
                    ledger_order.client_order_id
                )));
            }
            matches.push((ledger_order, venue_order));
        }
        if matched_ledger.len() != ledger_orders.len() {
            self.engage_on_mismatch("ledger order missing on venue");
            return Err(KrakenError::ReconciliationMismatch(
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
                venue = "kraken",
                code = "cancel_all_failed",
                error = %err,
                "kraken reconciliation mismatch cancel-all failed"
            );
        }
    }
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

fn parse_rest_open_order(txid: &str, value: &Value) -> Result<VenueOpenOrder, KrakenError> {
    let Some(map) = value.as_object() else {
        return Err(KrakenError::InvalidResponse(
            "open order entry is not an object".to_owned(),
        ));
    };
    let descr = map
        .get("descr")
        .and_then(Value::as_object)
        .ok_or_else(|| KrakenError::InvalidResponse("missing kraken descr".to_owned()))?;
    let pair = string_field(descr, "pair")?;
    let symbol = from_native_symbol(pair)
        .map_err(|_| KrakenError::InvalidResponse("unknown kraken pair in order".to_owned()))?;
    let side = parse_side(string_field(descr, "type")?)?;
    let order_type = parse_order_type(string_field(descr, "ordertype")?)?;
    let quantity = parse_decimal_text(
        map.get("vol")
            .ok_or_else(|| KrakenError::InvalidResponse("missing kraken field vol".to_owned()))?,
        "vol",
    )?;
    let filled_quantity = parse_decimal_text(
        map.get("vol_exec").ok_or_else(|| {
            KrakenError::InvalidResponse("missing kraken field vol_exec".to_owned())
        })?,
        "vol_exec",
    )?;
    let status = match string_field(map, "status")? {
        "open" => {
            if filled_quantity > Decimal::ZERO && filled_quantity < quantity {
                OrderStatus::PartiallyFilled
            } else {
                OrderStatus::Open
            }
        }
        "pending" => OrderStatus::Pending,
        "closed" => OrderStatus::Filled,
        "canceled" | "cancelled" | "expired" => OrderStatus::Cancelled,
        _ => {
            return Err(KrakenError::InvalidResponse(
                "unknown kraken order status".to_owned(),
            ))
        }
    };
    let limit_price = if order_type == OrderType::Limit {
        let price_value = descr
            .get("price")
            .or_else(|| map.get("price"))
            .ok_or_else(|| KrakenError::InvalidResponse("missing kraken limit price".to_owned()))?;
        let price = parse_decimal_text(price_value, "price")?;
        if price <= Decimal::ZERO {
            return Err(KrakenError::InvalidResponse(
                "invalid kraken limit price".to_owned(),
            ));
        }
        Some(price)
    } else {
        None
    };
    let venue_cl_ord_id = map
        .get("cl_ord_id")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let order = OpenOrder {
        broker_order_id: txid.to_owned(),
        client_order_id: venue_cl_ord_id.clone().unwrap_or_default(),
        symbol,
        side,
        order_type,
        quantity,
        filled_quantity,
        limit_price,
        status,
    };
    Ok(VenueOpenOrder {
        order,
        venue_cl_ord_id,
    })
}

impl<T: KrakenRestTransport> Broker for KrakenExecutionBroker<T> {
    fn name(&self) -> &'static str {
        KRAKEN_BROKER_NAME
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
