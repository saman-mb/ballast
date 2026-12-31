//! Per-feed checks used by live public data, deterministic replay and the paper book.

use super::AdapterError;
use crate::domain::{BookLevel, CandleInterval, FeedStatus, MarketEvent, Symbol, UtcTimestamp};
use crate::strategy::{CandleAggregator, ClosedCandle};
use chrono::Duration;
use rust_decimal::Decimal;
use std::collections::HashMap;

#[derive(Debug, Default, Clone)]
pub struct MarketIntegrity {
    books: HashMap<String, OrderBookState>,
    quotes: HashMap<Symbol, (Decimal, Decimal, UtcTimestamp)>,
    trades: HashMap<Symbol, UtcTimestamp>,
    closes: HashMap<(Symbol, CandleInterval), UtcTimestamp>,
}

impl MarketIntegrity {
    pub(crate) fn validate_candle(bar: &ClosedCandle) -> Result<(), AdapterError> {
        if bar.close_time - bar.open_time != Duration::seconds(bar.interval.seconds())
            || bar.low <= Decimal::ZERO
            || bar.low > bar.open.min(bar.close)
            || bar.high < bar.open.max(bar.close)
            || bar.volume < Decimal::ZERO
        {
            return Err(AdapterError::Transient(format!(
                "invalid candle for {}",
                bar.symbol
            )));
        }

        Ok(())
    }

    /// Desync on a candle means a new contiguous run has started. Discard
    /// the old warmup. Transient means ignore this event without advancing.
    pub fn seed_candle(&mut self, bar: &ClosedCandle) -> Result<(), AdapterError> {
        Self::validate_candle(bar)?;
        let key = (bar.symbol.clone(), bar.interval);
        let previous = self.closes.get(&key).copied();
        if previous.is_some_and(|end| bar.open_time < end) {
            return Err(AdapterError::Transient(format!(
                "duplicate or late candle for {}",
                bar.symbol
            )));
        }
        self.closes.insert(key, bar.close_time);
        if previous.is_some_and(|end| bar.open_time > end) {
            return Err(AdapterError::Desync(format!(
                "candle gap for {}",
                bar.symbol
            )));
        }
        Ok(())
    }

    /// Book desync removes the symbol's quote until a fresh snapshot arrives.
    pub fn observe(&mut self, event: &MarketEvent) -> Result<(), AdapterError> {
        match event {
            MarketEvent::BookSnapshot {
                symbol, timestamp, ..
            }
            | MarketEvent::BookDelta {
                symbol, timestamp, ..
            } => {
                if let Err(err) = update_book(&mut self.books, event) {
                    self.quotes.remove(symbol);
                    return Err(err);
                }
                let book = &self.books[symbol.as_str()];
                match (book.bids.first(), book.asks.first()) {
                    (Some(b), Some(a)) => {
                        if self.quote_time(symbol).is_none_or(|t| t <= *timestamp) {
                            self.quotes
                                .insert(symbol.clone(), (b.price, a.price, *timestamp));
                        }
                    }
                    _ => {
                        self.quotes.remove(symbol);
                    }
                }
            }
            MarketEvent::Tick {
                symbol,
                timestamp,
                bid,
                ask,
                last,
            } => {
                if *bid <= Decimal::ZERO
                    || bid >= ask
                    || *last <= Decimal::ZERO
                    || self.quote_time(symbol).is_some_and(|t| t > *timestamp)
                {
                    return Err(AdapterError::Transient(format!(
                        "invalid or late tick for {symbol}"
                    )));
                }
                self.quotes.insert(symbol.clone(), (*bid, *ask, *timestamp));
            }
            MarketEvent::Trade {
                symbol,
                timestamp,
                price,
                quantity,
                ..
            } => {
                if *price <= Decimal::ZERO
                    || *quantity <= Decimal::ZERO
                    || self.trades.get(symbol).is_some_and(|t| t > timestamp)
                {
                    return Err(AdapterError::Transient(format!(
                        "invalid or late trade for {symbol}"
                    )));
                }
                self.trades.insert(symbol.clone(), *timestamp);
            }
            MarketEvent::Candle { .. } => {
                if let Some(bar) = CandleAggregator::accept(event) {
                    self.seed_candle(&bar)?;
                }
            }
            MarketEvent::Status { status, .. } if *status != FeedStatus::Connected => {
                self.quotes.clear();
                self.books.clear();
            }
            _ => {}
        }
        Ok(())
    }

    pub(crate) fn forget_quote(&mut self, symbol: &Symbol) {
        self.quotes.remove(symbol);
    }

    pub(crate) fn has_book(&self, symbol: &Symbol) -> bool {
        self.books.contains_key(symbol.as_str())
    }

    #[must_use]
    pub fn best_quote(&self, symbol: &Symbol) -> Option<(Decimal, Decimal)> {
        self.quotes.get(symbol).map(|&(bid, ask, _)| (bid, ask))
    }

    #[must_use]
    pub fn quote_time(&self, symbol: &Symbol) -> Option<UtcTimestamp> {
        self.quotes.get(symbol).map(|&(_, _, time)| time)
    }
}

#[derive(Debug, Clone)]
pub(crate) struct OrderBookState {
    pub bids: Vec<BookLevel>,
    pub asks: Vec<BookLevel>,
    pub timestamp: UtcTimestamp,
    sequence: u64,
}

fn apply_levels(side: &mut Vec<BookLevel>, changes: &[BookLevel], descending: bool) {
    for level in changes {
        let index = side.binary_search_by(|l| {
            let order = l.price.cmp(&level.price);
            if descending {
                order.reverse()
            } else {
                order
            }
        });
        match (index, level.quantity.is_zero()) {
            (Ok(i), true) => {
                side.remove(i);
            }
            (Ok(i), false) => side[i].quantity = level.quantity,
            (Err(i), false) => side.insert(i, level.clone()),
            (Err(_), true) => {}
        }
    }
}

/// Sequence zero denotes a stream validated by the venue adapter (e.g. CRC).
/// A gap or crossed book requires a new snapshot before any further deltas.
pub(crate) fn update_book(
    books: &mut HashMap<String, OrderBookState>,
    event: &MarketEvent,
) -> Result<(), AdapterError> {
    let (symbol, timestamp, sequence, bids, asks, snapshot) = match event {
        MarketEvent::BookSnapshot {
            symbol,
            timestamp,
            sequence,
            bids,
            asks,
        } => (symbol.as_str(), *timestamp, *sequence, bids, asks, true),
        MarketEvent::BookDelta {
            symbol,
            timestamp,
            sequence,
            bids,
            asks,
        } => (symbol.as_str(), *timestamp, *sequence, bids, asks, false),
        _ => return Ok(()),
    };
    let previous = books.get(symbol);
    let invalid_sequence = if snapshot {
        previous.is_some_and(|prev| {
            prev.timestamp > timestamp || (sequence != 0 && sequence <= prev.sequence)
        })
    } else {
        previous.is_none_or(|prev| {
            prev.timestamp > timestamp
                || ((prev.sequence != 0 || sequence != 0)
                    && prev.sequence.checked_add(1) != Some(sequence))
        })
    };
    if invalid_sequence
        || bids.iter().chain(asks).any(|level| {
            level.price <= Decimal::ZERO
                || level.quantity < Decimal::ZERO
                || (snapshot && level.quantity.is_zero())
        })
    {
        books.remove(symbol);
        return Err(AdapterError::Desync(format!(
            "invalid book sequence or level for {symbol}"
        )));
    }
    if snapshot {
        books.insert(
            symbol.to_owned(),
            OrderBookState {
                bids: Vec::with_capacity(bids.len()),
                asks: Vec::with_capacity(asks.len()),
                timestamp,
                sequence,
            },
        );
    }
    let book = books
        .get_mut(symbol)
        .expect("snapshot or validated prior book");
    book.timestamp = timestamp;
    book.sequence = sequence;
    apply_levels(&mut book.bids, bids, true);
    apply_levels(&mut book.asks, asks, false);
    if matches!((book.bids.first(), book.asks.first()), (Some(b), Some(a)) if b.price >= a.price) {
        books.remove(symbol);
        return Err(AdapterError::Desync(format!("crossed book for {symbol}")));
    }
    Ok(())
}
