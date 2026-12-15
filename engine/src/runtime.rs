//! 24/7 paper-only runtime supervisor, recovery, and graceful shutdown.

use crate::adapter::{AdapterRegistry, MarketDataAdapter};
use crate::agent_brain::{
    fetch_public_market_intel, load_autonomy_enabled, save_autonomy_enabled, AgentBrain,
    FearGreedReading, NewsHeadline,
};
use crate::agent_client::{
    estimate_api_cost_gbp, filtered_quantity, FeatureSnapshotV1, OpenAiMetaFilterClient,
    SignalDocumentV1, SpoolQueue,
};
use crate::audit::{AuditEvent, MemoryAuditLog};
use crate::config::{
    enforce_scaffold_mode, load_agent_config_yaml, load_allowlist_yaml, load_fees_yaml,
    load_gbp_fx_yaml, load_risk_limits_yaml, AgentConfig, AgentMode, ConfigError, TradingMode,
};
use crate::dataset::PersistedFeatureSnapshotV1;
use crate::domain::{CandleInterval, FeedStatus, MarketEvent, Symbol};
use crate::fx::GbpFxRates;
use crate::indicators::{atr_bps, decimal_text, feature_indicators_map, spread_bps, OhlcBar};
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
use crate::regime::{Regime, RegimeRouter};
use crate::report::{daily_report, render_markdown, DailyDayInput};
use crate::risk::{Allowlist, DailyControlsConfig, ProfitLockMode, RiskManager, SharedOrderBudget};
use crate::strategy::library::{
    build_strategy, default_strategy_for_account, normalize_strategy_id, resolve_strategy_spec,
    strategy_catalog,
};
use crate::strategy::{
    route_intent_to_paper_broker, strategy_configured_event, CandleAggregator, ClosedCandle,
    Intent, IntentKind, Strategy,
};
use crate::transport::{run_public_ws_loop, BackoffPolicy, BookResync, WsTransportConfig};
use chrono::Utc;
use rust_decimal::prelude::ToPrimitive;
use rust_decimal::Decimal;
use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, watch, Mutex};
use tokio::task::JoinHandle;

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
        "autonomous strategy steering ENABLED".to_owned()
    } else {
        "autonomous strategy steering PAUSED (advisory only)".to_owned()
    })
}

fn push_telemetry_candle(
    hist: &mut HashMap<(Symbol, CandleInterval), Vec<ClosedCandle>>,
    candle: &ClosedCandle,
) {
    const MAX_TELEMETRY_CANDLES: usize = 60;
    let list = hist
        .entry((candle.symbol.clone(), candle.interval))
        .or_default();
    if list.last().is_some_and(|c| c.open_time >= candle.open_time) {
        return;
    }
    list.push(candle.clone());
    if list.len() > MAX_TELEMETRY_CANDLES {
        let drop_n = list.len() - MAX_TELEMETRY_CANDLES;
        list.drain(..drop_n);
    }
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
    last_prices: &HashMap<String, Decimal>,
    best_quotes: &HashMap<String, (Decimal, Decimal)>,
    spreads: &HashMap<Symbol, Decimal>,
    routers: &HashMap<Symbol, RegimeRouter>,
    bars: &HashMap<(Symbol, CandleInterval), Vec<OhlcBar>>,
    candle_history: &HashMap<(Symbol, CandleInterval), Vec<ClosedCandle>>,
    active_slots: &[(&str, &str, &dyn Strategy)],
    agent_brain: Option<&AgentBrain>,
) -> TelemetrySnapshot {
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
            let regime = routers.get(sym).map(RegimeRouter::current);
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

#[allow(clippy::too_many_arguments)]
fn maybe_hot_swap_slot(
    acct: &str,
    db_strategies: &HashMap<String, String>,
    active_id: &mut String,
    primary: &mut Box<dyn Strategy>,
    shadow: &mut Box<dyn Strategy>,
    fx: &GbpFxRates,
    hot_swap_seq: &mut u64,
    candle_history: &HashMap<(Symbol, CandleInterval), Vec<ClosedCandle>>,
    ledger: &PaperLedger,
    audit: &mut MemoryAuditLog,
) -> bool {
    let Some(raw) = db_strategies.get(acct) else {
        return false;
    };
    let Some(new_id) = normalize_strategy_id(raw) else {
        return false;
    };
    if new_id == active_id.as_str() {
        return false;
    }
    let Ok(mut new_primary) = build_strategy(new_id, fx.clone()) else {
        return false;
    };
    let Ok(mut new_shadow) = build_strategy(new_id, fx.clone()) else {
        return false;
    };

    new_primary.rehydrate_symbol_states(primary.symbol_states());
    new_shadow.rehydrate_symbol_states(shadow.symbol_states());
    new_primary.seed_seq(*hot_swap_seq);
    new_shadow.seed_seq(*hot_swap_seq);
    *hot_swap_seq = hot_swap_seq.saturating_add(1_000);

    let mut replay: Vec<&ClosedCandle> = candle_history.values().flat_map(|v| v.iter()).collect();
    replay.sort_by_key(|c| c.open_time);
    for c in replay {
        new_primary.warmup_candle(c);
        new_shadow.warmup_candle(c);
    }

    let old_id = active_id.clone();
    *primary = new_primary;
    *shadow = new_shadow;
    *active_id = new_id.to_owned();
    audit.append(strategy_configured_event(
        primary.as_ref(),
        Utc::now().to_rfc3339(),
    ));
    persist_strategy_states(ledger, acct, primary.as_ref());
    persist_strategy_states(ledger, shadow_account_for(acct), shadow.as_ref());
    tracing::info!(
        account = acct,
        old_strategy = %old_id,
        new_strategy = new_id,
        "hot-swapped active strategy"
    );
    true
}

/// Event UTC timestamp used for daily rollover and stuck-order age checks.
fn event_timestamp(ev: &MarketEvent) -> Option<chrono::DateTime<Utc>> {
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

async fn emit_alert(cfg: &ObservabilityConfig, alert_type: &str, message: String) {
    if let Err(err) = send_alert(cfg, alert_type, &message).await {
        tracing::warn!(error = %err, alert_type, "alert webhook delivery failed; continuing");
    }
}

/// Flush one UTC day's equity snapshot, risk state, daily_stats, and optional
/// JSON/Markdown report for every account. Called on UTC rollover and shutdown.
#[allow(clippy::too_many_arguments)]
async fn flush_day_stats(
    ledger: &Arc<Mutex<PaperLedger>>,
    report_dir: Option<&Path>,
    accounts: &[(&str, &PaperFillBroker, &RiskManager, &dyn Strategy)],
    last_prices: &HashMap<String, Decimal>,
    fx: &GbpFxRates,
    day: chrono::NaiveDate,
    starting_equity: Decimal,
    stale_feed_seconds: u64,
    uptime_seconds: u64,
) -> Result<(), String> {
    let l = ledger.lock().await;
    let tx = l.transaction().map_err(|e| e.to_string())?;
    for &(acct, brk, rm, strat) in accounts {
        let eq = brk.quote_cash() + open_exposure_gbp(brk, last_prices, fx);
        l.record_equity_snapshot(acct, eq)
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
        let accounting = l.day_accounting(acct, day).map_err(|e| e.to_string())?;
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
        for &(acct, ..) in accounts {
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
fn day_pnl_bps_from_open(equity: Decimal, day_open: Decimal) -> i64 {
    if day_open > Decimal::ZERO {
        ((equity - day_open) * Decimal::new(10_000, 0) / day_open)
            .to_i64()
            .unwrap_or(0)
    } else {
        0
    }
}

/// Persist all per-symbol trade states for one account.
fn persist_strategy_states(ledger: &PaperLedger, acct: &str, strat: &dyn Strategy) {
    for (sym, state) in strat.symbol_states() {
        let _ = ledger.save_strategy_state(acct, sym.as_str(), &state);
    }
}

/// Mark-to-market open position exposure for one account in GBP.
fn open_exposure_gbp(
    broker: &PaperFillBroker,
    last_prices: &HashMap<String, Decimal>,
    fx: &GbpFxRates,
) -> Decimal {
    last_prices
        .iter()
        .map(|(s, p)| {
            let fxr = Symbol::parse(s)
                .map(|sym| fx.gbp_per_quote_unit(&sym))
                .unwrap_or(Decimal::ONE);
            broker.position_qty(s) * *p * fxr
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
                    .map(|sym| fx.gbp_per_quote_unit(&sym))
                    .unwrap_or(Decimal::ONE);
                total += remaining * price * fxr;
            }
        }
    }
    total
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
) -> bool {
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
        .to_i64()
        .unwrap_or(0)
        .max(0);
    let not_pence = fx
        .gbp_pence(
            &scoped_intent.symbol,
            scoped_intent.quantity,
            reference_price,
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
            if let Err(err) = recorded {
                tracing::warn!(trace_id = trace_id, account = acct, error = %err, "order ledger write failed");
            }
            let _ = ledger.save_risk_state(acct, rm);
            persist_strategy_states(ledger, acct, strat);
            true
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
            let _ = ledger.record_intent_rejection(acct, &scoped_intent, code, &reason);
            let _ = ledger.save_risk_state(acct, rm);
            persist_strategy_states(ledger, acct, strat);
            false
        }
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
    if let Ok(open_orders) = crate::broker::Broker::open_orders(broker) {
        for ord in open_orders {
            if ord.side == crate::signal::Side::Buy {
                let _ = crate::broker::Broker::cancel(broker, &ord.broker_order_id);
            }
        }
    }
    for c in broker.take_cancelled_orders() {
        if let Ok(sym) = Symbol::parse(&c.symbol) {
            let kind = match c.side {
                crate::signal::Side::Buy => crate::strategy::IntentKind::EnterLong,
                crate::signal::Side::Sell => crate::strategy::IntentKind::ExitLong,
            };
            strat.on_cancel(&sym, kind);
        }
        let _ = ledger.record_order_cancelled(&c.broker_order_id);
    }

    let mut submitted = 0;
    for sym in symbols {
        let pos = broker.position_qty(sym.as_str());
        if pos <= Decimal::ZERO || strat.has_pending_exit(sym) {
            continue;
        }
        let intent = Intent {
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
        };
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
        );
        if ok {
            strat.on_force_exit(sym);
            submitted += 1;
        }
    }
    persist_strategy_states(ledger, acct, strat);
    submitted
}

/// Process one shadow account on a closed candle: keep its own strategy state
/// and exits isolated, and copy a control entry through the meta filter into
/// the shadow broker only. Shadow fills never touch control accounts, and a
/// filter block writes an audited rejection with no shadow order.
#[allow(clippy::too_many_arguments)]
async fn process_shadow_candle(
    account_id: &str,
    utc_date: chrono::NaiveDate,
    candle: &ClosedCandle,
    regime: Regime,
    shadow_broker: &PaperFillBroker,
    shadow_brokers: &[&PaperFillBroker],
    shadow_rm: &mut RiskManager,
    shadow_strat: &mut dyn Strategy,
    shadow_local_ks: &mut KillSwitch,
    control_entry: Option<&(Intent, FeatureSnapshotV1)>,
    meta_client: Option<&OpenAiMetaFilterClient>,
    agent_cfg: &AgentConfig,
    api_cost_price_gbp: Decimal,
    fee_tier: &str,
    allowlist: &Allowlist,
    global_kill_switch: &KillSwitch,
    ledger: &Arc<Mutex<PaperLedger>>,
    audit: &mut MemoryAuditLog,
    fx: &GbpFxRates,
    last_prices: &HashMap<String, Decimal>,
    rt_cost_bps: i64,
    trace_id: &str,
) {
    let open_exp = open_exposure_gbp(shadow_broker, last_prices, fx);
    let equity = shadow_broker.quote_cash() + open_exp;
    shadow_rm.on_utc_date(candle.close_time.date_naive(), equity);
    shadow_rm.update_equity(
        equity,
        shadow_local_ks,
        audit,
        &candle.close_time.to_rfc3339(),
    );
    let pos = shadow_broker.position_qty(candle.symbol.as_str());
    let shadow_self_intent = shadow_strat.on_closed_candle(candle, regime, pos, equity);
    let will_copy = meta_client.is_some() && control_entry.is_some();
    let mut submitted_exit = false;
    if let Some(si) = shadow_self_intent {
        match si.kind {
            IntentKind::EnterLong => {
                // The shadow path never invents entries; only copied control
                // entry decisions may become shadow orders.
                if !will_copy {
                    shadow_strat.on_reject(&si.symbol, si.kind);
                }
            }
            IntentKind::ExitLong | IntentKind::ReduceLong => {
                let shadow_open_exp = process_open_exposure_gbp(shadow_brokers, last_prices, fx);
                let l = ledger.lock().await;
                submit_intent_to_paper(
                    &si,
                    account_id,
                    shadow_strat,
                    allowlist,
                    global_kill_switch,
                    shadow_rm,
                    shadow_broker,
                    &l,
                    audit,
                    fx,
                    rt_cost_bps,
                    shadow_open_exp,
                    candle.close,
                    trace_id,
                    None,
                );
                submitted_exit = true;
            }
        }
    }

    if !submitted_exit {
        if let (Some(client), Some((control_intent, snapshot))) = (meta_client, control_entry) {
            let mut intent = control_intent.clone();
            let snap = snapshot.clone();
            let mut meta_filter_json: Option<String> = None;
            let mut blocked_detail: Option<String> = None;
            match client.evaluate_with_usage(&snap).await {
                Ok(eval) => {
                    let cost = estimate_api_cost_gbp(eval.usage, api_cost_price_gbp);
                    {
                        let l = ledger.lock().await;
                        if let Err(err) = l.record_api_cost(
                            account_id,
                            utc_date,
                            &agent_cfg.api_cost_label,
                            eval.usage.prompt_tokens,
                            eval.usage.completion_tokens,
                            cost,
                        ) {
                            tracing::warn!(
                                trace_id = trace_id,
                                account = account_id,
                                error = %err,
                                "api cost ledger write failed"
                            );
                        }
                    }
                    let response_json = serde_json::to_string(&eval.response).unwrap_or_default();
                    meta_filter_json = Some(response_json);
                    match filtered_quantity(intent.quantity, &eval.response) {
                        Ok(Some(qty)) => intent.quantity = qty,
                        Ok(None) => blocked_detail = Some(eval.response.rationale.clone()),
                        Err(err) => {
                            tracing::warn!(
                                trace_id = trace_id,
                                account = account_id,
                                error = %err,
                                "meta_filter response invalid; flat decision with no entry"
                            );
                            blocked_detail = Some(format!("invalid meta_filter response: {err}"));
                        }
                    }
                }
                Err(err) => {
                    tracing::warn!(
                        trace_id = trace_id,
                        account = account_id,
                        error = %err,
                        "meta_filter failed; flat decision with no entry"
                    );
                    blocked_detail = Some(format!("meta_filter failed: {err}"));
                }
            }

            if let Some(detail) = blocked_detail {
                let l = ledger.lock().await;
                let _ = l.record_intent_rejection(account_id, &intent, "meta_filter_veto", &detail);
                audit.append(AuditEvent::RiskRejection {
                    signal_id: intent.intent_id.clone(),
                    rejected_at_utc: intent.candle_close_utc.to_rfc3339(),
                    code: "meta_filter_veto".to_owned(),
                });
                shadow_strat.on_reject(&intent.symbol, intent.kind);
                let _ = l.save_risk_state(account_id, shadow_rm);
                persist_strategy_states(&l, account_id, shadow_strat);
                tracing::info!(
                    trace_id = trace_id,
                    account = account_id,
                    reason = %detail,
                    "meta_filter blocked entry"
                );
            } else {
                let entry_feature = match PersistedFeatureSnapshotV1::new(snap, fee_tier.to_owned())
                    .to_json_string()
                {
                    Ok(json) => Some(EntryFeatureRecord {
                        feature_id: uuid::Uuid::new_v4().to_string(),
                        feature_schema_version: 1,
                        feature_snapshot_json: json,
                        meta_filter_json,
                        recorded_at_utc: intent.candle_close_utc,
                    }),
                    Err(err) => {
                        tracing::warn!(
                            trace_id = trace_id,
                            account = account_id,
                            error = %err,
                            "shadow feature snapshot serialization failed"
                        );
                        None
                    }
                };
                let shadow_open_exp = process_open_exposure_gbp(shadow_brokers, last_prices, fx);
                let l = ledger.lock().await;
                submit_intent_to_paper(
                    &intent,
                    account_id,
                    shadow_strat,
                    allowlist,
                    global_kill_switch,
                    shadow_rm,
                    shadow_broker,
                    &l,
                    audit,
                    fx,
                    rt_cost_bps,
                    shadow_open_exp,
                    candle.close,
                    trace_id,
                    entry_feature.as_ref(),
                );
            }
        }
    }

    let l = ledger.lock().await;
    persist_strategy_states(&l, account_id, shadow_strat);
}

/// Intra-bar protective exit handling for one isolated shadow account.
#[allow(clippy::too_many_arguments)]
async fn process_shadow_tick(
    account_id: &str,
    tick_sym: &Symbol,
    tick_ts: chrono::DateTime<Utc>,
    tick_px: Decimal,
    shadow_broker: &PaperFillBroker,
    shadow_brokers: &[&PaperFillBroker],
    shadow_rm: &mut RiskManager,
    shadow_strat: &mut dyn Strategy,
    shadow_local_ks: &mut KillSwitch,
    allowlist: &Allowlist,
    global_kill_switch: &KillSwitch,
    ledger: &Arc<Mutex<PaperLedger>>,
    audit: &mut MemoryAuditLog,
    fx: &GbpFxRates,
    last_prices: &HashMap<String, Decimal>,
    rt_cost_bps: i64,
    trace_id: &str,
) {
    let open_exp = open_exposure_gbp(shadow_broker, last_prices, fx);
    let equity = shadow_broker.quote_cash() + open_exp;
    shadow_rm.on_utc_date(tick_ts.date_naive(), equity);
    shadow_rm.update_equity(equity, shadow_local_ks, audit, &tick_ts.to_rfc3339());
    let pos = shadow_broker.position_qty(tick_sym.as_str());
    if let Some(intent) = shadow_strat.on_tick(tick_sym, tick_px, pos, tick_ts) {
        let shadow_open_exp = process_open_exposure_gbp(shadow_brokers, last_prices, fx);
        let l = ledger.lock().await;
        submit_intent_to_paper(
            &intent,
            account_id,
            shadow_strat,
            allowlist,
            global_kill_switch,
            shadow_rm,
            shadow_broker,
            &l,
            audit,
            fx,
            rt_cost_bps,
            shadow_open_exp,
            tick_px,
            trace_id,
            None,
        );
    }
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
    mut shutdown_rx: watch::Receiver<bool>,
) -> Result<(), String> {
    let _ = validate_env_mode().map_err(|e| e.to_string())?;
    if cfg.live {
        return Err(refuse_live_startup(&cfg));
    }
    init_json_tracing();
    let _db_lease = LedgerLease::try_acquire(&cfg.db_path).map_err(|e| e.to_string())?;

    let (limits, allowlist_rel) =
        load_risk_limits_yaml(&cfg.risk_config_path).map_err(|e| e.to_string())?;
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
    let allowlist = load_allowlist_yaml(&allowlist_path).map_err(|e| e.to_string())?;
    if cfg.venue != "binance" {
        for sym in &cfg.symbols {
            if !allowlist.contains(sym.as_str()) {
                return Err(format!("symbol {} is not in allowlist", sym.as_str()));
            }
        }
    }
    let fees_map = load_fees_yaml(&cfg.fees_config_path).map_err(|e| e.to_string())?;
    let fee_schedule = fees_map.get(&cfg.venue).cloned().unwrap_or_default();
    let agent_cfg: AgentConfig = if cfg.agent_config_path.exists() {
        load_agent_config_yaml(&cfg.agent_config_path).map_err(|e| e.to_string())?
    } else {
        AgentConfig::default()
    };

    // GBP FX rates for non-GBP symbols; a missing file is identity (1:1).
    let fx = if cfg.fx_config_path.exists() {
        load_gbp_fx_yaml(&cfg.fx_config_path).map_err(|e| e.to_string())?
    } else {
        GbpFxRates::new()
    };

    let obs_cfg = ObservabilityConfig {
        health_bind: cfg.health_bind,
        alert_webhook_url: cfg.alert_webhook_url.clone(),
    };
    let health = HealthState::new();
    let _health_addr =
        serve_health_endpoint_with_state(obs_cfg.clone(), shutdown_rx.clone(), health.clone())
            .await?;

    let ledger = Arc::new(Mutex::new(
        PaperLedger::open(&cfg.db_path).map_err(|e| e.to_string())?,
    ));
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

    let mut active_id_a = default_strategy_for_account("strategy_a").to_owned();
    let mut active_id_b = default_strategy_for_account("strategy_b").to_owned();

    let broker_a = Arc::new(PaperFillBroker::new_for_account(
        "strategy_a",
        &cfg.venue,
        starting_equity,
        fee_schedule.clone(),
    ));
    let broker_b = Arc::new(PaperFillBroker::new_for_account(
        "strategy_b",
        &cfg.venue,
        starting_equity,
        fee_schedule.clone(),
    ));
    let broker_a_shadow = Arc::new(PaperFillBroker::new_for_account(
        STRATEGY_A_SHADOW_ACCOUNT,
        &cfg.venue,
        starting_equity,
        fee_schedule.clone(),
    ));
    let broker_b_shadow = Arc::new(PaperFillBroker::new_for_account(
        STRATEGY_B_SHADOW_ACCOUNT,
        &cfg.venue,
        starting_equity,
        fee_schedule.clone(),
    ));
    for broker in [&broker_a, &broker_b, &broker_a_shadow, &broker_b_shadow] {
        broker.set_gbp_fx_rates(fx.clone());
    }
    for sym in &cfg.symbols {
        let meta = adapter
            .default_instrument_meta(sym)
            .map_err(|e| e.to_string())?;
        broker_a.register_instrument(meta.clone());
        broker_b.register_instrument(meta.clone());
        broker_a_shadow.register_instrument(meta.clone());
        broker_b_shadow.register_instrument(meta);
    }

    let shared_order_budget = Arc::new(SharedOrderBudget::new());
    let mut rm_a = RiskManager::new(limits, controls, today);
    let mut rm_b = RiskManager::new(limits, controls, today);
    let mut rm_a_shadow = RiskManager::new(limits, controls, today);
    let mut rm_b_shadow = RiskManager::new(limits, controls, today);
    rm_a.attach_shared_order_budget(Arc::clone(&shared_order_budget));
    rm_b.attach_shared_order_budget(Arc::clone(&shared_order_budget));
    let mut shadow_ks_a = KillSwitch::clear("shadow local").map_err(|e| e.to_string())?;
    let mut shadow_ks_b = KillSwitch::clear("shadow local").map_err(|e| e.to_string())?;
    let mut kill_switch;

    let mut strat_a: Box<dyn Strategy>;
    let mut strat_b: Box<dyn Strategy>;
    let mut strat_a_shadow: Box<dyn Strategy>;
    let mut strat_b_shadow: Box<dyn Strategy>;
    let mut hot_swap_seq: u64;

    {
        let l = ledger.lock().await;
        for acct in [
            "strategy_a",
            "strategy_b",
            STRATEGY_A_SHADOW_ACCOUNT,
            STRATEGY_B_SHADOW_ACCOUNT,
        ] {
            l.ensure_account(acct, starting_equity)
                .map_err(|e| e.to_string())?;
        }
        let db_strategies = l.load_account_strategies().map_err(|e| e.to_string())?;
        if let Some(raw_a) = db_strategies.get("strategy_a") {
            if let Some(canon_a) = normalize_strategy_id(raw_a) {
                active_id_a = canon_a.to_owned();
            }
            if raw_a != &active_id_a {
                l.set_account_strategy("strategy_a", &active_id_a)
                    .map_err(|e| e.to_string())?;
            }
        }
        if let Some(raw_b) = db_strategies.get("strategy_b") {
            if let Some(canon_b) = normalize_strategy_id(raw_b) {
                active_id_b = canon_b.to_owned();
            }
            if raw_b != &active_id_b {
                l.set_account_strategy("strategy_b", &active_id_b)
                    .map_err(|e| e.to_string())?;
            }
        }
        strat_a = build_strategy(&active_id_a, fx.clone())?;
        strat_b = build_strategy(&active_id_b, fx.clone())?;
        strat_a_shadow = build_strategy(&active_id_a, fx.clone())?;
        strat_b_shadow = build_strategy(&active_id_b, fx.clone())?;

        let rec = l.recover().map_err(|e| e.to_string())?;
        kill_switch = rec.kill_switch;
        hot_swap_seq = rec.next_seq.saturating_add(1_000);

        let cash_of = |acct: &str| {
            rec.accounts
                .iter()
                .find(|(id, _)| id == acct)
                .map_or(starting_equity, |(_, c)| *c)
        };
        let pos_of = |acct: &str| -> HashMap<String, Decimal> {
            rec.positions
                .iter()
                .filter(|(a, _, _)| a == acct)
                .map(|(_, s, q)| (s.clone(), *q))
                .collect()
        };
        let open_of = |acct: &str| -> Vec<_> {
            rec.open_orders
                .iter()
                .filter(|o| o.account_id == acct)
                .cloned()
                .collect()
        };

        broker_a.rehydrate(
            cash_of("strategy_a"),
            pos_of("strategy_a"),
            open_of("strategy_a"),
            rec.next_seq,
        );
        broker_b.rehydrate(
            cash_of("strategy_b"),
            pos_of("strategy_b"),
            open_of("strategy_b"),
            rec.next_seq,
        );
        broker_a_shadow.rehydrate(
            cash_of(STRATEGY_A_SHADOW_ACCOUNT),
            pos_of(STRATEGY_A_SHADOW_ACCOUNT),
            open_of(STRATEGY_A_SHADOW_ACCOUNT),
            rec.next_seq,
        );
        broker_b_shadow.rehydrate(
            cash_of(STRATEGY_B_SHADOW_ACCOUNT),
            pos_of(STRATEGY_B_SHADOW_ACCOUNT),
            open_of(STRATEGY_B_SHADOW_ACCOUNT),
            rec.next_seq,
        );
        l.load_risk_state("strategy_a", &mut rm_a)
            .map_err(|e| e.to_string())?;
        l.load_risk_state("strategy_b", &mut rm_b)
            .map_err(|e| e.to_string())?;
        l.load_risk_state(STRATEGY_A_SHADOW_ACCOUNT, &mut rm_a_shadow)
            .map_err(|e| e.to_string())?;
        l.load_risk_state(STRATEGY_B_SHADOW_ACCOUNT, &mut rm_b_shadow)
            .map_err(|e| e.to_string())?;
        let seed_date = rm_a
            .current_utc_date
            .max(rm_b.current_utc_date)
            .max(rm_a_shadow.current_utc_date)
            .max(rm_b_shadow.current_utc_date);
        let seeded_orders = rm_a.orders_today.max(rm_b.orders_today);
        shared_order_budget.seed(seed_date, seeded_orders);
        rm_a.orders_today = seeded_orders;
        rm_b.orders_today = seeded_orders;
        for (acct, strat) in [
            ("strategy_a", strat_a.as_mut()),
            ("strategy_b", strat_b.as_mut()),
            (STRATEGY_A_SHADOW_ACCOUNT, strat_a_shadow.as_mut()),
            (STRATEGY_B_SHADOW_ACCOUNT, strat_b_shadow.as_mut()),
        ] {
            let states = l.load_strategy_states(acct).map_err(|e| e.to_string())?;
            strat.rehydrate_symbol_states(states);
            strat.seed_seq(rec.next_seq);
        }
    }

    health.set_kill_switch(kill_switch.is_engaged(), kill_switch.reason().to_owned());
    let initial_stuck = broker_a.stuck_open_orders(Utc::now(), chrono::Duration::minutes(5))
        + broker_b.stuck_open_orders(Utc::now(), chrono::Duration::minutes(5))
        + broker_a_shadow.stuck_open_orders(Utc::now(), chrono::Duration::minutes(5))
        + broker_b_shadow.stuck_open_orders(Utc::now(), chrono::Duration::minutes(5));
    health.set_stuck_orders(initial_stuck);
    if initial_stuck > 0 {
        emit_alert(
            &obs_cfg,
            "stuck_order",
            format!("{initial_stuck} recovered open paper order(s) older than 5 minutes"),
        )
        .await;
    }
    let subscribe_frames = adapter
        .subscribe_messages(&cfg.symbols, &cfg.intervals)
        .map_err(|e| e.to_string())?;
    let ws_url = cfg
        .ws_url_override
        .clone()
        .unwrap_or_else(|| adapter.ws_url().to_owned());

    let (ev_tx, mut ev_rx) = mpsc::channel::<MarketEvent>(256);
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
                run_public_ws_loop(ws_cfg, adapter, ev_tx, srx).await;
                Ok(())
            }
        },
    );

    agent_cfg.validate_api_cost().map_err(|e| e.to_string())?;
    let api_cost_price_gbp = agent_cfg.api_cost_price_gbp().map_err(|e| e.to_string())?;
    let meta_client = if agent_cfg.mode == AgentMode::MetaFilter {
        Some(OpenAiMetaFilterClient::new(agent_cfg.clone()).map_err(|e| e.to_string())?)
    } else {
        None
    };
    let shadow_active = meta_client.is_some();
    let spool_queue = if agent_cfg.mode == AgentMode::Spool {
        let queue = SpoolQueue::default_dir(agent_cfg.resolved_spool_dir());
        if let Err(err) = queue.recover() {
            tracing::warn!(error = %err, "spool recovery failed; continuing fail-open");
        }
        Some(queue)
    } else {
        None
    };

    // Regime is judged per symbol: one router and one spread sample each.
    let mut routers: HashMap<Symbol, RegimeRouter> = HashMap::new();
    let mut spreads: HashMap<Symbol, Decimal> = HashMap::new();
    let mut best_quotes: HashMap<String, (Decimal, Decimal)> = HashMap::new();
    let mut feed_stale = false;
    let mut bars: HashMap<(Symbol, CandleInterval), Vec<OhlcBar>> = HashMap::new();
    let mut candle_history: HashMap<(Symbol, CandleInterval), Vec<ClosedCandle>> = HashMap::new();
    let mut last_prices: HashMap<String, Decimal> = HashMap::new();
    // Seed marks for rehydrated open positions from the persisted fill price
    // so an unrelated symbol's first event cannot mark a position at zero and
    // trip the intraday drawdown halt before its own market price arrives.
    for (sym, state) in strat_a
        .symbol_states()
        .into_iter()
        .chain(strat_b.symbol_states())
        .chain(strat_a_shadow.symbol_states())
        .chain(strat_b_shadow.symbol_states())
    {
        if let Some(entry) = state.entry_price {
            last_prices.entry(sym.as_str().to_owned()).or_insert(entry);
        }
    }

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
                                last_prices.insert(c.symbol.as_str().to_owned(), c.close);
                                let iv_bars =
                                    bars.entry((c.symbol.clone(), c.interval)).or_default();
                                crate::indicators::push_capped(iv_bars, c.as_bar());
                                push_telemetry_candle(&mut candle_history, &c);
                                if iv == CandleInterval::M5 {
                                    let adx_v = crate::indicators::adx(iv_bars, 14)
                                        .unwrap_or(Decimal::new(20, 0));
                                    let atr_v = atr_bps(iv_bars, 14).unwrap_or(Decimal::ZERO);
                                    let router = routers.entry(c.symbol.clone()).or_default();
                                    let _ = router.update(adx_v, atr_v, Decimal::ZERO, false);
                                }
                                strat_a.warmup_candle(&c);
                                strat_b.warmup_candle(&c);
                                strat_a_shadow.warmup_candle(&c);
                                strat_b_shadow.warmup_candle(&c);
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
            health.set_regimes(
                routers
                    .iter()
                    .map(|(symbol, router)| (symbol.as_str().to_owned(), router.current()))
                    .collect(),
            );
        }
    }

    let mut audit = MemoryAuditLog::new();
    let mut h1_rollup = crate::strategy::H1Rollup::default();
    let mut current_day = today;
    let started_at = Instant::now();
    let mut last_event_at: Option<Instant> = None;
    let mut last_telemetry_at = Instant::now();
    let mut stale_feed_seconds: u64 = 0;
    let mut stale_alerted = false;
    let mut stuck_alerted = false;
    let start_ts = Utc::now().to_rfc3339();
    audit.append(strategy_configured_event(
        strat_a.as_ref(),
        start_ts.clone(),
    ));
    audit.append(strategy_configured_event(strat_b.as_ref(), start_ts));
    let rt_cost_bps = fee_schedule.round_trip_cost_bps();

    health.set_live_candle_rest(cfg.venue == "kraken" && cfg.ws_url_override.is_none());
    let analyst_mode = if agent_cfg.mode == AgentMode::MetaFilter {
        format!("Built-in Analyst + Meta-Filter ({})", agent_cfg.model)
    } else {
        "Built-in Market & News Analyst".to_owned()
    };
    let mut agent_brain = AgentBrain::new(load_autonomy_enabled(&cfg.db_path), analyst_mode);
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
    let mut brain_tick_counter: u64 = 0;

    // Persist an initial equity snapshot + daily_stats row and publish initial
    // telemetry so ballast-tui displays live equity and warmed charts immediately.
    {
        let mut init_accounts: Vec<(&str, &PaperFillBroker, &RiskManager, &dyn Strategy)> = vec![
            ("strategy_a", &broker_a, &rm_a, strat_a.as_ref()),
            ("strategy_b", &broker_b, &rm_b, strat_b.as_ref()),
        ];
        if shadow_active {
            init_accounts.push((
                STRATEGY_A_SHADOW_ACCOUNT,
                &broker_a_shadow,
                &rm_a_shadow,
                strat_a_shadow.as_ref(),
            ));
            init_accounts.push((
                STRATEGY_B_SHADOW_ACCOUNT,
                &broker_b_shadow,
                &rm_b_shadow,
                strat_b_shadow.as_ref(),
            ));
        }
        flush_day_stats(
            &ledger,
            None,
            &init_accounts,
            &last_prices,
            &fx,
            current_day,
            starting_equity,
            stale_feed_seconds,
            0,
        )
        .await?;
    }
    let initial_snap = build_telemetry_snapshot(
        &cfg.venue,
        &cfg.symbols,
        &last_prices,
        &best_quotes,
        &spreads,
        &routers,
        &bars,
        &candle_history,
        &[
            ("strategy_a", active_id_a.as_str(), strat_a.as_ref()),
            ("strategy_b", active_id_b.as_str(), strat_b.as_ref()),
        ],
        None,
    );
    let _ = agent_brain.evaluate(
        &initial_snap.markets,
        &active_id_a,
        &active_id_b,
        Utc::now().to_rfc3339(),
        false,
    );
    let mut initial_snap = initial_snap;
    initial_snap.agent_brain = Some(agent_brain.snapshot());
    health.set_telemetry(initial_snap);

    let mut ks_poll_tick = tokio::time::interval(Duration::from_secs(1));
    ks_poll_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    ks_poll_tick.tick().await;

    loop {
        tokio::select! {
            _ = shutdown_rx.changed() => {
                if *shutdown_rx.borrow() {
                    break;
                }
            }
            Some((fng, headlines)) = intel_rx.recv() => {
                agent_brain.update_intel(fng, headlines, Utc::now().to_rfc3339());
                let snap = build_telemetry_snapshot(
                    &cfg.venue,
                    &cfg.symbols,
                    &last_prices,
                    &best_quotes,
                    &spreads,
                    &routers,
                    &bars,
                    &candle_history,
                    &[
                        ("strategy_a", active_id_a.as_str(), strat_a.as_ref()),
                        ("strategy_b", active_id_b.as_str(), strat_b.as_ref()),
                    ],
                    None,
                );
                let (_, steer) = agent_brain.evaluate(
                    &snap.markets,
                    &active_id_a,
                    &active_id_b,
                    Utc::now().to_rfc3339(),
                    true,
                );
                if let Some((target_a, target_b)) = steer {
                    let l = ledger.lock().await;
                    let _ = l.set_account_strategy("strategy_a", &target_a);
                    let _ = l.set_account_strategy("strategy_b", &target_b);
                    if let Ok(db_strategies) = l.load_account_strategies() {
                        maybe_hot_swap_slot(
                            "strategy_a",
                            &db_strategies,
                            &mut active_id_a,
                            &mut strat_a,
                            &mut strat_a_shadow,
                            &fx,
                            &mut hot_swap_seq,
                            &candle_history,
                            &l,
                            &mut audit,
                        );
                        maybe_hot_swap_slot(
                            "strategy_b",
                            &db_strategies,
                            &mut active_id_b,
                            &mut strat_b,
                            &mut strat_b_shadow,
                            &fx,
                            &mut hot_swap_seq,
                            &candle_history,
                            &l,
                            &mut audit,
                        );
                    }
                }
                let mut snap = build_telemetry_snapshot(
                    &cfg.venue,
                    &cfg.symbols,
                    &last_prices,
                    &best_quotes,
                    &spreads,
                    &routers,
                    &bars,
                    &candle_history,
                    &[
                        ("strategy_a", active_id_a.as_str(), strat_a.as_ref()),
                        ("strategy_b", active_id_b.as_str(), strat_b.as_ref()),
                    ],
                    Some(&agent_brain),
                );
                snap.agent_brain = Some(agent_brain.snapshot());
                health.set_telemetry(snap);
                last_telemetry_at = Instant::now();
            }
            _ = ks_poll_tick.tick() => {
                brain_tick_counter = brain_tick_counter.saturating_add(1);
                let autonomy_now = load_autonomy_enabled(&cfg.db_path);
                let autonomy_changed = autonomy_now != agent_brain.auto_steer_enabled;
                agent_brain.auto_steer_enabled = autonomy_now;

                let mut strategy_swapped = false;
                {
                    let l = ledger.lock().await;
                    if let Ok(db_strategies) = l.load_account_strategies() {
                        let swapped_a = maybe_hot_swap_slot(
                            "strategy_a",
                            &db_strategies,
                            &mut active_id_a,
                            &mut strat_a,
                            &mut strat_a_shadow,
                            &fx,
                            &mut hot_swap_seq,
                            &candle_history,
                            &l,
                            &mut audit,
                        );
                        let swapped_b = maybe_hot_swap_slot(
                            "strategy_b",
                            &db_strategies,
                            &mut active_id_b,
                            &mut strat_b,
                            &mut strat_b_shadow,
                            &fx,
                            &mut hot_swap_seq,
                            &candle_history,
                            &l,
                            &mut audit,
                        );
                        if swapped_a {
                            agent_brain.note_manual_override(
                                "strategy_a",
                                &active_id_a,
                                Utc::now().to_rfc3339(),
                            );
                        }
                        if swapped_b {
                            agent_brain.note_manual_override(
                                "strategy_b",
                                &active_id_b,
                                Utc::now().to_rfc3339(),
                            );
                        }
                        strategy_swapped = swapped_a || swapped_b;
                    }
                }
                if brain_tick_counter.is_multiple_of(60) {
                    let snap = build_telemetry_snapshot(
                        &cfg.venue,
                        &cfg.symbols,
                        &last_prices,
                        &best_quotes,
                        &spreads,
                        &routers,
                        &bars,
                        &candle_history,
                        &[
                            ("strategy_a", active_id_a.as_str(), strat_a.as_ref()),
                            ("strategy_b", active_id_b.as_str(), strat_b.as_ref()),
                        ],
                        None,
                    );
                    let (_, steer) = agent_brain.evaluate(
                        &snap.markets,
                        &active_id_a,
                        &active_id_b,
                        Utc::now().to_rfc3339(),
                        true,
                    );
                    if let Some((target_a, target_b)) = steer {
                        let l = ledger.lock().await;
                        let _ = l.set_account_strategy("strategy_a", &target_a);
                        let _ = l.set_account_strategy("strategy_b", &target_b);
                        if let Ok(db_strategies) = l.load_account_strategies() {
                            let _ = maybe_hot_swap_slot(
                                "strategy_a",
                                &db_strategies,
                                &mut active_id_a,
                                &mut strat_a,
                                &mut strat_a_shadow,
                                &fx,
                                &mut hot_swap_seq,
                                &candle_history,
                                &l,
                                &mut audit,
                            );
                            let _ = maybe_hot_swap_slot(
                                "strategy_b",
                                &db_strategies,
                                &mut active_id_b,
                                &mut strat_b,
                                &mut strat_b_shadow,
                                &fx,
                                &mut hot_swap_seq,
                                &candle_history,
                                &l,
                                &mut audit,
                            );
                        }
                    }
                    strategy_swapped = true;
                }
                if strategy_swapped || autonomy_changed {
                    health.set_telemetry(build_telemetry_snapshot(
                        &cfg.venue,
                        &cfg.symbols,
                        &last_prices,
                        &best_quotes,
                        &spreads,
                        &routers,
                        &bars,
                        &candle_history,
                        &[
                            ("strategy_a", active_id_a.as_str(), strat_a.as_ref()),
                            ("strategy_b", active_id_b.as_str(), strat_b.as_ref()),
                        ],
                        Some(&agent_brain),
                    ));
                    last_telemetry_at = Instant::now();
                }
                if !kill_switch.is_engaged() {
                    let db_engaged = {
                        let l = ledger.lock().await;
                        match l.latest_kill_switch() {
                            Ok(db_ks) if db_ks.is_engaged() => {
                                kill_switch = db_ks;
                                let now_utc = Utc::now();
                                for (acct, brk, rm, strat) in [
                                    (
                                        "strategy_a",
                                        &broker_a,
                                        &mut rm_a,
                                        strat_a.as_mut(),
                                    ),
                                    (
                                        "strategy_b",
                                        &broker_b,
                                        &mut rm_b,
                                        strat_b.as_mut(),
                                    ),
                                    (
                                        STRATEGY_A_SHADOW_ACCOUNT,
                                        &broker_a_shadow,
                                        &mut rm_a_shadow,
                                        strat_a_shadow.as_mut(),
                                    ),
                                    (
                                        STRATEGY_B_SHADOW_ACCOUNT,
                                        &broker_b_shadow,
                                        &mut rm_b_shadow,
                                        strat_b_shadow.as_mut(),
                                    ),
                                ] {
                                    let n = force_flatten_account(
                                        acct,
                                        &cfg.symbols,
                                        &allowlist,
                                        &kill_switch,
                                        rm,
                                        brk.as_ref(),
                                        strat,
                                        &l,
                                        &mut audit,
                                        now_utc,
                                        &fx,
                                        rt_cost_bps,
                                    );
                                    if n > 0 {
                                        tracing::warn!(
                                            account = acct,
                                            exits = n,
                                            "operator kill switch detected; force-flattened open longs"
                                        );
                                    }
                                    persist_strategy_states(&l, acct, strat);
                                }
                                Some(kill_switch.reason().to_owned())
                            }
                            _ => None,
                        }
                    };
                    if let Some(reason) = db_engaged {
                        health.set_kill_switch(true, reason.clone());
                        emit_alert(
                            &obs_cfg,
                            "kill_switch",
                            format!("kill switch engaged: {reason}"),
                        )
                        .await;
                    }
                }
            }
            maybe_ev = ev_rx.recv() => {
                let Some(ev) = maybe_ev else { break; };
                let arrived_at = Instant::now();
                let feed_latency_ms = last_event_at.replace(arrived_at).map_or(0, |previous| {
                    u64::try_from(arrived_at.duration_since(previous).as_millis())
                        .unwrap_or(u64::MAX)
                });
                health.set_feed_latency_ms(Some(feed_latency_ms));
                let trace_id = uuid::Uuid::new_v4().to_string();
                // A kill-switch engage during this event is recorded once and
                // force-flattens open longs at the end of the event.
                let was_engaged_before_event = kill_switch.is_engaged();

                // UTC rollover is driven by event timestamps on ticks, trades,
                // and closed candles, flushing the closing day before the new
                // day's baseline is captured.
                if let Some(day) = event_timestamp(&ev).map(|ts| ts.date_naive()) {
                    if day > current_day {
                        let mut flush_accounts: Vec<(
                            &str,
                            &PaperFillBroker,
                            &RiskManager,
                            &dyn Strategy,
                        )> = vec![
                            ("strategy_a", &broker_a, &rm_a, strat_a.as_ref()),
                            ("strategy_b", &broker_b, &rm_b, strat_b.as_ref()),
                        ];
                        if shadow_active {
                            flush_accounts.push((
                                STRATEGY_A_SHADOW_ACCOUNT,
                                &broker_a_shadow,
                                &rm_a_shadow,
                                strat_a_shadow.as_ref(),
                            ));
                            flush_accounts.push((
                                STRATEGY_B_SHADOW_ACCOUNT,
                                &broker_b_shadow,
                                &rm_b_shadow,
                                strat_b_shadow.as_ref(),
                            ));
                        }
                        flush_day_stats(
                            &ledger,
                            cfg.report_dir.as_deref(),
                            &flush_accounts,
                            &last_prices,
                            &fx,
                            current_day,
                            starting_equity,
                            stale_feed_seconds,
                            started_at.elapsed().as_secs().min(86_400),
                        )
                        .await?;
                        current_day = day;
                        stale_feed_seconds = 0;
                        audit.retain_recent(10_000);
                    }
                }
                if audit.events().len() > 20_000 {
                    audit.retain_recent(10_000);
                }

                if let MarketEvent::Status { status, .. } = &ev {
                    let now_s = Utc::now().to_rfc3339();
                    match status {
                        FeedStatus::Stale => {
                            rm_a.set_feed_stale(120, &mut audit, &now_s);
                            rm_b.set_feed_stale(120, &mut audit, &now_s);
                            rm_a_shadow.set_feed_stale(120, &mut audit, &now_s);
                            rm_b_shadow.set_feed_stale(120, &mut audit, &now_s);
                            stale_feed_seconds = stale_feed_seconds.saturating_add(120);
                            if !stale_alerted {
                                stale_alerted = true;
                                emit_alert(
                                    &obs_cfg,
                                    "stale_feed",
                                    "market data feed stale for 120s".to_owned(),
                                )
                                .await;
                            }
                        }
                        FeedStatus::Disconnected => {
                            rm_a.record_error(&mut kill_switch, &mut audit, &now_s);
                            rm_b.record_error(&mut kill_switch, &mut audit, &now_s);
                            rm_a_shadow.record_error(&mut shadow_ks_a, &mut audit, &now_s);
                            rm_b_shadow.record_error(&mut shadow_ks_b, &mut audit, &now_s);
                        }
                        FeedStatus::Connected => {
                            rm_a.record_success();
                            rm_b.record_success();
                            rm_a_shadow.record_success();
                            rm_b_shadow.record_success();
                            rm_a.set_feed_stale(0, &mut audit, &now_s);
                            rm_b.set_feed_stale(0, &mut audit, &now_s);
                            rm_a_shadow.set_feed_stale(0, &mut audit, &now_s);
                            rm_b_shadow.set_feed_stale(0, &mut audit, &now_s);
                            stale_alerted = false;
                        }
                        FeedStatus::Reconnecting => {}
                    }
                    // Feed health gates the regime: stale feeds yield Regime::Stale.
                    feed_stale = !matches!(status, FeedStatus::Connected);
                    health.set_feed_status(*status);
                    let l = ledger.lock().await;
                    let _ = l.save_risk_state("strategy_a", &rm_a);
                    let _ = l.save_risk_state("strategy_b", &rm_b);
                    if shadow_active {
                        let _ = l.save_risk_state(STRATEGY_A_SHADOW_ACCOUNT, &rm_a_shadow);
                        let _ = l.save_risk_state(STRATEGY_B_SHADOW_ACCOUNT, &rm_b_shadow);
                    }
                }

                // Process fills for both independent £1,000 accounts.
                let mut had_fill = false;
                for (acct, brk, strat) in [
                    ("strategy_a", &broker_a, strat_a.as_mut()),
                    ("strategy_b", &broker_b, strat_b.as_mut()),
                    (STRATEGY_A_SHADOW_ACCOUNT, &broker_a_shadow, strat_a_shadow.as_mut()),
                    (STRATEGY_B_SHADOW_ACCOUNT, &broker_b_shadow, strat_b_shadow.as_mut()),
                ] {
                    let fills = brk.on_market_event(&ev);
                    let cancels = brk.take_cancelled_orders();
                    if fills.is_empty() && cancels.is_empty() {
                        continue;
                    }
                    if !fills.is_empty() {
                        had_fill = true;
                    }
                    let l = ledger.lock().await;
                    for f in fills {
                        tracing::info!(trace_id = %trace_id, account = acct, fill_id = %f.fill_id, price = %f.price, qty = %f.quantity, "paper fill");
                        let pos = brk.position_qty(&f.symbol);
                        if let Ok(sym) = Symbol::parse(&f.symbol) {
                            strat.on_fill(&sym, f.side, f.price, pos);
                        }
                        let _ = l.record_fill_idempotent(acct, &f, &mut audit);
                    }
                    for c in cancels {
                        if let Ok(sym) = Symbol::parse(&c.symbol) {
                            let kind = match c.side {
                                crate::signal::Side::Buy => crate::strategy::IntentKind::EnterLong,
                                crate::signal::Side::Sell => crate::strategy::IntentKind::ExitLong,
                            };
                            strat.on_cancel(&sym, kind);
                        }
                        let _ = l.record_order_cancelled(&c.broker_order_id);
                    }
                    persist_strategy_states(&l, acct, &*strat);
                }

                match &ev {
                    MarketEvent::Tick {
                        symbol,
                        bid,
                        ask,
                        last,
                        ..
                    } => {
                        last_prices.insert(symbol.as_str().to_owned(), *last);
                        best_quotes.insert(symbol.as_str().to_owned(), (*bid, *ask));
                        if let Some(sp) = spread_bps(*bid, *ask) {
                            spreads.insert(symbol.clone(), sp);
                        }
                    }
                    MarketEvent::Trade { symbol, price, .. } => {
                        last_prices.insert(symbol.as_str().to_owned(), *price);
                    }
                    MarketEvent::BookSnapshot {
                        symbol, bids, asks, ..
                    }
                    | MarketEvent::BookDelta {
                        symbol, bids, asks, ..
                    } => {
                        if let (Some(best_bid), Some(best_ask)) = (bids.first(), asks.first()) {
                            best_quotes.insert(
                                symbol.as_str().to_owned(),
                                (best_bid.price, best_ask.price),
                            );
                            if let Some(sp) = spread_bps(best_bid.price, best_ask.price) {
                                spreads.insert(symbol.clone(), sp);
                            }
                        }
                    }
                    _ => {}
                }

                // Intra-bar marks: equity, daily halts, and protective stops
                // run on ticks and trades, not only on closed candles, so a
                // crash through a stop inside an open bar is still caught.
                let tick_mark = match &ev {
                    MarketEvent::Tick {
                        symbol,
                        timestamp,
                        last,
                        ..
                    } => Some((symbol.clone(), *timestamp, *last)),
                    MarketEvent::Trade {
                        symbol,
                        timestamp,
                        price,
                        ..
                    } => Some((symbol.clone(), *timestamp, *price)),
                    _ => None,
                };
                if let Some((tick_sym, tick_ts, tick_px)) = tick_mark {
                    for (acct, brk, rm, strat) in [
                        (
                            "strategy_a",
                            &broker_a,
                            &mut rm_a,
                            strat_a.as_mut(),
                        ),
                        (
                            "strategy_b",
                            &broker_b,
                            &mut rm_b,
                            strat_b.as_mut(),
                        ),
                    ] {
                        let open_exp = open_exposure_gbp(brk.as_ref(), &last_prices, &fx);
                        let equity = brk.quote_cash() + open_exp;
                        rm.on_utc_date(tick_ts.date_naive(), equity);
                        rm.update_equity(
                            equity,
                            &mut kill_switch,
                            &mut audit,
                            &tick_ts.to_rfc3339(),
                        );
                        let pos = brk.position_qty(tick_sym.as_str());
                        if let Some(intent) = strat.on_tick(&tick_sym, tick_px, pos, tick_ts) {
                            let process_open_exp = process_open_exposure_gbp(
                                &[broker_a.as_ref(), broker_b.as_ref()],
                                &last_prices,
                                &fx,
                            );
                            // Protective exits are risk-reducing and bypass the
                            // meta filter; the kill switch never blocks them.
                            let l = ledger.lock().await;
                            submit_intent_to_paper(
                                &intent,
                                acct,
                                strat,
                                &allowlist,
                                &kill_switch,
                                rm,
                                brk.as_ref(),
                                &l,
                                &mut audit,
                                &fx,
                                rt_cost_bps,
                                process_open_exp,
                                tick_px,
                                &trace_id,
                                None,
                            );
                        }
                    }
                    if shadow_active {
                        let shadow_brokers = [broker_a_shadow.as_ref(), broker_b_shadow.as_ref()];
                        process_shadow_tick(
                            STRATEGY_A_SHADOW_ACCOUNT,
                            &tick_sym,
                            tick_ts,
                            tick_px,
                            broker_a_shadow.as_ref(),
                            &shadow_brokers,
                            &mut rm_a_shadow,
                            strat_a_shadow.as_mut(),
                            &mut shadow_ks_a,
                            &allowlist,
                            &kill_switch,
                            &ledger,
                            &mut audit,
                            &fx,
                            &last_prices,
                            rt_cost_bps,
                            &trace_id,
                        )
                        .await;
                        process_shadow_tick(
                            STRATEGY_B_SHADOW_ACCOUNT,
                            &tick_sym,
                            tick_ts,
                            tick_px,
                            broker_b_shadow.as_ref(),
                            &shadow_brokers,
                            &mut rm_b_shadow,
                            strat_b_shadow.as_mut(),
                            &mut shadow_ks_b,
                            &allowlist,
                            &kill_switch,
                            &ledger,
                            &mut audit,
                            &fx,
                            &last_prices,
                            rt_cost_bps,
                            &trace_id,
                        )
                        .await;
                    }
                }

                if let Some(first_candle) = CandleAggregator::accept(&ev) {
                    let mut closed_candles = vec![first_candle.clone()];
                    if (cfg.venue == "kraken" || cfg.venue == "coinbase_advanced")
                        && cfg.intervals.contains(&CandleInterval::H1)
                        && first_candle.interval == CandleInterval::M5
                    {
                        if let Some(h1) = h1_rollup.push_m5(&first_candle) {
                            closed_candles.push(h1);
                        }
                    }
                    let mut had_closed_candle = false;
                    for candle in closed_candles {
                        had_closed_candle = true;
                        last_prices.insert(candle.symbol.as_str().to_owned(), candle.close);
                        push_telemetry_candle(&mut candle_history, &candle);
                        let c_date = candle.close_time.date_naive();
                        let iv_bars = bars
                            .entry((candle.symbol.clone(), candle.interval))
                            .or_default();
                        crate::indicators::push_capped(iv_bars, candle.as_bar());
                        let adx_v =
                            crate::indicators::adx(iv_bars, 14).unwrap_or(Decimal::new(20, 0));
                        let atr_v = atr_bps(iv_bars, 14).unwrap_or(Decimal::ZERO); // unknown ATR is warmup, not chaos
                        let spread_v = spreads
                            .get(&candle.symbol)
                            .copied()
                            .unwrap_or(Decimal::ZERO); // unknown spread is warmup, not illiquid
                        let router = routers.entry(candle.symbol.clone()).or_default();
                        let regime = router.update(adx_v, atr_v, spread_v, feed_stale);
                        health.set_regimes(
                            routers
                                .iter()
                                .map(|(symbol, router)| (symbol.as_str().to_owned(), router.current()))
                                .collect(),
                        );
                        let feature_indicators = feature_indicators_map(iv_bars);

                        let mut shadow_copies: HashMap<String, (Intent, FeatureSnapshotV1)> =
                            HashMap::new();
                        for (acct, brk, rm, strat) in [
                            ("strategy_a", &broker_a, &mut rm_a, strat_a.as_mut()),
                            ("strategy_b", &broker_b, &mut rm_b, strat_b.as_mut()),
                        ] {
                            let open_exp = open_exposure_gbp(brk.as_ref(), &last_prices, &fx);
                            let equity = brk.quote_cash() + open_exp;
                            rm.on_utc_date(c_date, equity);
                            rm.update_equity(
                                equity,
                                &mut kill_switch,
                                &mut audit,
                                &candle.close_time.to_rfc3339(),
                            );
                            let pos = brk.position_qty(candle.symbol.as_str());
                            let day_pnl_bps =
                                day_pnl_bps_from_open(equity, rm.day_open_equity_gbp);

                            if let Some(intent) =
                                strat.on_closed_candle(&candle, regime, pos, equity)
                            {
                                let snap = FeatureSnapshotV1 {
                                    feature_schema_version: 1,
                                    symbol: candle.symbol.as_str().to_owned(),
                                    regime,
                                    strategy_id: strat.id().to_owned(),
                                    candle_close_utc: candle.close_time.to_rfc3339(),
                                    spread_bps: decimal_text(spread_v),
                                    expected_move_bps: intent.expected_move_bps,
                                    round_trip_cost_bps: rt_cost_bps,
                                    day_pnl_bps,
                                    open_positions: usize::from(pos > Decimal::ZERO),
                                    indicators: feature_indicators.clone(),
                                };
                                if matches!(intent.kind, IntentKind::EnterLong) {
                                    if let Some(queue) = &spool_queue {
                                        let doc = SignalDocumentV1::from_intent(
                                            &intent,
                                            strat.id(),
                                            None,
                                        );
                                        if let Err(err) = queue.enqueue(&doc) {
                                            tracing::warn!(
                                                trace_id = %trace_id,
                                                account = acct,
                                                error = %err,
                                                "spool enqueue failed; continuing fail-open"
                                            );
                                        }
                                    }
                                    let shadow_acct = shadow_account_for(acct);
                                    let mut shadow_intent = intent.clone();
                                    shadow_intent.intent_id =
                                        format!("{shadow_acct}-{}", intent.intent_id);
                                    shadow_copies.insert(
                                        acct.to_owned(),
                                        (shadow_intent, snap.clone()),
                                    );
                                }

                                let entry_feature = if matches!(
                                    intent.kind,
                                    IntentKind::EnterLong
                                ) {
                                    let persisted = PersistedFeatureSnapshotV1::new(
                                        snap.clone(),
                                        fee_schedule.fee_tier_text(),
                                    );
                                    match persisted.to_json_string() {
                                        Ok(json) => Some(EntryFeatureRecord {
                                            feature_id: uuid::Uuid::new_v4().to_string(),
                                            feature_schema_version: 1,
                                            feature_snapshot_json: json,
                                            meta_filter_json: None,
                                            recorded_at_utc: intent.candle_close_utc,
                                        }),
                                        Err(err) => {
                                            tracing::warn!(
                                                trace_id = %trace_id,
                                                error = %err,
                                                "feature snapshot serialization failed"
                                            );
                                            None
                                        }
                                    }
                                } else {
                                    None
                                };

                                if intent.quantity > Decimal::ZERO {
                                    let process_open_exp = process_open_exposure_gbp(
                                        &[broker_a.as_ref(), broker_b.as_ref()],
                                        &last_prices,
                                        &fx,
                                    );
                                    let l = ledger.lock().await;
                                    submit_intent_to_paper(
                                        &intent,
                                        acct,
                                        strat,
                                        &allowlist,
                                        &kill_switch,
                                        rm,
                                        brk.as_ref(),
                                        &l,
                                        &mut audit,
                                        &fx,
                                        rt_cost_bps,
                                        process_open_exp,
                                        candle.close,
                                        &trace_id,
                                        entry_feature.as_ref(),
                                    );
                                } else {
                                    strat.on_reject(&intent.symbol, intent.kind);
                                }
                            }
                            let l = ledger.lock().await;
                            persist_strategy_states(&l, acct, &*strat);
                        }

                        if shadow_active {
                            let shadow_brokers =
                                [broker_a_shadow.as_ref(), broker_b_shadow.as_ref()];
                            let fee_tier = fee_schedule.fee_tier_text();
                            process_shadow_candle(
                                STRATEGY_A_SHADOW_ACCOUNT,
                                current_day,
                                &candle,
                                regime,
                                broker_a_shadow.as_ref(),
                                &shadow_brokers,
                                &mut rm_a_shadow,
                                strat_a_shadow.as_mut(),
                                &mut shadow_ks_a,
                                shadow_copies.get("strategy_a"),
                                meta_client.as_ref(),
                                &agent_cfg,
                                api_cost_price_gbp,
                                &fee_tier,
                                &allowlist,
                                &kill_switch,
                                &ledger,
                                &mut audit,
                                &fx,
                                &last_prices,
                                rt_cost_bps,
                                &trace_id,
                            )
                            .await;
                            process_shadow_candle(
                                STRATEGY_B_SHADOW_ACCOUNT,
                                current_day,
                                &candle,
                                regime,
                                broker_b_shadow.as_ref(),
                                &shadow_brokers,
                                &mut rm_b_shadow,
                                strat_b_shadow.as_mut(),
                                &mut shadow_ks_b,
                                shadow_copies.get("strategy_b"),
                                meta_client.as_ref(),
                                &agent_cfg,
                                api_cost_price_gbp,
                                &fee_tier,
                                &allowlist,
                                &kill_switch,
                                &ledger,
                                &mut audit,
                                &fx,
                                &last_prices,
                                rt_cost_bps,
                                &trace_id,
                            )
                            .await;
                        }
                    }
                    if had_closed_candle {
                        let mut live_accounts: Vec<(
                            &str,
                            &PaperFillBroker,
                            &RiskManager,
                            &dyn Strategy,
                        )> = vec![
                            ("strategy_a", &broker_a, &rm_a, strat_a.as_ref()),
                            ("strategy_b", &broker_b, &rm_b, strat_b.as_ref()),
                        ];
                        if shadow_active {
                            live_accounts.push((
                                STRATEGY_A_SHADOW_ACCOUNT,
                                &broker_a_shadow,
                                &rm_a_shadow,
                                strat_a_shadow.as_ref(),
                            ));
                            live_accounts.push((
                                STRATEGY_B_SHADOW_ACCOUNT,
                                &broker_b_shadow,
                                &rm_b_shadow,
                                strat_b_shadow.as_ref(),
                            ));
                        }
                        flush_day_stats(
                            &ledger,
                            None,
                            &live_accounts,
                            &last_prices,
                            &fx,
                            current_day,
                            starting_equity,
                            stale_feed_seconds,
                            started_at.elapsed().as_secs().min(86_400),
                        )
                        .await?;
                        health.set_telemetry(build_telemetry_snapshot(
                            &cfg.venue,
                            &cfg.symbols,
                            &last_prices,
                            &best_quotes,
                            &spreads,
                            &routers,
                            &bars,
                            &candle_history,
                            &[
                                ("strategy_a", active_id_a.as_str(), strat_a.as_ref()),
                                ("strategy_b", active_id_b.as_str(), strat_b.as_ref()),
                            ],
                            Some(&agent_brain),
                        ));
                        last_telemetry_at = Instant::now();
                    }
                } else if had_fill {
                    let mut live_accounts: Vec<(
                        &str,
                        &PaperFillBroker,
                        &RiskManager,
                        &dyn Strategy,
                    )> = vec![
                        ("strategy_a", &broker_a, &rm_a, strat_a.as_ref()),
                        ("strategy_b", &broker_b, &rm_b, strat_b.as_ref()),
                    ];
                    if shadow_active {
                        live_accounts.push((
                            STRATEGY_A_SHADOW_ACCOUNT,
                            &broker_a_shadow,
                            &rm_a_shadow,
                            strat_a_shadow.as_ref(),
                        ));
                        live_accounts.push((
                            STRATEGY_B_SHADOW_ACCOUNT,
                            &broker_b_shadow,
                            &rm_b_shadow,
                            strat_b_shadow.as_ref(),
                        ));
                    }
                    flush_day_stats(
                        &ledger,
                        None,
                        &live_accounts,
                        &last_prices,
                        &fx,
                        current_day,
                        starting_equity,
                        stale_feed_seconds,
                        started_at.elapsed().as_secs().min(86_400),
                    )
                    .await?;
                }

                if last_telemetry_at.elapsed() >= Duration::from_secs(1) {
                    health.set_telemetry(build_telemetry_snapshot(
                        &cfg.venue,
                        &cfg.symbols,
                        &last_prices,
                        &best_quotes,
                        &spreads,
                        &routers,
                        &bars,
                        &candle_history,
                        &[
                            ("strategy_a", active_id_a.as_str(), strat_a.as_ref()),
                            ("strategy_b", active_id_b.as_str(), strat_b.as_ref()),
                        ],
                        Some(&agent_brain),
                    ));
                    last_telemetry_at = Instant::now();
                }

                // A kill-switch engage during this event (daily loss, intraday
                // drawdown, or error streak) trips the persistent switch in the
                // ledger. While engaged, cancel any resting bids and flatten
                // any open longs (including late fills from resting orders).
                if kill_switch.is_engaged() {
                    let rising_edge = !was_engaged_before_event;
                    let needs_action = rising_edge
                        || [&broker_a, &broker_b, &broker_a_shadow, &broker_b_shadow]
                            .into_iter()
                            .zip([
                                strat_a.as_ref(),
                                strat_b.as_ref(),
                                strat_a_shadow.as_ref(),
                                strat_b_shadow.as_ref(),
                            ])
                            .any(|(brk, strat)| {
                                let has_open_buy = crate::broker::Broker::open_orders(brk.as_ref())
                                    .is_ok_and(|ords| {
                                        ords.iter().any(|o| o.side == crate::signal::Side::Buy)
                                    });
                                let has_unexited_long = cfg.symbols.iter().any(|sym| {
                                    brk.position_qty(sym.as_str()) > Decimal::ZERO
                                        && !strat.has_pending_exit(sym)
                                });
                                has_open_buy || has_unexited_long
                            });
                    if needs_action {
                        let now_utc = Utc::now();
                        let l = ledger.lock().await;
                        if rising_edge {
                            let _ = l.record_kill_switch(&kill_switch, "risk_manager", &mut audit);
                        }
                        for (acct, brk, rm, strat) in [
                            (
                                "strategy_a",
                                &broker_a,
                                &mut rm_a,
                                strat_a.as_mut(),
                            ),
                            (
                                "strategy_b",
                                &broker_b,
                                &mut rm_b,
                                strat_b.as_mut(),
                            ),
                            (
                                STRATEGY_A_SHADOW_ACCOUNT,
                                &broker_a_shadow,
                                &mut rm_a_shadow,
                                strat_a_shadow.as_mut(),
                            ),
                            (
                                STRATEGY_B_SHADOW_ACCOUNT,
                                &broker_b_shadow,
                                &mut rm_b_shadow,
                                strat_b_shadow.as_mut(),
                            ),
                        ] {
                            let n = force_flatten_account(
                                acct,
                                &cfg.symbols,
                                &allowlist,
                                &kill_switch,
                                rm,
                                brk.as_ref(),
                                strat,
                                &l,
                                &mut audit,
                                now_utc,
                                &fx,
                                rt_cost_bps,
                            );
                            if n > 0 {
                                tracing::warn!(
                                    trace_id = %trace_id,
                                    account = acct,
                                    exits = n,
                                    "kill switch engaged; force-flattened open longs"
                                );
                            }
                            persist_strategy_states(&l, acct, &*strat);
                        }
                    }
                }

                let engaged_now = kill_switch.is_engaged();
                health.set_kill_switch(engaged_now, kill_switch.reason().to_owned());
                if !was_engaged_before_event && engaged_now {
                    emit_alert(
                        &obs_cfg,
                        "kill_switch",
                        format!("kill switch engaged: {}", kill_switch.reason()),
                    )
                    .await;
                }

                let now_for_stuck = event_timestamp(&ev).unwrap_or_else(Utc::now);
                let stuck = broker_a.stuck_open_orders(now_for_stuck, chrono::Duration::minutes(5))
                    + broker_b.stuck_open_orders(now_for_stuck, chrono::Duration::minutes(5))
                    + broker_a_shadow
                        .stuck_open_orders(now_for_stuck, chrono::Duration::minutes(5))
                    + broker_b_shadow
                        .stuck_open_orders(now_for_stuck, chrono::Duration::minutes(5));
                health.set_stuck_orders(stuck);
                if stuck > 0 && !stuck_alerted {
                    stuck_alerted = true;
                    emit_alert(
                        &obs_cfg,
                        "stuck_order",
                        format!("{stuck} open paper order(s) older than 5 minutes"),
                    )
                    .await;
                } else if stuck == 0 {
                    stuck_alerted = false;
                }
            }
        }
    }

    // Flush the current UTC day's snapshots, daily_stats, and optional
    // JSON/Markdown report on graceful shutdown.
    let mut flush_accounts: Vec<(&str, &PaperFillBroker, &RiskManager, &dyn Strategy)> = vec![
        ("strategy_a", &broker_a, &rm_a, strat_a.as_ref()),
        ("strategy_b", &broker_b, &rm_b, strat_b.as_ref()),
    ];
    if shadow_active {
        flush_accounts.push((
            STRATEGY_A_SHADOW_ACCOUNT,
            &broker_a_shadow,
            &rm_a_shadow,
            strat_a_shadow.as_ref(),
        ));
        flush_accounts.push((
            STRATEGY_B_SHADOW_ACCOUNT,
            &broker_b_shadow,
            &rm_b_shadow,
            strat_b_shadow.as_ref(),
        ));
    }
    flush_day_stats(
        &ledger,
        cfg.report_dir.as_deref(),
        &flush_accounts,
        &last_prices,
        &fx,
        current_day,
        starting_equity,
        stale_feed_seconds,
        started_at.elapsed().as_secs().min(86_400),
    )
    .await?;

    let _ = ws_handle.await;
    Ok(())
}

#[cfg(test)]
mod safety_tests {
    use super::*;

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
    fn identical_primary_intents_have_distinct_durable_orders() {
        let ledger = PaperLedger::open_in_memory().unwrap();
        let mut audit = MemoryAuditLog::new();
        let ks = KillSwitch::clear("fixture").unwrap();
        ledger
            .record_kill_switch(&ks, "fixture", &mut audit)
            .unwrap();
        for acct in ["strategy_a", "strategy_b"] {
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
            assert!(ok);
        }
        assert_eq!(ledger.recover().unwrap().open_orders.len(), 2);
    }
}
