//! Read a local tape from stdin. No network, model, ledger or order access.
#![forbid(unsafe_code)]
use ballast_engine::{
    backtest::paired::{compare_with_book_policy, FutureBooks},
    config::load_fees_yaml,
    domain::UtcTimestamp,
    runtime::validate_env_mode,
    Symbol,
};
use clap::Parser;
use std::{error::Error, io, path::PathBuf};

#[derive(Parser)]
#[command(
    about = "Compare the paper strategy decisions available from two historical candle streams"
)]
struct Args {
    /// Cutover after the common historical bootstrap, RFC3339.
    #[arg(long)]
    cutover: UtcTimestamp,
    /// Last scheduled UTC close, inclusive.
    #[arg(long)]
    through: UtcTimestamp,
    /// Comma-separated markets declared in the tape.
    #[arg(long, required = true, value_delimiter = ',')]
    symbols: Vec<Symbol>,
    /// Apply the same additional processing delay to both paths.
    #[arg(long, default_value_t = 0)]
    delay_ms: u32,
    /// Retain the verified book sequence but withhold any future quotes. Diagnostic only.
    #[arg(long)]
    withhold_future_books: bool,
    /// Reviewed venue fee configuration.
    #[arg(long, default_value = "config/fees.example.yaml")]
    fees: PathBuf,
}

fn main() -> Result<(), Box<dyn Error>> {
    validate_env_mode()?;
    let args = Args::parse();
    let fees = load_fees_yaml(&args.fees)?;
    let report = compare_with_book_policy(
        io::stdin().lock(),
        args.cutover,
        args.through,
        &args.symbols,
        args.delay_ms,
        fees.get("kraken").ok_or("missing Kraken fee schedule")?,
        if args.withhold_future_books {
            FutureBooks::Withhold
        } else {
            FutureBooks::Reject
        },
    )?;
    serde_json::to_writer(io::stdout().lock(), &report)?;
    Ok(())
}
