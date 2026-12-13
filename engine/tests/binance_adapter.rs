use ballast_engine::adapter::binance::{
    BinanceAdapter, BINANCE_MAX_OUTBOUND_MSGS_PER_SEC, BINANCE_MAX_SESSION_HOURS,
    BINANCE_PING_INTERVAL_SECS,
};
use ballast_engine::transport::TokenBucketRateLimiter;
use ballast_engine::{
    AdapterError, AdapterRegistry, CandleInterval, MarketDataAdapter, QuotePolicy, Symbol, Venue,
};
use std::time::Duration;

#[test]
fn binance_adapter_capabilities_and_no_gbp_policy() {
    let reg = AdapterRegistry::with_builtin();
    let adapter = reg.create("binance").unwrap();
    assert_eq!(adapter.venue(), Venue::Binance);
    assert!(!adapter.capabilities().has_gbp_pairs);
    assert_eq!(adapter.capabilities().quote_policy, QuotePolicy::UsdtOnly);
    assert_eq!(
        adapter.capabilities().max_outbound_msgs_per_sec,
        BINANCE_MAX_OUTBOUND_MSGS_PER_SEC
    );
    assert_eq!(BINANCE_PING_INTERVAL_SECS, 20);
    assert_eq!(BINANCE_MAX_SESSION_HOURS, 24);

    let btc_usdt = Symbol::parse("BTC/USDT").unwrap();
    assert_eq!(adapter.to_native_symbol(&btc_usdt).unwrap(), "btcusdt");
    assert_eq!(adapter.from_native_symbol("BTCUSDT").unwrap(), btc_usdt);

    let btc_gbp = Symbol::parse("BTC/GBP").unwrap();
    assert!(matches!(
        adapter.to_native_symbol(&btc_gbp),
        Err(AdapterError::Unsupported(_))
    ));
}

#[test]
fn binance_parses_combined_streams_and_detects_depth_gap() {
    let mut adapter = BinanceAdapter::new();
    let trade = r#"{"stream":"btcusdt@trade","data":{"e":"trade","E":1765562400000,"s":"BTCUSDT","p":"95000.00","q":"0.01","T":1765562400000,"m":false}}"#;
    let kline = r#"{"stream":"btcusdt@kline_5m","data":{"e":"kline","E":1765562400000,"s":"BTCUSDT","k":{"t":1765562400000,"T":1765562700000,"s":"BTCUSDT","i":"5m","o":"95000","c":"95050","h":"95100","l":"94950","v":"10.5","x":true}}}"#;
    let depth = r#"{"stream":"btcusdt@depth@100ms","data":{"e":"depthUpdate","E":1765562400000,"s":"BTCUSDT","U":100,"u":101,"b":[["95000.00","1.0"]],"a":[["95010.00","1.0"]]}}"#;

    for frame in [trade, kline] {
        assert!(!adapter.parse_ws_message(frame).unwrap().is_empty());
    }

    // depthUpdate before snapshot -> Desync.
    assert!(matches!(
        adapter.parse_ws_message(depth),
        Err(AdapterError::Desync(_))
    ));

    // Seed snapshot -> valid depthUpdate -> stale depthUpdate ignored -> gap Desync.
    adapter.apply_depth_snapshot(&Symbol::parse("BTC/USDT").unwrap(), 99, vec![], vec![]);
    assert_eq!(adapter.parse_ws_message(depth).unwrap().len(), 1);
    assert!(adapter.parse_ws_message(depth).unwrap().is_empty());
    let gap = r#"{"stream":"btcusdt@depth@100ms","data":{"e":"depthUpdate","E":1765562400000,"s":"BTCUSDT","U":105,"u":106,"b":[],"a":[]}}"#;
    assert!(matches!(
        adapter.parse_ws_message(gap),
        Err(AdapterError::Desync(_))
    ));

    let shutdown = r#"{"event":"serverShutdown"}"#;
    assert!(matches!(
        adapter.parse_ws_message(shutdown),
        Err(AdapterError::Reconnect(_))
    ));

    adapter.last_update_id = Some(100);
    assert!(adapter.check_depth_sequence(101, 102).is_ok());
    assert!(matches!(
        adapter.check_depth_sequence(105, 106),
        Err(AdapterError::Desync(_))
    ));

    let subs = adapter
        .subscribe_messages(&[Symbol::parse("BTC/USDT").unwrap()], &[CandleInterval::M5])
        .unwrap();
    assert!(subs[0].contains("btcusdt@kline_5m"));
}

#[test]
fn binance_http_status_mapping() {
    assert!(matches!(
        BinanceAdapter::map_http_status(451, None),
        AdapterError::Unsupported(_)
    ));
    assert!(matches!(
        BinanceAdapter::map_http_status(418, None),
        AdapterError::RateLimited { .. }
    ));
    assert!(matches!(
        BinanceAdapter::map_http_status(429, Some(5)),
        AdapterError::RateLimited {
            retry_after: Some(d),
            ..
        } if d == Duration::from_secs(5)
    ));
}

#[tokio::test]
async fn binance_rate_limiter_delays_sixth_message_in_one_second() {
    let limiter = TokenBucketRateLimiter::new(BINANCE_MAX_OUTBOUND_MSGS_PER_SEC);
    let t0 = tokio::time::Instant::now();
    for _ in 0..6 {
        limiter.acquire().await;
    }
    assert!(t0.elapsed() >= Duration::from_millis(150));
}
