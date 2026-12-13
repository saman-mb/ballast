//! Fixed-point domain types for market data, instruments, and orders.
//!
//! No binary floating-point types (`f32` or `f64`) are permitted in domain
//! prices, sizes, quantities, notionals, or fees.

use chrono::{DateTime, Utc};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use std::fmt;
use std::str::FromStr;

/// Canonical `BASE/QUOTE` spot symbol.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Symbol {
    raw: String,
    base_len: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SymbolError {
    InvalidFormat,
}

impl fmt::Display for SymbolError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("symbol must match ^[A-Z0-9]{1,12}/[A-Z0-9]{1,12}$")
    }
}

impl std::error::Error for SymbolError {}

impl Symbol {
    pub fn parse(raw: &str) -> Result<Self, SymbolError> {
        let Some((base, quote)) = raw.split_once('/') else {
            return Err(SymbolError::InvalidFormat);
        };
        if !is_valid_asset(base) || !is_valid_asset(quote) || quote.contains('/') {
            return Err(SymbolError::InvalidFormat);
        }
        Ok(Self {
            raw: raw.to_owned(),
            base_len: base.len(),
        })
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.raw
    }

    #[must_use]
    pub fn base(&self) -> &str {
        &self.raw[..self.base_len]
    }

    #[must_use]
    pub fn quote(&self) -> &str {
        &self.raw[self.base_len + 1..]
    }
}

impl fmt::Display for Symbol {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.raw)
    }
}

impl FromStr for Symbol {
    type Err = SymbolError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

impl TryFrom<String> for Symbol {
    type Error = SymbolError;
    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::parse(&value)
    }
}

impl From<Symbol> for String {
    fn from(value: Symbol) -> Self {
        value.raw
    }
}

fn is_valid_asset(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 12
        && s.bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
}

pub type UtcTimestamp = DateTime<Utc>;

/// Supported candle intervals.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CandleInterval {
    M1,
    M5,
    M15,
    H1,
    H4,
    D1,
}

impl CandleInterval {
    #[must_use]
    pub const fn seconds(self) -> i64 {
        match self {
            Self::M1 => 60,
            Self::M5 => 300,
            Self::M15 => 900,
            Self::H1 => 3600,
            Self::H4 => 14_400,
            Self::D1 => 86_400,
        }
    }
}

/// Static instrument precision and minimum order rules from an exchange.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstrumentMeta {
    pub symbol: Symbol,
    pub order_min: Decimal,
    pub cost_min: Decimal,
    pub tick_decimals: u32,
    pub lot_decimals: u32,
}

/// One price level in an L2 order book.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BookLevel {
    pub price: Decimal,
    pub quantity: Decimal,
}

/// Feed health state surfaced by transport and adapters.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FeedStatus {
    Connected,
    Reconnecting,
    Stale,
    Disconnected,
}

/// Normalized public market-data event emitted by every [`crate::adapter::MarketDataAdapter`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "event_type", rename_all = "snake_case")]
pub enum MarketEvent {
    Tick {
        symbol: Symbol,
        timestamp: UtcTimestamp,
        bid: Decimal,
        ask: Decimal,
        last: Decimal,
    },
    Trade {
        symbol: Symbol,
        timestamp: UtcTimestamp,
        price: Decimal,
        quantity: Decimal,
        is_buyer_maker: bool,
    },
    Candle {
        symbol: Symbol,
        interval: CandleInterval,
        open_time: UtcTimestamp,
        close_time: UtcTimestamp,
        open: Decimal,
        high: Decimal,
        low: Decimal,
        close: Decimal,
        volume: Decimal,
        closed: bool,
    },
    BookSnapshot {
        symbol: Symbol,
        timestamp: UtcTimestamp,
        bids: Vec<BookLevel>,
        asks: Vec<BookLevel>,
        sequence: u64,
    },
    BookDelta {
        symbol: Symbol,
        timestamp: UtcTimestamp,
        bids: Vec<BookLevel>,
        asks: Vec<BookLevel>,
        sequence: u64,
    },
    Heartbeat {
        timestamp: UtcTimestamp,
    },
    Status {
        timestamp: UtcTimestamp,
        status: FeedStatus,
        detail: String,
    },
}
