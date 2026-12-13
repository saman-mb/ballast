use ballast_engine::runtime::{
    cli_clear, cli_halt, cli_status, run_daemon_until_shutdown, spawn_supervised,
};
use ballast_engine::transport::BackoffPolicy;
use ballast_engine::{enforce_scaffold_mode, ConfigError, TradingMode};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tempfile::tempdir;
use tokio::sync::watch;

#[tokio::test]
async fn supervisor_restarts_failed_task_and_daemon_flushes_on_shutdown() {
    let dir = tempdir().unwrap();
    let db = dir.path().join("runtime.sqlite");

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

    let daemon = tokio::spawn({
        let db = db.clone();
        let rx = rx.clone();
        async move { run_daemon_until_shutdown(&db, rx).await }
    });

    tokio::time::sleep(Duration::from_millis(100)).await;
    let _ = tx.send(true);
    let _ = handle.await;
    daemon.await.unwrap().unwrap();
    assert!(hits.load(Ordering::SeqCst) >= 2);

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
