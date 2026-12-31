use ballast_engine::adapter::{AdapterError, MarketIntegrity};
use ballast_engine::{BookLevel, CandleInterval, FeedStatus, MarketEvent, Symbol};
use chrono::{Duration, TimeZone, Utc};
use rust_decimal::Decimal;

fn symbol() -> Symbol {
    Symbol::parse("BTC/GBP").unwrap()
}
fn level(price: i64, quantity: i64) -> BookLevel {
    BookLevel {
        price: price.into(),
        quantity: quantity.into(),
    }
}

fn snapshot() -> MarketEvent {
    MarketEvent::BookSnapshot {
        symbol: symbol(),
        timestamp: Utc.timestamp_opt(100, 0).unwrap(),
        sequence: 10,
        bids: vec![level(99, 3), level(100, 1)],
        asks: vec![level(102, 1), level(101, 1)],
    }
}

fn delta(sequence: u64, bids: Vec<BookLevel>, asks: Vec<BookLevel>) -> MarketEvent {
    MarketEvent::BookDelta {
        symbol: symbol(),
        timestamp: Utc.timestamp_opt(sequence as i64 + 100, 0).unwrap(),
        sequence,
        bids,
        asks,
    }
}

#[test]
fn a_delta_is_a_change_to_the_book_and_a_gap_requires_a_snapshot() {
    let mut feed = MarketIntegrity::default();
    assert!(feed.observe(&delta(9, vec![level(99, 1)], vec![])).is_err());
    feed.observe(&snapshot()).unwrap();
    assert_eq!(feed.best_quote(&symbol()), Some((100.into(), 101.into())));
    feed.observe(&delta(11, vec![level(98, 1)], vec![level(105, 1)]))
        .unwrap();
    assert_eq!(feed.best_quote(&symbol()), Some((100.into(), 101.into())));
    feed.observe(&delta(12, vec![level(100, 0)], vec![]))
        .unwrap();
    assert_eq!(feed.best_quote(&symbol()), Some((99.into(), 101.into())));
    assert!(matches!(
        feed.observe(&delta(14, vec![], vec![level(101, 0)])),
        Err(AdapterError::Desync(_))
    ));
    assert_eq!(feed.best_quote(&symbol()), None);
    assert!(feed
        .observe(&delta(15, vec![level(95, 1)], vec![]))
        .is_err());
    feed.observe(&snapshot()).unwrap();
    assert!(feed
        .observe(&delta(11, vec![level(101, 1)], vec![]))
        .is_err());
    assert_eq!(feed.best_quote(&symbol()), None);
}

#[test]
fn transport_traffic_cannot_refresh_or_restore_a_quote() {
    let mut feed = MarketIntegrity::default();
    feed.observe(&snapshot()).unwrap();
    let timestamp = Utc.timestamp_opt(200, 0).unwrap();
    feed.observe(&MarketEvent::Heartbeat { timestamp }).unwrap();
    assert_eq!(
        feed.quote_time(&symbol()),
        Some(Utc.timestamp_opt(100, 0).unwrap())
    );
    for status in [FeedStatus::Stale, FeedStatus::Connected] {
        feed.observe(&MarketEvent::Status {
            timestamp,
            status,
            detail: String::new(),
        })
        .unwrap();
        assert_eq!(feed.best_quote(&symbol()), None);
    }
}

#[test]
fn candle_clock_rejects_replays_and_restarts_after_missing_intervals() {
    let mut feed = MarketIntegrity::default();
    let bar = |minute: i64| {
        let open_time = Utc.timestamp_opt(minute * 60, 0).unwrap();
        MarketEvent::Candle {
            symbol: symbol(),
            interval: CandleInterval::M5,
            open_time,
            close_time: open_time + Duration::minutes(5),
            open: Decimal::ONE,
            low: Decimal::ONE,
            high: Decimal::TWO,
            close: Decimal::TWO,
            volume: Decimal::ZERO,
            closed: true,
        }
    };
    feed.observe(&bar(5)).unwrap();
    for t in [0, 5] {
        assert!(matches!(
            feed.observe(&bar(t)),
            Err(AdapterError::Transient(_))
        ));
    }
    feed.observe(&bar(10)).unwrap();
    assert!(matches!(
        feed.observe(&bar(20)),
        Err(AdapterError::Desync(_))
    ));
    feed.observe(&bar(25)).unwrap();
    let mut invalid = bar(30);
    if let MarketEvent::Candle { close_time, .. } = &mut invalid {
        *close_time -= Duration::seconds(1);
    }
    assert!(feed.observe(&invalid).is_err());
    feed.observe(&bar(30)).unwrap();
}
