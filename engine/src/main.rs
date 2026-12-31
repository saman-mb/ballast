//! Ballast engine CLI & 24/7 paper-only daemon entry point.

#![forbid(unsafe_code)]

use ballast_engine::agent_client::OpenAiMetaFilterClient;
use ballast_engine::canary::{evaluate_canary_go_no_go, CanaryInput};
use ballast_engine::config::{load_agent_config_yaml, load_canary_config_yaml};
use ballast_engine::domain::Symbol;
use ballast_engine::drift::summarize_drift_samples;
use ballast_engine::live::{
    engine_preflight, startup_kill_switch, CredentialLabels, EngineSecretSource, LiveVenue,
    PreflightInput, UnqueryableScopeProbe,
};
use ballast_engine::report::{daily_report, render_markdown, weekly_report, weekly_score};
use ballast_engine::runtime::{
    cli_clear, cli_halt, cli_list_strategies, cli_set_autonomy, cli_set_strategy, cli_status,
    run_daemon_until_shutdown, run_desktop_daemon, DaemonConfig,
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
        #[arg(long, default_value = "config/fx.example.yaml")]
        fx_config: PathBuf,
        /// Loopback health endpoint. Port zero requests an ephemeral port.
        #[arg(long, default_value = "127.0.0.1:9100")]
        health_bind: std::net::SocketAddr,
        /// Publish a private desktop session for this paper daemon only.
        #[arg(long, conflicts_with = "live")]
        desktop_dir: Option<PathBuf>,
        #[arg(long, default_value = "kraken")]
        venue: String,
        /// Comma-separated trading pairs (e.g. BTC/GBP,ETH/GBP).
        #[arg(long, default_value = "BTC/GBP")]
        symbols: String,
        #[arg(long)]
        report_dir: Option<PathBuf>,
        /// Optional webhook URL for operational alerts (kill switch, stuck orders, stale feed).
        #[arg(long)]
        alert_webhook_url: Option<String>,
        /// Explicitly request live mode. Startup runs the live preflight gate;
        /// live routing stays disabled in this build.
        #[arg(long)]
        live: bool,
        /// Recorded Phase 1 soak go/no-go review checked by live preflight.
        #[arg(long, default_value = "config/soak-review.yaml")]
        soak_review: PathBuf,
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
    /// List all built-in strategies in the strategy library.
    Strategies,
    /// Choose a paper strategy. Existing inventory keeps its original exit policy.
    SetStrategy {
        #[arg(long, default_value = "data/ballast.sqlite")]
        db: PathBuf,
        #[arg(long)]
        account: String,
        #[arg(long)]
        strategy: String,
    },
    /// Enable or disable paper shadow comparisons. Controls remain operator-managed.
    SetAutonomy {
        #[arg(long, default_value = "data/ballast.sqlite")]
        db: PathBuf,
        #[arg(long, action = clap::ArgAction::Set)]
        enabled: bool,
    },
    /// Probe the configured OpenAI-compatible meta-filter endpoint.
    CheckAgent {
        #[arg(long, default_value = "config/agent.example.yaml")]
        config: PathBuf,
        /// Explicitly probe base_url even when mode is off.
        #[arg(long)]
        probe: bool,
    },
    /// Generate a daily consistency report from SQLite.
    Report {
        #[arg(long, default_value = "data/ballast.sqlite")]
        db: PathBuf,
        #[arg(long, default_value = "strategy_a")]
        account: String,
    },
    /// Print Monday–Sunday UTC performance and matched paper cohort comparisons as JSON.
    WeeklyReport {
        #[arg(long, default_value = "data/ballast.sqlite")]
        db: PathBuf,
        /// Limit the output to one paper account and its matched control.
        #[arg(long)]
        account: Option<String>,
    },
    /// Score the paper controls on an explicit UTC calendar, including gaps.
    WeeklyScore {
        #[arg(long, default_value = "data/ballast.sqlite")]
        db: PathBuf,
        /// Inspect one account in isolation instead of the two controls.
        #[arg(long)]
        account: Option<String>,
        /// First included UTC date (YYYY-MM-DD).
        #[arg(long)]
        start: chrono::NaiveDate,
        /// First excluded UTC date (YYYY-MM-DD).
        #[arg(long)]
        end_exclusive: chrono::NaiveDate,
    },
    /// Explain paper inactivity, from recorded closes through order and fill outcomes.
    DecisionReport {
        #[arg(long, default_value = "data/ballast.sqlite")]
        db: PathBuf,
        /// Exclude closes on or before this RFC3339 timestamp. Pair with --until.
        #[arg(long, requires = "until")]
        from: Option<chrono::DateTime<chrono::Utc>>,
        /// Include closes through this RFC3339 timestamp.
        #[arg(long, requires = "from")]
        until: Option<chrono::DateTime<chrono::Utc>>,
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
    /// Report the live-readiness preflight checklist. Exits non-zero unless
    /// every check passes; live routing stays disabled in this build.
    Preflight {
        /// Explicit live opt-in; preflight fails without it.
        #[arg(long)]
        live: bool,
        #[arg(long, default_value = "kraken")]
        venue: String,
        #[arg(long, default_value = "config/soak-review.yaml")]
        soak_review: PathBuf,
        #[arg(long, default_value = "data/ballast.sqlite")]
        db: PathBuf,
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
    /// Report persisted paper-vs-live drift samples (read-only ledger access).
    Drift {
        #[arg(long, default_value = "data/ballast.sqlite")]
        db: PathBuf,
        #[arg(long, default_value = "kraken")]
        venue: String,
        /// UTC day (YYYY-MM-DD). Omit to summarize every recorded sample.
        #[arg(long)]
        date: Option<String>,
    },
    /// Evaluate the micro-capital canary go/no-go gate. Live routing stays
    /// refused in this build even when the decision is GO.
    CanaryCheck {
        #[arg(long)]
        live: bool,
        #[arg(long, default_value = "kraken")]
        venue: String,
        #[arg(long, default_value = "config/soak-review.yaml")]
        soak_review: PathBuf,
        #[arg(long, default_value = "config/canary.example.yaml")]
        canary_config: PathBuf,
        #[arg(long, default_value = "data/ballast.sqlite")]
        db: PathBuf,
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
            fx_config,
            health_bind,
            desktop_dir,
            venue,
            symbols,
            report_dir,
            alert_webhook_url,
            live,
            soak_review,
        } => {
            let parsed_symbols: Vec<Symbol> = symbols
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| {
                    Symbol::parse(s).unwrap_or_else(|e| {
                        eprintln!("invalid symbol {s:?}: {e}");
                        std::process::exit(1);
                    })
                })
                .collect();
            if parsed_symbols.is_empty() {
                eprintln!("--symbols must specify at least one pair");
                std::process::exit(1);
            }
            let (tx, rx) = watch::channel(false);
            let desktop = desktop_dir.map(|dir| (dir, tx.clone()));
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
                fx_config_path: fx_config,
                health_bind,
                venue,
                symbols: parsed_symbols,
                report_dir,
                alert_webhook_url,
                live,
                soak_review_path: soak_review,
                ..DaemonConfig::default()
            };
            let result = match desktop {
                Some((dir, tx)) => run_desktop_daemon(cfg, &dir, tx).await,
                None => run_daemon_until_shutdown(cfg, rx).await,
            };
            if let Err(err) = result {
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
        Command::Strategies => {
            print!("{}", cli_list_strategies());
        }
        Command::SetStrategy {
            db,
            account,
            strategy,
        } => match cli_set_strategy(&db, &account, &strategy) {
            Ok(msg) => println!("{msg}"),
            Err(err) => {
                eprintln!("set-strategy error: {err}");
                std::process::exit(1);
            }
        },
        Command::SetAutonomy { db, enabled } => match cli_set_autonomy(&db, enabled) {
            Ok(msg) => println!("{msg}"),
            Err(err) => {
                eprintln!("set-autonomy error: {err}");
                std::process::exit(1);
            }
        },
        Command::CheckAgent { config, probe } => {
            let cfg = match load_agent_config_yaml(&config) {
                Ok(c) => c,
                Err(err) => {
                    eprintln!("config error: {err}");
                    std::process::exit(1);
                }
            };
            let client = match OpenAiMetaFilterClient::new(cfg.clone()) {
                Ok(c) => c,
                Err(err) => {
                    eprintln!("client error: {err}");
                    std::process::exit(1);
                }
            };
            let report = client.check_agent_report(probe).await;
            println!("{}", report.render(&cfg.base_url));
            if !report.disabled && (!report.reachable || !report.schema_valid) {
                std::process::exit(1);
            }
        }
        Command::WeeklyReport { db, account } => {
            let report = PaperLedger::open_read_only(&db)
                .and_then(|ledger| {
                    weekly_report(&ledger, account.as_deref(), chrono::Utc::now().date_naive())
                })
                .unwrap_or_else(|e| report_error(e));
            println!(
                "{}",
                serde_json::to_string_pretty(&report).unwrap_or_else(|e| report_error(e))
            );
        }
        Command::WeeklyScore {
            db,
            account,
            start,
            end_exclusive,
        } => {
            let ledger = PaperLedger::open_read_only(&db).unwrap_or_else(|e| report_error(e));
            let score = weekly_score(&ledger, account.as_deref(), start, end_exclusive)
                .unwrap_or_else(|e| report_error(e));
            println!(
                "{}",
                serde_json::to_string_pretty(&score).unwrap_or_else(|e| report_error(e))
            );
        }
        Command::Report { db, account } => print_daily_report(db, account, 30, false),
        Command::DecisionReport { db, from, until } => {
            let report = PaperLedger::open_read_only(&db)
                .and_then(|ledger| ballast_engine::report::decision_report(&ledger, from, until))
                .unwrap_or_else(|e| report_error(e));
            println!(
                "{}",
                serde_json::to_string_pretty(&report).unwrap_or_else(|e| report_error(e))
            );
        }
        Command::Rollup { db, account, days } => print_daily_report(db, account, days, true),
        Command::Preflight {
            live,
            venue,
            soak_review,
            db,
        } => {
            let venue = match LiveVenue::parse(&venue) {
                Ok(v) => v,
                Err(err) => {
                    eprintln!("preflight error: {err}");
                    std::process::exit(1);
                }
            };
            let kill_switch = startup_kill_switch(&db);
            let outcome = engine_preflight(live, venue, &soak_review, kill_switch.as_ref());
            println!("{}", outcome.report());
            if !outcome.is_live_ready() {
                std::process::exit(1);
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
        Command::Drift { db, venue, date } => {
            let venue = match LiveVenue::parse(&venue) {
                Ok(v) => v,
                Err(err) => {
                    eprintln!("drift error: {err}");
                    std::process::exit(1);
                }
            };
            let ledger = match PaperLedger::open_read_only(&db) {
                Ok(l) => l,
                Err(err) => {
                    eprintln!("drift error: {err}");
                    std::process::exit(1);
                }
            };
            let rows = match ledger.load_drift_samples(venue.as_str(), date.as_deref()) {
                Ok(rows) => rows,
                Err(err) => {
                    eprintln!("drift error: {err}");
                    std::process::exit(1);
                }
            };
            let summary = match summarize_drift_samples(venue, date.as_deref(), &rows) {
                Ok(summary) => summary,
                Err(err) => {
                    eprintln!("drift error: {err}");
                    std::process::exit(1);
                }
            };
            println!(
                "{}",
                serde_json::to_string_pretty(&summary).unwrap_or_default()
            );
            if summary.breach_count > 0 {
                std::process::exit(1);
            }
        }
        Command::CanaryCheck {
            live,
            venue,
            soak_review,
            canary_config,
            db,
        } => {
            let venue = match LiveVenue::parse(&venue) {
                Ok(v) => v,
                Err(err) => {
                    eprintln!("canary error: {err}");
                    std::process::exit(1);
                }
            };
            let canary = match load_canary_config_yaml(&canary_config) {
                Ok(c) => c,
                Err(err) => {
                    eprintln!("canary error: {err}");
                    std::process::exit(1);
                }
            };
            let labels = CredentialLabels::from_env();
            let kill_switch = startup_kill_switch(&db);
            let ledger = if db.exists() {
                match PaperLedger::open_read_only(&db) {
                    Ok(l) => Some(l),
                    Err(err) => {
                        eprintln!("canary error: {err}");
                        std::process::exit(1);
                    }
                }
            } else {
                None
            };
            let outcome = evaluate_canary_go_no_go(&CanaryInput {
                preflight: PreflightInput {
                    live_requested: live,
                    venue,
                    labels: &labels,
                    secret_source: &EngineSecretSource,
                    scope_probe: &UnqueryableScopeProbe,
                    soak_review_path: &soak_review,
                    kill_switch: kill_switch.as_ref(),
                },
                ledger: ledger.as_ref(),
                drift_thresholds: &canary.drift,
            });
            println!("{}", outcome.render());
            if !outcome.is_go() {
                std::process::exit(1);
            }
        }
    }
}

fn report_error(err: impl std::fmt::Display) -> ! {
    eprintln!("report error: {err}");
    std::process::exit(1)
}

fn print_daily_report(db: PathBuf, account: String, days: usize, json: bool) {
    let history = PaperLedger::open_read_only(&db)
        .and_then(|ledger| ledger.load_daily_records(&account, days))
        .unwrap_or_else(|e| report_error(e));
    if let Some(report) = daily_report(&history, chrono::Utc::now().date_naive()) {
        if json {
            println!(
                "{}",
                serde_json::to_string_pretty(&report).unwrap_or_else(|e| report_error(e))
            );
        } else {
            println!("{}", render_markdown(&report));
        }
    } else {
        println!("no daily_stats recorded yet for {account}");
    }
}

#[cfg(test)]
mod local_disconnect {
    use super::*;

    #[test]
    fn benchmark_context_is_not_a_command() {
        let err = Cli::try_parse_from(["ballast-engine", "benchmark-context"])
            .err()
            .expect("obsolete command accepted");
        assert_eq!(err.kind(), clap::error::ErrorKind::InvalidSubcommand);
    }

    #[test]
    fn example_loads_off_without_legacy_providers() {
        let path = std::path::Path::new("../config/agent.example.yaml");
        let cfg = load_agent_config_yaml(path).unwrap();
        assert_eq!(cfg.mode, ballast_engine::config::AgentMode::Off);
        assert!(!cfg.local_context);
        assert!(cfg.local_providers.is_empty());
        assert_eq!(cfg.spool_dir, "agent/spool");
        assert_eq!(cfg.api_cost_label, "local");
        assert_eq!(cfg.api_cost_table["hosted_example"], "0.00002");
    }
}
