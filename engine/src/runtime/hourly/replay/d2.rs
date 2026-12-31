//! Synthetic paired replay. No model, spool, wall clock or persistent ledger.
use super::*;
use crate::indicators::{adx, atr, bollinger, donchian, rsi, z_score};
use crate::paper_broker::VenueFeeSchedule;
use crate::risk::RiskLimits;
use crate::strategy::range_mean_reversion::{RangeMeanReversionConfig, RangeMeanReversionStrategy};
use crate::strategy::trend_breakout::{TrendBreakoutConfig, TrendBreakoutStrategy};
use crate::strategy::SymbolTradeState;
use std::sync::Mutex;
use CandleInterval::{H4, M15};

const PLAN: [(i64, i64, bool); 4] = [
    (120, 600, false),
    (120, 600, true),
    (901, 1200, false),
    (901, 1200, true),
];

type Key = (Symbol, CandleInterval);
type History = BTreeMap<Key, Vec<ClosedCandle>>;
type States = BTreeMap<Symbol, SymbolTradeState>;

#[derive(Debug, Clone, PartialEq)]
enum Call {
    Warm(ClosedCandle),
    Reset(Key),
    Decide(ClosedCandle, Regime, Decimal, Decimal, Option<Intent>),
    Reject(Symbol, IntentKind),
}

#[derive(Debug, Clone, Default, PartialEq)]
struct Evidence {
    history: History,
    states: States,
    calls: Vec<Call>,
}

type Tape = Arc<Mutex<Evidence>>;
type Order = Arc<Mutex<Vec<(&'static str, &'static str)>>>;

// Keep the real concrete instance accessible up to the trait-object boundary.
// Debug is the only public view of its private indicator buffers. Check the
// complete map (including unrelated keys), independent of HashMap iteration.
// A format change must fail this test rather than silently lose observation.
struct Watch<S> {
    inner: S,
    tape: Tape,
    trend: bool,
    slot: &'static str,
    order: Order,
}

impl<S: Strategy + std::fmt::Debug> Watch<S> {
    fn check(&self, e: &Evidence) {
        let raw = format!("{:?}", self.inner);
        let field = if self.trend {
            "histories: {"
        } else {
            "closes: {"
        };
        let map = raw
            .split_once(field)
            .unwrap()
            .1
            .split_once("}, states:")
            .unwrap()
            .0;
        let mut size = 0;
        for (key, rows) in &e.history {
            let values = if self.trend {
                format!(
                    "{:?}",
                    rows.iter().map(ClosedCandle::as_bar).collect::<Vec<_>>()
                )
            } else {
                format!("{:?}", rows.iter().map(|c| c.close).collect::<Vec<_>>())
            };
            let entry = format!("{key:?}: {values}");
            assert!(map.contains(&entry), "missing {entry} in {map}");
            size += entry.len();
        }
        assert_eq!(map.len(), size + e.history.len().saturating_sub(1) * 2);
        assert_eq!(
            self.inner.symbol_states().into_iter().collect::<States>(),
            e.states
        );
    }

    fn record(&self, call: Call) {
        let method = match &call {
            Call::Warm(_) => "warm",
            Call::Reset(_) => "reset",
            Call::Decide(..) => "decide",
            Call::Reject(..) => "reject",
        };
        self.order.lock().unwrap().push((self.slot, method));
        let mut e = self.tape.lock().unwrap();
        match &call {
            Call::Warm(c) | Call::Decide(c, ..) => {
                if matches!(
                    (self.trend, c.interval),
                    (true, H1 | H4) | (false, M5 | M15)
                ) {
                    let key = (c.symbol.clone(), c.interval);
                    e.history.entry(key).or_default().push(c.clone());
                }
            }
            Call::Reset(key) => {
                e.history.remove(key);
            }
            Call::Reject(..) => {}
        }
        if matches!(call, Call::Decide(..) | Call::Reject(..)) {
            e.states = self.inner.symbol_states().into_iter().collect();
        }
        self.check(&e);
        e.calls.push(call);
    }
}

impl<S: Strategy + std::fmt::Debug> Strategy for Watch<S> {
    fn id(&self) -> &'static str {
        self.inner.id()
    }
    fn parameters_summary(&self) -> String {
        self.inner.parameters_summary()
    }
    fn symbol_states(&self) -> Vec<(Symbol, SymbolTradeState)> {
        self.inner.symbol_states()
    }
    fn trailing_stop(&self, s: &Symbol) -> Option<Decimal> {
        self.inner.trailing_stop(s)
    }
    fn warmup_candle(&mut self, c: &ClosedCandle) {
        self.check(&self.tape.lock().unwrap());
        self.inner.warmup_candle(c);
        self.record(Call::Warm(c.clone()));
    }
    fn reset_history(&mut self, s: &Symbol, iv: CandleInterval) {
        self.inner.reset_history(s, iv);
        self.record(Call::Reset((s.clone(), iv)));
    }
    fn on_closed_candle(
        &mut self,
        c: &ClosedCandle,
        regime: Regime,
        pos: Decimal,
        equity: Decimal,
    ) -> Option<Intent> {
        let result = self.inner.on_closed_candle(c, regime, pos, equity);
        self.record(Call::Decide(c.clone(), regime, pos, equity, result.clone()));
        result
    }
    fn on_reject(&mut self, s: &Symbol, kind: IntentKind) {
        assert_eq!(kind, IntentKind::EnterLong);
        assert!(self.tape.lock().unwrap().states[s].pending_entry);
        self.inner.on_reject(s, kind);
        self.record(Call::Reject(s.clone(), kind));
    }
    fn on_cancel(&mut self, _: &Symbol, _: IntentKind) {
        panic!("unexpected cancellation")
    }
}

fn candle(sym: &Symbol, iv: CandleInterval, end: UtcTimestamp, price: i64) -> ClosedCandle {
    ClosedCandle {
        symbol: sym.clone(),
        interval: iv,
        open_time: end - Delta::seconds(iv.seconds()),
        close_time: end,
        open: price.into(),
        high: price.into(),
        low: price.into(),
        close: price.into(),
        volume: 12.into(),
    }
}

fn symbols() -> [Symbol; 2] {
    ["BTC/GBP", "ETH/GBP"].map(|s| Symbol::parse(s).unwrap())
}

fn missing() -> ClosedCandle {
    let end = UtcTimestamp::from_timestamp(73 * 3600, 0).unwrap();
    let mut row = candle(&symbols()[0], H1, end, 111);
    row.open = 100.into();
    row.low = row.open;
    row
}

fn funding() -> Decimal {
    Decimal::from(1000)
}

struct World {
    market: Market,
    pairs: Vec<Pair>,
    tapes: Vec<Tape>,
    order: Order,
    ledger: PaperLedger,
    fx: GbpFxRates,
    fees: VenueFeeSchedule,
    allow: Allowlist,
    kill: KillSwitch,
    audit: MemoryAuditLog,
    clock: UtcTimestamp,
}

impl World {
    fn fresh() -> Self {
        let ledger = PaperLedger::open_in_memory().unwrap();
        prepare(&ledger).unwrap();
        let kill = ledger.latest_kill_switch().unwrap();
        assert!(kill.is_engaged());
        let mut audit = MemoryAuditLog::new();
        let clock = missing().open_time;
        let fx = GbpFxRates::new();
        let fees = VenueFeeSchedule::default();
        let mut market = Market::default();
        let [btc, eth] = symbols();
        // Trending, contiguous prehistory. The live rollup can break out
        // naturally if the H1 gap has been repaired.
        let mut seeds: Vec<_> = (0..48)
            .map(|n| candle(&btc, H1, clock - Delta::hours(47 - n), 52 + n))
            .collect();
        seeds.extend([
            candle(&eth, H1, clock, 31),
            candle(&btc, H4, clock, 95),
            candle(&eth, M5, clock, 32),
            candle(&btc, M15, clock, 97),
        ]);
        for c in &seeds {
            assert!(!market.seed(c.clone()).unwrap().gap);
        }
        let mut tapes = Vec::new();
        let order = Order::default();
        let mut pairs = Vec::new();
        for (p, (name, ids)) in PAIRS.into_iter().enumerate() {
            let budget = Arc::new(SharedOrderBudget::new());
            budget.seed(clock.date_naive(), 0);
            let mut slots = Vec::new();
            for (j, id) in ids.into_iter().enumerate() {
                ledger.ensure_account(id, funding()).unwrap();
                let mut risk = RiskManager::new(
                    RiskLimits::scaffold_defaults(),
                    DailyControlsConfig::default(),
                    clock.date_naive(),
                );
                risk.attach_shared_order_budget(budget.clone());
                let mut local = KillSwitch::engaged_by_default();
                risk.update_equity(funding(), &mut local, &mut audit, &clock.to_rfc3339());
                let broker = Arc::new(PaperFillBroker::new_for_account(
                    id,
                    "kraken",
                    funding(),
                    fees.clone(),
                ));
                broker.set_gbp_fx_rates(fx.clone());
                for sym in symbols() {
                    let adapter = crate::adapter::kraken::KrakenAdapter::default();
                    broker.register_instrument(adapter.default_instrument_meta(&sym).unwrap());
                }
                // Synthetic assignments also give nonreporting slots real
                // indicator histories. A final mark exercises disabled pairs.
                let tape = Tape::default();
                let mut strategy: Box<dyn Strategy> = if j == 0 {
                    Box::new(Watch {
                        inner: TrendBreakoutStrategy::new_with_fx(Default::default(), fx.clone()),
                        tape: tape.clone(),
                        trend: true,
                        slot: id,
                        order: order.clone(),
                    })
                } else {
                    Box::new(Watch {
                        inner: RangeMeanReversionStrategy::new_with_fx(
                            Default::default(),
                            fx.clone(),
                        ),
                        tape: tape.clone(),
                        trend: false,
                        slot: id,
                        order: order.clone(),
                    })
                };
                for c in &seeds {
                    strategy.warmup_candle(c);
                }
                tape.lock().unwrap().calls.clear();
                tapes.push(tape);
                let active = default_strategy_for_account(PAIRS[0].1[j]).to_owned();
                let slot = Slot {
                    coverage: Coverage::default(),
                    opening_marks_fresh: true,
                    id,
                    requested: active.clone(),
                    active,
                    broker,
                    strategy,
                    risk,
                    local,
                    generation: (2 * p + j) as u64,
                };
                slot.save(&ledger).unwrap();
                slots.push(slot);
            }
            pairs.push(Pair {
                settled_before_restart: Default::default(),
                name,
                slots,
                enabled: p < 2,
                final_mark: p == 2,
            });
        }
        order.lock().unwrap().clear();
        Self {
            market,
            pairs,
            tapes,
            ledger,
            fx,
            fees,
            kill,
            audit,
            clock,
            order,
            allow: Allowlist::example_liquid_crypto(),
        }
    }

    fn evidence(&self) -> Vec<Evidence> {
        self.tapes
            .iter()
            .map(|t| t.lock().unwrap().clone())
            .collect()
    }

    fn take_calls(&self) -> Vec<Vec<Call>> {
        self.tapes
            .iter()
            .map(|t| std::mem::take(&mut t.lock().unwrap().calls))
            .collect()
    }

    fn feed(&mut self, event: &MarketEvent) -> Vec<crate::session::Bar> {
        let previous = self.clock;
        let wall = previous + Delta::days(100);
        let at = advance_event_clock(Some(event), false, wall, &mut self.clock).unwrap();
        assert!(at >= previous && at == self.clock);
        let bars = self.market.observe(event, true).unwrap();
        for pair in &self.pairs {
            let mut used = Decimal::ZERO;
            for j in 0..2 {
                let peer = &pair.slots[1 - j].broker;
                assert!(pair.slots[j]
                    .broker
                    .on_portfolio_event(event, peer, &mut used, None)
                    .is_empty());
            }
        }
        bars
    }

    fn quote(&mut self, at: UtcTimestamp, px: i64) {
        for (symbol, price) in symbols().into_iter().zip([px, 32]) {
            let last = Decimal::from(price);
            let half = Decimal::new(1, 2);
            // Exercise the kill-switch gate with admissible depth on both paths.
            let level = |price| crate::BookLevel {
                price,
                quantity: Decimal::ONE,
            };
            let book = MarketEvent::BookSnapshot {
                symbol: symbol.clone(),
                timestamp: at,
                sequence: 0,
                bids: vec![level(last - half)],
                asks: vec![level(last + half)],
            };
            assert!(self.feed(&book).is_empty());
            let tick = MarketEvent::Tick {
                symbol,
                timestamp: at,
                bid: last - half,
                ask: last + half,
                last,
            };
            assert!(self.feed(&tick).is_empty());
        }
    }

    fn apply_row(&mut self, row: &ClosedCandle) {
        let mut strategies: Vec<&mut (dyn Strategy + 'static)> = self
            .pairs
            .iter_mut()
            .flat_map(|pair| &mut pair.slots)
            .map(|slot| slot.strategy.as_mut())
            .collect();
        apply(
            &mut self.market,
            &row.symbol,
            vec![row.clone()],
            self.clock,
            MAX_AGE,
            &mut strategies,
        );
    }
}

#[derive(Debug, Clone, PartialEq)]
struct Marks {
    prices: HashMap<String, Decimal>,
    quotes: HashMap<String, (Decimal, Decimal)>,
    spreads: HashMap<Symbol, Decimal>,
    fresh_now: [bool; 2],
    disconnected: bool,
}

#[derive(Debug, Clone, PartialEq)]
struct Account {
    pair: &'static str,
    slot: &'static str,
    generation: u64,
    shadow_generation: u64,
    enabled: bool,
    final_mark: bool,
    reporting: bool,
    active: String,
    requested: String,
    strategy: &'static str,
    parameters: String,
    local: KillSwitch,
    risk: String,
    coverage: (Delta, Delta),
    cash: Decimal,
    positions: [Decimal; 2],
    gross: Decimal,
    equity: Decimal,
    net_gbp: Decimal,
    drawdown_bps: i64,
}

#[derive(Debug, PartialEq)]
struct Snapshot {
    clock: UtcTimestamp,
    marks: Marks,
    history: HashMap<Key, Vec<ClosedCandle>>,
    bars: HashMap<Key, Vec<crate::indicators::OhlcBar>>,
    routers: BTreeMap<Key, String>,
    evidence: Vec<Evidence>,
    accounts: Vec<Account>,
    ledger: crate::ledger::RecoveredState,
    audit: MemoryAuditLog,
    kill: KillSwitch,
    fx: GbpFxRates,
    fees: VenueFeeSchedule,
    allow: Allowlist,
}

impl World {
    fn marks(&self) -> Marks {
        Marks {
            prices: self.market.prices.clone(),
            quotes: self.market.quotes.clone(),
            spreads: self.market.spreads.clone(),
            fresh_now: symbols().map(|s| self.market.fresh(&s, self.clock, 0)),
            disconnected: self.market.disconnected,
        }
    }

    fn accounts(&self) -> Vec<Account> {
        let mut out = Vec::new();
        for (p, pair) in self.pairs.iter().enumerate() {
            let reporting = pair.report();
            assert_eq!(reporting, p < 3);
            for (j, slot) in pair.slots.iter().enumerate() {
                assert_eq!(slot.id, PAIRS[p].1[j]);
                let b = &slot.broker;
                let equity = slot.equity(&self.market, &self.fx);
                let positions = symbols().map(|s| b.position_qty(s.as_str()));
                let gross = pair.gross(&self.market, &self.fx);
                assert!(b.open_orders().unwrap().is_empty() && b.fills().is_empty());
                assert_eq!(positions, [Decimal::ZERO; 2]);
                assert_eq!(gross, Decimal::ZERO);
                assert_eq!(equity, funding());
                assert_eq!(slot.risk.max_intraday_drawdown_bps, 0);
                // No open inventory needs a missing mark. With no fills there
                // are no fees or realized spread/slippage to subtract from NAV.
                out.push(Account {
                    pair: pair.name,
                    slot: slot.id,
                    generation: slot.generation,
                    shadow_generation: self.pairs[1].slots[j].generation,
                    enabled: pair.enabled,
                    final_mark: pair.final_mark,
                    reporting,
                    active: slot.active.clone(),
                    requested: slot.requested.clone(),
                    strategy: slot.strategy.id(),
                    parameters: slot.strategy.parameters_summary(),
                    local: slot.local.clone(),
                    risk: format!("{:?}", slot.risk),
                    coverage: (slot.coverage.active, slot.coverage.stale),
                    cash: b.quote_cash(),
                    positions,
                    gross,
                    equity,
                    net_gbp: equity - funding(),
                    drawdown_bps: slot.risk.max_intraday_drawdown_bps,
                });
            }
        }
        assert_eq!(out.len(), 12);
        out
    }

    fn snapshot(&self) -> Snapshot {
        assert!(self.order.lock().unwrap().is_empty());
        let ledger = self.ledger.recover().unwrap();
        assert!(ledger.open_orders.is_empty() && ledger.positions.is_empty());
        assert_eq!(ledger.fill_count, 0);
        assert_eq!(ledger.accounts.len(), 12);
        assert!(ledger.accounts.iter().all(|(_, cash)| *cash == funding()));
        Snapshot {
            clock: self.clock,
            marks: self.marks(),
            history: self.market.history.clone(),
            bars: self.market.bars.clone(),
            routers: self
                .market
                .routers
                .iter()
                .map(|(k, v)| (k.clone(), format!("{v:?}")))
                .collect(),
            evidence: self.evidence(),
            accounts: self.accounts(),
            ledger,
            audit: self.audit.clone(),
            kill: self.kill.clone(),
            fx: self.fx.clone(),
            fees: self.fees.clone(),
            allow: self.allow.clone(),
        }
    }

    fn recover_once(&mut self, row: &ClosedCandle) {
        let mut expected = self.snapshot();
        let key = (row.symbol.clone(), H1);
        expected.history.get_mut(&key).unwrap().push(row.clone());
        expected.bars.get_mut(&key).unwrap().push(row.as_bar());
        for e in expected.evidence.iter_mut().step_by(2) {
            e.history.get_mut(&key).unwrap().push(row.clone());
        }
        self.apply_row(row);
        let dispatch: Vec<_> = PAIRS
            .into_iter()
            .flat_map(|(_, ids)| ids.map(|id| (id, "warm")))
            .collect();
        assert_eq!(std::mem::take(&mut *self.order.lock().unwrap()), dispatch);
        assert_eq!(self.take_calls(), vec![vec![Call::Warm(row.clone())]; 12]);
        assert_eq!(self.snapshot(), expected);
        self.apply_row(row);
        assert_eq!(self.snapshot(), expected, "duplicate recovery");
    }
}

// Indicator availability at evaluation, calculated from checked buffers.
// None means the instance ignores this interval or did not report.
fn ready(e: &Evidence, c: &ClosedCandle) -> Option<bool> {
    let rows = e.history.get(&(c.symbol.clone(), c.interval))?;
    Some(if c.interval == H1 {
        let cfg = TrendBreakoutConfig::default();
        let bars: Vec<_> = rows.iter().map(ClosedCandle::as_bar).collect();
        let prior = &bars[..bars.len() - 1];
        atr(&bars, cfg.atr_period).is_some()
            && adx(&bars, cfg.adx_period).is_some()
            && (donchian(prior, cfg.fast_lookback).is_some()
                || donchian(prior, cfg.slow_lookback).is_some())
    } else {
        let cfg = RangeMeanReversionConfig::default();
        let closes: Vec<_> = rows.iter().map(|r| r.close).collect();
        bollinger(&closes, cfg.bb_period, cfg.bb_std).is_some()
            && z_score(&closes, cfg.bb_period).is_some()
            && rsi(&closes, cfg.rsi_period).is_some()
    })
}

#[derive(Debug, PartialEq)]
struct Decision {
    event: usize,
    within: usize,
    time: UtcTimestamp,
    candle: ClosedCandle,
    spread: Option<Decimal>,
    gap: bool,
    regime: Regime,
    account: Account,
    before: Evidence,
    after: Evidence,
    calls: Vec<Call>,
    ready: Option<bool>,
    margin_tenths_bps: Option<i128>,
}

#[derive(Default, Debug, PartialEq)]
struct Inventory {
    skipped: usize,
    none: usize,
    non_entry: usize,
    meta_callback: usize,
    disabled_callback: usize,
    mismatch_callback: usize,
    stale_or_regime_refusal: usize,
    cap_refusal: usize,
    ordinary_order: usize,
    kill_refusal: usize,
    cost_evaluated: usize,
    risk_assessed: usize,
    accepted: usize,
}

impl World {
    fn execute(
        &mut self,
        event: usize,
        within: usize,
        bar: &crate::session::Bar,
        counts: &mut Inventory,
    ) -> Vec<Decision> {
        let accounts = self.accounts();
        let before = self.evidence();
        assert!(before.iter().all(|e| e.calls.is_empty()));
        let audit_start = self.audit.events().len();
        let mut jobs = tokio::task::JoinSet::new();
        Execution {
            journal: None,
            trace_id: "d2",
            l: &self.ledger,
            m: &self.market,
            fx: &self.fx,
            fees: &self.fees,
            allowlist: &self.allow,
            kill: &self.kill,
            audit: &mut self.audit,
        }
        .bar(self.clock, &mut self.pairs, bar, None, None, &mut jobs)
        .unwrap();
        assert!(jobs.is_empty());
        let calls = self.take_calls();
        let after = self.evidence();
        assert_eq!(accounts, self.accounts());
        let c = &bar.candle;
        let mut trace = Vec::new();
        let mut expected_audit = Vec::new();
        let mut order = Vec::new();
        for (n, account) in accounts.into_iter().enumerate() {
            let mut expected = Vec::new();
            let mut margin = None;
            let mut available = None;
            if !account.reporting {
                counts.skipped += 1;
                assert_eq!(before[n], after[n]);
            } else {
                let key = (c.symbol.clone(), c.interval);
                if bar.gap {
                    order.push((account.slot, "reset"));
                    expected.push(Call::Reset(key.clone()));
                }
                order.push((account.slot, "decide"));
                let Some(Call::Decide(_, _, _, _, candidate)) = calls[n].get(expected.len()) else {
                    panic!("missing decision for {} at {}", account.slot, self.clock)
                };
                expected.push(Call::Decide(
                    c.clone(),
                    bar.regime,
                    account.positions[0],
                    account.equity,
                    candidate.clone(),
                ));
                available = ready(&after[n], c);
                if (n % 2 == 0) == (c.interval == H1) {
                    assert_eq!(after[n].history[&key], self.market.history[&key]);
                    if bar.gap {
                        assert!(!before[n].history[&key].is_empty());
                        assert_eq!(after[n].history[&key], std::slice::from_ref(c));
                    }
                }
                if let Some(intent) = candidate {
                    assert_eq!(intent.candle_close_utc, c.close_time);
                    assert_eq!(intent.symbol, c.symbol);
                    assert_eq!(intent.kind, IntentKind::EnterLong);
                    assert_eq!(available, Some(true));
                    assert_eq!(c.interval, H1);
                    assert_eq!(bar.regime, Regime::Trend);
                    let controls = &self.pairs[n / 2].slots[n % 2].risk.controls;
                    margin = Some(
                        i128::from(intent.expected_move_bps) * 10
                            - i128::from(controls.cost_gate_multiplier_tenths)
                                * i128::from(self.fees.round_trip_cost_bps()),
                    );
                    expected.push(Call::Reject(c.symbol.clone(), intent.kind));
                    order.push((account.slot, "reject"));
                    assert!(!after[n].states[&c.symbol].pending_entry);
                    match account.pair {
                        "meta" => {
                            assert!(account.enabled && account.active == account.requested);
                            counts.meta_callback += 1;
                        }
                        "regime" => {
                            assert!(!account.enabled && account.active == account.requested);
                            counts.disabled_callback += 1;
                        }
                        "control" => {
                            let id = format!("{}-{}", account.slot, intent.intent_id);
                            let at = self.clock.to_rfc3339();
                            expected_audit.extend([
                                AuditEvent::SignalReceived {
                                    signal_id: id.clone(),
                                    received_at_utc: at.clone(),
                                },
                                AuditEvent::RiskRejection {
                                    signal_id: id.clone(),
                                    rejected_at_utc: at.clone(),
                                    code: "KillSwitchEngaged".into(),
                                },
                            ]);
                            let linked: i64 = self.ledger.conn.query_row(
                                "SELECT COUNT(*) FROM signals s JOIN risk_rejections r USING(signal_id)
                                 WHERE signal_id=?1 AND r.account_id=?2 AND s.received_at_utc=?3
                                 AND r.rejected_at_utc=?3 AND s.symbol=?4 AND r.code='risk_or_kill_switch'
                                 AND r.detail='kill switch is engaged'",
                                rusqlite::params![id, account.slot, at, c.symbol.as_str()],
                                |r| r.get(0),
                            ).unwrap();
                            assert_eq!(linked, 1);
                            counts.ordinary_order += 1;
                            counts.kill_refusal += 1;
                        }
                        _ => panic!("unexpected candidate"),
                    }
                } else {
                    counts.none += 1;
                }
            }
            assert_eq!(calls[n], expected);
            trace.push(Decision {
                event,
                within,
                time: self.clock,
                candle: c.clone(),
                spread: bar.spread,
                gap: bar.gap,
                regime: bar.regime,
                account,
                before: before[n].clone(),
                after: after[n].clone(),
                calls: calls[n].clone(),
                ready: available,
                margin_tenths_bps: margin,
            });
        }
        assert_eq!(std::mem::take(&mut *self.order.lock().unwrap()), order);
        assert_eq!(&self.audit.events()[audit_start..], expected_audit);
        for table in ["signals", "risk_rejections"] {
            let total: i64 = self
                .ledger
                .conn
                .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))
                .unwrap();
            assert_eq!(total, counts.kill_refusal as i64);
        }
        trace
    }
}

// Only the accepted row may differ until the final live H1. In particular
// the M5 decisions must match even when their instances hold different H1s.
fn project(e: &mut Evidence, row: &ClosedCandle) {
    if let Some(rows) = e.history.get_mut(&(row.symbol.clone(), H1)) {
        assert_eq!(rows.last().unwrap().close_time, row.open_time);
        rows.push(row.clone());
    }
}

fn compare_state(u: &World, other: &World, visible: bool, row: &ClosedCandle) {
    let mut expected = u.snapshot();
    if visible {
        let key = (row.symbol.clone(), H1);
        expected.history.get_mut(&key).unwrap().push(row.clone());
        expected.bars.get_mut(&key).unwrap().push(row.as_bar());
        for e in &mut expected.evidence {
            project(e, row);
        }
    }
    assert_eq!(expected, other.snapshot());
}

fn compare_final(u: &World, t: &World, row: &ClosedCandle, live: &ClosedCandle) {
    let mut a = u.snapshot();
    let mut b = t.snapshot();
    let key = (row.symbol.clone(), H1);
    assert_eq!(a.history[&key], std::slice::from_ref(live));
    assert_eq!(b.history[&key].len(), 50);
    assert_eq!(&b.history[&key][48..], &[row.clone(), live.clone()]);
    for state in [&mut a, &mut b] {
        let rows = state.history.remove(&key).unwrap();
        let bars: Vec<_> = rows.iter().map(ClosedCandle::as_bar).collect();
        assert_eq!(state.bars.remove(&key).unwrap(), bars);
        for (n, e) in state.evidence.iter_mut().enumerate().step_by(2) {
            if n < 6 {
                assert_eq!(e.history.remove(&key).unwrap(), rows);
            }
        }
    }
    for e in a.evidence.iter_mut().skip(6) {
        project(e, row);
    }
    // The router reset and the two linked validation events were checked
    // at execution. Nothing else in the observable world may diverge.
    assert_ne!(
        a.routers.remove(&key).unwrap(),
        b.routers.remove(&key).unwrap()
    );
    assert_eq!(b.audit.events().len(), a.audit.events().len() + 2);
    b.audit = a.audit.clone();
    // The single persisted rejected signal consumes one recovery sequence.
    assert_eq!((a.ledger.next_seq, b.ledger.next_seq), (1, 2));
    a.ledger.next_seq += 1;
    assert_eq!(a, b);
}

fn paired(delay: i64, first: i64, treated: bool, late_clock: bool) {
    let row = missing();
    let sym = &row.symbol;
    let end = row.close_time;
    let receipt = end + Delta::seconds(delay);
    let mut buffer = None;
    let mut applied = None;
    let mut predecessor = None;
    let mut changed = None;
    let mut u = World::fresh();
    let mut other = World::fresh();
    let mut left = Inventory::default();
    let mut right = Inventory::default();
    compare_state(&u, &other, false, &row);
    let mut bars_seen = 0;
    for (event, i) in (0..24).filter(|&i| i != 5).enumerate() {
        let at = row.open_time + Delta::minutes(5 * (i + 1));
        let candle_event = five(sym, at, i);
        // Stable BTC then ETH ticks. Deliberately distinguish the last tick
        // from both the recovery close and the upcoming candle mark.
        for w in [&mut u, &mut other] {
            w.quote(at, 101 + i);
            assert_eq!(w.clock, at);
            assert_eq!(w.marks().fresh_now, [true; 2]);
        }
        compare_state(&u, &other, applied.is_some(), &row);
        let marks = u.marks();
        assert_eq!(marks.prices[sym.as_str()], Decimal::from(101 + i));
        let now = other.clock;
        assert_eq!(
            missed(&u.market, sym, now, MAX_AGE),
            now > end + Delta::seconds(300)
        );
        if treated && applied.is_none() && now >= receipt {
            buffer.get_or_insert_with(|| row.clone());
        }
        if now == end + Delta::seconds(300) {
            assert!(!missed(&other.market, sym, now, MAX_AGE));
            assert_eq!(buffer.is_some(), treated && delay == 120);
        }
        if buffer.is_some() && missed(&other.market, sym, now, MAX_AGE) {
            assert_eq!(now, end + Delta::seconds(first));
            assert!(applied.is_none() && now >= receipt);
            assert_eq!(predecessor, Some(now - Delta::minutes(5)));
            other.recover_once(&buffer.take().unwrap());
            applied = Some(now);
            assert_ne!(u.market.last_hour(sym), other.market.last_hour(sym));
            eprintln!("delay={delay} predecessor={predecessor:?} first difference={now} H1 warmup");
        }
        let visible = treated && now >= end + Delta::seconds(first);
        assert_eq!(applied.is_some(), visible);
        assert_eq!(other.marks(), marks);
        compare_state(&u, &other, visible, &row);
        let a = u.feed(&candle_event);
        let b = other.feed(&candle_event);
        assert_eq!(a.len(), if i == 23 { 2 } else { 1 });
        assert_eq!(a.len(), b.len());
        assert_eq!(u.marks(), other.marks());
        assert_eq!(u.marks().prices[sym.as_str()], Decimal::from(100 + i));
        // Standalone clock regression only. A replay heartbeat separates
        // receipt/route time from the original final candle evidence.
        if late_clock && i == 23 {
            let beat = MarketEvent::Heartbeat {
                timestamp: at + Delta::seconds(1),
            };
            for w in [&mut u, &mut other] {
                assert!(w.feed(&beat).is_empty());
                assert_eq!(w.clock, at + Delta::seconds(1));
            }
        }
        for (within, (x, y)) in a.iter().zip(&b).enumerate() {
            bars_seen += 1;
            assert_eq!(x.candle, y.candle);
            assert_eq!(&x.candle.symbol, sym);
            assert_eq!(x.candle.close_time, at);
            assert_eq!(x.candle.interval, if within == 0 { M5 } else { H1 });
            assert_eq!(x.gap, within == 1 || i == 6);
            assert_eq!(y.gap, (within == 1 && !treated) || i == 6);
            if within == 1 {
                assert_eq!(x.candle.volume, Decimal::from(12));
                assert_eq!(x.candle.open_time, end);
                assert_eq!(x.candle.close, Decimal::from(123));
            }
            assert_eq!(u.clock, other.clock);
            assert_eq!(
                u.clock,
                at + Delta::seconds(i64::from(late_clock && i == 23))
            );
            let mut expected = u.execute(event, within, x, &mut left);
            let actual = other.execute(event, within, y, &mut right);
            for (n, (l, r)) in expected.iter_mut().zip(&actual).enumerate() {
                if visible {
                    project(&mut l.before, &row);
                    if within == 0 || !l.account.reporting || n % 2 == 1 {
                        project(&mut l.after, &row);
                    }
                }
                if !treated || within == 0 {
                    assert_eq!(l, r);
                    continue;
                }
                assert_eq!((l.event, l.within, l.time), (r.event, r.within, r.time));
                assert_eq!(l.account, r.account);
                assert_eq!(l.before, r.before);
                assert_eq!(l.spread, r.spread);
                assert_eq!((l.regime, r.regime), (Regime::Range, Regime::Trend));
                if !l.account.reporting || n % 2 == 1 {
                    assert_eq!(l.after, r.after);
                    assert!(r.margin_tenths_bps.is_none());
                } else {
                    assert_eq!((l.ready, r.ready), (Some(false), Some(true)));
                    assert!(l.margin_tenths_bps.is_none() && r.margin_tenths_bps.is_some());
                    let mut history = l.before.history.clone();
                    history
                        .get_mut(&(sym.clone(), H1))
                        .unwrap()
                        .push(y.candle.clone());
                    assert_eq!(r.after.history, history);
                    assert_eq!(l.after.states, r.after.states);
                    if changed.is_none() {
                        changed = Some((event, within, r.account.slot));
                        eprintln!(
                            "first changed decision {changed:?} at {} {:?}",
                            r.time, r.calls
                        );
                    }
                }
            }
        }
        if i < 23 || !treated {
            compare_state(&u, &other, visible, &row);
        } else {
            compare_final(&u, &other, &row, &a[1].candle);
        }
        predecessor = Some(at);
    }
    assert_eq!(bars_seen, 24);
    assert_eq!(changed, treated.then_some((22, 1, PAIRS[0].1[0])));
    assert_eq!(
        left,
        Inventory {
            skipped: 144,
            none: 144,
            ..Default::default()
        }
    );
    if treated {
        assert_eq!(
            right,
            Inventory {
                skipped: 144,
                none: 141,
                meta_callback: 1,
                disabled_callback: 1,
                ordinary_order: 1,
                kill_refusal: 1,
                ..Default::default()
            }
        );
    } else {
        assert_eq!(left, right);
    }
    eprintln!("delay={delay} treated={treated} U={left:?} other={right:?}");
}

#[test]
fn offline_paired_replay() {
    for (delay, first, treated) in PLAN {
        paired(delay, first, treated, false);
    }
}

#[test]
fn replay_clock_keeps_original_close_on_delayed_execution() {
    paired(120, 600, true, true);
}

#[cfg(test)]
#[test]
fn engaged_kill_receipt_follows_final_heartbeat() {
    let mut w = World::fresh();
    let mut counts = Inventory::default();
    let row = missing();
    let receipt = row.close_time + Delta::seconds(120);
    let close: UtcTimestamp = "1970-01-04T02:00:00Z".parse().unwrap();
    let decision: UtcTimestamp = "1970-01-04T02:00:01Z".parse().unwrap();
    let mut pending = Some(&row);
    for (event, i) in (0..24).filter(|&i| i != 5).enumerate() {
        let at = row.open_time + Delta::minutes(5 * (i + 1));
        w.quote(at, 101 + i);
        if pending.is_some()
            && w.clock >= receipt
            && missed(&w.market, &row.symbol, w.clock, MAX_AGE)
        {
            assert_eq!(w.clock, row.close_time + Delta::seconds(600));
            w.recover_once(pending.take().unwrap());
        }
        let bars = w.feed(&five(&row.symbol, at, i));
        assert_eq!(bars.len(), if i == 23 { 2 } else { 1 });
        if i == 23 {
            let beat = MarketEvent::Heartbeat {
                timestamp: at + Delta::seconds(1),
            };
            assert!(w.feed(&beat).is_empty());
        }
        for (within, bar) in bars.iter().enumerate() {
            let start = w.audit.events().len();
            let trace = w.execute(event, within, bar, &mut counts);
            if within == 0 {
                assert_eq!(w.audit.events().len(), start);
                continue;
            }
            assert_eq!(bar.candle.interval, H1);
            assert_eq!(bar.candle.close_time, close);
            let d = &trace[0];
            assert_eq!(d.account.slot, PAIRS[0].1[0]);
            assert_eq!(d.time, decision);
            let [Call::Decide(c, _, _, _, Some(intent)), Call::Reject(sym, kind)] =
                d.calls.as_slice()
            else {
                panic!("expected control candidate followed by rejection");
            };
            assert_eq!(c, &bar.candle);
            assert_eq!(intent.candle_close_utc, close);
            assert_eq!(sym, &intent.symbol);
            assert_eq!(*kind, intent.kind);
            let id = format!("{}-{}", d.account.slot, intent.intent_id);
            let stamp = decision.to_rfc3339();
            assert_eq!(
                &w.audit.events()[start..],
                &[
                    AuditEvent::SignalReceived {
                        signal_id: id.clone(),
                        received_at_utc: stamp.clone(),
                    },
                    AuditEvent::RiskRejection {
                        signal_id: id.clone(),
                        rejected_at_utc: stamp.clone(),
                        code: "KillSwitchEngaged".into(),
                    },
                ]
            );
            let times: (String, String) = w
                .ledger
                .conn
                .query_row(
                    "SELECT s.received_at_utc, r.rejected_at_utc
                     FROM signals s JOIN risk_rejections r USING(signal_id)
                     WHERE s.signal_id=?1 AND r.account_id=?2 AND s.symbol=?3",
                    rusqlite::params![id, d.account.slot, sym.as_str()],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            assert_eq!(times, (stamp.clone(), stamp));
        }
    }
    assert!(pending.is_none() && w.kill.is_engaged());
    assert_eq!(counts.kill_refusal, 1);
    assert_eq!(counts.cost_evaluated, 0);
    assert_eq!(counts.risk_assessed, 0);
    assert_eq!(counts.accepted, 0);
    let ledger = w.snapshot().ledger;
    assert_eq!(ledger.fill_count, 0);
    assert!(ledger.open_orders.is_empty() && ledger.positions.is_empty());
    let features: i64 = w
        .ledger
        .conn
        .query_row("SELECT COUNT(*) FROM setup_features", [], |r| r.get(0))
        .unwrap();
    assert_eq!(features, 0);
}

#[test]
fn duplicate_closed_h1_observe_is_transient_and_state_neutral() {
    fn event(c: &ClosedCandle) -> MarketEvent {
        MarketEvent::Candle {
            symbol: c.symbol.clone(),
            interval: c.interval,
            open_time: c.open_time,
            close_time: c.close_time,
            open: c.open,
            high: c.high,
            low: c.low,
            close: c.close,
            volume: c.volume,
            closed: true,
        }
    }

    let first = missing();
    let sym = &first.symbol;
    let snapshot = |m: &Market| {
        let routers: BTreeMap<_, _> = m
            .routers
            .iter()
            .map(|(key, router)| (key.clone(), format!("{router:?}")))
            .collect();
        (
            m.history.clone(),
            m.bars.clone(),
            routers,
            m.prices.clone(),
            m.quotes.clone(),
            m.spreads.clone(),
            m.disconnected,
            m.last_hour(sym),
            m.regime(sym),
        )
    };
    let mut control = Market::default();
    let mut treatment = Market::default();
    let repeated = event(&first);
    for market in [&mut control, &mut treatment] {
        let bars = market.observe(&repeated, true).unwrap();
        assert_eq!(bars.len(), 1);
        assert_eq!(bars[0].candle, first);
        assert_eq!(market.last_hour(sym), Some(first.close_time));
    }
    let before = snapshot(&treatment);
    assert_eq!(snapshot(&control), before);

    match treatment.observe(&repeated, true) {
        Err(crate::adapter::AdapterError::Transient(message)) => {
            assert!(message.contains("duplicate or late candle"));
        }
        Err(err) => panic!("unexpected duplicate error: {err:?}"),
        Ok(bars) => panic!("duplicate succeeded with {} bars", bars.len()),
    }
    assert_eq!(snapshot(&treatment), before);
    assert_eq!(snapshot(&treatment), snapshot(&control));

    let next = candle(sym, H1, first.close_time + Delta::hours(1), 112);
    let contiguous = event(&next);
    let left = control.observe(&contiguous, true).unwrap();
    let right = treatment.observe(&contiguous, true).unwrap();
    assert_eq!(left.len(), 1);
    assert_eq!(right.len(), left.len());
    assert_eq!(left[0].candle, next);
    assert_eq!(right[0].candle, left[0].candle);
    assert!(!left[0].gap);
    assert_eq!(right[0].gap, left[0].gap);
    assert_eq!(right[0].regime, left[0].regime);
    assert_eq!(right[0].spread, left[0].spread);
    assert_eq!(control.last_hour(sym), Some(next.close_time));
    assert_eq!(snapshot(&treatment), snapshot(&control));
}
