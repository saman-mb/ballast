#![forbid(unsafe_code)]

use ballast_engine::agent_brain::{
    load_autonomy_enabled, parse_fear_greed_json, parse_rss_headlines, AgentBrain,
};
use ballast_engine::observability::{
    serve_health_endpoint_with_state, HealthState, MarketTelemetry, ObservabilityConfig,
    TelemetryCandle, TelemetrySnapshot,
};
use ballast_engine::regime::Regime;
use ballast_engine::runtime::cli_set_autonomy;
use std::time::Duration;
use tempfile::tempdir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

#[test]
fn parse_rss_headlines_extracts_cdata_entities_symbols_and_sentiment() {
    let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0"><channel>
  <item>
    <title><![CDATA[Bitcoin ETF inflows surge as institutional adoption hits record]]></title>
    <pubDate>Tue, 15 Dec 2026 12:00:00 +0000</pubDate>
  </item>
  <item>
    <title>SEC lawsuit &amp; exchange hack trigger Solana selloff</title>
    <pubDate>Tue, 15 Dec 2026 11:00:00 +0000</pubDate>
  </item>
</channel></rss>"#;

    let items = parse_rss_headlines(xml, "CoinDesk", 5);
    assert_eq!(items.len(), 2);
    assert_eq!(items[0].source, "CoinDesk");
    assert_eq!(items[0].sentiment, "bullish");
    assert_eq!(items[0].symbols, vec!["BTC"]);
    assert_eq!(items[1].sentiment, "bearish");
    assert!(items[1].title.contains("SEC lawsuit & exchange hack"));
    assert_eq!(items[1].symbols, vec!["SOL"]);
}

#[test]
fn parse_fear_greed_json_parses_alternative_me_payload() {
    let body = r#"{"name":"Fear and Greed Index","data":[{"value":"18","value_classification":"Extreme Fear","timestamp":"1797292800"}]}"#;
    let fng = parse_fear_greed_json(body).expect("parse FNG");
    assert_eq!(fng.value, 18);
    assert_eq!(fng.classification, "Extreme Fear");
}

#[test]
fn agent_brain_reasons_and_steers_across_regimes_and_advisory_mode() {
    let mut brain = AgentBrain::new(true, "Built-in Market & News Analyst");
    brain.min_steer_cooldown = Duration::ZERO;
    brain.update_intel(
        parse_fear_greed_json(
            r#"{"data":[{"value":"62","value_classification":"Greed","timestamp":"1797292800"}]}"#,
        ),
        parse_rss_headlines(
            r#"<rss><channel><item><title>Bitcoin ETF inflows surge</title></item></channel></rss>"#,
            "CoinDesk",
            4,
        ),
        "2026-12-15T14:00:00Z".to_owned(),
    );

    let trend_markets = vec![
        MarketTelemetry {
            symbol: "BTC/GBP".to_owned(),
            last: Some("64000".to_owned()),
            bid: None,
            ask: None,
            spread_bps: None,
            regime: Some(Regime::Trend),
            adx: Some("31.0".to_owned()),
            atr_bps: Some("15.0".to_owned()),
            rsi: Some("58.0".to_owned()),
            m5_bars: 60,
            h1_bars: 60,
            candles_m5: Vec::new(),
            candles_h1: Vec::new(),
        },
        MarketTelemetry {
            symbol: "ETH/GBP".to_owned(),
            last: Some("2800".to_owned()),
            bid: None,
            ask: None,
            spread_bps: None,
            regime: Some(Regime::Trend),
            adx: Some("28.0".to_owned()),
            atr_bps: Some("18.0".to_owned()),
            rsi: Some("55.0".to_owned()),
            m5_bars: 60,
            h1_bars: 60,
            candles_m5: Vec::new(),
            candles_h1: Vec::new(),
        },
    ];

    let (dec, steer) = brain.evaluate(
        &trend_markets,
        "trend_breakout",
        "range_mean_reversion",
        "2026-12-15T14:01:00Z".to_owned(),
        true,
    );
    assert_eq!(dec.reasoning_steps.len(), 4);
    assert_eq!(dec.recommended_slot_a, "trend_breakout");
    assert_eq!(dec.recommended_slot_b, "ema_momentum");
    assert_eq!(
        steer,
        Some(("trend_breakout".to_owned(), "ema_momentum".to_owned()))
    );

    // When Auto-Steer is OFF, decision is advisory only.
    brain.auto_steer_enabled = false;
    let range_markets = vec![MarketTelemetry {
        regime: Some(Regime::Range),
        ..trend_markets[0].clone()
    }];
    let (dec2, steer2) = brain.evaluate(
        &range_markets,
        "trend_breakout",
        "ema_momentum",
        "2026-12-15T14:02:00Z".to_owned(),
        true,
    );
    assert_eq!(dec2.recommended_slot_a, "volatility_squeeze");
    assert_eq!(dec2.recommended_slot_b, "range_mean_reversion");
    assert!(dec2.action_taken.contains("Advisory only"));
    assert_eq!(steer2, None);
}

#[test]
fn cli_set_autonomy_persists_preference() {
    let dir = tempdir().unwrap();
    let db = dir.path().join("ballast.sqlite");
    assert!(load_autonomy_enabled(&db));
    cli_set_autonomy(&db, false).unwrap();
    assert!(!load_autonomy_enabled(&db));
    cli_set_autonomy(&db, true).unwrap();
    assert!(load_autonomy_enabled(&db));
}

#[tokio::test]
async fn candles_endpoint_serves_cached_or_snapshot_bars_and_rejects_bad_params() {
    let health = HealthState::new();
    health.set_telemetry(TelemetrySnapshot {
        venue: "mock".to_owned(),
        symbols: vec!["BTC/GBP".to_owned()],
        updated_at_utc: "2026-12-15T14:00:00Z".to_owned(),
        markets: vec![MarketTelemetry {
            symbol: "BTC/GBP".to_owned(),
            last: Some("64000".to_owned()),
            bid: None,
            ask: None,
            spread_bps: None,
            regime: Some(Regime::Trend),
            adx: Some("27".to_owned()),
            atr_bps: Some("12".to_owned()),
            rsi: Some("52".to_owned()),
            m5_bars: 1,
            h1_bars: 0,
            candles_m5: vec![TelemetryCandle {
                open_time_utc: "2026-12-15T13:55:00Z".to_owned(),
                open: "63900".to_owned(),
                high: "64050".to_owned(),
                low: "63880".to_owned(),
                close: "64000".to_owned(),
                volume: "2.0".to_owned(),
            }],
            candles_h1: Vec::new(),
        }],
        active_strategies: Vec::new(),
        strategy_library: Vec::new(),
        agent_brain: None,
    });

    let cfg = ObservabilityConfig {
        health_bind: "127.0.0.1:0".parse().unwrap(),
        alert_webhook_url: None,
    };
    let (tx, rx) = tokio::sync::watch::channel(false);
    let addr = serve_health_endpoint_with_state(cfg, rx, health)
        .await
        .unwrap();

    let ok_resp = http_get(addr, "/candles?symbol=BTC%2FGBP&interval=5m").await;
    assert!(ok_resp.starts_with("HTTP/1.1 200 OK"), "{ok_resp}");
    assert!(ok_resp.contains("\"close\":\"64000\""), "{ok_resp}");

    let bad_resp = http_get(addr, "/candles?symbol=BTC%2FGBP&interval=99m").await;
    assert!(
        bad_resp.starts_with("HTTP/1.1 400 Bad Request"),
        "{bad_resp}"
    );

    let _ = tx.send(true);
}

async fn http_get(addr: std::net::SocketAddr, path: &str) -> String {
    let mut stream = TcpStream::connect(addr).await.unwrap();
    let req = format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
    stream.write_all(req.as_bytes()).await.unwrap();
    let mut buf = Vec::new();
    stream.read_to_end(&mut buf).await.unwrap();
    String::from_utf8_lossy(&buf).into_owned()
}
