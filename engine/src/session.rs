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
    // A previous session's price is a replay boundary, never a current observation.
    pub(crate) resumed: HashMap<Symbol, UtcTimestamp>,
    // Only a recorded feed observation can advance the common replay clock.
    pub(crate) recorded_at: Option<UtcTimestamp>,
    pub disconnected: bool,
}

pub(crate) struct Bar {
    pub candle: ClosedCandle,
    pub regime: Regime,
    pub gap: bool,
    pub spread: Option<Decimal>,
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

    /// Reporting only. A fresh order book does not timestamp a valuation price.
    pub(crate) fn fresh_mark(&self, sym: &Symbol, at: UtcTimestamp, max_age: i64) -> bool {
        self.prices
            .get(sym.as_str())
            .is_some_and(|p| *p > Decimal::ZERO)
            && self
                .marked
                .get(sym)
                .is_some_and(|&ts| ts <= at && at - ts <= chrono::Duration::seconds(max_age))
    }

    pub(crate) fn mark_times(&self) -> impl Iterator<Item = (&Symbol, &UtcTimestamp)> {
        self.marked.iter()
    }

    pub(crate) fn replayed_price(&self, sym: &Symbol, at: UtcTimestamp) -> bool {
        self.resumed.get(sym).is_some_and(|&last| at <= last)
    }

    // An older print can still fill a resting order on its own channel. It
    // must never trigger a new stop against a more recent valuation.
    pub(crate) fn current_price(&self, sym: &Symbol, at: UtcTimestamp) -> bool {
        self.marked.get(sym) == Some(&at)
    }

    fn mark(&mut self, sym: &Symbol, at: UtcTimestamp, px: Decimal) {
        if !self.replayed_price(sym, at) && self.marked.get(sym).is_none_or(|prev| *prev <= at) {
            self.prices.insert(sym.as_str().to_owned(), px);
            self.marked.insert(sym.clone(), at);
        }
    }

    pub(crate) fn permits_rollover(&self, ev: &MarketEvent) -> bool {
        // Closed candles have passed the journal screen. For the first
        // replay frame of a new day, validate without mutating yesterday.
        matches!(ev, MarketEvent::Candle { .. }) || self.integrity.clone().observe(ev).is_ok()
    }

    pub fn seed(&mut self, candle: ClosedCandle) -> Option<Bar> {
        let gap = match self.integrity.seed_candle(&candle) {
            Ok(()) => false,
            Err(AdapterError::Desync(_)) => true,
            Err(_) => return None,
        };
        self.mark(&candle.symbol, candle.close_time, candle.close);
        if candle.interval == CandleInterval::M5 {
            self.rollup.push_m5(&candle);
        }
        Some(self.close(candle, gap, false, None))
    }

    // Unit-test fixtures replay event time without a runtime or risk manager.
    #[cfg(test)]
    pub fn observe(&mut self, ev: &MarketEvent, roll_hour: bool) -> Result<Vec<Bar>, AdapterError> {
        let clock = match ev {
            MarketEvent::Candle { close_time, .. } => Some((
                *close_time,
                crate::risk::DailyControlsConfig::default().stale_feed_halt_seconds,
            )),
            _ => None,
        };
        self.observe_at(ev, roll_hour, clock)
    }

    /// Quote updates use receipt time. Candles use evaluation time, or None
    /// for history-only rows. Entries still require a fresh quote.
    pub fn observe_at(
        &mut self,
        ev: &MarketEvent,
        roll_hour: bool,
        clock: Option<(UtcTimestamp, i64)>,
    ) -> Result<Vec<Bar>, AdapterError> {
        self.observe_with_cutover(ev, roll_hour, clock, UtcTimestamp::MIN_UTC)
    }

    /// A complete M5 can finish an hour that started before observation.
    /// Evaluate spread eligibility independently for each interval.
    pub fn observe_with_cutover(
        &mut self,
        ev: &MarketEvent,
        roll_hour: bool,
        clock: Option<(UtcTimestamp, i64)>,
        cutover: UtcTimestamp,
    ) -> Result<Vec<Bar>, AdapterError> {
        if let Some(candle) = CandleAggregator::accept(ev) {
            let spread = clock
                .filter(|&(at, ttl)| self.fresh(&candle.symbol, at, ttl))
                .and_then(|_| self.spreads.get(&candle.symbol).copied());
            let gap = match self.integrity.seed_candle(&candle) {
                Ok(()) => false,
                Err(AdapterError::Desync(_)) => true,
                Err(e) => return Err(e),
            };
            if clock.is_some() {
                self.mark(&candle.symbol, candle.close_time, candle.close);
            }
            let hour = roll_hour.then(|| self.rollup.push_m5(&candle)).flatten();
            let own_spread = spread.filter(|_| candle.open_time >= cutover);
            let mut out = vec![self.close(candle, gap, self.disconnected, own_spread)];
            if let Some(h) = hour {
                let spread = spread.filter(|_| h.open_time >= cutover);
                match self.integrity.seed_candle(&h) {
                    Ok(()) => out.push(self.close(h, false, self.disconnected, spread)),
                    Err(AdapterError::Desync(_)) => {
                        out.push(self.close(h, true, self.disconnected, spread))
                    }
                    Err(_) => {}
                }
            }
            return Ok(out);
        }
        if let (Some((received, _)), Some((symbol, at, _))) = (clock, tick(ev)) {
            if at > received {
                if matches!(ev, MarketEvent::Tick { .. }) {
                    self.integrity.forget_quote(symbol);
                    self.quotes.remove(symbol.as_str());
                    self.spreads.remove(symbol);
                }
                return Err(AdapterError::Transient(format!(
                    "future price for {symbol}"
                )));
            }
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
                // A future-dated quote must not become actionable while queued.
                // Keep validated depth so the next in-sequence delta can recover.
                if let (Some((received, _)), Some(ts)) = (clock, self.quote_time(symbol)) {
                    if ts > received {
                        self.integrity.forget_quote(symbol);
                    }
                }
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

    fn close(
        &mut self,
        candle: ClosedCandle,
        gap: bool,
        stale: bool,
        spread: Option<Decimal>,
    ) -> Bar {
        let key = (candle.symbol.clone(), candle.interval);
        if gap {
            self.bars.remove(&key);
            self.routers.remove(&key);
            self.history.remove(&key);
        }
        let bars = self.append_history(&candle);
        let trend = adx(bars, 14).unwrap_or(Decimal::from(20));
        let volatility = atr_bps(bars, 14).unwrap_or_default();
        let regime = self
            .routers
            .entry(key)
            .or_default()
            .update_with_optional_spread(trend, volatility, spread, stale);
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
    fn replay_history_builds_whole_hours_without_repricing() {
        let mut m = Market::default();
        let symbol = Symbol::parse("BTC/GBP").unwrap();
        let start = UtcTimestamp::from_timestamp(1_800_000_000, 0).unwrap();
        for step in 0..12 {
            let open = start + Duration::minutes(5 * step);
            let event = MarketEvent::Candle {
                symbol: symbol.clone(),
                interval: CandleInterval::M5,
                open_time: open,
                close_time: open + Duration::minutes(5),
                open: 100.into(),
                high: 101.into(),
                low: 99.into(),
                close: 100.into(),
                volume: Decimal::ONE,
                closed: true,
            };
            let bars = m.observe_at(&event, true, None).unwrap();
            assert_eq!(bars.len(), if step == 11 { 2 } else { 1 });
            assert!(bars.iter().all(|bar| bar.spread.is_none()));
        }
        assert_eq!(m.last_hour(&symbol), Some(start + Duration::hours(1)));
        assert!(m.prices.is_empty());
        assert_eq!(m.mark_times().count(), 0);
    }

    #[test]
    fn historical_seeding_does_not_inherit_a_contemporary_spread() {
        let mut market = Market::default();
        let symbol = Symbol::parse("BTC/GBP").unwrap();
        let now = UtcTimestamp::from_timestamp(1_800_000_000, 0).unwrap();
        market
            .observe(
                &MarketEvent::Tick {
                    symbol: symbol.clone(),
                    timestamp: now,
                    bid: 95.into(),
                    ask: 105.into(),
                    last: 100.into(),
                },
                false,
            )
            .unwrap();
        let bar = market
            .seed(ClosedCandle {
                symbol: symbol.clone(),
                interval: CandleInterval::M5,
                open_time: now - Duration::minutes(5),
                close_time: now,
                open: 100.into(),
                high: 101.into(),
                low: 99.into(),
                close: 100.into(),
                volume: 1.into(),
            })
            .unwrap();
        assert_eq!(bar.regime, Regime::Range);
        assert_eq!(bar.spread, None);
        assert!(market.spreads[&symbol] > Decimal::ZERO);
    }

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

    #[test]
    fn future_book_cannot_age_into_freshness_and_next_delta_can_resume() {
        use crate::domain::BookLevel;
        let mut market = Market::default();
        let symbol = Symbol::parse("BTC/GBP").unwrap();
        let receipt = UtcTimestamp::from_timestamp(1_800_000_000, 0).unwrap();
        let later = receipt + Duration::seconds(1);
        let ttl = crate::risk::DailyControlsConfig::default().stale_feed_halt_seconds;
        let level = |price: i64| BookLevel {
            price: price.into(),
            quantity: Decimal::ONE,
        };
        market
            .observe_at(
                &MarketEvent::BookSnapshot {
                    symbol: symbol.clone(),
                    timestamp: receipt + Duration::nanoseconds(1),
                    bids: vec![level(99)],
                    asks: vec![level(102)],
                    sequence: 1,
                },
                false,
                Some((receipt, ttl)),
            )
            .unwrap();
        assert!(!market.fresh(&symbol, later, ttl));
        assert!(market.quote_time(&symbol).is_none());
        assert!(!market.spreads.contains_key(&symbol));
        market
            .observe_at(
                &MarketEvent::BookDelta {
                    symbol: symbol.clone(),
                    timestamp: later,
                    sequence: 2,
                    bids: vec![level(101)],
                    asks: vec![],
                },
                false,
                Some((later, ttl)),
            )
            .unwrap();
        assert!(market.fresh(&symbol, later, ttl));
        assert_eq!(market.quotes[symbol.as_str()], (101.into(), 102.into()));
    }

    #[test]
    fn future_tick_withholds_the_prior_quote_until_a_valid_update() {
        let mut market = Market::default();
        let symbol = Symbol::parse("BTC/GBP").unwrap();
        let now = UtcTimestamp::from_timestamp(1_800_000_000, 0).unwrap();
        let ttl = crate::risk::DailyControlsConfig::default().stale_feed_halt_seconds;
        let tick = |timestamp| MarketEvent::Tick {
            symbol: symbol.clone(),
            timestamp,
            bid: 99.into(),
            ask: 101.into(),
            last: 100.into(),
        };
        market
            .observe_at(&tick(now), false, Some((now, ttl)))
            .unwrap();
        let later = now + Duration::seconds(1);
        assert!(market
            .observe_at(&tick(later), false, Some((now, ttl)))
            .is_err());
        assert_eq!(market.marked[&symbol], now);
        assert!(!market.fresh(&symbol, later, ttl));
        assert!(!market.quotes.contains_key(symbol.as_str()));
        market
            .observe_at(&tick(later), false, Some((later, ttl)))
            .unwrap();
        assert!(market.fresh(&symbol, later, ttl));
    }

    #[test]
    fn unknown_liquidity_does_not_clear_genuine_illiquid_dwell() {
        let mut market = Market::default();
        let symbol = Symbol::parse("BTC/GBP").unwrap();
        let start = UtcTimestamp::from_timestamp(1_800_000_000, 0).unwrap();
        let ttl = crate::risk::DailyControlsConfig::default().stale_feed_halt_seconds;
        let dwell = i64::try_from(RegimeRouter::default().min_dwell_bars).unwrap();
        for i in 0..=2 * dwell {
            let close = start + Duration::minutes(5 * i);
            let clock = Some((close, ttl));
            if i == 0 || i > dwell {
                let tick = MarketEvent::Tick {
                    symbol: symbol.clone(),
                    timestamp: close,
                    bid: Decimal::from(if i == 0 { 95 } else { 100 }),
                    ask: Decimal::new(10001, 2),
                    last: 100.into(),
                };
                market.observe_at(&tick, false, clock).unwrap();
            }
            let candle = MarketEvent::Candle {
                symbol: symbol.clone(),
                interval: CandleInterval::M5,
                open_time: close - Duration::minutes(5),
                close_time: close,
                open: 100.into(),
                high: 101.into(),
                low: 99.into(),
                close: 100.into(),
                volume: Decimal::ONE,
                closed: true,
            };
            let bar = market
                .observe_at(&candle, false, clock)
                .unwrap()
                .pop()
                .unwrap();
            assert_eq!(bar.spread.is_some(), i == 0 || i > dwell);
            let expected = if i < 2 * dwell {
                Regime::Illiquid
            } else {
                Regime::Range
            };
            assert_eq!(bar.regime, expected, "step {i}");
        }
    }
}
