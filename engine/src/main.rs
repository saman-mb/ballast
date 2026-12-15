//! Ballast engine CLI & 24/7 paper-only daemon entry point.

#![forbid(unsafe_code)]

use ballast_engine::agent_client::OpenAiMetaFilterClient;
use ballast_engine::config::load_agent_config_yaml;
use ballast_engine::report::{compute_report, render_markdown};
use ballast_engine::runtime::{
    cli_clear, cli_halt, cli_status, run_daemon_until_shutdown, DaemonConfig,
};
use ballast_engine::PaperLedger;
use clap::{Parser, Subcommand};
use std::path::PathBuf;
use tokio::sync::watch;

#[derive(Parser)]
#[command(name = "ballast-engine", about = "Ballast 24/7 paper trading engine")]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Print safe scaffold defaults and exit.
    Scaffold,
    /// Run the 24/7 supervised paper daemon.
    Run {
        #[arg(long, default_value = "data/ballast.sqlite")]
        db: PathBuf,
        #[arg(long, default_value = "config/risk.example.yaml")]
        risk_config: PathBuf,
        #[arg(long, default_value = "config/fees.example.yaml")]
        fees_config: PathBuf,
        #[arg(long, default_value = "config/agent.example.yaml")]
        agent_config: PathBuf,
        #[arg(long, default_value = "kraken")]
        venue: String,
        #[arg(long)]
        report_dir: Option<PathBuf>,
        /// Optional webhook URL for operational alerts (kill switch, stuck orders, stale feed).
        #[arg(long)]
        alert_webhook_url: Option<String>,
    },
    /// Show mode, kill-switch state, and open paper orders.
    Status {
        #[arg(long, default_value = "data/ballast.sqlite")]
        db: PathBuf,
    },
    /// Engage the kill switch with a non-empty reason.
    Halt {
        #[arg(long, default_value = "data/ballast.sqlite")]
        db: PathBuf,
        #[arg(long)]
        reason: String,
    },
    /// Clear the kill switch with a non-empty reason.
    Clear {
        #[arg(long, default_value = "data/ballast.sqlite")]
        db: PathBuf,
        #[arg(long)]
        reason: String,
    },
    /// Probe the configured OpenAI-compatible meta-filter endpoint.
    CheckAgent {
        #[arg(long, default_value = "config/agent.example.yaml")]
        config: PathBuf,
    },
    /// Generate a daily consistency report from SQLite.
    Report {
        #[arg(long, default_value = "data/ballast.sqlite")]
        db: PathBuf,
        #[arg(long, default_value = "strategy_a")]
        account: String,
    },
    /// Print 30-day rollup summary from SQLite.
    Rollup {
        #[arg(long, default_value = "data/ballast.sqlite")]
        db: PathBuf,
        #[arg(long, default_value = "strategy_a")]
        account: String,
        #[arg(long, default_value_t = 30)]
        days: usize,
    },
    /// Export closed trade feature snapshots as JSONL (read-only ledger access).
    ExportDataset {
        #[arg(long, default_value = "data/ballast.sqlite")]
        db: PathBuf,
        #[arg(long, default_value = "data/dataset.jsonl")]
        out: PathBuf,
        /// Optional strategy account id filter.
        #[arg(long)]
        account: Option<String>,
    },
}

#[tokio::main]
async fn main() {
    let cli = Cli::parse();
    match cli.command.unwrap_or(Command::Scaffold) {
        Command::Scaffold => {
            println!("{}", ballast_engine::run_scaffold());
        }
        Command::Run {
            db,
            risk_config,
            fees_config,
            agent_config,
            venue,
            report_dir,
            alert_webhook_url,
        } => {
            let (tx, rx) = watch::channel(false);
            tokio::spawn(async move {
                #[cfg(unix)]
                {
                    use tokio::signal::unix::{signal, SignalKind};
                    let mut term = signal(SignalKind::terminate()).expect("SIGTERM handler");
                    tokio::select! {
                        _ = tokio::signal::ctrl_c() => {}
                        _ = term.recv() => {}
                    }
                }
                #[cfg(not(unix))]
                {
                    let _ = tokio::signal::ctrl_c().await;
                }
                let _ = tx.send(true);
            });
            let cfg = DaemonConfig {
                db_path: db,
                risk_config_path: risk_config,
                fees_config_path: fees_config,
                agent_config_path: agent_config,
                venue,
                report_dir,
                alert_webhook_url,
                ..DaemonConfig::default()
            };
            if let Err(err) = run_daemon_until_shutdown(cfg, rx).await {
                eprintln!("daemon error: {err}");
                std::process::exit(1);
            }
        }
        Command::Status { db } => match cli_status(&db) {
            Ok(out) => println!("{out}"),
            Err(err) => {
                eprintln!("status error: {err}");
                std::process::exit(1);
            }
        },
        Command::Halt { db, reason } => {
            if let Err(err) = cli_halt(&db, &reason) {
                eprintln!("halt error: {err}");
                std::process::exit(1);
            }
        }
        Command::Clear { db, reason } => {
            if let Err(err) = cli_clear(&db, &reason) {
                eprintln!("clear error: {err}");
                std::process::exit(1);
            }
        }
        Command::CheckAgent { config } => {
            let cfg = match load_agent_config_yaml(&config) {
                Ok(c) => c,
                Err(err) => {
                    eprintln!("config error: {err}");
                    std::process::exit(1);
                }
            };
            let client = match OpenAiMetaFilterClient::new(cfg) {
                Ok(c) => c,
                Err(err) => {
                    eprintln!("client error: {err}");
                    std::process::exit(1);
                }
            };
            match client.check_agent().await {
                Ok(res) => println!(
                    "check-agent ok: action={:?} rationale={}",
                    res.action, res.rationale
                ),
                Err(err) => {
                    eprintln!("check-agent failed: {err}");
                    std::process::exit(1);
                }
            }
        }
        Command::Report { db, account } => {
            let ledger = PaperLedger::open(&db).unwrap_or_else(|e| {
                eprintln!("db error: {e}");
                std::process::exit(1);
            });
            let hist = ledger.load_daily_stats(&account, 30).unwrap_or_default();
            if let Some(latest) = hist.last() {
                let rep = compute_report(latest, &hist);
                println!("{}", render_markdown(&rep));
            } else {
                println!("no daily_stats recorded yet for {account}");
            }
        }
        Command::Rollup { db, account, days } => {
            let ledger = PaperLedger::open(&db).unwrap_or_else(|e| {
                eprintln!("db error: {e}");
                std::process::exit(1);
            });
            let hist = ledger.load_daily_stats(&account, days).unwrap_or_default();
            if let Some(latest) = hist.last() {
                let rep = compute_report(latest, &hist);
                println!("{}", serde_json::to_string_pretty(&rep).unwrap_or_default());
            } else {
                println!("no daily_stats recorded yet for {account}");
            }
        }
        Command::ExportDataset { db, out, account } => {
            match ballast_engine::dataset::export_dataset_jsonl(&db, &out, account.as_deref()) {
                Ok(count) => println!("exported {count} closed trade(s) to {}", out.display()),
                Err(err) => {
                    eprintln!("export error: {err}");
                    std::process::exit(1);
                }
            }
        }
    }
}
