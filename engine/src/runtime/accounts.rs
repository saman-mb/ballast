//! Each pair runs in its own paper portfolio. Control limits are never
//! shared with experiments. Only controls can trip the global switch.
use super::*;
use crate::agent_brain::AgentDecisionRecord;
use crate::broker::Broker;
use crate::domain::UtcTimestamp;
use crate::session::Market;
use crate::signal::Side;
use rusqlite::params;
use std::str::FromStr;

pub(super) const PAIRS: [(&str, [&str; 2]); 6] = [
    ("control", ["strategy_a", "strategy_b"]),
    (
        "meta",
        [STRATEGY_A_SHADOW_ACCOUNT, STRATEGY_B_SHADOW_ACCOUNT],
    ),
    ("regime", ["regime_a", "regime_b"]),
    ("news", ["news_a", "news_b"]),
    ("macro", ["macro_a", "macro_b"]),
    ("local_model", ["local_model_a", "local_model_b"]),
];

#[derive(Default, Clone, Copy)]
pub(super) struct Coverage {
    pub active: chrono::Duration,
    pub stale: chrono::Duration,
}

impl Coverage {
    /// Measure the interval before applying an incoming quote. A resumed
    /// process cannot establish continuity by splitting a long gap at midnight.
    pub(super) fn sample(
        start: UtcTimestamp,
        end: UtcTimestamp,
        rollover: bool,
        cfg: &DaemonConfig,
        market: &Market,
        max_age: i64,
    ) -> (Self, Self) {
        let live_clock = cfg.ws_url_override.is_none();
        let limit = chrono::Duration::seconds(max_age);
        if end <= start || end - start > limit || (rollover && !live_clock) {
            return Default::default();
        }
        let mut fresh_until = if market.disconnected { start } else { end };
        if live_clock {
            for symbol in &cfg.symbols {
                let Some(quote) = market.quote_time(symbol).filter(|&ts| ts <= start) else {
                    fresh_until = start;
                    break;
                };
                fresh_until = fresh_until.min(quote + limit);
            }
        }
        let span = |from: UtcTimestamp, to: UtcTimestamp| Self {
            active: to - from,
            stale: to - fresh_until.clamp(from, to),
        };
        let split = if rollover {
            end.date_naive()
                .and_time(chrono::NaiveTime::MIN)
                .and_utc()
                .max(start)
        } else {
            start
        };
        (span(start, split), span(split, end))
    }

    fn accrue(&mut self, delta: Self, enabled: bool) {
        if enabled {
            self.active += delta.active;
            self.stale += delta.stale;
        }
    }
}

pub(super) fn accrue(pairs: &mut [Pair], delta: Coverage) {
    for pair in pairs {
        for slot in &mut pair.slots {
            slot.coverage.accrue(delta, pair.enabled);
        }
    }
}

pub(super) struct Slot {
    pub coverage: Coverage,
    pub opening_marks_fresh: bool,
    pub id: &'static str,
    pub active: String,
    pub requested: String,
    pub broker: Arc<PaperFillBroker>,
    pub strategy: Box<dyn Strategy>,
    pub risk: RiskManager,
    pub local: KillSwitch,
    pub generation: u64,
}

pub(super) struct Pair {
    pub name: &'static str,
    pub slots: Vec<Slot>,
    pub enabled: bool,
    pub final_mark: bool,
    pub settled_before_restart: HashMap<String, UtcTimestamp>,
}

pub(super) fn db(e: impl std::fmt::Display) -> String {
    format!("paper ledger: {e}")
}

pub(super) fn prepare(l: &PaperLedger) -> Result<(), String> {
    l.conn.execute_batch("CREATE TABLE IF NOT EXISTS execution_checkpoint(
      account_id TEXT PRIMARY KEY, owner TEXT NOT NULL, minute INTEGER NOT NULL,
      minute_orders INTEGER NOT NULL, trailing_json TEXT NOT NULL);
      CREATE TABLE IF NOT EXISTS context_decisions(
      id INTEGER PRIMARY KEY, decided_at TEXT NOT NULL, expires_at TEXT NOT NULL, evidence TEXT NOT NULL);
      CREATE INDEX IF NOT EXISTS context_by_time ON context_decisions(decided_at);
      CREATE TABLE IF NOT EXISTS strategy_changes(
      id INTEGER PRIMARY KEY, account_id TEXT NOT NULL, changed_at TEXT NOT NULL, previous TEXT NOT NULL, active TEXT NOT NULL);
      CREATE TABLE IF NOT EXISTS paper_marks(symbol TEXT PRIMARY KEY, price TEXT NOT NULL);
    CREATE TABLE IF NOT EXISTS paper_price_clock(symbol TEXT PRIMARY KEY, observed_at_utc TEXT NOT NULL);").map_err(db)
}

pub(super) fn persist_strategy_states(
    l: &PaperLedger,
    acct: &str,
    strategy: &dyn Strategy,
) -> Result<(), String> {
    for (sym, state) in strategy.symbol_states() {
        l.save_strategy_state(acct, sym.as_str(), &state)
            .map_err(db)?;
    }
    Ok(())
}

pub(super) fn checkpoint(
    l: &PaperLedger,
    acct: &str,
    strategy: &dyn Strategy,
    rm: &RiskManager,
) -> Result<(), String> {
    l.save_risk_state(acct, rm).map_err(db)?;
    persist_strategy_states(l, acct, strategy)?;
    let stops: BTreeMap<_, _> = strategy
        .symbol_states()
        .into_iter()
        .filter_map(|(s, _)| strategy.trailing_stop(&s).map(|p| (s, p)))
        .collect();
    l.conn
        .execute(
            "INSERT OR REPLACE INTO execution_checkpoint VALUES(?1,?2,?3,?4,?5)",
            params![
                acct,
                strategy.id(),
                rm.last_order_minute,
                rm.orders_this_minute,
                serde_json::to_string(&stops).map_err(db)?
            ],
        )
        .map_err(db)?;
    Ok(())
}

pub(super) fn save_marks(l: &PaperLedger, m: &Market) -> Result<(), String> {
    for (sym, at) in m.mark_times() {
        l.conn
            .execute(
                "INSERT OR REPLACE INTO paper_price_clock VALUES(?1,?2)",
                params![sym.as_str(), at.to_rfc3339()],
            )
            .map_err(db)?;
    }
    for (sym, px) in &m.prices {
        l.conn
            .execute(
                "INSERT OR REPLACE INTO paper_marks VALUES(?1,?2)",
                params![sym, px.to_string()],
            )
            .map_err(db)?;
    }
    Ok(())
}

pub(super) fn drain(
    l: &PaperLedger,
    b: &PaperFillBroker,
    s: &mut dyn Strategy,
) -> Result<bool, String> {
    let cancelled = b.take_cancelled_orders();
    for c in &cancelled {
        let sym = Symbol::parse(&c.symbol).map_err(db)?;
        s.on_cancel(
            &sym,
            if c.side == Side::Buy {
                IntentKind::EnterLong
            } else {
                IntentKind::ExitLong
            },
        );
        l.record_order_cancelled(&c.broker_order_id).map_err(db)?;
    }
    Ok(!cancelled.is_empty())
}

impl Slot {
    pub fn save(&self, l: &PaperLedger) -> Result<(), String> {
        checkpoint(l, self.id, self.strategy.as_ref(), &self.risk)
    }
    pub fn cancel_entries(&mut self, l: &PaperLedger) -> Result<(), String> {
        self.broker.cancel_entries(None);
        if drain(l, &self.broker, self.strategy.as_mut())? {
            self.save(l)?;
        }
        Ok(())
    }

    pub fn held_marks_fresh(&self, m: &Market, symbols: &[Symbol], at: UtcTimestamp) -> bool {
        symbols.iter().all(|sym| {
            self.broker.position_qty(sym.as_str()).is_zero()
                || m.fresh_mark(sym, at, self.risk.controls.stale_feed_halt_seconds)
        })
    }

    pub fn roll_coverage(&mut self, m: &Market, symbols: &[Symbol], day: chrono::NaiveDate) {
        self.coverage = Coverage::default();
        // Capture the carried position before the first event can update or close it.
        self.opening_marks_fresh =
            self.held_marks_fresh(m, symbols, day.and_time(chrono::NaiveTime::MIN).and_utc());
    }

    pub fn equity(&self, m: &Market, fx: &GbpFxRates) -> Decimal {
        self.broker.quote_cash() + open_exposure_gbp(&self.broker, &m.prices, fx)
    }

    pub fn switch(
        &mut self,
        target: &str,
        m: &Market,
        fx: &GbpFxRates,
        l: &PaperLedger,
        audit: &mut MemoryAuditLog,
    ) -> Result<(), String> {
        let target = normalize_strategy_id(target).ok_or("invalid strategy id")?;
        if target != self.requested {
            self.generation = self.generation.saturating_add(1);
            self.requested = target.into();
        }
        if self.active == target {
            return Ok(());
        }
        self.cancel_entries(l)?;
        // Keep the original exit policy until inventory and exits are gone.
        if self
            .strategy
            .symbol_states()
            .iter()
            .any(|(sym, _)| self.broker.position_qty(sym.as_str()) > Decimal::ZERO)
            || !self.broker.open_orders().map_err(db)?.is_empty()
        {
            return Ok(());
        }
        let mut next = build_strategy(target, fx.clone())?;
        next.seed_seq(l.recover().map_err(db)?.next_seq);
        let mut candles: Vec<_> = m.history.values().flatten().collect();
        candles.sort_by_key(|c| c.close_time);
        for candle in candles {
            next.warmup_candle(candle);
        }
        let ts = Utc::now().to_rfc3339();
        l.conn.execute("INSERT INTO strategy_changes(account_id,changed_at,previous,active) VALUES(?1,?2,?3,?4)",params![self.id,ts,self.active,target]).map_err(db)?;
        audit.append(strategy_configured_event(next.as_ref(), ts));
        self.strategy = next;
        self.active = target.into();
        self.save(l)
    }

    pub fn settle(
        &mut self,
        ev: &MarketEvent,
        received: Option<UtcTimestamp>,
        peer: &PaperFillBroker,
        used: &mut Decimal,
        l: &PaperLedger,
        audit: &mut MemoryAuditLog,
    ) -> Result<bool, String> {
        let fills = self.broker.on_portfolio_event(ev, peer, used, received);
        for fill in &fills {
            tracing::info!(trace_id=%uuid::Uuid::new_v4(),account=self.id,fill_id=%fill.fill_id,"paper fill");
            if !l.record_fill_idempotent(self.id, fill, audit).map_err(db)? {
                return Err(format!("unexpected duplicate paper fill for {}", self.id));
            }
            self.strategy.on_fill(
                &Symbol::parse(&fill.symbol).map_err(db)?,
                fill.side,
                fill.price,
                self.broker.position_qty(&fill.symbol),
            );
        }
        if drain(l, &self.broker, self.strategy.as_mut())? || !fills.is_empty() {
            self.save(l)?;
        }
        Ok(!fills.is_empty())
    }
}

impl Pair {
    pub fn gross(&self, m: &Market, fx: &GbpFxRates) -> Decimal {
        process_open_exposure_gbp(
            &[&self.slots[0].broker, &self.slots[1].broker],
            &m.prices,
            fx,
        )
    }
    pub fn report(&self) -> bool {
        self.enabled
            || self.final_mark
            || self.name == "control"
            || self.slots.iter().any(|s| {
                s.strategy
                    .symbol_states()
                    .iter()
                    .any(|(_, st)| st.entry_price.is_some())
            })
    }
}

pub(super) fn record_decision(l: &PaperLedger, record: &AgentDecisionRecord) -> Result<(), String> {
    l.conn
        .execute(
            "INSERT INTO context_decisions(decided_at,expires_at,evidence) VALUES(?1,?2,?3)",
            params![
                record.timestamp_utc,
                record.expires_at_utc.to_rfc3339(),
                serde_json::to_string(record).map_err(db)?
            ],
        )
        .map_err(db)?;
    Ok(())
}

pub(super) fn targets(
    decision: &AgentDecisionRecord,
    name: &str,
    now: UtcTimestamp,
) -> [String; 2] {
    decision.effective(name, now).map_or_else(
        || ["paused".into(), "paused".into()],
        |r| [r.slot_a.clone(), r.slot_b.clone()],
    )
}

#[allow(clippy::too_many_arguments)]
pub(super) fn recover_pairs(
    cfg: &DaemonConfig,
    l: &PaperLedger,
    adapter: &dyn MarketDataAdapter,
    fx: &GbpFxRates,
    fees: &crate::paper_broker::VenueFeeSchedule,
    limits: crate::risk::RiskLimits,
    controls: DailyControlsConfig,
    m: &mut Market,
    initial: Decimal,
    meta: bool,
) -> Result<(Vec<Pair>, KillSwitch), String> {
    use rusqlite::OptionalExtension;
    prepare(l)?;
    let today = Utc::now().date_naive();
    let tx = l.transaction().map_err(db)?;
    let preferences = l.load_account_strategies().map_err(db)?;
    let rec = l.recover().map_err(db)?;
    for (acct, sym, qty) in &rec.positions {
        if !qty.is_zero() && !cfg.symbols.iter().any(|s| s.as_str() == sym) {
            return Err(format!(
                "missing subscription for open position {acct} {sym}"
            ));
        }
    }
    for sym in &cfg.symbols {
        let source: Option<String> = l
            .conn
            .query_row(
                "SELECT observed_at_utc FROM paper_price_clock WHERE symbol=?1",
                [sym.as_str()],
                |row| row.get(0),
            )
            .optional()
            .map_err(db)?;
        if let Some(raw) = source {
            let observed = raw.parse::<UtcTimestamp>().map_err(db)?;
            m.recorded_at = m.recorded_at.max(Some(observed));
            m.resumed.insert(sym.clone(), observed);
        }
        let mark: Option<String> = l
            .conn
            .query_row(
                "SELECT price FROM paper_marks WHERE symbol=?1",
                [sym.as_str()],
                |r| r.get(0),
            )
            .optional()
            .map_err(db)?;
        if let Some(value) = mark {
            m.prices
                .insert(sym.to_string(), Decimal::from_str(&value).map_err(db)?);
        }
    }
    let mut pairs = Vec::new();
    // Only the two accounts sharing printed volume share a restart cutoff.
    // A flat position's closing print is already used too.
    let mut fills = l
        .conn
        .prepare("SELECT symbol,updated_at_utc FROM paper_positions WHERE account_id IN (?1,?2)")
        .map_err(db)?;
    for (name, ids) in PAIRS {
        let mut settled_before_restart = HashMap::<String, UtcTimestamp>::new();
        let rows = fills
            .query_map(ids, |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(db)?;
        for row in rows {
            let (symbol, raw) = row.map_err(db)?;
            if let Some(sym) = cfg.symbols.iter().find(|s| s.as_str() == symbol) {
                let at = raw.parse::<UtcTimestamp>().map_err(db)?;
                let cutoff = settled_before_restart.entry(symbol).or_insert(at);
                *cutoff = (*cutoff).max(at);
                // Legacy ledgers have untimed marks, but fills still date their source prints.
                let price = m.resumed.entry(sym.clone()).or_insert(at);
                *price = (*price).max(at);
            }
        }
        let mut slots = Vec::new();
        let budget = Arc::new(SharedOrderBudget::new());
        for (index, id) in ids.into_iter().enumerate() {
            l.ensure_account(id, initial).map_err(db)?;
            let ctrl = PAIRS[0].1[index];
            let requested = if matches!(name, "control" | "meta") {
                match preferences.get(ctrl) {
                    Some(raw) => normalize_strategy_id(raw).ok_or("unknown configured strategy")?,
                    None => default_strategy_for_account(ctrl),
                }
            } else {
                "paused"
            };
            if name == "control" {
                l.set_account_strategy(id, requested).map_err(db)?;
            }
            let mut risk = RiskManager::new(limits, controls, today);
            l.load_risk_state(id, &mut risk).map_err(db)?;
            let saved:Option<(String,i64,u32,String)>=l.conn.query_row("SELECT owner,minute,minute_orders,trailing_json FROM execution_checkpoint WHERE account_id=?1",[id],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?))).optional().map_err(db)?;
            let mut active = requested;
            let mut stops = HashMap::<Symbol, Decimal>::new();
            if let Some((owner, minute, count, raw)) = saved {
                active = normalize_strategy_id(&owner).ok_or("unknown strategy owner")?;
                risk.last_order_minute = minute;
                risk.orders_this_minute = count;
                stops = serde_json::from_str(&raw).map_err(db)?;
            } else if name != "control" && name != "meta" {
                active = "paused";
            }
            budget.seed(risk.current_utc_date, risk.orders_today);
            budget.restore_minute(
                risk.current_utc_date,
                risk.last_order_minute,
                risk.orders_this_minute,
            );
            risk.attach_shared_order_budget(budget.clone());
            let broker = Arc::new(PaperFillBroker::new_for_account(
                id,
                &cfg.venue,
                initial,
                fees.clone(),
            ));
            broker.set_gbp_fx_rates(fx.clone());
            for sym in &cfg.symbols {
                broker.register_instrument(adapter.default_instrument_meta(sym).map_err(db)?);
            }
            let cash = rec
                .accounts
                .iter()
                .find(|(k, _)| k == id)
                .map_or(initial, |(_, c)| *c);
            let positions = rec
                .positions
                .iter()
                .filter(|(k, _, _)| k == id)
                .map(|(_, s, q)| (s.clone(), *q))
                .collect();
            let orders = rec
                .open_orders
                .iter()
                .filter(|o| o.account_id == id)
                .cloned()
                .collect();
            broker.rehydrate(cash, positions, orders, rec.next_seq);
            let mut strategy = build_strategy(active, fx.clone())?;
            let open = broker.open_orders().map_err(db)?;
            if open
                .iter()
                .any(|o| !cfg.symbols.iter().any(|sym| sym.as_str() == o.symbol))
            {
                return Err(format!("missing subscription for working order in {id}"));
            }
            for order in &open {
                let symbol = Symbol::parse(&order.symbol).map_err(db)?;
                fx.rate(&symbol).ok_or("missing FX for recovered order")?;
            }
            let mut states: HashMap<_, _> = l
                .load_strategy_states(id)
                .map_err(db)?
                .into_iter()
                .collect();
            for sym in &cfg.symbols {
                let state = states.entry(sym.clone()).or_default();
                let qty = broker.position_qty(sym.as_str());
                if qty > Decimal::ZERO {
                    fx.rate(sym).ok_or("missing FX for recovered position")?;
                    if state.entry_price.is_none() {
                        let avg:String=l.conn.query_row("SELECT avg_entry_price FROM paper_positions WHERE account_id=?1 AND symbol=?2",params![id,sym.as_str()],|r|r.get(0)).map_err(db)?;
                        state.entry_price = Some(Decimal::from_str(&avg).map_err(db)?);
                    }
                    let entry = state
                        .entry_price
                        .filter(|p| *p > Decimal::ZERO)
                        .ok_or("invalid entry mark")?;
                    m.prices.entry(sym.to_string()).or_insert(entry);
                    if let Some(stop) = stops.get(sym) {
                        strategy.restore_trailing_stop(sym.clone(), *stop);
                    }
                } else if qty == Decimal::ZERO {
                    *state = Default::default();
                } else {
                    return Err("negative paper position".into());
                }
                state.pending_entry = open
                    .iter()
                    .any(|o| o.symbol == sym.as_str() && o.side == Side::Buy);
                state.pending_exit = open
                    .iter()
                    .any(|o| o.symbol == sym.as_str() && o.side == Side::Sell);
            }
            strategy.rehydrate_symbol_states(states.into_iter().collect());
            strategy.seed_seq(rec.next_seq);
            let local = if name != "control"
                && (risk.manual_or_error_halted
                    || (risk.current_utc_date == today && risk.daily_loss_halted))
            {
                KillSwitch::engage("restored shadow halt").map_err(db)?
            } else {
                KillSwitch::clear("paper comparison").map_err(db)?
            };
            let prior = l.load_daily_records(id, 1).map_err(db)?;
            let saved = prior.last().filter(|r| r.day.utc_date == today);
            let coverage = saved.map_or_else(Coverage::default, |r| Coverage {
                active: chrono::Duration::seconds(r.day.uptime_seconds.min(86400) as i64),
                stale: chrono::Duration::seconds(r.day.stale_feed_seconds.min(86400) as i64),
            });
            // An existing day needs evidence from its own opening. Current
            // inventory alone cannot verify a position already closed today.
            let opening_marks_fresh = match saved {
                Some(r) => r
                    .accounting
                    .as_ref()
                    .and_then(|a| a.marks)
                    .is_some_and(|marks| marks.opening_fresh),
                None => cfg
                    .symbols
                    .iter()
                    .all(|s| broker.position_qty(s.as_str()).is_zero()),
            };
            if cfg.ws_url_override.is_none() {
                broker.expire_entries(Utc::now());
            }
            let mut slot = Slot {
                coverage,
                opening_marks_fresh,
                id,
                active: active.into(),
                requested: requested.into(),
                strategy,
                broker,
                risk,
                local,
                generation: 0,
            };
            drain(l, &slot.broker, slot.strategy.as_mut())?;
            if rec.kill_switch.is_engaged()
                || active != requested
                || active == "paused"
                || !matches!(name, "control" | "meta")
                || (name == "meta" && !meta)
            {
                slot.cancel_entries(l)?;
            }
            slot.risk.on_utc_date(today, slot.equity(m, fx));
            slot.save(l)?;
            slots.push(slot);
        }
        pairs.push(Pair {
            settled_before_restart,
            name,
            slots,
            final_mark: false,
            enabled: name == "control" || (name == "meta" && meta),
        });
    }
    tx.commit().map_err(db)?;
    Ok((pairs, rec.kill_switch))
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration;

    fn quoted_at(cfg: &DaemonConfig, timestamp: UtcTimestamp) -> Market {
        let mut market = Market::default();
        market
            .observe(
                &MarketEvent::Tick {
                    symbol: cfg.symbols[0].clone(),
                    timestamp,
                    bid: 99.into(),
                    ask: 101.into(),
                    last: 100.into(),
                },
                false,
            )
            .unwrap();
        market
    }

    #[test]
    fn suspension_cannot_turn_an_observed_prefix_into_a_complete_day() {
        let midnight = "2026-12-15T00:00:00Z".parse::<UtcTimestamp>().unwrap();
        let max_age = DailyControlsConfig::default().stale_feed_halt_seconds;
        let gap = Duration::seconds(max_age);
        let cfg = DaemonConfig::default();
        // The two pieces each fit within the bound. The unsplit interval does not.
        let last = midnight - gap + Duration::seconds(1);
        let market = quoted_at(&cfg, last);
        for resume in [
            midnight + Duration::seconds(2),
            midnight + Duration::days(2),
        ] {
            let observed = last - (midnight - Duration::days(1));
            let mut stats = Coverage {
                active: observed,
                ..Default::default()
            };
            let (prior, current) = Coverage::sample(last, resume, true, &cfg, &market, max_age);
            stats.accrue(prior, true);
            assert_eq!(stats.active, observed);
            assert_eq!(current.active, Duration::zero());
        }
    }

    #[test]
    fn continuity_uses_the_quote_freshness_boundary_without_rounding() {
        let start = "2026-12-15T01:00:00Z".parse::<UtcTimestamp>().unwrap();
        let max_age = DailyControlsConfig::default().stale_feed_halt_seconds;
        let cfg = DaemonConfig::default();
        let market = quoted_at(&cfg, start);
        let sample = |end| Coverage::sample(start, end, false, &cfg, &market, max_age).1;
        let limit = Duration::seconds(max_age);
        assert_eq!(sample(start + limit).active, limit);
        assert_eq!(sample(start + limit).stale, Duration::zero());
        assert_eq!(
            sample(start + limit + Duration::nanoseconds(1)).active,
            Duration::zero()
        );
        assert_eq!(
            sample(start - Duration::nanoseconds(1)).active,
            Duration::zero()
        );
    }

    #[test]
    fn midnight_preserves_fractional_seconds_and_disabled_time_is_excluded() {
        let midnight = "2026-12-15T00:00:00Z".parse::<UtcTimestamp>().unwrap();
        let max_age = DailyControlsConfig::default().stale_feed_halt_seconds;
        let cfg = DaemonConfig::default();
        let market = quoted_at(&cfg, midnight - Duration::seconds(max_age));
        let last = midnight - Duration::milliseconds(800);
        let now = midnight + Duration::milliseconds(200);
        let (prior, current) = Coverage::sample(last, now, true, &cfg, &market, max_age);
        let mut stats = Coverage {
            active: Duration::days(1) - Duration::milliseconds(800),
            ..Default::default()
        };
        stats.accrue(prior, true);
        assert_eq!(stats.active, Duration::days(1));
        assert_eq!(stats.stale, Duration::zero());
        let mut shadow = Coverage::default();
        shadow.accrue(prior, false);
        shadow.accrue(current, true);
        assert_eq!(shadow.active, Duration::milliseconds(200));
        assert_eq!(shadow.stale, Duration::milliseconds(200));
    }

    #[test]
    fn model_requires_a_fresh_response_to_inherit_an_earlier_layer() {
        let now = Utc::now();
        let expiry = now + chrono::Duration::seconds(55);
        let mut record = AgentDecisionRecord::default();
        for cohort in ["regime", "news", "macro", "local_model"] {
            record
                .recommendations
                .push(crate::agent_brain::ShadowRecommendation {
                    cohort: cohort.into(),
                    slot_a: "a".into(),
                    slot_b: "b".into(),
                    enabled: cohort == "regime",
                    decided_at_utc: now,
                    expires_at_utc: expiry,
                    reason: String::new(),
                    provenance: vec![],
                });
        }
        assert_eq!(targets(&record, "news", now), ["a", "b"]);
        assert_eq!(targets(&record, "local_model", now), ["paused", "paused"]);
        record.local_model.mode = "local".into();
        record.local_model.completed_at_utc = Some(now);
        record.local_model.expires_at_utc = Some(now + chrono::Duration::seconds(20));
        assert_eq!(targets(&record, "local_model", now), ["a", "b"]);
        assert_eq!(
            targets(&record, "local_model", now + chrono::Duration::seconds(21)),
            ["paused", "paused"]
        );
    }
}

#[cfg(test)]
mod b05_recovery {
    use super::*;
    use crate::adapter::mock::FixtureMockAdapter;
    use crate::broker::{OrderStatus, OrderType, TimeInForce};
    use crate::paper_broker::VenueFeeSchedule;
    use crate::risk::RiskLimits;
    use crate::strategy::SymbolTradeState;

    const SHADOW: &str = STRATEGY_A_SHADOW_ACCOUNT;
    const SYMBOL: &str = "BTC/GBP";
    const OWNER: &str = "trend_breakout";

    fn fixture(at: UtcTimestamp, protective: bool) -> PaperLedger {
        let ledger = PaperLedger::open_in_memory().unwrap();
        prepare(&ledger).unwrap();
        let mut audit = MemoryAuditLog::new();
        ledger
            .record_kill_switch(
                &KillSwitch::clear("synthetic restart").unwrap(),
                "fixture",
                &mut audit,
            )
            .unwrap();
        ledger.ensure_account(SHADOW, Decimal::from(1000)).unwrap();
        ledger.set_account_strategy("strategy_a", OWNER).unwrap();
        ledger
            .conn
            .execute(
                "INSERT INTO execution_checkpoint VALUES (?1, ?2, 0, 0, '{}')",
                params![SHADOW, OWNER],
            )
            .unwrap();

        if protective {
            ledger.conn.execute(
                "INSERT INTO paper_positions (account_id,symbol,quantity,avg_entry_price,updated_at_utc)
                 VALUES (?1,?2,'1','100',?3)",
                params![SHADOW, SYMBOL, at.to_rfc3339()],
            ).unwrap();
        }
        for side in if protective {
            &["sell", "buy"][..]
        } else {
            &["buy"][..]
        } {
            ledger
                .record_order_accepted_full(
                    &format!("signal-{side}"),
                    side,
                    &format!("client-{side}"),
                    SHADOW,
                    SYMBOL,
                    side,
                    OrderType::Limit,
                    TimeInForce::Gtc,
                    Decimal::ONE,
                    Some(Decimal::from(if *side == "buy" { 90 } else { 110 })),
                    false,
                    at,
                    &mut audit,
                )
                .unwrap();
        }
        ledger
            .save_strategy_state(
                SHADOW,
                SYMBOL,
                &SymbolTradeState {
                    pending_entry: true,
                    pending_exit: protective,
                    ..Default::default()
                },
            )
            .unwrap();
        ledger
    }

    // The mode bit reaches recovery before any client construction. Only
    // instrument metadata is requested from the inert fixture adapter.
    fn restart(ledger: &PaperLedger, meta: bool) -> Result<(Vec<Pair>, KillSwitch), String> {
        restart_with_market(ledger, meta, &mut Market::default())
    }

    fn restart_with_market(
        ledger: &PaperLedger,
        meta: bool,
        market: &mut Market,
    ) -> Result<(Vec<Pair>, KillSwitch), String> {
        let cfg = DaemonConfig {
            symbols: vec![Symbol::parse(SYMBOL).unwrap()],
            ..Default::default()
        };
        recover_pairs(
            &cfg,
            ledger,
            &FixtureMockAdapter::new(),
            &GbpFxRates::default(),
            &VenueFeeSchedule::default(),
            RiskLimits::scaffold_defaults(),
            DailyControlsConfig::default(),
            market,
            Decimal::from(1000),
            meta,
        )
    }

    #[test]
    fn recovery_keeps_a_price_cutoff_separate_from_current_valuation() {
        let at = Utc::now() - chrono::Duration::minutes(1);
        let later = at + chrono::Duration::microseconds(1);
        let symbol = Symbol::parse(SYMBOL).unwrap();
        let ledger = fixture(at, true);
        let mut market = Market::default();
        let (pairs, _) = restart_with_market(&ledger, true, &mut market).unwrap();
        assert!(pairs[0].settled_before_restart.is_empty());
        assert_eq!(
            market.recorded_at, None,
            "a prior shadow fill cannot advance the whole tape"
        );
        assert_eq!(pairs[1].settled_before_restart.get(SYMBOL), Some(&at));
        // A legacy fill is evidence that its print was already consumed.
        assert!(market.replayed_price(&symbol, at));
        assert!(!market.replayed_price(&symbol, later));
        assert!(!market.replayed_price(&Symbol::parse("ETH/GBP").unwrap(), at));
        let tick = MarketEvent::Tick {
            symbol: symbol.clone(),
            timestamp: later,
            bid: Decimal::from(100),
            ask: Decimal::from(102),
            last: Decimal::from(101),
        };
        market.observe(&tick, false).unwrap();
        assert!(market.fresh_mark(&symbol, later, 1));
        save_marks(&ledger, &market).unwrap();

        let mut restored = Market::default();
        restart_with_market(&ledger, true, &mut restored).unwrap();
        assert!(restored.replayed_price(&symbol, later));
        assert_eq!(restored.recorded_at, Some(later));
        assert_eq!(restored.prices[SYMBOL], Decimal::from(101));
        assert!(!restored.fresh_mark(&symbol, later, 1));
    }

    #[test]
    fn brief_stale_time_survives_flush_and_restart_without_counting_twice() {
        let now = Utc::now();
        let ledger = fixture(now, false);
        let (mut pairs, _) = restart(&ledger, true).unwrap();
        pairs[0].slots[0].coverage = Coverage {
            active: chrono::Duration::seconds(42),
            stale: chrono::Duration::milliseconds(1),
        };
        // The position was closed after an unverified open. Current cash alone
        // cannot establish opening freshness when restoring a checkpoint.
        pairs[0].slots[0].opening_marks_fresh = false;
        for elapsed in [42, 43] {
            flush_day_stats(
                &ledger,
                None,
                &[&pairs[0].slots[0]],
                &Market::default(),
                &DaemonConfig::default().symbols,
                &GbpFxRates::default(),
                now.date_naive(),
                Decimal::from(1000),
            )
            .unwrap();
            (pairs, _) = restart(&ledger, true).unwrap();
            assert!(!pairs[0].slots[0].opening_marks_fresh);
            let saved = &mut pairs[0].slots[0].coverage;
            assert_eq!(saved.active, chrono::Duration::seconds(elapsed));
            assert_eq!(saved.stale, chrono::Duration::seconds(1));
            saved.active += chrono::Duration::seconds(1);
        }
    }

    #[test]
    fn current_cash_cannot_verify_a_legacy_opening_mark_after_restart() {
        let now = Utc::now();
        let ledger = fixture(now, false);
        let (pairs, _) = restart(&ledger, true).unwrap();
        let control = &pairs[0].slots[0];
        assert!(control.opening_marks_fresh);
        flush_day_stats(
            &ledger,
            None,
            &[control],
            &Market::default(),
            &DaemonConfig::default().symbols,
            &GbpFxRates::default(),
            now.date_naive(),
            Decimal::from(1000),
        )
        .unwrap();
        // A strategy could have carried an unpriced position overnight and
        // already sold it. The old record cannot distinguish that from cash.
        ledger.conn.execute(
            "UPDATE daily_stats SET accounting_json=json_remove(accounting_json,'$.marks') WHERE account_id=?",
            [control.id],
        ).unwrap();
        let (restored, _) = restart(&ledger, true).unwrap();
        assert!(!restored[0].slots[0].opening_marks_fresh);
    }

    fn flags(states: Vec<(Symbol, SymbolTradeState)>) -> (bool, bool) {
        let (_, state) = states
            .into_iter()
            .find(|(s, _)| s.as_str() == SYMBOL)
            .unwrap();
        (state.pending_entry, state.pending_exit)
    }

    fn persisted(ledger: &PaperLedger, buy_open: bool, protective: bool, pending_exit: bool) {
        let mut expected = vec![(
            "buy".to_owned(),
            "buy".to_owned(),
            if buy_open { "open" } else { "cancelled" }.to_owned(),
        )];
        if protective {
            expected.push(("sell".to_owned(), "sell".to_owned(), "open".to_owned()));
        }
        for sql in [
            "SELECT order_id,side,status FROM orders ORDER BY order_id",
            "SELECT order_id,side,status FROM paper_open_orders ORDER BY order_id",
        ] {
            let mut stmt = ledger.conn.prepare(sql).unwrap();
            let rows: Vec<(String, String, String)> = stmt
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap();
            assert_eq!(rows, expected, "{sql}");
        }
        assert_eq!(
            flags(ledger.load_strategy_states(SHADOW).unwrap()),
            (buy_open, pending_exit)
        );
        if protective {
            let position: (String, String) = ledger.conn.query_row(
                "SELECT quantity,avg_entry_price FROM paper_positions WHERE account_id=?1 AND symbol=?2",
                params![SHADOW, SYMBOL], |r| Ok((r.get(0)?, r.get(1)?)),
            ).unwrap();
            assert_eq!(position, ("1".to_owned(), "100".to_owned()));
        }
    }

    fn compare_modes(protective: bool) {
        // Use the same fresh timestamp in both databases. Normal expiry stays enabled.
        let at = Utc::now();
        for meta in [true, false] {
            let ledger = fixture(at, protective);
            persisted(&ledger, true, protective, protective);
            let (pairs, kill) = restart(&ledger, meta).unwrap();
            assert!(!kill.is_engaged());
            let pair = pairs.iter().find(|p| p.name == "meta").unwrap();
            assert_eq!(pair.enabled, meta);
            let slot = pair.slots.iter().find(|s| s.id == SHADOW).unwrap();
            assert!(!slot.local.is_engaged());
            assert_eq!(slot.active, OWNER);
            assert_eq!(slot.requested, OWNER);
            assert_eq!(slot.strategy.id(), "strategy_a_trend_breakout");
            assert_eq!(
                crate::strategy::library::normalize_strategy_id(slot.strategy.id()),
                Some(OWNER)
            );
            // Rehydrating a protective Sell cancels the matching Buy before mode handling.
            let retained_buy = meta && !protective;
            let retained_sell = protective;
            let open = slot.broker.open_orders().unwrap();
            assert_eq!(open.len(), if protective { 1 } else { usize::from(meta) });
            for (id, side, retained) in [
                ("buy", Side::Buy, retained_buy),
                ("sell", Side::Sell, retained_sell),
            ] {
                let order = open.iter().find(|o| o.broker_order_id == id);
                assert_eq!(order.is_some(), retained, "{id}, meta={meta}");
                if let Some(order) = order {
                    assert_eq!(order.side, side);
                    assert_eq!(order.symbol, SYMBOL);
                    assert_eq!(order.status, OrderStatus::Open);
                }
            }
            assert_eq!(
                slot.broker.position_qty(SYMBOL),
                if protective {
                    Decimal::ONE
                } else {
                    Decimal::ZERO
                }
            );
            assert_eq!(
                flags(slot.strategy.symbol_states()),
                (retained_buy, retained_sell)
            );
            persisted(&ledger, retained_buy, protective, retained_sell);
        }
    }

    #[test]
    fn fresh_shadow_buy_survives_only_in_meta_mode() {
        compare_modes(false);
    }

    #[test]
    fn protective_sell_and_position_survive_both_modes() {
        compare_modes(true);
    }

    #[test]
    fn late_checkpoint_failure_rolls_back_orders_and_pending_flags() {
        let ledger = fixture(Utc::now(), true);
        // A stale exit flag makes both flag changes visible inside the transaction.
        ledger
            .conn
            .execute(
                "UPDATE strategy_state SET pending_exit=0 WHERE account_id=?1 AND symbol=?2",
                params![SHADOW, SYMBOL],
            )
            .unwrap();
        persisted(&ledger, true, true, false);
        // Abort the last slot's checkpoint only after observing the shadow
        // cancellation and reconstructed flags in the same transaction.
        ledger
            .conn
            .execute_batch(
                "CREATE TEMP TRIGGER fail_last_checkpoint BEFORE INSERT ON execution_checkpoint
             WHEN NEW.account_id='local_model_b'
              AND (SELECT status FROM orders WHERE order_id='buy')='cancelled'
              AND (SELECT status FROM paper_open_orders WHERE order_id='buy')='cancelled'
              AND (SELECT status FROM orders WHERE order_id='sell')='open'
              AND (SELECT status FROM paper_open_orders WHERE order_id='sell')='open'
              AND EXISTS (SELECT 1 FROM strategy_state WHERE account_id='strategy_a_shadow'
                          AND symbol='BTC/GBP' AND pending_entry=0 AND pending_exit=1)
             BEGIN SELECT RAISE(ABORT, 'b05 late checkpoint failure'); END;",
            )
            .unwrap();
        let Err(error) = restart(&ledger, false) else {
            panic!("recovery committed despite the late failure fixture");
        };
        assert!(error.contains("b05 late checkpoint failure"), "{error}");
        assert!(ledger.conn.is_autocommit());
        // Err returns no slots. Only database rollback is observable here.
        persisted(&ledger, true, true, false);
    }
}

#[cfg(test)]
mod held_valuation;
