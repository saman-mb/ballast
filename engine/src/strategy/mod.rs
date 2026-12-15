//! Strategy trait, closed-candle aggregator, and strategy host loop.
//!
//! Strategies emit advisory [`Intent`]s only. Every intent must pass
//! `validate_signal` and `RiskManager` (cost gate + `assess`) before reaching
//! [`PaperFillBroker`].

pub mod range_mean_reversion;
pub mod trend_breakout;

use crate::audit::{AuditEvent, MemoryAuditLog};
use crate::broker::{Broker, OrderRequest, OrderType, TimeInForce};
use crate::domain::{CandleInterval, MarketEvent, Symbol, UtcTimestamp};
use crate::indicators::OhlcBar;
use crate::kill_switch::KillSwitch;
use crate::paper_broker::PaperFillBroker;
use crate::regime::Regime;
use crate::risk::{Allowlist, ExposureSnapshot, RiskManager};
use crate::signal::{validate_signal, Side, Signal, Venue};
use rust_decimal::Decimal;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClosedCandle {
    pub symbol: Symbol,
    pub interval: CandleInterval,
    pub open_time: UtcTimestamp,
    pub close_time: UtcTimestamp,
    pub open: Decimal,
    pub high: Decimal,
    pub low: Decimal,
    pub close: Decimal,
    pub volume: Decimal,
}

impl ClosedCandle {
    #[must_use]
    pub fn as_bar(&self) -> OhlcBar {
        OhlcBar {
            high: self.high,
            low: self.low,
            close: self.close,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IntentKind {
    EnterLong,
    ExitLong,
    ReduceLong,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Intent {
    pub intent_id: String,
    pub symbol: Symbol,
    pub kind: IntentKind,
    pub order_type: OrderType,
    pub limit_price: Option<Decimal>,
    pub post_only: bool,
    pub quantity: Decimal,
    pub expected_move_bps: i64,
    pub candle_close_utc: UtcTimestamp,
}

/// Per-symbol trade state for one strategy/account instance.
///
/// Public shape: state is keyed by (Symbol, account) and later phases persist
/// and act on this state directly. Fields are the strategy's own bookkeeping,
/// not broker positions (the broker remains the source of truth for qty).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SymbolTradeState {
    /// Fill price of the open entry for this symbol, if any.
    pub entry_price: Option<Decimal>,
    /// Highest traded price since entry (trailing-stop bookkeeping).
    pub peak_since_entry: Option<Decimal>,
    /// An entry intent is outstanding and unfilled for this symbol.
    pub pending_entry: bool,
    /// An exit intent is outstanding and unfilled for this symbol.
    pub pending_exit: bool,
    /// Closed candles held in the current position for this symbol.
    pub bars_held: usize,
}

pub trait Strategy: Send + Sync {
    fn id(&self) -> &'static str;

    fn parameters_summary(&self) -> String;

    fn on_closed_candle(
        &mut self,
        candle: &ClosedCandle,
        regime: Regime,
        position_qty: Decimal,
        account_equity_gbp: Decimal,
    ) -> Option<Intent>;

    fn on_fill(
        &mut self,
        _symbol: &Symbol,
        _side: Side,
        _fill_price: Decimal,
        _position_qty: Decimal,
    ) {
    }

    fn on_reject(&mut self, _symbol: &Symbol, _kind: IntentKind) {}

    fn on_cancel(&mut self, _symbol: &Symbol, _kind: IntentKind) {}

    /// Intra-bar protective stop check on the last traded price. Returns a
    /// marketable exit intent when a hard or trailing stop is breached inside
    /// an open bar, so a crash between candle closes still exits. Default: no
    /// intra-bar stops.
    fn on_tick(
        &mut self,
        _symbol: &Symbol,
        _last_price: Decimal,
        _position_qty: Decimal,
        _timestamp: UtcTimestamp,
    ) -> Option<Intent> {
        None
    }

    /// True when an exit intent for this symbol is already outstanding.
    /// Used by the supervisor's force-flatten to avoid double-submitting.
    fn has_pending_exit(&self, _symbol: &Symbol) -> bool {
        false
    }

    /// Mark an exit as working after a supervisor force-flatten submit.
    fn on_force_exit(&mut self, _symbol: &Symbol) {}

    /// Snapshot of per-symbol trade state for SQLite persistence.
    fn symbol_states(&self) -> Vec<(Symbol, SymbolTradeState)> {
        Vec::new()
    }

    /// Restore persisted per-symbol trade state after a restart.
    fn rehydrate_symbol_states(&mut self, _states: Vec<(Symbol, SymbolTradeState)>) {}
}

/// Build the `AuditEvent::StrategyConfigured` record emitted when a strategy
/// starts. Shared by the daemon and backtest replay so both audit the same id
/// and parameter summary.
#[must_use]
pub fn strategy_configured_event(strategy: &dyn Strategy, occurred_at_utc: String) -> AuditEvent {
    AuditEvent::StrategyConfigured {
        occurred_at_utc,
        strategy_id: strategy.id().to_owned(),
        parameters: strategy.parameters_summary(),
    }
}

/// Filters [`MarketEvent::Candle`] to `closed == true` only (prevents look-ahead).
#[derive(Debug, Default)]
pub struct CandleAggregator;

impl CandleAggregator {
    #[must_use]
    pub fn accept(event: &MarketEvent) -> Option<ClosedCandle> {
        match event {
            MarketEvent::Candle {
                symbol,
                interval,
                open_time,
                close_time,
                open,
                high,
                low,
                close,
                volume,
                closed: true,
            } => Some(ClosedCandle {
                symbol: symbol.clone(),
                interval: *interval,
                open_time: *open_time,
                close_time: *close_time,
                open: *open,
                high: *high,
                low: *low,
                close: *close,
                volume: *volume,
            }),
            _ => None,
        }
    }
}

/// Executes an advisory [`Intent`] through `validate_signal` -> `RiskManager` -> `PaperFillBroker`.
#[allow(clippy::too_many_arguments)]
pub fn route_intent_to_paper_broker(
    intent: &Intent,
    allowlist: &Allowlist,
    kill_switch: &KillSwitch,
    risk_manager: &mut RiskManager,
    broker: &PaperFillBroker,
    audit: &mut MemoryAuditLog,
    round_trip_cost_bps: i64,
    open_gross_exposure_gbp_pence: i64,
    order_notional_gbp_pence: i64,
    day_drawdown_bps: i64,
) -> Result<String, String> {
    let side = match intent.kind {
        IntentKind::EnterLong => Side::Buy,
        IntentKind::ExitLong | IntentKind::ReduceLong => Side::Sell,
    };

    let sig = Signal {
        signal_id: intent.intent_id.clone(),
        symbol: intent.symbol.as_str().to_owned(),
        side,
        venue: Venue::Paper,
    };
    let now_str = intent.candle_close_utc.to_rfc3339();
    audit.append(AuditEvent::SignalReceived {
        signal_id: sig.signal_id.clone(),
        received_at_utc: now_str.clone(),
    });

    // New entries are blocked by an engaged kill switch; risk-reducing exits
    // pass it (paper venue and allowlist still apply).
    let validation = if intent.kind == IntentKind::EnterLong {
        validate_signal(&sig, allowlist, kill_switch)
    } else {
        crate::signal::validate_exit_signal(&sig, allowlist)
    };
    validation.map_err(|e| {
        audit.append(AuditEvent::RiskRejection {
            signal_id: sig.signal_id.clone(),
            rejected_at_utc: now_str.clone(),
            code: format!("{e:?}"),
        });
        e.to_string()
    })?;

    if intent.kind == IntentKind::EnterLong {
        risk_manager
            .check_cost_gate(
                intent.expected_move_bps,
                round_trip_cost_bps,
                &sig.signal_id,
                audit,
                &now_str,
            )
            .map_err(str::to_owned)?;

        let snap = ExposureSnapshot {
            order_notional_gbp_pence,
            open_gross_exposure_gbp_pence,
            day_drawdown_bps,
        };
        risk_manager
            .check_new_entry(snap, intent.candle_close_utc.timestamp() / 60)
            .map_err(|e| {
                audit.append(AuditEvent::RiskRejection {
                    signal_id: sig.signal_id.clone(),
                    rejected_at_utc: now_str.clone(),
                    code: "risk_rejected".to_owned(),
                });
                e.to_owned()
            })?;
    }

    let req = OrderRequest {
        client_order_id: intent.intent_id.clone(),
        symbol: intent.symbol.as_str().to_owned(),
        side,
        order_type: intent.order_type,
        time_in_force: match intent.order_type {
            OrderType::Market => TimeInForce::Ioc,
            OrderType::Limit => TimeInForce::Gtc,
        },
        quantity: intent.quantity.to_string(),
        limit_price: intent.limit_price,
        post_only: intent.post_only,
        created_at_utc: Some(intent.candle_close_utc),
    };
    let ack = broker.submit(&req).map_err(|e| e.to_string())?;
    audit.append(AuditEvent::OrderSubmitted {
        order_id: ack.broker_order_id.clone(),
        submitted_at_utc: now_str,
    });
    Ok(ack.broker_order_id)
}
