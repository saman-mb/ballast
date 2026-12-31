#![forbid(unsafe_code)]

use ballast_engine::agent_brain::{
    autonomy_state_path, load_autonomy_enabled, parse_fear_greed_json, parse_rss_headlines,
    AgentBrain,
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
fn agent_brain_recommends_without_changing_primary_slots() {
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
            candles_m5: market(Regime::Trend, "2026-12-15T14:00:00Z").candles_m5,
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
            candles_m5: market(Regime::Trend, "2026-12-15T14:00:00Z").candles_m5,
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
    assert_eq!(steer, None, "steering must never target primary slots");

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
    assert!(!load_autonomy_enabled(&db));
    for raw in [r#"{"auto_steer_enabled":true}"#, "?", "{}"] {
        std::fs::write(autonomy_state_path(&db), raw).unwrap();
        assert!(!load_autonomy_enabled(&db));
    }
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

    for iv in ["1m", "15m", "4h", "1d"] {
        let path = format!("/candles?symbol=BTC%2FGBP&interval={iv}");
        let missing = http_get(addr, &path).await;
        assert!(missing.contains("\"candles\":[]"), "{missing}");
    }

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

#[test]
fn news_cannot_refresh_future_stale_duplicate_or_malformed_items() {
    let mut brain = AgentBrain::new(true, "test");
    let xml = r#"<rss>
       <item><title>Bitcoin gains</title><pubDate>Tue, 15 Dec 2026 13:58:00 +0000</pubDate></item>
       <item><title>BITCOIN  GAINS</title><pubDate>Tue, 15 Dec 2026 13:59:00 +0000</pubDate></item>
       <item><title>hack</title><pubDate>Tue, 15 Dec 2026 14:01:00 +0000</pubDate></item>
       <item><title>surge</title><pubDate>Mon, 14 Dec 2026 13:00:00 +0000</pubDate></item>
       <item><title>selloff</title></item>
       </rss>"#;
    brain.update_intel(
        None,
        parse_rss_headlines(xml, "CoinDesk", 16),
        "2026-12-15T14:00:00Z".into(),
    );
    assert_eq!(brain.snapshot().headlines.len(), 1);
    brain.evaluate(&[], "a", "b", "2026-12-16T14:00:00Z".into(), true);
    assert!(brain.snapshot().headlines.is_empty());
}

#[test]
fn malformed_sentiment_and_controls_are_rejected() {
    for body in [
        r#"{"data":[{"value":"125","timestamp":"1797292800"}]}"#,
        r#"{"data":[{"value":"5","timestamp":"bogus"}]}"#,
    ] {
        assert!(parse_fear_greed_json(body).is_none());
    }
    let xml = "<item><title>\u{1b}[2Jhack</title><pubDate>Tue, 15 Dec 2026 13:58:00 +0000</pubDate></item>";
    assert!(parse_rss_headlines(xml, "CoinDesk", 8).is_empty());
}

fn market(regime: Regime, now: &str) -> MarketTelemetry {
    let close = now.parse::<chrono::DateTime<chrono::Utc>>().unwrap();
    MarketTelemetry {
        symbol: "PAIR".into(),
        last: None,
        bid: None,
        ask: None,
        spread_bps: None,
        regime: Some(regime),
        adx: None,
        atr_bps: None,
        rsi: None,
        m5_bars: 1,
        h1_bars: 0,
        candles_m5: vec![TelemetryCandle {
            open_time_utc: (close - chrono::Duration::minutes(5)).to_rfc3339(),
            open: "1".into(),
            high: "1".into(),
            low: "1".into(),
            close: "1".into(),
            volume: "1".into(),
        }],
        candles_h1: vec![],
    }
}

fn recommendations(
    brain: &mut AgentBrain,
    regime: Regime,
    now: &str,
) -> Vec<ballast_engine::agent_brain::ShadowRecommendation> {
    let (record, targets) = brain.evaluate(&[market(regime, now)], "a", "b", now.into(), true);
    assert!(targets.is_none());
    record.recommendations
}

#[test]
fn restart_preserves_manual_and_cooldown_holds() {
    let temp = tempdir().unwrap();
    let db = temp.path().join("test.sqlite");
    cli_set_autonomy(&db, true).unwrap();
    let mut brain = AgentBrain::for_db(&db, "test");
    let initial = recommendations(&mut brain, Regime::Trend, "2026-12-15T15:00:00Z");
    let regime = initial.iter().find(|r| r.cohort == "regime").unwrap();
    assert!(regime.is_active("2026-12-15T15:00:01Z".parse().unwrap()));
    assert!(!regime.is_active("2026-12-15T14:59:59Z".parse().unwrap()));
    assert!(!regime.is_active(regime.expires_at_utc));
    assert!(initial
        .iter()
        .filter(|r| r.cohort != "regime")
        .all(|r| !r.enabled));
    let mut brain = AgentBrain::for_db(&db, "test");
    assert!(
        !recommendations(&mut brain, Regime::Range, "2026-12-15T15:01:00Z")
            .iter()
            .any(|r| r.enabled)
    );
    assert!(
        recommendations(&mut brain, Regime::Range, "2026-12-15T15:11:00Z")
            .iter()
            .any(|r| r.enabled)
    );
    brain.note_manual_override("strategy_a", "paused", "2026-12-15T15:15:00Z".into());
    cli_set_autonomy(&db, false).unwrap();
    cli_set_autonomy(&db, true).unwrap();
    let mut brain = AgentBrain::for_db(&db, "test");
    assert!(
        !recommendations(&mut brain, Regime::Trend, "2026-12-15T15:42:00Z")
            .iter()
            .any(|r| r.enabled)
    );
    assert!(
        recommendations(&mut brain, Regime::Trend, "2026-12-15T15:45:00Z")
            .iter()
            .any(|r| r.enabled)
    );
    std::fs::write(autonomy_state_path(&db), "{").unwrap();
    assert!(
        !recommendations(&mut brain, Regime::Trend, "2026-12-15T15:46:00Z")
            .iter()
            .any(|r| r.enabled)
    );
}

#[test]
fn macro_uses_known_schedule_without_lookahead_or_extending_event_window() {
    for (now, source) in [
        ("2026-12-17T11:55:00Z", "BoE"),
        ("2027-01-08T13:11:00Z", "BLS jobs"),
        ("2027-01-13T13:55:00Z", "BLS CPI"),
        ("2027-03-17T18:00:00Z", "Fed"),
        ("2027-07-29T11:00:00Z", "BoE"),
        ("2027-07-02T12:30:00Z", "BLS jobs"),
    ] {
        let mut brain = AgentBrain::new(true, "test");
        let recs = recommendations(&mut brain, Regime::Trend, now);
        let mac = recs.iter().find(|r| r.cohort == "macro").unwrap();
        assert!(mac.enabled && mac.reason.contains(source), "{mac:?}");
        assert_eq!(mac.slot_a, "paused");
        assert_eq!(
            recs.iter().find(|r| r.cohort == "regime").unwrap().slot_a,
            "trend_breakout"
        );
    }
    for now in [
        "2026-12-09T19:00:00Z",
        "2026-12-17T12:30:00Z",
        "2028-01-01T12:00:00Z",
    ] {
        let mut brain = AgentBrain::new(true, "test");
        let recs = recommendations(&mut brain, Regime::Trend, now);
        assert!(!recs.iter().find(|r| r.cohort == "macro").unwrap().enabled);
    }
}

#[test]
fn stale_future_and_missing_market_evidence_cannot_activate() {
    for markets in [
        vec![],
        vec![market(Regime::Trend, "2026-12-15T15:05:00Z")],
        vec![market(Regime::Trend, "2026-12-15T14:00:00Z")],
        vec![market(Regime::Stale, "2026-12-15T15:00:00Z")],
    ] {
        let mut brain = AgentBrain::new(true, "test");
        let (decision, _) = brain.evaluate(&markets, "a", "b", "2026-12-15T15:00:00Z".into(), true);
        assert!(!decision.recommendations.iter().any(|r| r.enabled));
    }
}

#[test]
fn independent_news_has_provenance_and_expires_without_refresh() {
    let mut brain = AgentBrain::new(true, "test");
    let xml = r#"
        <item><title>Bitcoin hack</title><pubDate>Tue, 15 Dec 2026 14:55:00 +0000</pubDate></item>
        <item><title>exchange crash</title><pubDate>Tue, 15 Dec 2026 14:52:00 +0000</pubDate></item>"#;
    brain.update_intel(
        None,
        parse_rss_headlines(xml, "CoinDesk", 8),
        "2026-12-15T14:57:00Z".into(),
    );
    let recs = recommendations(&mut brain, Regime::Trend, "2026-12-15T15:00:00Z");
    let news = recs.iter().find(|r| r.cohort == "news").unwrap();
    assert!(news.enabled);
    assert!(news
        .provenance
        .iter()
        .any(|input| input.source == "CoinDesk"));
    assert_eq!(news.slot_a, "paused");
    let next = recommendations(&mut brain, Regime::Trend, "2026-12-15T15:25:00Z");
    assert!(!next.iter().find(|r| r.cohort == "news").unwrap().enabled);
}
