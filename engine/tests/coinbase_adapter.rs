use ballast_engine::adapter::coinbase::CoinbaseAdapter;
use ballast_engine::{
    AdapterRegistry, CandleInterval, MarketDataAdapter, MarketEvent, Symbol, Venue,
};
use futures_util::StreamExt;
use std::time::{Duration, Instant};
use tokio::net::TcpListener;
use tokio_tungstenite::accept_async;

#[test]
fn coinbase_adapter_passes_contract_and_symbol_mapping() {
    let reg = AdapterRegistry::with_builtin();
    let adapter = reg.create("coinbase_advanced").unwrap();
    assert_eq!(adapter.venue(), Venue::CoinbaseAdvanced);
    assert!(adapter.capabilities().has_gbp_pairs);
    assert_eq!(adapter.capabilities().max_candles_per_request, 350);

    let btc_gbp = Symbol::parse("BTC/GBP").unwrap();
    assert_eq!(adapter.to_native_symbol(&btc_gbp).unwrap(), "BTC-GBP");
    assert_eq!(adapter.from_native_symbol("BTC-GBP").unwrap(), btc_gbp);

    let hb = r#"{"channel":"heartbeats","timestamp":"2026-12-12T18:00:00Z","events":[]}"#;
    let ticker = r#"{"channel":"ticker","timestamp":"2026-12-12T18:00:00Z","events":[{"tickers":[{"product_id":"BTC-GBP","price":"75000.00","best_bid":"74999.00","best_ask":"75001.00"}]}]}"#;
    let trade = r#"{"channel":"market_trades","timestamp":"2026-12-12T18:00:00Z","events":[{"trades":[{"product_id":"BTC-GBP","price":"75000.00","size":"0.01","side":"BUY","time":"2026-12-12T18:00:00Z"}]}]}"#;
    let candle = r#"{"channel":"candles","timestamp":"2026-12-12T18:05:00Z","events":[{"candles":[{"product_id":"BTC-GBP","start":"1765562400","open":"75000","high":"75100","low":"74900","close":"75050","volume":"5.2"}]}]}"#;

    assert!(matches!(
        adapter.parse_ws_message(hb).unwrap()[0],
        MarketEvent::Heartbeat { .. }
    ));
    for f in [ticker, trade, candle] {
        assert!(!adapter.parse_ws_message(f).unwrap().is_empty());
    }
}

#[test]
fn coinbase_rest_pagination_and_cache_window() {
    let mut adapter = CoinbaseAdapter::new();
    let sym = Symbol::parse("ETH/GBP").unwrap();
    let urls = adapter.paginate_candle_urls(&sym, 1_700_000_000, 1_700_300_000, 300);
    assert!(urls.len() >= 2);
    assert!(urls[0].contains("ETH-GBP"));

    let t0 = Instant::now();
    assert!(adapter.can_fetch_candles(t0));
    assert!(!adapter.can_fetch_candles(t0 + Duration::from_millis(500)));
    assert!(adapter.can_fetch_candles(t0 + Duration::from_secs(1)));
}

#[tokio::test]
async fn coinbase_subscribe_sent_within_5s_with_heartbeats() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut ws = accept_async(stream).await.unwrap();
        let first = tokio::time::timeout(Duration::from_secs(5), ws.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        first.to_text().unwrap().to_owned()
    });

    let adapter = CoinbaseAdapter::new();
    let subs = adapter
        .subscribe_messages(&[Symbol::parse("BTC/GBP").unwrap()], &[CandleInterval::M5])
        .unwrap();
    assert!(subs.iter().any(|s| s.contains(r#""heartbeats""#)));

    let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}"))
        .await
        .unwrap();
    use futures_util::SinkExt;
    ws.send(tokio_tungstenite::tungstenite::Message::Text(
        subs[0].clone().into(),
    ))
    .await
    .unwrap();

    let received = server.await.unwrap();
    assert!(received.contains(r#""heartbeats""#));
}
