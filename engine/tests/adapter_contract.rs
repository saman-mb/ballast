use ballast_engine::adapter::mock::FixtureMockAdapter;
use ballast_engine::{
    validate_signal, AdapterError, AdapterRegistry, Allowlist, Broker, BrokerError, CandleInterval,
    KillSwitch, MarketDataAdapter, MarketEvent, PaperBroker, Side, Signal, SignalReject, Symbol,
    Venue,
};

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

#[test]
fn mock_adapter_passes_generic_contract_suite() {
    let registry = AdapterRegistry::with_builtin();
    assert!(registry.registered_names().contains(&"mock"));
    let adapter = registry.create("mock").unwrap();

    let tick = r#"{"event_type":"tick","symbol":"BTC/USD","timestamp":"2026-12-12T18:00:00Z","bid":"95000.00","ask":"95001.00","last":"95000.50"}"#;
    let candle = r#"{"event_type":"candle","symbol":"BTC/USD","interval":"m5","open_time":"2026-12-12T18:00:00Z","close_time":"2026-12-12T18:05:00Z","open":"95000","high":"95100","low":"94950","close":"95050","volume":"12.5","closed":true}"#;
    assert_adapter_contract(adapter.as_ref(), &[tick, candle]);

    let parsed = adapter.parse_ws_message(candle).unwrap();
    assert!(matches!(
        &parsed[0],
        MarketEvent::Candle { closed: true, .. }
    ));
    let _ = FixtureMockAdapter::new();
}

#[test]
fn symbol_validates_canonical_base_quote_pattern() {
    assert!(Symbol::parse("BTC/USD").is_ok());
    assert!(Symbol::parse("SOL1/USDT").is_ok());
    assert!(Symbol::parse("btc/usd").is_err());
    assert!(Symbol::parse("BTC-USD").is_err());
    assert!(Symbol::parse("BTC/USD/EUR").is_err());
    assert!(Symbol::parse("TOOLONGBASENAME/USD").is_err());
}

#[test]
fn binance_venue_is_rejected_by_validate_signal_as_non_paper() {
    let allowlist = Allowlist::example_liquid_crypto();
    let kill_switch = KillSwitch::clear("paper validation").unwrap();
    let signal = Signal {
        signal_id: "sig-binance".to_owned(),
        symbol: "BTC/USD".to_owned(),
        side: Side::Buy,
        venue: Venue::Binance,
    };
    assert_eq!(
        validate_signal(&signal, &allowlist, &kill_switch),
        Err(SignalReject::VenueNotPaper)
    );
}

#[test]
fn paper_broker_cancel_and_open_orders_remain_not_implemented_in_m0() {
    let broker = PaperBroker::default();
    assert!(matches!(
        broker.cancel("ord-1"),
        Err(BrokerError::NotFound(_))
    ));
    assert!(broker.open_orders().unwrap().is_empty());
}
