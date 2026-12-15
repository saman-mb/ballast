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
    let urls = adapter
        .paginate_candle_urls(&sym, 1_700_000_000, 1_700_300_000, 300)
        .unwrap();
    assert!(urls.len() >= 2);
    assert!(urls[0].contains("ETH-GBP"));
    assert!(urls[0].contains("FIVE_MINUTE"));
    assert!(adapter
        .paginate_candle_urls(&sym, 1_700_000_000, 1_700_300_000, 14_400)
        .is_err());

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

#[test]
fn coinbase_level2_and_candle_rollover() {
    let adapter = CoinbaseAdapter::new();
    let l2 = r#"{"channel":"level2","timestamp":"2026-12-13T12:00:00Z","events":[{"type":"snapshot","product_id":"BTC-GBP","updates":[{"side":"bid","price_level":"50000.0","new_quantity":"1.5"},{"side":"ask","price_level":"50010.0","new_quantity":"2.0"}]}]}"#;
    let evs = adapter.parse_ws_message(l2).unwrap();
    assert!(matches!(evs.as_slice(), [MarketEvent::BookSnapshot { .. }]));

    let c1 = r#"{"channel":"candles","timestamp":"2026-12-13T12:00:00Z","events":[{"type":"update","candles":[{"product_id":"BTC-GBP","start":"1700000000","open":"100","high":"105","low":"99","close":"104","volume":"10"}]}]}"#;
    let c2 = r#"{"channel":"candles","timestamp":"2026-12-13T12:05:00Z","events":[{"type":"update","candles":[{"product_id":"BTC-GBP","start":"1700000300","open":"104","high":"106","low":"103","close":"105","volume":"12"}]}]}"#;
    let ev1 = adapter.parse_ws_message(c1).unwrap();
    assert!(matches!(
        ev1.as_slice(),
        [MarketEvent::Candle { closed: false, .. }]
    ));
    let ev2 = adapter.parse_ws_message(c2).unwrap();
    assert!(ev2
        .iter()
        .any(|e| matches!(e, MarketEvent::Candle { closed: true, .. })));
}

#[tokio::test]
async fn coinbase_subscribe_includes_heartbeats_within_timeout() {
    use futures_util::StreamExt;
    use tokio::net::TcpListener;
    use tokio_tungstenite::accept_async;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let adapter = CoinbaseAdapter::new();
    let frames = adapter
        .subscribe_messages(&[Symbol::parse("BTC/GBP").unwrap()], &[CandleInterval::M5])
        .unwrap();
    assert!(frames.iter().any(|f| f.contains("heartbeats")));

    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut ws = accept_async(stream).await.unwrap();
        let msg = tokio::time::timeout(Duration::from_secs(2), ws.next())
            .await
            .expect("subscribe must arrive within 2s")
            .unwrap()
            .unwrap();
        assert!(msg.to_text().unwrap().contains("heartbeats"));
    });

    let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}"))
        .await
        .unwrap();
    use futures_util::SinkExt;
    ws.send(tokio_tungstenite::tungstenite::Message::Text(
        frames[0].clone().into(),
    ))
    .await
    .unwrap();
    let _ = server.await;
}

/// Coinbase requires subscribe frames to arrive within 5 seconds and always
/// include the `heartbeats` channel. The negative tests below pin both halves
/// of that contract.
const COINBASE_SUBSCRIBE_DEADLINE: Duration = Duration::from_secs(5);

fn coinbase_subscribe_contract(frames: &[String]) -> Result<(), String> {
    if frames.is_empty() {
        return Err("coinbase subscribe emitted no frames".to_owned());
    }
    let mut has_heartbeats = false;
    for frame in frames {
        let v: serde_json::Value = serde_json::from_str(frame)
            .map_err(|e| format!("invalid coinbase subscribe json: {e}"))?;
        if v["type"] != "subscribe" {
            return Err(format!("non-subscribe frame: {frame}"));
        }
        if v["channel"] == "heartbeats" {
            has_heartbeats = true;
        }
    }
    if !has_heartbeats {
        return Err("coinbase subscribe frames omit the heartbeats channel".to_owned());
    }
    Ok(())
}

#[test]
fn coinbase_subscribe_contract_rejects_omitted_heartbeats() {
    let adapter = CoinbaseAdapter::new();
    let frames = adapter
        .subscribe_messages(&[Symbol::parse("BTC/GBP").unwrap()], &[CandleInterval::M5])
        .unwrap();
    coinbase_subscribe_contract(&frames).unwrap();

    let without_heartbeats: Vec<String> = frames
        .into_iter()
        .filter(|f| {
            serde_json::from_str::<serde_json::Value>(f)
                .map(|v| v["channel"] != "heartbeats")
                .unwrap_or(true)
        })
        .collect();
    let err = coinbase_subscribe_contract(&without_heartbeats).unwrap_err();
    assert!(err.contains("heartbeats"), "unexpected error: {err}");
}

#[tokio::test]
async fn coinbase_subscribe_arriving_after_5s_fails() {
    use futures_util::SinkExt;
    use tokio_tungstenite::tungstenite::Message;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut ws = accept_async(stream).await.unwrap();
        tokio::time::timeout(COINBASE_SUBSCRIBE_DEADLINE, ws.next())
            .await
            .is_ok()
    });

    let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}"))
        .await
        .unwrap();
    let adapter = CoinbaseAdapter::new();
    let frames = adapter
        .subscribe_messages(&[Symbol::parse("BTC/GBP").unwrap()], &[CandleInterval::M5])
        .unwrap();
    // Violate the 5-second subscribe timeout on purpose.
    tokio::time::sleep(COINBASE_SUBSCRIBE_DEADLINE + Duration::from_millis(50)).await;
    let _ = ws.send(Message::Text(frames[0].clone().into())).await;

    let accepted = server.await.unwrap();
    assert!(
        !accepted,
        "a subscribe arriving after the 5s deadline must fail"
    );
}

#[tokio::test]
async fn coinbase_subscribe_contract_accepts_production_frames() {
    let adapter = CoinbaseAdapter::new();
    let frames = adapter
        .subscribe_messages(&[Symbol::parse("BTC/GBP").unwrap()], &[CandleInterval::M5])
        .unwrap();
    coinbase_subscribe_contract(&frames).unwrap();
    assert!(frames
        .iter()
        .any(|f| f.contains(r#""channel":"heartbeats""#)));
}

#[test]
fn coinbase_trade_side_identifies_the_maker_and_ignores_snapshots() {
    let adapter = CoinbaseAdapter::new();
    let frame = r#"{"channel":"market_trades","timestamp":"2026-01-01T00:00:00Z","events":[{"type":"update","trades":[{"product_id":"BTC-GBP","side":"BUY","price":"100","size":"1"}]}]}"#;
    assert!(matches!(
        adapter.parse_ws_message(frame).unwrap()[0],
        MarketEvent::Trade {
            is_buyer_maker: true,
            ..
        }
    ));
    assert!(adapter
        .parse_ws_message(&frame.replace("BUY", "UNKNOWN"))
        .is_err());
    assert!(adapter
        .parse_ws_message(&frame.replace("update", "snapshot"))
        .unwrap()
        .is_empty());
}

#[test]
fn coinbase_sequence_gap_invalidates_level2() {
    let adapter = CoinbaseAdapter::new();
    let frame = r#"{"channel":"l2_data","sequence_num":12,"timestamp":"2026-01-01T00:00:00Z","events":[{"type":"snapshot","product_id":"BTC-GBP","updates":[{"side":"bid","price_level":"99","new_quantity":"2"}]}]}"#;
    adapter.parse_ws_message(frame).unwrap();
    let gap = frame.replace("snapshot", "update").replace(":12,", ":14,");
    assert!(matches!(
        adapter.parse_ws_message(&gap),
        Err(ballast_engine::AdapterError::Desync(_))
    ));
}

#[test]
fn interleaved_public_channels_advance_the_same_wire_sequence() {
    let adapter = CoinbaseAdapter::default();
    let frames = [
        r#"{"channel":"l2_data","sequence_num":0,"events":[{"type":"snapshot","product_id":"ETH-USD","updates":[]}]}"#,
        r#"{"channel":"subscriptions","sequence_num":1,"events":[]}"#,
        r#"{"channel":"ticker","sequence_num":2,"events":[]}"#,
        r#"{"channel":"heartbeats","sequence_num":3,"events":[]}"#,
        r#"{"channel":"l2_data","sequence_num":4,"events":[{"type":"update","product_id":"ETH-USD","updates":[]}]}"#,
    ];
    for frame in frames {
        adapter.parse_ws_message(frame).unwrap();
    }
    assert!(adapter
        .parse_ws_message(r#"{"channel":"ticker","sequence_num":6,"events":[]}"#)
        .is_err());
    adapter.reset_session();
    adapter.parse_ws_message(frames[0]).unwrap();
}
