//! `ballast-tui`: read-only operator shell for the ballast paper trading engine.

#![forbid(unsafe_code)]

use ballast_tui::app::{poll_once, poll_telemetry, run_tui, use_plain_mode, App};
use ballast_tui::{render_plain, CliOperator, HealthUrl, ViewState};
use clap::Parser;
use std::io::{IsTerminal, Write};
use std::path::PathBuf;
use std::time::Duration;

#[derive(Parser)]
#[command(
    name = "ballast-tui",
    version,
    about = "Read-only operator shell for the ballast paper trading engine"
)]
struct Cli {
    /// Print one plain-text status snapshot instead of the full-screen TUI.
    #[arg(long)]
    plain: bool,
    /// SQLite audit ledger path, opened query_only and never written.
    #[arg(long, env = "BALLAST_AUDIT_DB", default_value = "data/ballast.sqlite")]
    db: PathBuf,
    /// Loopback-only engine health endpoint URL.
    #[arg(
        long,
        env = "BALLAST_HEALTH_URL",
        default_value = "http://127.0.0.1:9100/health"
    )]
    health_url: String,
    /// Health poll interval in milliseconds.
    #[arg(long, default_value_t = 1000)]
    poll_ms: u64,
    /// Account id to show first; omit for the all-accounts view.
    #[arg(long)]
    account: Option<String>,
    /// Engine operator CLI binary used for confirmed halt/clear actions.
    #[arg(long, env = "BALLAST_ENGINE_BIN", default_value = "ballast-engine")]
    engine_bin: PathBuf,
}

#[tokio::main]
async fn main() {
    std::process::exit(run().await);
}

async fn run() -> i32 {
    let cli = Cli::parse();
    let health_url = match HealthUrl::parse(&cli.health_url) {
        Ok(url) => url,
        Err(err) => {
            eprintln!("error: {err}");
            return 2;
        }
    };
    let outcome = poll_once(&cli.db, &health_url);
    let ledger_ok = outcome.ledger.is_ok();
    let mut state = ViewState::new();
    state.apply_poll(&outcome);
    state.apply_telemetry(poll_telemetry(&health_url, &outcome.health));
    if let Some(account) = &cli.account {
        state.select_account(Some(account.clone()));
    }

    let term = std::env::var("TERM").ok();
    let plain = use_plain_mode(cli.plain, std::io::stdout().is_terminal(), term.as_deref());
    if plain {
        print_plain(&state);
        return if ledger_ok { 0 } else { 1 };
    }

    let poll_interval = Duration::from_millis(cli.poll_ms.max(50));
    let engine_bin = resolve_engine_bin(cli.engine_bin.clone());
    let operator = CliOperator::new(engine_bin, cli.db.clone());
    let app = App::new(state.clone(), poll_interval).with_operator(Box::new(operator));
    match run_tui(app, cli.db, health_url).await {
        Ok(()) => 0,
        Err(err) => {
            eprintln!("tui error: {err}");
            print_plain(&state);
            if ledger_ok {
                0
            } else {
                1
            }
        }
    }
}

fn resolve_engine_bin(configured: PathBuf) -> PathBuf {
    if configured.as_os_str() != "ballast-engine" {
        return configured;
    }
    if let Ok(path_var) = std::env::var("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let candidate = dir.join("ballast-engine");
            if candidate.is_file() {
                return candidate;
            }
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let sibling = dir.join("ballast-engine");
            if sibling.is_file() {
                return sibling;
            }
        }
    }
    for rel in [
        "engine/target/release/ballast-engine",
        "engine/target/debug/ballast-engine",
    ] {
        let candidate = PathBuf::from(rel);
        if candidate.is_file() {
            return candidate;
        }
    }
    configured
}

fn print_plain(state: &ViewState) {
    let text = render_plain(state);
    let mut out = std::io::stdout();
    let _ = out.write_all(text.as_bytes());
    let _ = out.flush();
}
