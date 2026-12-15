#![forbid(unsafe_code)]

//! A/B shadow account isolation and net-of-API-cost integration fixtures.

use ballast_engine::runtime::{cli_clear, run_daemon_until_shutdown, DaemonConfig};
use ballast_engine::{FillEconomics, MemoryAuditLog, PaperFill, PaperLedger, Side, Symbol};
use chrono::{Duration as ChronoDur, Utc};
use futures_util::{SinkExt, StreamExt};
use rust_decimal::Decimal;
use serde_json::Value;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tempfile::tempdir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::watch;
use tokio_tungstenite::accept_async;
use tokio_tungstenite::tungstenite::Message;

fn agent_yaml(
    dir: &Path,
    mode: &str,
    base_url: &str,
    cost_label: &str,
    price_per_token: &str,
) -> PathBuf {
    let path = dir.join("agent.yaml");
    let contents = format!(
        "mode: {mode}\nbase_url: \"{base_url}/v1\"\nmodel: \"shadow-test\"\napi_key_env: \"\"\nspool_dir: \"agent/spool\"\nfeature_schema_version: 1\ntimeout_ms: 500\napi_cost_label: \"{cost_label}\"\napi_cost_table:\n  local: \"0\"\n  hosted_example: \"{price_per_token}\"\n"
    );
    std::fs::write(&path, contents).unwrap();
    path
}

async fn spawn_meta_filter_server(
    action: &'static str,
    multiplier: &'static str,
    prompt_tokens: u64,
    completion_tokens: u64,
) -> (SocketAddr, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_server = Arc::clone(&hits);
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let hits = Arc::clone(&hits_server);
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let _ = sock.read(&mut buf).await;
                hits.fetch_add(1, Ordering::SeqCst);
                let inner = serde_json::json!({
                    "feature_schema_version": 1,
                    "action": action,
                    "size_multiplier": multiplier,
                    "confidence": "0.9",
                    "rationale": "fixture decision"
                })
                .to_string();
                let body = serde_json::json!({
                    "choices": [{"message": {"content": inner}}],
                    "usage": {
                        "prompt_tokens": prompt_tokens,
                        "completion_tokens": completion_tokens
                    }
                })
                .to_string();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            });
        }
    });
    (addr, hits)
}

async fn spawn_meta_filter_error_server() -> (SocketAddr, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_server = Arc::clone(&hits);
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let hits = Arc::clone(&hits_server);
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let _ = sock.read(&mut buf).await;
                hits.fetch_add(1, Ordering::SeqCst);
                let _ = sock
                    .write_all(
                        b"HTTP/1.1 500 Internal Server Error\r\nConnection: close\r\nContent-Length: 0\r\n\r\n",
                    )
                    .await;
            });
        }
    });
    (addr, hits)
}

async fn spawn_strategy_a_ws_fixture() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        if let Ok((stream, _)) = listener.accept().await {
            let Ok(ws) = accept_async(stream).await else {
                return;
            };
            let (mut sink, mut read) = ws.split();
            let reader = tokio::spawn(async move { while let Some(Ok(_)) = read.next().await {} });
            let base = Utc::now()
                .date_naive()
                .and_hms_opt(0, 0, 0)
                .unwrap()
                .and_utc();
            // Strategy B (M5 range reversion): warm on flat bars, then a dip
            // candle rests a post-only entry at 48,000 which the trade fills.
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
            let b_open = base + ChronoDur::minutes(125);
            let b_close = b_open + ChronoDur::minutes(5);
            let _ = sink
                .send(Message::Text(
                    serde_json::json!({
                        "event_type": "candle",
                        "symbol": "BTC/GBP",
                        "interval": "m5",
                        "open_time": b_open.to_rfc3339(),
                        "close_time": b_close.to_rfc3339(),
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
            let _ = sink
                .send(Message::Text(
                    serde_json::json!({
                        "event_type": "trade",
                        "symbol": "BTC/GBP",
                        "timestamp": (b_close + ChronoDur::seconds(2)).to_rfc3339(),
                        "price": "48000",
                        "quantity": "10",
                        "is_buyer_maker": true
                    })
                    .to_string()
                    .into(),
                ))
                .await;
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
                            "open": (close - 50).to_string(),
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
                                "timestamp": (t_close + ChronoDur::seconds(20)).to_rfc3339(),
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
            let t_fill = base + ChronoDur::hours(21) + ChronoDur::seconds(30);
            let _ = sink
                .send(Message::Text(
                    serde_json::json!({
                        "event_type": "trade",
                        "symbol": "BTC/GBP",
                        "timestamp": t_fill.to_rfc3339(),
                        "price": "53000",
                        "quantity": "10",
                        "is_buyer_maker": false
                    })
                    .to_string()
                    .into(),
                ))
                .await;
            let _ = reader.await;
        }
    });
    addr
}

fn count_account_fills(db: &Path, account_id: &str) -> usize {
    let Ok(conn) = rusqlite::Connection::open(db) else {
        return 0;
    };
    conn.query_row(
        "SELECT COUNT(*) FROM fills f JOIN paper_open_orders p ON p.order_id = f.order_id
         WHERE p.account_id = ?1",
        [account_id],
        |r| r.get::<_, i64>(0),
    )
    .map(|n| n as usize)
    .unwrap_or(0)
}

async fn wait_for_fill(db: &Path, account_id: &str) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < deadline {
        if count_account_fills(db, account_id) > 0 {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("timed out waiting for fill on {account_id}");
}

async fn run_fixture(db: &Path, agent: PathBuf, report_dir: Option<PathBuf>, ws: SocketAddr) {
    let (tx, rx) = watch::channel(false);
    let cfg = DaemonConfig {
        db_path: db.to_path_buf(),
        risk_config_path: PathBuf::from("../config/risk.example.yaml"),
        fees_config_path: PathBuf::from("../config/fees.example.yaml"),
        agent_config_path: agent,
        health_bind: "127.0.0.1:0".parse().unwrap(),
        report_dir,
        venue: "mock".to_owned(),
        ws_url_override: Some(format!("ws://{ws}")),
        symbols: vec![Symbol::parse("BTC/GBP").unwrap()],
        intervals: vec![
            ballast_engine::CandleInterval::M5,
            ballast_engine::CandleInterval::H1,
        ],
        profit_lock_mode: ballast_engine::risk::ProfitLockMode::PeakGiveback {
            min_peak_bps: 1_000_000,
            giveback_pct: 40,
        },
        ..DaemonConfig::default()
    };
    let daemon = tokio::spawn(async move { run_daemon_until_shutdown(cfg, rx).await });
    wait_for_fill(db, "strategy_a").await;
    wait_for_fill(db, "strategy_b").await;
    let _ = tx.send(true);
    daemon
        .await
        .expect("daemon task join")
        .expect("daemon shutdown flush");
}

/// Deterministic control-account row snapshot: excludes wall-clock timestamps
/// so two fixture runs can be compared for exact equality.
fn control_rows(db: &Path) -> Vec<String> {
    let conn = rusqlite::Connection::open(db).unwrap();
    let mut out = Vec::new();
    let queries = [
        "SELECT account_id || '|' || starting_equity_gbp || '|' || cash_gbp
         FROM paper_accounts WHERE account_id IN ('strategy_a','strategy_b')
         ORDER BY account_id",
        "SELECT account_id || '|' || symbol || '|' || quantity || '|' || avg_entry_price
         FROM paper_positions WHERE account_id IN ('strategy_a','strategy_b')
         ORDER BY account_id, symbol",
        "SELECT order_id || '|' || client_order_id || '|' || account_id || '|' || symbol || '|' ||
                side || '|' || order_type || '|' || time_in_force || '|' || quantity || '|' ||
                filled_quantity || '|' || COALESCE(limit_price, '') || '|' || post_only || '|' ||
                created_at_utc || '|' || status
         FROM paper_open_orders WHERE account_id IN ('strategy_a','strategy_b')
         ORDER BY order_id",
        "SELECT o.order_id || '|' || o.signal_id || '|' || o.created_at_utc || '|' || o.side || '|' ||
                o.order_type || '|' || o.time_in_force || '|' || o.quantity || '|' ||
                COALESCE(o.limit_price, '') || '|' || o.status
         FROM orders o JOIN paper_open_orders p ON p.order_id = o.order_id
         WHERE p.account_id IN ('strategy_a','strategy_b') ORDER BY o.order_id",
        "SELECT f.fill_id || '|' || f.order_id || '|' || f.filled_at_utc || '|' || f.quantity || '|' ||
                f.price || '|' || f.fee_amount || '|' || f.gbp_value || '|' || f.gbp_fx_rate || '|' ||
                f.gbp_fx_source || '|' || p.account_id
         FROM fills f JOIN paper_open_orders p ON p.order_id = f.order_id
         WHERE p.account_id IN ('strategy_a','strategy_b') ORDER BY f.fill_id",
        "SELECT account_id || '|' || signal_id || '|' || symbol || '|' || feature_schema_version || '|' ||
                feature_snapshot_json || '|' || COALESCE(meta_filter_json, '') || '|' ||
                COALESCE(closed_at_utc, '') || '|' || COALESCE(net_pnl_gbp, '')
         FROM setup_features WHERE account_id IN ('strategy_a','strategy_b')
         ORDER BY account_id, signal_id",
        "SELECT account_id || '|' || utc_date || '|' || daily_loss_halted || '|' || profit_locked || '|' ||
                manual_or_error_halted || '|' || stale_feed_halted || '|' || day_peak_pnl_bps || '|' ||
                day_open_equity_gbp || '|' || day_peak_equity_gbp || '|' ||
                max_intraday_drawdown_bps || '|' || orders_today
         FROM risk_state WHERE account_id IN ('strategy_a','strategy_b')
         ORDER BY account_id",
        "SELECT account_id || '|' || utc_date || '|' || starting_equity_gbp || '|' ||
                ending_equity_gbp || '|' || peak_equity_gbp || '|' || realized_pnl_gbp || '|' ||
                unrealized_pnl_gbp || '|' || gross_edge_gbp || '|' || fees_gbp || '|' ||
                slippage_gbp || '|' || net_pnl_gbp || '|' || estimated_api_cost_gbp || '|' ||
                trade_count || '|' || win_count || '|' || max_intraday_drawdown_bps || '|' ||
                cost_gate_rejections || '|' || halt_count || '|' || profit_lock_count
         FROM daily_stats WHERE account_id IN ('strategy_a','strategy_b')
         ORDER BY account_id, utc_date",
    ];
    for sql in queries {
        let mut stmt = conn.prepare(sql).unwrap();
        let rows: Vec<String> = stmt
            .query_map([], |r| r.get::<_, String>(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        out.extend(rows);
    }
    out
}

fn account_count(db: &Path, table: &str, account_id: &str) -> i64 {
    let conn = rusqlite::Connection::open(db).unwrap();
    if table == "fills" {
        conn.query_row(
            "SELECT COUNT(*) FROM fills f JOIN paper_open_orders p ON p.order_id = f.order_id
             WHERE p.account_id = ?1",
            [account_id],
            |r| r.get(0),
        )
        .unwrap()
    } else {
        conn.query_row(
            "SELECT COUNT(*) FROM paper_open_orders WHERE account_id = ?1",
            [account_id],
            |r| r.get(0),
        )
        .unwrap()
    }
}

async fn run_off_baseline(
    dir: &Path,
    mock_addr: SocketAddr,
    hits: &Arc<AtomicUsize>,
) -> Vec<String> {
    let db = dir.join("off.sqlite");
    cli_clear(&db, "off baseline").unwrap();
    let ws = spawn_strategy_a_ws_fixture().await;
    let agent = agent_yaml(dir, "off", &format!("http://{mock_addr}"), "local", "0");
    run_fixture(&db, agent, None, ws).await;
    assert_eq!(
        hits.load(Ordering::SeqCst),
        0,
        "mode off must make no HTTP calls"
    );
    control_rows(&db)
}

#[tokio::test]
async fn filter_block_leaves_control_rows_identical_and_writes_audit_rejection() {
    let dir = tempdir().unwrap();
    let (mock_addr, hits) = spawn_meta_filter_server("veto", "0", 100, 50).await;
    let baseline = run_off_baseline(dir.path(), mock_addr, &hits).await;

    let block_dir = dir.path().join("block");
    std::fs::create_dir_all(&block_dir).unwrap();
    let db = block_dir.join("block.sqlite");
    cli_clear(&db, "block fixture").unwrap();
    let ws = spawn_strategy_a_ws_fixture().await;
    let agent = agent_yaml(
        &block_dir,
        "meta_filter",
        &format!("http://{mock_addr}"),
        "hosted_example",
        "0.00002",
    );
    run_fixture(&db, agent, None, ws).await;

    assert!(
        hits.load(Ordering::SeqCst) >= 1,
        "meta_filter must call HTTP"
    );
    assert_eq!(
        control_rows(&db),
        baseline,
        "control accounts must be identical when the shadow path is blocked"
    );
    assert_eq!(account_count(&db, "orders", "strategy_a_shadow"), 0);
    assert_eq!(account_count(&db, "fills", "strategy_a_shadow"), 0);
    let conn = rusqlite::Connection::open(&db).unwrap();
    let veto_rows: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM risk_rejections WHERE code = 'meta_filter_veto'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(
        veto_rows >= 1,
        "a block must write an audited rejection row"
    );
    let shadow_features: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM setup_features WHERE account_id LIKE '%shadow%'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        shadow_features, 0,
        "a blocked entry writes no shadow order/feature"
    );
}

#[tokio::test]
async fn filter_scale_keeps_control_identical_scales_shadow_down_and_nets_api_cost() {
    let dir = tempdir().unwrap();
    let (mock_addr, hits) = spawn_meta_filter_server("scale", "0.5", 1_000, 500).await;
    let baseline = run_off_baseline(dir.path(), mock_addr, &hits).await;

    let scale_dir = dir.path().join("scale");
    std::fs::create_dir_all(&scale_dir).unwrap();
    let db = scale_dir.join("scale.sqlite");
    let report_dir = scale_dir.join("reports");
    cli_clear(&db, "scale fixture").unwrap();
    let ws = spawn_strategy_a_ws_fixture().await;
    let agent = agent_yaml(
        &scale_dir,
        "meta_filter",
        &format!("http://{mock_addr}"),
        "hosted_example",
        "0.00002",
    );
    run_fixture(&db, agent, Some(report_dir.clone()), ws).await;
    // Shadow fills on the same trade event; wait briefly for its ledger row.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while tokio::time::Instant::now() < deadline
        && count_account_fills(&db, "strategy_a_shadow") == 0
    {
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    assert!(hits.load(Ordering::SeqCst) >= 1);
    assert_eq!(
        control_rows(&db),
        baseline,
        "control accounts must be identical when the shadow path scales"
    );

    let conn = rusqlite::Connection::open(&db).unwrap();
    let (control_qty, control_fill_qty): (String, String) = conn
        .query_row(
            "SELECT p.quantity, f.quantity
             FROM paper_open_orders p JOIN fills f ON f.order_id = p.order_id
             WHERE p.account_id = 'strategy_a' AND p.side = 'buy'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    let (shadow_qty, shadow_fill_qty): (String, String) = conn
        .query_row(
            "SELECT p.quantity, f.quantity
             FROM paper_open_orders p JOIN fills f ON f.order_id = p.order_id
             WHERE p.account_id = 'strategy_a_shadow' AND p.side = 'buy'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    let control_qty: Decimal = control_qty.parse().unwrap();
    let control_fill_qty: Decimal = control_fill_qty.parse().unwrap();
    let shadow_qty: Decimal = shadow_qty.parse().unwrap();
    let shadow_fill_qty: Decimal = shadow_fill_qty.parse().unwrap();
    assert_eq!(shadow_qty, control_qty * Decimal::new(5, 1));
    assert!(
        shadow_qty < control_qty,
        "scale-down must never increase quantity"
    );
    assert!(shadow_fill_qty <= control_fill_qty);

    // Shadow fills never move control cash/positions (already pinned by the
    // row equality above); shadow account itself has the scaled position.
    let (control_cash, shadow_cash): (String, String) = {
        let c: String = conn
            .query_row(
                "SELECT cash_gbp FROM paper_accounts WHERE account_id = 'strategy_a'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let s: String = conn
            .query_row(
                "SELECT cash_gbp FROM paper_accounts WHERE account_id = 'strategy_a_shadow'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        (c, s)
    };
    assert_ne!(control_cash, shadow_cash);

    let date = Utc::now().date_naive().to_string();
    let report: Value = serde_json::from_str(
        &std::fs::read_to_string(report_dir.join(format!("strategy_a_shadow-{date}.json")))
            .unwrap(),
    )
    .unwrap();
    assert_eq!(report["estimated_api_cost_gbp"], "0.03");
    assert_eq!(report["net_pnl_after_fees_gbp"], report["net_pnl_gbp"]);
    let net_after_fees: Decimal = report["net_pnl_after_fees_gbp"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let net_after_cost: Decimal = report["net_pnl_after_api_cost_gbp"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    assert_eq!(net_after_cost, net_after_fees - Decimal::new(3, 2));
    assert!(
        net_after_cost < net_after_fees,
        "reported figure must be net of API cost"
    );
    let md =
        std::fs::read_to_string(report_dir.join(format!("strategy_a_shadow-{date}.md"))).unwrap();
    assert!(md.contains("Estimated API Cost"));
    let persisted_cost: String = conn
        .query_row(
            "SELECT estimated_api_cost_gbp FROM daily_stats
             WHERE account_id = 'strategy_a_shadow' ORDER BY utc_date DESC LIMIT 1",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        persisted_cost.parse::<Decimal>().unwrap(),
        Decimal::new(3, 2)
    );
}

#[tokio::test]
async fn local_runner_fixture_records_explicit_zero_api_cost() {
    let dir = tempdir().unwrap();
    let (mock_addr, hits) = spawn_meta_filter_server("approve", "1", 1_000, 500).await;
    let db = dir.path().join("local.sqlite");
    let report_dir = dir.path().join("reports");
    cli_clear(&db, "local fixture").unwrap();
    let ws = spawn_strategy_a_ws_fixture().await;
    let agent = agent_yaml(
        dir.path(),
        "meta_filter",
        &format!("http://{mock_addr}"),
        "local",
        "0",
    );
    run_fixture(&db, agent, Some(report_dir.clone()), ws).await;
    assert!(hits.load(Ordering::SeqCst) >= 1);
    assert!(
        count_account_fills(&db, "strategy_a_shadow") >= 1,
        "approve fixture must fill shadow"
    );
    let conn = rusqlite::Connection::open(&db).unwrap();
    let (cost, tokens): (String, i64) = conn
        .query_row(
            "SELECT estimated_cost_gbp, prompt_tokens + completion_tokens
             FROM api_costs WHERE account_id = 'strategy_a_shadow' AND cost_label = 'local'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(cost, "0");
    assert!(tokens > 0);

    let date = Utc::now().date_naive().to_string();
    let report: Value = serde_json::from_str(
        &std::fs::read_to_string(report_dir.join(format!("strategy_a_shadow-{date}.json")))
            .unwrap(),
    )
    .unwrap();
    assert_eq!(report["estimated_api_cost_gbp"], "0");
    assert_eq!(
        report["net_pnl_after_api_cost_gbp"],
        report["net_pnl_after_fees_gbp"]
    );
}

#[tokio::test]
async fn approved_shadow_entry_exceeding_risk_limits_is_rejected_without_touching_control() {
    let dir = tempdir().unwrap();
    let (mock_addr, hits) = spawn_meta_filter_server("approve", "1", 100, 50).await;
    let db = dir.path().join("risk_reject.sqlite");
    cli_clear(&db, "risk reject fixture").unwrap();

    // Seed the shadow account with a £600 position so its own gross exposure
    // plus an approved ~£500 entry exceeds RiskLimits, while the control
    // account is flat and may still enter (primary caps ignore shadow stock).
    {
        let ledger = PaperLedger::open(&db).unwrap();
        ledger
            .ensure_account("strategy_a_shadow", Decimal::new(1000, 0))
            .unwrap();
        let mut audit = MemoryAuditLog::new();
        let t0 = Utc::now() - ChronoDur::minutes(30);
        let qty = Decimal::new(96, 4);
        ledger
            .record_order_accepted_full(
                "seed-shadow-entry",
                "seed-shadow-order",
                "seed-shadow-entry",
                "strategy_a_shadow",
                "BTC/GBP",
                "buy",
                ballast_engine::broker::OrderType::Market,
                ballast_engine::broker::TimeInForce::Ioc,
                qty,
                None,
                false,
                t0,
                &mut audit,
            )
            .unwrap();
        let fill = PaperFill {
            fill_id: "seed-shadow-fill".to_owned(),
            broker_order_id: "seed-shadow-order".to_owned(),
            client_order_id: "seed-shadow-entry".to_owned(),
            symbol: "BTC/GBP".to_owned(),
            side: Side::Buy,
            quantity: qty,
            price: Decimal::new(50_000, 0),
            fee_amount: Decimal::ZERO,
            fee_asset: "GBP".to_owned(),
            is_maker: false,
            filled_at_utc: t0,
            economics: FillEconomics {
                filled_at_utc: t0.to_rfc3339(),
                base_asset: "BTC".to_owned(),
                quote_asset: "GBP".to_owned(),
                quantity: qty.to_string(),
                fee_amount: "0".to_owned(),
                fee_asset: "GBP".to_owned(),
                gbp_value: "480.00".to_owned(),
                gbp_fx_rate: "1".to_owned(),
                gbp_fx_source: Some("native_gbp".to_owned()),
            },
        };
        ledger
            .record_fill_idempotent("strategy_a_shadow", &fill, &mut audit)
            .unwrap();
    }

    let ws = spawn_strategy_a_ws_fixture().await;
    let agent = agent_yaml(
        dir.path(),
        "meta_filter",
        &format!("http://{mock_addr}"),
        "local",
        "0",
    );
    run_fixture(&db, agent, None, ws).await;
    assert!(hits.load(Ordering::SeqCst) >= 1);
    assert!(
        count_account_fills(&db, "strategy_a") >= 1,
        "primary control must fill: its RiskLimits do not see shadow inventory"
    );
    assert_eq!(
        account_count(&db, "orders", "strategy_a_shadow"),
        1,
        "only the seeded shadow order exists; approved over-limit shadow entry must be dropped"
    );
    assert_eq!(
        account_count(&db, "fills", "strategy_a_shadow"),
        1,
        "only the seeded shadow fill exists; risk reject creates no shadow fill"
    );
    let conn = rusqlite::Connection::open(&db).unwrap();
    let rejects: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM risk_rejections WHERE code = 'risk_or_kill_switch'
             AND signal_id LIKE 'strategy_a_shadow-%' AND detail LIKE '%risk ceiling breach%'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(
        rejects >= 1,
        "shadow assess must reject the over-limit approved entry as a risk ceiling breach"
    );
}

#[tokio::test]
async fn api_error_on_shadow_path_fails_open_without_halting_primary() {
    let dir = tempdir().unwrap();
    let (mock_addr, hits) = spawn_meta_filter_error_server().await;
    let db = dir.path().join("api_error.sqlite");
    cli_clear(&db, "api error fixture").unwrap();
    let ws = spawn_strategy_a_ws_fixture().await;
    let agent = agent_yaml(
        dir.path(),
        "meta_filter",
        &format!("http://{mock_addr}"),
        "local",
        "0",
    );
    run_fixture(&db, agent, None, ws).await;
    assert!(hits.load(Ordering::SeqCst) >= 1);
    assert!(
        count_account_fills(&db, "strategy_a") >= 1,
        "control must still fill"
    );
    assert!(
        count_account_fills(&db, "strategy_a_shadow") >= 1,
        "shadow path must fail open and place the unfiltered entry"
    );
    let conn = rusqlite::Connection::open(&db).unwrap();
    let (engaged, _): (i32, String) = conn
        .query_row(
            "SELECT engaged, reason FROM kill_switch_events ORDER BY rowid DESC LIMIT 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(
        engaged, 0,
        "shadow HTTP failure must not engage the global kill switch"
    );
    let control_halted: i64 = conn
        .query_row(
            "SELECT manual_or_error_halted FROM risk_state WHERE account_id = 'strategy_a'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(control_halted, 0, "control risk state must not be halted");
    let shadow_rows: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM risk_state WHERE account_id = 'strategy_a_shadow'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(
        shadow_rows >= 1,
        "shadow risk state is tracked on its own account"
    );
}
