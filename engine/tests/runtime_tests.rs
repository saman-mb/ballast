#![forbid(unsafe_code)]

use ballast_engine::runtime::{
    cli_clear, cli_halt, cli_status, run_daemon_until_shutdown, spawn_supervised, DaemonConfig,
};
use ballast_engine::transport::BackoffPolicy;
use ballast_engine::{enforce_scaffold_mode, ConfigError, TradingMode};
use futures_util::StreamExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tempfile::tempdir;
use tokio::net::TcpListener;
use tokio::sync::watch;
use tokio_tungstenite::accept_async;

#[tokio::test]
async fn supervisor_restarts_failed_task_and_daemon_flushes_on_shutdown() {
    let dir = tempdir().unwrap();
    let db = dir.path().join("runtime.sqlite");
    let report_dir = dir.path().join("reports");

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ws_addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        if let Ok((stream, _)) = listener.accept().await {
            let mut ws = accept_async(stream).await.unwrap();
            let _ = ws.next().await;
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    });

    let (tx, rx) = watch::channel(false);
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_c = Arc::clone(&hits);

    let handle = spawn_supervised(
        "mock_adapter",
        BackoffPolicy {
            base: Duration::from_millis(10),
            max: Duration::from_millis(20),
            max_jitter_ms: 0,
        },
        rx.clone(),
        move || {
            let h = Arc::clone(&hits_c);
            async move {
                let n = h.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    Err("simulated crash".to_owned())
                } else {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    Ok(())
                }
            }
        },
    );

    let cfg = DaemonConfig {
        db_path: db.clone(),
        risk_config_path: PathBuf::from("../config/risk.example.yaml"),
        fees_config_path: PathBuf::from("../config/fees.example.yaml"),
        agent_config_path: PathBuf::from("../config/agent.example.yaml"),
        venue: "mock".to_owned(),
        ws_url_override: Some(format!("ws://{ws_addr}")),
        health_bind: "127.0.0.1:0".parse().unwrap(),
        report_dir: Some(report_dir.clone()),
        ..DaemonConfig::default()
    };

    let daemon = tokio::spawn({
        let rx = rx.clone();
        async move { run_daemon_until_shutdown(cfg, rx).await }
    });

    tokio::time::sleep(Duration::from_millis(120)).await;
    let _ = tx.send(true);
    let _ = handle.await;
    daemon.await.unwrap().unwrap();
    assert!(hits.load(Ordering::SeqCst) >= 2);
    assert!(report_dir.exists());

    // Operator CLI: status, clear (rejects empty), halt.
    assert!(cli_clear(&db, "   ").is_err());
    cli_clear(&db, "soak start").unwrap();
    assert!(cli_status(&db)
        .unwrap()
        .contains("kill_switch_engaged=false"));
    cli_halt(&db, "manual stop").unwrap();
    assert!(cli_status(&db)
        .unwrap()
        .contains("kill_switch_engaged=true"));
    assert_eq!(
        enforce_scaffold_mode(TradingMode::Live),
        Err(ConfigError::LiveModeDisabled)
    );
}

#[test]
fn daemon_fails_closed_on_broken_agent_yaml() {
    use ballast_engine::runtime::{run_daemon_until_shutdown, DaemonConfig};
    use tempfile::tempdir;
    use tokio::sync::watch;

    let dir = tempdir().unwrap();
    let bad_agent = dir.path().join("agent.yaml");
    std::fs::write(&bad_agent, "mode: [invalid_yaml\n").unwrap();

    let cfg = DaemonConfig {
        db_path: dir.path().join("ballast.sqlite"),
        risk_config_path: std::path::PathBuf::from("../config/risk.example.yaml"),
        fees_config_path: std::path::PathBuf::from("../config/fees.example.yaml"),
        agent_config_path: bad_agent,
        health_bind: "127.0.0.1:0".parse().unwrap(),
        ..DaemonConfig::default()
    };
    let rt = tokio::runtime::Runtime::new().unwrap();
    let (_tx, rx) = watch::channel(false);
    let res = rt.block_on(run_daemon_until_shutdown(cfg, rx));
    assert!(res.is_err());
}

#[cfg(unix)]
#[test]
fn real_sigterm_subprocess_flushes_and_recovers_cleanly() {
    use ballast_engine::ledger::PaperLedger;
    use std::process::{Command, Stdio};
    use std::time::Duration;
    use tempfile::tempdir;

    let dir = tempdir().unwrap();
    let db = dir.path().join("sigterm.sqlite");
    let bin = env!("CARGO_BIN_EXE_ballast-engine");

    let mut child = Command::new(bin)
        .args([
            "run",
            "--db",
            db.to_str().unwrap(),
            "--risk-config",
            "../config/risk.example.yaml",
            "--fees-config",
            "../config/fees.example.yaml",
            "--agent-config",
            "../config/agent.example.yaml",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn ballast-engine");

    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !db.exists() && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    std::thread::sleep(Duration::from_millis(150));
    let pid = child.id().to_string();
    let status = Command::new("kill")
        .args(["-TERM", &pid])
        .status()
        .expect("send SIGTERM");
    assert!(status.success());

    let exit = child.wait().expect("wait child");
    assert!(exit.success(), "expected clean exit on SIGTERM, got {exit}");

    let ledger = PaperLedger::open(&db).unwrap();
    let rec = ledger.recover().unwrap();
    assert_eq!(rec.accounts.len(), 2);
}

#[tokio::test]
async fn daemon_trips_intraday_halt_on_intra_bar_tick_flattens_and_records_the_trip() {
    use ballast_engine::ledger::PaperLedger;
    use chrono::{Duration as ChronoDur, Utc};
    use futures_util::SinkExt;
    use rust_decimal::Decimal;
    use tokio_tungstenite::tungstenite::Message;

    let dir = tempdir().unwrap();
    let db = dir.path().join("halt.sqlite");
    // A fresh ledger starts with the kill switch engaged; clear it for the soak.
    cli_clear(&db, "paper soak").unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ws_addr = listener.local_addr().unwrap();

    // Scripted feed: a calm H1 uptrend breaks out, the entry fills, then the
    // price crashes through the stop inside an open bar.
    let feed = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let ws = accept_async(stream).await.unwrap();
        let (mut sink, mut read) = ws.split();
        let reader = tokio::spawn(async move { while let Some(Ok(_)) = read.next().await {} });

        let base = Utc::now()
            .date_naive()
            .and_hms_opt(0, 30, 0)
            .unwrap()
            .and_utc();
        let mut frames: Vec<String> = Vec::new();
        for i in 0..21i64 {
            let close = 50_000 + i * 150;
            let t_open = base + ChronoDur::hours(i);
            let t_close = t_open + ChronoDur::hours(1);
            frames.push(
                serde_json::json!({
                    "event_type": "candle",
                    "symbol": "BTC/GBP",
                    "interval": "h1",
                    "open_time": t_open.to_rfc3339(),
                    "close_time": t_close.to_rfc3339(),
                    "open": (close - 50).to_string(),
                    "high": (close + 40).to_string(),
                    "low": (close - 40).to_string(),
                    "close": close.to_string(),
                    "volume": "5",
                    "closed": true
                })
                .to_string(),
            );
            frames.push(
                serde_json::json!({
                    "event_type": "tick",
                    "symbol": "BTC/GBP",
                    "timestamp": (t_close + ChronoDur::seconds(10)).to_rfc3339(),
                    "bid": (close - 5).to_string(),
                    "ask": (close + 5).to_string(),
                    "last": close.to_string()
                })
                .to_string(),
            );
            if i == 19 {
                // A live book (ask above the upcoming breakout close) so the
                // post-only maker entry is accepted by the paper broker.
                frames.push(
                    serde_json::json!({
                        "event_type": "book_snapshot",
                        "symbol": "BTC/GBP",
                        "timestamp": (t_close + ChronoDur::seconds(20)).to_rfc3339(),
                        "bids": [{"price": (close - 50).to_string(), "quantity": "5"}],
                        "asks": [{"price": (close + 205).to_string(), "quantity": "5"}],
                        "sequence": 1
                    })
                    .to_string(),
                );
            }
            if i == 20 {
                // The breakout entry is a post-only limit at the close; a trade
                // at that price fills it.
                frames.push(
                    serde_json::json!({
                        "event_type": "trade",
                        "symbol": "BTC/GBP",
                        "timestamp": (t_close + ChronoDur::seconds(30)).to_rfc3339(),
                        "price": close.to_string(),
                        "quantity": "10",
                        "is_buyer_maker": false
                    })
                    .to_string(),
                );
            }
        }
        // Crash through the hard stop between candle closes. Each crash tick
        // is preceded by a book collapse so the protective market exit prints
        // at the crash price, not at a stale pre-crash level.
        for k in 0..3i64 {
            let ts = base + ChronoDur::hours(21) + ChronoDur::seconds(60 + k * 5);
            frames.push(
                serde_json::json!({
                    "event_type": "book_snapshot",
                    "symbol": "BTC/GBP",
                    "timestamp": ts.to_rfc3339(),
                    "bids": [{"price": "30000", "quantity": "5"}],
                    "asks": [{"price": "30010", "quantity": "5"}],
                    "sequence": u64::try_from(k + 2).unwrap()
                })
                .to_string(),
            );
            frames.push(
                serde_json::json!({
                    "event_type": "tick",
                    "symbol": "BTC/GBP",
                    "timestamp": (ts + ChronoDur::seconds(1)).to_rfc3339(),
                    "bid": "30000",
                    "ask": "30010",
                    "last": "30000"
                })
                .to_string(),
            );
        }

        for f in frames {
            let _ = sink.send(Message::Text(f.into())).await;
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        // Hold the socket open until the daemon shuts down.
        let _ = reader.await;
    });

    let (tx, rx) = watch::channel(false);
    let cfg = DaemonConfig {
        db_path: db.clone(),
        risk_config_path: PathBuf::from("../config/risk.example.yaml"),
        fees_config_path: PathBuf::from("../config/fees.example.yaml"),
        agent_config_path: PathBuf::from("../config/agent.example.yaml"),
        venue: "mock".to_owned(),
        ws_url_override: Some(format!("ws://{ws_addr}")),
        health_bind: "127.0.0.1:0".parse().unwrap(),
        symbols: vec![ballast_engine::Symbol::parse("BTC/GBP").unwrap()],
        intervals: vec![ballast_engine::CandleInterval::H1],
        ..DaemonConfig::default()
    };
    let daemon = tokio::spawn(async move { run_daemon_until_shutdown(cfg, rx).await });

    tokio::time::sleep(Duration::from_secs(3)).await;
    let _ = tx.send(true);
    daemon.await.unwrap().unwrap();
    let _ = feed.await;

    // The kill switch tripped intra-bar and the trip is persisted.
    let ledger = PaperLedger::open(&db).unwrap();
    let rec = ledger.recover().unwrap();
    assert!(rec.kill_switch.is_engaged());
    assert!(rec.open_order_ids.is_empty(), "no order may remain open");
    let pos_a = rec
        .positions
        .iter()
        .find(|(a, s, _)| a == "strategy_a" && s == "BTC/GBP")
        .map(|(_, _, q)| *q)
        .unwrap_or(Decimal::ZERO);
    assert_eq!(pos_a, Decimal::ZERO, "the long must be flattened");
    let cash_b = rec
        .accounts
        .iter()
        .find(|(a, _)| a == "strategy_b")
        .unwrap()
        .1;
    assert_eq!(cash_b, Decimal::new(1000, 0));

    let conn = rusqlite::Connection::open(&db).unwrap();
    let (engaged, reason): (i32, String) = conn
        .query_row(
            "SELECT engaged, reason FROM kill_switch_events ORDER BY rowid DESC LIMIT 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(engaged, 1);
    assert!(
        reason.contains("intraday drawdown halt"),
        "unexpected trip reason: {reason}"
    );

    // Exactly one protective sell, printed at the crash, never a stacked exit.
    let sell_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM fills f JOIN orders o ON o.order_id = f.order_id
             WHERE o.side = 'sell'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(sell_count, 1);
    let sell_price: String = conn
        .query_row(
            "SELECT f.price FROM fills f JOIN orders o ON o.order_id = f.order_id
             WHERE o.side = 'sell'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let sell_price = sell_price.parse::<Decimal>().unwrap();
    assert!(sell_price <= Decimal::new(30_010, 0) && sell_price > Decimal::new(29_000, 0));

    // Shutdown daily stats are written against the day's opening equity, so
    // this crash day is recorded as a loss from the £1,000 open.
    let (start_eq, realized): (String, String) = conn
        .query_row(
            "SELECT starting_equity_gbp, realized_pnl_gbp FROM daily_stats
             WHERE account_id = 'strategy_a'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(start_eq.parse::<Decimal>().unwrap(), Decimal::new(1000, 0));
    assert!(realized.parse::<Decimal>().unwrap() < Decimal::ZERO);

    // The day baseline is the day's opening equity (funded £1,000), and the
    // halt is visible in risk_state.
    let (halted, day_open): (i32, String) = conn
        .query_row(
            "SELECT daily_loss_halted, day_open_equity_gbp FROM risk_state
             WHERE account_id = 'strategy_a'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(halted, 1);
    assert_eq!(day_open.parse::<Decimal>().unwrap(), Decimal::new(1000, 0));
}

#[tokio::test]
async fn second_daemon_and_clear_refuse_while_lease_is_held() {
    use ballast_engine::ledger::LedgerLease;
    use std::sync::atomic::AtomicUsize;

    let dir = tempdir().unwrap();
    let db = dir.path().join("lease.sqlite");
    cli_clear(&db, "paper soak").unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ws_addr = listener.local_addr().unwrap();
    let (connected_tx, connected_rx) = tokio::sync::oneshot::channel::<()>();
    tokio::spawn(async move {
        let mut connected_tx = Some(connected_tx);
        while let Ok((stream, _)) = listener.accept().await {
            let tx = connected_tx.take();
            tokio::spawn(async move {
                let mut ws = accept_async(stream).await.unwrap();
                if let Some(tx) = tx {
                    let _ = tx.send(());
                }
                while let Some(Ok(_)) = ws.next().await {}
            });
        }
    });

    let (tx, rx) = watch::channel(false);
    let cfg = DaemonConfig {
        db_path: db.clone(),
        risk_config_path: PathBuf::from("../config/risk.example.yaml"),
        fees_config_path: PathBuf::from("../config/fees.example.yaml"),
        agent_config_path: PathBuf::from("../config/agent.example.yaml"),
        venue: "mock".to_owned(),
        ws_url_override: Some(format!("ws://{ws_addr}")),
        health_bind: "127.0.0.1:0".parse().unwrap(),
        ..DaemonConfig::default()
    };
    let daemon = tokio::spawn(async move { run_daemon_until_shutdown(cfg, rx).await });
    tokio::time::timeout(Duration::from_secs(3), connected_rx)
        .await
        .expect("daemon connected")
        .unwrap();

    // A second lease acquisition fails while the daemon holds the lock.
    assert!(LedgerLease::try_acquire(&db).is_err());

    // Clear cannot race a live daemon: it refuses and leaves the kill switch as-is.
    cli_halt(&db, "manual halt").unwrap();
    assert!(cli_clear(&db, "should not apply").is_err());
    assert!(cli_status(&db)
        .unwrap()
        .contains("kill_switch_engaged=true"));

    // A second daemon on the same DB path refuses to start.
    let cfg2 = DaemonConfig {
        db_path: db.clone(),
        risk_config_path: PathBuf::from("../config/risk.example.yaml"),
        fees_config_path: PathBuf::from("../config/fees.example.yaml"),
        agent_config_path: PathBuf::from("../config/agent.example.yaml"),
        venue: "mock".to_owned(),
        ws_url_override: Some(format!("ws://{ws_addr}")),
        health_bind: "127.0.0.1:0".parse().unwrap(),
        ..DaemonConfig::default()
    };
    let (_tx2, rx2) = watch::channel(false);
    let second = run_daemon_until_shutdown(cfg2, rx2).await;
    assert!(second.is_err(), "second daemon must refuse to start");
    assert!(cli_status(&db)
        .unwrap()
        .contains("kill_switch_engaged=true"));

    let _ = tx.send(true);
    daemon.await.unwrap().unwrap();

    // Once the daemon stops, the lease is released and clear succeeds.
    cli_clear(&db, "operator cleared").unwrap();
    assert!(cli_status(&db)
        .unwrap()
        .contains("kill_switch_engaged=false"));
    let _ = AtomicUsize::new(0);
}

#[tokio::test]
async fn daemon_trips_error_streak_on_repeated_disconnects_and_persists_event() {
    use ballast_engine::ledger::PaperLedger;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let dir = tempdir().unwrap();
    let db = dir.path().join("disconnect.sqlite");
    cli_clear(&db, "paper soak").unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ws_addr = listener.local_addr().unwrap();
    let connections = Arc::new(AtomicUsize::new(0));
    let connections_srv = Arc::clone(&connections);
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            connections_srv.fetch_add(1, Ordering::SeqCst);
            tokio::spawn(async move {
                if let Ok(mut ws) = accept_async(stream).await {
                    let _ = tokio::time::timeout(Duration::from_millis(20), ws.next()).await;
                    let _ = ws.close(None).await;
                }
            });
        }
    });

    let (tx, rx) = watch::channel(false);
    let cfg = DaemonConfig {
        db_path: db.clone(),
        risk_config_path: PathBuf::from("../config/risk.example.yaml"),
        fees_config_path: PathBuf::from("../config/fees.example.yaml"),
        agent_config_path: PathBuf::from("../config/agent.example.yaml"),
        venue: "mock".to_owned(),
        ws_url_override: Some(format!("ws://{ws_addr}")),
        health_bind: "127.0.0.1:0".parse().unwrap(),
        ..DaemonConfig::default()
    };
    let daemon = tokio::spawn(async move { run_daemon_until_shutdown(cfg, rx).await });

    tokio::time::sleep(Duration::from_secs(2)).await;
    let _ = tx.send(true);
    daemon.await.unwrap().unwrap();

    assert!(connections.load(Ordering::SeqCst) >= 5);
    let ledger = PaperLedger::open(&db).unwrap();
    let rec = ledger.recover().unwrap();
    assert!(
        rec.kill_switch.is_engaged(),
        "error streak must engage kill switch"
    );

    let conn = rusqlite::Connection::open(&db).unwrap();
    let reason: String = conn
        .query_row(
            "SELECT reason FROM kill_switch_events ORDER BY rowid DESC LIMIT 1",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(
        reason.contains("error streak halt"),
        "kill_switch_events must record the error-streak trip, got {reason:?}"
    );
}

#[test]
fn process_wide_gross_exposure_uses_both_accounts_and_blocks_a_second_full_book() {
    use ballast_engine::fx::GbpFxRates;
    use ballast_engine::paper_broker::{PaperFillBroker, VenueFeeSchedule};
    use ballast_engine::risk::{assess, ExposureSnapshot};
    use ballast_engine::runtime::process_open_exposure_gbp;
    use ballast_engine::{RiskLimits, RiskReject};
    use rust_decimal::prelude::ToPrimitive;
    use rust_decimal::Decimal;
    use std::collections::HashMap;

    let fx = GbpFxRates::new();
    let mut last_prices = HashMap::new();
    last_prices.insert("BTC/GBP".to_owned(), Decimal::new(50_000, 0));
    let broker_a = PaperFillBroker::new_for_account(
        "strategy_a",
        "mock",
        Decimal::new(1000, 0),
        VenueFeeSchedule::default(),
    );
    let broker_b = PaperFillBroker::new_for_account(
        "strategy_b",
        "mock",
        Decimal::new(1000, 0),
        VenueFeeSchedule::default(),
    );
    // Each account holds £500 (0.01 BTC at £50,000): combined is the full £1,000 gross cap.
    for broker in [&broker_a, &broker_b] {
        broker.rehydrate(
            Decimal::new(500, 0),
            HashMap::from([("BTC/GBP".to_owned(), Decimal::new(1, 2))]),
            Vec::new(),
            1,
        );
    }
    let combined = process_open_exposure_gbp(&[&broker_a, &broker_b], &last_prices, &fx);
    assert_eq!(combined, Decimal::new(1000, 0));
    let combined_pence = (combined * Decimal::new(100, 0)).to_i64().unwrap();
    assert_eq!(
        assess(
            &RiskLimits::scaffold_defaults(),
            ExposureSnapshot {
                order_notional_gbp_pence: 50_000,
                open_gross_exposure_gbp_pence: combined_pence,
                day_drawdown_bps: 0,
            }
        ),
        Err(RiskReject::ExposureTooLarge)
    );
}

#[tokio::test]
async fn daemon_calls_on_cancel_on_zero_fill_ioc_exit_and_retries_after_cancel() {
    use ballast_engine::ledger::PaperLedger;
    use chrono::{Duration as ChronoDur, Utc};
    use futures_util::SinkExt;
    use rust_decimal::Decimal;
    use tokio_tungstenite::tungstenite::Message;

    let dir = tempdir().unwrap();
    let db = dir.path().join("cancel.sqlite");
    cli_clear(&db, "paper soak").unwrap();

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
        // Live book so the post-only Strategy B entry is accepted.
        let _ = sink
            .send(Message::Text(
                serde_json::json!({
                    "event_type": "book_snapshot",
                    "symbol": "BTC/GBP",
                    "timestamp": base.to_rfc3339(),
                    "bids": [{"price": "49990", "quantity": "5"}],
                    "asks": [{"price": "50000", "quantity": "5"}],
                    "sequence": 1
                })
                .to_string()
                .into(),
            ))
            .await;

        // Warm Strategy B (bb 20, rsi 14) with flat 5m candles.
        for i in 0..25i64 {
            let t_open = base + ChronoDur::minutes(i * 5);
            let t_close = t_open + ChronoDur::minutes(5);
            let _ = sink
                .send(Message::Text(
                    serde_json::json!({
                        "event_type": "candle",
                        "symbol": "BTC/GBP",
                        "interval": "m5",
                        "open_time": t_open.to_rfc3339(),
                        "close_time": t_close.to_rfc3339(),
                        "open": "50000",
                        "high": "50010",
                        "low": "49990",
                        "close": "50000",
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
                        "timestamp": (t_close + ChronoDur::seconds(1)).to_rfc3339(),
                        "bid": "49995",
                        "ask": "50005",
                        "last": "50000"
                    })
                    .to_string()
                    .into(),
                ))
                .await;
            tokio::time::sleep(Duration::from_millis(1)).await;
        }

        // Dip candle emits a post-only entry at 48,000.
        let t_open = base + ChronoDur::minutes(125);
        let t_close = t_open + ChronoDur::minutes(5);
        let _ = sink
            .send(Message::Text(
                serde_json::json!({
                    "event_type": "candle",
                    "symbol": "BTC/GBP",
                    "interval": "m5",
                    "open_time": t_open.to_rfc3339(),
                    "close_time": t_close.to_rfc3339(),
                    "open": "50000",
                    "high": "50000",
                    "low": "47990",
                    "close": "48000",
                    "volume": "5",
                    "closed": true
                })
                .to_string()
                .into(),
            ))
            .await;
        // Fill the entry limit.
        let _ = sink
            .send(Message::Text(
                serde_json::json!({
                    "event_type": "trade",
                    "symbol": "BTC/GBP",
                    "timestamp": (t_close + ChronoDur::seconds(2)).to_rfc3339(),
                    "price": "48000",
                    "quantity": "10",
                    "is_buyer_maker": true
                })
                .to_string()
                .into(),
            ))
            .await;
        // Empty bid book: the hard-stop IOC exit cannot fill.
        let t_empty = t_close + ChronoDur::seconds(5);
        let _ = sink
            .send(Message::Text(
                serde_json::json!({
                    "event_type": "book_snapshot",
                    "symbol": "BTC/GBP",
                    "timestamp": t_empty.to_rfc3339(),
                    "bids": [],
                    "asks": [{"price": "46010", "quantity": "5"}],
                    "sequence": 2
                })
                .to_string()
                .into(),
            ))
            .await;
        // First crash tick emits the protective exit order.
        let _ = sink
            .send(Message::Text(
                serde_json::json!({
                    "event_type": "tick",
                    "symbol": "BTC/GBP",
                    "timestamp": (t_empty + ChronoDur::seconds(1)).to_rfc3339(),
                    "bid": "46000",
                    "ask": "46010",
                    "last": "46000"
                })
                .to_string()
                .into(),
            ))
            .await;
        // Second tick: IOC walk finds no bids -> zero fill cancel -> on_cancel
        // clears pending_exit so on_tick can emit the exit again.
        let _ = sink
            .send(Message::Text(
                serde_json::json!({
                    "event_type": "tick",
                    "symbol": "BTC/GBP",
                    "timestamp": (t_empty + ChronoDur::seconds(2)).to_rfc3339(),
                    "bid": "46000",
                    "ask": "46010",
                    "last": "46000"
                })
                .to_string()
                .into(),
            ))
            .await;
        // Restore bids so the retried exit can fill.
        let _ = sink
            .send(Message::Text(
                serde_json::json!({
                    "event_type": "book_snapshot",
                    "symbol": "BTC/GBP",
                    "timestamp": (t_empty + ChronoDur::seconds(3)).to_rfc3339(),
                    "bids": [{"price": "46000", "quantity": "5"}],
                    "asks": [{"price": "46010", "quantity": "5"}],
                    "sequence": 3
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
                    "timestamp": (t_empty + ChronoDur::seconds(4)).to_rfc3339(),
                    "bid": "46000",
                    "ask": "46010",
                    "last": "46000"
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
        agent_config_path: PathBuf::from("../config/agent.example.yaml"),
        venue: "mock".to_owned(),
        ws_url_override: Some(format!("ws://{ws_addr}")),
        health_bind: "127.0.0.1:0".parse().unwrap(),
        symbols: vec![ballast_engine::Symbol::parse("BTC/GBP").unwrap()],
        intervals: vec![ballast_engine::CandleInterval::M5],
        ..DaemonConfig::default()
    };
    let daemon = tokio::spawn(async move { run_daemon_until_shutdown(cfg, rx).await });
    tokio::time::sleep(Duration::from_secs(2)).await;
    let _ = tx.send(true);
    daemon.await.unwrap().unwrap();
    let _ = feed.await;

    let ledger = PaperLedger::open(&db).unwrap();
    let rec = ledger.recover().unwrap();
    let pos = rec
        .positions
        .iter()
        .find(|(a, s, _)| a == "strategy_b" && s == "BTC/GBP")
        .map(|(_, _, q)| *q)
        .unwrap_or(Decimal::ZERO);
    assert_eq!(
        pos,
        Decimal::ZERO,
        "position must be flattened by the retried exit after on_cancel cleared pending_exit"
    );
    let conn = rusqlite::Connection::open(&db).unwrap();
    let cancelled_sells: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM paper_open_orders WHERE account_id = 'strategy_b' AND side = 'sell' AND status = 'cancelled'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(
        cancelled_sells >= 1,
        "the zero-fill IOC exit must be recorded as cancelled"
    );
    let persisted: Option<(Option<String>, i32)> = conn
        .query_row(
            "SELECT entry_price, pending_exit FROM strategy_state WHERE account_id = 'strategy_b' AND symbol = 'BTC/GBP'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .ok();
    let (entry_price, pending_exit) = persisted.expect("strategy state persisted");
    assert_eq!(entry_price, None);
    assert_eq!(pending_exit, 0);
}
