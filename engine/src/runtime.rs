//! 24/7 paper-only runtime supervisor, recovery, and graceful shutdown.

use crate::adapter::{AdapterRegistry, MarketDataAdapter};
use crate::agent_client::{FeatureSnapshotV1, MetaFilterAction, OpenAiMetaFilterClient};
use crate::audit::MemoryAuditLog;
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
    init_json_tracing, send_alert, serve_health_endpoint_with_state, HealthState,
    ObservabilityConfig,
};
use crate::paper_broker::{PaperFill, PaperFillBroker};
use crate::regime::RegimeRouter;
use crate::report::{compute_report, render_markdown, DailyDayInput};
use crate::risk::{Allowlist, DailyControlsConfig, ProfitLockMode, RiskManager, SharedOrderBudget};
use crate::strategy::range_mean_reversion::RangeMeanReversionStrategy;
use crate::strategy::trend_breakout::TrendBreakoutStrategy;
use crate::strategy::{
    route_intent_to_paper_broker, strategy_configured_event, CandleAggregator, Intent, Strategy,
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
        .map_err(|e| e.to_string())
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
        MarketEvent::Candle { close_time, .. } => Some(*close_time),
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
) {
    let l = ledger.lock().await;
    for &(acct, brk, rm, strat) in accounts {
        let open_exp = open_exposure_gbp(brk, last_prices, fx);
        let eq = brk.quote_cash() + open_exp;
        let _ = l.record_equity_snapshot(acct, eq);
        let _ = l.save_risk_state(acct, rm);
        persist_strategy_states(&l, acct, strat);
        let day_open = if rm.day_open_equity_gbp > Decimal::ZERO {
            rm.day_open_equity_gbp
        } else {
            starting_equity
        };
        let day_fills: Vec<PaperFill> = brk
            .fills()
            .into_iter()
            .filter(|f| f.filled_at_utc.date_naive() == day)
            .collect();
        let fees_gbp: Decimal = day_fills
            .iter()
            .map(|f| {
                let rate = Symbol::parse(&f.symbol)
                    .map(|s| fx.gbp_per_quote_unit(&s))
                    .unwrap_or(Decimal::ONE);
                f.fee_amount * rate
            })
            .sum();
        let day_in = DailyDayInput {
            utc_date: day,
            realized_pnl_gbp: eq - day_open,
            unrealized_pnl_gbp: Decimal::ZERO,
            gross_edge_gbp: (eq - day_open).max(Decimal::ZERO),
            fees_gbp,
            slippage_gbp: Decimal::ZERO,
            trade_count: day_fills.len(),
            win_count: 0,
            max_intraday_drawdown_bps: rm.max_intraday_drawdown_bps,
            cost_gate_rejections: 0,
            stale_feed_seconds,
            uptime_seconds,
            halt_events: usize::from(rm.daily_loss_halted || rm.manual_or_error_halted),
            profit_lock_events: usize::from(rm.profit_locked),
            regime_seconds: BTreeMap::new(),
        };
        let _ = l.upsert_daily_stats(acct, &day_in, day_open, eq, rm.day_peak_equity_gbp);
        if let Some(dir) = report_dir {
            let _ = std::fs::create_dir_all(dir);
            let hist = l.load_daily_stats(acct, 30).unwrap_or_default();
            let rep = compute_report(&day_in, &hist);
            let _ = std::fs::write(
                dir.join(format!("{acct}-{}.json", rep.utc_date)),
                serde_json::to_string_pretty(&rep).unwrap_or_default(),
            );
            let _ = std::fs::write(
                dir.join(format!("{acct}-{}.md", rep.utc_date)),
                render_markdown(&rep),
            );
        }
    }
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
    let open_pence = (open_exposure_gbp * Decimal::new(100, 0))
        .to_i64()
        .unwrap_or(0)
        .max(0);
    let not_pence = fx
        .gbp_pence(&intent.symbol, intent.quantity, reference_price)
        .unwrap_or(i64::MAX)
        .max(1);
    let dd_bps = rm.max_intraday_drawdown_bps;
    match route_intent_to_paper_broker(
        intent,
        allowlist,
        kill_switch,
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
            let side = if matches!(intent.kind, crate::strategy::IntentKind::EnterLong) {
                "buy"
            } else {
                "sell"
            };
            let time_in_force = if intent.order_type == crate::broker::OrderType::Market {
                crate::broker::TimeInForce::Ioc
            } else {
                crate::broker::TimeInForce::Gtc
            };
            let recorded = match entry_feature {
                Some(feature) => ledger.record_entry_order_accepted(
                    &intent.intent_id,
                    &oid,
                    &intent.intent_id,
                    acct,
                    intent.symbol.as_str(),
                    side,
                    intent.order_type,
                    time_in_force,
                    intent.quantity,
                    intent.limit_price,
                    intent.post_only,
                    intent.candle_close_utc,
                    feature,
                    audit,
                ),
                None => ledger.record_order_accepted_full(
                    &intent.intent_id,
                    &oid,
                    &intent.intent_id,
                    acct,
                    intent.symbol.as_str(),
                    side,
                    intent.order_type,
                    time_in_force,
                    intent.quantity,
                    intent.limit_price,
                    intent.post_only,
                    intent.candle_close_utc,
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
            strat.on_reject(&intent.symbol, intent.kind);
            tracing::info!(trace_id = trace_id, account = acct, reason = %reason, "intent rejected");
            let _ = ledger.record_risk_rejection(&intent.intent_id, "risk_or_kill_switch", &reason);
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
    let mut submitted = 0;
    for sym in symbols {
        let pos = broker.position_qty(sym.as_str());
        if pos <= Decimal::ZERO || strat.has_pending_exit(sym) {
            continue;
        }
        let intent = Intent {
            intent_id: format!("flatten-{acct}-{}", sym.as_str()),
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

    let mut strat_a = TrendBreakoutStrategy::new_with_fx(
        crate::strategy::trend_breakout::TrendBreakoutConfig::default(),
        fx.clone(),
    );
    let mut strat_b = RangeMeanReversionStrategy::new_with_fx(
        crate::strategy::range_mean_reversion::RangeMeanReversionConfig::default(),
        fx.clone(),
    );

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
    broker_a.set_gbp_fx_rates(fx.clone());
    broker_b.set_gbp_fx_rates(fx.clone());
    for sym in &cfg.symbols {
        let meta = adapter
            .default_instrument_meta(sym)
            .map_err(|e| e.to_string())?;
        broker_a.register_instrument(meta.clone());
        broker_b.register_instrument(meta);
    }

    let shared_order_budget = Arc::new(SharedOrderBudget::new());
    let mut rm_a = RiskManager::new(limits, controls, today);
    let mut rm_b = RiskManager::new(limits, controls, today);
    rm_a.attach_shared_order_budget(Arc::clone(&shared_order_budget));
    rm_b.attach_shared_order_budget(Arc::clone(&shared_order_budget));
    let mut kill_switch;

    {
        let l = ledger.lock().await;
        l.ensure_account("strategy_a", starting_equity)
            .map_err(|e| e.to_string())?;
        l.ensure_account("strategy_b", starting_equity)
            .map_err(|e| e.to_string())?;
        let rec = l.recover().map_err(|e| e.to_string())?;
        kill_switch = rec.kill_switch;

        let cash_a = rec
            .accounts
            .iter()
            .find(|(id, _)| id == "strategy_a")
            .map_or(starting_equity, |(_, c)| *c);
        let cash_b = rec
            .accounts
            .iter()
            .find(|(id, _)| id == "strategy_b")
            .map_or(starting_equity, |(_, c)| *c);
        let pos_a: HashMap<String, Decimal> = rec
            .positions
            .iter()
            .filter(|(a, _, _)| a == "strategy_a")
            .map(|(_, s, q)| (s.clone(), *q))
            .collect();
        let pos_b: HashMap<String, Decimal> = rec
            .positions
            .iter()
            .filter(|(a, _, _)| a == "strategy_b")
            .map(|(_, s, q)| (s.clone(), *q))
            .collect();

        let open_a: Vec<_> = rec
            .open_orders
            .iter()
            .filter(|o| o.account_id == "strategy_a")
            .cloned()
            .collect();
        let open_b: Vec<_> = rec
            .open_orders
            .into_iter()
            .filter(|o| o.account_id == "strategy_b")
            .collect();

        broker_a.rehydrate(cash_a, pos_a, open_a, rec.next_seq);
        broker_b.rehydrate(cash_b, pos_b, open_b, rec.next_seq);
        l.load_risk_state("strategy_a", &mut rm_a)
            .map_err(|e| e.to_string())?;
        l.load_risk_state("strategy_b", &mut rm_b)
            .map_err(|e| e.to_string())?;
        let seed_date = rm_a.current_utc_date.max(rm_b.current_utc_date);
        let seeded_orders = rm_a.orders_today.max(rm_b.orders_today);
        shared_order_budget.seed(seed_date, seeded_orders);
        rm_a.orders_today = seeded_orders;
        rm_b.orders_today = seeded_orders;
        let states_a = l
            .load_strategy_states("strategy_a")
            .map_err(|e| e.to_string())?;
        let states_b = l
            .load_strategy_states("strategy_b")
            .map_err(|e| e.to_string())?;
        strat_a.rehydrate_symbol_states(states_a);
        strat_b.rehydrate_symbol_states(states_b);
    }

    health.set_kill_switch(kill_switch.is_engaged(), kill_switch.reason().to_owned());
    let initial_stuck = broker_a.stuck_open_orders(Utc::now(), chrono::Duration::minutes(5))
        + broker_b.stuck_open_orders(Utc::now(), chrono::Duration::minutes(5));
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

    let meta_client = if agent_cfg.mode == AgentMode::MetaFilter {
        OpenAiMetaFilterClient::new(agent_cfg.clone()).ok()
    } else {
        None
    };

    // Regime is judged per symbol: one router and one spread sample each.
    let mut routers: HashMap<Symbol, RegimeRouter> = HashMap::new();
    let mut spreads: HashMap<Symbol, Decimal> = HashMap::new();
    let mut feed_stale = false;
    let mut bars: HashMap<(Symbol, CandleInterval), Vec<OhlcBar>> = HashMap::new();
    let mut last_prices: HashMap<String, Decimal> = HashMap::new();
    // Seed marks for rehydrated open positions from the persisted fill price
    // so an unrelated symbol's first event cannot mark a position at zero and
    // trip the intraday drawdown halt before its own market price arrives.
    for (sym, state) in strat_a
        .symbol_states()
        .into_iter()
        .chain(strat_b.symbol_states())
    {
        if let Some(entry) = state.entry_price {
            last_prices.entry(sym.as_str().to_owned()).or_insert(entry);
        }
    }
    let mut audit = MemoryAuditLog::new();
    let mut current_day = today;
    let started_at = Instant::now();
    let mut stale_feed_seconds: u64 = 0;
    let mut stale_alerted = false;
    let mut stuck_alerted = false;
    let start_ts = Utc::now().to_rfc3339();
    audit.append(strategy_configured_event(&strat_a, start_ts.clone()));
    audit.append(strategy_configured_event(&strat_b, start_ts));
    let rt_cost_bps = fee_schedule.round_trip_cost_bps();

    loop {
        tokio::select! {
            _ = shutdown_rx.changed() => {
                if *shutdown_rx.borrow() {
                    break;
                }
            }
            maybe_ev = ev_rx.recv() => {
                let Some(ev) = maybe_ev else { break; };
                let trace_id = uuid::Uuid::new_v4().to_string();
                // A kill-switch engage during this event is recorded once and
                // force-flattens open longs at the end of the event.
                let was_engaged_before_event = kill_switch.is_engaged();

                // UTC rollover is driven by event timestamps on ticks, trades,
                // and closed candles, flushing the closing day before the new
                // day's baseline is captured.
                if let Some(day) = event_timestamp(&ev).map(|ts| ts.date_naive()) {
                    if day > current_day {
                        flush_day_stats(
                            &ledger,
                            cfg.report_dir.as_deref(),
                            &[
                                ("strategy_a", &broker_a, &rm_a, &strat_a as &dyn Strategy),
                                ("strategy_b", &broker_b, &rm_b, &strat_b as &dyn Strategy),
                            ],
                            &last_prices,
                            &fx,
                            current_day,
                            starting_equity,
                            stale_feed_seconds,
                            started_at.elapsed().as_secs().min(86_400),
                        )
                        .await;
                        current_day = day;
                        stale_feed_seconds = 0;
                    }
                }

                if let MarketEvent::Status { status, .. } = &ev {
                    let now_s = Utc::now().to_rfc3339();
                    match status {
                        FeedStatus::Stale => {
                            rm_a.set_feed_stale(120, &mut audit, &now_s);
                            rm_b.set_feed_stale(120, &mut audit, &now_s);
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
                        }
                        FeedStatus::Connected => {
                            rm_a.record_success();
                            rm_b.record_success();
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
                }

                // Process fills for both independent £1,000 accounts.
                for (acct, brk, strat) in [
                    ("strategy_a", &broker_a, &mut strat_a as &mut dyn Strategy),
                    ("strategy_b", &broker_b, &mut strat_b as &mut dyn Strategy),
                ] {
                    let fills = brk.on_market_event(&ev);
                    let cancels = brk.take_cancelled_orders();
                    if fills.is_empty() && cancels.is_empty() {
                        continue;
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
                            &mut strat_a as &mut dyn Strategy,
                        ),
                        (
                            "strategy_b",
                            &broker_b,
                            &mut rm_b,
                            &mut strat_b as &mut dyn Strategy,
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
                }

                if let Some(candle) = CandleAggregator::accept(&ev) {
                    last_prices.insert(candle.symbol.as_str().to_owned(), candle.close);
                    let c_date = candle.close_time.date_naive();
                    let iv_bars = bars
                        .entry((candle.symbol.clone(), candle.interval))
                        .or_default();
                    crate::indicators::push_capped(iv_bars, candle.as_bar());
                    let adx_v = crate::indicators::adx(iv_bars, 14).unwrap_or(Decimal::new(20, 0));
                    let atr_v = atr_bps(iv_bars, 14)
                        .unwrap_or(Decimal::ZERO); // unknown ATR is warmup, not chaos
                    let spread_v = spreads
                        .get(&candle.symbol)
                        .copied()
                        .unwrap_or(Decimal::ZERO); // unknown spread is warmup, not illiquid
                    let router = routers.entry(candle.symbol.clone()).or_default();
                    let regime = router.update(adx_v, atr_v, spread_v, feed_stale);
                    let feature_indicators = feature_indicators_map(iv_bars);

                    for (acct, brk, rm, strat) in [
                        ("strategy_a", &broker_a, &mut rm_a, &mut strat_a as &mut dyn Strategy),
                        ("strategy_b", &broker_b, &mut rm_b, &mut strat_b as &mut dyn Strategy),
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
                        let day_pnl_bps = day_pnl_bps_from_open(equity, rm.day_open_equity_gbp);

                        if let Some(mut intent) = strat.on_closed_candle(&candle, regime, pos, equity) {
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

                            let mut vetoed = false;
                            let mut mf_json: Option<String> = None;
                            if let Some(client) = &meta_client {
                                match client.evaluate(&snap).await {
                                    Ok(resp) => {
                                        mf_json = serde_json::to_string(&resp).ok();
                                        match resp.action {
                                            MetaFilterAction::Veto => vetoed = true,
                                            MetaFilterAction::Scale => {
                                                if let Ok(m) = resp.validated_multiplier() {
                                                    intent.quantity *= m;
                                                }
                                            }
                                            MetaFilterAction::Approve => {}
                                        }
                                    }
                                    Err(err) => {
                                        tracing::warn!(trace_id = %trace_id, error = %err, "meta_filter failed; continuing fail-safe");
                                        let now_s = Utc::now().to_rfc3339();
                                        rm.record_error(&mut kill_switch, &mut audit, &now_s);
                                    }
                                }
                            }

                            let entry_feature = if matches!(
                                intent.kind,
                                crate::strategy::IntentKind::EnterLong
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
                                        meta_filter_json: mf_json.clone(),
                                        recorded_at_utc: intent.candle_close_utc,
                                    }),
                                    Err(err) => {
                                        tracing::warn!(trace_id = %trace_id, error = %err, "feature snapshot serialization failed");
                                        None
                                    }
                                }
                            } else {
                                None
                            };

                            if !vetoed && intent.quantity > Decimal::ZERO {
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
                }

                // A kill-switch engage during this event (daily loss, intraday
                // drawdown, or error streak) trips the persistent switch in the
                // ledger and force-flattens open longs. Exits pass the engaged
                // switch; an already-working exit is never double-submitted.
                if !was_engaged_before_event && kill_switch.is_engaged() {
                    let now_utc = Utc::now();
                    let l = ledger.lock().await;
                    let _ = l.record_kill_switch(&kill_switch, "risk_manager", &mut audit);
                    for (acct, brk, rm, strat) in [
                        (
                            "strategy_a",
                            &broker_a,
                            &mut rm_a,
                            &mut strat_a as &mut dyn Strategy,
                        ),
                        (
                            "strategy_b",
                            &broker_b,
                            &mut rm_b,
                            &mut strat_b as &mut dyn Strategy,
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
                    + broker_b.stuck_open_orders(now_for_stuck, chrono::Duration::minutes(5));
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
    flush_day_stats(
        &ledger,
        cfg.report_dir.as_deref(),
        &[
            ("strategy_a", &broker_a, &rm_a, &strat_a as &dyn Strategy),
            ("strategy_b", &broker_b, &rm_b, &strat_b as &dyn Strategy),
        ],
        &last_prices,
        &fx,
        current_day,
        starting_equity,
        stale_feed_seconds,
        started_at.elapsed().as_secs().min(86_400),
    )
    .await;

    let _ = ws_handle.await;
    Ok(())
}
