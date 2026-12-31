//! Read-only comparison of independent Kraken REST closes. No strategy, book or broker.
use super::{AdapterError, KrakenAdapter, KRAKEN_MAX_OHLC_CANDLES};
use crate::{
    adapter::MarketIntegrity, domain::UtcTimestamp, risk::DailyControlsConfig,
    strategy::ClosedCandle, transport::PublicHttpClient, Allowlist, CandleInterval, Symbol,
};
use chrono::{Duration, Utc};
use rust_decimal::Decimal;
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::time::{Duration as Elapsed, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ClockStatus {
    Bootstrap,
    Timely,
    Partial,
    Empty,
    Late,
    Recovered,
    Missing,
    Gap,
    Conflict,
    Duplicate,
    OutOfOrder,
    ClockError,
    Invalid,
    Timeout,
    TransportError,
}

/// One terminal disposition per scheduled close. Replays carry no history or candidate.
#[derive(Debug, Serialize)]
pub struct ClockStep {
    pub symbol: Symbol,
    pub interval: CandleInterval,
    pub sequence: u64,
    pub attempts: u32,
    pub retries: Vec<Retry>,
    pub elapsed_ms: Option<u128>,
    pub response_sha256: Option<String>,
    pub latest_committed_utc: Option<UtcTimestamp>,
    pub target_trades: Option<u64>,
    pub scheduled_utc: UtcTimestamp,
    pub received_utc: Option<UtcTimestamp>,
    pub processed_utc: UtcTimestamp,
    pub received_in_time: bool,
    pub processed_in_time: bool,
    pub status: ClockStatus,
    /// Newly verified rows for warm-up only. Never feed these to an entry callback.
    #[serde(skip)]
    pub history: Vec<ClosedCandle>,
    pub contiguous: usize,
    pub occupied: usize,
    #[serde(skip)]
    candidate: Option<ClosedCandle>,
}

fn max_age() -> Duration {
    Duration::seconds(DailyControlsConfig::default().stale_feed_halt_seconds)
}

impl ClockStep {
    /// Exact target row for evidence only, including non-actionable closes.
    #[must_use]
    pub fn target(&self) -> Option<&ClosedCandle> {
        self.candidate
            .as_ref()
            .or(self.history.last())
            .filter(|bar| bar.close_time == self.scheduled_utc)
    }

    /// Check chronology and the original feed deadline again at the point of use.
    #[must_use]
    pub fn in_time_at(&self, now: UtcTimestamp) -> bool {
        self.received_in_time
            && self.processed_in_time
            && now >= self.processed_utc
            && now - self.scheduled_utc <= max_age()
    }

    /// A candle can still expire in a queue. This says nothing about book or strategy readiness.
    #[must_use]
    pub fn candidate_at(&self, now: UtcTimestamp) -> Option<&ClosedCandle> {
        self.candidate
            .as_ref()
            .filter(|bar| bar.close_time == self.scheduled_utc && self.in_time_at(now))
    }
}

#[derive(Debug, PartialEq, Eq)]
struct Verified {
    candle: ClosedCandle,
    vwap: Decimal,
    trades: u64,
}

// Keep rounding, scientific notation and permissive separators out of
// volume/count classification. The daemon's existing parser is unchanged.
fn exact_decimal(field: &serde_json::Value) -> Result<Decimal, AdapterError> {
    let invalid = || AdapterError::Transient("invalid Kraken fixed-point decimal".into());
    let raw = field.as_str().ok_or_else(invalid)?;
    if !raw
        .split('.')
        .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
    {
        return Err(invalid());
    }
    Decimal::from_str_exact(raw).map_err(|_| invalid())
}

struct Response {
    observed: UtcTimestamp,
    digest: Option<String>,
    rows: Result<Vec<Verified>, ClockStatus>,
}

impl Response {
    fn retry_reason(&self, scheduled: UtcTimestamp) -> Option<ClockStatus> {
        use ClockStatus::*;
        match &self.rows {
            Err(reason @ (Timeout | TransportError | Missing)) => Some(*reason),
            Ok(rows) if rows.last()?.candle.close_time < scheduled => Some(Missing),
            _ => None,
        }
    }
}

/// A non-terminal attempt. A transport failure has no exchange payload.
#[derive(Debug, Serialize)]
pub struct Retry {
    pub observed_utc: UtcTimestamp,
    pub reason: ClockStatus,
    pub response_sha256: Option<String>,
}

pub struct ShadowClock {
    symbol: Symbol,
    interval: CandleInterval,
    started: UtcTimestamp,
    rows: Vec<Verified>,
    sequence: u64,
    last_slot: Option<UtcTimestamp>,
    last_observed: UtcTimestamp,
    recovering: bool,
}

impl ShadowClock {
    pub fn new(
        symbol: Symbol,
        interval: CandleInterval,
        started: UtcTimestamp,
    ) -> Result<Self, AdapterError> {
        if !Allowlist::example_liquid_crypto().contains(symbol.as_str()) {
            return Err(AdapterError::Unsupported(
                "symbol outside reviewed allowlist".into(),
            ));
        }
        if !matches!(interval, CandleInterval::M5 | CandleInterval::H1) {
            return Err(AdapterError::Unsupported(
                "Kraken comparison supports M5 and H1".into(),
            ));
        }
        Ok(Self {
            symbol,
            interval,
            started,
            rows: Vec::new(),
            sequence: 0,
            last_slot: None,
            last_observed: started,
            recovering: false,
        })
    }

    /// Bootstrap once, then sample only boundaries within the requested M5 window.
    pub fn scheduled_closes(&self, periods: u32) -> impl Iterator<Item = UtcTimestamp> + use<> {
        let floor = |interval: CandleInterval| {
            let width = interval.seconds();
            UtcTimestamp::from_timestamp(self.started.timestamp().div_euclid(width) * width, 0)
                .expect("UTC days start on an M5 and H1 boundary")
        };
        let end = floor(CandleInterval::M5)
            .checked_add_signed(Duration::seconds(
                i64::from(periods) * CandleInterval::M5.seconds(),
            ))
            .unwrap_or(UtcTimestamp::MAX_UTC);
        let width = Duration::seconds(self.interval.seconds());
        std::iter::successors(Some(floor(self.interval)), move |t| {
            t.checked_add_signed(width)
        })
        .take_while(move |t| *t <= end)
    }

    /// Poll one due close. The caller owns scheduling, and must re-check
    /// `candidate_at` on receipt if forwarding the step over a channel.
    pub async fn poll(&mut self, http: &PublicHttpClient, scheduled: UtcTimestamp) -> ClockStep {
        let Ok(url) = KrakenAdapter::default().backfill_url(
            &self.symbol,
            self.interval,
            KRAKEN_MAX_OHLC_CANDLES,
        ) else {
            let response = self.receive(Err(ClockStatus::Invalid), Utc::now());
            return self.finish(scheduled, response, Utc::now());
        };
        self.poll_with(scheduled, Elapsed::from_secs(15), Utc::now, || {
            http.get_text(&url)
        })
        .await
    }

    async fn poll_with<F, Fut>(
        &mut self,
        scheduled: UtcTimestamp,
        timeout: Elapsed,
        mut now: impl FnMut() -> UtcTimestamp,
        mut get: F,
    ) -> ClockStep
    where
        F: FnMut() -> Fut,
        Fut: std::future::Future<Output = Result<String, AdapterError>>,
    {
        let started = Instant::now();
        let mut retries = Vec::new();
        loop {
            let body = match tokio::time::timeout(timeout, get()).await {
                Ok(Ok(raw)) => Ok(raw),
                Ok(Err(_)) => Err(ClockStatus::TransportError),
                Err(_) => Err(ClockStatus::Timeout),
            };
            let response = self.receive(body.as_deref().map_err(|status| *status), now());
            if retries.len() < 2
                && response.observed >= scheduled.max(self.last_observed)
                && response.observed - scheduled <= max_age()
            {
                if let Some(reason) = response.retry_reason(scheduled) {
                    // Preserve the chronology of cached responses and transport
                    // failures as well as the terminal response.
                    self.last_observed = response.observed;
                    let delay = Elapsed::from_secs(1 << retries.len());
                    retries.push(Retry {
                        observed_utc: response.observed,
                        reason,
                        response_sha256: response.digest,
                    });
                    tokio::time::sleep(delay).await;
                    continue;
                }
            }
            let mut step = self.finish(scheduled, response, now());
            step.attempts += retries.len() as u32;
            step.retries = retries;
            step.elapsed_ms = Some(started.elapsed().as_millis());
            return step;
        }
    }

    fn receive(&self, body: Result<&str, ClockStatus>, observed: UtcTimestamp) -> Response {
        Response {
            observed,
            digest: body
                .ok()
                .map(|raw| format!("{:x}", Sha256::digest(raw.as_bytes()))),
            rows: body.and_then(|raw| self.parse(raw, observed)),
        }
    }

    fn parse(&self, raw: &str, received: UtcTimestamp) -> Result<Vec<Verified>, ClockStatus> {
        use ClockStatus::Invalid;
        let rows = KrakenAdapter::ohlc_rows(&self.symbol, raw).map_err(|_| Invalid)?;
        // The trailing, uncommitted bucket must identify the exact end of the final
        // committed bar. None of its prices are inputs, even in a cached response.
        let (trailing, committed) = rows.split_last().ok_or(Invalid)?;
        if committed.len() > KRAKEN_MAX_OHLC_CANDLES
            || trailing.as_array().is_none_or(|r| r.len() != 8)
        {
            return Err(Invalid);
        }
        if committed.is_empty() {
            return Err(ClockStatus::Missing);
        }
        let mut integrity = MarketIntegrity::default();
        let mut verified: Vec<Verified> = Vec::with_capacity(committed.len());
        for row in committed {
            let fields = row.as_array().filter(|r| r.len() == 8).ok_or(Invalid)?;
            let candle =
                KrakenAdapter::ohlc_row(&self.symbol, self.interval, row, received, exact_decimal)
                    .map_err(|_| Invalid)?;
            if candle
                .open_time
                .timestamp()
                .rem_euclid(self.interval.seconds())
                != 0
            {
                return Err(Invalid);
            }
            integrity.seed_candle(&candle).map_err(|err| match err {
                AdapterError::Desync(_) => ClockStatus::Gap,
                _ => Invalid,
            })?;
            let vwap = exact_decimal(&fields[5]).map_err(|_| Invalid)?;
            let trades = fields[7].as_u64().ok_or(Invalid)?;
            if (trades == 0) != candle.volume.is_zero() {
                return Err(Invalid);
            }
            let known = self
                .rows
                .binary_search_by_key(&candle.close_time, |r| r.candle.close_time)
                .ok();
            if let Some(i) = known {
                let prior = &self.rows[i];
                if candle != prior.candle || trades != prior.trades || vwap != prior.vwap {
                    return Err(ClockStatus::Conflict);
                }
            }
            if trades == 0 && known.is_none() {
                if candle.high != candle.low || !(vwap.is_zero() || vwap == candle.close) {
                    return Err(Invalid);
                }
                // The head of a rolling window can itself be empty. Exclude an
                // unverifiable prefix until a real predecessor is available.
                let previous = verified.last().or_else(|| {
                    self.rows
                        .iter()
                        .find(|r| r.candle.close_time == candle.open_time)
                });
                let Some(previous) = previous else { continue };
                if candle.close != previous.candle.close {
                    return Err(Invalid);
                }
            } else if trades > 0 && !(candle.low..=candle.high).contains(&vwap) {
                return Err(Invalid);
            }
            verified.push(Verified {
                candle,
                vwap,
                trades,
            });
        }
        let end = verified.last().ok_or(Invalid)?.candle.close_time;
        if trailing[0].as_i64() != Some(end.timestamp()) {
            return Err(Invalid);
        }
        Ok(verified)
    }

    /// Replay a response with the times actually observed, never the exchange's
    /// candle time substituted for when it became available.
    pub fn observe(
        &mut self,
        scheduled_utc: UtcTimestamp,
        raw: &str,
        received_utc: UtcTimestamp,
        processed_utc: UtcTimestamp,
    ) -> ClockStep {
        let response = self.receive(Ok(raw), received_utc);
        self.finish(scheduled_utc, response, processed_utc)
    }

    fn finish(
        &mut self,
        scheduled_utc: UtcTimestamp,
        response: Response,
        processed_utc: UtcTimestamp,
    ) -> ClockStep {
        use ClockStatus::*;
        let Response {
            observed: received,
            digest: response_sha256,
            rows: parsed,
        } = response;
        let received_utc = response_sha256.as_ref().map(|_| received);
        self.sequence += 1;
        let mut step = ClockStep {
            symbol: self.symbol.clone(),
            interval: self.interval,
            sequence: self.sequence,
            attempts: 1,
            retries: vec![],
            elapsed_ms: None,
            response_sha256,
            scheduled_utc,
            received_utc,
            processed_utc,
            latest_committed_utc: parsed
                .as_ref()
                .ok()
                .and_then(|rows| rows.last())
                .map(|row| row.candle.close_time),
            target_trades: None,
            received_in_time: received_utc.is_some()
                && (Duration::zero()..=max_age()).contains(&(received - scheduled_utc)),
            processed_in_time: received_utc.is_some()
                && processed_utc >= received
                && (Duration::zero()..=max_age()).contains(&(processed_utc - scheduled_utc)),
            status: ClockError,
            history: Vec::new(),
            contiguous: 0,
            occupied: 0,
            candidate: None,
        };
        if scheduled_utc.timestamp_subsec_nanos() != 0
            || scheduled_utc
                .timestamp()
                .rem_euclid(self.interval.seconds())
                != 0
            || received < scheduled_utc
            || received < self.last_observed
            || processed_utc < received
        {
            self.last_observed = self.last_observed.max(received).max(processed_utc);
            step.received_in_time = false;
            step.processed_in_time = false;
            self.recovering = true;
            return step;
        }
        self.last_observed = processed_utc;
        if self.last_slot.is_some_and(|last| scheduled_utc < last) {
            step.status = OutOfOrder;
            return step;
        }
        let previous_slot = self.last_slot.replace(scheduled_utc);
        let duplicate = previous_slot == Some(scheduled_utc);
        let was_recovering = self.recovering;
        // Failure keeps the cursor as an anchor, but invalidates readiness until
        // every missing predecessor has been verified in order.
        self.recovering = true;
        let rows = match parsed {
            Ok(rows) => rows,
            Err(status) => {
                step.status = status;
                return step;
            }
        };
        if duplicate {
            self.recovering = was_recovering;
            step.status = Duplicate;
            return step;
        }
        let last = rows.last().expect("verified rows are nonempty");
        if last.candle.close_time != scheduled_utc {
            step.status = if last.candle.close_time < scheduled_utc {
                Missing
            } else {
                Invalid
            };
            return step;
        }
        let cursor = self.rows.last().map(|r| r.candle.close_time);
        let first_new = rows.partition_point(|r| cursor.is_some_and(|t| r.candle.close_time <= t));
        if cursor.is_some_and(|t| rows[first_new].candle.open_time != t) {
            step.status = Gap;
            return step;
        }
        step.target_trades = Some(last.trades);
        step.status = if previous_slot.is_none() {
            Bootstrap
        } else if was_recovering || cursor != Some(last.candle.open_time) {
            Recovered
        } else if last.candle.open_time < self.started {
            Partial
        } else if !step.received_in_time || !step.processed_in_time {
            Late
        } else if last.trades == 0 {
            Empty
        } else {
            Timely
        };
        for row in rows.into_iter().skip(first_new) {
            step.history.push(row.candle.clone());
            self.rows.push(row);
        }
        if step.status == Timely {
            step.candidate = step.history.pop();
        }
        self.rows
            .drain(..self.rows.len().saturating_sub(KRAKEN_MAX_OHLC_CANDLES));
        step.contiguous = self.rows.len();
        step.occupied = self
            .rows
            .iter()
            .rev()
            .take_while(|row| row.trades != 0)
            .count();
        self.recovering = false;
        step
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn old_clock() -> (ShadowClock, UtcTimestamp) {
        let first = UtcTimestamp::from_timestamp(0, 0).unwrap();
        let clock =
            ShadowClock::new(Symbol::parse("BTC/GBP").unwrap(), CandleInterval::M5, first).unwrap();
        (clock, first + Duration::minutes(5))
    }

    #[tokio::test]
    async fn timeout_never_forges_an_arrival() {
        let (mut clock, due) = old_clock();
        let future = clock.poll_with(due, Elapsed::from_millis(1), Utc::now, std::future::pending);
        let step = tokio::time::timeout(Elapsed::from_millis(250), future)
            .await
            .expect("must bound transport time");
        assert_eq!(step.status, ClockStatus::Timeout);
        assert!(step.received_utc.is_none());
        assert!(step.response_sha256.is_none());
        assert_eq!(step.attempts, 1);
        assert!(step.target().is_none());
    }

    #[tokio::test]
    async fn malformed_http_body_and_transport_error_have_distinct_evidence() {
        let (mut clock, due) = old_clock();
        let bad = clock
            .poll_with(due, Elapsed::from_secs(1), Utc::now, || async {
                Ok("{}".to_owned())
            })
            .await;
        assert_eq!(bad.status, ClockStatus::Invalid);
        assert!(bad.received_utc.is_some());
        assert!(bad.response_sha256.is_some());
        let down = clock
            .poll_with(
                due + Duration::minutes(5),
                Elapsed::from_secs(1),
                Utc::now,
                || async { Err(AdapterError::Transient("fixture".into())) },
            )
            .await;
        assert_eq!(down.status, ClockStatus::TransportError);
        assert!(down.received_utc.is_none());
        assert!(down.response_sha256.is_none());
        assert!(down.target().is_none());
    }

    async fn retry_with_observations(times: &[i64]) -> ClockStep {
        let (mut clock, initial) = old_clock();
        let due = initial + Duration::minutes(5);
        let body = |ends_at: i64| {
            let rows = (0..=ends_at / 300)
                .map(|n| serde_json::json!([n * 300, "100", "101", "99", "100", "100", "2", 2]))
                .collect::<Vec<_>>();
            serde_json::json!({"error":[],"result":{"XXBTZGBP":rows}}).to_string()
        };
        let cached = body(300);
        let fresh = body(600);
        clock.observe(initial, &cached, initial, initial);
        let mut times = times.iter().map(|&offset| due + Duration::seconds(offset));
        let mut replies = [cached, fresh].into_iter();
        clock
            .poll_with(
                due,
                Elapsed::from_secs(1),
                || times.next().unwrap(),
                || std::future::ready(Ok(replies.next().unwrap())),
            )
            .await
    }

    #[tokio::test]
    async fn retry_receipt_reversal_is_a_clock_error_even_inside_the_deadline() {
        let step = retry_with_observations(&[10, 5, 6]).await;
        assert_eq!(step.attempts, 2);
        assert_eq!(step.retries[0].reason, ClockStatus::Missing);
        assert!(step.retries[0].observed_utc > step.received_utc.unwrap());
        assert_eq!(step.status, ClockStatus::ClockError);
        assert!(!step.in_time_at(step.processed_utc));
        assert!(step.candidate_at(step.processed_utc).is_none());
        assert!(step.history.is_empty());
        assert_eq!(step.contiguous, 0);
    }

    #[tokio::test]
    async fn a_pre_boundary_attempt_stops_before_retry() {
        let step = retry_with_observations(&[-1, 1, 2]).await;
        assert_eq!(step.status, ClockStatus::ClockError);
        assert_eq!(step.attempts, 1);
        assert!(step.target().is_none());
    }

    #[tokio::test]
    async fn ordered_retry_keeps_the_actual_second_receipt() {
        let step = retry_with_observations(&[5, 10, 11]).await;
        assert_eq!(step.status, ClockStatus::Timely);
        assert_eq!(step.attempts, 2);
        assert_eq!(
            step.received_utc,
            Some(step.scheduled_utc + Duration::seconds(10))
        );
        assert!(step.candidate_at(step.processed_utc).is_some());
    }
}
