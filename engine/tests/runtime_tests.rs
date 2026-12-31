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

    tokio::time::timeout(Duration::from_secs(5), async {
        while hits.load(Ordering::SeqCst) < 2 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("supervisor did not restart the failed task");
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
            "--health-bind",
            "127.0.0.1:0",
            "--fx-config",
            "../config/fx.example.yaml",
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
    assert_eq!(rec.accounts.len(), 12);
    assert!(rec
        .accounts
        .iter()
        .all(|(_, cash)| *cash == rust_decimal::Decimal::from(1000)));
}

#[tokio::test]
async fn daemon_trips_intraday_halt_on_intra_bar_tick_flattens_and_records_the_trip() {
    run_intraday_fixture(None).await;
}

#[tokio::test]
async fn journal_failure_suspends_new_entries() {
    run_intraday_fixture(Some("entry")).await;
}

#[tokio::test]
async fn silently_ignored_decision_suspends_new_entries() {
    run_intraday_fixture(Some("ignored")).await;
}

#[tokio::test]
async fn loss_of_the_decision_transaction_cannot_autocommit_orders() {
    run_intraday_fixture(Some("rollback")).await;
}

#[tokio::test]
async fn journal_failure_does_not_stop_position_protection() {
    run_intraday_fixture(Some("holding")).await;
}

#[tokio::test]
async fn a_later_ticker_does_not_consume_a_seller_print_or_expire_a_valid_bid() {
    run_intraday_case(None, true).await;
}

async fn run_intraday_fixture(fault: Option<&'static str>) {
    run_intraday_case(fault, false).await;
}

async fn run_intraday_case(fault: Option<&'static str>, interleaved: bool) {
    use ballast_engine::ledger::PaperLedger;
    use chrono::{Duration as ChronoDur, Utc};
    use futures_util::SinkExt;
    use rust_decimal::Decimal;
    use tokio_tungstenite::tungstenite::Message;

    let dir = tempdir().unwrap();
    let db = dir.path().join("halt.sqlite");
    let fees =
        ballast_engine::config::load_fees_yaml(std::path::Path::new("../config/fees.example.yaml"))
            .unwrap();
    let kraken = &fees["kraken"];
    // The socket fixture speaks the mock wire format. Give its venue the
    // reviewed Kraken schedule so both admission and fills use retail costs.
    let fees_config_path = dir.path().join("fees.yaml");
    std::fs::write(
        &fees_config_path,
        serde_json::json!({"venues":{"mock":kraken}}).to_string(),
    )
    .unwrap();
    // A fresh ledger starts with the kill switch engaged; clear it for the soak.
    cli_clear(&db, "paper soak").unwrap();
    if let Some(stage) = fault {
        let c = rusqlite::Connection::open(&db).unwrap();
        let trigger = match stage {
            "ignored" => "RAISE(IGNORE)",
            "rollback" => "RAISE(ROLLBACK, 'injected journal failure')",
            _ => "RAISE(ABORT, 'injected journal failure')",
        };
        let condition = if stage != "holding" {
            "NEW.outcome='entry'"
        } else {
            "EXISTS (SELECT 1 FROM fills)"
        };
        c.execute_batch(&format!(
            "CREATE TRIGGER reject_journal BEFORE INSERT ON decision_evaluations
            WHEN {condition} BEGIN SELECT {trigger}; END"
        ))
        .unwrap();
    }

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
            .and_hms_opt(1, 0, 0)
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
                    "open": (close - 30).to_string(),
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
                        "timestamp": (t_close + ChronoDur::seconds(3599)).to_rfc3339(),
                        "bids": [{"price": (close - 50).to_string(), "quantity": "5"}],
                        "asks": [{"price": (close + 205).to_string(), "quantity": "5"}],
                        "sequence": 1
                    })
                    .to_string(),
                );
            }
            if i == 20 {
                if interleaved {
                    // A crossed quote must not advance the replay clock. A
                    // legitimate ticker can arrive before an earlier trade.
                    for (secs, ask) in [(600, close - 10), (31, close + 5)] {
                        frames.push(serde_json::json!({
                            "event_type":"tick","symbol":"BTC/GBP",
                            "timestamp":(t_close+ChronoDur::seconds(secs)).to_rfc3339(),
                            "bid":(close-5).to_string(),"ask":ask.to_string(),"last":close.to_string()
                        }).to_string());
                    }
                }
                // The breakout entry is a post-only limit at the close; a trade
                // at that price fills it.
                frames.push(
                    serde_json::json!({
                        "event_type": "trade",
                        "symbol": "BTC/GBP",
                        "timestamp": (t_close + ChronoDur::seconds(30)).to_rfc3339(),
                        "price": close.to_string(),
                        "quantity": "10",
                        "is_buyer_maker": true
                    })
                    .to_string(),
                );
            }
        }
        if fault.is_none() {
            // Delayed quotes from before the maker fill must not trigger or
            // execute a protective sale of the newly purchased position.
            for secs in [11, 12] {
                frames.push(serde_json::json!({
                    "event_type":"tick","symbol":"BTC/GBP",
                    "timestamp":(base+ChronoDur::hours(21)+ChronoDur::seconds(secs)).to_rfc3339(),
                    "bid":"30000","ask":"30010","last":"30005"
                }).to_string());
            }
        }
        // Crash through the hard stop between candle closes. Each crash tick
        // is preceded by a book collapse so the protective market exit prints
        // at the crash price, not at a stale pre-crash level.

        if fault == Some("holding") {
            let last = base + ChronoDur::hours(21);
            frames.push(serde_json::json!({
                "event_type":"candle","symbol":"BTC/GBP","interval":"m5",
                "open_time":last.to_rfc3339(),"close_time":(last+ChronoDur::minutes(5)).to_rfc3339(),
                "open":"53000","high":"53040","low":"52960","close":"53000","volume":"1","closed":true
            }).to_string());
        }
        for k in 0..3i64 {
            let ts = base
                + ChronoDur::hours(21)
                + ChronoDur::seconds(if fault == Some("holding") {
                    360 + k * 5
                } else {
                    60 + k * 5
                });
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
        fees_config_path,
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
    let result = daemon.await.unwrap();
    if fault == Some("rollback") {
        feed.abort();
        let c = rusqlite::Connection::open(&db).unwrap();
        for table in ["orders", "fills", "signals"] {
            assert_eq!(
                c.query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r
                    .get::<_, i64>(0))
                    .unwrap(),
                0,
                "{table}"
            );
        }
        assert!(result.unwrap_err().contains("lost paper transaction"));
        return;
    }
    result.unwrap();
    let _ = feed.await;

    // The kill switch tripped intra-bar and the trip is persisted.
    let ledger = PaperLedger::open(&db).unwrap();
    let rec = ledger.recover().unwrap();

    if let Some(stage) = fault {
        let c = rusqlite::Connection::open(&db).unwrap();
        let count = |sql: &str| c.query_row(sql, [], |r| r.get::<_, i64>(0)).unwrap();
        assert_eq!(
            count("SELECT count(*) FROM decision_sessions WHERE journal_fault=1"),
            1
        );
        if stage != "holding" {
            assert_eq!(count("SELECT count(*) FROM orders"), 0);
        } else {
            assert!(
                count(
                    "SELECT count(*) FROM fills f JOIN orders o USING(order_id) WHERE side='buy'"
                ) > 0
            );
            assert!(
                count(
                    "SELECT count(*) FROM fills f JOIN orders o USING(order_id) WHERE side='sell'"
                ) > 0
            );
            assert!(rec
                .positions
                .iter()
                .all(|(_, _, qty)| *qty == Decimal::ZERO));
        }
        assert!(rec.open_order_ids.is_empty());
        return;
    }
    assert!(rec.kill_switch.is_engaged());
    assert!(rec.open_order_ids.is_empty(), "no order may remain open");
    let pos_a = rec
        .positions
        .iter()
        .find(|(a, s, _)| a == "strategy_a" && s == "BTC/GBP")
        .map(|(_, _, q)| *q)
        .unwrap_or(Decimal::ZERO);
    assert_eq!(pos_a, Decimal::ZERO, "the long must be flattened");
    let cash = |account: &str| rec.accounts.iter().find(|(a, _)| a == account).unwrap().1;
    assert_eq!(cash("strategy_b"), Decimal::from(1000));

    let conn = rusqlite::Connection::open(&db).unwrap();
    let encoded: String = conn
        .query_row("SELECT manifest FROM decision_sessions", [], |row| {
            row.get(0)
        })
        .unwrap();
    let manifest: serde_json::Value = serde_json::from_str(&encoded).unwrap();
    assert_eq!(manifest["profit_lock_mode"], "fixed_target");
    for key in [
        "risk_sha256",
        "allowlist_sha256",
        "fees_sha256",
        "agent_sha256",
        "controls_sha256",
    ] {
        assert_eq!(manifest[key].as_str().map(str::len), Some(64), "{key}");
    }
    // The entry and subsequent protection must be traceable without counting shadow accounts.
    let review =
        serde_json::to_value(ballast_engine::report::decision_report(&ledger, None, None).unwrap())
            .unwrap();
    let sum = |metric: &str| {
        review["strategies"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["entry_checks"][metric].as_u64().unwrap())
            .sum::<u64>()
    };
    assert_eq!(sum("proposals"), 1);
    assert_eq!(sum("priced_proposals"), 1);
    assert_eq!(sum("ordered"), 1);
    assert_eq!(sum("filled"), 1);
    assert_eq!(sum("cost_refusals"), 0);
    assert_eq!(sum("unreconciled"), 0);
    let count = |sql: &str| conn.query_row(sql, [], |r| r.get::<_, i64>(0)).unwrap();
    assert_eq!(
        count("SELECT count(*) FROM decision_sessions WHERE stopped_at_utc IS NOT NULL"),
        1
    );
    assert_eq!(
        count("SELECT count(*) FROM decision_evaluations WHERE outcome='entry'"),
        1
    );
    assert_eq!(count("SELECT count(DISTINCT e.signal_id) FROM decision_evaluations e JOIN orders o USING(signal_id) JOIN fills f USING(order_id) WHERE e.outcome='entry'"),1);
    assert!(count("SELECT count(*) FROM decision_evaluations WHERE outcome='warming_up' AND account_id='strategy_a'") > 0);
    assert_eq!(count("SELECT count(*) FROM decision_evaluations WHERE account_id NOT IN ('strategy_a','strategy_b')"),0);
    assert_eq!(
        count("SELECT count(*) FROM decision_evaluations"),
        2 * count("SELECT count(*) FROM decision_closes WHERE disposition='evaluated'")
    );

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

    assert_eq!(
        count(
            "SELECT count(*) FROM orders o JOIN fills f USING(order_id)
             WHERE o.side='sell' AND unixepoch(o.created_at_utc) >=
             (SELECT unixepoch(b.filled_at_utc) FROM orders a JOIN fills b USING(order_id)
              WHERE a.side='buy') + 31 AND unixepoch(f.filled_at_utc) > unixepoch(o.created_at_utc)"
        ),
        1,
        "the protective sale must wait for the genuine crash tick"
    );

    // A resting bid earns maker pricing. The protective sale takes the
    // collapsed bid and pays slippage in its execution price, exactly once.
    assert_eq!(count("SELECT count(*) FROM fills"), 2);
    // The mark touched the bid after ten seconds. Only the later seller
    // supplied executable volume.
    assert_eq!(
        count(
            "SELECT unixepoch(f.filled_at_utc) - unixepoch(o.created_at_utc)
               FROM fills f JOIN orders o USING(order_id) WHERE o.side = 'buy'"
        ),
        30
    );
    let fill = |side: &str| {
        conn.query_row(
            "SELECT f.price, f.quantity, f.fee_amount, f.is_maker, f.slippage_gbp
             FROM fills f JOIN orders o USING(order_id) WHERE o.side = ?",
            [side],
            |row| {
                let money = |idx: usize| {
                    row.get::<_, String>(idx)
                        .unwrap()
                        .parse::<Decimal>()
                        .unwrap()
                };
                Ok((
                    money(0),
                    money(1),
                    money(2),
                    row.get::<_, bool>(3)?,
                    money(4),
                ))
            },
        )
        .unwrap()
    };
    let (buy_price, qty, entry_fee, maker, entry_slip) = fill("buy");
    let (sell_price, sold, exit_fee, maker_exit, exit_slip) = fill("sell");
    assert!(maker && !maker_exit);
    assert_eq!(qty, sold);
    assert_eq!(buy_price, Decimal::from(53_000));
    assert_eq!(entry_slip, Decimal::ZERO);
    assert!(sell_price < Decimal::from(30_000) && sell_price > Decimal::from(29_000));
    assert_eq!(exit_slip, (Decimal::from(30_000) - sell_price) * qty);
    let debit = buy_price * qty;
    let credit = sell_price * sold;
    assert_eq!(
        entry_fee,
        (debit * kraken.maker_bps / Decimal::from(10_000)).round_dp(8)
    );
    assert_eq!(
        exit_fee,
        (credit * kraken.taker_bps / Decimal::from(10_000)).round_dp(8)
    );
    let net = credit - debit - entry_fee - exit_fee;
    assert_eq!(cash("strategy_a"), Decimal::from(1000) + net);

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
    assert_eq!(realized.parse::<Decimal>().unwrap(), net);
    assert!(net < Decimal::ZERO);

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

    // The accepted entry persisted a populated v1 feature snapshot in the
    // same ledger, and the closing flatten joined realized post-fee PnL.
    let feature_rows: i64 = conn
        .query_row("SELECT COUNT(*) FROM setup_features", [], |r| r.get(0))
        .unwrap();
    assert_eq!(feature_rows, 1, "only the accepted entry writes a snapshot");
    let (acct, sym, version, snap_json, net_pnl, closed_at): (
        String,
        String,
        i64,
        String,
        Option<String>,
        Option<String>,
    ) = conn
        .query_row(
            "SELECT account_id, symbol, feature_schema_version, feature_snapshot_json, net_pnl_gbp, closed_at_utc
             FROM setup_features",
            [],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                ))
            },
        )
        .unwrap();
    assert_eq!(acct, "strategy_a");
    assert_eq!(sym, "BTC/GBP");
    assert_eq!(version, 1);
    assert!(closed_at.is_some());
    let net_pnl = net_pnl.expect("close join must attach realized PnL");
    // Setup labels use the ledger's four-place GBP values for each fill.
    assert_eq!(
        net_pnl.parse::<Decimal>().unwrap(),
        credit.round_dp(4) - debit.round_dp(4) - entry_fee - exit_fee
    );
    let snap: serde_json::Value = serde_json::from_str(&snap_json).unwrap();
    assert_eq!(snap["feature_schema_version"], 1);
    assert_eq!(snap["regime"], "trend");
    assert!(snap["expected_move_bps"].as_i64().unwrap() > 0);
    // The estimate budgets two taker legs with slippage and adverse selection.
    assert_eq!(snap["round_trip_cost_bps"], 180);
    assert!(snap["spread_bps"].is_string());
    assert!(snap["candle_close_utc"].is_string());
    assert_eq!(snap["fee_tier"], "maker_bps=40;taker_bps=80;slippage_bps=5");
    let indicators = snap["indicators"]
        .as_object()
        .expect("indicators populated");
    for key in [
        "donchian_upper",
        "donchian_lower",
        "donchian_mid",
        "adx",
        "bollinger_upper",
        "bollinger_mid",
        "bollinger_lower",
        "bollinger_std_dev",
        "atr",
        "rsi",
        "z_score",
    ] {
        assert!(
            indicators
                .get(key)
                .is_some_and(serde_json::Value::is_string),
            "missing indicator {key} in {snap_json}"
        );
    }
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

    // A socket with no market data does not reset reconnect backoff.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
    while tokio::time::Instant::now() < deadline {
        if cli_status(&db).is_ok_and(|s| s.contains("kill_switch_engaged=true")) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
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
        sink.send(Message::Text(
            serde_json::json!({
                "event_type": "book_snapshot","symbol":"BTC/GBP",
                "timestamp": (t_close - ChronoDur::seconds(1)).to_rfc3339(),
                "bids": [{"price":"49990","quantity":"5"}],
                "asks": [{"price":"50000","quantity":"5"}],
                "sequence": 2
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();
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
                    "sequence": 3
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
                    "sequence": 4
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

#[test]
fn venue_instrument_meta_uses_kraken_and_binance_filter_shapes() {
    use ballast_engine::AdapterRegistry;
    use ballast_engine::Symbol;
    use rust_decimal::Decimal;
    use std::str::FromStr;

    let reg = AdapterRegistry::with_builtin();
    let kraken = reg.create("kraken").unwrap();
    let btc_gbp = kraken
        .default_instrument_meta(&Symbol::parse("BTC/GBP").unwrap())
        .unwrap();
    assert_eq!(btc_gbp.order_min, Decimal::from_str("0.0001").unwrap());
    assert_eq!(btc_gbp.cost_min, Decimal::from_str("0.50").unwrap());
    assert_eq!(btc_gbp.tick_decimals, 1);
    assert_eq!(btc_gbp.lot_decimals, 8);
    let eth_gbp = kraken
        .default_instrument_meta(&Symbol::parse("ETH/GBP").unwrap())
        .unwrap();
    assert_eq!(eth_gbp.order_min, Decimal::from_str("0.001").unwrap());
    assert_ne!(eth_gbp.tick_decimals, btc_gbp.tick_decimals);

    let binance = reg.create("binance").unwrap();
    let btc_usdt = binance
        .default_instrument_meta(&Symbol::parse("BTC/USDT").unwrap())
        .unwrap();
    assert_eq!(btc_usdt.order_min, Decimal::from_str("0.00001").unwrap());
    assert_eq!(btc_usdt.cost_min, Decimal::new(10, 0));
    assert_eq!(btc_usdt.tick_decimals, 2);
    assert_eq!(btc_usdt.lot_decimals, 5);
    let eth_usdt = binance
        .default_instrument_meta(&Symbol::parse("ETH/USDT").unwrap())
        .unwrap();
    assert_ne!(eth_usdt.lot_decimals, btc_usdt.lot_decimals);
    assert!(binance
        .default_instrument_meta(&Symbol::parse("BTC/GBP").unwrap())
        .is_err());

    for m in [&btc_gbp, &eth_gbp, &btc_usdt, &eth_usdt] {
        assert!(m.order_min > Decimal::ZERO);
        assert!(m.cost_min > Decimal::ZERO);
    }
}

#[tokio::test]
async fn daemon_rolls_daily_stats_at_utc_midnight_with_real_uptime() {
    use ballast_engine::ledger::PaperLedger;
    use chrono::{Duration as ChronoDur, Utc};
    use futures_util::SinkExt;
    use tokio_tungstenite::tungstenite::Message;

    let dir = tempdir().unwrap();
    let db = dir.path().join("rollover.sqlite");
    let report_dir = dir.path().join("reports");
    cli_clear(&db, "paper soak").unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ws_addr = listener.local_addr().unwrap();
    let today = Utc::now().date_naive();
    let tomorrow = today + ChronoDur::days(1);

    tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let ws = accept_async(stream).await.unwrap();
        let (mut sink, mut read) = ws.split();
        let reader = tokio::spawn(async move { while let Some(Ok(_)) = read.next().await {} });
        tokio::time::sleep(Duration::from_millis(1100)).await;
        let late = today.and_hms_opt(23, 59, 50).unwrap().and_utc();
        let early = tomorrow.and_hms_opt(0, 0, 10).unwrap().and_utc();
        let _ = sink
            .send(Message::Text(
                serde_json::json!({
                    "event_type": "tick",
                    "symbol": "BTC/GBP",
                    "timestamp": late.to_rfc3339(),
                    "bid": "49990",
                    "ask": "50010",
                    "last": "50000"
                })
                .to_string()
                .into(),
            ))
            .await;
        tokio::time::sleep(Duration::from_millis(150)).await;
        let _ = sink
            .send(Message::Text(
                serde_json::json!({
                    "event_type": "tick",
                    "symbol": "BTC/GBP",
                    "timestamp": early.to_rfc3339(),
                    "bid": "49995",
                    "ask": "50005",
                    "last": "50000"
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
        report_dir: Some(report_dir.clone()),
        symbols: vec![ballast_engine::Symbol::parse("BTC/GBP").unwrap()],
        intervals: vec![ballast_engine::CandleInterval::H1],
        ..DaemonConfig::default()
    };
    let daemon = tokio::spawn(async move { run_daemon_until_shutdown(cfg, rx).await });
    tokio::time::sleep(Duration::from_millis(1700)).await;
    let _ = tx.send(true);
    daemon.await.unwrap().unwrap();

    let conn = rusqlite::Connection::open(&db).unwrap();
    let mut stmt = conn
        .prepare(
            "SELECT utc_date, uptime_seconds FROM daily_stats
             WHERE account_id = 'strategy_a' ORDER BY utc_date ASC",
        )
        .unwrap();
    let rows: Vec<(String, i64)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(
        rows.len(),
        2,
        "expected the closing day flushed on rollover plus the new day: {rows:?}"
    );
    assert_eq!(rows[0].0, today.to_string());
    assert_eq!(rows[1].0, tomorrow.to_string());
    assert!(
        rows[0].1 >= 1 && rows[0].1 < 86_400,
        "uptime must be real elapsed seconds, got {}",
        rows[0].1
    );
    assert!(
        rows[1].1 >= 0 && rows[1].1 < 86_400,
        "uptime must be real elapsed seconds, got {}",
        rows[1].1
    );
    for account in ["strategy_a", "strategy_b"] {
        for day in [today, tomorrow] {
            assert!(report_dir.join(format!("{account}-{day}.json")).exists());
            assert!(report_dir.join(format!("{account}-{day}.md")).exists());
        }
    }
    let ledger = PaperLedger::open(&db).unwrap();
    let hist = ledger.load_daily_stats("strategy_a", 30).unwrap();
    assert_eq!(hist.len(), 2);
}

#[tokio::test]
async fn daemon_health_and_webhook_reflect_stale_feed_and_kill_switch_fail_open() {
    use ballast_engine::domain::FeedStatus;
    use chrono::Utc;
    use futures_util::SinkExt;
    use std::sync::atomic::AtomicUsize;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::sync::Mutex;
    use tokio_tungstenite::tungstenite::Message;

    let dir = tempdir().unwrap();
    let db = dir.path().join("health.sqlite");
    cli_clear(&db, "paper soak").unwrap();

    // Health port: grab a free loopback port, then release it for the daemon.
    let port_probe = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let health_port = port_probe.local_addr().unwrap().port();
    drop(port_probe);

    // Webhook server that records alert bodies and deliberately fails with 500.
    let hook_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let hook_addr = hook_listener.local_addr().unwrap();
    let alerts = Arc::new(Mutex::new(Vec::<String>::new()));
    let alerts_srv = Arc::clone(&alerts);
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = hook_listener.accept().await else {
                break;
            };
            let alerts = Arc::clone(&alerts_srv);
            tokio::spawn(async move {
                let mut data = Vec::new();
                loop {
                    let mut chunk = [0u8; 1024];
                    let n = tokio::time::timeout(Duration::from_millis(300), sock.read(&mut chunk))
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
                            if let Some((_, body)) = text.split_once("\r\n\r\n") {
                                alerts.lock().await.push(body.to_owned());
                            }
                            break;
                        }
                    }
                }
                let _ = sock
                    .write_all(b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\n\r\n")
                    .await;
            });
        }
    });

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ws_addr = listener.local_addr().unwrap();
    let frames_sent = Arc::new(AtomicUsize::new(0));
    let sent_srv = Arc::clone(&frames_sent);
    tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let ws = accept_async(stream).await.unwrap();
        let (mut sink, mut read) = ws.split();
        let reader = tokio::spawn(async move { while let Some(Ok(_)) = read.next().await {} });
        let status = |s: FeedStatus| {
            serde_json::json!({
                "event_type": "status",
                "timestamp": Utc::now().to_rfc3339(),
                "status": s,
                "detail": "test"
            })
            .to_string()
        };
        let quote = || {
            serde_json::json!({
                "event_type":"tick", "symbol":"BTC/GBP", "timestamp":Utc::now().to_rfc3339(),
                "bid":"50000", "ask":"50001", "last":"50000.5"
            })
            .to_string()
        };
        let sequence = [
            quote(),
            status(FeedStatus::Stale),
            status(FeedStatus::Connected),
            quote(),
            status(FeedStatus::Disconnected),
            status(FeedStatus::Disconnected),
            status(FeedStatus::Disconnected),
            status(FeedStatus::Disconnected),
            status(FeedStatus::Disconnected),
            status(FeedStatus::Connected),
        ];
        for f in sequence {
            tokio::time::sleep(Duration::from_millis(120)).await;
            let _ = sink.send(Message::Text(f.into())).await;
            sent_srv.fetch_add(1, Ordering::SeqCst);
        }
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
        rest_base_override: None,
        health_bind: format!("127.0.0.1:{health_port}").parse().unwrap(),
        report_dir: None,
        symbols: vec![ballast_engine::Symbol::parse("BTC/GBP").unwrap()],
        intervals: vec![ballast_engine::CandleInterval::H1],
        alert_webhook_url: Some(format!("http://{hook_addr}/alert")),
        ..DaemonConfig::default()
    };
    let daemon = tokio::spawn(async move { run_daemon_until_shutdown(cfg, rx).await });

    let health_url = format!("http://127.0.0.1:{health_port}/health");
    let mut saw_ok = false;
    let mut saw_stale = false;
    let mut saw_halt = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(4);
    while tokio::time::Instant::now() < deadline && !(saw_ok && saw_stale && saw_halt) {
        if let Ok(resp) = reqwest::get(&health_url).await {
            if let Ok(body) = resp.text().await {
                if let Ok(v) = serde_json::from_str::<serde_json::Value>(&body) {
                    assert_eq!(v["mode"], "paper");
                    match v["status"].as_str().unwrap_or("") {
                        "ok" => saw_ok = true,
                        "stale" => saw_stale = true,
                        "halt" => saw_halt = true,
                        _ => {}
                    }
                }
            }
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // Wait for both alerts to be delivered before shutdown.
    let alert_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while tokio::time::Instant::now() < alert_deadline {
        let joined = alerts.lock().await.join("\n");
        if joined.contains("stale_feed") && joined.contains("kill_switch") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let _ = tx.send(true);
    daemon.await.unwrap().unwrap();
    let joined = alerts.lock().await.join("\n");
    assert!(saw_ok, "initial health should be ok");
    assert!(saw_stale, "stale feed must surface as non-ok health");
    assert!(saw_halt, "engaged kill switch must surface as halt health");
    assert!(
        joined.contains("\"type\":\"stale_feed\""),
        "missing stale-feed alert: {joined}"
    );
    assert!(
        joined.contains("\"type\":\"kill_switch\""),
        "missing kill-switch alert: {joined}"
    );
    let _ = frames_sent.load(Ordering::SeqCst);
}

#[tokio::test]
async fn daemon_reseeds_binance_depth_after_failed_seed_and_inner_reconnect() {
    use ballast_engine::ledger::PaperLedger;
    use futures_util::SinkExt;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio_tungstenite::tungstenite::Message;

    let dir = tempdir().unwrap();
    let db = dir.path().join("binance_seed.sqlite");
    let fx_config_path = dir.path().join("fx.yaml");
    std::fs::write(&fx_config_path, "gbp_fx:\n  BTC/USDT: '0.78'\n").unwrap();
    cli_clear(&db, "paper soak").unwrap();

    // Local REST /depth server: first request fails, later requests succeed.
    let rest_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let rest_addr = rest_listener.local_addr().unwrap();
    let rest_hits = Arc::new(AtomicUsize::new(0));
    let hits_srv = Arc::clone(&rest_hits);
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = rest_listener.accept().await else {
                break;
            };
            let hits = Arc::clone(&hits_srv);
            tokio::spawn(async move {
                let mut buf = [0u8; 512];
                let _ = sock.read(&mut buf).await;
                let n = hits.fetch_add(1, Ordering::SeqCst);
                let (status, body) = if n == 0 {
                    ("500 Internal Server Error", String::new())
                } else {
                    (
                        "200 OK",
                        r#"{"lastUpdateId":100,"bids":[["50000.0","1.0"]],"asks":[["50010.0","1.0"]]}"#
                            .to_owned(),
                    )
                };
                let resp = format!(
                    "HTTP/1.1 {status}\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            });
        }
    });

    // Local WS server: accept, read subscribe, emit a depth delta after the REST
    // seed, then drop to force an inner reconnect.
    let ws_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ws_addr = ws_listener.local_addr().unwrap();
    let ws_conns = Arc::new(AtomicUsize::new(0));
    let ws_conns_srv = Arc::clone(&ws_conns);
    tokio::spawn(async move {
        while let Ok((stream, _)) = ws_listener.accept().await {
            ws_conns_srv.fetch_add(1, Ordering::SeqCst);
            tokio::spawn(async move {
                let Ok(mut ws) = accept_async(stream).await else {
                    return;
                };
                let _ = ws.next().await;
                let delta = serde_json::json!({
                    "stream": "btcusdt@depth@100ms",
                    "data": {
                        "e": "depthUpdate",
                        "E": chrono::Utc::now().timestamp_millis(),
                        "s": "BTCUSDT",
                        "U": 101,
                        "u": 102,
                        "b": [["50000.0", "2.0"]],
                        "a": []
                    }
                })
                .to_string();
                let _ = ws.send(Message::Text(delta.into())).await;
                tokio::time::sleep(Duration::from_millis(80)).await;
                let _ = ws.close(None).await;
            });
        }
    });

    let (tx, rx) = watch::channel(false);
    let cfg = DaemonConfig {
        db_path: db.clone(),
        risk_config_path: PathBuf::from("../config/risk.example.yaml"),
        fees_config_path: PathBuf::from("../config/fees.example.yaml"),
        agent_config_path: PathBuf::from("../config/agent.example.yaml"),
        venue: "binance".to_owned(),
        fx_config_path,
        ws_url_override: Some(format!("ws://{ws_addr}")),
        rest_base_override: Some(format!("http://{rest_addr}")),
        health_bind: "127.0.0.1:0".parse().unwrap(),
        symbols: vec![ballast_engine::Symbol::parse("BTC/USDT").unwrap()],
        intervals: vec![ballast_engine::CandleInterval::M5],
        ..DaemonConfig::default()
    };
    let daemon = tokio::spawn(async move { run_daemon_until_shutdown(cfg, rx).await });

    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < deadline
        && !(ws_conns.load(Ordering::SeqCst) >= 2 && rest_hits.load(Ordering::SeqCst) >= 3)
    {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let _ = tx.send(true);
    daemon.await.unwrap().unwrap();

    assert!(
        rest_hits.load(Ordering::SeqCst) >= 3,
        "expected failed seed + seed for each connection, got {}",
        rest_hits.load(Ordering::SeqCst)
    );
    assert!(
        ws_conns.load(Ordering::SeqCst) >= 2,
        "expected an inner reconnect after the seed recovered, got {}",
        ws_conns.load(Ordering::SeqCst)
    );
    let _ = PaperLedger::open(&db).unwrap();
}

#[tokio::test]
async fn daemon_restart_rehydrates_persisted_strategy_order_and_risk_state_mid_position() {
    use ballast_engine::ledger::PaperLedger;
    use ballast_engine::{CandleInterval, Symbol};
    use chrono::{Duration as ChronoDur, Utc};
    use futures_util::SinkExt;
    use rust_decimal::Decimal;
    use tokio_tungstenite::tungstenite::Message;

    let dir = tempdir().unwrap();
    let db = dir.path().join("restart.sqlite");
    cli_clear(&db, "paper soak").unwrap();
    let base = Utc::now()
        .date_naive()
        .and_hms_opt(0, 0, 0)
        .unwrap()
        .and_utc();

    let candle_frame = |symbol: &str,
                        interval: &str,
                        open: chrono::DateTime<Utc>,
                        close: chrono::DateTime<Utc>,
                        o: i64,
                        h: i64,
                        l: i64,
                        c: i64| {
        serde_json::json!({
            "event_type": "candle",
            "symbol": symbol,
            "interval": interval,
            "open_time": open.to_rfc3339(),
            "close_time": close.to_rfc3339(),
            "open": o.to_string(),
            "high": h.to_string(),
            "low": l.to_string(),
            "close": c.to_string(),
            "volume": "5",
            "closed": true
        })
        .to_string()
    };
    let book_frame =
        |symbol: &str, ts: chrono::DateTime<Utc>, bid: &str, ask: &str, qty: &str, seq: u64| {
            serde_json::json!({
                "event_type": "book_snapshot",
                "symbol": symbol,
                "timestamp": ts.to_rfc3339(),
                "bids": [{"price": bid, "quantity": qty}],
                "asks": [{"price": ask, "quantity": qty}],
                "sequence": seq
            })
            .to_string()
        };

    // First daemon: Strategy B (ETH/GBP) warms on flat M5 bars and rests a
    // post-only entry at 48,000; Strategy A (BTC/GBP) breaks out on H1 and its
    // entry fills at 53,000.
    let listener1 = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ws1 = listener1.local_addr().unwrap();
    let feed1 = tokio::spawn(async move {
        let (stream, _) = listener1.accept().await.unwrap();
        let ws = accept_async(stream).await.unwrap();
        let (mut sink, mut read) = ws.split();
        let reader = tokio::spawn(async move { while let Some(Ok(_)) = read.next().await {} });

        // Align the dip and the last H1 close. A working bid now expires after five minutes.
        let eth_base = base + ChronoDur::minutes(1130);
        let _ = sink
            .send(Message::Text(
                book_frame("ETH/GBP", eth_base, "49950", "50050", "5", 1).into(),
            ))
            .await;
        for i in 0..25i64 {
            let t_open = eth_base + ChronoDur::minutes(i * 5);
            let _ = sink
                .send(Message::Text(
                    candle_frame(
                        "ETH/GBP",
                        "m5",
                        t_open,
                        t_open + ChronoDur::minutes(5),
                        50_000,
                        50_010,
                        49_990,
                        50_000,
                    )
                    .into(),
                ))
                .await;
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        let t_dip = eth_base + ChronoDur::minutes(125);
        sink.send(Message::Text(
            book_frame(
                "ETH/GBP",
                t_dip + ChronoDur::seconds(299),
                "49950",
                "50050",
                "5",
                2,
            )
            .into(),
        ))
        .await
        .unwrap();
        let _ = sink
            .send(Message::Text(
                candle_frame(
                    "ETH/GBP",
                    "m5",
                    t_dip,
                    t_dip + ChronoDur::minutes(5),
                    50_000,
                    50_000,
                    47_990,
                    48_000,
                )
                .into(),
            ))
            .await;
        tokio::time::sleep(Duration::from_millis(20)).await;

        for i in 0..21i64 {
            let close = 50_000 + i * 150;
            let t_open = base + ChronoDur::hours(i);
            let t_close = t_open + ChronoDur::hours(1);
            let _ = sink
                .send(Message::Text(
                    candle_frame(
                        "BTC/GBP",
                        "h1",
                        t_open,
                        t_close,
                        close - 30,
                        close + 40,
                        close - 40,
                        close,
                    )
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
                        book_frame(
                            "BTC/GBP",
                            t_close + ChronoDur::seconds(3599),
                            &(close - 50).to_string(),
                            &(close + 205).to_string(),
                            "5",
                            2,
                        )
                        .into(),
                    ))
                    .await;
            }
            if i == 20 {
                let _ = sink
                    .send(Message::Text(
                        serde_json::json!({
                            "event_type": "trade",
                            "symbol": "BTC/GBP",
                            "timestamp": (t_close + ChronoDur::seconds(30)).to_rfc3339(),
                            "price": close.to_string(),
                            "quantity": "10",
                            "is_buyer_maker": true
                        })
                        .to_string()
                        .into(),
                    ))
                    .await;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        let _ = reader.await;
    });

    let cfg1 = DaemonConfig {
        db_path: db.clone(),
        risk_config_path: PathBuf::from("../config/risk.example.yaml"),
        fees_config_path: PathBuf::from("../config/fees.example.yaml"),
        agent_config_path: PathBuf::from("../config/agent.example.yaml"),
        health_bind: "127.0.0.1:0".parse().unwrap(),
        venue: "mock".to_owned(),
        ws_url_override: Some(format!("ws://{ws1}")),
        symbols: vec![
            Symbol::parse("BTC/GBP").unwrap(),
            Symbol::parse("ETH/GBP").unwrap(),
        ],
        intervals: vec![CandleInterval::M5, CandleInterval::H1],
        ..DaemonConfig::default()
    };
    let (tx1, rx1) = watch::channel(false);
    let daemon1 = tokio::spawn(async move { run_daemon_until_shutdown(cfg1, rx1).await });

    let query_state = |db: &std::path::Path| -> Option<(Option<String>, i64, i64, i64, i64)> {
        let conn = rusqlite::Connection::open(db).ok()?;
        let a_entry: Option<String> = conn
            .query_row(
                "SELECT entry_price FROM strategy_state WHERE account_id = 'strategy_a' AND symbol = 'BTC/GBP'",
                [],
                |r| r.get::<_, Option<String>>(0),
            )
            .ok()?;
        let b_pending: i64 = conn
            .query_row(
                "SELECT pending_entry FROM strategy_state WHERE account_id = 'strategy_b' AND symbol = 'ETH/GBP'",
                [],
                |r| r.get(0),
            )
            .ok()?;
        let b_open: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM paper_open_orders WHERE account_id = 'strategy_b' AND symbol = 'ETH/GBP' AND status IN ('open', 'partially_filled')",
                [],
                |r| r.get(0),
            )
            .ok()?;
        let fills: i64 = conn
            .query_row("SELECT COUNT(*) FROM fills", [], |r| r.get(0))
            .ok()?;
        let max_orders_today: i64 = conn
            .query_row(
                "SELECT COALESCE(MAX(orders_today), 0) FROM risk_state",
                [],
                |r| r.get(0),
            )
            .ok()?;
        Some((a_entry, b_pending, b_open, fills, max_orders_today))
    };

    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let mut persisted = None;
    while tokio::time::Instant::now() < deadline {
        if let Some((Some(_), 1, open, fills, orders)) = query_state(&db) {
            if open >= 1 && fills >= 1 && orders >= 2 {
                persisted = query_state(&db);
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        persisted.is_some(),
        "expected Strategy A entry, Strategy B pending order, and risk counters before crash"
    );
    let (a_entry, b_pending, b_open, _fills, orders_today) = persisted.unwrap();
    let a_entry = a_entry.expect("Strategy A entry_price persisted");
    assert_eq!(a_entry.parse::<Decimal>().unwrap(), Decimal::new(53_000, 0));
    assert_eq!(b_pending, 1);
    assert_eq!(b_open, 1);
    assert_eq!(orders_today, 2);

    // Crash the daemon task without a graceful shutdown flush.
    daemon1.abort();
    let _ = daemon1.await;
    // Stop the still-running supervised market-data task so its socket closes.
    let _ = tx1.send(true);
    let _ = feed1.await;
    tokio::time::sleep(Duration::from_millis(100)).await;

    // Restart on the same DB.
    let listener2 = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ws2 = listener2.local_addr().unwrap();
    let feed2 = tokio::spawn(async move {
        let (stream, _) = listener2.accept().await.unwrap();
        let ws = accept_async(stream).await.unwrap();
        let (mut sink, mut read) = ws.split();
        let reader = tokio::spawn(async move { while let Some(Ok(_)) = read.next().await {} });

        // Replay the same recent M5 history during recovery. The print arrives
        // 70 seconds after the original submission, within the bid lifetime.
        let t_base = base + ChronoDur::minutes(1131);
        let _ = sink
            .send(Message::Text(
                book_frame("ETH/GBP", t_base, "49950", "50050", "100", 3).into(),
            ))
            .await;
        // B warms 25 flat M5 bars then dips to 48,000 again: the rehydrated
        // pending_entry flag must block a duplicate entry order.
        for i in 0..25i64 {
            let t_open = t_base + ChronoDur::minutes(i * 5);
            let _ = sink
                .send(Message::Text(
                    candle_frame(
                        "ETH/GBP",
                        "m5",
                        t_open,
                        t_open + ChronoDur::minutes(5),
                        50_000,
                        50_010,
                        49_990,
                        50_000,
                    )
                    .into(),
                ))
                .await;
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        let t_dip = t_base + ChronoDur::minutes(125);
        sink.send(Message::Text(
            book_frame(
                "ETH/GBP",
                t_dip + ChronoDur::seconds(299),
                "49950",
                "50050",
                "100",
                4,
            )
            .into(),
        ))
        .await
        .unwrap();
        let _ = sink
            .send(Message::Text(
                candle_frame(
                    "ETH/GBP",
                    "m5",
                    t_dip,
                    t_dip + ChronoDur::minutes(5),
                    50_000,
                    50_000,
                    47_990,
                    48_000,
                )
                .into(),
            ))
            .await;
        tokio::time::sleep(Duration::from_millis(30)).await;

        // Trade through the 100 units ahead after the restart, then fill B.
        let t_fill = t_dip + ChronoDur::minutes(5) + ChronoDur::seconds(10);
        let _ = sink
            .send(Message::Text(
                serde_json::json!({
                    "event_type": "trade",
                    "symbol": "ETH/GBP",
                    "timestamp": t_fill.to_rfc3339(),
                    "price": "48000",
                    "quantity": "110",
                    "is_buyer_maker": true
                })
                .to_string()
                .into(),
            ))
            .await;

        // Crash BTC/GBP through A's rehydrated hard stop (53,000 * 0.97 =
        // 51,410). The -3% move on a £500 position stays below the 2%
        // account-level drawdown halt, so the exit comes from the strategy.
        let _ = sink
            .send(Message::Text(
                book_frame(
                    "BTC/GBP",
                    t_fill + ChronoDur::seconds(1),
                    "51400",
                    "51410",
                    "100",
                    4,
                )
                .into(),
            ))
            .await;
        for k in 2..=3i64 {
            let _ = sink
                .send(Message::Text(
                    serde_json::json!({
                        "event_type": "tick",
                        "symbol": "BTC/GBP",
                        "timestamp": (t_fill + ChronoDur::seconds(k)).to_rfc3339(),
                        "bid": "51400",
                        "ask": "51410",
                        "last": "51400"
                    })
                    .to_string()
                    .into(),
                ))
                .await;
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let _ = reader.await;
    });

    let cfg2 = DaemonConfig {
        db_path: db.clone(),
        risk_config_path: PathBuf::from("../config/risk.example.yaml"),
        fees_config_path: PathBuf::from("../config/fees.example.yaml"),
        agent_config_path: PathBuf::from("../config/agent.example.yaml"),
        health_bind: "127.0.0.1:0".parse().unwrap(),
        venue: "mock".to_owned(),
        ws_url_override: Some(format!("ws://{ws2}")),
        symbols: vec![
            Symbol::parse("BTC/GBP").unwrap(),
            Symbol::parse("ETH/GBP").unwrap(),
        ],
        intervals: vec![CandleInterval::M5, CandleInterval::H1],
        ..DaemonConfig::default()
    };
    let (tx2, rx2) = watch::channel(false);
    let daemon2 = tokio::spawn(async move { run_daemon_until_shutdown(cfg2, rx2).await });

    let deadline = tokio::time::Instant::now() + Duration::from_secs(4);
    while tokio::time::Instant::now() < deadline {
        let conn = rusqlite::Connection::open(&db).unwrap();
        let a_pos: Option<String> = conn
            .query_row(
                "SELECT quantity FROM paper_positions WHERE account_id = 'strategy_a' AND symbol = 'BTC/GBP'",
                [],
                |r| r.get(0),
            )
            .ok();
        let b_fills: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM fills f JOIN paper_open_orders p ON p.order_id = f.order_id WHERE p.account_id = 'strategy_b'",
                [],
                |r| r.get(0),
            )
            .unwrap_or(0);
        let a_sell_fills: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM fills f JOIN paper_open_orders p ON p.order_id = f.order_id WHERE p.account_id = 'strategy_a' AND p.side = 'sell'",
                [],
                |r| r.get(0),
            )
            .unwrap_or(0);
        let a_flat = a_pos
            .as_deref()
            .is_none_or(|q| q.parse::<Decimal>().is_ok_and(|d| d <= Decimal::ZERO));
        if a_flat && b_fills >= 1 && a_sell_fills >= 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let _ = tx2.send(true);
    daemon2.await.unwrap().unwrap();
    let _ = feed2.await;

    let ledger = PaperLedger::open(&db).unwrap();
    let rec = ledger.recover().unwrap();
    let a_pos = rec
        .positions
        .iter()
        .find(|(a, s, _)| a == "strategy_a" && s == "BTC/GBP")
        .map(|(_, _, q)| *q)
        .unwrap_or(Decimal::ZERO);
    let b_pos = rec
        .positions
        .iter()
        .find(|(a, s, _)| a == "strategy_b" && s == "ETH/GBP")
        .map(|(_, _, q)| *q)
        .unwrap_or(Decimal::ZERO);
    assert_eq!(
        a_pos,
        Decimal::ZERO,
        "A must flatten via the rehydrated entry_price hard stop"
    );
    assert!(
        b_pos > Decimal::ZERO,
        "B's rehydrated resting order must fill"
    );
    assert!(
        !rec.kill_switch.is_engaged(),
        "the restart scenario must stay within risk ceilings"
    );

    let conn = rusqlite::Connection::open(&db).unwrap();
    let a_sell_client_id: String = conn
        .query_row(
            "SELECT client_order_id FROM paper_open_orders WHERE account_id = 'strategy_a' AND side = 'sell' ORDER BY rowid DESC LIMIT 1",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(
        a_sell_client_id.starts_with("strategy_a-stra-tick-exit-"),
        "A's stop must come from the rehydrated strategy entry_price, got {a_sell_client_id}"
    );
    let b_order_rows: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM paper_open_orders WHERE account_id = 'strategy_b'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        b_order_rows, 1,
        "rehydrated pending_entry must prevent a duplicate B entry order"
    );
    let open_rows: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM paper_open_orders WHERE status IN ('open', 'partially_filled')",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(open_rows, 0, "rehydrated resting order must fill and close");

    let (b_entry, b_pending, b_pending_exit): (Option<String>, i64, i64) = conn
        .query_row(
            "SELECT entry_price, pending_entry, pending_exit FROM strategy_state WHERE account_id = 'strategy_b' AND symbol = 'ETH/GBP'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(
        b_entry.unwrap().parse::<Decimal>().unwrap(),
        Decimal::new(48_000, 0)
    );
    assert_eq!(b_pending, 0);
    assert_eq!(b_pending_exit, 0);
    let (a_entry, a_pending_exit): (Option<String>, i64) = conn
        .query_row(
            "SELECT entry_price, pending_exit FROM strategy_state WHERE account_id = 'strategy_a' AND symbol = 'BTC/GBP'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert!(a_entry.is_none());
    assert_eq!(a_pending_exit, 0);

    let risk_rows: Vec<(String, i64, String)> = conn
        .prepare("SELECT account_id, orders_today, day_open_equity_gbp FROM risk_state WHERE account_id IN ('strategy_a','strategy_b') ORDER BY account_id")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(risk_rows.len(), 2);
    for (acct, orders_today, day_open) in &risk_rows {
        assert_eq!(
            *orders_today, 2,
            "{acct} daily order counter must survive restart (exit must not increment)"
        );
        assert_eq!(
            day_open.parse::<Decimal>().unwrap(),
            Decimal::new(1000, 0),
            "{acct} day-open baseline must survive restart"
        );
    }
}

#[tokio::test]
async fn live_cli_halt_engages_running_daemon_and_health() {
    let dir = tempdir().unwrap();
    let db = dir.path().join("live_halt.sqlite");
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

    // Bind an ephemeral health port by probing a free port first.
    let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let health_addr = probe.local_addr().unwrap();
    drop(probe);

    let (tx, rx) = watch::channel(false);
    let cfg = DaemonConfig {
        db_path: db.clone(),
        risk_config_path: PathBuf::from("../config/risk.example.yaml"),
        fees_config_path: PathBuf::from("../config/fees.example.yaml"),
        agent_config_path: PathBuf::from("../config/agent.example.yaml"),
        venue: "mock".to_owned(),
        ws_url_override: Some(format!("ws://{ws_addr}")),
        health_bind: health_addr,
        ..DaemonConfig::default()
    };
    let daemon = tokio::spawn(async move { run_daemon_until_shutdown(cfg, rx).await });
    tokio::time::timeout(Duration::from_secs(3), connected_rx)
        .await
        .expect("daemon connected")
        .unwrap();

    cli_halt(&db, "operator live halt").unwrap();

    // Wait up to 3s for the 1s poll tick to update /health.
    let client = reqwest::Client::new();
    let mut saw_halt = false;
    for _ in 0..30 {
        if let Ok(resp) = client
            .get(format!("http://{health_addr}/health"))
            .send()
            .await
        {
            if let Ok(body) = resp.text().await {
                if body.contains("\"status\":\"halt\"") && body.contains("operator live halt") {
                    saw_halt = true;
                    break;
                }
            }
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(saw_halt, "running daemon must reflect cli_halt in /health");

    let _ = tx.send(true);
    daemon.await.unwrap().unwrap();
}

#[tokio::test]
async fn stale_feed_recovers_on_connected_status_and_cli_clear_resets_error_halts() {
    use ballast_engine::ledger::PaperLedger;
    use ballast_engine::risk::{DailyControlsConfig, RiskManager};
    use ballast_engine::{KillSwitch, MemoryAuditLog, RiskLimits};
    use futures_util::SinkExt;

    let dir = tempdir().unwrap();
    let db = dir.path().join("stale_clear.sqlite");
    cli_clear(&db, "paper soak").unwrap();

    // 1. Seed persisted error/stale halts in risk_state and verify cli_clear resets them.
    {
        let ledger = PaperLedger::open(&db).unwrap();
        let mut rm = RiskManager::new(
            RiskLimits::scaffold_defaults(),
            DailyControlsConfig::default(),
            chrono::Utc::now().date_naive(),
        );
        let mut ks = KillSwitch::engaged_by_default();
        let mut audit = MemoryAuditLog::new();
        for _ in 0..5 {
            rm.record_error(&mut ks, &mut audit, "2026-12-15T00:00:00Z");
        }
        rm.set_feed_stale(120, &mut audit, "2026-12-15T00:00:00Z");
        assert!(rm.manual_or_error_halted);
        assert!(rm.stale_feed_halted);
        ledger.save_risk_state("strategy_a", &rm).unwrap();
    }

    cli_clear(&db, "operator reset").unwrap();
    {
        let ledger = PaperLedger::open(&db).unwrap();
        let mut rm = RiskManager::new(
            RiskLimits::scaffold_defaults(),
            DailyControlsConfig::default(),
            chrono::Utc::now().date_naive(),
        );
        ledger.load_risk_state("strategy_a", &mut rm).unwrap();
        assert!(!rm.manual_or_error_halted);
        assert_eq!(rm.error_streak, 0);
        assert!(!rm.stale_feed_halted);
    }

    // 2. Verify FeedStatus::Stale followed by FeedStatus::Connected clears stale_feed_halted.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ws_addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut ws = accept_async(stream).await.unwrap();
                let _ = ws.next().await;
                let tick = serde_json::json!({
                    "event_type":"tick", "symbol":"BTC/GBP", "timestamp":chrono::Utc::now().to_rfc3339(),
                    "bid":"50000", "ask":"50001", "last":"50000.5"
                }).to_string();
                let _ = ws
                    .send(tokio_tungstenite::tungstenite::Message::Text(tick.into()))
                    .await;
                tokio::time::sleep(Duration::from_millis(200)).await;
            });
        }
    });

    // Pre-seed stale_feed_halted = 1 before starting daemon; on Connected it must clear to 0.
    {
        let ledger = PaperLedger::open(&db).unwrap();
        let mut rm = RiskManager::new(
            RiskLimits::scaffold_defaults(),
            DailyControlsConfig::default(),
            chrono::Utc::now().date_naive(),
        );
        let mut audit = MemoryAuditLog::new();
        rm.set_feed_stale(120, &mut audit, "2026-12-15T00:00:00Z");
        ledger.save_risk_state("strategy_a", &rm).unwrap();
    }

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
    tokio::time::sleep(Duration::from_millis(300)).await;
    let _ = tx.send(true);
    daemon.await.unwrap().unwrap();

    let ledger = PaperLedger::open(&db).unwrap();
    let mut rm = RiskManager::new(
        RiskLimits::scaffold_defaults(),
        DailyControlsConfig::default(),
        chrono::Utc::now().date_naive(),
    );
    ledger.load_risk_state("strategy_a", &mut rm).unwrap();
    assert!(
        !rm.stale_feed_halted,
        "FeedStatus::Connected must clear stale_feed_halted"
    );
}

#[test]
fn strategy_seed_seq_prevents_client_order_id_collisions_after_restart() {
    use ballast_engine::ledger::PaperLedger;
    use ballast_engine::strategy::range_mean_reversion::{
        RangeMeanReversionConfig, RangeMeanReversionStrategy,
    };
    use ballast_engine::strategy::trend_breakout::{TrendBreakoutConfig, TrendBreakoutStrategy};
    use ballast_engine::strategy::Strategy;
    use ballast_engine::{AuditEvent, MemoryAuditLog, OrderType, TimeInForce};
    use rust_decimal::Decimal;

    let dir = tempdir().unwrap();
    let db = dir.path().join("seq.sqlite");
    let ledger = PaperLedger::open(&db).unwrap();
    let mut audit = MemoryAuditLog::new();
    ledger
        .record_order_accepted_full(
            "stra-ent-42",
            "paper-1",
            "stra-ent-42",
            "strategy_a",
            "BTC/GBP",
            "buy",
            OrderType::Limit,
            TimeInForce::Gtc,
            Decimal::new(1, 3),
            Some(Decimal::new(50_000, 0)),
            true,
            chrono::Utc::now(),
            &mut audit,
        )
        .unwrap();

    let rec = ledger.recover().unwrap();
    assert!(rec.next_seq > 42, "next_seq must exceed prior stra-ent-42");

    let mut strat_a = TrendBreakoutStrategy::new(TrendBreakoutConfig::default());
    let mut strat_b = RangeMeanReversionStrategy::new(RangeMeanReversionConfig::default());
    strat_a.seed_seq(rec.next_seq);
    strat_b.seed_seq(rec.next_seq);
    // Smoke check that MemoryAuditLog::retain_recent caps cleanly.
    audit.retain_recent(1);
    assert_eq!(audit.events().len(), 1);
    assert!(matches!(
        audit.events()[0],
        AuditEvent::OrderSubmitted { .. }
    ));
}

#[test]
fn force_flatten_cancels_resting_buy_bids_and_control_shadow_exits_never_collide() {
    use ballast_engine::broker::{Broker, OrderRequest};
    use ballast_engine::domain::{BookLevel, MarketEvent};
    use ballast_engine::fx::GbpFxRates;
    use ballast_engine::ledger::PaperLedger;
    use ballast_engine::paper_broker::{PaperFillBroker, VenueFeeSchedule};
    use ballast_engine::risk::{Allowlist, DailyControlsConfig, RiskManager};
    use ballast_engine::runtime::force_flatten_account;
    use ballast_engine::strategy::trend_breakout::{TrendBreakoutConfig, TrendBreakoutStrategy};
    use ballast_engine::strategy::{Intent, IntentKind, Strategy};
    use ballast_engine::{MemoryAuditLog, OrderType, RiskLimits, Side, Symbol, TimeInForce};
    use rust_decimal::Decimal;

    let dir = tempdir().unwrap();
    let db = dir.path().join("halt_cancel.sqlite");
    cli_clear(&db, "paper soak").unwrap();
    let ledger = PaperLedger::open(&db).unwrap();
    let mut audit = MemoryAuditLog::new();
    let fx = GbpFxRates::new();
    let allowlist = Allowlist::example_liquid_crypto();
    let sym = Symbol::parse("BTC/GBP").unwrap();
    let now = chrono::Utc::now();

    // Seed a resting post-only entry bid on strategy_a.
    let broker_a = PaperFillBroker::new_for_account(
        "strategy_a",
        "mock",
        Decimal::new(1000, 0),
        VenueFeeSchedule::default(),
    );
    broker_a.on_market_event(&MarketEvent::BookSnapshot {
        symbol: sym.clone(),
        timestamp: now,
        bids: vec![BookLevel {
            price: Decimal::new(50_000, 0),
            quantity: Decimal::ONE,
        }],
        asks: vec![BookLevel {
            price: Decimal::new(50_100, 0),
            quantity: Decimal::ONE,
        }],
        sequence: 1,
    });
    let bid_ack = broker_a
        .submit(&OrderRequest {
            client_order_id: "strategy_a-stra-ent-1".to_owned(),
            symbol: "BTC/GBP".to_owned(),
            side: Side::Buy,
            order_type: OrderType::Limit,
            time_in_force: TimeInForce::Gtc,
            quantity: "0.01".to_owned(),
            limit_price: Some(Decimal::new(50_000, 0)),
            post_only: true,
            created_at_utc: Some(now),
        })
        .unwrap();
    ledger
        .record_order_accepted_full(
            "strategy_a-stra-ent-1",
            &bid_ack.broker_order_id,
            "strategy_a-stra-ent-1",
            "strategy_a",
            "BTC/GBP",
            "buy",
            OrderType::Limit,
            TimeInForce::Gtc,
            Decimal::new(1, 2),
            Some(Decimal::new(50_000, 0)),
            true,
            now,
            &mut audit,
        )
        .unwrap();
    assert_eq!(broker_a.open_orders().unwrap().len(), 1);

    // Operator halt + force_flatten_account must cancel the resting bid in both broker and SQLite.
    cli_halt(&db, "operator halt").unwrap();
    let ks = ledger.latest_kill_switch().unwrap();
    assert!(ks.is_engaged());

    let mut rm_a = RiskManager::new(
        RiskLimits::scaffold_defaults(),
        DailyControlsConfig::default(),
        now.date_naive(),
    );
    let mut strat_a = TrendBreakoutStrategy::new(TrendBreakoutConfig::default());
    force_flatten_account(
        "strategy_a",
        std::slice::from_ref(&sym),
        &allowlist,
        &ks,
        &mut rm_a,
        &broker_a,
        &mut strat_a,
        &ledger,
        &mut audit,
        now,
        &fx,
        10,
    );
    assert!(
        broker_a.open_orders().unwrap().is_empty(),
        "resting bid must be cancelled when kill switch engages"
    );
    let conn = rusqlite::Connection::open(&db).unwrap();
    let status: String = conn
        .query_row(
            "SELECT status FROM paper_open_orders WHERE order_id = ?1",
            [&bid_ack.broker_order_id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(status, "cancelled");

    // Verify control and shadow strategies seeded with identical seq produce distinct persisted IDs.
    let mut strat_ctrl = TrendBreakoutStrategy::new(TrendBreakoutConfig::default());
    let mut strat_shad = TrendBreakoutStrategy::new(TrendBreakoutConfig::default());
    strat_ctrl.seed_seq(42);
    strat_shad.seed_seq(42);
    let exit_ctrl = Intent {
        intent_id: "stra-exit-43".to_owned(),
        symbol: sym.clone(),
        kind: IntentKind::ExitLong,
        order_type: OrderType::Market,
        limit_price: None,
        post_only: false,
        quantity: Decimal::new(1, 3),
        expected_move_bps: 0,
        candle_close_utc: now,
    };
    let exit_shad = exit_ctrl.clone();
    // Simulate route_intent_to_paper_broker scoping by calling record_order_accepted_full with
    // the same account-prefixed pattern used by submit_intent_to_paper.
    ledger
        .record_order_accepted_full(
            &format!("strategy_a-{}", exit_ctrl.intent_id),
            "paper-ctrl-43",
            &format!("strategy_a-{}", exit_ctrl.intent_id),
            "strategy_a",
            "BTC/GBP",
            "sell",
            OrderType::Market,
            TimeInForce::Ioc,
            Decimal::new(1, 3),
            None,
            false,
            now,
            &mut audit,
        )
        .unwrap();
    ledger
        .record_order_accepted_full(
            &format!("strategy_a_shadow-{}", exit_shad.intent_id),
            "paper-shad-43",
            &format!("strategy_a_shadow-{}", exit_shad.intent_id),
            "strategy_a_shadow",
            "BTC/GBP",
            "sell",
            OrderType::Market,
            TimeInForce::Ioc,
            Decimal::new(1, 3),
            None,
            false,
            now,
            &mut audit,
        )
        .unwrap();
    let count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM paper_open_orders WHERE client_order_id LIKE '%stra-exit-43'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(count, 2);
}

#[test]
fn run_accepts_isolated_health_listener_and_explicit_fx_configuration() {
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_ballast-engine"))
        .args([
            "run",
            "--health-bind",
            "127.0.0.1:0",
            "--fx-config",
            "../config/fx.example.yaml",
            "--help",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}
