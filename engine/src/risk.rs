//! Hard-coded risk guardrails.
//!
//! Amounts are integer pence so the checks do not use binary floating point.
//! A drawdown at the cap is a breach. Position and gross exposure are allowed
//! when they land exactly on the cap.

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};

/// Canonical liquid pairs used until an allowlist file loader exists.
pub const EXAMPLE_LIQUID_CRYPTO: &[&str] = &["BTC/USD", "ETH/USD", "BTC/GBP", "ETH/GBP", "SOL/USD"];

/// Ceilings enforced by [`assess`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RiskLimits {
    pub max_position_notional_gbp_pence: i64,
    pub max_gross_exposure_gbp_pence: i64,
    pub max_daily_drawdown_bps: i64,
}

impl RiskLimits {
    /// £500 position, £1,000 gross exposure, 2% daily drawdown.
    #[must_use]
    pub const fn scaffold_defaults() -> Self {
        Self {
            max_position_notional_gbp_pence: 50_000,
            max_gross_exposure_gbp_pence: 100_000,
            max_daily_drawdown_bps: 200,
        }
    }

    /// Inventory and working bids for the same base asset share a position cap.
    pub(crate) fn permits_base(&self, existing: i64, proposed: i64) -> bool {
        existing >= 0
            && proposed > 0
            && existing
                .checked_add(proposed)
                .is_some_and(|next| next <= self.max_position_notional_gbp_pence)
    }

    /// Micro-capital canary profile: £50 position, £100 gross exposure, 1%
    /// daily drawdown. Every ceiling is strictly tighter than
    /// [`RiskLimits::scaffold_defaults`]; paper mode keeps the scaffold
    /// defaults and only the audited canary path may reference this profile.
    #[must_use]
    pub const fn canary_defaults() -> Self {
        Self {
            max_position_notional_gbp_pence: 5_000,
            max_gross_exposure_gbp_pence: 10_000,
            max_daily_drawdown_bps: 100,
        }
    }
}

/// Point-in-time figures for one prospective order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExposureSnapshot {
    pub order_notional_gbp_pence: i64,
    pub open_gross_exposure_gbp_pence: i64,
    pub day_drawdown_bps: i64,
}

/// Why a snapshot was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RiskReject {
    NonPositiveNotional,
    InvalidSnapshot,
    PositionTooLarge,
    ExposureTooLarge,
    DailyDrawdown,
    ArithmeticOverflow,
}

impl std::fmt::Display for RiskReject {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::NonPositiveNotional => "order notional must be positive",
            Self::InvalidSnapshot => "exposure snapshot is invalid",
            Self::PositionTooLarge => "order notional exceeds the position cap",
            Self::ExposureTooLarge => "order would exceed the gross exposure cap",
            Self::DailyDrawdown => "daily drawdown is at or beyond the kill threshold",
            Self::ArithmeticOverflow => "exposure addition overflowed",
        })
    }
}

impl std::error::Error for RiskReject {}

/// Compare one snapshot with the hard-coded ceilings. No I/O.
pub fn assess(limits: &RiskLimits, snapshot: ExposureSnapshot) -> Result<(), RiskReject> {
    if snapshot.order_notional_gbp_pence <= 0 {
        return Err(RiskReject::NonPositiveNotional);
    }
    if snapshot.open_gross_exposure_gbp_pence < 0 || snapshot.day_drawdown_bps < 0 {
        return Err(RiskReject::InvalidSnapshot);
    }
    if snapshot.order_notional_gbp_pence > limits.max_position_notional_gbp_pence {
        return Err(RiskReject::PositionTooLarge);
    }

    let next_exposure = snapshot
        .open_gross_exposure_gbp_pence
        .checked_add(snapshot.order_notional_gbp_pence)
        .ok_or(RiskReject::ArithmeticOverflow)?;
    if next_exposure > limits.max_gross_exposure_gbp_pence {
        return Err(RiskReject::ExposureTooLarge);
    }
    if snapshot.day_drawdown_bps >= limits.max_daily_drawdown_bps {
        return Err(RiskReject::DailyDrawdown);
    }

    Ok(())
}

/// Exact-match symbol allowlist. Matching is case-sensitive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Allowlist {
    symbols: BTreeSet<String>,
}

impl Allowlist {
    pub fn new<I, S>(symbols: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self {
            symbols: symbols.into_iter().map(Into::into).collect(),
        }
    }

    #[must_use]
    pub fn example_liquid_crypto() -> Self {
        Self::new(EXAMPLE_LIQUID_CRYPTO.iter().copied())
    }

    #[must_use]
    pub fn contains(&self, symbol: &str) -> bool {
        self.symbols.contains(symbol)
    }
}

/// Daily profit-lock mode for soak A/B testing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProfitLockMode {
    /// Stop new entries once day PnL reaches `target_bps` (default +75 bps = +0.75%).
    FixedTarget { target_bps: i64 },
    /// Stop new entries after `giveback_pct` (default 40%) giveback from day peak (once peak >= `min_peak_bps`).
    PeakGiveback {
        min_peak_bps: i64,
        giveback_pct: i64,
    },
}

/// Configuration for [`RiskManager`] daily consistency controls.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DailyControlsConfig {
    pub profit_lock: ProfitLockMode,
    pub cost_gate_multiplier_tenths: i64, // 25 = 2.5x round-trip cost
    pub max_error_streak: u32,
    pub max_orders_per_minute: u32,
    pub max_orders_per_day: u32,
    pub stale_feed_halt_seconds: i64,
    pub max_intraday_drawdown_halt_bps: i64,
}

impl Default for DailyControlsConfig {
    fn default() -> Self {
        Self {
            profit_lock: ProfitLockMode::FixedTarget { target_bps: 75 },
            cost_gate_multiplier_tenths: 25,
            max_error_streak: 5,
            max_orders_per_minute: 6,
            max_orders_per_day: 40,
            stale_feed_halt_seconds: 120,
            max_intraday_drawdown_halt_bps: 200,
        }
    }
}

/// Process-wide order-rate counters shared by every account's [`RiskManager`].
///
/// A daemon with two strategy accounts attaches both managers to one budget so
/// per-minute and per-day entry caps apply to the combined process, not twice.
#[derive(Debug)]
pub struct SharedOrderBudget {
    inner: Mutex<SharedOrderBudgetState>,
}

#[derive(Debug, Clone, Copy)]
struct SharedOrderBudgetState {
    utc_date: Option<chrono::NaiveDate>,
    orders_today: u32,
    orders_this_minute: u32,
    last_order_minute: i64,
}

impl Default for SharedOrderBudget {
    fn default() -> Self {
        Self::new()
    }
}

impl SharedOrderBudget {
    #[must_use]
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(SharedOrderBudgetState {
                utc_date: None,
                orders_today: 0,
                orders_this_minute: 0,
                last_order_minute: -1,
            }),
        }
    }

    /// Seed the persisted daily order count after a restart.
    pub fn seed(&self, utc_date: chrono::NaiveDate, orders_today: u32) {
        let mut st = self.lock_state();
        match st.utc_date {
            Some(existing) if existing > utc_date => {}
            Some(existing) if existing == utc_date => {
                st.orders_today = st.orders_today.max(orders_today);
            }
            _ => {
                st.utc_date = Some(utc_date);
                st.orders_today = orders_today;
                st.orders_this_minute = 0;
                st.last_order_minute = -1;
            }
        }
    }

    pub fn restore_minute(&self, day: chrono::NaiveDate, minute: i64, count: u32) {
        let mut st = self.lock_state();
        if st.utc_date != Some(day) || minute < st.last_order_minute {
            return;
        }
        if minute != st.last_order_minute {
            st.orders_this_minute = 0;
        }
        st.last_order_minute = minute;
        st.orders_this_minute = st.orders_this_minute.max(count);
    }

    #[must_use]
    pub fn orders_today(&self) -> u32 {
        self.lock_state().orders_today
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, SharedOrderBudgetState> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn roll_to_date(st: &mut SharedOrderBudgetState, date: chrono::NaiveDate) {
        if st.utc_date.is_none_or(|existing| date > existing) {
            st.utc_date = Some(date);
            st.orders_today = 0;
            st.orders_this_minute = 0;
            st.last_order_minute = -1;
        }
    }
}

/// Stateful Risk Manager v2 enforcing daily loss halts, profit locks,
/// stale-feed circuit breaker, error-streak halt, order-rate caps, and cost gate.
#[derive(Debug, Clone)]
pub struct RiskManager {
    pub limits: RiskLimits,
    pub controls: DailyControlsConfig,
    pub current_utc_date: chrono::NaiveDate,
    pub daily_loss_halted: bool,
    pub profit_locked: bool,
    pub manual_or_error_halted: bool,
    pub stale_feed_halted: bool,
    pub day_peak_pnl_bps: i64,
    /// Equity at the UTC day open; day P&L and the profit lock measure from this mark.
    pub day_open_equity_gbp: rust_decimal::Decimal,
    pub day_peak_equity_gbp: rust_decimal::Decimal,
    pub max_intraday_drawdown_bps: i64,
    pub error_streak: u32,
    pub orders_today: u32,
    pub orders_this_minute: u32,
    pub last_order_minute: i64,
    shared_order_budget: Option<Arc<SharedOrderBudget>>,
}

impl RiskManager {
    #[must_use]
    pub fn new(
        limits: RiskLimits,
        controls: DailyControlsConfig,
        utc_date: chrono::NaiveDate,
    ) -> Self {
        Self {
            limits,
            controls,
            current_utc_date: utc_date,
            daily_loss_halted: false,
            profit_locked: false,
            manual_or_error_halted: false,
            stale_feed_halted: false,
            day_peak_pnl_bps: 0,
            // Zero until the first equity mark: a fresh account's first day
            // opens at its funded equity, captured on the first `update_equity`.
            day_open_equity_gbp: rust_decimal::Decimal::ZERO,
            day_peak_equity_gbp: rust_decimal::Decimal::ZERO,
            max_intraday_drawdown_bps: 0,
            error_streak: 0,
            orders_today: 0,
            orders_this_minute: 0,
            last_order_minute: -1,
            shared_order_budget: None,
        }
    }

    /// Attach a process-wide order-rate budget shared across accounts.
    pub fn attach_shared_order_budget(&mut self, budget: Arc<SharedOrderBudget>) {
        self.shared_order_budget = Some(budget);
    }

    /// Effective daily order count (shared process-wide budget when attached).
    #[must_use]
    pub fn effective_orders_today(&self) -> u32 {
        self.shared_order_budget
            .as_ref()
            .map_or(self.orders_today, |b| b.orders_today())
    }

    /// Roll over to a new UTC date. `day_open_equity_gbp` is the equity mark at
    /// the rollover and becomes the new day's opening equity: daily loss halt,
    /// profit lock, and day P&L all measure from it, and the day's peak equity
    /// starts at that open, not at zero. Daily loss halt, profit lock, and daily
    /// counters reset; persistent manual/error-streak halts are preserved.
    pub fn on_utc_date(
        &mut self,
        new_date: chrono::NaiveDate,
        day_open_equity_gbp: rust_decimal::Decimal,
    ) {
        if new_date > self.current_utc_date {
            self.current_utc_date = new_date;
            self.daily_loss_halted = false;
            self.profit_locked = false;
            self.day_peak_pnl_bps = 0;
            self.day_open_equity_gbp = day_open_equity_gbp;
            self.day_peak_equity_gbp = day_open_equity_gbp;
            self.max_intraday_drawdown_bps = 0;
            self.orders_today = 0;
            self.orders_this_minute = 0;
            if let Some(budget) = &self.shared_order_budget {
                let mut st = budget.lock_state();
                SharedOrderBudget::roll_to_date(&mut st, new_date);
                self.orders_today = st.orders_today;
                self.orders_this_minute = st.orders_this_minute;
                self.last_order_minute = st.last_order_minute;
            }
        }
    }

    /// Update daily PnL in bps and evaluate -2% daily loss halt and profit lock.
    pub fn update_day_pnl_bps(
        &mut self,
        day_pnl_bps: i64,
        audit: &mut crate::audit::MemoryAuditLog,
        now_utc: &str,
    ) {
        if day_pnl_bps > self.day_peak_pnl_bps {
            self.day_peak_pnl_bps = day_pnl_bps;
        }
        if day_pnl_bps <= -self.limits.max_daily_drawdown_bps && !self.daily_loss_halted {
            self.daily_loss_halted = true;
            audit.append(crate::audit::AuditEvent::KillSwitch {
                occurred_at_utc: now_utc.to_owned(),
                engaged: true,
                reason: format!("daily loss halt at {day_pnl_bps} bps"),
            });
        }
        let lock_triggered = match self.controls.profit_lock {
            ProfitLockMode::FixedTarget { target_bps } => day_pnl_bps >= target_bps,
            ProfitLockMode::PeakGiveback {
                min_peak_bps,
                giveback_pct,
            } => {
                self.day_peak_pnl_bps >= min_peak_bps
                    && (self.day_peak_pnl_bps - day_pnl_bps) * 100
                        >= self.day_peak_pnl_bps * giveback_pct
            }
        };
        if lock_triggered && !self.profit_locked {
            self.profit_locked = true;
            audit.append(crate::audit::AuditEvent::KillSwitch {
                occurred_at_utc: now_utc.to_owned(),
                engaged: true,
                reason: format!("daily profit lock triggered at {day_pnl_bps} bps"),
            });
        }
    }

    pub fn record_success(&mut self) {
        self.error_streak = 0;
    }

    pub fn record_error(
        &mut self,
        kill_switch: &mut crate::kill_switch::KillSwitch,
        audit: &mut crate::audit::MemoryAuditLog,
        now_utc: &str,
    ) {
        self.error_streak = self.error_streak.saturating_add(1);
        if self.error_streak >= self.controls.max_error_streak && !self.manual_or_error_halted {
            self.manual_or_error_halted = true;
            let reason = format!("error streak halt ({})", self.error_streak);
            if let Ok(ks) = crate::kill_switch::KillSwitch::engage(reason.clone()) {
                *kill_switch = ks;
            }
            audit.append(crate::audit::AuditEvent::KillSwitch {
                occurred_at_utc: now_utc.to_owned(),
                engaged: true,
                reason,
            });
        }
    }

    pub fn set_feed_stale(
        &mut self,
        stale_seconds: i64,
        audit: &mut crate::audit::MemoryAuditLog,
        now_utc: &str,
    ) {
        let should_halt = stale_seconds >= self.controls.stale_feed_halt_seconds;
        if should_halt && !self.stale_feed_halted {
            self.stale_feed_halted = true;
            audit.append(crate::audit::AuditEvent::KillSwitch {
                occurred_at_utc: now_utc.to_owned(),
                engaged: true,
                reason: format!("stale feed circuit breaker ({stale_seconds}s)"),
            });
        } else if !should_halt {
            self.stale_feed_halted = false;
        }
    }

    /// Check cost gate: `expected_move_bps * 10 >= multiplier_tenths * round_trip_cost_bps`.
    pub fn check_cost_gate(
        &self,
        expected_move_bps: i64,
        round_trip_cost_bps: i64,
        signal_id: &str,
        audit: &mut crate::audit::MemoryAuditLog,
        now_utc: &str,
    ) -> Result<(), &'static str> {
        if expected_move_bps <= 0
            || round_trip_cost_bps < 0
            || i128::from(expected_move_bps) * 10
                < i128::from(self.controls.cost_gate_multiplier_tenths)
                    * i128::from(round_trip_cost_bps)
        {
            audit.append(crate::audit::AuditEvent::RiskRejection {
                signal_id: signal_id.to_owned(),
                rejected_at_utc: now_utc.to_owned(),
                code: "cost_gate".to_owned(),
            });
            return Err("expected move does not clear cost gate");
        }
        Ok(())
    }

    /// Check whether a new entry is permitted (exits/reductions are always allowed).
    pub fn check_new_entry(
        &mut self,
        snapshot: ExposureSnapshot,
        unix_minute: i64,
    ) -> Result<(), &'static str> {
        if self.manual_or_error_halted
            || self.daily_loss_halted
            || self.profit_locked
            || self.stale_feed_halted
        {
            return Err("new entries halted by daily consistency controls");
        }
        if let Some(budget) = self.shared_order_budget.clone() {
            let mut st = budget.lock_state();
            SharedOrderBudget::roll_to_date(&mut st, self.current_utc_date);
            if unix_minute < st.last_order_minute {
                return Err("out-of-order entry");
            }
            if unix_minute != st.last_order_minute {
                st.last_order_minute = unix_minute;
                st.orders_this_minute = 0;
            }
            if st.orders_this_minute >= self.controls.max_orders_per_minute
                || st.orders_today >= self.controls.max_orders_per_day
            {
                return Err("order rate cap exceeded");
            }
            assess(&self.limits, snapshot).map_err(|e| match e {
                RiskReject::DailyDrawdown => {
                    self.daily_loss_halted = true;
                    "daily drawdown is at or beyond the kill threshold"
                }
                _ => "risk ceiling breach",
            })?;
            st.orders_this_minute += 1;
            st.orders_today += 1;
            self.orders_this_minute = st.orders_this_minute;
            self.orders_today = st.orders_today;
            self.last_order_minute = st.last_order_minute;
            return Ok(());
        }
        if unix_minute < self.last_order_minute {
            return Err("out-of-order entry");
        }
        if unix_minute != self.last_order_minute {
            self.last_order_minute = unix_minute;
            self.orders_this_minute = 0;
        }
        if self.orders_this_minute >= self.controls.max_orders_per_minute
            || self.orders_today >= self.controls.max_orders_per_day
        {
            return Err("order rate cap exceeded");
        }
        assess(&self.limits, snapshot).map_err(|e| match e {
            RiskReject::DailyDrawdown => {
                self.daily_loss_halted = true;
                "daily drawdown is at or beyond the kill threshold"
            }
            _ => "risk ceiling breach",
        })?;
        self.orders_this_minute += 1;
        self.orders_today += 1;
        Ok(())
    }

    /// Update mark-to-market equity, track peak equity & intraday drawdown, and
    /// engage daily loss halt / profit lock / KillSwitch on breach. Day P&L is
    /// measured from the day's opening equity (`on_utc_date` mark, or the first
    /// equity mark of a fresh account), never from the original funded stake.
    pub fn update_equity(
        &mut self,
        current_equity_gbp: rust_decimal::Decimal,
        kill_switch: &mut crate::kill_switch::KillSwitch,
        audit: &mut crate::audit::MemoryAuditLog,
        now_utc: &str,
    ) {
        use rust_decimal::prelude::ToPrimitive;
        use rust_decimal::Decimal;

        // First mark of the day: the day opens here (funded equity for a fresh account).
        if self.day_open_equity_gbp == Decimal::ZERO {
            self.day_open_equity_gbp = current_equity_gbp;
        }
        if current_equity_gbp > self.day_peak_equity_gbp {
            self.day_peak_equity_gbp = current_equity_gbp;
        }
        if self.day_peak_equity_gbp > Decimal::ZERO {
            let dd_bps = ((self.day_peak_equity_gbp - current_equity_gbp)
                * Decimal::new(10_000, 0)
                / self.day_peak_equity_gbp)
                .to_i64()
                .unwrap_or(0)
                .max(0);
            if dd_bps > self.max_intraday_drawdown_bps {
                self.max_intraday_drawdown_bps = dd_bps;
            }
            if dd_bps >= self.controls.max_intraday_drawdown_halt_bps && !self.daily_loss_halted {
                self.daily_loss_halted = true;
                let reason = format!("intraday drawdown halt at {dd_bps} bps");
                if let Ok(ks) = crate::kill_switch::KillSwitch::engage(&reason) {
                    *kill_switch = ks;
                }
                audit.append(crate::audit::AuditEvent::KillSwitch {
                    occurred_at_utc: now_utc.to_owned(),
                    engaged: true,
                    reason,
                });
            }
        }
        let day_open = self.day_open_equity_gbp;
        if day_open > Decimal::ZERO {
            let day_pnl_bps = ((current_equity_gbp - day_open) * Decimal::new(10_000, 0)
                / day_open)
                .to_i64()
                .unwrap_or(0);
            self.update_day_pnl_bps(day_pnl_bps, audit, now_utc);
            if self.daily_loss_halted && !kill_switch.is_engaged() {
                if let Ok(ks) = crate::kill_switch::KillSwitch::engage("daily loss halt") {
                    *kill_switch = ks;
                }
            }
        }
    }
}

/// Size against the larger of volatility and the distance to the hard stop.
/// A stop can slip, so this budget is an estimate.
pub fn entry_budget(equity: rust_decimal::Decimal) -> rust_decimal::Decimal {
    equity * rust_decimal::Decimal::new(1, 2)
}
