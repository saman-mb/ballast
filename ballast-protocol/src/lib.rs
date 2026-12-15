//! One authenticated request and response per IPv4 loopback connection.
//! A big-endian u32 length precedes HMAC-SHA256 || UTF-8 JSON. The descriptor
//! secret never crosses the socket. Each direction has a separate MAC domain.
#![forbid(unsafe_code)]
use hmac::{Hmac, Mac};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::Value;
use sha2::Sha256;

pub const VERSION: u32 = 1;
pub const SESSION_FILE: &str = "session.json";
pub const MAX_REQUEST: usize = 8 * 1024;
pub const MAX_RESPONSE: usize = 16 * 1024 * 1024;
pub const REQUEST: &[u8] = b"ballast/v1/request";
pub const RESPONSE: &[u8] = b"ballast/v1/response";

/// Private to this OS user. Never log or include the descriptor in a snapshot.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Session {
    pub version: u32,
    pub session_id: String,
    pub secret: String,
    pub port: u16,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Command {
    Halt {
        reason: String,
    },
    Clear {
        reason: String,
    },
    SetStrategy {
        account: String,
        strategy: String,
    },
    SetAutonomy {
        enabled: bool,
    },
    #[serde(deserialize_with = "empty_operation")]
    Shutdown,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Operation {
    #[serde(deserialize_with = "empty_operation")]
    Snapshot,
    Candles {
        symbol: String,
        interval: String,
    },
    Control {
        expected_revision: u64,
        command: Command,
    },
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    pub version: u32,
    pub session_id: String,
    pub nonce: String,
    pub operation: Operation,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionMode {
    Paper,
}

/// Stable top-level sections. Individual rows retain their source schema,
/// including decimal strings, without linking the UI to the engine.
#[derive(Serialize, Deserialize)]
pub struct Snapshot {
    pub session_id: String,
    pub revision: u64,
    pub mode: SessionMode,
    pub health: Value,
    pub telemetry: Value,
    pub weekly: Value,
    pub autonomy_enabled: bool,
    pub accounts: Vec<Value>,
    pub positions: Vec<Value>,
    pub orders: Vec<Value>,
    pub trades: Vec<Value>,
    pub equity: Vec<Value>,
    pub portfolio_equity: Vec<Value>,
    pub risk: Vec<Value>,
    pub rejections: Vec<Value>,
    pub signals: Vec<Value>,
    pub strategy_changes: Vec<Value>,
    pub audit: Vec<Value>,
    pub daily_stats: Vec<Value>,
    pub decisions: Vec<Value>,
}

#[derive(Serialize, Deserialize)]
pub struct CandleSeries {
    pub symbol: String,
    pub interval: String,
    pub candles: Vec<Value>,
}

#[derive(Serialize, Deserialize)]
#[serde(
    tag = "type",
    content = "data",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum Payload {
    Snapshot(Box<Snapshot>),
    Candles(CandleSeries),
    Ack(String),
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Response {
    pub version: u32,
    pub session_id: String,
    pub nonce: String,
    pub revision: u64,
    pub result: Result<Payload, String>,
}

// Serde skips unknown fields on internally tagged unit variants.
fn empty_operation<'de, D: serde::Deserializer<'de>>(input: D) -> Result<(), D::Error> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Empty {}
    Empty::deserialize(input).map(drop)
}

fn authenticator(key: &[u8], domain: &[u8], body: &[u8]) -> Hmac<Sha256> {
    let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("HMAC accepts any key size");
    mac.update(domain);
    mac.update(body);
    mac
}

pub fn encode(key: &[u8], domain: &[u8], message: &impl Serialize) -> Result<Vec<u8>, String> {
    let body = serde_json::to_vec(message).map_err(|_| "cannot encode desktop message")?;
    let tag = authenticator(key, domain, &body).finalize().into_bytes();
    Ok([&tag[..], &body].concat())
}

pub fn decode<T: DeserializeOwned>(key: &[u8], domain: &[u8], frame: &[u8]) -> Result<T, String> {
    let (tag, body) = frame.split_at_checked(32).ok_or("short desktop frame")?;
    authenticator(key, domain, body)
        .verify_slice(tag)
        .map_err(|_| "desktop authentication failed")?;
    serde_json::from_slice(body).map_err(|_| "invalid desktop message".into())
}

#[cfg(test)]
mod tests;
