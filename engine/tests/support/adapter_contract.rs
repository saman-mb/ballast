//! Shared adapter contract assertions used by per-venue adapter tests.

use ballast_engine::{AdapterError, CandleInterval, MarketDataAdapter, Symbol};

pub fn assert_adapter_contract(adapter: &dyn MarketDataAdapter, sample_ws_frames: &[&str]) {
    assert!(!adapter.name().is_empty());
    assert!(!adapter.ws_url().is_empty());

    let caps = adapter.capabilities();
    assert!(caps.max_outbound_msgs_per_sec > 0);

    let sym = Symbol::parse("BTC/USD").unwrap();
    if let Ok(native) = adapter.to_native_symbol(&sym) {
        let round_trip = adapter.from_native_symbol(&native).unwrap();
        assert_eq!(round_trip, sym);
    }

    let subs = adapter
        .subscribe_messages(&[sym], &[CandleInterval::M5])
        .unwrap();
    assert!(!subs.is_empty());

    let mut parsed_count = 0usize;
    for frame in sample_ws_frames {
        let events = adapter.parse_ws_message(frame).unwrap();
        parsed_count += events.len();
    }
    assert!(parsed_count > 0);

    let err = adapter.parse_ws_message("{not-valid-json");
    assert!(matches!(
        err,
        Err(AdapterError::Transient(_) | AdapterError::Desync(_))
    ));
}
