//! Static scope: OrderType is only an Intent field. All paths originate in fresh
//! temporary directories. No provider or execution interface is exercised.
//! When run, these tests exercise document conversion and actual filesystem I/O.
//! Restart means reopening a queue over synthetic leftovers, without simulating
//! process failure or proving crash durability.

use ballast_engine::broker::OrderType;
use ballast_engine::domain::Symbol;
use ballast_engine::signal::{Side, Signal, Venue};
use ballast_engine::signal_spool::{
    read_spool_signals, SignalDocumentV1, SignalHorizon, SignalIntent, SignalSource, SpoolQueue,
    SpoolRecoveryReport,
};
use ballast_engine::strategy::{Intent, IntentKind};
use rust_decimal::Decimal;
use std::fs;
use std::path::{Path, PathBuf};

fn document(symbol: &str) -> SignalDocumentV1 {
    let intent = Intent {
        intent_id: format!("synthetic-{symbol}"),
        symbol: Symbol::parse(symbol).unwrap(),
        kind: IntentKind::EnterLong,
        order_type: OrderType::Market,
        limit_price: None,
        post_only: false,
        quantity: Decimal::ONE,
        expected_move_bps: 0,
        candle_close_utc: "2026-01-01T12:30:00Z".parse().unwrap(),
    };
    let original = intent.clone();
    let doc = SignalDocumentV1::from_intent(&intent, "fixture", Some(Decimal::new(12340, 3)));
    assert_eq!(intent, original);
    let snapshot = doc.clone();
    doc.validate().unwrap();
    assert_eq!(doc, snapshot);
    assert_eq!(doc.symbol, symbol);
    assert_eq!(doc.base_asset, intent.symbol.base());
    assert_eq!(doc.quote_asset, intent.symbol.quote());
    assert_eq!(doc.emitted_at, "2026-01-01T12:30:00+00:00");
    assert_eq!(doc.source, SignalSource::Strategy);
    assert_eq!(doc.venue, Venue::Paper);
    assert_eq!(doc.side, Side::Buy);
    assert_eq!(doc.intent, SignalIntent::Enter);
    assert_eq!(doc.confidence, 0.5);
    assert_eq!(doc.horizon, SignalHorizon::Intraday);
    assert_eq!(doc.rationale, "deterministic strategy entry from fixture");
    assert_eq!(doc.suggested_notional_quote.as_deref(), Some("12.34"));
    assert_eq!(
        uuid::Uuid::parse_str(&doc.signal_id)
            .unwrap()
            .get_version_num(),
        4
    );
    doc
}

fn enqueue_sorted(queue: &SpoolQueue, symbols: &[&str]) -> Vec<(PathBuf, SignalDocumentV1)> {
    let mut entries = Vec::new();
    for symbol in symbols {
        let doc = document(symbol);
        let original = doc.clone();
        let path = queue.enqueue(&doc).unwrap();
        assert_eq!(doc, original);
        assert_eq!(path.parent(), Some(queue.dir()));
        entries.push((path, original));
    }
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    entries
}

fn paths(dir: &Path) -> Vec<PathBuf> {
    let mut paths: Vec<_> = fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    paths.sort();
    paths
}

#[test]
fn reads_map_without_consuming_then_dequeue_removes_each_document() {
    let dir = tempfile::tempdir().unwrap();
    let queue = SpoolQueue::new(dir.path(), 2);
    let entries = enqueue_sorted(&queue, &["TEST/GBP", "MOCK/USD"]);
    let expected: Vec<_> = entries
        .iter()
        .map(|(_, doc)| Signal {
            signal_id: doc.signal_id.clone(),
            symbol: doc.symbol.clone(),
            side: Side::Buy,
            venue: Venue::Paper,
        })
        .collect();
    let snapshot = || {
        paths(dir.path())
            .into_iter()
            .map(|path| {
                let bytes = fs::read(&path).unwrap();
                (path, bytes)
            })
            .collect::<Vec<_>>()
    };
    let before = snapshot();
    assert_eq!(before.len(), 2);
    for _ in 0..2 {
        assert_eq!(read_spool_signals(dir.path()).unwrap(), expected);
        assert_eq!(snapshot(), before);
    }
    for (path, doc) in entries {
        assert_eq!(queue.dequeue().unwrap(), Some(doc));
        assert!(!path.exists());
    }
    assert_eq!(queue.dequeue().unwrap(), None);
    assert!(paths(dir.path()).is_empty());
}

#[test]
fn restart_removes_temp_quarantines_corruption_and_trims_overflow() {
    let dir = tempfile::tempdir().unwrap();
    let entries = enqueue_sorted(&SpoolQueue::new(dir.path(), 2), &["ONE/GBP", "TWO/GBP"]);
    let temp = dir.path().join(".interrupted.tmp");
    let corrupt = dir.path().join("broken.json");
    fs::write(&temp, b"partial").unwrap();
    fs::write(&corrupt, b"{broken").unwrap();

    let reopened = SpoolQueue::new(dir.path(), 1);
    assert_eq!(
        reopened.recover().unwrap(),
        SpoolRecoveryReport {
            removed_temp_files: 1,
            quarantined_invalid: 1,
            evicted_overflow: 1,
            remaining: 1,
        }
    );
    assert!(!temp.exists());
    assert!(!corrupt.exists());
    let rejected = paths(&dir.path().join("rejected"));
    assert_eq!(rejected.len(), 1);
    assert!(rejected[0]
        .file_name()
        .unwrap()
        .to_string_lossy()
        .ends_with("-broken.json"));
    assert_eq!(fs::read(&rejected[0]).unwrap(), b"{broken");
    assert!(!entries[0].0.exists());
    assert!(entries[1].0.is_file());
    assert_eq!(reopened.dequeue().unwrap(), Some(entries[1].1.clone()));
    assert_eq!(reopened.dequeue().unwrap(), None);
}

#[test]
fn bounded_enqueue_evicts_the_smallest_actual_path() {
    let dir = tempfile::tempdir().unwrap();
    let queue = SpoolQueue::new(dir.path(), 2);
    let entries = enqueue_sorted(&queue, &["ONE/GBP", "TWO/GBP", "THREE/GBP"]);
    assert_eq!(queue.len(), 2);
    assert_eq!(
        paths(dir.path()),
        vec![entries[1].0.clone(), entries[2].0.clone()]
    );
    for (_, doc) in entries.into_iter().skip(1) {
        assert_eq!(queue.dequeue().unwrap(), Some(doc));
    }
    assert!(queue.is_empty());
}

#[test]
fn invalid_enqueue_preserves_input_and_full_queue() {
    let dir = tempfile::tempdir().unwrap();
    let queue = SpoolQueue::new(dir.path(), 1);
    let entries = enqueue_sorted(&queue, &["TEST/GBP"]);
    let (path, valid) = &entries[0];
    let before = fs::read(path).unwrap();
    let mut invalid = document("MOCK/GBP");
    invalid.rationale.clear();
    let original = invalid.clone();
    let error = invalid.validate().unwrap_err();
    assert_eq!(queue.enqueue(&invalid).unwrap_err(), error);
    assert_eq!(invalid, original);
    assert_eq!(paths(dir.path()), vec![path.clone()]);
    assert_eq!(fs::read(path).unwrap(), before);
    assert_eq!(queue.dequeue().unwrap(), Some(valid.clone()));
}
