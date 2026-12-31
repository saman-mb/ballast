use ballast_engine::adapter::kraken::{KrakenAdapter, KrakenBookDepth, KRAKEN_MAX_OHLC_CANDLES};
use ballast_engine::{
    AdapterError, AdapterRegistry, CandleInterval, MarketDataAdapter, MarketEvent, Symbol, Venue,
};
use crc32fast::Hasher;
use rust_decimal::Decimal;
use std::str::FromStr;

#[path = "support/adapter_contract.rs"]
mod adapter_contract;

use adapter_contract::assert_adapter_contract;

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

    assert_adapter_contract(adapter.as_ref(), &[ticker, trade, ohlc]);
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

#[tokio::test]
async fn kraken_ws_crc32_desync_triggers_reconnect_resync() {
    use ballast_engine::adapter::kraken::KrakenAdapter;
    use ballast_engine::adapter::MarketDataAdapter;
    use ballast_engine::domain::MarketEvent;
    use ballast_engine::transport::{run_public_ws_loop, BackoffPolicy, WsTransportConfig};
    use futures_util::{SinkExt, StreamExt};
    use std::sync::Arc;
    use std::time::Duration;
    use tokio::net::TcpListener;
    use tokio::sync::{mpsc, watch};
    use tokio_tungstenite::accept_async;
    use tokio_tungstenite::tungstenite::Message;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let server = tokio::spawn(async move {
        // Conn 1: send snapshot with bad checksum -> triggers Desync reconnect.
        let (stream1, _) = listener.accept().await.unwrap();
        let mut ws1 = accept_async(stream1).await.unwrap();
        let _ = ws1.next().await;
        let bad_snap = r#"{"channel":"book","type":"snapshot","data":[{"symbol":"BTC/GBP","bids":[{"price":"50000.0","qty":"1.0"}],"asks":[{"price":"50010.0","qty":"1.0"}],"checksum":12345}]}"#;
        let _ = ws1.send(Message::Text(bad_snap.into())).await;
        tokio::time::sleep(Duration::from_millis(50)).await;

        // Conn 2: send valid trade after resync reconnect.
        let (stream2, _) = listener.accept().await.unwrap();
        let mut ws2 = accept_async(stream2).await.unwrap();
        let _ = ws2.next().await;
        // Both frames pass the untimed parser. Only the second had closed on receipt.
        for start in ["2099-12-12T18:00:00Z", "2020-12-12T18:00:00Z"] {
            let mut bar = ws_ohlc(start, 102);
            bar["closed"] = true.into();
            ws2.send(Message::Text(ws_frame(&[bar]).into()))
                .await
                .unwrap();
        }
        let trade = r#"{"channel":"trade","type":"update","data":[{"symbol":"BTC/GBP","price":"50005.0","qty":"0.1","side":"buy","timestamp":"2026-12-13T12:00:00Z"}]}"#;
        let _ = ws2.send(Message::Text(trade.into())).await;
        tokio::time::sleep(Duration::from_millis(100)).await;
    });

    let adapter: Arc<dyn MarketDataAdapter> = Arc::new(KrakenAdapter::new(
        ballast_engine::adapter::kraken::KrakenBookDepth::D10,
    ));
    let (ev_tx, mut ev_rx) = mpsc::channel(16);
    let (sd_tx, sd_rx) = watch::channel(false);
    let cfg = WsTransportConfig {
        url: format!("ws://{addr}"),
        subscribe_frames: vec![r#"{"method":"subscribe"}"#.to_owned()],
        ping_frame: None,
        backoff: BackoffPolicy {
            base: Duration::from_millis(10),
            max: Duration::from_millis(50),
            max_jitter_ms: 0,
        },
        ping_interval: Duration::from_secs(30),
        stale_timeout: Duration::from_secs(5),
        require_book_resync: true,
        book_resync: None,
        max_session_duration: None,
    };
    let h = tokio::spawn(run_public_ws_loop(cfg, adapter, ev_tx, sd_rx));

    let mut closes = Vec::new();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match ev_rx.recv().await.unwrap() {
                MarketEvent::Candle {
                    close_time,
                    closed: true,
                    ..
                } => closes.push(close_time),
                MarketEvent::Trade { .. } => break,
                _ => {}
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(
        closes,
        ["2020-12-12T18:05:00Z"
            .parse::<chrono::DateTime<chrono::Utc>>()
            .unwrap()]
    );
    let _ = sd_tx.send(true);
    let _ = h.await;
    let _ = server.await;
}

fn kraken_checksum_for(asks: &[(&str, &str)], bids: &[(&str, &str)]) -> u32 {
    let mut payload = String::new();
    for (p, q) in asks.iter().take(10) {
        for raw in [p, q] {
            let stripped: String = raw.chars().filter(|&c| c != '.').collect();
            payload.push_str(stripped.trim_start_matches('0'));
        }
    }
    for (p, q) in bids.iter().take(10) {
        for raw in [p, q] {
            let stripped: String = raw.chars().filter(|&c| c != '.').collect();
            payload.push_str(stripped.trim_start_matches('0'));
        }
    }
    let mut hasher = Hasher::new();
    hasher.update(payload.as_bytes());
    hasher.finalize()
}

#[tokio::test]
async fn kraken_require_book_resync_drops_deltas_after_checksum_desync_until_snapshot() {
    use ballast_engine::transport::{run_public_ws_loop, BackoffPolicy, WsTransportConfig};
    use futures_util::{SinkExt, StreamExt};
    use std::sync::Arc;
    use std::time::Duration;
    use tokio::net::TcpListener;
    use tokio::sync::{mpsc, watch};
    use tokio_tungstenite::accept_async;
    use tokio_tungstenite::tungstenite::Message;

    let c_snap = kraken_checksum_for(&[("95001.0", "1.5")], &[("95000.0", "2.5")]);
    let c_pre = kraken_checksum_for(&[("95001.0", "1.5")], &[("95000.0", "3.5")]);
    let c_post = kraken_checksum_for(&[("95001.0", "1.5")], &[("95000.0", "4.0")]);
    let snap = |ts: &str, c: u32| {
        format!(
            r#"{{"channel":"book","type":"snapshot","data":[{{"symbol":"XBT/USD","bids":[{{"price":"95000.0","qty":"2.5"}}],"asks":[{{"price":"95001.0","qty":"1.5"}}],"checksum":{c},"timestamp":"{ts}"}}]}}"#
        )
    };
    let delta = |ts: &str, qty: &str, c: u32| {
        format!(
            r#"{{"channel":"book","type":"update","data":[{{"symbol":"XBT/USD","bids":[{{"price":"95000.0","qty":"{qty}"}}],"asks":[],"checksum":{c},"timestamp":"{ts}"}}]}}"#
        )
    };

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        // Conn 1: good snapshot, then a delta with a bad checksum -> Desync.
        let (stream1, _) = listener.accept().await.unwrap();
        let mut ws1 = accept_async(stream1).await.unwrap();
        let _ = ws1.next().await;
        let _ = ws1
            .send(Message::Text(snap("2026-12-12T18:00:00Z", c_snap).into()))
            .await;
        let _ = ws1
            .send(Message::Text(
                delta("2026-12-12T18:00:01Z", "3.0", c_snap.wrapping_add(1)).into(),
            ))
            .await;
        tokio::time::sleep(Duration::from_millis(50)).await;

        // Conn 2: a valid delta BEFORE any snapshot (must be gated out), then a
        // fresh snapshot, then a valid delta (must be emitted).
        let (stream2, _) = listener.accept().await.unwrap();
        let mut ws2 = accept_async(stream2).await.unwrap();
        let _ = ws2.next().await;
        let _ = ws2
            .send(Message::Text(
                delta("2026-12-12T18:00:05Z", "3.5", c_pre).into(),
            ))
            .await;
        tokio::time::sleep(Duration::from_millis(20)).await;
        let _ = ws2
            .send(Message::Text(snap("2026-12-12T18:01:00Z", c_snap).into()))
            .await;
        let _ = ws2
            .send(Message::Text(
                delta("2026-12-12T18:01:05Z", "4.0", c_post).into(),
            ))
            .await;
        tokio::time::sleep(Duration::from_millis(100)).await;
    });

    let adapter: Arc<dyn MarketDataAdapter> = Arc::new(KrakenAdapter::new(KrakenBookDepth::D10));
    let (ev_tx, mut ev_rx) = mpsc::channel(32);
    let (sd_tx, sd_rx) = watch::channel(false);
    let cfg = WsTransportConfig {
        url: format!("ws://{addr}"),
        subscribe_frames: vec![r#"{"method":"subscribe"}"#.to_owned()],
        ping_frame: None,
        backoff: BackoffPolicy {
            base: Duration::from_millis(10),
            max: Duration::from_millis(30),
            max_jitter_ms: 0,
        },
        ping_interval: Duration::from_secs(30),
        stale_timeout: Duration::from_secs(5),
        require_book_resync: true,
        book_resync: None,
        max_session_duration: None,
    };
    let handle = tokio::spawn(run_public_ws_loop(cfg, adapter, ev_tx, sd_rx));

    let mut snapshots = Vec::new();
    let mut deltas = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < deadline {
        match tokio::time::timeout(Duration::from_millis(300), ev_rx.recv()).await {
            Ok(Some(MarketEvent::BookSnapshot { timestamp, .. })) => {
                snapshots.push(timestamp.to_rfc3339_opts(chrono::SecondsFormat::Secs, true));
            }
            Ok(Some(MarketEvent::BookDelta { timestamp, .. })) => {
                deltas.push(timestamp.to_rfc3339_opts(chrono::SecondsFormat::Secs, true));
                break;
            }
            Ok(Some(_)) => {}
            Ok(None) | Err(_) => {}
        }
    }
    let _ = sd_tx.send(true);
    let _ = handle.await;
    let _ = server.await;

    assert_eq!(
        snapshots,
        vec![
            "2026-12-12T18:00:00Z".to_owned(),
            "2026-12-12T18:01:00Z".to_owned()
        ],
        "each session must deliver exactly its snapshot"
    );
    assert_eq!(
        deltas,
        vec!["2026-12-12T18:01:05Z".to_owned()],
        "deltas before the post-desync snapshot must be dropped"
    );
}

#[test]
fn kraken_ws_v2_subscriptions_use_btc_and_surface_errors_and_numeric_book_and_ohlc_rollover() {
    let adapter = KrakenAdapter::new(KrakenBookDepth::D10);

    // 1. WS v2 subscribe_messages must send BTC/GBP and BTC/USD (not XBT/...).
    let subs = adapter
        .subscribe_messages(
            &[
                Symbol::parse("BTC/GBP").unwrap(),
                Symbol::parse("BTC/USD").unwrap(),
            ],
            &[CandleInterval::M5, CandleInterval::H1],
        )
        .unwrap();
    assert!(subs.iter().all(|m| !m.contains("XBT")));
    assert!(subs.iter().any(|m| m.contains("BTC/GBP")));
    assert!(subs.iter().any(|m| m.contains("BTC/USD")));
    let ohlc_subs: Vec<&String> = subs
        .iter()
        .filter(|m| m.contains(r#""channel":"ohlc""#))
        .collect();
    assert_eq!(
        ohlc_subs.len(),
        1,
        "Kraken allows one ohlc interval per symbol"
    );
    assert!(ohlc_subs[0].contains(r#""interval":5"#));

    // 2. Subscribe rejection error envelope must surface as AdapterError::Transient.
    let err = adapter
        .parse_ws_message(
            r#"{"method":"subscribe","success":false,"error":"Currency pair not supported"}"#,
        )
        .unwrap_err();
    assert!(
        matches!(err, AdapterError::Transient(msg) if msg.contains("Currency pair not supported"))
    );

    // 3. Real Kraken WS v2 unquoted numeric book JSON with trailing zeros + scientific notation.
    let c_snap = kraken_checksum_for(&[("95001.00", "0.10000")], &[("95000.00", "0.00001")]);
    let snap = format!(
        r#"{{"channel":"book","type":"snapshot","data":[{{"symbol":"BTC/GBP","bids":[{{"price":95000.00,"qty":1e-5}}],"asks":[{{"price":95001.00,"qty":0.10000}}],"checksum":{c_snap},"timestamp":"2026-12-12T18:00:00Z"}}]}}"#
    );
    let snap_events = adapter.parse_ws_message(&snap).unwrap();
    assert!(matches!(
        &snap_events[0],
        MarketEvent::BookSnapshot { symbol, .. } if symbol.as_str() == "BTC/GBP"
    ));

    let c_delta = kraken_checksum_for(&[("95001.00", "0.20000")], &[("95000.00", "0.00001")]);
    let delta = format!(
        r#"{{"channel":"book","type":"update","data":[{{"symbol":"BTC/GBP","bids":[],"asks":[{{"price":95001.00,"qty":0.20000}}],"checksum":{c_delta},"timestamp":"2026-12-12T18:00:01Z"}}]}}"#
    );
    assert!(adapter.parse_ws_message(&delta).is_ok());

    // 4. Real Kraken WS v2 OHLC without "closed" or "timestamp" emits closed: true on rollover.
    let bar1_a = r#"{"channel":"ohlc","type":"update","data":[{"symbol":"BTC/GBP","interval":5,"interval_begin":"2026-12-12T18:00:00Z","open":95000,"high":95100,"low":94900,"close":95050,"volume":1.5}]}"#;
    let bar1_b = r#"{"channel":"ohlc","type":"update","data":[{"symbol":"BTC/GBP","interval":5,"interval_begin":"2026-12-12T18:00:00Z","open":95000,"high":95120,"low":94900,"close":95080,"volume":2.0}]}"#;
    let bar2 = r#"{"channel":"ohlc","type":"update","data":[{"symbol":"BTC/GBP","interval":5,"interval_begin":"2026-12-12T18:05:00Z","open":95080,"high":95090,"low":95070,"close":95085,"volume":0.5}]}"#;

    let ev1 = adapter.parse_ws_message(bar1_a).unwrap();
    assert_eq!(ev1.len(), 1);
    assert!(matches!(ev1[0], MarketEvent::Candle { closed: false, .. }));

    let ev1b = adapter.parse_ws_message(bar1_b).unwrap();
    assert_eq!(ev1b.len(), 1);
    assert!(matches!(ev1b[0], MarketEvent::Candle { closed: false, .. }));

    let ev2 = adapter.parse_ws_message(bar2).unwrap();
    assert_eq!(ev2.len(), 2);
    assert!(matches!(
        ev2[0],
        MarketEvent::Candle {
            closed: true,
            close,
            ..
        } if close == Decimal::from_str("95080").unwrap()
    ));
    assert!(matches!(ev2[1], MarketEvent::Candle { closed: false, .. }));

    // 5. Out-of-order older OHLC update must not overwrite pending or cause a second close.
    let stale_bar1 = r#"{"channel":"ohlc","type":"update","data":[{"symbol":"BTC/GBP","interval":5,"interval_begin":"2026-12-12T18:00:00Z","open":95000,"high":95000,"low":95000,"close":95000,"volume":1.0}]}"#;
    assert!(adapter.parse_ws_message(stale_bar1).unwrap().is_empty());

    // An older non-closed update against a newer pending bar (18:05 vs 18:10) is ignored.
    let bar3 = r#"{"channel":"ohlc","type":"update","data":[{"symbol":"BTC/GBP","interval":5,"interval_begin":"2026-12-12T18:10:00Z","open":95085,"high":95100,"low":95080,"close":95095,"volume":0.8}]}"#;
    assert_eq!(adapter.parse_ws_message(bar3).unwrap().len(), 2);
    let stale_bar2 = r#"{"channel":"ohlc","type":"update","data":[{"symbol":"BTC/GBP","interval":5,"interval_begin":"2026-12-12T18:05:00Z","open":95080,"high":95090,"low":95070,"close":95081,"volume":0.5}]}"#;
    assert!(adapter.parse_ws_message(stale_bar2).unwrap().is_empty());

    // An older explicit close must not wipe the newer 18:10 pending bar.
    let stale_explicit_close = r#"{"channel":"ohlc","type":"update","data":[{"symbol":"BTC/GBP","interval":5,"interval_begin":"2026-12-12T18:05:00Z","open":95080,"high":95090,"low":95070,"close":95081,"volume":0.5,"closed":true}]}"#;
    assert!(adapter
        .parse_ws_message(stale_explicit_close)
        .unwrap()
        .is_empty());

    // Duplicate explicit closed: true for the same bar emits only once.
    let explicit_bar3 = r#"{"channel":"ohlc","type":"update","data":[{"symbol":"BTC/GBP","interval":5,"interval_begin":"2026-12-12T18:10:00Z","open":95085,"high":95100,"low":95080,"close":95099,"volume":1.1,"closed":true}]}"#;
    let closed_once = adapter.parse_ws_message(explicit_bar3).unwrap();
    assert_eq!(closed_once.len(), 1);
    assert!(matches!(
        closed_once[0],
        MarketEvent::Candle { closed: true, .. }
    ));
    assert!(adapter.parse_ws_message(explicit_bar3).unwrap().is_empty());

    // 6. Hard-coded CRC32 literal (non-circular check against exact wire decimal text).
    let fixed_adapter = KrakenAdapter::new(KrakenBookDepth::D10);
    let fixed_frame = r#"{"channel":"book","type":"snapshot","data":[{"symbol":"BTC/GBP","bids":[{"price":95000.00,"qty":1.00000}],"asks":[{"price":95001.00,"qty":0.10000}],"checksum":1888041301,"timestamp":"2026-12-12T18:00:00Z"}]}"#;
    assert!(fixed_adapter.parse_ws_message(fixed_frame).is_ok());

    // 7. REST OHLC backfill parser drops still-open future bar and returns closed bars in order.
    let now_secs = chrono::Utc::now().timestamp();
    let t1 = now_secs - 900;
    let t2 = now_secs - 600;
    let t_open = now_secs - 60;
    let ohlc_rest = format!(
        r#"{{"error":[],"result":{{"XXBTZGBP":[[{t1},"37040.5","37050.0","37030.0","37045.0","37042.0","0.50",3],[{t2},"37045.0","37069.3","37040.0","37063.0","37055.0","0.25",2],[{t_open},"37063.0","37070.0","37060.0","37065.0","37064.0","0.10",1]],"last":{t2}}}}}"#
    );
    let closed = adapter
        .parse_ohlc_rest_json(
            &Symbol::parse("BTC/GBP").unwrap(),
            CandleInterval::M5,
            &ohlc_rest,
            60,
        )
        .unwrap();
    assert_eq!(closed.len(), 2);
    assert_eq!(closed[0].close, Decimal::from_str("37045.0").unwrap());
    assert_eq!(closed[1].close, Decimal::from_str("37063.0").unwrap());
}

#[test]
fn kraken_ohlc_uses_interval_boundaries_even_with_a_deprecated_timestamp() {
    let adapter = KrakenAdapter::default();
    let frame = |begin: &str, ts: &str, close: i64| {
        serde_json::json!({
            "channel":"ohlc","type":"update", "data":[{
                "symbol":"BTC/GBP","interval":5, "interval_begin":begin, "timestamp":ts,
                "open":100,"high":103,"low":98,"close":close,"volume":1
            }]
        })
        .to_string()
    };
    let first = frame("2026-01-01T00:00:00Z", "2026-01-01T00:00:00Z", 101);
    let second = frame("2026-01-01T00:05:00Z", "2026-01-01T00:05:00Z", 102);
    adapter.parse_ws_message(&first).unwrap();
    let emitted = adapter.parse_ws_message(&second).unwrap();
    assert!(
        matches!(&emitted[0],MarketEvent::Candle{open_time,close_time,closed:true,..} if *close_time - *open_time == chrono::Duration::minutes(5))
    );
    assert!(adapter.parse_ws_message(&first).unwrap().is_empty());
}

#[test]
fn kraken_rest_excludes_uncommitted_last_row_and_rejects_broken_history() {
    let adapter = KrakenAdapter::default();
    let symbol = Symbol::parse("BTC/GBP").unwrap();
    let parse = |timestamps: &[i64]| {
        let rows: Vec<_> = timestamps
            .iter()
            .map(|t| serde_json::json!([t, "100", "101", "98", "99", "99", "2", 2]))
            .collect();
        let body =
            serde_json::json!({"error":[],"result":{"XXBTZGBP":rows,"last":300}}).to_string();
        adapter.parse_ohlc_rest_json(&symbol, CandleInterval::M5, &body, 30)
    };
    assert_eq!(parse(&[0, 300, 600]).unwrap().len(), 2);
    for times in [[0, 0, 300], [300, 0, 600], [0, 600, 900]] {
        assert!(parse(&times).is_err(), "{times:?}");
    }
}

#[test]
fn kraken_rejects_ambiguous_aggressors_and_skips_historical_trades() {
    let adapter = KrakenAdapter::default();
    let frame = r#"{"channel":"trade","type":"update","data":[{"symbol":"BTC/GBP","price":"100","qty":"1","timestamp":"2026-01-01T00:00:00Z","side":"sell"}]}"#;
    assert!(matches!(
        adapter.parse_ws_message(frame).unwrap()[0],
        MarketEvent::Trade {
            is_buyer_maker: true,
            ..
        }
    ));
    assert!(adapter
        .parse_ws_message(&frame.replace("sell", "unknown"))
        .is_err());
    assert!(adapter
        .parse_ws_message(&frame.replace("update", "snapshot"))
        .unwrap()
        .is_empty());
}

#[test]
fn independent_hour_survives_a_missing_five_minute_close() {
    use ballast_engine::{
        strategy::H1Rollup,
        CandleInterval::{H1, M5},
    };
    let symbol = Symbol::parse("BTC/GBP").unwrap();
    let adapter = KrakenAdapter::default();
    let tape = |interval: CandleInterval, slots: std::ops::RangeInclusive<i64>| {
        let trades = 2 * interval.seconds() / M5.seconds();
        let rows: Vec<_> = slots
            .map(|i| {
                serde_json::json!([
                    i * interval.seconds(),
                    "100",
                    "101",
                    "98",
                    "99",
                    "99",
                    trades.to_string(),
                    trades
                ])
            })
            .collect();
        serde_json::json!({"error":[],"result":{"XXBTZGBP":rows}}).to_string()
    };
    let mut control = H1Rollup::default();
    let m5 = adapter
        .parse_ohlc_rest_json(&symbol, M5, &tape(M5, 12..=23), 60)
        .unwrap();
    let control_hour = m5.iter().find_map(|bar| control.push_m5(bar));
    assert!(control_hour.is_none());
    let expected = adapter
        .parse_ohlc_rest_json(&symbol, H1, &tape(H1, 0..=2), 60)
        .unwrap();
    use ballast_engine::adapter::kraken::clocks::{ClockStatus, ShadowClock};
    let at = |t| chrono::DateTime::from_timestamp(t, 0).unwrap();
    let mut hourly = ShadowClock::new(symbol.clone(), H1, at(3500)).unwrap();
    let warmup = hourly.observe(at(3600), &tape(H1, 0..=1), at(3601), at(3602));
    assert_eq!(warmup.status, ClockStatus::Bootstrap);
    assert_eq!(warmup.history, expected[..1]);
    assert!(warmup.candidate_at(at(3602)).is_none());
    let step = hourly.observe(at(7200), &tape(H1, 0..=2), at(7201), at(7202));
    assert_eq!(step.candidate_at(at(7202)), expected.last());
    assert!(step.history.is_empty());
    assert_eq!((step.contiguous, step.occupied), (2, 2));

    // The missing M5 update arrives later. The frozen rollup still agrees on
    // price and volume, and cannot create a second REST candidate.
    let final_m5 = adapter
        .parse_ohlc_rest_json(&symbol, M5, &tape(M5, 23..=24), 60)
        .unwrap();
    let delayed = control.push_m5(&final_m5[0]).unwrap();
    assert_eq!(Some(&delayed), step.target());
    let replay = hourly.observe(at(7200), &tape(H1, 0..=2), at(7500), at(7500));
    assert_eq!(replay.status, ClockStatus::Duplicate);
    assert!(replay.candidate_at(at(7500)).is_none());
}

fn ws_ohlc(start: &str, close: i64) -> serde_json::Value {
    serde_json::json!({
        "symbol":"BTC/GBP", "interval":5, "interval_begin":start,
        "open":100, "high":103, "low":98, "close":close, "volume":1.5, "trades":2
    })
}

fn ws_frame(rows: &[serde_json::Value]) -> String {
    serde_json::json!({"channel":"ohlc", "type":"update", "data":rows}).to_string()
}

#[test]
fn invalid_kraken_close_cannot_consume_the_valid_replacement() {
    let mut valid = ws_ohlc("2026-12-12T18:00:00Z", 102);
    valid["closed"] = true.into();
    let correction = ws_frame(std::slice::from_ref(&valid));
    for (key, bad) in [
        ("high", 99.into()),
        ("low", 0.into()),
        ("close", 105.into()),
        ("volume", (-1).into()),
        ("volume", 0.into()),
        ("trades", 0.into()),
        ("trades", (-1).into()),
        ("trades", 1.5.into()),
        ("trades", "2".into()),
        ("trades", serde_json::Value::Null),
        ("closed", "true".into()),
        ("interval_begin", "2026-12-12T18:00:00.001Z".into()),
        ("interval_begin", "2026-12-12T18:00:01Z".into()),
    ] {
        let a = KrakenAdapter::default();
        let mut malformed = valid.clone();
        malformed[key] = bad;
        let rejected = a.parse_ws_message(&ws_frame(&[malformed]));
        let events = a.parse_ws_message(&correction).unwrap();
        assert!(
            matches!(events.as_slice(),
                [MarketEvent::Candle { closed: true, close, .. }] if *close == Decimal::from(102)
            ),
            "{key}"
        );
        assert!(rejected.is_err(), "{key}");
        assert!(a.parse_ws_message(&correction).unwrap().is_empty());
    }
}

#[test]
fn rejected_kraken_batch_does_not_roll_pending_history() {
    let a = KrakenAdapter::default();
    let first = ws_frame(&[ws_ohlc("2026-12-12T18:00:00Z", 101)]);
    a.parse_ws_message(&first).unwrap();
    let next = ws_ohlc("2026-12-12T18:05:00Z", 102);
    let batch = ws_frame(&[next.clone(), serde_json::json!({"interval": 5})]);
    assert!(a.parse_ws_message(&batch).is_err());
    let corrected = ws_frame(&[advanced_ohlc("2026-12-12T18:00:00Z", 103)]);
    a.parse_ws_message(&corrected).unwrap();
    let events = a.parse_ws_message(&ws_frame(&[next])).unwrap();
    assert!(matches!(events.as_slice(), [
        MarketEvent::Candle { closed: true, close, .. },
        MarketEvent::Candle { closed: false, .. },
    ] if *close == Decimal::from(103)));
}

#[test]
fn a_future_kraken_update_cannot_close_or_replace_the_pending_bar() {
    let a: Box<dyn MarketDataAdapter> = Box::new(KrakenAdapter::default());
    let boundary = "2099-12-12T18:05:00Z"
        .parse::<chrono::DateTime<chrono::Utc>>()
        .unwrap();
    let before = boundary - chrono::Duration::nanoseconds(1);
    let mut current = ws_ohlc("2099-12-12T18:00:00Z", 101);
    let next = ws_frame(&[ws_ohlc("2099-12-12T18:05:00Z", 102)]);
    a.parse_ws_message_at(&ws_frame(&[current.clone()]), before)
        .unwrap();
    let early_roll = a.parse_ws_message_at(&next, before);
    current["closed"] = true.into();
    let early_close = a.parse_ws_message_at(&ws_frame(&[current]), before);
    let corrected = ws_frame(&[advanced_ohlc("2099-12-12T18:00:00Z", 103)]);
    a.parse_ws_message_at(&corrected, before).unwrap();
    let events = a.parse_ws_message_at(&next, boundary).unwrap();
    assert!(matches!(events.as_slice(), [
        MarketEvent::Candle { closed: true, close, close_time, .. },
        MarketEvent::Candle { closed: false, .. },
    ] if *close == Decimal::from(103) && *close_time == boundary));
    assert!(early_roll.is_err() && early_close.is_err());
    // A replay without recorded arrival times must not use the host's current clock.
    assert!(KrakenAdapter::default().parse_ws_message(&next).is_ok());
}

fn advanced_ohlc(start: &str, close: i64) -> serde_json::Value {
    let mut bar = ws_ohlc(start, close);
    bar["volume"] = 2.into();
    bar["trades"] = 3.into();
    bar
}

#[test]
fn kraken_ignores_delayed_same_bucket_updates_and_stale_explicit_closes() {
    let start = "2026-12-12T18:00:00Z";
    for legacy in [false, true] {
        let a = KrakenAdapter::default();
        let mut earlier = ws_ohlc(start, 101);
        let mut later = advanced_ohlc(start, 102);
        if legacy {
            for row in [&mut earlier, &mut later] {
                row.as_object_mut().unwrap().remove("trades");
            }
        }
        a.parse_ws_message(&ws_frame(&[earlier.clone(), later]))
            .unwrap();
        for closed in [false, true] {
            earlier["closed"] = closed.into();
            let stale = ws_frame(std::slice::from_ref(&earlier));
            assert!(a.parse_ws_message(&stale).unwrap().is_empty());
        }
        let next = ws_frame(&[ws_ohlc("2026-12-12T18:05:00Z", 101)]);
        let events = a.parse_ws_message(&next).unwrap();
        assert!(matches!(events.as_slice(), [
            MarketEvent::Candle { closed:true, close, volume,.. },
            MarketEvent::Candle { closed:false, .. },
        ] if *close == Decimal::from(102) && *volume == Decimal::from(2)));
    }
}

#[test]
fn a_contradictory_kraken_bucket_cannot_become_a_decision_on_rollover() {
    let start = "2026-12-12T18:00:00Z";
    for (field, value) in [
        ("trades", 1.into()), // more volume but fewer trades
        ("trades", 2.into()), // same count but different values
        ("volume", 1.into()), // more trades but less volume
        ("volume", 1.5.into()),
        ("open", 99.into()),
        ("high", 102.into()),
        ("low", 99.into()),
        ("trades", serde_json::Value::Null), // dropping a known counter
        ("close", 102.into()),               // same count and volume, conflicting close
    ] {
        let a = KrakenAdapter::default();
        let first = ws_ohlc(start, 101);
        a.parse_ws_message(&ws_frame(std::slice::from_ref(&first)))
            .unwrap();
        let mut bad = if field == "close" {
            first
        } else {
            advanced_ohlc(start, 102)
        };
        if value.is_null() {
            bad.as_object_mut().unwrap().remove(field);
        } else {
            bad[field] = value;
        }
        bad["closed"] = true.into();
        assert!(
            a.parse_ws_message(&ws_frame(&[bad])).unwrap().is_empty(),
            "{field}"
        );
        let next = ws_frame(&[ws_ohlc("2026-12-12T18:05:00Z", 101)]);
        let events = a.parse_ws_message(&next).unwrap();
        assert!(matches!(
            events.as_slice(),
            [MarketEvent::Candle { closed: false, .. }]
        ));
        let following = ws_frame(&[ws_ohlc("2026-12-12T18:10:00Z", 101)]);
        assert!(matches!(
            a.parse_ws_message(&following).unwrap().as_slice(),
            [
                MarketEvent::Candle { closed: true, .. },
                MarketEvent::Candle { closed: false, .. }
            ]
        ));
    }
}

#[test]
fn kraken_zero_trade_buckets_cannot_trigger_or_reserve_a_close() {
    let start = "2026-12-12T18:00:00Z";
    for closed in [false, true] {
        let a = KrakenAdapter::default();
        let mut empty = ws_ohlc(start, 100);
        empty["high"] = 100.into();
        empty["low"] = 100.into();
        empty["trades"] = 0.into();
        empty["volume"] = 0.into();
        empty["closed"] = closed.into();
        assert!(a.parse_ws_message(&ws_frame(&[empty])).unwrap().is_empty());
        let mut occupied = ws_ohlc(start, 102);
        occupied["closed"] = true.into();
        let events = a.parse_ws_message(&ws_frame(&[occupied])).unwrap();
        assert!(matches!(
            events.as_slice(),
            [MarketEvent::Candle { closed: true, .. }]
        ));
    }
}

#[test]
fn a_timed_book_requires_both_timestamp_and_checksum() {
    let received = "2026-12-12T18:00:01Z".parse().unwrap();
    let checksum = kraken_checksum_for(&[("101.0", "2.0")], &[("100.0", "1.0")]);
    let frame = serde_json::json!({"channel":"book","type":"snapshot","data":[{
        "symbol":"BTC/GBP","timestamp":"2026-12-12T18:00:00Z","checksum":checksum,
        "bids":[{"price":"100.0","qty":"1.0"}],"asks":[{"price":"101.0","qty":"2.0"}]
    }]});
    for field in ["timestamp", "checksum"] {
        let adapter = KrakenAdapter::default();
        let mut broken = frame.clone();
        broken["data"][0].as_object_mut().unwrap().remove(field);
        assert!(
            matches!(
                adapter.parse_ws_message_at(&broken.to_string(), received),
                Err(AdapterError::Desync(_))
            ),
            "missing {field}"
        );
        assert_eq!(
            adapter
                .parse_ws_message_at(&frame.to_string(), received)
                .unwrap()
                .len(),
            1
        );
        broken["type"] = "update".into();
        assert!(
            matches!(
                adapter.parse_ws_message_at(&broken.to_string(), received),
                Err(AdapterError::Desync(_))
            ),
            "update missing {field}"
        );
    }
}

#[test]
fn no_local_time_substitution_for_timed_ticker_frames() {
    let adapter = KrakenAdapter::default();
    let received = "2026-12-12T18:00:01Z".parse().unwrap();
    let msg = r#"{"channel":"ticker","type":"update","data":[{"symbol":"BTC/GBP","bid":100,"ask":101,"last":100}]}"#;
    assert!(matches!(
        adapter.parse_ws_message_at(msg, received),
        Err(AdapterError::Transient(_))
    ));
}
