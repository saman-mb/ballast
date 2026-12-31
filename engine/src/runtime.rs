//! 24/7 paper-only runtime supervisor, recovery, and graceful shutdown.

mod accounts;
mod desktop;
mod evidence;
mod trading;

// Keep historical backfill separate from the live candle decision path.
mod hourly;
use crate::adapter::{AdapterRegistry, MarketDataAdapter};
use crate::agent_brain::{
    fetch_public_market_intel, load_autonomy_enabled, save_autonomy_enabled, AgentBrain,
    FearGreedReading, NewsHeadline,
};
use crate::agent_client::{
    estimate_api_cost_gbp, filtered_quantity, FeatureSnapshotV1, OpenAiMetaFilterClient,
};
use crate::audit::{AuditEvent, MemoryAuditLog};
use crate::broker::Broker;
use crate::config::{
    enforce_scaffold_mode, load_agent_config_yaml_with_digest, load_allowlist_yaml_with_digest,
    load_fees_yaml_with_digest, load_gbp_fx_yaml_with_digest, load_risk_limits_yaml_with_digest,
    AgentConfig, AgentMode, ConfigError, TradingMode,
};
use crate::dataset::PersistedFeatureSnapshotV1;
use crate::domain::{CandleInterval, FeedStatus, MarketEvent, Symbol};
use crate::fx::GbpFxRates;
use crate::indicators::{atr_bps, decimal_text, feature_indicators_map};
use crate::kill_switch::KillSwitch;
use crate::ledger::{EntryFeatureRecord, LedgerLease, PaperLedger};
use crate::live::{
    engine_preflight, live_routing_disabled_message, startup_kill_switch, LiveVenue,
};
use crate::observability::{
    init_json_tracing, send_alert, serve_health_endpoint_with_state, ActiveStrategyTelemetry,
    HealthState, MarketTelemetry, ObservabilityConfig, TelemetryCandle, TelemetrySnapshot,
};
use crate::paper_broker::PaperFillBroker;
use crate::regime::Regime;
use crate::report::{daily_report, render_markdown, DailyDayInput};
use crate::risk::{Allowlist, DailyControlsConfig, ProfitLockMode, RiskManager, SharedOrderBudget};
use crate::session::Market;
use crate::signal_spool::{SignalDocumentV1, SpoolQueue};
use crate::strategy::library::{
    build_strategy, default_strategy_for_account, normalize_strategy_id, resolve_strategy_spec,
    strategy_catalog,
};
use crate::strategy::{
    route_intent_to_paper_broker, strategy_configured_event, ClosedCandle, Intent, IntentKind,
    Strategy,
};
use crate::transport::{run_ws, BackoffPolicy, BookResync, EventSink, WsTransportConfig};
use accounts::*;
use chrono::Utc;
use rust_decimal::prelude::ToPrimitive;
use rust_decimal::Decimal;
use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use trading::*;

/// Shadow paper account ids that mirror Strategy A and Strategy B entries
/// through the meta filter without sharing control-account state.
pub const STRATEGY_A_SHADOW_ACCOUNT: &str = "strategy_a_shadow";
pub const STRATEGY_B_SHADOW_ACCOUNT: &str = "strategy_b_shadow";

fn shadow_account_for(control_account: &str) -> &'static str {
    if control_account == "strategy_a" {
        STRATEGY_A_SHADOW_ACCOUNT
    } else {
        STRATEGY_B_SHADOW_ACCOUNT
    }
}

/// Validate `BALLAST_MODE` from environment; live mode is always refused.
pub fn validate_env_mode() -> Result<TradingMode, ConfigError> {
    match std::env::var("BALLAST_MODE")
        .unwrap_or_else(|_| "paper".to_owned())
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "paper" | "" => Ok(TradingMode::Paper),
        _ => enforce_scaffold_mode(TradingMode::Live).map(|()| TradingMode::Paper),
    }
}

/// Configuration for the 24/7 supervised paper daemon.
#[derive(Debug, Clone)]
pub struct DaemonConfig {
    pub db_path: PathBuf,
    pub risk_config_path: PathBuf,
    pub fees_config_path: PathBuf,
    pub agent_config_path: PathBuf,
    pub fx_config_path: PathBuf,
    pub venue: String,
    pub ws_url_override: Option<String>,
    pub rest_base_override: Option<String>,
    pub health_bind: SocketAddr,
    pub report_dir: Option<PathBuf>,
    pub profit_lock_mode: ProfitLockMode,
    pub symbols: Vec<Symbol>,
    pub intervals: Vec<CandleInterval>,
    /// Optional webhook for operational alerts; `None` disables delivery.
    pub alert_webhook_url: Option<String>,
    /// Explicit `--live` opt-in. Startup runs the live preflight checklist and
    /// still refuses live routing in this build.
    pub live: bool,
    /// Recorded Phase 1 soak go/no-go review checked by live preflight.
    pub soak_review_path: PathBuf,
}

impl Default for DaemonConfig {
    fn default() -> Self {
        Self {
            db_path: PathBuf::from("data/ballast.sqlite"),
            risk_config_path: PathBuf::from("config/risk.example.yaml"),
            fees_config_path: PathBuf::from("config/fees.example.yaml"),
            agent_config_path: PathBuf::from("config/agent.example.yaml"),
            fx_config_path: PathBuf::from("config/fx.example.yaml"),
            venue: "kraken".to_owned(),
            ws_url_override: None,
            rest_base_override: None,
            health_bind: "127.0.0.1:9100".parse().unwrap(),
            report_dir: None,
            profit_lock_mode: ProfitLockMode::FixedTarget { target_bps: 75 },
            symbols: vec![Symbol::parse("BTC/GBP").unwrap()],
            intervals: vec![CandleInterval::M5, CandleInterval::H1],
            alert_webhook_url: None,
            live: false,
            soak_review_path: PathBuf::from(crate::live::DEFAULT_SOAK_REVIEW_PATH),
        }
    }
}

/// Spawn a supervised task that restarts on failure with jittered backoff
/// until `shutdown_rx` signals `true`.
pub fn spawn_supervised<F, Fut>(
    name: &'static str,
    backoff: BackoffPolicy,
    mut shutdown_rx: watch::Receiver<bool>,
    mut make_fut: F,
) -> JoinHandle<()>
where
    F: FnMut() -> Fut + Send + 'static,
    Fut: Future<Output = Result<(), String>> + Send,
{
    tokio::spawn(async move {
        let mut attempt: u32 = 0;
        loop {
            if *shutdown_rx.borrow() {
                return;
            }
            let res = tokio::select! {
                r = make_fut() => r,
                _ = shutdown_rx.changed() => {
                    if *shutdown_rx.borrow() {
                        return;
                    }
                    Ok(())
                }
            };
            match res {
                Ok(()) => {
                    attempt = 0;
                }
                Err(err) => {
                    tracing::warn!(task = name, error = %err, attempt, "supervised task failed; restarting");
                    let delay = backoff.delay_for_attempt(attempt, u64::from(attempt));
                    attempt = attempt.saturating_add(1);
                    tokio::select! {
                        _ = tokio::time::sleep(delay) => {}
                        _ = shutdown_rx.changed() => {
                            if *shutdown_rx.borrow() {
                                return;
                            }
                        }
                    }
                }
            }
        }
    })
}

/// Operator CLI: `status`.
pub fn cli_status(db_path: &Path) -> Result<String, String> {
    let ledger = PaperLedger::open(db_path).map_err(|e| e.to_string())?;
    let rec = ledger.recover().map_err(|e| e.to_string())?;
    Ok(format!(
        "mode=paper kill_switch_engaged={} reason=\"{}\" open_orders={} fills={}",
        rec.kill_switch.is_engaged(),
        rec.kill_switch.reason(),
        rec.open_order_ids.len(),
        rec.fill_count
    ))
}

/// Operator CLI: `halt --reason <str>`.
pub fn cli_halt(db_path: &Path, reason: &str) -> Result<(), String> {
    let ks = KillSwitch::engage(reason).map_err(|e| e.to_string())?;
    let ledger = PaperLedger::open(db_path).map_err(|e| e.to_string())?;
    let mut audit = MemoryAuditLog::new();
    ledger
        .record_kill_switch(&ks, "operator_cli", &mut audit)
        .map_err(|e| e.to_string())
}

/// Operator CLI: `clear --reason <str>`.
pub fn cli_clear(db_path: &Path, reason: &str) -> Result<(), String> {
    let ks = KillSwitch::clear(reason).map_err(|e| e.to_string())?;
    let _lease = LedgerLease::try_acquire(db_path).map_err(|e| e.to_string())?;
    let ledger = PaperLedger::open(db_path).map_err(|e| e.to_string())?;
    let mut audit = MemoryAuditLog::new();
    ledger
        .record_kill_switch(&ks, "operator_cli", &mut audit)
        .map_err(|e| e.to_string())?;
    ledger.clear_error_halts().map_err(|e| e.to_string())
}

/// Operator CLI: `set-strategy --account <strategy_a|strategy_b> --strategy <id>`.
pub fn cli_set_strategy(db_path: &Path, account: &str, strategy: &str) -> Result<String, String> {
    if !crate::strategy::library::ASSIGNABLE_ACCOUNTS.contains(&account) {
        return Err(format!(
            "unsupported account {account:?}; expected one of {}",
            crate::strategy::library::ASSIGNABLE_ACCOUNTS.join(", ")
        ));
    }
    let spec = crate::strategy::library::resolve_strategy_spec(strategy).ok_or_else(|| {
        let valid: Vec<String> = crate::strategy::library::strategy_catalog()
            .into_iter()
            .map(|s| s.id)
            .collect();
        format!(
            "unknown strategy {strategy:?}; expected one of: {}",
            valid.join(", ")
        )
    })?;
    let ledger = PaperLedger::open(db_path).map_err(|e| e.to_string())?;
    ledger
        .set_account_strategy(account, &spec.id)
        .map_err(|e| e.to_string())?;
    AgentBrain::for_db(db_path, "Operator").note_manual_override(
        account,
        &spec.id,
        Utc::now().to_rfc3339(),
    );
    Ok(format!("{account} set to {} ({})", spec.name, spec.id))
}

/// Operator CLI: `strategies`.
#[must_use]
pub fn cli_list_strategies() -> String {
    let mut out = String::new();
    for spec in crate::strategy::library::strategy_catalog() {
        out.push_str(&format!(
            "{:<22} {:<22} [{} · {}] - {}\n",
            spec.id, spec.name, spec.timeframe, spec.regime_requirement, spec.tagline
        ));
    }
    out
}

/// Operator CLI: `set-autonomy --enabled <true|false>`.
pub fn cli_set_autonomy(db_path: &Path, enabled: bool) -> Result<String, String> {
    save_autonomy_enabled(db_path, enabled)?;
    Ok(if enabled {
        "shadow experiments ENABLED".to_owned()
    } else {
        "shadow experiments PAUSED (advisory only)".to_owned()
    })
}

fn to_telemetry_candles(candles: &[ClosedCandle]) -> Vec<TelemetryCandle> {
    candles
        .iter()
        .map(|c| TelemetryCandle {
            open_time_utc: c.open_time.to_rfc3339(),
            open: decimal_text(c.open),
            high: decimal_text(c.high),
            low: decimal_text(c.low),
            close: decimal_text(c.close),
            volume: decimal_text(c.volume),
        })
        .collect()
}

fn build_active_strategy_telemetry(
    slots: &[(&str, &str, &dyn Strategy)],
) -> Vec<ActiveStrategyTelemetry> {
    slots
        .iter()
        .map(|(account_id, canonical_id, strat)| {
            let spec = resolve_strategy_spec(canonical_id);
            ActiveStrategyTelemetry {
                account_id: (*account_id).to_owned(),
                strategy_id: (*canonical_id).to_owned(),
                name: spec
                    .as_ref()
                    .map_or_else(|| (*canonical_id).to_owned(), |s| s.name.clone()),
                timeframe: spec
                    .as_ref()
                    .map_or_else(|| "-".to_owned(), |s| s.timeframe.clone()),
                regime_requirement: spec
                    .as_ref()
                    .map_or_else(|| "-".to_owned(), |s| s.regime_requirement.clone()),
                tagline: spec.map_or_else(String::new, |s| s.tagline),
                parameters: strat.parameters_summary(),
            }
        })
        .collect()
}

#[allow(clippy::too_many_arguments)]
fn build_telemetry_snapshot(
    venue: &str,
    symbols: &[Symbol],
    market: &Market,
    active_slots: &[(&str, &str, &dyn Strategy)],
    agent_brain: Option<&AgentBrain>,
) -> TelemetrySnapshot {
    let Market {
        prices: last_prices,
        quotes: best_quotes,
        spreads,
        bars,
        history: candle_history,
        ..
    } = market;
    let markets = symbols
        .iter()
        .map(|sym| {
            let key_str = sym.as_str();
            let last = last_prices.get(key_str).copied().map(decimal_text);
            let (bid, ask) = best_quotes
                .get(key_str)
                .map(|(b, a)| (Some(decimal_text(*b)), Some(decimal_text(*a))))
                .unwrap_or((None, None));
            let spread_bps_val = spreads.get(sym).copied().map(decimal_text);
            let regime = market.regime(sym);
            let m5_ohlc = bars.get(&(sym.clone(), CandleInterval::M5));
            let h1_ohlc = bars.get(&(sym.clone(), CandleInterval::H1));
            let adx = h1_ohlc
                .and_then(|b| crate::indicators::adx(b, 14))
                .or_else(|| m5_ohlc.and_then(|b| crate::indicators::adx(b, 14)))
                .map(decimal_text);
            let atr_val = m5_ohlc
                .and_then(|b| atr_bps(b, 14))
                .or_else(|| h1_ohlc.and_then(|b| atr_bps(b, 14)))
                .map(decimal_text);
            let rsi = m5_ohlc.and_then(|b| {
                let closes: Vec<Decimal> = b.iter().map(|bar| bar.close).collect();
                crate::indicators::rsi(&closes, 14).map(decimal_text)
            });
            let m5_hist = candle_history
                .get(&(sym.clone(), CandleInterval::M5))
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let h1_hist = candle_history
                .get(&(sym.clone(), CandleInterval::H1))
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            MarketTelemetry {
                symbol: key_str.to_owned(),
                last,
                bid,
                ask,
                spread_bps: spread_bps_val,
                regime,
                adx,
                atr_bps: atr_val,
                rsi,
                m5_bars: m5_hist.len(),
                h1_bars: h1_hist.len(),
                candles_m5: to_telemetry_candles(m5_hist),
                candles_h1: to_telemetry_candles(h1_hist),
            }
        })
        .collect();
    TelemetrySnapshot {
        venue: venue.to_owned(),
        symbols: symbols.iter().map(|s| s.as_str().to_owned()).collect(),
        updated_at_utc: Utc::now().to_rfc3339(),
        markets,
        active_strategies: build_active_strategy_telemetry(active_slots),
        strategy_library: strategy_catalog(),
        agent_brain: agent_brain.map(AgentBrain::snapshot),
    }
}

/// Event UTC timestamp used for daily rollover and stuck-order age checks.
pub(crate) fn event_timestamp(ev: &MarketEvent) -> Option<chrono::DateTime<Utc>> {
    match ev {
        MarketEvent::Tick { timestamp, .. }
        | MarketEvent::Trade { timestamp, .. }
        | MarketEvent::BookSnapshot { timestamp, .. }
        | MarketEvent::BookDelta { timestamp, .. }
        | MarketEvent::Status { timestamp, .. }
        | MarketEvent::Heartbeat { timestamp } => Some(*timestamp),
        MarketEvent::Candle {
            close_time, closed, ..
        } => closed.then_some(*close_time),
    }
}

fn warm_bar(pairs: &mut [Pair], bar: &crate::session::Bar) {
    for slot in pairs.iter_mut().flat_map(|p| &mut p.slots) {
        if bar.gap {
            slot.strategy
                .reset_history(&bar.candle.symbol, bar.candle.interval);
        }
        slot.strategy.warmup_candle(&bar.candle);
    }
}

fn expired_price(at: chrono::DateTime<Utc>, source: chrono::DateTime<Utc>, max_age: i64) -> bool {
    source < at
        && (source.date_naive() != at.date_naive()
            || at - source > chrono::Duration::seconds(max_age))
}

fn advance_event_clock(
    incoming: Option<&MarketEvent>,
    live_clock: bool,
    now: chrono::DateTime<Utc>,
    at: &mut chrono::DateTime<Utc>,
) -> Option<chrono::DateTime<Utc>> {
    let event = incoming?;
    // Transport statuses carry wall time even before the first replay book.
    // Keep processing connectivity, but neither age bids nor advance replay.
    if !live_clock && matches!(event, MarketEvent::Status { .. }) {
        return None;
    }
    let ts = event_timestamp(event)?;
    *at = if live_clock { ts } else { (*at).max(ts) };
    Some(if live_clock { now } else { *at })
}

fn emit_alert(cfg: &ObservabilityConfig, kind: &'static str, message: String) {
    if cfg.alert_webhook_url.is_none() {
        return;
    }
    static LIMIT: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(4);
    let Ok(permit) = LIMIT.try_acquire() else {
        tracing::warn!("alert queue full");
        return;
    };
    let cfg = cfg.clone();
    tokio::spawn(async move {
        let _permit = permit;
        if !matches!(
            tokio::time::timeout(Duration::from_secs(5), send_alert(&cfg, kind, &message)).await,
            Ok(Ok(_))
        ) {
            tracing::warn!(kind, "alert delivery failed");
        }
    });
}

/// Flush one UTC day's equity snapshot, risk state, daily_stats, and optional
/// JSON/Markdown report for every account. Called on UTC rollover and shutdown.
#[allow(clippy::too_many_arguments)]
fn flush_day_stats(
    l: &PaperLedger,
    report_dir: Option<&Path>,
    accounts: &[&Slot],
    market: &Market,
    symbols: &[Symbol],
    fx: &GbpFxRates,
    day: chrono::NaiveDate,
    starting_equity: Decimal,
) -> Result<(), String> {
    let tx = l.transaction().map_err(|e| e.to_string())?;
    let next = day.succ_opt().ok_or("date overflow")?;
    let model = if accounts.iter().any(|s| s.id == "local_model_a") {
        let counts = l.conn.query_row(
            "SELECT COUNT(*),COUNT(CASE WHEN json_extract(evidence,'$.local_model.mode')='local'
                AND json_extract(evidence,'$.local_model.error') IS NULL THEN 1 END)
             FROM context_decisions WHERE decided_at>=?1 AND decided_at<?2",
            [day.to_string(), next.to_string()],
            |r| Ok(crate::report::ModelCoverage {
                total: u64::from(r.get::<_, u32>(0)?),
                usable: u64::from(r.get::<_, u32>(1)?),
            }),
        ).map_err(db)?;
        Some(counts)
    } else {
        None
    };
    // A single instant identifies the marks that belong to this atomic flush.
    let now = Utc::now();
    let marked_at = now.to_rfc3339();
    let as_of = now.min(next.and_time(chrono::NaiveTime::MIN).and_utc());
    for slot in accounts {
        let (acct, brk, rm, strat) = (
            slot.id,
            slot.broker.as_ref(),
            &slot.risk,
            slot.strategy.as_ref(),
        );
        let uptime_seconds = slot.coverage.active.num_seconds() as u64;
        // Whole observed seconds only, but any stale fraction disqualifies a full day.
        let stale = slot.coverage.stale;
        let stale_feed_seconds = stale.num_seconds() as u64 + u64::from(stale.subsec_nanos() != 0);
        let eq = brk.quote_cash() + open_exposure_gbp(brk, &market.prices, fx);
        l.record_equity_snapshot_at(acct, eq, &marked_at)
            .map_err(|e| e.to_string())?;
        l.save_risk_state(acct, rm).map_err(|e| e.to_string())?;
        for (sym, state) in strat.symbol_states() {
            l.save_strategy_state(acct, sym.as_str(), &state)
                .map_err(|e| e.to_string())?;
        }
        let day_open = if rm.day_open_equity_gbp > Decimal::ZERO {
            rm.day_open_equity_gbp
        } else {
            starting_equity
        };
        let mut accounting = l.day_accounting(acct, day).map_err(|e| e.to_string())?;
        accounting.marks = Some(crate::report::MarkCoverage {
            opening_fresh: slot.opening_marks_fresh,
            closing_fresh: slot.held_marks_fresh(market, symbols, as_of),
        });
        if matches!(acct, "local_model_a" | "local_model_b") {
            accounting.model = model.clone();
        }
        let fills = &accounting.totals;
        let net = eq - day_open;
        let day_in = DailyDayInput {
            utc_date: day,
            realized_pnl_gbp: fills.realized_pnl_gbp,
            unrealized_pnl_gbp: net - fills.realized_pnl_gbp,
            gross_edge_gbp: net + fills.fees_gbp + fills.slippage_gbp,
            fees_gbp: fills.fees_gbp,
            slippage_gbp: fills.slippage_gbp,
            trade_count: fills.closes,
            win_count: fills.wins,
            max_intraday_drawdown_bps: rm.max_intraday_drawdown_bps,
            cost_gate_rejections: accounting
                .rejections
                .get("cost_gate")
                .copied()
                .unwrap_or_default(),
            stale_feed_seconds: stale_feed_seconds.min(uptime_seconds).min(86_400),
            uptime_seconds: uptime_seconds.min(86_400),
            halt_events: usize::from(rm.daily_loss_halted || rm.manual_or_error_halted),
            profit_lock_events: usize::from(rm.profit_locked),
            regime_seconds: BTreeMap::new(),
            estimated_api_cost_gbp: l.load_api_cost_gbp(acct, day).map_err(|e| e.to_string())?,
        };
        l.save_daily_record(
            acct,
            &day_in,
            day_open,
            eq,
            rm.day_peak_equity_gbp.max(day_open).max(eq),
            &accounting,
        )
        .map_err(|e| e.to_string())?;
    }
    tx.commit().map_err(|e| e.to_string())?;
    if let Some(dir) = report_dir {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        for slot in accounts {
            let acct = slot.id;
            let hist = l.load_daily_records(acct, 30).map_err(|e| e.to_string())?;
            let rep = daily_report(&hist, Utc::now().date_naive())
                .ok_or_else(|| format!("missing daily stats for {acct}"))?;
            std::fs::write(
                dir.join(format!("{acct}-{}.json", rep.utc_date)),
                serde_json::to_string_pretty(&rep).map_err(|e| e.to_string())?,
            )
            .map_err(|e| e.to_string())?;
            std::fs::write(
                dir.join(format!("{acct}-{}.md", rep.utc_date)),
                render_markdown(&rep),
            )
            .map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}

/// Day P&L in bps measured from the day's opening equity.
pub(crate) fn day_pnl_bps_from_open(equity: Decimal, day_open: Decimal) -> i64 {
    if day_open > Decimal::ZERO {
        ((equity - day_open) * Decimal::new(10_000, 0) / day_open)
            .to_i64()
            .unwrap_or(0)
    } else {
        0
    }
}

/// Mark-to-market open position exposure for one account in GBP.
pub(crate) fn open_exposure_gbp(
    broker: &PaperFillBroker,
    last_prices: &HashMap<String, Decimal>,
    fx: &GbpFxRates,
) -> Decimal {
    last_prices
        .iter()
        .map(|(s, p)| {
            let pos = broker.position_qty(s);
            if pos == Decimal::ZERO {
                return Decimal::ZERO;
            }
            let fxr = Symbol::parse(s)
                .ok()
                .and_then(|sym| fx.rate(&sym))
                .expect("position must have validated FX");
            pos * *p * fxr
        })
        .sum()
}

/// Process-wide gross exposure in GBP across every account: marked positions
/// plus unfilled buy-order notional so stacked working entries cannot exceed
/// the shared £1,000 gross ceiling.
#[must_use]
pub fn process_open_exposure_gbp(
    brokers: &[&PaperFillBroker],
    last_prices: &HashMap<String, Decimal>,
    fx: &GbpFxRates,
) -> Decimal {
    let mut total: Decimal = brokers
        .iter()
        .map(|b| open_exposure_gbp(b, last_prices, fx))
        .sum();
    for broker in brokers {
        if let Ok(orders) = crate::broker::Broker::open_orders(*broker) {
            for order in orders {
                if order.side != crate::signal::Side::Buy {
                    continue;
                }
                let remaining = (order.quantity - order.filled_quantity).max(Decimal::ZERO);
                if remaining <= Decimal::ZERO {
                    continue;
                }
                let Some(price) = order
                    .limit_price
                    .or_else(|| last_prices.get(&order.symbol).copied())
                else {
                    continue;
                };
                let fxr = Symbol::parse(&order.symbol)
                    .ok()
                    .and_then(|sym| fx.rate(&sym))
                    .expect("working order must have validated FX");
                total += remaining * price * fxr;
            }
        }
    }
    total
}

/// Check every held and resting position across quote currencies in this paper portfolio.
pub(crate) fn base_exposure(
    brokers: &[&PaperFillBroker],
    prices: &HashMap<String, Decimal>,
    fx: &GbpFxRates,
    symbol: &Symbol,
) -> Option<i64> {
    let mut total = 0_i64;
    for broker in brokers {
        for (raw, price) in prices {
            let sym = Symbol::parse(raw).ok()?;
            if sym.base() == symbol.base() {
                let qty = broker.position_qty(raw);
                if !qty.is_zero() {
                    total = total.checked_add(fx.gbp_pence(&sym, qty, *price)?)?;
                }
            }
        }
        for o in broker.open_orders().ok()? {
            let sym = Symbol::parse(&o.symbol).ok()?;
            if o.side == crate::signal::Side::Buy && sym.base() == symbol.base() {
                let price = o.limit_price.or_else(|| prices.get(&o.symbol).copied())?;
                total = total.checked_add(fx.gbp_pence(
                    &sym,
                    o.quantity - o.filled_quantity,
                    price,
                )?)?;
            }
        }
    }
    Some(total)
}

/// A second slot can use only the headroom left by its peer. Never increase a request.
pub(crate) fn cap_entry(
    brokers: &[&PaperFillBroker],
    prices: &HashMap<String, Decimal>,
    fx: &GbpFxRates,
    limits: &crate::risk::RiskLimits,
    intent: &mut Intent,
    price: Decimal,
) -> bool {
    let sym = &intent.symbol;
    let Some(prior) = base_exposure(brokers, prices, fx, sym) else {
        return false;
    };
    let px = intent.limit_price.unwrap_or(price).max(price);
    let Some(request) = fx.gbp_pence(sym, intent.quantity, px) else {
        return false;
    };
    if limits.permits_base(prior, request) {
        return true;
    }
    if !limits.permits_base(0, request)
        || prior < 0
        || prior >= limits.max_position_notional_gbp_pence
    {
        return false;
    }
    let available = Decimal::new(limits.max_position_notional_gbp_pence - prior, 2);
    let Some(max) = fx
        .to_gbp(sym, px)
        .and_then(|unit| available.checked_div(unit))
    else {
        return false;
    };
    intent.quantity = intent
        .quantity
        .min(max)
        .round_dp_with_strategy(6, rust_decimal::RoundingStrategy::ToZero);
    fx.gbp_pence(sym, intent.quantity, px)
        .is_some_and(|n| limits.permits_base(prior, n))
}

/// Route one strategy intent to the paper broker and record the outcome in
/// the ledger. Returns `true` when the broker accepted the order.
#[allow(clippy::too_many_arguments)]
fn submit_intent_to_paper(
    intent: &Intent,
    acct: &str,
    strat: &mut dyn Strategy,
    allowlist: &Allowlist,
    kill_switch: &KillSwitch,
    rm: &mut RiskManager,
    broker: &PaperFillBroker,
    ledger: &PaperLedger,
    audit: &mut MemoryAuditLog,
    fx: &GbpFxRates,
    rt_cost_bps: i64,
    open_exposure_gbp: Decimal,
    reference_price: Decimal,
    trace_id: &str,
    entry_feature: Option<&EntryFeatureRecord>,
) -> Result<bool, String> {
    let mut scoped_intent = intent.clone();
    if !scoped_intent.intent_id.starts_with(&format!("{acct}-")) {
        scoped_intent.intent_id = format!("{acct}-{}", scoped_intent.intent_id);
    }
    let effective_switch = if matches!(scoped_intent.kind, crate::strategy::IntentKind::EnterLong) {
        match ledger.latest_kill_switch() {
            Ok(db_ks) if db_ks.is_engaged() => Some(db_ks),
            Err(_) => Some(KillSwitch::engaged_by_default()),
            Ok(_) => None,
        }
    } else {
        None
    };
    let switch_ref = effective_switch.as_ref().unwrap_or(kill_switch);
    let open_pence = (open_exposure_gbp * Decimal::new(100, 0))
        .ceil()
        .to_i64()
        .ok_or("invalid gross exposure")?;
    let not_pence = fx
        .gbp_pence(
            &scoped_intent.symbol,
            scoped_intent.quantity,
            scoped_intent
                .limit_price
                .unwrap_or(reference_price)
                .max(reference_price),
        )
        .unwrap_or(i64::MAX)
        .max(1);
    let dd_bps = rm.max_intraday_drawdown_bps;
    match route_intent_to_paper_broker(
        &scoped_intent,
        allowlist,
        switch_ref,
        rm,
        broker,
        audit,
        rt_cost_bps,
        open_pence,
        not_pence,
        dd_bps,
    ) {
        Ok(oid) => {
            rm.record_success();
            tracing::info!(trace_id = trace_id, account = acct, order_id = %oid, "order accepted");
            let side = if matches!(scoped_intent.kind, crate::strategy::IntentKind::EnterLong) {
                "buy"
            } else {
                "sell"
            };
            let time_in_force = if scoped_intent.order_type == crate::broker::OrderType::Market {
                crate::broker::TimeInForce::Ioc
            } else {
                crate::broker::TimeInForce::Gtc
            };
            let actual = broker
                .open_orders()
                .map_err(db)?
                .into_iter()
                .find(|o| o.broker_order_id == oid)
                .ok_or("paper order missing after acknowledgement")?;
            scoped_intent.quantity = actual.quantity;
            scoped_intent.limit_price = actual.limit_price;
            let recorded = match entry_feature {
                Some(feature) => ledger.record_entry_order_accepted(
                    &scoped_intent.intent_id,
                    &oid,
                    &scoped_intent.intent_id,
                    acct,
                    scoped_intent.symbol.as_str(),
                    side,
                    scoped_intent.order_type,
                    time_in_force,
                    scoped_intent.quantity,
                    scoped_intent.limit_price,
                    scoped_intent.post_only,
                    scoped_intent.candle_close_utc,
                    feature,
                    audit,
                ),
                None => ledger.record_order_accepted_full(
                    &scoped_intent.intent_id,
                    &oid,
                    &scoped_intent.intent_id,
                    acct,
                    scoped_intent.symbol.as_str(),
                    side,
                    scoped_intent.order_type,
                    time_in_force,
                    scoped_intent.quantity,
                    scoped_intent.limit_price,
                    scoped_intent.post_only,
                    scoped_intent.candle_close_utc,
                    audit,
                ),
            };
            if let Err(e) = recorded {
                broker.cancel(&oid).map_err(db)?;
                strat.on_reject(&scoped_intent.symbol, scoped_intent.kind);
                return Err(db(e));
            }
            drain(ledger, broker, strat)?;
            checkpoint(ledger, acct, strat, rm)?;
            Ok(true)
        }
        Err(reason) => {
            strat.on_reject(&scoped_intent.symbol, scoped_intent.kind);
            tracing::info!(trace_id = trace_id, account = acct, reason = %reason, "intent rejected");
            let code = match audit.events().last() {
                Some(AuditEvent::RiskRejection {
                    signal_id, code, ..
                }) if signal_id == &scoped_intent.intent_id && code == "cost_gate" => "cost_gate",
                _ => "risk_or_kill_switch",
            };
            ledger
                .record_intent_rejection(acct, &scoped_intent, code, &reason)
                .map_err(db)?;
            checkpoint(ledger, acct, strat, rm)?;
            Ok(false)
        }
    }
}

pub(crate) fn flatten_intent(
    acct: &str,
    sym: &Symbol,
    pos: Decimal,
    now_utc: chrono::DateTime<Utc>,
) -> Intent {
    Intent {
        intent_id: format!(
            "flatten-{acct}-{}-{}",
            sym.as_str(),
            now_utc.timestamp_millis()
        ),
        symbol: sym.clone(),
        kind: crate::strategy::IntentKind::ExitLong,
        order_type: crate::broker::OrderType::Market,
        limit_price: None,
        post_only: false,
        quantity: pos,
        expected_move_bps: 0,
        candle_close_utc: now_utc,
    }
}

/// Force-flatten open longs for one account after the kill switch engages.
/// Risk-reducing exits pass an engaged switch, so a halt cannot leave a
/// position stuck behind a switch that used to block sells. Idempotent:
/// symbols that already have an exit working are not double-submitted.
/// Returns the number of flatten exits submitted.
#[allow(clippy::too_many_arguments)]
pub fn force_flatten_account(
    acct: &str,
    symbols: &[Symbol],
    allowlist: &Allowlist,
    kill_switch: &KillSwitch,
    rm: &mut RiskManager,
    broker: &PaperFillBroker,
    strat: &mut dyn Strategy,
    ledger: &PaperLedger,
    audit: &mut MemoryAuditLog,
    now_utc: chrono::DateTime<Utc>,
    fx: &GbpFxRates,
    rt_cost_bps: i64,
) -> usize {
    if let Err(err) = prepare(ledger) {
        tracing::error!(%err,"paper storage unavailable");
        return 0;
    }
    try_flatten(
        acct,
        symbols,
        allowlist,
        kill_switch,
        rm,
        broker,
        strat,
        ledger,
        audit,
        now_utc,
        fx,
        rt_cost_bps,
    )
    .unwrap_or_else(|err| {
        tracing::error!(%err,"paper flatten interrupted");
        0
    })
}

#[allow(clippy::too_many_arguments)]
fn try_flatten(
    acct: &str,
    symbols: &[Symbol],
    allowlist: &Allowlist,
    kill_switch: &KillSwitch,
    rm: &mut RiskManager,
    broker: &PaperFillBroker,
    strat: &mut dyn Strategy,
    ledger: &PaperLedger,
    audit: &mut MemoryAuditLog,
    now_utc: chrono::DateTime<Utc>,
    fx: &GbpFxRates,
    rt_cost_bps: i64,
) -> Result<usize, String> {
    broker.cancel_entries(None);
    drain(ledger, broker, strat)?;
    let mut submitted = 0;
    for sym in symbols {
        let pos = broker.position_qty(sym.as_str());
        if pos <= Decimal::ZERO || strat.has_pending_exit(sym) {
            continue;
        }
        let intent = flatten_intent(acct, sym, pos, now_utc);
        let ok = submit_intent_to_paper(
            &intent,
            acct,
            strat,
            allowlist,
            kill_switch,
            rm,
            broker,
            ledger,
            audit,
            fx,
            rt_cost_bps,
            Decimal::ZERO,
            Decimal::ONE,
            &format!("flatten-{acct}"),
            None,
        )?;
        if ok {
            strat.on_force_exit(sym);
            submitted += 1;
        }
    }
    checkpoint(ledger, acct, strat, rm)?;
    Ok(submitted)
}

/// Evaluate live preflight and refuse live routing. Runs before the ledger
/// lease, health listener, or any adapter so a refused live startup has no
/// side effects.
fn refuse_live_startup(cfg: &DaemonConfig) -> String {
    let venue = match LiveVenue::parse(&cfg.venue) {
        Ok(venue) => venue,
        Err(err) => return format!("live mode refused: {err}"),
    };
    let kill_switch = startup_kill_switch(&cfg.db_path);
    let outcome = engine_preflight(true, venue, &cfg.soak_review_path, kill_switch.as_ref());
    if !outcome.is_live_ready() {
        return format!("live mode refused: {}", outcome.report());
    }
    live_routing_disabled_message()
}

/// Run the 24/7 supervised paper daemon until `shutdown_rx` becomes `true`.
pub async fn run_daemon_until_shutdown(
    cfg: DaemonConfig,
    shutdown_rx: watch::Receiver<bool>,
) -> Result<(), String> {
    run_daemon(cfg, shutdown_rx, None).await
}

/// A desktop session is opt-in and owns exactly one paper daemon lifetime.
pub async fn run_desktop_daemon(
    cfg: DaemonConfig,
    dir: &Path,
    shutdown: watch::Sender<bool>,
) -> Result<(), String> {
    if cfg.live {
        return Err("desktop sessions are paper only".into());
    }
    run_daemon(cfg, shutdown.subscribe(), Some((dir, shutdown))).await
}

async fn run_daemon(
    cfg: DaemonConfig,
    mut shutdown_rx: watch::Receiver<bool>,
    desktop_session: Option<(&Path, watch::Sender<bool>)>,
) -> Result<(), String> {
    let _ = validate_env_mode().map_err(|e| e.to_string())?;
    if cfg.live {
        return Err(refuse_live_startup(&cfg));
    }
    init_json_tracing();
    let _db_lease = LedgerLease::try_acquire(&cfg.db_path).map_err(|e| e.to_string())?;

    let ((limits, allowlist_rel), risk_digest) =
        load_risk_limits_yaml_with_digest(&cfg.risk_config_path).map_err(|e| e.to_string())?;
    let allowlist_path = if Path::new(&allowlist_rel).exists() {
        PathBuf::from(&allowlist_rel)
    } else {
        cfg.risk_config_path
            .parent()
            .and_then(|p| p.parent())
            .map_or_else(
                || PathBuf::from(&allowlist_rel),
                |root| root.join(&allowlist_rel),
            )
    };
    let (allowlist, allowlist_digest) =
        load_allowlist_yaml_with_digest(&allowlist_path).map_err(|e| e.to_string())?;
    if cfg.venue != "binance" {
        for sym in &cfg.symbols {
            if !allowlist.contains(sym.as_str()) {
                return Err(format!("symbol {} is not in allowlist", sym.as_str()));
            }
        }
    }
    let (fees_map, fees_digest) =
        load_fees_yaml_with_digest(&cfg.fees_config_path).map_err(|e| e.to_string())?;
    let fee_schedule = fees_map.get(&cfg.venue).cloned().unwrap_or_default();
    let (agent_cfg, agent_digest) = if cfg.agent_config_path.exists() {
        let (value, digest) = load_agent_config_yaml_with_digest(&cfg.agent_config_path)
            .map_err(|e| e.to_string())?;
        (value, Some(digest))
    } else {
        (AgentConfig::default(), None)
    };

    // Only sterling has an implicit rate.
    let (fx, fx_digest) = if cfg.fx_config_path.exists() {
        let (value, digest) =
            load_gbp_fx_yaml_with_digest(&cfg.fx_config_path).map_err(|e| e.to_string())?;
        (value, Some(digest))
    } else {
        (GbpFxRates::new(), None)
    };

    for sym in &cfg.symbols {
        if sym.quote() != "GBP" && cfg.venue != "binance" {
            let rate = fx
                .rate(sym)
                .ok_or_else(|| format!("missing explicit FX rate for {sym}"))?;
            tracing::warn!(symbol=%sym,%rate,"fixed GBP paper scenario, not a live FX quote");
        }
    }
    let obs_cfg = ObservabilityConfig {
        health_bind: cfg.health_bind,
        alert_webhook_url: cfg.alert_webhook_url.clone(),
    };
    let health = HealthState::new();
    let _health_addr =
        serve_health_endpoint_with_state(obs_cfg.clone(), shutdown_rx.clone(), health.clone())
            .await?;

    let ledger = PaperLedger::open(&cfg.db_path).map_err(db)?;
    let starting_equity = Decimal::new(1000, 0);
    let today = Utc::now().date_naive();

    let controls = DailyControlsConfig {
        profit_lock: cfg.profit_lock_mode,
        ..DailyControlsConfig::default()
    };

    let registry = AdapterRegistry::with_builtin();
    let binance_adapter: Option<Arc<crate::adapter::binance::BinanceAdapter>> =
        if cfg.venue == "binance" {
            Some(Arc::new(crate::adapter::binance::BinanceAdapter::new()))
        } else {
            None
        };
    let adapter: Arc<dyn MarketDataAdapter> = if let Some(ba) = &binance_adapter {
        Arc::clone(ba) as Arc<dyn MarketDataAdapter>
    } else {
        Arc::from(
            registry
                .create(&cfg.venue)
                .ok_or_else(|| format!("unknown adapter: {}", cfg.venue))?,
        )
    };

    let mut market = Market::default();
    let (mut pairs, mut kill) = recover_pairs(
        &cfg,
        &ledger,
        adapter.as_ref(),
        &fx,
        &fee_schedule,
        limits,
        controls,
        &mut market,
        starting_equity,
        agent_cfg.mode == AgentMode::MetaFilter,
    )?;
    health.set_kill_switch(kill.is_engaged(), kill.reason().to_owned());
    let _desktop = match desktop_session {
        Some((dir, tx)) => Some(desktop::start(dir, &cfg.db_path, health.clone(), tx).await?),
        None => None,
    };
    let subscribe_frames = adapter
        .subscribe_messages(&cfg.symbols, &cfg.intervals)
        .map_err(|e| e.to_string())?;
    let ws_url = cfg
        .ws_url_override
        .clone()
        .unwrap_or_else(|| adapter.ws_url().to_owned());

    let (ev_tx, mut ev_rx) = mpsc::channel(256);
    let ws_cfg = WsTransportConfig {
        url: ws_url,
        subscribe_frames,
        ping_frame: None,
        backoff: BackoffPolicy::default(),
        ping_interval: Duration::from_secs(20),
        stale_timeout: Duration::from_secs(120),
        require_book_resync: true,
        book_resync: None,
        max_session_duration: if cfg.venue == "binance" {
            Some(Duration::from_secs(24 * 3600))
        } else {
            None
        },
    };
    let seed_symbols = cfg.symbols.clone();
    let seed_rest_base = cfg.rest_base_override.clone().or_else(|| {
        if cfg.ws_url_override.is_none() {
            Some(crate::adapter::binance::BINANCE_REST_BASE.to_owned())
        } else {
            None
        }
    });
    let book_resync = match (&binance_adapter, &seed_rest_base) {
        (Some(ba), Some(rest_base)) => {
            let ba = Arc::clone(ba);
            let rest_base = rest_base.clone();
            let symbols = seed_symbols.clone();
            Some(BookResync::new(move || {
                let ba = Arc::clone(&ba);
                let rest_base = rest_base.clone();
                let symbols = symbols.clone();
                async move {
                    let http =
                        crate::transport::PublicHttpClient::new(5).map_err(|e| e.to_string())?;
                    ba.seed_depth_snapshots(&rest_base, &http, &symbols, 100)
                        .await
                        .map_err(|e| e.to_string())
                }
            }))
        }
        _ => None,
    };
    let mut ws_cfg = ws_cfg;
    ws_cfg.book_resync = book_resync;

    let ws_shutdown_rx = shutdown_rx.clone();
    let ws_handle = spawn_supervised(
        "market_data_adapter",
        BackoffPolicy::default(),
        ws_shutdown_rx.clone(),
        move || {
            let ws_cfg = ws_cfg.clone();
            let adapter = Arc::clone(&adapter);
            let ev_tx = ev_tx.clone();
            let srx = ws_shutdown_rx.clone();
            async move {
                run_ws(ws_cfg, adapter, EventSink::Timed(ev_tx), srx).await;
                Ok(())
            }
        },
    );

    agent_cfg.validate_api_cost().map_err(|e| e.to_string())?;
    let api_cost_price_gbp = agent_cfg.api_cost_price_gbp().map_err(|e| e.to_string())?;
    let meta_client = if agent_cfg.mode == AgentMode::MetaFilter {
        Some(Arc::new(
            OpenAiMetaFilterClient::new(agent_cfg.clone()).map_err(db)?,
        ))
    } else {
        None
    };

    let spool_queue = if agent_cfg.mode == AgentMode::Spool {
        let queue = SpoolQueue::default_dir(agent_cfg.resolved_spool_dir());
        if let Err(err) = queue.recover() {
            tracing::warn!(error = %err, "spool recovery failed; continuing fail-open");
        }
        Some(queue)
    } else {
        None
    };

    // Warm up historical closed candles from Kraken public REST when running live
    // public market data so strategies and TUI charts start warm immediately.
    if cfg.venue == "kraken" && cfg.ws_url_override.is_none() {
        if let Ok(http) = crate::transport::PublicHttpClient::new(5) {
            let kraken_rest = crate::adapter::kraken::KrakenAdapter::default();
            for sym in &cfg.symbols {
                for iv in [CandleInterval::M5, CandleInterval::H1] {
                    match kraken_rest.fetch_ohlc_backfill(&http, sym, iv, 60).await {
                        Ok(candles) => {
                            for c in candles {
                                if let Some(bar) = market.seed(c) {
                                    warm_bar(&mut pairs, &bar);
                                }
                            }
                        }
                        Err(err) => {
                            tracing::warn!(
                                symbol = sym.as_str(),
                                interval = ?iv,
                                error = %err,
                                "startup kraken ohlc backfill failed; continuing cold"
                            );
                        }
                    }
                }
            }
        }
    }
    health.set_live_candle_rest(cfg.venue == "kraken" && cfg.ws_url_override.is_none());
    let analyst_mode = if agent_cfg.mode == AgentMode::MetaFilter {
        format!("Built-in Analyst + Meta-Filter ({})", agent_cfg.model)
    } else {
        "Built-in Market & News Analyst".to_owned()
    };
    let mut agent_brain = AgentBrain::for_db(&cfg.db_path, analyst_mode);
    let (intel_tx, mut intel_rx) =
        mpsc::channel::<(Option<FearGreedReading>, Vec<NewsHeadline>)>(4);
    if cfg.ws_url_override.is_none() {
        let mut intel_shutdown = shutdown_rx.clone();
        tokio::spawn(async move {
            loop {
                let intel = fetch_public_market_intel().await;
                if intel_tx.send(intel).await.is_err() {
                    break;
                }
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_secs(300)) => {}
                    _ = intel_shutdown.changed() => {
                        if *intel_shutdown.borrow() {
                            break;
                        }
                    }
                }
            }
        });
    }
    let mut jobs = tokio::task::JoinSet::<Pending>::new();
    let mut audit = MemoryAuditLog::new();
    let mut day = today;
    let started = Instant::now();
    let mut checkpoint_at = Utc::now();
    let mut last_stats = started;
    let mut last_telemetry = started;
    let mut decision = crate::agent_brain::AgentDecisionRecord::default();
    let mut last_eval = None::<Instant>;
    let mut stale_alerted = false;
    let mut stuck_alerted = false;
    let mut clock = tokio::time::interval(Duration::from_secs(1));
    clock.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let live_clock = cfg.ws_url_override.is_none();
    let mut at = if live_clock {
        Utc::now()
    } else {
        market
            .resumed
            .values()
            .copied()
            .max()
            .unwrap_or(chrono::DateTime::<Utc>::MIN_UTC)
    };
    let roll = matches!(cfg.venue.as_str(), "kraken" | "coinbase_advanced")
        && cfg.intervals.contains(&CandleInterval::H1);
    let max_age = controls.stale_feed_halt_seconds;
    let recover_hours = hourly::enabled(&cfg);
    let evidence = evidence::Session::start(
        &ledger,
        &cfg,
        &pairs,
        Utc::now(),
        &health,
        evidence::FileDigests {
            risk: risk_digest,
            fees: fees_digest,
            allowlist: allowlist_digest,
            agent: agent_digest,
            fx: fx_digest,
        },
    );
    let mut recovery = tokio::task::JoinSet::new();
    let mut next_recovery = Instant::now() + hourly::POLL;

    for pair in &mut pairs {
        for slot in &mut pair.slots {
            audit.append(strategy_configured_event(
                slot.strategy.as_ref(),
                Utc::now().to_rfc3339(),
            ));
        }
    }
    // Avoid holding a reference to the SQLite connection over an await.
    macro_rules! flush {
        ($dir:expr) => {{
            let accounts: Vec<_> = pairs
                .iter()
                .filter(|p| p.report())
                .flat_map(|p| p.slots.iter())
                .collect();
            flush_day_stats(
                &ledger,
                $dir,
                &accounts,
                &market,
                &cfg.symbols,
                &fx,
                day,
                starting_equity,
            )?;
        }};
    }
    flush!(None);
    let snapshot = |pairs: &[Pair], m: &Market, brain: &AgentBrain| {
        let active: Vec<_> = pairs[0]
            .slots
            .iter()
            .map(|s| (s.id, s.active.as_str(), s.strategy.as_ref()))
            .collect();
        build_telemetry_snapshot(&cfg.venue, &cfg.symbols, m, &active, Some(brain))
    };
    health.set_telemetry(snapshot(&pairs, &market, &agent_brain));
    loop {
        let mut received_at = None;
        let mut incoming = None;
        let mut timer = false;
        tokio::select! {
            result=shutdown_rx.changed()=>if result.is_err() || *shutdown_rx.borrow(){break;},
            Some(result) = recovery.join_next(), if !recovery.is_empty() => {
                next_recovery = Instant::now() + hourly::POLL;
                match result {
                    Ok(batch) => {
                        let mut strategies: Vec<&mut (dyn Strategy + 'static)> = pairs.iter_mut()
                            .flat_map(|pair| &mut pair.slots)
                            .map(|slot| slot.strategy.as_mut()).collect();
                        for (symbol, rows,received) in batch {
                            let tx=ledger.transaction().map_err(db)?;
                            for candle in hourly::apply(&mut market,&symbol,rows,Utc::now(),max_age,&mut strategies) {
                                evidence.in_transaction(&ledger, evidence.missed(&ledger,&candle,received,Utc::now(),"recovered"))?;
                            }
                            tx.commit().map_err(db)?;
                        }
                    }
                    Err(err) => tracing::warn!(error = %err, "Kraken hourly recovery task failed"),
                }
                continue;
            }
            Some((fng,headlines))=intel_rx.recv()=>{
                agent_brain.update_intel(fng,headlines,Utc::now().to_rfc3339());
                last_eval=None;
                continue;
            }
            Some(result)=jobs.join_next(), if !jobs.is_empty()=>{
                let job=result.map_err(db)?;
                let tx=ledger.transaction().map_err(db)?;
                Execution{journal:Some(&evidence),trace_id:&uuid::Uuid::new_v4().to_string(),l:&ledger,m:&market,fx:&fx,fees:&fee_schedule,allowlist:&allowlist,kill:&kill,audit:&mut audit}
                    .resolve(&mut pairs[1],job,&agent_cfg,api_cost_price_gbp,day,if live_clock{Utc::now()}else{at})?;
                tx.commit().map_err(db)?;
                continue;
            }
            _=clock.tick()=>{timer=true;}
            event=ev_rx.recv()=>{
                let Some((arrived,ev))=event else {break;};
                received_at=Some(arrived);
                let Some(ts)=event_timestamp(&ev) else {continue;};
                let late_replay = !live_clock && expired_price(at, ts, max_age);
                if late_replay && crate::session::tick(&ev).is_some() {continue;}
                if let Some(c)=crate::strategy::CandleAggregator::accept(&ev){
                    if !evidence.screen(&ledger,&market,&c,live_clock.then_some(arrived)){continue;}
                    if late_replay {
                        // A full replay hour can warm both intervals without valuing or trading.
                        if let Ok(bars) = market.observe_at(&ev,roll,None) {
                            for bar in bars {
                                evidence.checked(&ledger,evidence.missed(&ledger,&bar.candle,at,at,"late"));
                                warm_bar(&mut pairs,&bar);
                            }
                        }
                        continue;
                    }
                }
                // Always apply validated depth and connectivity changes, including
                // stragglers around midnight. Only eligible economic events may trade.
                if live_clock && !matches!(ev,MarketEvent::BookDelta{..}|MarketEvent::BookSnapshot{..}|MarketEvent::Status{..}){
                    let receipt=Utc::now();
                    if ts.date_naive()!=receipt.date_naive() || ts>receipt+chrono::Duration::seconds(5)
                        || receipt-ts>chrono::Duration::seconds(max_age) {
                        if let Some(c)=crate::strategy::CandleAggregator::accept(&ev) {
                            // Never let a future timestamp reserve a legitimate later close.
                            if ts<=receipt {
                                let why=if ts.date_naive()!=receipt.date_naive() {"previous_day"}else{"late"};
                                evidence.checked(&ledger, evidence.missed(&ledger,&c,arrived,receipt,why));
                            } else {evidence.invalid_frame(&ledger);}
                        }
                        continue;
                    }
                }
                if matches!(ev,MarketEvent::Heartbeat{..}){continue;}
                incoming=Some(ev);
            }
        }
        let now = Utc::now();
        let mut proposed_at = at;
        let expiry_at = advance_event_clock(incoming.as_ref(), live_clock, now, &mut proposed_at);
        let date = if live_clock {
            now.date_naive()
        } else {
            expiry_at
                .filter(|t| {
                    t.date_naive() <= day
                        || incoming
                            .as_ref()
                            .is_some_and(|ev| market.permits_rollover(ev))
                })
                .map_or(day, |ts| ts.date_naive())
        };
        let (prior, current) =
            Coverage::sample(checkpoint_at, now, date > day, &cfg, &market, max_age);
        checkpoint_at = checkpoint_at.max(now);
        if date > day {
            accrue(&mut pairs, prior);
            flush!(cfg.report_dir.as_deref());
            day = date;
            for slot in pairs.iter_mut().flat_map(|p| &mut p.slots) {
                slot.roll_coverage(&market, &cfg.symbols, day);
                if !slot.risk.manual_or_error_halted && slot.risk.daily_loss_halted {
                    slot.local = KillSwitch::clear("shadow daily rollover").map_err(db)?;
                }
                slot.risk.on_utc_date(day, slot.equity(&market, &fx));
            }
        }
        accrue(&mut pairs, current);

        let prior_kill = kill.is_engaged();
        if timer || !kill.is_engaged() {
            let dbks = ledger.latest_kill_switch().map_err(db)?;
            if dbks.is_engaged() {
                kill = dbks;
            }
        }
        if timer {
            if recover_hours && recovery.is_empty() && Instant::now() >= next_recovery {
                next_recovery = Instant::now() + hourly::POLL;
                let missed: Vec<_> = cfg
                    .symbols
                    .iter()
                    .filter(|sym| hourly::missed(&market, sym, now, max_age))
                    .cloned()
                    .collect();
                if !missed.is_empty() {
                    recovery.spawn(hourly::fetch(missed));
                }
            }
            let stale_now = market.disconnected
                || (live_clock
                    && cfg
                        .symbols
                        .iter()
                        .any(|sym| !market.fresh(sym, now, max_age)));
            if live_clock && started.elapsed().as_secs() >= max_age as u64 {
                health.set_feed_status(if stale_now {
                    FeedStatus::Stale
                } else {
                    FeedStatus::Connected
                });
                if stale_now && !stale_alerted {
                    emit_alert(&obs_cfg, "stale_feed", "market quotes are stale".into());
                }
                stale_alerted = stale_now;
            }
            let enabled = load_autonomy_enabled(&cfg.db_path);
            if enabled != agent_brain.auto_steer_enabled {
                last_eval = None;
            }
            agent_brain.auto_steer_enabled = enabled;
            let preferences = ledger.load_account_strategies().map_err(db)?;
            let tx = ledger.transaction().map_err(db)?;
            for i in 0..2 {
                let id = PAIRS[0].1[i];
                let target = preferences.get(id).ok_or("missing control account")?;
                if target != &pairs[0].slots[i].requested {
                    agent_brain.note_manual_override(id, target, now.to_rfc3339());
                    last_eval = None;
                }
                for pair in &mut pairs[..2] {
                    pair.slots[i].switch(target, &market, &fx, &ledger, &mut audit)?;
                }
            }
            if last_eval.is_none_or(|t| t.elapsed() >= Duration::from_secs(60)) {
                let mut snap = snapshot(&pairs, &market, &agent_brain);
                for (sym, row) in cfg.symbols.iter().zip(&mut snap.markets) {
                    if !market.fresh(sym, now, max_age) {
                        row.regime = Some(Regime::Stale);
                    }
                }
                decision = agent_brain
                    .evaluate(
                        &snap.markets,
                        &pairs[0].slots[0].active,
                        &pairs[0].slots[1].active,
                        now.to_rfc3339(),
                        true,
                    )
                    .0;
                record_decision(&ledger, &decision)?;
                last_eval = Some(Instant::now());
            }
            for pair in &mut pairs[2..] {
                let was_enabled = pair.enabled;
                pair.enabled = agent_brain.auto_steer_enabled
                    && (pair.name != "local_model" || agent_cfg.local_context);
                pair.final_mark |= was_enabled && !pair.enabled;
                let target = if pair.enabled {
                    targets(&decision, pair.name, now)
                } else {
                    ["paused".into(), "paused".into()]
                };
                for (slot, id) in pair.slots.iter_mut().zip(target) {
                    if id != slot.requested {
                        ledger.set_account_strategy(slot.id, &id).map_err(db)?;
                    }
                    slot.switch(&id, &market, &fx, &ledger, &mut audit)?;
                }
            }
            let mut stuck = 0;
            for pair in &mut pairs {
                for slot in &mut pair.slots {
                    let old = slot
                        .broker
                        .stuck_open_orders(now, chrono::Duration::minutes(5));
                    stuck += old;
                    if live_clock {
                        slot.broker.expire_entries(now);
                        if stale_now {
                            for sym in &cfg.symbols {
                                if !market.fresh(sym, now, max_age) {
                                    slot.broker.cancel_entries(Some(sym.as_str()));
                                }
                            }
                        }
                        if drain(&ledger, &slot.broker, slot.strategy.as_mut())? {
                            slot.save(&ledger)?;
                        }
                    }
                }
            }
            for slot in pairs.iter().flat_map(|p| &p.slots) {
                slot.broker.release_settled();
            }
            health.set_stuck_orders(stuck);
            if stuck > 0 && !stuck_alerted {
                emit_alert(
                    &obs_cfg,
                    "stuck_order",
                    format!("{stuck} stale paper orders"),
                );
            }
            stuck_alerted = stuck > 0;
            tx.commit().map_err(db)?;
        }

        let mut dirty = false;
        let mut closed = false;
        {
            let tx = ledger.transaction().map_err(db)?;
            let receipt = live_clock.then_some(received_at.unwrap_or(now));
            let bars = if let Some(ev) = &incoming {
                let as_of = if !live_clock {
                    proposed_at
                } else if matches!(ev, MarketEvent::Candle { .. }) {
                    Utc::now()
                } else {
                    received_at.unwrap_or(now)
                };
                match market.observe_at(ev, roll, Some((as_of, max_age))) {
                    Ok(bars) => bars,
                    Err(crate::adapter::AdapterError::Desync(reason)) => {
                        tracing::warn!(%reason,"invalid market depth, cancelling entries");
                        for slot in pairs.iter_mut().flat_map(|p| &mut p.slots) {
                            slot.broker.invalidate_market();
                            drain(&ledger, &slot.broker, slot.strategy.as_mut())?;
                            slot.save(&ledger)?;
                        }
                        tx.commit().map_err(db)?;
                        continue;
                    }
                    Err(_) => continue,
                }
            } else {
                Vec::new()
            };
            // Invalid market frames cannot age or expire a resting replay bid.
            at = proposed_at;
            if let Some(MarketEvent::Status { status, .. }) = &incoming {
                health.set_feed_status(*status);
                if *status == FeedStatus::Stale && !stale_alerted {
                    stale_alerted = true;
                    emit_alert(&obs_cfg, "stale_feed", "market data feed stale".into());
                }
                if *status == FeedStatus::Connected {
                    stale_alerted = false;
                }
            }
            if live_clock && incoming.is_some() {
                health.set_feed_latency_ms(Some((now - at).num_milliseconds().max(0) as u64));
            }
            for pair in &mut pairs {
                if incoming
                    .as_ref()
                    .and_then(crate::session::tick)
                    .is_some_and(|(sym, ts, _)| {
                        pair.settled_before_restart
                            .get(sym.as_str())
                            .is_some_and(|last| ts <= *last)
                    })
                {
                    continue;
                }
                let control = pair.name == "control";
                let reporting = pair.report();
                let peers = [pair.slots[1].broker.clone(), pair.slots[0].broker.clone()];
                let mut used = Decimal::ZERO;
                for (slot, peer) in pair.slots.iter_mut().zip(peers) {
                    if let Some(ts) = expiry_at {
                        slot.broker.expire_entries(ts);
                    }
                    if evidence.failed()
                        || kill.is_engaged()
                        || slot.local.is_engaged()
                        || slot.risk.profit_locked
                        || !pair.enabled
                        || bars.iter().any(|bar| bar.gap)
                    {
                        slot.cancel_entries(&ledger)?;
                    }
                    if !reporting {
                        // A newly enabled shadow needs an unbroken snapshot + delta chain.
                        if let Some(ev) = &incoming {
                            if slot.settle(ev, receipt, &peer, &mut used, &ledger, &mut audit)? {
                                return Err("unexpected inactive fill".into());
                            }
                        }
                        continue;
                    }
                    let Some(ev) = &incoming else {
                        continue;
                    };
                    if let MarketEvent::Status { status, .. } = ev {
                        let ks = if control { &mut kill } else { &mut slot.local };
                        match status {
                            FeedStatus::Disconnected => {
                                slot.risk.record_error(ks, &mut audit, &at.to_rfc3339())
                            }
                            FeedStatus::Connected => {
                                slot.risk.set_feed_stale(0, &mut audit, &at.to_rfc3339())
                            }
                            FeedStatus::Stale => {
                                slot.risk
                                    .set_feed_stale(max_age, &mut audit, &at.to_rfc3339())
                            }
                            FeedStatus::Reconnecting => {}
                        }
                        slot.save(&ledger)?;
                    }
                    if !market.disconnected
                        && matches!(
                            ev,
                            MarketEvent::BookSnapshot { .. }
                                | MarketEvent::BookDelta { .. }
                                | MarketEvent::Tick { .. }
                                | MarketEvent::Trade { .. }
                        )
                        && slot.risk.error_streak > 0
                    {
                        slot.risk.record_success();
                        slot.save(&ledger)?;
                    }
                    let filled = slot.settle(ev, receipt, &peer, &mut used, &ledger, &mut audit)?;
                    dirty |= filled;
                    pair.final_mark |= filled && !pair.enabled;
                    if !bars.is_empty() || crate::session::tick(ev).is_some() || dirty {
                        let equity = slot.equity(&market, &fx);
                        let before = (
                            slot.risk.day_peak_equity_gbp,
                            slot.risk.max_intraday_drawdown_bps,
                            slot.risk.profit_locked,
                            slot.risk.daily_loss_halted,
                        );
                        let ks = if control { &mut kill } else { &mut slot.local };
                        slot.risk
                            .update_equity(equity, ks, &mut audit, &at.to_rfc3339());
                        if before
                            != (
                                slot.risk.day_peak_equity_gbp,
                                slot.risk.max_intraday_drawdown_bps,
                                slot.risk.profit_locked,
                                slot.risk.daily_loss_halted,
                            )
                        {
                            slot.save(&ledger)?;
                            save_marks(&ledger, &market)?;
                        }
                        if slot.risk.profit_locked {
                            slot.cancel_entries(&ledger)?;
                        }
                        Execution {
                            journal: Some(&evidence),
                            trace_id: &uuid::Uuid::new_v4().to_string(),
                            l: &ledger,
                            m: &market,
                            fx: &fx,
                            fees: &fee_schedule,
                            allowlist: &allowlist,
                            kill: &kill,
                            audit: &mut audit,
                        }
                        .protective(
                            slot,
                            ev,
                            if live_clock { Utc::now() } else { at },
                        )?;
                    }
                }
            }
            if !prior_kill && kill.is_engaged() {
                if !ledger.latest_kill_switch().map_err(db)?.is_engaged() {
                    ledger
                        .record_kill_switch(&kill, "risk_manager", &mut audit)
                        .map_err(db)?;
                }
                emit_alert(
                    &obs_cfg,
                    "kill_switch",
                    format!("kill switch engaged {}", kill.reason()),
                );
            }
            let mut execution = Execution {
                journal: Some(&evidence),
                trace_id: &uuid::Uuid::new_v4().to_string(),
                l: &ledger,
                m: &market,
                fx: &fx,
                fees: &fee_schedule,
                allowlist: &allowlist,
                kill: &kill,
                audit: &mut audit,
            };
            for bar in &bars {
                let decision_time = if live_clock { Utc::now() } else { at };
                let arrival = if live_clock {
                    received_at.unwrap_or(now)
                } else {
                    at
                };
                if live_clock
                    && (bar.candle.close_time.date_naive() != decision_time.date_naive()
                        || decision_time - bar.candle.close_time
                            > chrono::Duration::seconds(max_age))
                {
                    evidence.in_transaction(
                        &ledger,
                        evidence.missed(&ledger, &bar.candle, arrival, decision_time, "late"),
                    )?;
                    warm_bar(&mut pairs, bar);
                    continue;
                }
                if matches!(
                    evidence.in_transaction(
                        &ledger,
                        evidence.admit(&ledger, bar, &market, arrival, decision_time, max_age)
                    )?,
                    Some(None)
                ) {
                    // A fresh Market can accept an already owned close after a restart.
                    // Keep strategy and router history aligned, never place a second order.
                    warm_bar(&mut pairs, bar);
                    continue;
                }
                execution.bar(
                    decision_time,
                    &mut pairs,
                    bar,
                    spool_queue.as_ref(),
                    meta_client.as_ref(),
                    &mut jobs,
                )?;
                evidence.remember(&ledger, bar)?;
                if evidence.failed() {
                    for slot in pairs.iter_mut().flat_map(|p| &mut p.slots) {
                        slot.cancel_entries(&ledger)?;
                    }
                }
                closed = true;
            }
            for slot in pairs.iter_mut().flat_map(|p| &mut p.slots) {
                execution.flatten(slot, &cfg.symbols, if live_clock { now } else { at })?;
            }
            if dirty || closed {
                save_marks(&ledger, &market)?;
            }
            tx.commit().map_err(db)?;
        }
        if dirty || closed || last_stats.elapsed() >= Duration::from_secs(60) {
            flush!(None);
            for pair in &mut pairs {
                pair.final_mark = false;
            }
            last_stats = Instant::now();
        }
        health.set_kill_switch(kill.is_engaged(), kill.reason().to_owned());
        if timer || dirty || closed || last_telemetry.elapsed() >= Duration::from_secs(1) {
            let positions = pairs
                .iter()
                .flat_map(|p| &p.slots)
                .map(|s| {
                    cfg.symbols
                        .iter()
                        .filter(|sym| s.broker.position_qty(sym.as_str()) > Decimal::ZERO)
                        .count()
                })
                .sum();
            health.set_open_positions(positions);
            health.set_regimes(
                cfg.symbols
                    .iter()
                    .filter_map(|s| market.regime(s).map(|r| (s.to_string(), r)))
                    .collect(),
            );
            evidence.publish(
                &cfg,
                &market,
                if live_clock { Utc::now() } else { at },
                max_age,
            );
            health.set_telemetry(snapshot(&pairs, &market, &agent_brain));
            last_telemetry = Instant::now();
        }
        if audit.events().len() > 20000 {
            audit.retain_recent(10000);
        }
    }
    recovery.shutdown().await;
    while let Some(result) = jobs.join_next().await {
        if let Ok(job) = result {
            let tx = ledger.transaction().map_err(db)?;
            job.record_cost(&ledger, &agent_cfg, api_cost_price_gbp, day)?;
            job.abandon(&ledger)?;
            tx.commit().map_err(db)?;
        }
    }
    save_marks(&ledger, &market)?;
    flush!(cfg.report_dir.as_deref());
    evidence.checked(&ledger, evidence.finish(&ledger, Utc::now()));
    ws_handle.abort();
    let _ = ws_handle.await;
    Ok(())
}

#[cfg(test)]
mod safety_tests {
    use super::*;

    #[test]
    fn replay_clock_rejects_prices_from_yesterday_even_if_another_symbol_advanced_it() {
        let midnight = Utc::now()
            .date_naive()
            .and_hms_opt(0, 0, 0)
            .unwrap()
            .and_utc();
        let age = crate::risk::DailyControlsConfig::default().stale_feed_halt_seconds;
        assert!(expired_price(
            midnight,
            midnight - chrono::Duration::milliseconds(1),
            age
        ));
        assert!(!expired_price(
            midnight + chrono::Duration::seconds(1),
            midnight,
            age
        ));
        assert!(expired_price(
            midnight + chrono::Duration::seconds(age + 1),
            midnight,
            age
        ));
    }

    #[test]
    fn unclosed_candle_cannot_advance_session() {
        let ts = Utc::now();
        let candle = MarketEvent::Candle {
            symbol: Symbol::parse("BTC/GBP").unwrap(),
            interval: CandleInterval::H1,
            open_time: ts,
            close_time: ts + chrono::Duration::hours(1),
            open: Decimal::ONE,
            high: Decimal::ONE,
            low: Decimal::ONE,
            close: Decimal::ONE,
            volume: Decimal::ZERO,
            closed: false,
        };
        assert!(event_timestamp(&candle).is_none());
    }

    #[test]
    fn economic_asset_spans_quotes_accounts_and_resting_bids() {
        let a = PaperFillBroker::new_for_account(
            "strategy_a",
            "paper",
            1000.into(),
            Default::default(),
        );
        let b = PaperFillBroker::new_for_account(
            "strategy_b",
            "paper",
            1000.into(),
            Default::default(),
        );
        let btc = Symbol::parse("BTC/USD").unwrap();
        let mut fx = GbpFxRates::new();
        fx.set(btc.clone(), Decimal::new(8, 1));
        a.rehydrate(
            500.into(),
            HashMap::from([("BTC/USD".into(), 5.into()), ("ETH/GBP".into(), 1.into())]),
            vec![],
            1,
        );
        let marks = HashMap::from([
            ("BTC/USD".into(), 100.into()),
            ("BTC/GBP".into(), 80.into()),
            ("ETH/GBP".into(), 300.into()),
        ]);
        let limits = crate::risk::RiskLimits::scaffold_defaults();
        assert!(limits.permits_base(base_exposure(&[&a, &b], &marks, &fx, &btc).unwrap(), 10000));
        assert!(!limits.permits_base(base_exposure(&[&a, &b], &marks, &fx, &btc).unwrap(), 10001));
        let mut bid =
            crate::broker::OrderRequest::market("b", "BTC/GBP", crate::signal::Side::Buy, "1");
        bid.order_type = crate::broker::OrderType::Limit;
        bid.limit_price = Some(80.into());
        bid.time_in_force = crate::broker::TimeInForce::Gtc;
        b.submit(&bid).unwrap();
        assert!(!limits.permits_base(base_exposure(&[&a, &b], &marks, &fx, &btc).unwrap(), 2001));
        assert!(limits.permits_base(base_exposure(&[&a, &b], &marks, &fx, &btc).unwrap(), 2000));
    }

    #[test]
    fn identical_primary_intents_have_distinct_durable_orders() {
        let ledger = PaperLedger::open_in_memory().unwrap();
        prepare(&ledger).unwrap();
        let mut audit = MemoryAuditLog::new();
        let ks = KillSwitch::clear("fixture").unwrap();
        ledger
            .record_kill_switch(&ks, "fixture", &mut audit)
            .unwrap();
        for acct in ["strategy_a", "strategy_b", "failing"] {
            if acct == "failing" {
                ledger.conn.execute_batch("CREATE TRIGGER fail_ack BEFORE INSERT ON paper_open_orders BEGIN SELECT RAISE(ABORT, 'injected failure'); END;").unwrap();
            }
            ledger.ensure_account(acct, Decimal::from(1000)).unwrap();
            let mut strat = build_strategy("trend_breakout", GbpFxRates::new()).unwrap();
            let mut rm = RiskManager::new(
                crate::risk::RiskLimits::scaffold_defaults(),
                DailyControlsConfig::default(),
                Utc::now().date_naive(),
            );
            let broker = PaperFillBroker::new_for_account(
                acct,
                "paper",
                Decimal::from(1000),
                Default::default(),
            );
            let intent = Intent {
                intent_id: "stra-ent-1".into(),
                symbol: Symbol::parse("BTC/GBP").unwrap(),
                kind: IntentKind::EnterLong,
                order_type: crate::broker::OrderType::Limit,
                limit_price: Some(Decimal::from(100)),
                post_only: false,
                quantity: Decimal::ONE,
                expected_move_bps: 1000,
                candle_close_utc: Utc::now(),
            };
            let ok = submit_intent_to_paper(
                &intent,
                acct,
                strat.as_mut(),
                &Allowlist::example_liquid_crypto(),
                &ks,
                &mut rm,
                &broker,
                &ledger,
                &mut audit,
                &GbpFxRates::new(),
                100,
                Decimal::ZERO,
                Decimal::from(100),
                "test",
                None,
            );
            if acct == "failing" {
                assert!(ok.unwrap_err().contains("injected failure"));
                assert!(broker.open_orders().unwrap().is_empty());
            } else {
                assert!(ok.unwrap());
            }
        }
        assert_eq!(ledger.recover().unwrap().open_orders.len(), 2);
    }
}

#[cfg(test)]
mod replay_clock_tests {
    use super::*;
    use crate::broker::{OrderRequest, OrderType, TimeInForce};
    use crate::signal::Side;
    use chrono::Duration as Delta;

    #[test]
    fn transport_status_cannot_age_replay_bid_or_roll_day() {
        let created = chrono::DateTime::parse_from_rfc3339("2026-01-01T21:00:00Z")
            .unwrap()
            .to_utc();
        let wall = created + Delta::hours(4);
        let broker = PaperFillBroker::new_for_account(
            "strategy_b",
            "paper",
            1000.into(),
            Default::default(),
        );
        let mut bid = OrderRequest::market("resting", "ETH/GBP", Side::Buy, "1");
        bid.order_type = OrderType::Limit;
        bid.limit_price = Some(80.into());
        bid.time_in_force = TimeInForce::Gtc;
        bid.created_at_utc = Some(created);
        broker.submit(&bid).unwrap();

        let status = MarketEvent::Status {
            timestamp: wall,
            status: FeedStatus::Connected,
            detail: "restart".into(),
        };
        let mut at = wall;
        assert_eq!(
            advance_event_clock(Some(&status), false, wall, &mut at),
            None
        );
        at = created;
        let process = |event: &MarketEvent, at: &mut chrono::DateTime<Utc>| {
            if let Some(ts) = advance_event_clock(Some(event), false, wall, at) {
                broker.expire_entries(ts);
            }
            broker.open_orders().unwrap().len()
        };
        assert_eq!(process(&status, &mut at), 1);
        assert_eq!(at.date_naive(), created.date_naive());
        let tick = |seconds| MarketEvent::Tick {
            symbol: Symbol::parse("ETH/GBP").unwrap(),
            timestamp: created + Delta::seconds(seconds),
            bid: 81.into(),
            ask: 83.into(),
            last: 82.into(),
        };
        assert_eq!(process(&tick(70), &mut at), 1);
        assert_eq!(at, created + Delta::seconds(70));
        assert_eq!(process(&tick(40), &mut at), 1);
        assert_eq!(
            at,
            created + Delta::seconds(70),
            "late events cannot rewind replay"
        );
        assert_eq!(process(&tick(300), &mut at), 0);
        assert_eq!(
            advance_event_clock(Some(&status), true, wall + Delta::seconds(1), &mut at),
            Some(wall + Delta::seconds(1))
        );
        assert_eq!(at, wall);
    }
}
