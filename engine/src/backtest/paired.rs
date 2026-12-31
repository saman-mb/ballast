//! Receipt-ordered, position-free comparison of two Kraken publication paths.
//! No broker is constructed. A cost survivor is still an unvalidated proposal.
use crate::{
    adapter::kraken::{
        candle_event,
        clocks::{ClockStatus, ShadowClock},
        KrakenAdapter,
    },
    domain::UtcTimestamp,
    paper_broker::VenueFeeSchedule,
    risk::{Allowlist, DailyControlsConfig, RiskLimits, RiskManager},
    session::{Bar, Market},
    strategy::{library::build_strategy, CandleAggregator, Strategy},
    CandleInterval::{self, H1, M5},
    FeedStatus, GbpFxRates, MarketDataAdapter, MarketEvent, MemoryAuditLog, Symbol,
};
use chrono::Duration;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, io::BufRead};

/// Offline diagnostics only. A future book is never an executable quote.
#[derive(Debug, Clone, Copy, Default, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum FutureBooks {
    #[default]
    Reject,
    Withhold,
}

impl FutureBooks {
    /// Retain validated depth for sequence continuity, or abort strict capture.
    /// The caller must still withhold it at the original receipt on both paths.
    pub fn check(
        self,
        symbol: &Symbol,
        source: UtcTimestamp,
        received: UtcTimestamp,
    ) -> Result<bool, String> {
        if source <= received {
            return Ok(false);
        }
        match self {
            Self::Reject => Err(format!(
                "future book event for {symbol} at {source:?}, received {received:?}"
            )),
            Self::Withhold => Ok(true),
        }
    }
}

#[derive(Debug, Serialize)]
pub struct Comparison {
    future_books: FutureBooks,
    withheld_book_events: usize,
    cutover: UtcTimestamp,
    through: UtcTimestamp,
    delay_ms: u32,
    round_trip_cost_bps: i64,
    first_receipt_ns: Option<i64>,
    last_receipt_ns: Option<i64>,
    trade_frames: usize,
    book_events: usize,
    book_resets: usize,
    ohlc_updates: usize,
    ohlc_resets: usize,
    rows: Vec<Row>,
}

#[derive(Debug, Serialize, Default)]
struct Row {
    path: &'static str,
    symbol: String,
    interval_seconds: i64,
    close_epoch: i64,
    received_ns: Option<i64>,
    received_in_time: Option<bool>,
    processed_in_time: Option<bool>,
    occupied: Option<bool>,
    target_trades: Option<u64>,
    disposition: String,
    history_bars: Option<usize>,
    history_reset: Option<bool>,
    regime: Option<crate::regime::Regime>,
    quote_age_ms: Option<i64>,
    outcome: Option<String>,
    expected_move_bps: Option<i64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Rest {
    symbol: String,
    interval_seconds: i64,
    close_epoch: i64,
    response: Option<Box<serde_json::value::RawValue>>,
}

#[derive(Deserialize)]
struct Header<'a> {
    channel: &'a str,
    #[serde(rename = "type")]
    kind: &'a str,
}

type Slot = (Symbol, CandleInterval);
type Key = (i64, Symbol, CandleInterval, &'static str);
struct Arm {
    name: &'static str,
    market: Market,
    strategies: BTreeMap<CandleInterval, Box<dyn Strategy>>,
}

impl Arm {
    fn new(name: &'static str) -> Result<Self, String> {
        let make = |id| build_strategy(id, GbpFxRates::new());
        Ok(Self {
            name,
            market: Market::default(),
            strategies: BTreeMap::from([
                (M5, make("range_mean_reversion")?),
                (H1, make("trend_breakout")?),
            ]),
        })
    }

    fn accept(&mut self, bar: Bar, mut row: Row, run: &Run, processed: UtcTimestamp) -> Row {
        let c = &bar.candle;
        let strategy = self
            .strategies
            .get_mut(&c.interval)
            .expect("study only admits M5 and H1");
        let key = (c.symbol.clone(), c.interval);
        if bar.gap {
            strategy.reset_history(&c.symbol, c.interval);
        }
        row.history_bars = Some(self.market.history[&key].len());
        row.history_reset = Some(bar.gap);
        row.regime = Some(bar.regime);
        row.quote_age_ms = self
            .market
            .quote_time(&c.symbol)
            .map(|q| (processed - q).num_milliseconds());
        if c.open_time < run.cutover {
            row.disposition = "partial".into();
        } else if row.disposition == "timely" {
            row.disposition =
                if bar.spread.is_some() && self.market.fresh(&c.symbol, processed, run.max_age) {
                    "evaluated"
                } else {
                    "stale_book"
                }
                .into();
        }
        if row.disposition != "evaluated" {
            strategy.warmup_candle(c);
            return row;
        }
        let result = strategy.evaluate_close(c, bar.regime, Decimal::ZERO, Decimal::from(1000));
        row.outcome = Some(match result {
            Err(reason) => serde_json::json!(reason)
                .as_str()
                .unwrap_or("unspecified")
                .to_owned(),
            Ok(intent) => {
                row.expected_move_bps = Some(intent.expected_move_bps);
                let passed = run
                    .risk
                    .check_cost_gate(
                        intent.expected_move_bps,
                        run.cost,
                        &intent.intent_id,
                        &mut MemoryAuditLog::new(),
                        &processed.to_rfc3339(),
                    )
                    .is_ok();
                strategy.on_reject(&c.symbol, intent.kind);
                if passed {
                    "cost_survivor"
                } else {
                    "cost_refused"
                }
                .to_owned()
            }
        });
        row
    }
}

struct Run {
    cutover: UtcTimestamp,
    max_age: i64,
    cost: i64,
    risk: RiskManager,
    delay: Duration,
}

impl Run {
    fn timely(&self, close: UtcTimestamp, receipt: UtcTimestamp) -> bool {
        let now = receipt + self.delay;
        close <= receipt
            && close.date_naive() == now.date_naive()
            && now - close <= Duration::seconds(self.max_age)
    }
}

fn row(
    path: &'static str,
    symbol: &Symbol,
    interval: CandleInterval,
    close: UtcTimestamp,
    received: UtcTimestamp,
    disposition: &str,
) -> Row {
    Row {
        path,
        symbol: symbol.to_string(),
        interval_seconds: interval.seconds(),
        close_epoch: close.timestamp(),
        received_ns: received.timestamp_nanos_opt(),
        disposition: disposition.to_owned(),
        ..Row::default()
    }
}

struct Tape {
    fixed: Run,
    arms: [Arm; 2],
    books: KrakenAdapter,
    candles: KrakenAdapter,
    last_ohlc_reset: Option<UtcTimestamp>,
    last_book_time: BTreeMap<Symbol, UtcTimestamp>,
    clocks: BTreeMap<Slot, ShadowClock>,
    schedule: BTreeMap<Key, Option<Row>>,
    report: Comparison,
}

fn message(e: impl std::fmt::Display) -> String {
    e.to_string()
}

impl Tape {
    fn publish(
        &mut self,
        symbol: &Symbol,
        interval: CandleInterval,
        mut observation: Row,
    ) -> Result<(), String> {
        let key = (
            observation.close_epoch,
            symbol.clone(),
            interval,
            observation.path,
        );
        if let Some(slot) = self.schedule.get_mut(&key) {
            if observation.disposition != "unavailable" {
                if let Some(ns) = observation.received_ns {
                    let receipt = UtcTimestamp::from_timestamp_nanos(ns);
                    let close = UtcTimestamp::from_timestamp(observation.close_epoch, 0)
                        .ok_or("invalid close")?;
                    let deadline = close + Duration::seconds(self.fixed.max_age);
                    observation.received_in_time = Some(receipt >= close && receipt <= deadline);
                    observation.processed_in_time = Some(self.fixed.timely(close, receipt));
                }
                if observation.path == "rollup" {
                    observation.occupied = Some(true);
                }
            }
            if slot.replace(observation).is_some() {
                return Err("duplicate scheduled close".into());
            }
        }
        Ok(())
    }

    fn rest(&mut self, received: UtcTimestamp, data: Rest) -> Result<(), String> {
        let sym = Symbol::parse(&data.symbol).map_err(message)?;
        let iv = match data.interval_seconds {
            300 => M5,
            3600 => H1,
            _ => return Err("unsupported interval".into()),
        };
        let close =
            UtcTimestamp::from_timestamp(data.close_epoch, 0).ok_or("invalid REST boundary")?;
        if data.close_epoch.rem_euclid(iv.seconds()) != 0 || close > received {
            return Err("invalid REST boundary".into());
        }
        let clock = self
            .clocks
            .get_mut(&(sym.clone(), iv))
            .ok_or("undeclared market")?;
        let processed = received + self.fixed.delay;
        let Some(raw) = data.response else {
            if received <= self.fixed.cutover {
                return Err("missing bootstrap".into());
            }
            return self.publish(
                &sym,
                iv,
                row("rest", &sym, iv, close, received, "unavailable"),
            );
        };
        // Consecutive receipts can overlap in the simulated queue. Validate
        // receipt order here and enforce the delayed deadline at decision time.
        let step = clock.observe(close, raw.get(), received, received);
        if received <= self.fixed.cutover {
            if step.status != ClockStatus::Bootstrap
                || step.history.len() < 60
                || close.timestamp()
                    != self.fixed.cutover.timestamp().div_euclid(iv.seconds()) * iv.seconds()
            {
                return Err(format!(
                    "invalid shared {sym} {iv:?} bootstrap: {:?}",
                    step.status
                ));
            }
            for arm in &mut self.arms {
                for c in &step.history[step.history.len() - 60..] {
                    let bar = arm
                        .market
                        .seed(c.clone())
                        .ok_or("invalid historical candle")?;
                    arm.strategies
                        .get_mut(&iv)
                        .unwrap()
                        .warmup_candle(&bar.candle);
                }
            }
            return Ok(());
        }
        let arm = &mut self.arms[1];
        if !arm.market.history.contains_key(&(sym.clone(), iv)) {
            return Err("missing bootstrap".into());
        }
        let status = serde_json::json!(step.status);
        let mut result = row(
            arm.name,
            &sym,
            iv,
            close,
            received,
            status.as_str().unwrap(),
        );
        result.occupied = step.target_trades.map(|n| n > 0);
        result.target_trades = step.target_trades;
        let eligible = step.candidate_at(processed).is_some() && self.fixed.timely(close, received);
        if matches!(step.status, ClockStatus::Timely | ClockStatus::Empty)
            && !self.fixed.timely(close, received)
        {
            result.disposition = "late".into();
        }
        // An expired candidate is still valid historical input.
        for c in step.history.iter().chain(step.candidate_at(received)) {
            let clock = (eligible && c.close_time == close && c.open_time >= self.fixed.cutover)
                .then_some((processed, self.fixed.max_age));
            let mut bars = arm
                .market
                .observe_at(&candle_event(c, true), false, clock)
                .map_err(message)?;
            let bar = bars.pop().ok_or("invalid checked candle")?;
            if c.close_time != close {
                let strategy = arm.strategies.get_mut(&iv).unwrap();
                if bar.gap {
                    strategy.reset_history(&sym, iv);
                }
                strategy.warmup_candle(c);
            } else {
                result = arm.accept(bar, result, &self.fixed, processed);
            }
        }
        self.publish(&sym, iv, result)
    }

    fn ohlc(&mut self, received: UtcTimestamp, raw: &str) -> Result<(), String> {
        let header: Header = serde_json::from_str(raw).map_err(message)?;
        if header.channel != "ohlc" || header.kind != "update" {
            return Err("expected OHLC update".into());
        }
        self.report.ohlc_updates += 1;
        for event in self
            .candles
            .parse_ws_message_at(raw, received)
            .map_err(message)?
        {
            let MarketEvent::Candle {
                ref symbol,
                interval: M5,
                ..
            } = event
            else {
                return Err("require M5 input".into());
            };
            if !self.clocks.contains_key(&(symbol.clone(), M5)) {
                return Err("undeclared market".into());
            }
            let Some(c) = CandleAggregator::accept(&event) else {
                continue;
            };
            if c.close_time <= self.fixed.cutover {
                continue;
            }
            let processed = received + self.fixed.delay;
            let interrupted = self
                .last_ohlc_reset
                .is_some_and(|reset| c.open_time < reset);
            if interrupted || !self.fixed.timely(c.close_time, received) {
                self.publish(
                    symbol,
                    M5,
                    row(
                        "rollup",
                        symbol,
                        M5,
                        c.close_time,
                        received,
                        if interrupted { "interrupted" } else { "late" },
                    ),
                )?;
                continue;
            }
            let bars = self.arms[0]
                .market
                .observe_with_cutover(
                    &event,
                    true,
                    Some((processed, self.fixed.max_age)),
                    self.fixed.cutover,
                )
                .map_err(message)?;
            for bar in bars {
                let iv = bar.candle.interval;
                let arm = &mut self.arms[0];
                let result = arm.accept(
                    bar,
                    row(arm.name, symbol, iv, c.close_time, received, "timely"),
                    &self.fixed,
                    processed,
                );
                self.publish(symbol, iv, result)?;
            }
        }
        Ok(())
    }

    fn book(&mut self, received: UtcTimestamp, raw: &str) -> Result<(), String> {
        let header: Header = serde_json::from_str(raw).map_err(message)?;
        if header.channel != "book" || !matches!(header.kind, "snapshot" | "update") {
            return Err("expected book".into());
        }
        let events = self
            .books
            .parse_ws_message_at(raw, received)
            .map_err(message)?;
        let frame: serde_json::Value = serde_json::from_str(raw).map_err(message)?;
        if events.is_empty()
            || events.len() != frame["data"].as_array().ok_or("missing book data")?.len()
        {
            return Err("incomplete or unverified book frame".into());
        }
        for event in events {
            let (sym, at) = match &event {
                MarketEvent::BookSnapshot {
                    symbol, timestamp, ..
                }
                | MarketEvent::BookDelta {
                    symbol, timestamp, ..
                } => (symbol, *timestamp),
                _ => return Err("unexpected book event".into()),
            };
            if !self.clocks.contains_key(&(sym.clone(), M5)) {
                return Err("undeclared market".into());
            }
            let withheld = self.report.future_books.check(sym, at, received)?;
            // A new snapshot restores book continuity, but it cannot undo
            // a later exchange timestamp observed before a disconnection.
            if self
                .last_book_time
                .insert(sym.clone(), at)
                .is_some_and(|last| last > at)
            {
                return Err("book timestamp moved backwards".into());
            }
            for arm in &mut self.arms {
                arm.market
                    .observe_at(&event, false, Some((received, self.fixed.max_age)))
                    .map_err(message)?;
                if withheld && arm.market.quote_time(sym).is_some() {
                    return Err("future book retained a quote".into());
                }
            }
            self.report.withheld_book_events += usize::from(withheld);
            self.report.book_events += 1;
        }
        Ok(())
    }

    fn reset_book(&mut self, at: UtcTimestamp) -> Result<(), String> {
        self.books.reset_session();
        self.report.book_resets += 1;
        for status in [FeedStatus::Disconnected, FeedStatus::Connected] {
            let event = MarketEvent::Status {
                timestamp: at,
                status,
                detail: "capture boundary".into(),
            };
            for arm in &mut self.arms {
                arm.market
                    .observe_at(&event, false, None)
                    .map_err(message)?;
            }
        }
        Ok(())
    }

    fn ingest(&mut self, input: impl BufRead) -> Result<(), String> {
        let mut last = None;
        for (i, line) in input.lines().enumerate() {
            let line = line.map_err(message)?;
            let mut parts = line.splitn(3, '\t');
            let ns = parts.next().unwrap().parse::<i64>().map_err(message)?;
            let at = UtcTimestamp::from_timestamp_nanos(ns);
            if last.is_some_and(|prev| at < prev) {
                return Err("backwards receipt clock".into());
            }
            last = Some(at);
            self.report.first_receipt_ns.get_or_insert(ns);
            self.report.last_receipt_ns = Some(ns);
            let kind = parts.next().ok_or("missing input kind")?;
            let raw = parts.next().ok_or("missing input payload")?;
            match kind {
                "trade" => {
                    // Preserve print records for separate execution research. A print
                    // cannot affect this position-free decision comparison.
                    let header: Header = serde_json::from_str(raw).map_err(message)?;
                    if header.channel != "trade" || header.kind != "update" {
                        return Err(format!("record {}: expected trade update", i + 1));
                    }
                    self.report.trade_frames += 1;
                    Ok(())
                }
                "rest" => self.rest(at, serde_json::from_str(raw).map_err(message)?),
                "ohlc" => self.ohlc(at, raw),
                "book" => self.book(at, raw),
                "book_reset" => self.reset_book(at),
                "ohlc_reset" => {
                    self.candles.reset_session();
                    self.last_ohlc_reset = Some(at);
                    self.report.ohlc_resets += 1;
                    Ok(())
                }
                _ => Err("unknown input kind".into()),
            }
            .map_err(|e| format!("record {}: {e}", i + 1))?;
        }
        if !self
            .clocks
            .keys()
            .all(|k| self.arms[1].market.history.contains_key(k))
        {
            return Err("incomplete shared bootstrap".into());
        }
        Ok(())
    }
}

/// Compare synchronized public inputs over full M5 and H1 slots only. Queue
/// delay applies to every stream in order. Missing slots stay in the denominator.
pub fn compare(
    input: impl BufRead,
    cutover: UtcTimestamp,
    through: UtcTimestamp,
    symbols: &[Symbol],
    delay_ms: u32,
    fees: &VenueFeeSchedule,
) -> Result<Comparison, String> {
    compare_with_book_policy(
        input,
        cutover,
        through,
        symbols,
        delay_ms,
        fees,
        FutureBooks::Reject,
    )
}

/// Diagnostic mode can preserve the checked sequence through a receipt inversion.
/// The default comparison remains strict. Report withheld events even if they
/// occur between decisions and no strategy outcome changes.
pub fn compare_with_book_policy(
    input: impl BufRead,
    cutover: UtcTimestamp,
    through: UtcTimestamp,
    symbols: &[Symbol],
    delay_ms: u32,
    fees: &VenueFeeSchedule,
    future_books: FutureBooks,
) -> Result<Comparison, String> {
    if symbols.is_empty() || through <= cutover || through - cutover > Duration::days(31) {
        return Err("require a nonempty bounded calendar".into());
    }
    let controls = DailyControlsConfig::default();
    let cost = fees.round_trip_cost_bps();
    let mut schedule = BTreeMap::new();
    let mut clocks = BTreeMap::new();
    for symbol in symbols {
        if symbol.quote() != "GBP" || !Allowlist::example_liquid_crypto().contains(symbol.as_str())
        {
            return Err("study requires reviewed GBP pairs".into());
        }
        for iv in [M5, H1] {
            let start = cutover.timestamp().div_euclid(iv.seconds()) * iv.seconds();
            let clock = ShadowClock::new(
                symbol.clone(),
                iv,
                UtcTimestamp::from_timestamp(start, 0).ok_or("invalid clock start")?,
            )
            .map_err(message)?;
            if clocks.insert((symbol.clone(), iv), clock).is_some() {
                return Err("duplicate symbol".into());
            }
            let mut close = start + iv.seconds();
            while close <= through.timestamp() {
                if UtcTimestamp::from_timestamp(close - iv.seconds(), 0)
                    .ok_or("invalid calendar")?
                    >= cutover
                {
                    for path in ["rest", "rollup"] {
                        schedule.insert((close, symbol.clone(), iv, path), None);
                    }
                }
                close += iv.seconds();
            }
        }
    }
    let fixed = Run {
        cutover,
        max_age: controls.stale_feed_halt_seconds,
        cost,
        risk: RiskManager::new(
            RiskLimits::scaffold_defaults(),
            controls,
            cutover.date_naive(),
        ),
        delay: Duration::milliseconds(delay_ms.into()),
    };
    if schedule.is_empty() {
        return Err("no complete scheduled bars in the window".into());
    }
    let mut tape = Tape {
        fixed,
        arms: [Arm::new("rollup")?, Arm::new("rest")?],
        books: KrakenAdapter::default(),
        candles: KrakenAdapter::default(),
        last_ohlc_reset: None,
        last_book_time: BTreeMap::new(),
        clocks,
        schedule,
        report: Comparison {
            future_books,
            withheld_book_events: 0,
            cutover,
            through,
            delay_ms,
            round_trip_cost_bps: cost,
            first_receipt_ns: None,
            last_receipt_ns: None,
            trade_frames: 0,
            book_events: 0,
            book_resets: 0,
            ohlc_updates: 0,
            ohlc_resets: 0,
            rows: vec![],
        },
    };
    tape.ingest(input)?;
    tape.report.rows = tape
        .schedule
        .into_iter()
        .map(|((close_epoch, symbol, iv, path), v)| {
            v.unwrap_or_else(|| Row {
                close_epoch,
                symbol: symbol.to_string(),
                interval_seconds: iv.seconds(),
                path,
                disposition: "missing".into(),
                ..Row::default()
            })
        })
        .collect();
    Ok(tape.report)
}
