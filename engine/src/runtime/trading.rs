//! Execution-side state transitions. Never wait on a model inside a transaction.
use super::*;
use crate::agent_client::MetaFilterEvaluation;
use crate::domain::UtcTimestamp;
use crate::paper_broker::VenueFeeSchedule;
use crate::session::Bar;
use tokio::task::JoinSet;

pub(super) struct Pending {
    slot: usize,
    trace_id: String,
    generation: u64,
    submitted: Instant,
    intent: Intent,
    snapshot: FeatureSnapshotV1,
    usage: Option<crate::agent_client::TokenUsage>,
    result: Result<MetaFilterEvaluation, String>,
}

pub(super) struct Execution<'a> {
    pub journal: Option<&'a evidence::Session>,
    pub trace_id: &'a str,
    pub l: &'a PaperLedger,
    pub m: &'a Market,
    pub fx: &'a GbpFxRates,
    pub fees: &'a VenueFeeSchedule,
    pub allowlist: &'a Allowlist,
    pub kill: &'a KillSwitch,
    pub audit: &'a mut MemoryAuditLog,
}

impl Execution<'_> {
    fn entries_suspended(&self) -> bool {
        self.journal.is_some_and(evidence::Session::failed)
    }
    fn order(
        &mut self,
        slot: &mut Slot,
        intent: &Intent,
        price: Decimal,
        gross: Decimal,
        feature: Option<&EntryFeatureRecord>,
    ) -> Result<bool, String> {
        if intent.kind == IntentKind::EnterLong && self.entries_suspended() {
            slot.strategy.on_reject(&intent.symbol, intent.kind);
            self.l
                .record_intent_rejection(
                    slot.id,
                    intent,
                    "journal_fault",
                    "decision journal unavailable",
                )
                .map_err(db)?;
            return Ok(false);
        }
        let ks = if self.kill.is_engaged() {
            self.kill
        } else {
            &slot.local
        };
        submit_intent_to_paper(
            intent,
            slot.id,
            slot.strategy.as_mut(),
            self.allowlist,
            ks,
            &mut slot.risk,
            &slot.broker,
            self.l,
            self.audit,
            self.fx,
            self.fees.round_trip_cost_bps(),
            gross,
            price,
            self.trace_id,
            feature,
        )
    }

    pub fn flatten(
        &mut self,
        slot: &mut Slot,
        symbols: &[Symbol],
        now: UtcTimestamp,
    ) -> Result<(), String> {
        let ks = if self.kill.is_engaged() {
            self.kill
        } else {
            &slot.local
        };
        if !ks.is_engaged() {
            return Ok(());
        }
        let needs = slot
            .broker
            .open_orders()
            .map_err(db)?
            .iter()
            .any(|o| o.side == crate::signal::Side::Buy)
            || symbols.iter().any(|s| {
                slot.broker.position_qty(s.as_str()) > Decimal::ZERO
                    && !slot.strategy.has_pending_exit(s)
            });
        if !needs {
            return Ok(());
        }
        let n = try_flatten(
            slot.id,
            symbols,
            self.allowlist,
            ks,
            &mut slot.risk,
            &slot.broker,
            slot.strategy.as_mut(),
            self.l,
            self.audit,
            now,
            self.fx,
            self.fees.round_trip_cost_bps(),
        )?;
        tracing::warn!(
            account = slot.id,
            submitted = n,
            "flatten requested, awaiting confirmed fills"
        );
        Ok(())
    }

    pub fn protective(
        &mut self,
        slot: &mut Slot,
        ev: &MarketEvent,
        decision_time: UtcTimestamp,
    ) -> Result<(), String> {
        if let Some((sym, at, px)) = crate::session::tick(ev) {
            if !self.m.current_price(sym, at) {
                return Ok(());
            }
            let qty = slot.broker.position_qty(sym.as_str());
            if let Some(intent) = slot.strategy.on_tick(sym, px, qty, decision_time.max(at)) {
                self.order(slot, &intent, px, Decimal::ZERO, None)?;
            }
        }
        Ok(())
    }

    fn feature(
        &self,
        snapshot: FeatureSnapshotV1,
        meta_filter_json: Option<String>,
        intent: &Intent,
    ) -> Result<EntryFeatureRecord, String> {
        Ok(EntryFeatureRecord {
            feature_id: uuid::Uuid::new_v4().to_string(),
            feature_schema_version: 1,
            feature_snapshot_json: PersistedFeatureSnapshotV1::new(
                snapshot,
                self.fees.fee_tier_text(),
            )
            .to_json_string()
            .map_err(db)?,
            meta_filter_json,
            recorded_at_utc: intent.candle_close_utc,
        })
    }

    pub fn bar(
        &mut self,
        decision_time: UtcTimestamp,
        pairs: &mut [Pair],
        bar: &Bar,
        spool: Option<&SpoolQueue>,
        client: Option<&Arc<OpenAiMetaFilterClient>>,
        jobs: &mut JoinSet<Pending>,
    ) -> Result<(), String> {
        let candle = &bar.candle;
        let sym = &candle.symbol;
        let indicators = feature_indicators_map(&self.m.bars[&(sym.clone(), candle.interval)]);
        let shadow_generations = [pairs[1].slots[0].generation, pairs[1].slots[1].generation];
        for pair in pairs {
            if !pair.report() {
                continue;
            }
            for (i, &generation) in shadow_generations.iter().enumerate() {
                let gross = pair.gross(self.m, self.fx);
                let brokers = [pair.slots[0].broker.clone(), pair.slots[1].broker.clone()];
                let slot = &mut pair.slots[i];
                let equity = slot.equity(self.m, self.fx);
                let pos = slot.broker.position_qty(sym.as_str());
                if bar.gap {
                    slot.strategy.reset_history(sym, candle.interval);
                }
                let candidate = slot
                    .strategy
                    .evaluate_close(candle, bar.regime, pos, equity);
                if pair.name == "control" {
                    if let Some(journal) = self.journal {
                        journal.record(
                            self.l,
                            evidence::Evaluation::control(
                                slot,
                                &candidate,
                                self.fees.round_trip_cost_bps(),
                            ),
                        )?;
                    }
                }
                if let Ok(mut intent) = candidate {
                    // Creation and risk use receipt time. Evidence keeps the original bar close.
                    intent.candle_close_utc = decision_time;
                    if intent.kind != IntentKind::EnterLong {
                        self.order(slot, &intent, candle.close, gross, None)?;
                    } else if pair.name == "meta" || slot.active != slot.requested || !pair.enabled
                    {
                        slot.strategy.on_reject(sym, intent.kind);
                    } else {
                        intent.intent_id = format!("{}-{}", slot.id, intent.intent_id);
                        if let Some(spread) = bar.spread.filter(|_| {
                            self.m.fresh(
                                sym,
                                decision_time,
                                slot.risk.controls.stale_feed_halt_seconds,
                            ) && slot.broker.entry_depth_ready(sym, decision_time)
                                && bar.regime.allows_new_entries()
                        }) {
                            let snapshot = FeatureSnapshotV1 {
                                feature_schema_version: 1,
                                symbol: sym.to_string(),
                                regime: bar.regime,
                                strategy_id: slot.strategy.id().into(),
                                candle_close_utc: candle.close_time.to_rfc3339(),
                                spread_bps: decimal_text(spread),
                                expected_move_bps: intent.expected_move_bps,
                                round_trip_cost_bps: self.fees.round_trip_cost_bps(),
                                day_pnl_bps: day_pnl_bps_from_open(
                                    equity,
                                    slot.risk.day_open_equity_gbp,
                                ),
                                open_positions: self
                                    .m
                                    .prices
                                    .keys()
                                    .filter(|s| slot.broker.position_qty(s) > Decimal::ZERO)
                                    .count(),
                                indicators: indicators.clone(),
                            };
                            if !cap_entry(
                                &[&brokers[0], &brokers[1]],
                                &self.m.prices,
                                self.fx,
                                &slot.risk.limits,
                                &mut intent,
                                candle.close,
                            ) {
                                slot.strategy.on_reject(sym, intent.kind);
                                self.l
                                    .record_intent_rejection(
                                        slot.id,
                                        &intent,
                                        "risk_or_kill_switch",
                                        "shared base asset position limit",
                                    )
                                    .map_err(db)?;
                                slot.save(self.l)?;
                                continue;
                            }
                            let feature = self.feature(snapshot.clone(), None, &intent)?;
                            let accepted =
                                self.order(slot, &intent, candle.close, gross, Some(&feature))?;
                            if pair.name == "control" && !self.entries_suspended() {
                                if let Some(queue) = spool {
                                    if let Err(err) = queue.enqueue(&SignalDocumentV1::from_intent(
                                        &intent,
                                        slot.strategy.id(),
                                        None,
                                    )) {
                                        tracing::warn!(%err,"paper signal spool unavailable");
                                    }
                                }
                                if let Some(client) = client.filter(|_| accepted) {
                                    intent.intent_id = format!(
                                        "{}-{}",
                                        shadow_account_for(slot.id),
                                        intent.intent_id
                                    );
                                    if jobs.len() >= 8 {
                                        self.l
                                            .record_intent_rejection(
                                                shadow_account_for(slot.id),
                                                &intent,
                                                "meta_filter_veto",
                                                "queue full",
                                            )
                                            .map_err(db)?;
                                    } else {
                                        let client = client.clone();

                                        let trace_id = self.trace_id.to_owned();
                                        let submitted = Instant::now();
                                        jobs.spawn(async move {
                                            let (usage, result) =
                                                client.metered_request(&snapshot).await;
                                            Pending {
                                                usage,
                                                slot: i,
                                                trace_id,
                                                generation,
                                                submitted,
                                                intent,
                                                snapshot,
                                                result,
                                            }
                                        });
                                    }
                                }
                            }
                        } else {
                            slot.strategy.on_reject(sym, intent.kind);
                            self.l
                                .record_intent_rejection(
                                    slot.id,
                                    &intent,
                                    "stale_or_illiquid",
                                    "no fresh executable quote or eligible regime",
                                )
                                .map_err(db)?;
                        }
                    }
                }
                slot.save(self.l)?;
            }
        }
        Ok(())
    }

    pub fn resolve(
        &mut self,
        pair: &mut Pair,
        mut job: Pending,
        agent: &AgentConfig,
        unit_cost: Decimal,
        day: chrono::NaiveDate,
        at: UtcTimestamp,
    ) -> Result<(), String> {
        job.record_cost(self.l, agent, unit_cost, day)?;
        let gross = pair.gross(self.m, self.fx);
        let brokers = [pair.slots[0].broker.clone(), pair.slots[1].broker.clone()];
        let slot = &mut pair.slots[job.slot];
        let intent = &mut job.intent;
        let symbol = intent.symbol.clone();
        let sym = &symbol;
        let result = match job.result {
            Ok(eval) => {
                let qty = filtered_quantity(intent.quantity, &eval.response);
                match qty {
                    Ok(Some(q))
                        if slot.generation == job.generation
                            && slot.requested == slot.active
                            && intent.candle_close_utc.date_naive() == day
                            && slot.broker.position_qty(sym.as_str()).is_zero()
                            && slot
                                .broker
                                .open_orders()
                                .map_err(db)?
                                .iter()
                                .all(|o| o.symbol != sym.as_str())
                            && job.submitted.elapsed()
                                <= Duration::from_millis(agent.timeout_ms)
                            && at >= intent.candle_close_utc
                            && at - intent.candle_close_utc < chrono::Duration::minutes(2)
                            && slot.broker.entry_depth_ready(sym, at)
                            && self.m.fresh(
                                sym,
                                at,
                                slot.risk.controls.stale_feed_halt_seconds,
                            ) =>
                    {
                        intent.quantity = q;
                        let feature = self.feature(
                            job.snapshot,
                            Some(serde_json::to_string(&eval.response).map_err(db)?),
                            intent,
                        )?;
                        let price = *self
                            .m
                            .prices
                            .get(sym.as_str())
                            .ok_or("missing market price")?;
                        intent.candle_close_utc = at;
                        if !cap_entry(
                            &[&brokers[0], &brokers[1]],
                            &self.m.prices,
                            self.fx,
                            &slot.risk.limits,
                            intent,
                            price,
                        ) {
                            self.l
                                .record_intent_rejection(
                                    slot.id,
                                    intent,
                                    "risk_or_kill_switch",
                                    "shared base asset position limit",
                                )
                                .map_err(db)?;
                            return Ok(());
                        }
                        self.order(slot, intent, price, gross, Some(&feature))?;
                        return Ok(());
                    }
                    Ok(None) => "model veto",
                    _ => "expired, invalid or superseded response",
                }
            }
            Err(_) => {
                tracing::warn!(trace_id=%job.trace_id,"meta_filter failed");
                "model unavailable"
            }
        };
        self.l
            .record_intent_rejection(slot.id, intent, "meta_filter_veto", result)
            .map_err(db)?;
        Ok(())
    }
}
impl Pending {
    pub fn record_cost(
        &self,
        l: &PaperLedger,
        agent: &AgentConfig,
        unit_cost: Decimal,
        day: chrono::NaiveDate,
    ) -> Result<(), String> {
        if let Some(usage) = self.usage {
            l.record_api_cost(
                PAIRS[1].1[self.slot],
                day,
                &agent.api_cost_label,
                usage.prompt_tokens,
                usage.completion_tokens,
                estimate_api_cost_gbp(usage, unit_cost),
            )
            .map_err(db)?;
        }
        Ok(())
    }

    pub fn abandon(&self, l: &PaperLedger) -> Result<(), String> {
        l.record_intent_rejection(
            PAIRS[1].1[self.slot],
            &self.intent,
            "meta_filter_veto",
            "shutdown",
        )
        .map_err(db)
    }
}
