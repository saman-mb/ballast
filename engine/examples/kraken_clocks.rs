//! Opt-in public data probe. Emits one JSON object per interval and close.
#![forbid(unsafe_code)]

use ballast_engine::{
    adapter::kraken::clocks::{ClockStatus, ClockStep, ShadowClock},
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

fn sample_complete(step: &ClockStep, evaluated: chrono::DateTime<Utc>) -> bool {
    match step.status {
        ClockStatus::Bootstrap => true,
        ClockStatus::Partial | ClockStatus::Timely | ClockStatus::Empty => {
            step.in_time_at(evaluated)
        }
        _ => false,
    }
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
        let passed = sample_complete(&step, evaluated);
        evidence["observation_complete"] = json!(passed);
        println!("{evidence}");
        complete &= passed;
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

#[cfg(test)]
mod tests {
    use super::*;
    use ballast_engine::risk::DailyControlsConfig;
    use chrono::Duration;

    fn initial() -> (ShadowClock, chrono::DateTime<Utc>) {
        let at = chrono::DateTime::from_timestamp(300, 0).unwrap();
        let start = at + Duration::seconds(1);
        let mut clock = ShadowClock::new(Symbol::parse("BTC/GBP").unwrap(), M5, start).unwrap();
        let boot = clock.observe(at, &body(0), start, start);
        assert!(sample_complete(&boot, at + Duration::days(1)));
        (clock, at + Duration::minutes(5))
    }

    fn body(open: i64) -> String {
        let row = |t| json!([t, "100", "102", "98", "101", "100", "1", 1]);
        json!({"error":[],"result":{"XXBTZGBP":[row(open),row(open+300)]}}).to_string()
    }

    fn deadline() -> Duration {
        Duration::seconds(DailyControlsConfig::default().stale_feed_halt_seconds)
    }

    #[test]
    fn late_partial_is_incomplete_even_when_the_rest_bar_is_exact() {
        let (mut clock, first) = initial();
        let late = first + deadline() + Duration::nanoseconds(1);
        let partial = clock.observe(first, &body(300), first, late);
        assert_eq!(partial.status, ClockStatus::Partial);
        assert!(!sample_complete(&partial, late));
    }

    #[test]
    fn expiry_between_processing_and_the_final_check_fails_the_sample() {
        let (mut clock, first) = initial();
        let partial = clock.observe(first, &body(300), first, first);
        assert!(sample_complete(&partial, first));
        let next = first + Duration::minutes(5);
        let step = clock.observe(next, &body(600), next, next);
        assert_eq!(step.status, ClockStatus::Timely);
        assert!(sample_complete(&step, next + deadline()));
        assert!(!sample_complete(
            &step,
            next + deadline() + Duration::nanoseconds(1)
        ));
        assert!(!sample_complete(&step, next - Duration::nanoseconds(1)));
    }
}
