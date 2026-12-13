use ballast_engine::adapter::kraken::{KrakenAdapter, KrakenBookDepth, KRAKEN_MAX_OHLC_CANDLES};
use ballast_engine::{
    AdapterError, AdapterRegistry, CandleInterval, MarketDataAdapter, MarketEvent, Symbol, Venue,
};
use crc32fast::Hasher;
use rust_decimal::Decimal;
use std::str::FromStr;

#[test]
fn kraken_adapter_passes_contract_and_symbol_normalization() {
    let reg = AdapterRegistry::with_builtin();
    let adapter = reg.create("kraken").unwrap();
    assert_eq!(adapter.venue(), Venue::Kraken);
    assert!(adapter.capabilities().has_gbp_pairs);
    assert!(adapter.capabilities().supports_l2_checksum);
    assert_eq!(adapter.capabilities().max_candles_per_request, 720);

    let btc_usd = Symbol::parse("BTC/USD").unwrap();
    assert_eq!(adapter.to_native_symbol(&btc_usd).unwrap(), "XBT/USD");
    assert_eq!(adapter.from_native_symbol("XBT/USD").unwrap(), btc_usd);

    let btc_gbp = Symbol::parse("BTC/GBP").unwrap();
    assert_eq!(adapter.to_native_symbol(&btc_gbp).unwrap(), "XBT/GBP");
    assert_eq!(adapter.from_native_symbol("XBT/GBP").unwrap(), btc_gbp);

    let ticker = r#"{"channel":"ticker","type":"update","data":[{"symbol":"XBT/USD","bid":"95000.0","ask":"95001.0","last":"95000.5","timestamp":"2026-12-12T18:00:00Z"}]}"#;
    let trade = r#"{"channel":"trade","type":"update","data":[{"symbol":"XBT/USD","price":"95000.5","qty":"0.01","side":"buy","timestamp":"2026-12-12T18:00:01Z"}]}"#;
    let ohlc = r#"{"channel":"ohlc","type":"update","data":[{"symbol":"XBT/USD","interval":5,"interval_begin":"2026-12-12T18:00:00Z","timestamp":"2026-12-12T18:05:00Z","open":"95000","high":"95100","low":"94900","close":"95050","volume":"12.3","closed":true}]}"#;

    for frame in [ticker, trade, ohlc] {
        assert!(!adapter.parse_ws_message(frame).unwrap().is_empty());
    }
    assert!(matches!(
        adapter.parse_ws_message(r#"{"method":"pong"}"#).unwrap()[0],
        MarketEvent::Heartbeat { .. }
    ));
}

#[test]
fn kraken_asset_pairs_and_ohlc_cap() {
    let adapter = KrakenAdapter::new(KrakenBookDepth::D25);
    let raw = include_str!("fixtures/kraken/asset_pairs.json");
    let metas = adapter.parse_instrument_meta(raw).unwrap();
    assert_eq!(metas.len(), 2);
    assert_eq!(metas[0].symbol.as_str(), "BTC/GBP");
    assert_eq!(metas[0].order_min, Decimal::from_str("0.0001").unwrap());
    assert_eq!(metas[0].cost_min, Decimal::from_str("0.50").unwrap());
    assert_eq!(metas[0].tick_decimals, 1);
    assert_eq!(metas[0].lot_decimals, 8);

    let url = adapter.ohlc_url(&Symbol::parse("BTC/USD").unwrap(), CandleInterval::M5, 5000);
    assert!(url.contains(&format!("count={KRAKEN_MAX_OHLC_CANDLES}")));
}

#[test]
fn kraken_book_checksum_valid_and_desync_on_mismatch() {
    let mut hasher = Hasher::new();
    hasher.update(b"9500101595000025");
    let valid = hasher.finalize();

    assert!(KrakenAdapter::verify_book_checksum(
        &[("95001.0", "1.5")],
        &[("95000.0", "2.5")],
        valid,
    )
    .is_ok());

    let err = KrakenAdapter::verify_book_checksum(
        &[("95001.0", "1.5")],
        &[("95000.0", "2.5")],
        valid.wrapping_add(1),
    )
    .unwrap_err();
    assert!(matches!(err, AdapterError::Desync(_)));

    let subs_d10 = KrakenAdapter::new(KrakenBookDepth::D10)
        .subscribe_messages(&[Symbol::parse("BTC/USD").unwrap()], &[CandleInterval::M5])
        .unwrap();
    assert!(subs_d10.iter().any(|m| m.contains(r#""depth":10"#)));

    let subs_d25 = KrakenAdapter::new(KrakenBookDepth::D25)
        .subscribe_messages(&[Symbol::parse("BTC/USD").unwrap()], &[CandleInterval::M5])
        .unwrap();
    assert!(subs_d25.iter().any(|m| m.contains(r#""depth":25"#)));

    // Drive snapshot -> valid delta -> bad-checksum delta through parse_ws_message.
    let adapter = KrakenAdapter::new(KrakenBookDepth::D10);
    let snap = format!(
        r#"{{"channel":"book","type":"snapshot","data":[{{"symbol":"XBT/USD","bids":[{{"price":"95000.0","qty":"2.5"}}],"asks":[{{"price":"95001.0","qty":"1.5"}}],"checksum":{valid},"timestamp":"2026-12-12T18:00:00Z"}}]}}"#
    );
    assert!(adapter.parse_ws_message(&snap).is_ok());

    let mut hasher2 = Hasher::new();
    hasher2.update(b"9500101595000030");
    let valid2 = hasher2.finalize();
    let delta_ok = format!(
        r#"{{"channel":"book","type":"update","data":[{{"symbol":"XBT/USD","bids":[{{"price":"95000.0","qty":"3.0"}}],"asks":[],"checksum":{valid2},"timestamp":"2026-12-12T18:00:01Z"}}]}}"#
    );
    assert!(adapter.parse_ws_message(&delta_ok).is_ok());

    let delta_bad = format!(
        r#"{{"channel":"book","type":"update","data":[{{"symbol":"XBT/USD","bids":[{{"price":"95000.0","qty":"3.0"}}],"asks":[],"checksum":{},"timestamp":"2026-12-12T18:00:02Z"}}]}}"#,
        valid2.wrapping_add(1)
    );
    assert!(matches!(
        adapter.parse_ws_message(&delta_bad),
        Err(AdapterError::Desync(_))
    ));
}

#[tokio::test]
#[ignore = "opt-in live public Kraken endpoint smoke test"]
async fn kraken_live_public_asset_pairs_smoke() {
    let client = ballast_engine::transport::PublicHttpClient::new(2).unwrap();
    let body = client
        .get_text("https://api.kraken.com/0/public/AssetPairs?pair=XBTUSD")
        .await
        .unwrap();
    let adapter = KrakenAdapter::default();
    let metas = adapter.parse_instrument_meta(&body).unwrap();
    assert!(!metas.is_empty());
}
