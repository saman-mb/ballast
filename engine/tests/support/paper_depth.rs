use ballast_engine::{BookLevel, MarketEvent, Symbol};
use chrono::{DateTime, Utc};
use rust_decimal::Decimal;

/// One displayed unit each way. Ticks and trade prints carry no executable depth.
pub fn snapshot(pair: &str, timestamp: DateTime<Utc>, bid: i64, ask: i64) -> MarketEvent {
    let level = |price| BookLevel {
        price: Decimal::from(price),
        quantity: Decimal::ONE,
    };
    MarketEvent::BookSnapshot {
        symbol: Symbol::parse(pair).unwrap(),
        timestamp,
        bids: vec![level(bid)],
        asks: vec![level(ask)],
        sequence: 1,
    }
}
