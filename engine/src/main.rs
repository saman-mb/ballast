//! Ballast engine CLI & 24/7 paper-only daemon entry point.

#![forbid(unsafe_code)]

use ballast_engine::agent_client::OpenAiMetaFilterClient;
use ballast_engine::config::load_agent_config_yaml;
use ballast_engine::runtime::{cli_clear, cli_halt, cli_status, run_daemon_until_shutdown};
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
}

#[tokio::main]
async fn main() {
    let cli = Cli::parse();
    match cli.command.unwrap_or(Command::Scaffold) {
        Command::Scaffold => {
            println!("{}", ballast_engine::run_scaffold());
        }
        Command::Run { db } => {
            let (tx, rx) = watch::channel(false);
            tokio::spawn(async move {
                let _ = tokio::signal::ctrl_c().await;
                let _ = tx.send(true);
            });
            if let Err(err) = run_daemon_until_shutdown(&db, rx).await {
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
    }
}
