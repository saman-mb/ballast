//! Opt-in public data probe. Emits one JSON object per interval and close.
#![forbid(unsafe_code)]

use ballast_engine::{
    adapter::kraken::clocks::{ClockStatus, ShadowClock},
    config::{load_allowlist_yaml, load_risk_limits_yaml},
    runtime::{validate_env_mode, DaemonConfig},
    transport::PublicHttpClient,
    CandleInterval::{H1, M5},
    Symbol,
};
use chrono::Utc;
use clap::Parser;
use serde_json::json;
use std::{error::Error, path::Path, process::ExitCode};

#[derive(Parser)]
#[command(about = "Compare independent public Kraken closes without trading")]
struct Args {
    /// One reviewed canonical pair.
    #[arg(long)]
    symbol: Symbol,
    /// Additional M5 closes to observe after the initial M5/H1 snapshots.
    #[arg(long, default_value_t = 0)]
    slots: u32,
}

async fn sample(mut clock: ShadowClock, http: &PublicHttpClient, slots: u32) -> bool {
    let mut complete = true;
    for scheduled in clock.scheduled_closes(slots) {
        if let Ok(wait) = (scheduled - Utc::now()).to_std() {
            tokio::time::sleep(wait).await;
        }
        let step = clock.poll(http, scheduled).await;
        let evaluated = Utc::now();
        let target = step.target().map(|bar| {
            json!({
                "open_utc": bar.open_time, "end_utc": bar.close_time,
                "open": bar.open, "high": bar.high, "low": bar.low,
                "close": bar.close, "volume": bar.volume
            })
        });
        let mut evidence = serde_json::to_value(&step).expect("serializable clock evidence");
        evidence["venue"] = json!("kraken");
        evidence["target"] = target.unwrap_or_default();
        evidence["history_only"] = json!(step.history.len());
        evidence["checked_utc"] = json!(evaluated);
        evidence["clock_uncertainty_ms"] = json!(null);
        evidence["candle_available"] = json!(step.candidate_at(evaluated).is_some());
        println!("{evidence}");
        complete &= matches!(
            step.status,
            ClockStatus::Bootstrap
                | ClockStatus::Partial
                | ClockStatus::Timely
                | ClockStatus::Empty
        );
    }
    complete
}

#[tokio::main]
async fn main() -> Result<ExitCode, Box<dyn Error>> {
    let args = Args::parse();
    validate_env_mode()?;
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let (_, allowlist) =
        load_risk_limits_yaml(&root.join(DaemonConfig::default().risk_config_path))?;
    if !load_allowlist_yaml(&root.join(allowlist))?.contains(args.symbol.as_str()) {
        return Err("symbol outside reviewed allowlist".into());
    }
    let http = PublicHttpClient::new(2)?;
    let started = Utc::now();
    let m5 = ShadowClock::new(args.symbol.clone(), M5, started)?;
    let h1 = ShadowClock::new(args.symbol, H1, started)?;
    let (short, long) = tokio::join!(sample(m5, &http, args.slots), sample(h1, &http, args.slots));
    Ok(if short && long {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}
