//! Paper-vs-live fill drift monitor.
//!
//! Pairs fills for the same signal/order from the paper simulator and the live
//! venue, computes adverse price/slippage, fee, and latency divergence as
//! decimal text (never binary floats), persists each sample to SQLite, and
//! engages the kill switch plus an audited `KillSwitch` event after a
//! sustained window of threshold breaches.

use crate::audit::MemoryAuditLog;
use crate::indicators::decimal_text;
use crate::kill_switch::KillSwitch;
use crate::ledger::PaperLedger;
use crate::live::LiveVenue;
use crate::signal::Side;
use chrono::{DateTime, NaiveDate, Utc};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use std::fmt;
use std::str::FromStr;

/// Reviewed drift thresholds. These are not risk ceilings and stay outside
/// [`crate::risk::RiskLimits`]; `config/canary.example.yaml` holds the values
/// and `load_canary_config_yaml` refuses any looser configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DriftThresholds {
    pub max_price_divergence_bps: Decimal,
    pub max_fee_divergence_bps: Decimal,
    pub max_latency_divergence_ms: i64,
    /// Consecutive breaching paired fills required before the monitor trips.
    pub sustained_window: u32,
    /// Recorded clean paired fills required before a canary go decision.
    pub min_pairs_for_go: usize,
}

impl DriftThresholds {
    fn breaches(&self, price: Decimal, fee: Decimal, latency_ms: i64) -> [bool; 3] {
        [
            price >= self.max_price_divergence_bps,
            fee >= self.max_fee_divergence_bps,
            latency_ms >= self.max_latency_divergence_ms,
        ]
    }

    /// 15 bps price divergence, 5 bps fee divergence, 500 ms latency
    /// divergence, 3 consecutive breaching fills to trip, 5 clean pairs to go.
    #[must_use]
    pub fn reviewed_defaults() -> Self {
        Self {
            max_price_divergence_bps: Decimal::new(15, 0),
            max_fee_divergence_bps: Decimal::new(5, 0),
            max_latency_divergence_ms: 500,
            sustained_window: 3,
            min_pairs_for_go: 5,
        }
    }
}

impl Default for DriftThresholds {
    fn default() -> Self {
        Self::reviewed_defaults()
    }
}

/// One side of a paired fill, decimal-text in and decimal-text out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DriftFill {
    pub order_id: String,
    pub signal_id: String,
    pub symbol: String,
    pub side: Side,
    pub quantity: String,
    pub price: String,
    pub fee_amount: String,
    pub fee_asset: String,
    pub filled_at_utc: String,
}

/// Paper and live fills for the same signal stream decision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FillPair {
    pub venue: LiveVenue,
    /// Shared signal/decision timestamp; latencies are measured from here.
    pub decided_at_utc: String,
    pub paper: DriftFill,
    pub live: DriftFill,
}

/// One persisted paper-vs-live drift sample. Decimal amounts are decimal text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DriftSampleRecord {
    pub sample_id: String,
    pub recorded_at_utc: String,
    pub utc_date: String,
    pub venue: String,
    pub order_id: String,
    pub signal_id: String,
    pub symbol: String,
    pub side: String,
    pub paper_price: String,
    pub live_price: String,
    pub paper_fee_amount: String,
    pub live_fee_amount: String,
    pub paper_quantity: String,
    pub live_quantity: String,
    pub price_divergence_bps: String,
    pub fee_divergence_bps: String,
    pub latency_divergence_ms: i64,
    pub breached: bool,
}

/// Closed validation and persistence failures. Every malformed pair fails
/// closed before any ledger write or monitor state change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DriftError {
    IdentityMismatch(&'static str),
    InvalidDecimal(&'static str),
    NonPositive(&'static str),
    NegativeFee,
    InvalidTimestamp(&'static str),
    InvalidUtcDate,
    Ledger(String),
}

impl fmt::Display for DriftError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::IdentityMismatch(field) => {
                write!(f, "paper and live fills disagree on {field}")
            }
            Self::InvalidDecimal(field) => write!(f, "invalid decimal for {field}"),
            Self::NonPositive(field) => write!(f, "{field} must be positive"),
            Self::NegativeFee => f.write_str("fee amount must not be negative"),
            Self::InvalidTimestamp(field) => write!(f, "invalid timestamp for {field}"),
            Self::InvalidUtcDate => f.write_str("invalid UTC date"),
            Self::Ledger(msg) => write!(f, "drift ledger error: {msg}"),
        }
    }
}

impl std::error::Error for DriftError {}

/// Divergence metrics for one paired fill. Positive adverse values mean the
/// live venue behaved worse than the paper simulator.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DriftMetrics {
    pub utc_date: String,
    pub price_divergence_bps: String,
    pub fee_divergence_bps: String,
    pub latency_divergence_ms: i64,
    pub price_breach: bool,
    pub fee_breach: bool,
    pub latency_breach: bool,
    pub breached: bool,
}

/// Result of feeding one pair into the monitor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DriftObservation {
    pub metrics: DriftMetrics,
    pub breach_streak: u32,
    pub tripped_now: bool,
    pub tripped: bool,
}

/// Stateful drift monitor with consecutive-breach window semantics.
#[derive(Debug, Clone)]
pub struct DriftMonitor {
    thresholds: DriftThresholds,
    breach_streak: u32,
    tripped: bool,
    trip_reason: Option<String>,
    pairs_observed: usize,
}

impl DriftMonitor {
    #[must_use]
    pub fn new(thresholds: DriftThresholds) -> Self {
        Self {
            thresholds,
            breach_streak: 0,
            tripped: false,
            trip_reason: None,
            pairs_observed: 0,
        }
    }

    #[must_use]
    pub const fn thresholds(&self) -> &DriftThresholds {
        &self.thresholds
    }

    #[must_use]
    pub const fn is_tripped(&self) -> bool {
        self.tripped
    }

    #[must_use]
    pub const fn breach_streak(&self) -> u32 {
        self.breach_streak
    }

    #[must_use]
    pub fn trip_reason(&self) -> Option<&str> {
        self.trip_reason.as_deref()
    }

    #[must_use]
    pub const fn pairs_observed(&self) -> usize {
        self.pairs_observed
    }

    /// Record one paired fill: validate, persist the sample, update the
    /// sustained-breach streak, and on trip engage the kill switch plus its
    /// audited ledger event. Input errors leave monitor state untouched.
    pub fn observe(
        &mut self,
        pair: &FillPair,
        ledger: &PaperLedger,
        audit: &mut MemoryAuditLog,
        kill_switch: &mut KillSwitch,
    ) -> Result<DriftObservation, DriftError> {
        let metrics = compute_drift(pair, &self.thresholds)?;
        let next_streak = if metrics.breached {
            self.breach_streak.saturating_add(1)
        } else {
            0
        };
        let tripped_now =
            !self.tripped && metrics.breached && next_streak >= self.thresholds.sustained_window;
        let record = DriftSampleRecord {
            sample_id: uuid::Uuid::new_v4().to_string(),
            recorded_at_utc: pair.live.filled_at_utc.clone(),
            utc_date: metrics.utc_date.clone(),
            venue: pair.venue.as_str().to_owned(),
            order_id: pair.live.order_id.clone(),
            signal_id: pair.live.signal_id.clone(),
            symbol: pair.live.symbol.clone(),
            side: match pair.live.side {
                Side::Buy => "buy",
                Side::Sell => "sell",
            }
            .to_owned(),
            paper_price: decimal_text(
                Decimal::from_str(pair.paper.price.trim())
                    .map_err(|_| DriftError::InvalidDecimal("paper_price"))?,
            ),
            live_price: decimal_text(
                Decimal::from_str(pair.live.price.trim())
                    .map_err(|_| DriftError::InvalidDecimal("live_price"))?,
            ),
            paper_fee_amount: decimal_text(
                Decimal::from_str(pair.paper.fee_amount.trim())
                    .map_err(|_| DriftError::InvalidDecimal("paper_fee_amount"))?,
            ),
            live_fee_amount: decimal_text(
                Decimal::from_str(pair.live.fee_amount.trim())
                    .map_err(|_| DriftError::InvalidDecimal("live_fee_amount"))?,
            ),
            paper_quantity: decimal_text(
                Decimal::from_str(pair.paper.quantity.trim())
                    .map_err(|_| DriftError::InvalidDecimal("paper_quantity"))?,
            ),
            live_quantity: decimal_text(
                Decimal::from_str(pair.live.quantity.trim())
                    .map_err(|_| DriftError::InvalidDecimal("live_quantity"))?,
            ),
            price_divergence_bps: metrics.price_divergence_bps.clone(),
            fee_divergence_bps: metrics.fee_divergence_bps.clone(),
            latency_divergence_ms: metrics.latency_divergence_ms,
            breached: metrics.breached,
        };
        ledger
            .record_drift_sample(&record)
            .map_err(|error| DriftError::Ledger(error.to_string()))?;

        self.pairs_observed = self.pairs_observed.saturating_add(1);
        self.breach_streak = next_streak;
        if tripped_now {
            let reason = format!(
                "drift monitor trip: {} consecutive breaching fill pair(s)",
                next_streak
            );
            let engaged = KillSwitch::engage(reason.clone())
                .map_err(|error| DriftError::Ledger(error.to_string()))?;
            *kill_switch = engaged;
            self.tripped = true;
            self.trip_reason = Some(reason);
            ledger
                .record_kill_switch(kill_switch, "drift_monitor", audit)
                .map_err(|error| DriftError::Ledger(error.to_string()))?;
        }
        Ok(DriftObservation {
            metrics,
            breach_streak: self.breach_streak,
            tripped_now,
            tripped: self.tripped,
        })
    }
}

fn parse_decimal(value: &str, field: &'static str) -> Result<Decimal, DriftError> {
    Decimal::from_str(value.trim()).map_err(|_| DriftError::InvalidDecimal(field))
}

fn parse_timestamp(value: &str, field: &'static str) -> Result<DateTime<Utc>, DriftError> {
    DateTime::parse_from_rfc3339(value.trim())
        .map(|dt| dt.with_timezone(&Utc))
        .map_err(|_| DriftError::InvalidTimestamp(field))
}

/// Compute adverse drift for one paired fill. Favorable live fills produce
/// negative divergence and never breach; values exactly at a threshold breach.
pub fn compute_drift(
    pair: &FillPair,
    thresholds: &DriftThresholds,
) -> Result<DriftMetrics, DriftError> {
    if pair.paper.order_id.trim().is_empty() || pair.paper.order_id != pair.live.order_id {
        return Err(DriftError::IdentityMismatch("order_id"));
    }
    if pair.paper.signal_id.trim().is_empty() || pair.paper.signal_id != pair.live.signal_id {
        return Err(DriftError::IdentityMismatch("signal_id"));
    }
    if pair.paper.symbol.trim().is_empty() || pair.paper.symbol != pair.live.symbol {
        return Err(DriftError::IdentityMismatch("symbol"));
    }
    if pair.paper.side != pair.live.side {
        return Err(DriftError::IdentityMismatch("side"));
    }
    if pair.paper.fee_asset != pair.live.fee_asset {
        return Err(DriftError::IdentityMismatch("fee_asset"));
    }

    let paper_price = parse_decimal(&pair.paper.price, "paper_price")?;
    let live_price = parse_decimal(&pair.live.price, "live_price")?;
    let paper_quantity = parse_decimal(&pair.paper.quantity, "paper_quantity")?;
    let live_quantity = parse_decimal(&pair.live.quantity, "live_quantity")?;
    let paper_fee = parse_decimal(&pair.paper.fee_amount, "paper_fee_amount")?;
    let live_fee = parse_decimal(&pair.live.fee_amount, "live_fee_amount")?;

    if paper_price <= Decimal::ZERO {
        return Err(DriftError::NonPositive("paper_price"));
    }
    if live_price <= Decimal::ZERO {
        return Err(DriftError::NonPositive("live_price"));
    }
    if paper_quantity <= Decimal::ZERO {
        return Err(DriftError::NonPositive("paper_quantity"));
    }
    if live_quantity <= Decimal::ZERO {
        return Err(DriftError::NonPositive("live_quantity"));
    }
    if paper_fee < Decimal::ZERO || live_fee < Decimal::ZERO {
        return Err(DriftError::NegativeFee);
    }

    let decided = parse_timestamp(&pair.decided_at_utc, "decided_at_utc")?;
    let paper_filled = parse_timestamp(&pair.paper.filled_at_utc, "paper_filled_at_utc")?;
    let live_filled = parse_timestamp(&pair.live.filled_at_utc, "live_filled_at_utc")?;
    if paper_filled < decided {
        return Err(DriftError::InvalidTimestamp("paper_filled_at_utc"));
    }
    if live_filled < decided {
        return Err(DriftError::InvalidTimestamp("live_filled_at_utc"));
    }
    let paper_latency_ms = paper_filled
        .signed_duration_since(decided)
        .num_milliseconds();
    let live_latency_ms = live_filled
        .signed_duration_since(decided)
        .num_milliseconds();
    let latency_divergence_ms = live_latency_ms
        .checked_sub(paper_latency_ms)
        .ok_or(DriftError::InvalidTimestamp("latency_divergence_ms"))?;

    let ten_thousand = Decimal::new(10_000, 0);
    let raw_price_bps = (live_price - paper_price) * ten_thousand / paper_price;
    let adverse_price_bps = match pair.live.side {
        Side::Buy => raw_price_bps,
        Side::Sell => -raw_price_bps,
    }
    .round_dp(8);

    let paper_notional = paper_price * paper_quantity;
    let live_notional = live_price * live_quantity;
    let paper_fee_bps = paper_fee * ten_thousand / paper_notional;
    let live_fee_bps = live_fee * ten_thousand / live_notional;
    let fee_divergence_bps = (live_fee_bps - paper_fee_bps).round_dp(8);

    let [price_breach, fee_breach, latency_breach] =
        thresholds.breaches(adverse_price_bps, fee_divergence_bps, latency_divergence_ms);

    Ok(DriftMetrics {
        utc_date: decided.date_naive().to_string(),
        price_divergence_bps: decimal_text(adverse_price_bps),
        fee_divergence_bps: decimal_text(fee_divergence_bps),
        latency_divergence_ms,
        price_breach,
        fee_breach,
        latency_breach,
        breached: price_breach || fee_breach || latency_breach,
    })
}

/// UTC-daily (or all-time) rollup of recorded drift samples. All monetary and
/// basis-point fields are decimal text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DriftSummary {
    pub venue: String,
    pub utc_date: Option<String>,
    pub pair_count: usize,
    pub breach_count: usize,
    pub avg_price_divergence_bps: String,
    pub avg_fee_divergence_bps: String,
    pub avg_latency_divergence_ms: i64,
    pub max_price_divergence_bps: String,
    pub max_fee_divergence_bps: String,
    pub max_latency_divergence_ms: i64,
}

/// Summarize persisted drift samples for one venue and optional UTC day.
pub fn summarize_drift_samples(
    venue: LiveVenue,
    utc_date: Option<&str>,
    samples: &[DriftSampleRecord],
) -> Result<DriftSummary, DriftError> {
    summarize_with_thresholds(venue, utc_date, samples, None)
}

/// Recorded breach flags describe the historical monitor. A canary evaluation
/// must apply its own reviewed thresholds to the saved measurements.
pub(crate) fn summarize_with_thresholds(
    venue: LiveVenue,
    utc_date: Option<&str>,
    samples: &[DriftSampleRecord],
    thresholds: Option<&DriftThresholds>,
) -> Result<DriftSummary, DriftError> {
    if let Some(date) = utc_date {
        NaiveDate::parse_from_str(date, "%Y-%m-%d").map_err(|_| DriftError::InvalidUtcDate)?;
    }
    let matching: Vec<&DriftSampleRecord> = samples
        .iter()
        .filter(|sample| {
            sample.venue == venue.as_str() && utc_date.is_none_or(|date| sample.utc_date == date)
        })
        .collect();

    let mut sum_price = Decimal::ZERO;
    let mut sum_fee = Decimal::ZERO;
    let mut sum_latency: i128 = 0;
    let mut max_price = Decimal::ZERO;
    let mut max_fee = Decimal::ZERO;
    let mut max_latency = i64::MIN;
    let mut breach_count = 0usize;

    for sample in &matching {
        let price = parse_decimal(&sample.price_divergence_bps, "price_divergence_bps")?;
        let fee = parse_decimal(&sample.fee_divergence_bps, "fee_divergence_bps")?;
        sum_price += price;
        sum_fee += fee;
        sum_latency += i128::from(sample.latency_divergence_ms);
        if price > max_price {
            max_price = price;
        }
        if fee > max_fee {
            max_fee = fee;
        }
        if sample.latency_divergence_ms > max_latency {
            max_latency = sample.latency_divergence_ms;
        }
        let breached = thresholds.map_or(sample.breached, |limits| {
            limits
                .breaches(price, fee, sample.latency_divergence_ms)
                .contains(&true)
        });
        breach_count += usize::from(breached);
    }

    let pair_count = matching.len();
    let (avg_price, avg_fee, avg_latency, max_latency) = if pair_count == 0 {
        (Decimal::ZERO, Decimal::ZERO, 0, 0)
    } else {
        let count = Decimal::from(pair_count as u64);
        (
            (sum_price / count).round_dp(8),
            (sum_fee / count).round_dp(8),
            (sum_latency / i128::from(pair_count as u64)) as i64,
            max_latency,
        )
    };

    Ok(DriftSummary {
        venue: venue.as_str().to_owned(),
        utc_date: utc_date.map(str::to_owned),
        pair_count,
        breach_count,
        avg_price_divergence_bps: decimal_text(avg_price),
        avg_fee_divergence_bps: decimal_text(avg_fee),
        avg_latency_divergence_ms: avg_latency,
        max_price_divergence_bps: decimal_text(max_price),
        max_fee_divergence_bps: decimal_text(max_fee),
        max_latency_divergence_ms: max_latency,
    })
}
