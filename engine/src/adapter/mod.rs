//! Public market-data adapter contracts and registry.
//!
//! Adapters are strictly public market-data only. They have no credential,
//! API key, or order-routing parameters.

pub mod binance;
pub mod coinbase;
pub(crate) mod integrity;
pub use integrity::MarketIntegrity;
pub mod kraken;
pub mod mock;

use crate::domain::{CandleInterval, InstrumentMeta, MarketEvent, Symbol};
use crate::signal::Venue;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

/// Quote-asset policy advertised by a market-data adapter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QuotePolicy {
    GbpAndUsd,
    UsdtOnly,
    Any,
}

/// Static capabilities of a [`MarketDataAdapter`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Capabilities {
    pub has_gbp_pairs: bool,
    pub quote_policy: QuotePolicy,
    pub supports_l2_checksum: bool,
    pub supports_rest_backfill: bool,
    pub max_candles_per_request: usize,
    pub max_outbound_msgs_per_sec: u32,
}

/// Normalized adapter error taxonomy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AdapterError {
    Transient(String),
    Reconnect(String),
    RateLimited {
        retry_after: Option<Duration>,
        detail: String,
    },
    Fatal(String),
    Desync(String),
    Unsupported(String),
}

impl fmt::Display for AdapterError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Transient(msg) => write!(f, "transient adapter error: {msg}"),
            Self::Reconnect(msg) => write!(f, "reconnect requested: {msg}"),
            Self::RateLimited {
                retry_after,
                detail,
            } => write!(f, "rate limited (retry_after={retry_after:?}): {detail}"),
            Self::Fatal(msg) => write!(f, "fatal adapter error: {msg}"),
            Self::Desync(msg) => write!(f, "book/stream desync: {msg}"),
            Self::Unsupported(msg) => write!(f, "unsupported: {msg}"),
        }
    }
}

impl std::error::Error for AdapterError {}

/// Public market-data adapter contract.
///
/// Implementations must never accept or store exchange credentials.
pub trait MarketDataAdapter: Send + Sync {
    fn name(&self) -> &'static str;

    fn venue(&self) -> Venue;

    fn capabilities(&self) -> Capabilities;

    fn ws_url(&self) -> &'static str;

    fn to_native_symbol(&self, symbol: &Symbol) -> Result<String, AdapterError>;

    #[allow(clippy::wrong_self_convention)]
    fn from_native_symbol(&self, native: &str) -> Result<Symbol, AdapterError>;

    fn subscribe_messages(
        &self,
        symbols: &[Symbol],
        intervals: &[CandleInterval],
    ) -> Result<Vec<String>, AdapterError>;

    /// Clear per-connection state before reseeding and subscribing.
    fn reset_session(&self) {}

    fn parse_ws_message(&self, raw: &str) -> Result<Vec<MarketEvent>, AdapterError>;

    /// The socket stamps a frame before parsing or enqueueing any of its rows.
    fn parse_ws_message_at(
        &self,
        raw: &str,
        _received: chrono::DateTime<chrono::Utc>,
    ) -> Result<Vec<MarketEvent>, AdapterError> {
        self.parse_ws_message(raw)
    }

    fn parse_instrument_meta(&self, raw_json: &str) -> Result<Vec<InstrumentMeta>, AdapterError>;

    /// Venue-shaped default instrument filter metadata for `symbol` when live
    /// exchange metadata is unavailable. Venues override this with the filter
    /// shapes they publish (`LOT_SIZE`/`MIN_NOTIONAL`, `ordermin`/`costmin`).
    fn default_instrument_meta(&self, symbol: &Symbol) -> Result<InstrumentMeta, AdapterError> {
        Ok(InstrumentMeta {
            symbol: symbol.clone(),
            order_min: Decimal::new(1, 4),
            cost_min: Decimal::ONE,
            tick_decimals: 2,
            lot_decimals: 6,
        })
    }
}

pub type AdapterFactory = Arc<dyn Fn() -> Box<dyn MarketDataAdapter> + Send + Sync>;

/// Registry factory for constructing [`MarketDataAdapter`] instances by name.
#[derive(Default)]
pub struct AdapterRegistry {
    factories: BTreeMap<String, AdapterFactory>,
}

impl AdapterRegistry {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Build a registry pre-populated with all built-in public adapters.
    #[must_use]
    pub fn with_builtin() -> Self {
        let mut reg = Self::new();
        reg.register(
            "mock",
            Arc::new(|| Box::new(mock::FixtureMockAdapter::new())),
        );
        reg.register(
            "kraken",
            Arc::new(|| Box::new(kraken::KrakenAdapter::default())),
        );
        reg.register(
            "coinbase_advanced",
            Arc::new(|| Box::new(coinbase::CoinbaseAdapter::new())),
        );
        reg.register(
            "binance",
            Arc::new(|| Box::new(binance::BinanceAdapter::new())),
        );
        reg
    }

    pub fn register(&mut self, name: impl Into<String>, factory: AdapterFactory) {
        self.factories.insert(name.into(), factory);
    }

    #[must_use]
    pub fn create(&self, name: &str) -> Option<Box<dyn MarketDataAdapter>> {
        self.factories.get(name).map(|f| f())
    }

    #[must_use]
    pub fn registered_names(&self) -> Vec<&str> {
        self.factories.keys().map(String::as_str).collect()
    }
}
