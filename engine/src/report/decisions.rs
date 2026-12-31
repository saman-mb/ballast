//! Read the daemon's candle journal without starting an engine or changing its ledger.
use crate::domain::UtcTimestamp;
use crate::ledger::{LedgerError, PaperLedger};
use rusqlite::params;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

type Counts = BTreeMap<String, u64>;

#[derive(Serialize)]
pub struct DecisionReport {
    from: Option<UtcTimestamp>,
    until: Option<UtcTimestamp>,
    decision_history_available: bool,
    ledger_all_time: Totals,
    sessions: Vec<Session>,
    intervals: Vec<Interval>,
    strategies: Vec<StrategySummary>,
}

#[derive(Serialize)]
struct Totals {
    entry_signals: i64,
    cost_refused: i64,
    other_refused: i64,
    orders: i64,
    fills: i64,
    first_mark: Option<String>,
    last_mark: Option<String>,
}

#[derive(Serialize)]
struct Session {
    session_id: String,
    venue: String,
    started_at_utc: String,
    stopped_at_utc: Option<String>,
    manifest: Schedule,
    journal_fault: bool,
    invalid_frames: i64,
    duplicate_frames: i64,
    out_of_order_frames: i64,
}

// Only project the declared run fields, never arbitrary JSON in a ledger.
#[derive(Deserialize, Serialize)]
struct Schedule {
    version: Option<String>,
    clock: Option<String>,
    binary_sha256: Option<String>,
    fees_sha256: Option<String>,
    risk_sha256: Option<String>,
    allowlist_sha256: Option<String>,
    fx_sha256: Option<String>,
    agent_sha256: Option<String>,
    controls_sha256: Option<String>,
    profit_lock_mode: Option<String>,
    #[serde(default)]
    controls: BTreeMap<String, String>,
    symbols: Vec<String>,
    interval_seconds: Vec<i64>,
}

#[derive(Default, Serialize)]
struct Interval {
    venue: String,
    symbol: String,
    interval_seconds: i64,
    scheduled: Option<u64>,
    missing: Option<u64>,
    first_missing_close_utc: Option<UtcTimestamp>,
    longest_missing_run: Option<MissingRun>,
    #[serde(skip)]
    next_slot: Option<i64>,
    dispositions: Counts,
    history_resets: u64,
    stale_quotes: u64,
    off_grid: u64,
    last_close_utc: Option<UtcTimestamp>,
    last_received_at_utc: Option<String>,
    last_history_bars: Option<i64>,
    last_evaluated_close_utc: Option<UtcTimestamp>,
    last_processed_at_utc: Option<UtcTimestamp>,
    last_evaluated_at_utc: Option<UtcTimestamp>,
    last_queue_ms: Option<i64>,
    last_publication_ms: Option<i64>,
    missing_control_evaluations: u64,
}

#[derive(Serialize)]
struct MissingRun {
    first_close_utc: UtcTimestamp,
    last_close_utc: UtcTimestamp,
    slots: u64,
}

impl Interval {
    // The query is time-ordered. Count gaps between recorded slots in constant
    // space, including the unobserved edges of a bounded report.
    fn observe_slot(&mut self, slot: i64) -> Result<(), LedgerError> {
        let Some(first) = self.next_slot else {
            return Ok(());
        };
        self.next_slot = Some(slot + 1);
        if first >= slot {
            return Ok(());
        }
        let slots = (slot - first) as u64;
        if self
            .longest_missing_run
            .as_ref()
            .is_some_and(|gap| gap.slots >= slots)
        {
            return Ok(());
        }
        let close = |index: i64| {
            index
                .checked_mul(self.interval_seconds)
                .and_then(|t| UtcTimestamp::from_timestamp(t, 0))
                .ok_or_else(|| invalid("invalid scheduled close time"))
        };
        let first_close_utc = close(first)?;
        self.first_missing_close_utc.get_or_insert(first_close_utc);
        self.longest_missing_run = Some(MissingRun {
            first_close_utc,
            last_close_utc: close(slot - 1)?,
            slots,
        });
        Ok(())
    }
}

#[derive(Default, Serialize)]
struct StrategySummary {
    venue: String,
    symbol: String,
    interval_seconds: i64,
    account_id: String,
    strategy_id: String,
    outcomes: Counts,
    fill_events: i64,
    entry_checks: EntryChecks,
    last: Option<serde_json::Value>,
}

/// Count on-grid decisions, not fills or ledger rows. Exposure management,
/// warm-up and unrelated intervals cannot establish a priced entry check.
#[derive(Default, Serialize)]
struct EntryChecks {
    with_fresh_quote: u64,
    proposals: u64,
    priced_proposals: u64,
    cost_refusals: u64,
    other_refusals: u64,
    ordered: u64,
    filled: u64,
    unreconciled: u64,
}

impl EntryChecks {
    fn observe(
        &mut self,
        action: &str,
        fresh: bool,
        refusal: Option<&str>,
        ordered: bool,
        fills: i64,
    ) {
        if fresh
            && matches!(
                action,
                "regime_excluded" | "no_setup" | "entry" | "invalid_size" | "unavailable_fx"
            )
        {
            self.with_fresh_quote += 1;
        }
        if action != "entry" {
            return;
        }
        self.proposals += 1;
        self.priced_proposals += u64::from(fresh);
        match (refusal, ordered) {
            (Some("cost_gate"), false) => self.cost_refusals += 1,
            (Some(_), false) => self.other_refusals += 1,
            (None, true) => {
                self.ordered += 1;
                self.filled += u64::from(fills > 0);
            }
            _ => self.unreconciled += 1,
        }
    }
}

fn invalid(msg: impl ToString) -> LedgerError {
    LedgerError::InvalidSnapshot(msg.to_string())
}

/// The optional window includes slots ending strictly after the start and through the end.
/// The all-time ledger reconciliation is independent of the slot window. It also works on
/// earlier schemas where absence of signals cannot be attributed to a specific cause.
pub fn decision_report(
    l: &PaperLedger,
    from: Option<UtcTimestamp>,
    until: Option<UtcTimestamp>,
) -> Result<DecisionReport, LedgerError> {
    let window = match (from, until) {
        (None, None) => None,
        (Some(a), Some(b)) if a < b => Some((a.timestamp(), b.timestamp())),
        _ => {
            return Err(invalid(
                "provide both UTC boundaries with from earlier than until",
            ))
        }
    };
    let (a, b) = window.unwrap_or((i64::MIN, i64::MAX));
    let tx = l.transaction()?;
    let ledger_all_time = tx.query_row(
        "WITH entries AS (SELECT signal_id FROM signals WHERE intent='enter'),
          refused AS (SELECT DISTINCT r.signal_id,
            (r.code='cost_gate' OR r.detail='expected move does not clear cost gate') AS cost
            FROM risk_rejections r JOIN entries USING (signal_id))
        SELECT (SELECT count(*) FROM entries),
          (SELECT count(DISTINCT signal_id) FROM refused WHERE cost),
          (SELECT count(DISTINCT signal_id) FROM refused WHERE NOT cost),
          (SELECT count(*) FROM orders WHERE mode='paper'),
          (SELECT count(*) FROM fills JOIN orders USING(order_id) WHERE mode='paper'),
          min(recorded_at_utc),max(recorded_at_utc) FROM equity_snapshots",
        [],
        |r| {
            Ok(Totals {
                entry_signals: r.get(0)?,
                cost_refused: r.get(1)?,
                other_refused: r.get(2)?,
                orders: r.get(3)?,
                fills: r.get(4)?,
                first_mark: r.get(5)?,
                last_mark: r.get(6)?,
            })
        },
    )?;
    let mut report = DecisionReport {
        from,
        until,
        ledger_all_time,
        decision_history_available: false,
        sessions: vec![],
        intervals: vec![],
        strategies: vec![],
    };
    if l.schema_version()? < 9 {
        return Ok(report);
    }
    let mut intervals = BTreeMap::new();
    let mut shared: Option<BTreeSet<_>> = None;
    let mut instrumented_start = false;
    let mut stmt = tx.prepare(
        "WITH launches AS (
           SELECT *, COALESCE(stopped_at_utc,lead(started_at_utc) OVER (ORDER BY started_at_utc,session_id)) AS last
           FROM decision_sessions)
         SELECT session_id,venue,started_at_utc,stopped_at_utc,manifest,journal_fault,invalid_frames,duplicate_frames,out_of_order_frames
         FROM launches s WHERE
            (unixepoch(started_at_utc)<=?2 AND (last IS NULL OR unixepoch(last)>?1))
            OR EXISTS(SELECT 1 FROM decision_closes d WHERE d.session_id=s.session_id AND close_epoch>?1 AND close_epoch<=?2)
         ORDER BY started_at_utc,session_id",
    )?;
    let mut rows = stmt.query(params![a, b])?;
    while let Some(r) = rows.next()? {
        let metadata: String = r.get(4)?;
        let session = Session {
            session_id: r.get(0)?,
            venue: r.get(1)?,
            started_at_utc: r.get(2)?,
            stopped_at_utc: r.get(3)?,
            manifest: serde_json::from_str(&metadata).map_err(invalid)?,
            journal_fault: r.get(5)?,
            invalid_frames: r.get(6)?,
            duplicate_frames: r.get(7)?,
            out_of_order_frames: r.get(8)?,
        };
        let began: UtcTimestamp = session.started_at_utc.parse().map_err(invalid)?;
        instrumented_start |= from.is_some_and(|start| began <= start);
        let schedule = &session.manifest;
        let mut declared = BTreeSet::new();
        for symbol in &schedule.symbols {
            for &step in &schedule.interval_seconds {
                if step <= 0 {
                    return Err(invalid("invalid interval in session manifest"));
                }
                let key = (session.venue.clone(), symbol.clone(), step);
                intervals.entry(key.clone()).or_insert_with(|| Interval {
                    venue: session.venue.clone(),
                    symbol: symbol.clone(),
                    interval_seconds: step,
                    ..Default::default()
                });
                declared.insert(key);
            }
        }
        shared = Some(if let Some(old) = shared {
            old.intersection(&declared).cloned().collect()
        } else {
            declared
        });
        report.sessions.push(session);
    }
    report.decision_history_available = !report.sessions.is_empty();
    // Only slots declared throughout the requested window have a known schedule.
    if instrumented_start {
        for (key, record) in &mut intervals {
            if shared.as_ref().is_some_and(|set| set.contains(key)) {
                record.next_slot = Some(a.div_euclid(record.interval_seconds) + 1);
            }
        }
    }
    let mut stmt = tx.prepare(
        "SELECT d.venue,symbol,interval_seconds,close_epoch,received_at_utc,
        disposition,history_bars,history_reset,quote_fresh,evaluated_at_utc,
        CASE WHEN disposition='evaluated' THEN (
           SELECT count(*) FROM json_each(s.manifest,'$.controls') acct
           WHERE NOT EXISTS(SELECT 1 FROM decision_evaluations e WHERE e.close_id=d.close_id AND e.account_id=acct.key)
        ) ELSE 0 END, COALESCE(d.processed_at_utc,d.evaluated_at_utc)
        FROM decision_closes d JOIN decision_sessions s USING(session_id)
        WHERE close_epoch>?1 AND close_epoch<=?2 ORDER BY close_epoch,close_id",
    )?;
    let mut rows = stmt.query(params![a, b])?;
    while let Some(r) = rows.next()? {
        let key: (String, String, i64) = (r.get(0)?, r.get(1)?, r.get(2)?);
        let t: i64 = r.get(3)?;
        let record = intervals.entry(key.clone()).or_insert_with(|| Interval {
            venue: key.0,
            symbol: key.1,
            interval_seconds: key.2,
            ..Default::default()
        });
        *record.dispositions.entry(r.get(5)?).or_default() += 1;
        record.history_resets += u64::from(r.get::<_, Option<bool>>(7)? == Some(true));
        record.stale_quotes += u64::from(r.get::<_, Option<bool>>(8)? == Some(false));
        if t % record.interval_seconds == 0 {
            record.observe_slot(t.div_euclid(record.interval_seconds))?;
        } else {
            record.off_grid += 1;
        }
        record.last_close_utc =
            Some(UtcTimestamp::from_timestamp(t, 0).ok_or_else(|| invalid("invalid close time"))?);
        record.last_received_at_utc = r.get(4)?;
        record.missing_control_evaluations += u64::from(r.get::<_, u32>(10)?);
        if let Some(depth) = r.get(6)? {
            record.last_history_bars = Some(depth);
        }
        let receipt: UtcTimestamp = r.get::<_, String>(4)?.parse().map_err(invalid)?;
        record.last_processed_at_utc = r
            .get::<_, Option<String>>(11)?
            .map(|s| s.parse().map_err(invalid))
            .transpose()?;
        record.last_queue_ms = record
            .last_processed_at_utc
            .map(|now| (now - receipt).num_milliseconds());
        record.last_publication_ms = record
            .last_close_utc
            .map(|close| (receipt - close).num_milliseconds());
        if let Some(evaluated) = r.get::<_, Option<String>>(9)? {
            record.last_evaluated_close_utc = record.last_close_utc;
            record.last_evaluated_at_utc = Some(evaluated.parse().map_err(invalid)?);
        }
    }
    for mut record in intervals.into_values() {
        if record.next_slot.is_some() {
            let step = record.interval_seconds;
            // A sentinel just beyond the deadline accounts for every trailing gap.
            record.observe_slot(b.div_euclid(step) + 1)?;
            let due = (b.div_euclid(step) - a.div_euclid(step)) as u64;
            record.scheduled = Some(due);
            let seen = record.dispositions.values().sum::<u64>() - record.off_grid;
            record.missing = Some(
                due.checked_sub(seen)
                    .ok_or_else(|| invalid("more closes than slots"))?,
            );
        }
        report.intervals.push(record);
    }
    let mut strategies = BTreeMap::new();
    let mut stmt=tx.prepare("SELECT d.venue,d.symbol,d.interval_seconds,e.account_id,e.strategy_id,d.close_epoch,
         e.outcome,e.signal_id,e.expected_move_bps,e.round_trip_cost_bps,
         CASE WHEN e.signal_id IS NOT NULL THEN
          (SELECT CASE WHEN detail='kill switch is engaged' THEN 'kill_switch'
            WHEN detail='expected move does not clear cost gate' THEN 'cost_gate'
            WHEN detail='shared base asset position limit' THEN 'exposure'
            ELSE code END FROM risk_rejections WHERE signal_id=e.signal_id ORDER BY rejected_at_utc,rejection_id LIMIT 1) END,
         CASE WHEN e.signal_id IS NOT NULL THEN (SELECT status FROM orders WHERE signal_id=e.signal_id ORDER BY created_at_utc,order_id LIMIT 1) END,
         CASE WHEN e.signal_id IS NOT NULL THEN (SELECT count(*) FROM orders o JOIN fills f USING(order_id) WHERE o.signal_id=e.signal_id) ELSE 0 END,
         d.regime,d.quote_fresh,d.history_bars,d.disposition='evaluated'
         FROM decision_evaluations e JOIN decision_closes d USING(close_id)
         WHERE d.close_epoch>? AND d.close_epoch<=? ORDER BY d.close_epoch,d.close_id")?;
    let mut rows = stmt.query(params![a, b])?;
    while let Some(r) = rows.next()? {
        let key: (String, String, i64, String, String) =
            (r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?);
        let s = strategies
            .entry(key.clone())
            .or_insert_with(|| StrategySummary {
                venue: key.0,
                symbol: key.1,
                interval_seconds: key.2,
                account_id: key.3,
                strategy_id: key.4,
                ..Default::default()
            });
        let action: String = r.get(6)?;
        let refusal: Option<String> = r.get(10)?;
        let status: Option<String> = r.get(11)?;
        let fills: i64 = r.get(12)?;
        let time: i64 = r.get(5)?;
        let fresh: Option<bool> = r.get(14)?;
        if r.get::<_, bool>(16)? && time % s.interval_seconds == 0 {
            s.entry_checks.observe(
                &action,
                fresh == Some(true),
                refusal.as_deref(),
                status.is_some(),
                fills,
            );
        }
        let outcome = match (action.as_str(), refusal, status) {
            ("entry" | "exit", Some(code), None) => format!("{action}_refused_{code}"),
            ("entry" | "exit", None, Some(state)) => format!("{action}_order_{state}"),
            ("entry" | "exit", _, _) => "unreconciled".to_owned(),
            _ => action,
        };
        s.fill_events += fills;
        *s.outcomes.entry(outcome.clone()).or_default() += 1;
        s.last = Some(serde_json::json!({
            "close":UtcTimestamp::from_timestamp(time,0),"outcome":outcome,
            "signal_id":r.get::<_,Option<String>>(7)?,"expected_move_bps":r.get::<_,Option<i64>>(8)?,
            "round_trip_cost_bps":r.get::<_,Option<i64>>(9)?,"fill_events":fills,
            "regime":r.get::<_,Option<String>>(13)?,"quote_fresh":fresh,
            "history_bars":r.get::<_,Option<i64>>(15)?,
        }));
    }
    report.strategies = strategies.into_values().collect();
    Ok(report)
}
