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
