use ballast_engine::observability::{maybe_send_alert, serve_health_endpoint, ObservabilityConfig};
use ballast_engine::report::{compute_report, render_markdown, DailyDayInput};
use chrono::NaiveDate;
use rust_decimal::Decimal;
use std::collections::BTreeMap;
use std::time::Duration;
use tokio::sync::watch;

#[tokio::test]
async fn localhost_health_endpoint_works_and_non_loopback_is_refused() {
    let bad = ObservabilityConfig {
        health_bind: "0.0.0.0:9100".parse().unwrap(),
        alert_webhook_url: None,
    };
    assert!(bad.validate().is_err());
    assert!(!maybe_send_alert(&bad, "test").await.unwrap());

    let ok = ObservabilityConfig {
        health_bind: "127.0.0.1:0".parse().unwrap(),
        alert_webhook_url: None,
    };
    let (tx, rx) = watch::channel(false);
    let addr = serve_health_endpoint(ok, rx).await.unwrap();
    let body = reqwest::get(format!("http://{addr}/health"))
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(body.contains(r#""status":"ok""#));
    let _ = tx.send(true);
}

#[tokio::test]
async fn health_endpoint_reports_halt_stale_disconnected_and_stuck_always_paper() {
    use ballast_engine::domain::FeedStatus;
    use ballast_engine::observability::{serve_health_endpoint_with_state, HealthState};

    let cfg = ObservabilityConfig {
        health_bind: "127.0.0.1:0".parse().unwrap(),
        alert_webhook_url: None,
    };
    let health = HealthState::new();
    let (tx, rx) = watch::channel(false);
    let addr = serve_health_endpoint_with_state(cfg, rx, health.clone())
        .await
        .unwrap();
    let url = format!("http://{addr}/health");

    let body = reqwest::get(&url).await.unwrap().text().await.unwrap();
    assert!(body.contains(r#""status":"ok""#));
    assert!(body.contains(r#""mode":"paper""#));

    health.set_kill_switch(true, "intraday drawdown halt at 240 bps");
    let body = reqwest::get(&url).await.unwrap().text().await.unwrap();
    let v: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["status"], "halt");
    assert_eq!(v["mode"], "paper");
    assert!(v["reason"].as_str().unwrap().contains("drawdown"));

    health.set_kill_switch(false, "");
    health.set_feed_status(FeedStatus::Stale);
    let body = reqwest::get(&url).await.unwrap().text().await.unwrap();
    let v: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_ne!(v["status"], "ok");
    assert_eq!(v["mode"], "paper");

    health.set_feed_status(FeedStatus::Disconnected);
    let body = reqwest::get(&url).await.unwrap().text().await.unwrap();
    let v: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_ne!(v["status"], "ok");
    assert_eq!(v["mode"], "paper");

    health.set_feed_status(FeedStatus::Connected);
    health.set_stuck_orders(2);
    let body = reqwest::get(&url).await.unwrap().text().await.unwrap();
    let v: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_ne!(v["status"], "ok");
    assert_eq!(v["mode"], "paper");

    health.set_stuck_orders(0);
    let body = reqwest::get(&url).await.unwrap().text().await.unwrap();
    assert!(body.contains(r#""status":"ok""#));
    assert!(body.contains(r#""mode":"paper""#));
    let _ = tx.send(true);
}

#[test]
fn health_state_reports_optional_regimes_and_feed_latency_defaulting_to_empty_and_null() {
    use ballast_engine::observability::HealthState;
    use ballast_engine::regime::Regime;
    use std::collections::BTreeMap;

    let health = HealthState::new();
    let v: serde_json::Value = serde_json::from_str(&health.render_body()).unwrap();
    assert_eq!(v["status"], "ok");
    assert_eq!(v["mode"], "paper");
    assert_eq!(v["regimes"], serde_json::json!({}));
    assert!(v["feed_latency_ms"].is_null());

    let mut regimes = BTreeMap::new();
    regimes.insert("BTC/GBP".to_owned(), Regime::Trend);
    regimes.insert("ETH/GBP".to_owned(), Regime::Illiquid);
    health.set_regimes(regimes);
    health.set_feed_latency_ms(Some(42));
    let v: serde_json::Value = serde_json::from_str(&health.render_body()).unwrap();
    assert_eq!(v["regimes"]["BTC/GBP"], "trend");
    assert_eq!(v["regimes"]["ETH/GBP"], "illiquid");
    assert_eq!(v["feed_latency_ms"], 42);

    // New fields remain present alongside halt/stale/stuck fields.
    health.set_open_positions(2);
    health.set_kill_switch(true, "drawdown halt");
    let v: serde_json::Value = serde_json::from_str(&health.render_body()).unwrap();
    assert_eq!(v["status"], "halt");
    assert_eq!(v["reason"], "drawdown halt");
    assert_eq!(v["kill_switch_engaged"], true);
    assert_eq!(v["open_positions"], 2);
    assert_eq!(v["regimes"]["BTC/GBP"], "trend");
    assert_eq!(v["feed_latency_ms"], 42);
}

#[tokio::test]
async fn health_endpoint_serves_regimes_and_feed_latency() {
    use ballast_engine::observability::{serve_health_endpoint_with_state, HealthState};
    use ballast_engine::regime::Regime;
    use std::collections::BTreeMap;

    let cfg = ObservabilityConfig {
        health_bind: "127.0.0.1:0".parse().unwrap(),
        alert_webhook_url: None,
    };
    let health = HealthState::new();
    let (tx, rx) = watch::channel(false);
    let addr = serve_health_endpoint_with_state(cfg, rx, health.clone())
        .await
        .unwrap();
    let url = format!("http://{addr}/health");

    let body = reqwest::get(&url).await.unwrap().text().await.unwrap();
    let v: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["regimes"], serde_json::json!({}));
    assert!(v["feed_latency_ms"].is_null());

    let mut regimes = BTreeMap::new();
    regimes.insert("BTC/GBP".to_owned(), Regime::Range);
    regimes.insert("SOL/GBP".to_owned(), Regime::Stale);
    health.set_regimes(regimes);
    health.set_feed_latency_ms(Some(42));
    let body = reqwest::get(&url).await.unwrap().text().await.unwrap();
    let v: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["mode"], "paper");
    assert_eq!(v["regimes"]["BTC/GBP"], "range");
    assert_eq!(v["regimes"]["SOL/GBP"], "stale");
    assert_eq!(v["feed_latency_ms"], 42);
    let _ = tx.send(true);
}

#[tokio::test]
async fn configured_alert_webhook_posts_json_and_none_is_noop() {
    use ballast_engine::observability::send_alert;
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    let none_cfg = ObservabilityConfig {
        health_bind: "127.0.0.1:0".parse().unwrap(),
        alert_webhook_url: None,
    };
    assert!(!send_alert(&none_cfg, "kill_switch", "test").await.unwrap());

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let captured = Arc::new(tokio::sync::Mutex::new(Vec::<u8>::new()));
    let captured_srv = Arc::clone(&captured);
    tokio::spawn(async move {
        if let Ok((mut sock, _)) = listener.accept().await {
            let mut data = Vec::new();
            loop {
                let mut chunk = [0u8; 1024];
                let n = tokio::time::timeout(
                    std::time::Duration::from_millis(500),
                    sock.read(&mut chunk),
                )
                .await
                .ok()
                .and_then(Result::ok)
                .unwrap_or(0);
                if n == 0 {
                    break;
                }
                data.extend_from_slice(&chunk[..n]);
                let text = String::from_utf8_lossy(&data).to_string();
                if let Some(header_end) = text.find("\r\n\r\n") {
                    let content_len = text[..header_end]
                        .lines()
                        .find_map(|l| {
                            l.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .and_then(|v| v.trim().parse::<usize>().ok())
                        })
                        .unwrap_or(0);
                    if data.len() >= header_end + 4 + content_len {
                        break;
                    }
                }
            }
            *captured_srv.lock().await = data;
            let _ = sock
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n")
                .await;
        }
    });

    let cfg = ObservabilityConfig {
        health_bind: "127.0.0.1:0".parse().unwrap(),
        alert_webhook_url: Some(format!("http://{addr}/hook")),
    };
    assert!(send_alert(&cfg, "stuck_order", "2 open orders stuck")
        .await
        .unwrap());
    let req = String::from_utf8_lossy(&captured.lock().await).to_string();
    assert!(req.contains("POST /hook"));
    let body = req.split_once("\r\n\r\n").map(|(_, b)| b).unwrap_or("");
    let v: serde_json::Value = serde_json::from_str(body).unwrap();
    assert_eq!(v["type"], "stuck_order");
    assert!(v["text"].as_str().unwrap().contains("stuck"));
    assert_eq!(v["mode"], "paper");
}

#[test]
fn daily_consistency_report_math_and_markdown_json_rendering() {
    let d1 = DailyDayInput {
        utc_date: NaiveDate::from_ymd_opt(2026, 12, 10).unwrap(),
        realized_pnl_gbp: Decimal::new(15, 0),
        unrealized_pnl_gbp: Decimal::ZERO,
        gross_edge_gbp: Decimal::new(20, 0),
        fees_gbp: Decimal::new(4, 0),
        slippage_gbp: Decimal::new(1, 0),
        trade_count: 2,
        win_count: 2,
        max_intraday_drawdown_bps: 10,
        cost_gate_rejections: 1,
        stale_feed_seconds: 60,
        uptime_seconds: 86_400,
        halt_events: 0,
        profit_lock_events: 1,
        regime_seconds: BTreeMap::new(),
        estimated_api_cost_gbp: Decimal::ZERO,
    };
    let d2 = DailyDayInput {
        utc_date: NaiveDate::from_ymd_opt(2026, 12, 11).unwrap(),
        realized_pnl_gbp: Decimal::new(-6, 0),
        gross_edge_gbp: Decimal::ZERO,
        fees_gbp: Decimal::new(1, 0),
        slippage_gbp: Decimal::ZERO,
        trade_count: 1,
        win_count: 0,
        ..d1.clone()
    };
    let d3 = DailyDayInput {
        utc_date: NaiveDate::from_ymd_opt(2026, 12, 12).unwrap(),
        realized_pnl_gbp: Decimal::ZERO,
        fees_gbp: Decimal::ZERO,
        slippage_gbp: Decimal::ZERO,
        trade_count: 0,
        win_count: 0,
        ..d1.clone()
    };

    let rep = compute_report(&d1, &[d1.clone(), d2, d3]);
    assert_eq!(rep.utc_date, "2026-12-10");
    assert_eq!(rep.london_date, "2026-12-10");
    assert_eq!(rep.net_pnl_gbp, Decimal::new(15, 0));
    assert_eq!(rep.fee_drag_pct, Decimal::new(25, 0));
    assert_eq!(rep.flat_days, 1);
    assert_eq!(rep.green_days_active_pct, Decimal::new(50, 0));
    assert!(rep.green_days_active_pct <= Decimal::new(100, 0));
    // History = one green, one red, one flat day: 1/3 = 33.33% of all days.
    assert_eq!(rep.green_days_all_pct, Decimal::new(3333, 2));
    assert_eq!(rep.longest_red_streak, 1);
    assert_eq!(rep.longest_red_streak, 1);
    assert_eq!(rep.worst_day_gbp, Decimal::new(-6, 0));

    // Zero-trade positive-unrealized day must NOT inflate green_days_active_pct above 100%.
    let zero_trade_green = DailyDayInput {
        unrealized_pnl_gbp: Decimal::new(10, 0),
        realized_pnl_gbp: Decimal::ZERO,
        fees_gbp: Decimal::ZERO,
        slippage_gbp: Decimal::ZERO,
        trade_count: 0,
        win_count: 0,
        ..d1.clone()
    };
    let rep_cap = compute_report(&d1, &[d1.clone(), zero_trade_green]);
    assert_eq!(rep_cap.green_days_active_pct, Decimal::new(100, 0));
    assert_eq!(rep_cap.green_days_all_pct, Decimal::new(100, 0));

    let md = render_markdown(&rep);
    assert!(md.contains("2026-12-10 UTC / 2026-12-10 London"));
    let json = serde_json::to_string(&rep).unwrap();
    assert!(json.contains("green_days_active_pct"));
}

#[test]
fn report_kpis_cover_win_rate_profit_factor_expectancy_rolling_and_uptime() {
    use ballast_engine::report::{compute_report, DailyDayInput};
    use chrono::NaiveDate;
    use rust_decimal::Decimal;
    use std::collections::BTreeMap;

    let mut reg = BTreeMap::new();
    reg.insert("trend".to_owned(), 43_200);
    reg.insert("range".to_owned(), 43_200);

    let today = DailyDayInput {
        utc_date: NaiveDate::from_ymd_opt(2026, 12, 13).unwrap(),
        realized_pnl_gbp: Decimal::new(15, 0),
        unrealized_pnl_gbp: Decimal::ZERO,
        gross_edge_gbp: Decimal::new(25, 0),
        fees_gbp: Decimal::new(5, 0),
        slippage_gbp: Decimal::ZERO,
        trade_count: 4,
        win_count: 3,
        max_intraday_drawdown_bps: 40,
        cost_gate_rejections: 2,
        stale_feed_seconds: 120,
        uptime_seconds: 86_000,
        halt_events: 0,
        profit_lock_events: 1,
        regime_seconds: reg,
        estimated_api_cost_gbp: Decimal::ZERO,
    };

    let hist = vec![
        DailyDayInput {
            utc_date: NaiveDate::from_ymd_opt(2026, 12, 12).unwrap(),
            realized_pnl_gbp: Decimal::new(-12, 0),
            gross_edge_gbp: Decimal::ZERO,
            fees_gbp: Decimal::new(2, 0),
            trade_count: 2,
            win_count: 0,
            ..today.clone()
        },
        today.clone(),
    ];

    let rep = compute_report(&today, &hist);
    assert_eq!(rep.net_pnl_gbp, Decimal::new(15, 0));
    assert_eq!(rep.stale_feed_minutes, Decimal::new(2, 0));
    assert!(rep.trade_win_rate_pct > Decimal::ZERO);
    assert!(rep.profit_factor.is_some_and(|v| v > Decimal::ONE));
    assert!(rep.net_expectancy_gbp > Decimal::ZERO);
    assert_eq!(rep.rolling_7d_net_gbp, Decimal::new(3, 0));
    assert!(rep.uptime_pct > Decimal::new(99, 0));
}

#[derive(Clone, Default)]
struct SharedLogBuffer(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

struct SharedLogWriter(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for SharedLogWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for SharedLogBuffer {
    type Writer = SharedLogWriter;

    fn make_writer(&'a self) -> Self::Writer {
        SharedLogWriter(std::sync::Arc::clone(&self.0))
    }
}

fn install_json_log_capture() -> SharedLogBuffer {
    let buffer = SharedLogBuffer::default();
    let result = tracing_subscriber::fmt()
        .json()
        .with_ansi(false)
        .with_max_level(tracing::Level::INFO)
        .with_writer(buffer.clone())
        .try_init();
    assert!(
        result.is_ok(),
        "log capture subscriber must install before init_json_tracing"
    );
    buffer
}

#[tokio::test]
async fn single_decision_shares_one_trace_id_across_meta_filter_and_accept_logs() {
    use ballast_engine::runtime::{cli_clear, run_daemon_until_shutdown, DaemonConfig};
    use chrono::{Duration as ChronoDur, Utc};
    use futures_util::{SinkExt, StreamExt};
    use std::path::PathBuf;
    use tokio::net::TcpListener;
    use tokio_tungstenite::accept_async;
    use tokio_tungstenite::tungstenite::Message;

    let logs = install_json_log_capture();
    let dir = tempdir_for_logs();
    let db = dir.path().join("trace.sqlite");
    cli_clear(&db, "trace test").unwrap();

    let agent_yaml = dir.path().join("agent.yaml");
    std::fs::write(
        &agent_yaml,
        "mode: meta_filter\nbase_url: \"http://127.0.0.1:1/v1\"\nmodel: \"trace-test\"\napi_key_env: \"\"\nspool_dir: \"agent/spool\"\nfeature_schema_version: 1\ntimeout_ms: 200\n",
    )
    .unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ws_addr = listener.local_addr().unwrap();
    let feed = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let ws = accept_async(stream).await.unwrap();
        let (mut sink, mut read) = ws.split();
        let reader = tokio::spawn(async move { while let Some(Ok(_)) = read.next().await {} });

        let base = Utc::now()
            .date_naive()
            .and_hms_opt(0, 0, 0)
            .unwrap()
            .and_utc();
        for i in 0..21i64 {
            let close = 50_000 + i * 150;
            let t_open = base + ChronoDur::hours(i);
            let t_close = t_open + ChronoDur::hours(1);
            let _ = sink
                .send(Message::Text(
                    serde_json::json!({
                        "event_type": "candle",
                        "symbol": "BTC/GBP",
                        "interval": "h1",
                        "open_time": t_open.to_rfc3339(),
                        "close_time": t_close.to_rfc3339(),
                        "open": (close - 30).to_string(),
                        "high": (close + 40).to_string(),
                        "low": (close - 40).to_string(),
                        "close": close.to_string(),
                        "volume": "5",
                        "closed": true
                    })
                    .to_string()
                    .into(),
                ))
                .await;
            let _ = sink
                .send(Message::Text(
                    serde_json::json!({
                        "event_type": "tick",
                        "symbol": "BTC/GBP",
                        "timestamp": (t_close + ChronoDur::seconds(10)).to_rfc3339(),
                        "bid": (close - 5).to_string(),
                        "ask": (close + 5).to_string(),
                        "last": close.to_string()
                    })
                    .to_string()
                    .into(),
                ))
                .await;
            if i == 19 {
                let _ = sink
                    .send(Message::Text(
                        serde_json::json!({
                            "event_type": "book_snapshot",
                            "symbol": "BTC/GBP",
                            "timestamp": (t_close + ChronoDur::seconds(3599)).to_rfc3339(),
                            "bids": [{"price": (close - 50).to_string(), "quantity": "5"}],
                            "asks": [{"price": (close + 205).to_string(), "quantity": "5"}],
                            "sequence": 1
                        })
                        .to_string()
                        .into(),
                    ))
                    .await;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        // Trade at the entry limit fills the accepted order on a later event.
        let t_fill = base + ChronoDur::hours(21) + ChronoDur::seconds(30);
        let _ = sink
            .send(Message::Text(
                serde_json::json!({
                    "event_type": "trade",
                    "symbol": "BTC/GBP",
                    "timestamp": t_fill.to_rfc3339(),
                    "price": "53000",
                    "quantity": "10",
                    "is_buyer_maker": true
                })
                .to_string()
                .into(),
            ))
            .await;
        let _ = reader.await;
    });

    let (tx, rx) = watch::channel(false);
    let cfg = DaemonConfig {
        db_path: db.clone(),
        risk_config_path: PathBuf::from("../config/risk.example.yaml"),
        fees_config_path: PathBuf::from("../config/fees.example.yaml"),
        agent_config_path: agent_yaml,
        health_bind: "127.0.0.1:0".parse().unwrap(),
        venue: "mock".to_owned(),
        ws_url_override: Some(format!("ws://{ws_addr}")),
        symbols: vec![ballast_engine::Symbol::parse("BTC/GBP").unwrap()],
        intervals: vec![ballast_engine::CandleInterval::H1],
        ..DaemonConfig::default()
    };
    let daemon = tokio::spawn(async move { run_daemon_until_shutdown(cfg, rx).await });

    let deadline = tokio::time::Instant::now() + Duration::from_secs(4);
    while tokio::time::Instant::now() < deadline {
        let current = String::from_utf8_lossy(&logs.0.lock().unwrap()).to_string();
        if (current.contains("order accepted") || current.contains("intent rejected"))
            && current.contains("paper fill")
            && current.contains("meta_filter failed")
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let _ = tx.send(true);
    daemon.await.unwrap().unwrap();
    let _ = feed.await;
    let captured = String::from_utf8_lossy(&logs.0.lock().unwrap()).to_string();

    let parsed: Vec<serde_json::Value> = captured
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect();
    let message = |v: &serde_json::Value| -> String {
        v["fields"]["message"]
            .as_str()
            .or_else(|| v["message"].as_str())
            .unwrap_or("")
            .to_owned()
    };
    let trace_field = |v: &serde_json::Value| -> Option<String> {
        v["fields"]["trace_id"]
            .as_str()
            .or_else(|| v["trace_id"].as_str())
            .map(str::to_owned)
    };

    let accept_line = parsed
        .iter()
        .find(|v| message(v) == "order accepted")
        .expect("meta-filter failure must fail open and reach the accept log");
    let decision_trace = trace_field(accept_line).expect("accept/reject log must carry trace_id");
    assert_eq!(decision_trace.len(), 36, "trace_id must be a UUID");
    let linked_meta = parsed.iter().any(|v| {
        message(v).contains("meta_filter failed")
            && trace_field(v).as_deref() == Some(decision_trace.as_str())
    });
    assert!(
        linked_meta,
        "meta-filter failure and accept/reject for one decision must share trace_id {decision_trace}; logs:\n{captured}"
    );
    // A fill happens on a later market event, so it must carry its own trace_id.
    let fill_line = parsed
        .iter()
        .find(|v| message(v) == "paper fill")
        .expect("fill on the later trade event must log paper fill");
    let fill_trace = trace_field(fill_line).expect("fill log must carry trace_id");
    assert_eq!(fill_trace.len(), 36, "fill trace_id must be a UUID");
    assert_ne!(
        fill_trace, decision_trace,
        "each market event must mint its own trace_id"
    );
}

fn tempdir_for_logs() -> tempfile::TempDir {
    tempfile::tempdir().unwrap()
}

#[test]
fn daily_report_subtracts_estimated_api_cost_and_serializes_decimal_text() {
    let day = DailyDayInput {
        utc_date: NaiveDate::from_ymd_opt(2026, 12, 15).unwrap(),
        realized_pnl_gbp: Decimal::new(15, 0),
        unrealized_pnl_gbp: Decimal::ZERO,
        gross_edge_gbp: Decimal::new(20, 0),
        fees_gbp: Decimal::new(5, 0),
        slippage_gbp: Decimal::ZERO,
        trade_count: 1,
        win_count: 1,
        max_intraday_drawdown_bps: 0,
        cost_gate_rejections: 0,
        stale_feed_seconds: 0,
        uptime_seconds: 86_400,
        halt_events: 0,
        profit_lock_events: 0,
        regime_seconds: BTreeMap::new(),
        estimated_api_cost_gbp: Decimal::new(15, 3),
    };
    let rep = compute_report(&day, std::slice::from_ref(&day));
    assert_eq!(rep.net_pnl_after_fees_gbp, Decimal::new(15, 0));
    assert_eq!(rep.estimated_api_cost_gbp, Decimal::new(15, 3));
    assert_eq!(rep.net_pnl_after_api_cost_gbp, Decimal::new(14985, 3));

    let json = serde_json::to_string(&rep).unwrap();
    let v: serde_json::Value = serde_json::from_str(&json).unwrap();
    assert_eq!(v["net_pnl_after_fees_gbp"], "15");
    assert_eq!(v["estimated_api_cost_gbp"], "0.015");
    assert_eq!(v["net_pnl_after_api_cost_gbp"], "14.985");
    let md = render_markdown(&rep);
    assert!(md.contains("Net PnL (after fees)"));
    assert!(md.contains("Estimated API Cost"));
    assert!(md.contains("Net PnL (after API cost)"));
    assert!(md.contains("£14.985"));

    // A local-runner fixture costs an explicit zero, so net after API cost equals net after fees.
    let local = DailyDayInput {
        estimated_api_cost_gbp: Decimal::ZERO,
        ..day.clone()
    };
    let local_rep = compute_report(&local, std::slice::from_ref(&local));
    assert_eq!(local_rep.estimated_api_cost_gbp, Decimal::ZERO);
    assert_eq!(
        local_rep.net_pnl_after_api_cost_gbp,
        local_rep.net_pnl_after_fees_gbp
    );
}

#[tokio::test]
async fn health_advertises_telemetry_and_serves_telemetry_json_on_loopback() {
    use ballast_engine::observability::{
        serve_health_endpoint_with_state, HealthState, MarketTelemetry, ObservabilityConfig,
        TelemetryCandle, TelemetrySnapshot,
    };

    let health = HealthState::new();
    health.set_telemetry(TelemetrySnapshot {
        venue: "kraken".to_owned(),
        symbols: vec!["BTC/GBP".to_owned()],
        updated_at_utc: "2026-12-15T13:00:00Z".to_owned(),
        markets: vec![MarketTelemetry {
            symbol: "BTC/GBP".to_owned(),
            last: Some("64185.0".to_owned()),
            bid: Some("64180.0".to_owned()),
            ask: Some("64190.0".to_owned()),
            spread_bps: Some("1.55".to_owned()),
            regime: Some(ballast_engine::regime::Regime::Trend),
            adx: Some("28.4".to_owned()),
            atr_bps: Some("14.2".to_owned()),
            rsi: Some("54.1".to_owned()),
            m5_bars: 60,
            h1_bars: 60,
            candles_m5: vec![TelemetryCandle {
                open_time_utc: "2026-12-15T12:55:00Z".to_owned(),
                open: "64100.0".to_owned(),
                high: "64200.0".to_owned(),
                low: "64050.0".to_owned(),
                close: "64185.0".to_owned(),
                volume: "1.25".to_owned(),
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

    let h_body = reqwest::get(format!("http://{addr}/health"))
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    let h_json: serde_json::Value = serde_json::from_str(&h_body).unwrap();
    assert_eq!(h_json["telemetry"], true);

    let t_body = reqwest::get(format!("http://{addr}/telemetry"))
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    let t_json: serde_json::Value = serde_json::from_str(&t_body).unwrap();
    assert_eq!(t_json["venue"], "kraken");
    assert_eq!(t_json["markets"][0]["symbol"], "BTC/GBP");
    assert_eq!(t_json["markets"][0]["m5_bars"], 60);
    assert_eq!(t_json["markets"][0]["candles_m5"][0]["close"], "64185.0");

    let _ = tx.send(true);
}
