//! 24/7 paper-only runtime supervisor, recovery, and graceful shutdown.

use crate::audit::MemoryAuditLog;
use crate::config::{enforce_scaffold_mode, ConfigError, TradingMode};
use crate::kill_switch::KillSwitch;
use crate::ledger::PaperLedger;
use crate::transport::BackoffPolicy;
use std::future::Future;
use std::path::Path;
use std::sync::Arc;
use tokio::sync::{watch, Mutex};
use tokio::task::JoinHandle;

/// Validate `BALLAST_MODE` from environment; live mode is always refused.
pub fn validate_env_mode() -> Result<TradingMode, ConfigError> {
    match std::env::var("BALLAST_MODE")
        .unwrap_or_else(|_| "paper".to_owned())
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "paper" | "" => Ok(TradingMode::Paper),
        _ => enforce_scaffold_mode(TradingMode::Live).map(|()| TradingMode::Paper),
    }
}

/// Spawn a supervised task that restarts on failure with jittered backoff
/// until `shutdown_rx` signals `true`.
pub fn spawn_supervised<F, Fut>(
    name: &'static str,
    backoff: BackoffPolicy,
    mut shutdown_rx: watch::Receiver<bool>,
    mut make_fut: F,
) -> JoinHandle<()>
where
    F: FnMut() -> Fut + Send + 'static,
    Fut: Future<Output = Result<(), String>> + Send,
{
    tokio::spawn(async move {
        let mut attempt: u32 = 0;
        loop {
            if *shutdown_rx.borrow() {
                return;
            }
            let res = tokio::select! {
                r = make_fut() => r,
                _ = shutdown_rx.changed() => {
                    if *shutdown_rx.borrow() {
                        return;
                    }
                    Ok(())
                }
            };
            match res {
                Ok(()) => {
                    attempt = 0;
                }
                Err(err) => {
                    tracing::warn!(task = name, error = %err, attempt, "supervised task failed; restarting");
                    let delay = backoff.delay_for_attempt(attempt, u64::from(attempt));
                    attempt = attempt.saturating_add(1);
                    tokio::select! {
                        _ = tokio::time::sleep(delay) => {}
                        _ = shutdown_rx.changed() => {
                            if *shutdown_rx.borrow() {
                                return;
                            }
                        }
                    }
                }
            }
        }
    })
}

/// Operator CLI: `status`.
pub fn cli_status(db_path: &Path) -> Result<String, String> {
    let ledger = PaperLedger::open(db_path).map_err(|e| e.to_string())?;
    let rec = ledger.recover().map_err(|e| e.to_string())?;
    Ok(format!(
        "mode=paper kill_switch_engaged={} reason=\"{}\" open_orders={} fills={}",
        rec.kill_switch.is_engaged(),
        rec.kill_switch.reason(),
        rec.open_order_ids.len(),
        rec.fill_count
    ))
}

/// Operator CLI: `halt --reason <str>`.
pub fn cli_halt(db_path: &Path, reason: &str) -> Result<(), String> {
    let ks = KillSwitch::engage(reason).map_err(|e| e.to_string())?;
    let ledger = PaperLedger::open(db_path).map_err(|e| e.to_string())?;
    let mut audit = MemoryAuditLog::new();
    ledger
        .record_kill_switch(&ks, "operator_cli", &mut audit)
        .map_err(|e| e.to_string())
}

/// Operator CLI: `clear --reason <str>`.
pub fn cli_clear(db_path: &Path, reason: &str) -> Result<(), String> {
    let ks = KillSwitch::clear(reason).map_err(|e| e.to_string())?;
    let ledger = PaperLedger::open(db_path).map_err(|e| e.to_string())?;
    let mut audit = MemoryAuditLog::new();
    ledger
        .record_kill_switch(&ks, "operator_cli", &mut audit)
        .map_err(|e| e.to_string())
}

/// Run the paper daemon until `shutdown_rx` becomes `true`.
pub async fn run_daemon_until_shutdown(
    db_path: &Path,
    shutdown_rx: watch::Receiver<bool>,
) -> Result<(), String> {
    let _ = validate_env_mode().map_err(|e| e.to_string())?;
    let ledger = Arc::new(Mutex::new(
        PaperLedger::open(db_path).map_err(|e| e.to_string())?,
    ));
    {
        let l = ledger.lock().await;
        l.ensure_account("strategy_a", rust_decimal::Decimal::new(1000, 0))
            .map_err(|e| e.to_string())?;
        l.ensure_account("strategy_b", rust_decimal::Decimal::new(1000, 0))
            .map_err(|e| e.to_string())?;
        let _ = l.recover().map_err(|e| e.to_string())?;
    }

    let mut rx = shutdown_rx;
    while !*rx.borrow() {
        if rx.changed().await.is_err() {
            break;
        }
    }
    Ok(())
}
