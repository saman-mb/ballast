use super::*;
use crate::domain::UtcTimestamp;
use CandleInterval::{H1, M5};

const GRACE: i64 = 60;
pub(super) const POLL: Duration = Duration::from_secs(300);

pub(super) fn enabled(cfg: &DaemonConfig) -> bool {
    !cfg.live
        && cfg.venue == "kraken"
        && cfg.ws_url_override.is_none()
        && cfg.rest_base_override.is_none()
        && cfg.intervals.contains(&H1)
        && cfg.intervals.iter().min_by_key(|iv| iv.seconds()) == Some(&M5)
}

fn expired(close: UtcTimestamp, now: UtcTimestamp, max_age: i64) -> bool {
    close.timestamp_subsec_nanos() == 0
        && close.timestamp().rem_euclid(H1.seconds()) == 0
        && now - close > chrono::Duration::seconds(max_age) + chrono::Duration::seconds(GRACE)
}

pub(super) fn missed(market: &Market, symbol: &Symbol, now: UtcTimestamp, max_age: i64) -> bool {
    market
        .last_hour(symbol)
        .and_then(|end| end.checked_add_signed(chrono::Duration::hours(1)))
        .is_some_and(|next| expired(next, now, max_age))
}

type Batch = Vec<(Symbol, Vec<ClosedCandle>, UtcTimestamp)>;

pub(super) async fn fetch(symbols: Vec<Symbol>) -> Batch {
    let mut batch = Vec::new();
    let Ok(http) = crate::transport::PublicHttpClient::new(5) else {
        tracing::warn!("cannot initialize Kraken hourly recovery client");
        return batch;
    };
    let adapter = crate::adapter::kraken::KrakenAdapter::default();
    for symbol in symbols {
        match adapter.fetch_ohlc_backfill(&http, &symbol, H1, 60).await {
            Ok(rows) => batch.push((symbol, rows, Utc::now())),
            Err(err) => tracing::warn!(%symbol, error = %err, "Kraken hourly recovery failed"),
        }
    }
    batch
}

pub(super) fn apply(
    market: &mut Market,
    symbol: &Symbol,
    rows: Vec<ClosedCandle>,
    now: UtcTimestamp,
    max_age: i64,
    strategies: &mut [&mut (dyn Strategy + 'static)],
) -> Vec<ClosedCandle> {
    let mut restored = Vec::new();
    // The adapter returns ordered, committed rows. Recheck against the current
    // cursor here because a live rollup may have won the race with REST.
    for row in rows {
        if row.symbol == *symbol
            && expired(row.close_time, now, max_age)
            && market.recover_hour(&row)
        {
            for strategy in &mut *strategies {
                strategy.warmup_candle(&row);
            }
            restored.push(row);
        }
    }
    restored
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct Probe(Vec<ClosedCandle>);

    impl Strategy for Probe {
        fn id(&self) -> &'static str {
            "probe"
        }
        fn parameters_summary(&self) -> String {
            String::new()
        }
        fn warmup_candle(&mut self, c: &ClosedCandle) {
            self.0.push(c.clone());
        }
        fn on_closed_candle(
            &mut self,
            _: &ClosedCandle,
            _: Regime,
            _: Decimal,
            _: Decimal,
        ) -> Option<Intent> {
            panic!("historical close reached signal evaluation")
        }
    }

    fn hour(n: i64) -> ClosedCandle {
        let open_time = UtcTimestamp::from_timestamp(n * 3600, 0).unwrap();
        ClosedCandle {
            symbol: Symbol::parse("BTC/GBP").unwrap(),
            interval: H1,
            open_time,
            close_time: open_time + chrono::Duration::hours(1),
            open: 20.into(),
            high: 22.into(),
            low: 19.into(),
            close: 21.into(),
            volume: 3.into(),
        }
    }

    fn five(n: i64, index: i64) -> MarketEvent {
        let c = hour(n);
        let open_time = c.open_time + chrono::Duration::minutes(index * 5);
        MarketEvent::Candle {
            symbol: c.symbol,
            interval: M5,
            open_time,
            close_time: open_time + chrono::Duration::minutes(5),
            open: 10.into(),
            high: 12.into(),
            low: 9.into(),
            close: 11.into(),
            volume: 1.into(),
            closed: true,
        }
    }

    #[test]
    fn sparse_m5_recovers_only_history_then_live_rolls_once() {
        let mut market = Market::default();
        let mut probe = Probe::default();
        let sym = hour(0).symbol;
        let key = (sym.clone(), H1);
        market.seed(hour(0)).unwrap();
        market
            .observe(
                &MarketEvent::Tick {
                    symbol: sym.clone(),
                    timestamp: hour(1).open_time,
                    bid: 9.into(),
                    ask: 11.into(),
                    last: 10.into(),
                },
                true,
            )
            .unwrap();
        for i in 0..11 {
            assert_eq!(market.observe(&five(1, i), true).unwrap().len(), 1);
        }
        assert_eq!(market.history[&key], [hour(0)]);
        let now = hour(2).open_time + chrono::Duration::minutes(10);
        let quotes = market.quotes.clone();
        let spreads = market.spreads.clone();
        // Even a cached response ends in an uncommitted row.
        let raw = r#"{"error":[],"result":{"XXBTZGBP":[
            [0,"20","22","19","21","20","3",1],
            [3600,"20","22","19","21","20","3",1],
            [7200,"20","22","19","21","20","3",1]
        ]}}"#;
        let rows = crate::adapter::kraken::KrakenAdapter::default()
            .parse_ohlc_rest_json(&sym, H1, raw, 60)
            .unwrap();
        assert_eq!(rows, [hour(0), hour(1)]);
        let restored = apply(&mut market, &sym, rows, now, 30, &mut [&mut probe]);
        assert_eq!(restored, vec![hour(1)]);
        assert_eq!(market.history[&key], [hour(0), hour(1)]);
        assert_eq!(market.bars[&key].len(), 2);
        assert_eq!(probe.0, [hour(1)]);
        assert_eq!(market.prices[sym.as_str()], Decimal::from(11));
        assert_eq!(market.quotes, quotes);
        assert_eq!(market.spreads, spreads);
        assert!(!market.disconnected);
        assert!(!market.fresh(&sym, now, 30));

        let live: Vec<_> = (0..12)
            .flat_map(|i| market.observe(&five(2, i), true).unwrap())
            .filter(|b| b.candle.interval == H1)
            .collect();
        assert_eq!(live.len(), 1);
        assert!(!live[0].gap);
        assert_eq!(live[0].candle.close_time, hour(2).close_time);
        apply(
            &mut market,
            &sym,
            vec![hour(2), hour(1)],
            hour(4).open_time,
            30,
            &mut [&mut probe],
        );
        assert_eq!(market.history[&key].last(), Some(&live[0].candle));
        assert_eq!(probe.0, [hour(1)]);
    }

    #[test]
    fn only_public_kraken_paper_rollups() {
        let mut cfg = DaemonConfig::default();
        assert!(enabled(&cfg));
        cfg.live = true;
        assert!(!enabled(&cfg));
        cfg.live = false;
        cfg.ws_url_override = Some("fixture".into());
        assert!(!enabled(&cfg));
        cfg.ws_url_override = None;
        cfg.rest_base_override = Some("fixture".into());
        assert!(!enabled(&cfg));
        cfg.rest_base_override = None;
        cfg.venue = "coinbase_advanced".into();
        assert!(!enabled(&cfg));
        cfg.venue = "kraken".into();
        for intervals in [vec![M5], vec![H1], vec![CandleInterval::M1, M5, H1]] {
            cfg.intervals = intervals;
            assert!(!enabled(&cfg));
        }
    }

    #[test]
    fn strictly_after_receipt_window_and_grace() {
        let mut market = Market::default();
        let sym = hour(0).symbol;
        let close = hour(1).close_time;
        let cutoff = close + chrono::Duration::seconds(30 + GRACE);
        let later = cutoff + chrono::Duration::nanoseconds(1);
        assert!(!missed(&market, &sym, later, 30));
        market.seed(hour(0)).unwrap();
        for now in [
            hour(1).open_time,
            close,
            close + chrono::Duration::seconds(30),
            cutoff,
        ] {
            assert!(!missed(&market, &sym, now, 30));
            apply(&mut market, &sym, vec![hour(1)], now, 30, &mut []);
            assert_eq!(market.last_hour(&sym), Some(hour(0).close_time));
        }
        assert!(missed(&market, &sym, later, 30));
        apply(
            &mut market,
            &sym,
            vec![hour(1), hour(2)],
            later,
            30,
            &mut [],
        );
        assert_eq!(market.last_hour(&sym), Some(close));
        assert!(!missed(&market, &sym, later, 30));
    }

    #[test]
    fn invalid_rows_cannot_advance_cursor_or_cross_symbols() {
        let mut market = Market::default();
        let mut probe = Probe::default();
        let sym = hour(0).symbol;
        let now = hour(6).open_time;
        market.seed(hour(0)).unwrap();
        let other = Symbol::parse("ETH/GBP").unwrap();
        market
            .seed(ClosedCandle {
                symbol: other.clone(),
                ..hour(0)
            })
            .unwrap();
        let bad = vec![
            ClosedCandle {
                symbol: other.clone(),
                ..hour(1)
            },
            ClosedCandle {
                interval: M5,
                ..hour(1)
            },
            ClosedCandle {
                volume: -Decimal::ONE,
                ..hour(1)
            },
            ClosedCandle {
                high: Decimal::ONE,
                ..hour(1)
            },
            ClosedCandle {
                close_time: hour(2).close_time,
                ..hour(1)
            },
            ClosedCandle {
                close_time: hour(1).close_time + chrono::Duration::nanoseconds(1),
                ..hour(1)
            },
            hour(3),
        ];
        apply(&mut market, &sym, bad, now, 30, &mut [&mut probe]);
        assert!(probe.0.is_empty());
        assert_eq!(market.last_hour(&other), Some(hour(0).close_time));
        apply(
            &mut market,
            &sym,
            vec![hour(1), hour(1), hour(0), hour(2)],
            now,
            30,
            &mut [&mut probe],
        );
        assert_eq!(probe.0, [hour(1), hour(2)]);
        assert!(!expired(
            now + chrono::Duration::minutes(1),
            hour(8).open_time,
            30
        ));
        assert!(!expired(
            now + chrono::Duration::nanoseconds(1),
            hour(8).open_time,
            30
        ));
    }

    #[test]
    fn hole_preserves_next_live_gap_for_reset_and_cancellation() {
        let mut market = Market::default();
        let sym = hour(0).symbol;
        market.seed(hour(0)).unwrap();
        apply(
            &mut market,
            &sym,
            vec![hour(2), hour(3)],
            hour(5).open_time,
            30,
            &mut [],
        );
        assert_eq!(market.last_hour(&sym), Some(hour(0).close_time));
        let live = (0..12)
            .flat_map(|i| market.observe(&five(5, i), true).unwrap())
            .find(|bar| bar.candle.interval == H1)
            .unwrap();
        assert!(live.gap);
        assert_eq!(market.history[&(sym, H1)], [live.candle]);
    }
}

#[cfg(test)]
mod replay;
