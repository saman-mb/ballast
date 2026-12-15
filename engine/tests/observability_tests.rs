use ballast_engine::observability::{maybe_send_alert, serve_health_endpoint, ObservabilityConfig};
use ballast_engine::report::{compute_report, render_markdown, DailyDayInput};
use chrono::NaiveDate;
use rust_decimal::Decimal;
use std::collections::BTreeMap;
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
        realized_pnl_gbp: Decimal::new(20, 0),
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
    };
    let d2 = DailyDayInput {
        utc_date: NaiveDate::from_ymd_opt(2026, 12, 11).unwrap(),
        realized_pnl_gbp: Decimal::new(-5, 0),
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
        realized_pnl_gbp: Decimal::new(20, 0),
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
    };

    let hist = vec![
        DailyDayInput {
            utc_date: NaiveDate::from_ymd_opt(2026, 12, 12).unwrap(),
            realized_pnl_gbp: Decimal::new(-10, 0),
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
    assert!(rep.profit_factor > Decimal::ONE);
    assert!(rep.net_expectancy_gbp > Decimal::ZERO);
    assert_eq!(rep.rolling_7d_net_gbp, Decimal::new(3, 0));
    assert!(rep.uptime_pct > Decimal::new(99, 0));
}
