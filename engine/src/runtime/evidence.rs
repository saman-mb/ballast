//! The journal is committed with the paper decisions it explains. It has no execution capability.
use super::{
    accounts::{db, Pair, Slot},
    DaemonConfig, PaperLedger,
};
use crate::domain::UtcTimestamp;
use crate::session::{Bar, Market};
use crate::strategy::{ClosedCandle, Intent, IntentKind, NoIntent};
use rusqlite::params;
use sha2::{Digest, Sha256};
use std::path::Path;

use crate::observability::HealthState;
use std::cell::Cell;

type Recent = std::collections::HashMap<
    (crate::domain::Symbol, crate::domain::CandleInterval),
    (UtcTimestamp, Option<String>),
>;

#[derive(Default)]
pub(super) struct FileDigests {
    pub risk: String,
    pub allowlist: String,
    pub fees: String,
    pub agent: Option<String>,
    pub fx: Option<String>,
}

pub(super) struct Session {
    recent: std::cell::RefCell<Recent>,
    health: HealthState,
    failed: Cell<bool>,
    current: Cell<Option<i64>>,
    id: String,
    venue: String,
}

fn wrote_one(n: usize) -> Result<(), String> {
    if n == 1 {
        Ok(())
    } else {
        Err(format!("decision journal expected one row, wrote {n}"))
    }
}

fn digest(path: &Path) -> Option<String> {
    let mut h = Sha256::new();
    std::io::copy(&mut std::fs::File::open(path).ok()?, &mut h).ok()?;
    Some(format!("{:x}", h.finalize()))
}

impl Session {
    pub fn start(
        ledger: &PaperLedger,
        cfg: &DaemonConfig,
        pairs: &[Pair],
        at: UtcTimestamp,
        health: &HealthState,
        files: FileDigests,
    ) -> Self {
        let id = uuid::Uuid::new_v4().to_string();
        let slots = pairs
            .iter()
            .filter(|p| p.name == "control")
            .flat_map(|p| &p.slots)
            .map(|s| (s.id, s.strategy.id()))
            .collect::<std::collections::BTreeMap<_, _>>();
        let real_clock = cfg.ws_url_override.is_none();
        let controls = super::DailyControlsConfig {
            profit_lock: cfg.profit_lock_mode,
            ..Default::default()
        };
        let manifest = serde_json::json!({
            "version":env!("CARGO_PKG_VERSION"),
            "clock": if real_clock {"utc"} else {"event"},
            "binary_sha256":if real_clock {std::env::current_exe().ok().as_deref().and_then(digest)} else {None},
            "fees_sha256":files.fees,
            "risk_sha256":files.risk,
            "allowlist_sha256":files.allowlist,
            "fx_sha256":files.fx,
            "agent_sha256":files.agent,
            "controls_sha256":format!("{:x}",Sha256::digest(format!("{controls:?}").as_bytes())),
            "profit_lock_mode":match controls.profit_lock {
                super::ProfitLockMode::FixedTarget{..}=>"fixed_target",
                super::ProfitLockMode::PeakGiveback{..}=>"peak_giveback"
            },
            "symbols":cfg.symbols.iter().map(|s|s.as_str()).collect::<Vec<_>>(),
            "interval_seconds":cfg.intervals.iter().map(|i|i.seconds()).collect::<Vec<_>>(),
            "controls":slots
        });
        let start = ledger
            .conn
            .execute(
                "INSERT INTO decision_sessions(session_id, started_at_utc, venue, manifest)
            VALUES (?1, ?2, ?3, ?4)",
                params![id, at.to_rfc3339(), cfg.venue, manifest.to_string()],
            )
            .map_err(db)
            .and_then(wrote_one);
        let session = Self {
            recent: Default::default(),
            id,
            venue: cfg.venue.clone(),
            health: health.clone(),
            failed: Cell::new(false),
            current: Cell::new(None),
        };
        session.health.set_session(&session.id, false);
        session.checked(ledger, start);
        session
    }

    pub fn failed(&self) -> bool {
        self.failed.get()
    }

    /// A fault in the diagnostic tables must never unwind a protective transaction.
    /// Latch the fault for the rest of this session, even if subsequent writes succeed.
    pub fn checked<T>(&self, ledger: &PaperLedger, result: Result<T, String>) -> Option<T> {
        match result {
            Ok(value) => Some(value),
            Err(error) => {
                if !self.failed.replace(true) {
                    self.health.set_session(&self.id, true);
                    tracing::error!(%error,"paper decision journal unavailable, new entries suspended");
                    let _ = ledger.conn.execute(
                        "UPDATE decision_sessions SET journal_fault=1 WHERE session_id=?",
                        [&self.id],
                    );
                }
                None
            }
        }
    }

    // A statement error may also have ended the *whole* transaction. Avoid
    // autocommitting a partial paper decision, even the failure diagnostic.
    pub fn in_transaction<T>(
        &self,
        ledger: &PaperLedger,
        result: Result<T, String>,
    ) -> Result<Option<T>, String> {
        let verify = || {
            if ledger.conn.is_autocommit() {
                self.failed.set(true);
                self.health.set_session(&self.id, true);
                Err("lost paper transaction during decision journaling".to_owned())
            } else {
                Ok(())
            }
        };
        verify()?;
        let value = self.checked(ledger, result);
        verify()?;
        Ok(value)
    }

    pub fn record(&self, ledger: &PaperLedger, evaluation: Evaluation) -> Result<(), String> {
        if let Some(id) = self.current.get() {
            self.in_transaction(ledger, evaluation.store(ledger, id))?;
        }
        Ok(())
    }

    fn reject_frame(&self, l: &PaperLedger, query: &str) -> bool {
        self.checked(
            l,
            l.conn
                .execute(query, [&self.id])
                .map_err(db)
                .and_then(wrote_one),
        );
        false
    }

    pub fn out_of_order_frame(&self, l: &PaperLedger) -> bool {
        self.reject_frame(l,"UPDATE decision_sessions SET out_of_order_frames=out_of_order_frames+1 WHERE session_id=?")
    }

    pub fn invalid_frame(&self, l: &PaperLedger) -> bool {
        self.reject_frame(
            l,
            "UPDATE decision_sessions SET invalid_frames=invalid_frames+1 WHERE session_id=?",
        )
    }

    /// A malformed or partial publication cannot claim the slot of a later valid close.
    pub fn screen(
        &self,
        l: &PaperLedger,
        m: &Market,
        c: &ClosedCandle,
        wall_arrival: Option<UtcTimestamp>,
    ) -> bool {
        if crate::adapter::MarketIntegrity::validate_candle(c).is_err()
            || wall_arrival.is_some_and(|received| {
                c.close_time > received
                    || c.close_time.timestamp_subsec_nanos() != 0
                    || c.close_time.timestamp() % c.interval.seconds() != 0
            })
        {
            return self.invalid_frame(l);
        }
        if let Some(prev) = m
            .history
            .get(&(c.symbol.clone(), c.interval))
            .and_then(|v| v.last())
        {
            if c.close_time == prev.close_time {
                return self.reject_frame(l,"UPDATE decision_sessions SET duplicate_frames=duplicate_frames+1 WHERE session_id=?");
            }
            if c.close_time < prev.close_time {
                return self.out_of_order_frame(l);
            }
        }
        true
    }

    pub fn remember(&self, l: &PaperLedger, bar: &Bar) -> Result<(), String> {
        let Some(id) = self.current.get() else {
            return Ok(());
        };
        let row = l.conn.query_row(
            "SELECT group_concat(reason,', ') FROM (
              SELECT CASE
                WHEN e.outcome NOT IN ('entry','exit') THEN e.outcome
                WHEN r.code IS NOT NULL THEN e.outcome || '_refused_' || r.code
                WHEN o.status IS NOT NULL THEN e.outcome || '_order_' || o.status
                ELSE 'unreconciled' END AS reason
              FROM decision_evaluations e
              LEFT JOIN risk_rejections r USING(signal_id)
              LEFT JOIN orders o USING(signal_id)
              WHERE e.close_id=? AND e.outcome<>'other_interval' ORDER BY e.account_id)",
            [id],
            |r| r.get::<_, Option<String>>(0),
        );
        let outcome = self.in_transaction(l, row.map_err(db))?.flatten();
        let c = &bar.candle;
        self.recent
            .borrow_mut()
            .insert((c.symbol.clone(), c.interval), (c.close_time, outcome));
        Ok(())
    }

    pub fn publish(&self, cfg: &DaemonConfig, m: &Market, at: UtcTimestamp, max_age: i64) {
        let mut rows = Vec::new();
        let recent = self.recent.borrow();
        for symbol in &cfg.symbols {
            for &iv in &cfg.intervals {
                let key = (symbol.clone(), iv);
                let history = m.history.get(&key);
                let head = history.and_then(|h| h.last()).map(|c| c.close_time);
                let last = recent.get(&key);
                let eval = last.map(|e| e.0);
                let state = match head {
                    _ if self.failed() => "journal_fault",
                    None => "awaiting_history",
                    Some(t) if at - t > chrono::Duration::seconds(iv.seconds() + max_age) => {
                        "overdue"
                    }
                    _ if eval != head => "history_only",
                    _ if !m.fresh(symbol, at, max_age) => "stale_quote",
                    _ => "evaluated",
                };
                rows.push(crate::observability::DecisionInterval {
                    symbol: symbol.to_string(),
                    interval_seconds: iv.seconds(),
                    history_bars: history.map_or(0, Vec::len),
                    history_close_utc: head,
                    evaluated_close_utc: eval,
                    state,
                    regime: m.routers.get(&key).map(|r| r.current()),
                    last_outcome: last.and_then(|e| e.1.clone()),
                });
            }
        }
        self.health.set_decision_intervals(rows);
    }

    pub fn finish(&self, l: &PaperLedger, now: UtcTimestamp) -> Result<(), String> {
        l.conn
            .execute(
                "UPDATE decision_sessions SET stopped_at_utc=? WHERE session_id=?",
                params![now.to_rfc3339(), self.id],
            )
            .map_err(db)
            .and_then(wrote_one)
    }

    // ON CONFLICT DO NOTHING is idempotent only when a row actually owns the slot.
    fn verify_insert(&self, l: &PaperLedger, c: &ClosedCandle, n: usize) -> Result<(), String> {
        if n==0 && l.conn.query_row("SELECT EXISTS(SELECT 1 FROM decision_closes WHERE venue=? AND symbol=? AND interval_seconds=? AND close_epoch=?)",
        params![self.venue,c.symbol.as_str(),c.interval.seconds(),c.close_time.timestamp()], |row| row.get::<_,bool>(0)).map_err(db)? {
            return Ok(());
        }
        wrote_one(n)
    }

    /// Missing and late history never becomes an evaluated decision later.
    pub fn missed(
        &self,
        l: &PaperLedger,
        c: &ClosedCandle,
        received: UtcTimestamp,
        processed: UtcTimestamp,
        why: &str,
    ) -> Result<(), String> {
        let n = l
            .conn
            .execute(
                "INSERT INTO decision_closes
           (session_id,venue,symbol,interval_seconds,close_epoch,received_at_utc,processed_at_utc,disposition)
           VALUES (?,?,?,?,?,?,?,?)
           ON CONFLICT(venue,symbol,interval_seconds,close_epoch) DO NOTHING",
                params![
                    self.id,
                    self.venue,
                    c.symbol.as_str(),
                    c.interval.seconds(),
                    c.close_time.timestamp(),
                    received.to_rfc3339(),
                    processed.to_rfc3339(),
                    why
                ],
            )
            .map_err(db)?;
        self.verify_insert(l, c, n)
    }

    /// A close can be evaluated at most once in this ledger, including after restart.
    pub fn admit(
        &self,
        l: &PaperLedger,
        bar: &Bar,
        m: &Market,
        received: UtcTimestamp,
        now: UtcTimestamp,
        max_age: i64,
    ) -> Result<Option<i64>, String> {
        self.current.set(None);
        let c = &bar.candle;
        if c.close_time > received || received > now {
            return Err("non-causal receipt or decision timestamp".into());
        }
        let key = (c.symbol.clone(), c.interval);
        let depth = i64::try_from(m.history.get(&key).map_or(0, Vec::len)).map_err(db)?;
        let fresh = m.fresh(&c.symbol, now, max_age);
        let n=l.conn.execute("INSERT INTO decision_closes
          (session_id,venue,symbol,interval_seconds,close_epoch,received_at_utc,processed_at_utc,evaluated_at_utc,disposition,history_bars,history_reset,regime,quote_fresh)
          VALUES (?,?,?,?,?,?,?7,?7,'evaluated',?,?,?,?)
          ON CONFLICT(venue,symbol,interval_seconds,close_epoch) DO NOTHING",
          params![self.id,self.venue,c.symbol.as_str(),c.interval.seconds(),c.close_time.timestamp(),received.to_rfc3339(),now.to_rfc3339(),depth,bar.gap,format!("{:?}",bar.regime),fresh]).map_err(db)?;
        self.verify_insert(l, c, n)?;
        self.current
            .set((n == 1).then(|| l.conn.last_insert_rowid()));
        Ok(self.current.get())
    }
}

pub(super) struct Evaluation {
    account: &'static str,
    strategy: &'static str,
    outcome: String,
    signal: Option<String>,
    cost: Option<(i64, i64)>,
}

impl Evaluation {
    pub fn control(slot: &Slot, result: &Result<Intent, NoIntent>, cost: i64) -> Self {
        let mut entry = Self {
            account: slot.id,
            strategy: slot.strategy.id(),
            outcome: String::new(),
            signal: None,
            cost: None,
        };
        match result {
            Err(reason) => {
                entry.outcome = serde_json::json!(reason)
                    .as_str()
                    .unwrap_or("unspecified")
                    .to_owned()
            }
            Ok(intent) => {
                let entering = intent.kind == IntentKind::EnterLong;
                if entering {
                    entry.cost = Some((intent.expected_move_bps, cost));
                    if slot.active != slot.requested {
                        entry.outcome = "switching".into();
                        return entry;
                    }
                }
                entry.outcome = if entering { "entry" } else { "exit" }.into();
                entry.signal = Some(format!("{}-{}", slot.id, intent.intent_id));
            }
        }
        entry
    }

    pub fn store(&self, l: &PaperLedger, close_id: i64) -> Result<(), String> {
        let (forecast, cost) = self.cost.unzip();
        l.conn
            .execute(
                "INSERT INTO decision_evaluations
          (close_id,account_id,strategy_id,outcome,signal_id,expected_move_bps,round_trip_cost_bps)
          VALUES(?,?,?,?,?,?,?)",
                params![
                    close_id,
                    self.account,
                    self.strategy,
                    self.outcome,
                    self.signal,
                    forecast,
                    cost
                ],
            )
            .map_err(db)
            .and_then(wrote_one)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{CandleInterval, Symbol};
    use chrono::{Duration, TimeZone, Utc};
    use rust_decimal::Decimal;

    fn sample() -> ClosedCandle {
        let t = Utc.with_ymd_and_hms(2026, 12, 7, 1, 0, 0).unwrap();
        ClosedCandle {
            symbol: Symbol::parse("BTC/GBP").unwrap(),
            interval: CandleInterval::M5,
            open_time: t - Duration::minutes(5),
            close_time: t,
            open: Decimal::from(100),
            low: Decimal::from(99),
            high: Decimal::from(101),
            close: Decimal::from(100),
            volume: Decimal::ONE,
        }
    }

    #[test]
    fn ignored_session_and_close_are_not_silent_duplicates() {
        let db = PaperLedger::open_in_memory().unwrap();
        let cfg = DaemonConfig {
            ws_url_override: Some("mock".into()),
            ..Default::default()
        };
        let c = sample();
        db.conn.execute_batch("CREATE TRIGGER ignore_session BEFORE INSERT ON decision_sessions BEGIN SELECT RAISE(IGNORE); END;").unwrap();
        assert!(Session::start(
            &db,
            &cfg,
            &[],
            c.open_time,
            &HealthState::new(),
            FileDigests::default()
        )
        .failed());
        db.conn.execute_batch("DROP TRIGGER ignore_session; CREATE TRIGGER ignore_close BEFORE INSERT ON decision_closes BEGIN SELECT RAISE(IGNORE); END;").unwrap();
        let session = Session::start(
            &db,
            &cfg,
            &[],
            c.open_time,
            &HealthState::new(),
            FileDigests::default(),
        );
        let mut market = Market::default();
        let bar = market.seed(c.clone()).unwrap();
        assert!(session
            .admit(&db, &bar, &market, c.close_time, c.close_time, 1)
            .is_err());
        assert!(session
            .missed(&db, &c, c.close_time, c.close_time, "late")
            .is_err());
    }

    #[test]
    fn invalid_and_reordered_frames_never_own_a_real_slot() {
        let db = PaperLedger::open_in_memory().unwrap();
        let cfg = DaemonConfig {
            ws_url_override: Some("mock".into()),
            ..Default::default()
        };
        let c = sample();
        let session = Session::start(
            &db,
            &cfg,
            &[],
            c.open_time,
            &HealthState::new(),
            FileDigests::default(),
        );
        let mut market = Market::default();
        for delta in [Duration::milliseconds(1), Duration::seconds(5)] {
            let mut off = c.clone();
            off.open_time += delta;
            off.close_time += delta;
            assert!(!session.screen(&db, &market, &off, Some(c.close_time)));
        }
        let mut malformed = c.clone();
        malformed.low = c.high;
        assert!(!session.screen(&db, &market, &malformed, Some(c.close_time)));
        assert!(!session.screen(
            &db,
            &market,
            &c,
            Some(c.close_time - Duration::milliseconds(1))
        ));
        assert!(session
            .admit(
                &db,
                &market.seed(c.clone()).unwrap(),
                &market,
                c.close_time - Duration::milliseconds(1),
                c.close_time,
                1
            )
            .is_err());
        market = Market::default();
        assert!(session.screen(&db, &market, &c, Some(c.close_time)));
        let bar = market.seed(c.clone()).unwrap();
        let at = c.close_time;
        assert!(session
            .admit(&db, &bar, &market, at, at, 1)
            .unwrap()
            .is_some());
        assert!(!session.screen(&db, &market, &c, Some(c.close_time)));
        let mut prior = c.clone();
        prior.open_time -= Duration::minutes(5);
        prior.close_time -= Duration::minutes(5);
        assert!(!session.screen(&db, &market, &prior, Some(c.close_time)));
        let counts: (i64, i64, i64) = db
            .conn
            .query_row(
                "SELECT invalid_frames,duplicate_frames,out_of_order_frames FROM decision_sessions",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(counts, (4, 1, 1));
        let fresh = Session::start(
            &db,
            &cfg,
            &[],
            at,
            &HealthState::new(),
            FileDigests::default(),
        );
        assert!(fresh
            .admit(&db, &bar, &market, at, at, 1)
            .unwrap()
            .is_none());
    }

    #[test]
    fn current_quotes_and_a_full_history_count_do_not_imply_fresh_evaluations() {
        let db = PaperLedger::open_in_memory().unwrap();
        let cfg = DaemonConfig {
            ws_url_override: Some("mock".into()),
            ..Default::default()
        };
        let health = HealthState::new();
        let c = sample();
        let session = Session::start(&db, &cfg, &[], c.open_time, &health, FileDigests::default());
        let mut market = Market::default();
        let at = c.close_time;
        let snapshot = |m: &Market, t| {
            session.publish(&cfg, m, t, 1);
            serde_json::from_str::<serde_json::Value>(&health.render_body()).unwrap()
        };
        assert_eq!(
            snapshot(&market, at)["decision_intervals"][1]["state"],
            "awaiting_history"
        );
        let bar = market.seed(c.clone()).unwrap();
        assert_eq!(
            snapshot(&market, at)["decision_intervals"][0]["state"],
            "history_only"
        );
        let id = session
            .admit(&db, &bar, &market, at, at, 1)
            .unwrap()
            .unwrap();
        db.conn.execute("INSERT INTO decision_evaluations VALUES(?,'strategy_b','range_mean_reversion','warming_up',NULL,NULL,NULL)",[id]).unwrap();
        let tx = db.transaction().unwrap();
        session.remember(&db, &bar).unwrap();
        tx.commit().unwrap();
        let v = snapshot(&market, at);
        assert_eq!(v["kill_switch_engaged"], false);
        assert_eq!(v["decision_intervals"][0]["last_outcome"], "warming_up");
        assert_eq!(v["decision_intervals"][0]["state"], "stale_quote");
        assert_eq!(
            snapshot(&market, at + Duration::minutes(6))["decision_intervals"][0]["state"],
            "overdue"
        );
        health.set_feed_status(crate::domain::FeedStatus::Connected);
        session.checked(&db, Err::<(), _>("test fault".to_owned()));
        let v = snapshot(&market, at);
        assert_eq!(v["journal_fault"], true);
        assert_eq!(v["feed_stale"], false);
        health.set_feed_status(crate::domain::FeedStatus::Disconnected);
        assert_eq!(snapshot(&market, at)["feed_stale"], true);
        assert_eq!(v["decision_intervals"][0]["state"], "journal_fault");
    }
}
