//! Market state shared by the daemon and deterministic replay.
use crate::adapter::{AdapterError, MarketIntegrity};
use crate::domain::{CandleInterval, FeedStatus, MarketEvent, Symbol, UtcTimestamp};
use crate::indicators::{adx, atr_bps, push_capped, spread_bps, OhlcBar};
use crate::regime::{Regime, RegimeRouter};
use crate::strategy::{CandleAggregator, ClosedCandle, H1Rollup};
use rust_decimal::Decimal;
use std::collections::HashMap;

type Key = (Symbol, CandleInterval);
#[derive(Default)]
pub(crate) struct Market {
    integrity: MarketIntegrity,
    rollup: H1Rollup,
    pub prices: HashMap<String, Decimal>,
    pub quotes: HashMap<String, (Decimal, Decimal)>,
    pub spreads: HashMap<Symbol, Decimal>,
    pub bars: HashMap<Key, Vec<OhlcBar>>,
    pub routers: HashMap<Key, RegimeRouter>,
    pub history: HashMap<Key, Vec<ClosedCandle>>,
    marked: HashMap<Symbol, UtcTimestamp>,
    pub disconnected: bool,
}

pub(crate) struct Bar {
    pub candle: ClosedCandle,
    pub regime: Regime,
    pub gap: bool,
    pub spread: Decimal,
}

impl Market {
    pub(crate) fn quote_time(&self, symbol: &Symbol) -> Option<UtcTimestamp> {
        self.integrity.quote_time(symbol)
    }

    pub fn fresh(&self, sym: &Symbol, at: UtcTimestamp, max_age: i64) -> bool {
        !self.disconnected
            && self
                .quote_time(sym)
                .is_some_and(|ts| ts <= at && at - ts <= chrono::Duration::seconds(max_age))
    }

    fn mark(&mut self, sym: &Symbol, at: UtcTimestamp, px: Decimal) {
        if self.marked.get(sym).is_none_or(|prev| *prev <= at) {
            self.prices.insert(sym.as_str().to_owned(), px);
            self.marked.insert(sym.clone(), at);
        }
    }

    pub fn seed(&mut self, candle: ClosedCandle) -> Option<Bar> {
        let gap = match self.integrity.seed_candle(&candle) {
            Ok(()) => false,
            Err(AdapterError::Desync(_)) => true,
            Err(_) => return None,
        };
        if candle.interval == CandleInterval::M5 {
            self.rollup.push_m5(&candle);
        }
        Some(self.close(candle, gap, false))
    }

    pub fn observe(&mut self, ev: &MarketEvent, roll_hour: bool) -> Result<Vec<Bar>, AdapterError> {
        if let Some(candle) = CandleAggregator::accept(ev) {
            let gap = match self.integrity.seed_candle(&candle) {
                Ok(()) => false,
                Err(AdapterError::Desync(_)) => true,
                Err(e) => return Err(e),
            };
            let hour = roll_hour.then(|| self.rollup.push_m5(&candle)).flatten();
            let mut out = vec![self.close(candle, gap, self.disconnected)];
            if let Some(h) = hour {
                match self.integrity.seed_candle(&h) {
                    Ok(()) => out.push(self.close(h, false, self.disconnected)),
                    Err(AdapterError::Desync(_)) => {
                        out.push(self.close(h, true, self.disconnected))
                    }
                    Err(_) => {}
                }
            }
            return Ok(out);
        }
        let result = self.integrity.observe(ev);
        match ev {
            MarketEvent::Status { status, .. } => {
                self.disconnected = *status != FeedStatus::Connected;
                if self.disconnected {
                    self.quotes.clear();
                    self.spreads.clear();
                }
            }
            MarketEvent::Tick { symbol, .. }
            | MarketEvent::BookSnapshot { symbol, .. }
            | MarketEvent::BookDelta { symbol, .. } => {
                if let Some((bid, ask)) = self.integrity.best_quote(symbol) {
                    self.quotes.insert(symbol.to_string(), (bid, ask));
                    if let Some(value) = spread_bps(bid, ask) {
                        self.spreads.insert(symbol.clone(), value);
                    }
                } else {
                    self.quotes.remove(symbol.as_str());
                    self.spreads.remove(symbol);
                }
            }
            _ => {}
        }
        result?;
        if let Some((sym, ts, px)) = tick(ev) {
            self.mark(sym, ts, px);
        }
        Ok(Vec::new())
    }

    /// Require a known predecessor before advancing integrity. A desync would
    /// consume the gap that live processing needs for reset and cancellation.
    pub fn recover_hour(&mut self, candle: &ClosedCandle) -> bool {
        if candle.interval != CandleInterval::H1
            || self.last_hour(&candle.symbol) != Some(candle.open_time)
            || self.integrity.seed_candle(candle).is_err()
        {
            return false;
        }
        self.append_history(candle);
        true
    }

    pub fn last_hour(&self, symbol: &Symbol) -> Option<UtcTimestamp> {
        self.history
            .get(&(symbol.clone(), CandleInterval::H1))?
            .last()
            .map(|bar| bar.close_time)
    }

    fn append_history(&mut self, candle: &ClosedCandle) -> &[OhlcBar] {
        let key = (candle.symbol.clone(), candle.interval);
        let history = self.history.entry(key.clone()).or_default();
        history.push(candle.clone());
        if history.len() > 60 {
            history.remove(0);
        }
        let bars = self.bars.entry(key).or_default();
        push_capped(bars, candle.as_bar());
        bars
    }

    fn close(&mut self, candle: ClosedCandle, gap: bool, stale: bool) -> Bar {
        let key = (candle.symbol.clone(), candle.interval);
        if gap {
            self.bars.remove(&key);
            self.routers.remove(&key);
            self.history.remove(&key);
        }
        self.mark(&candle.symbol, candle.close_time, candle.close);
        let bars = self.append_history(&candle);
        let trend = adx(bars, 14).unwrap_or(Decimal::from(20));
        let volatility = atr_bps(bars, 14).unwrap_or_default();
        let spread = self
            .spreads
            .get(&candle.symbol)
            .copied()
            .unwrap_or_default();
        let regime = self
            .routers
            .entry(key)
            .or_default()
            .update(trend, volatility, spread, stale);
        Bar {
            candle,
            gap,
            regime,
            spread,
        }
    }

    pub fn regime(&self, sym: &Symbol) -> Option<Regime> {
        [CandleInterval::M5, CandleInterval::H1, CandleInterval::H4]
            .into_iter()
            .find_map(|iv| {
                self.routers
                    .get(&(sym.clone(), iv))
                    .map(RegimeRouter::current)
            })
    }
}

pub(crate) fn tick(ev: &MarketEvent) -> Option<(&Symbol, UtcTimestamp, Decimal)> {
    match ev {
        MarketEvent::Trade {
            symbol,
            timestamp,
            price,
            ..
        }
        | MarketEvent::Tick {
            symbol,
            timestamp,
            last: price,
            ..
        } => Some((symbol, *timestamp, *price)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration;

    #[test]
    fn quote_freshness_uses_the_exact_signed_duration() {
        let mut market = Market::default();
        let symbol = Symbol::parse("BTC/GBP").unwrap();
        let now = UtcTimestamp::from_timestamp(1_800_000_000, 0).unwrap();
        let ttl = crate::risk::DailyControlsConfig::default().stale_feed_halt_seconds;
        let deadline = now + Duration::seconds(ttl);
        market
            .observe(
                &MarketEvent::Tick {
                    symbol: symbol.clone(),
                    timestamp: now,
                    bid: 99.into(),
                    ask: 101.into(),
                    last: 100.into(),
                },
                false,
            )
            .unwrap();
        assert!(market.fresh(&symbol, now, ttl));
        assert!(market.fresh(&symbol, deadline, ttl));
        assert!(!market.fresh(&symbol, now - Duration::nanoseconds(1), ttl));
        assert!(!market.fresh(&symbol, deadline + Duration::nanoseconds(1), ttl));
    }
}
