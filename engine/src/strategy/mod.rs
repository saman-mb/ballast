//! Strategy trait, closed-candle aggregator, and strategy host loop.
//!
//! Strategies emit advisory [`Intent`]s only. Every intent must pass
//! `validate_signal` and `RiskManager` (cost gate + `assess`) before reaching
//! [`PaperFillBroker`].

pub mod ema_momentum;
pub mod library;
pub mod range_mean_reversion;
pub mod trend_breakout;
pub mod volatility_squeeze;

use crate::audit::{AuditEvent, MemoryAuditLog};
use crate::broker::{Broker, OrderRequest, OrderType, TimeInForce};
use crate::domain::{CandleInterval, MarketEvent, Symbol, UtcTimestamp};
use crate::indicators::OhlcBar;
use crate::kill_switch::KillSwitch;
use crate::paper_broker::PaperFillBroker;
use crate::regime::Regime;
use crate::risk::{Allowlist, ExposureSnapshot, RiskManager};
use crate::signal::{validate_signal, Side, Signal, Venue};
use chrono::{TimeZone, Utc};
use rust_decimal::Decimal;
use std::collections::HashMap;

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

/// The first condition that stopped a strategy from returning an intent.
/// Broker, cost and risk outcomes are recorded separately by the engine.
#[derive(Debug, Clone, Copy, Eq, PartialEq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum NoIntent {
    OtherInterval,
    WarmingUp,
    ManagingPosition,
    PendingEntry,
    RegimeExcluded,
    NoSetup,
    UnavailableFx,
    InvalidSize,
    Paused,
    Unspecified,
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

    /// Evaluate once. Custom strategies retain their existing callback contract.
    fn evaluate_close(
        &mut self,
        candle: &ClosedCandle,
        regime: Regime,
        position_qty: Decimal,
        account_equity_gbp: Decimal,
    ) -> Result<Intent, NoIntent> {
        self.on_closed_candle(candle, regime, position_qty, account_equity_gbp)
            .ok_or(NoIntent::Unspecified)
    }

    /// Discard indicator history across a hole in the feed. Retain protection.
    fn reset_history(&mut self, _symbol: &Symbol, _interval: CandleInterval) {}
    fn trailing_stop(&self, _symbol: &Symbol) -> Option<Decimal> {
        None
    }
    fn restore_trailing_stop(&mut self, _symbol: Symbol, _stop: Decimal) {}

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

    /// Seed the intent sequence counter after a restart to avoid colliding
    /// with prior `client_order_id`s in `paper_open_orders`.
    fn seed_seq(&mut self, _next_seq: u64) {}

    /// Warm up internal indicator history from a historical closed candle
    /// without emitting any trading intent or mutating position state.
    fn warmup_candle(&mut self, _candle: &ClosedCandle) {}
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

#[derive(Debug, Clone)]
struct PendingH1Bar {
    open_time: UtcTimestamp,
    last_m5_open_time: UtcTimestamp,
    open: Decimal,
    high: Decimal,
    low: Decimal,
    close: Decimal,
    volume: Decimal,
    started_at_open: bool,
}

/// Synthesizes closed `H1` candles from closed `M5` candles per symbol.
/// Used for venues (Kraken WS v2, Coinbase WS) that stream a single candle
/// interval per symbol so Strategy A (`H1`/`H4`) still receives `H1` bars.
#[derive(Debug, Default)]
pub struct H1Rollup {
    buckets: HashMap<Symbol, PendingH1Bar>,
}

impl H1Rollup {
    /// Feed a closed `M5` candle. Returns a completed `H1` candle when the
    /// `:55` bar closes and all preceding bars are present.
    pub fn push_m5(&mut self, candle: &ClosedCandle) -> Option<ClosedCandle> {
        if candle.interval != CandleInterval::M5 {
            return None;
        }
        let ts = candle.open_time.timestamp();
        let bucket_secs = ts - ts.rem_euclid(3_600);
        let bucket_start = Utc.timestamp_opt(bucket_secs, 0).single()?;
        let bucket_end = bucket_start + chrono::Duration::seconds(3_600);
        if ts.rem_euclid(300) != 0
            || candle.close_time != candle.open_time + chrono::Duration::minutes(5)
        {
            return None;
        }

        if let Some(prev) = self.buckets.get(&candle.symbol) {
            if bucket_start > prev.open_time {
                self.buckets.remove(&candle.symbol);
            } else if bucket_start < prev.open_time {
                return None;
            }
        }

        if let Some(entry) = self.buckets.get_mut(&candle.symbol) {
            if candle.open_time <= entry.last_m5_open_time {
                return None;
            }
            entry.started_at_open &=
                candle.open_time == entry.last_m5_open_time + chrono::Duration::minutes(5);
            entry.last_m5_open_time = candle.open_time;
            entry.high = entry.high.max(candle.high);
            entry.low = entry.low.min(candle.low);
            entry.close = candle.close;
            entry.volume += candle.volume;
        } else {
            self.buckets.insert(
                candle.symbol.clone(),
                PendingH1Bar {
                    open_time: bucket_start,
                    last_m5_open_time: candle.open_time,
                    open: candle.open,
                    high: candle.high,
                    low: candle.low,
                    close: candle.close,
                    volume: candle.volume,
                    started_at_open: candle.open_time == bucket_start,
                },
            );
        }

        if candle.close_time >= bucket_end {
            let done = self.buckets.remove(&candle.symbol);
            if let Some(done) = done {
                if done.started_at_open {
                    return Some(ClosedCandle {
                        symbol: candle.symbol.clone(),
                        interval: CandleInterval::H1,
                        open_time: done.open_time,
                        close_time: bucket_end,
                        open: done.open,
                        high: done.high,
                        low: done.low,
                        close: done.close,
                        volume: done.volume,
                    });
                }
            }
        }

        None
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

#[cfg(test)]
mod tests {
    use super::*;

    #[allow(clippy::too_many_arguments)]
    fn m5_candle(
        symbol: &Symbol,
        hour: u32,
        minute: u32,
        o: i64,
        h: i64,
        l: i64,
        c: i64,
        v: i64,
    ) -> ClosedCandle {
        let open_time = Utc.with_ymd_and_hms(2026, 12, 15, hour, minute, 0).unwrap();
        ClosedCandle {
            symbol: symbol.clone(),
            interval: CandleInterval::M5,
            open_time,
            close_time: open_time + chrono::Duration::minutes(5),
            open: Decimal::new(o, 0),
            high: Decimal::new(h, 0),
            low: Decimal::new(l, 0),
            close: Decimal::new(c, 0),
            volume: Decimal::new(v, 0),
        }
    }

    #[test]
    fn h1_rollup_emits_on_55_bar_rejects_partial_hours_and_gaps() {
        let sym = Symbol::parse("BTC/GBP").unwrap();
        let mut rollup = H1Rollup::default();

        // Partial startup hour starting at :20 must not emit at :55 or rollover.
        for m in (20..=55).step_by(5) {
            assert!(rollup
                .push_m5(&m5_candle(&sym, 10, m, 100, 105, 95, 102, 1))
                .is_none());
        }

        // Full hour 11:00..11:55 emits immediately on 11:55.
        for m in (0..=50).step_by(5) {
            let o = 100 + i64::from(m);
            assert!(rollup
                .push_m5(&m5_candle(&sym, 11, m, o, o + 10, o - 5, o + 2, 2))
                .is_none());
        }
        // Duplicate 11:50 M5 candle must be ignored and not double-counted in volume.
        assert!(rollup
            .push_m5(&m5_candle(&sym, 11, 50, 150, 160, 145, 152, 99))
            .is_none());
        let h1 = rollup
            .push_m5(&m5_candle(&sym, 11, 55, 155, 180, 90, 160, 3))
            .expect("11:55 closes H1 immediately");
        assert_eq!(h1.interval, CandleInterval::H1);
        assert_eq!(
            h1.open_time,
            Utc.with_ymd_and_hms(2026, 12, 15, 11, 0, 0).unwrap()
        );
        assert_eq!(
            h1.close_time,
            Utc.with_ymd_and_hms(2026, 12, 15, 12, 0, 0).unwrap()
        );
        assert_eq!(h1.open, Decimal::new(100, 0));
        assert_eq!(h1.high, Decimal::new(180, 0));
        assert_eq!(h1.low, Decimal::new(90, 0));
        assert_eq!(h1.close, Decimal::new(160, 0));
        assert_eq!(h1.volume, Decimal::new(25, 0));

        for (hour, missing) in [(12, 55), (13, 25)] {
            for minute in (0..=55).step_by(5).filter(|m| *m != missing) {
                assert!(
                    rollup
                        .push_m5(&m5_candle(&sym, hour, minute, 100, 105, 95, 102, 1))
                        .is_none(),
                    "missing bar {missing}"
                );
            }
        }
        assert!(rollup
            .push_m5(&m5_candle(&sym, 14, 0, 100, 105, 95, 102, 1))
            .is_none());
    }
}
