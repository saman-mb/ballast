//! View state for the operator shell.

use crate::health::{HealthReport, HealthStatus, MarketTelemetryView, TelemetryReport};
use crate::ledger::{
    AccountView, AuditEntry, DailyStatView, EquitySnapshotView, FillView, LedgerSnapshot,
    OrderView, PositionView, RecentOrderView,
};
use crate::operator::OperatorUi;
use crate::regime::RegimeState;
use rust_decimal::Decimal;
use std::collections::BTreeMap;
use std::str::FromStr;

/// Feed staleness derived from the health endpoint's status field.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FeedState {
    Fresh,
    Stale(String),
    Unknown(String),
}

impl FeedState {
    #[must_use]
    pub fn label(&self) -> &'static str {
        match self {
            Self::Fresh => "fresh",
            Self::Stale(_) => "stale",
            Self::Unknown(_) => "unknown",
        }
    }

    #[must_use]
    pub fn detail(&self) -> Option<&str> {
        match self {
            Self::Fresh => None,
            Self::Stale(detail) | Self::Unknown(detail) => Some(detail.as_str()),
        }
    }
}

/// Result of one ledger + health poll.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PollOutcome {
    pub ledger: Result<LedgerSnapshot, String>,
    pub health: Result<HealthReport, String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChartTimeframe {
    M5,
    H1,
}

impl ChartTimeframe {
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::M5 => "5m",
            Self::H1 => "1h",
        }
    }
}

/// Everything the shell renders. Initial state is fail-safe: mode paper and
/// the kill switch engaged until the ledger or health endpoint says otherwise.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ViewState {
    pub mode: String,
    pub kill_switch_engaged: bool,
    pub kill_switch_reason: String,
    pub feed: FeedState,
    pub health_status: String,
    pub health_reachable: bool,
    pub health_reason: Option<String>,
    pub stuck_orders: usize,
    pub ledger_loaded: bool,
    pub ledger_error: Option<String>,
    pub open_orders: usize,
    pub fills: usize,
    pub accounts: Vec<AccountView>,
    pub positions: Vec<PositionView>,
    pub working_orders: Vec<OrderView>,
    pub recent_fills: Vec<FillView>,
    pub recent_orders: Vec<RecentOrderView>,
    pub audit: Vec<AuditEntry>,
    pub equity_snapshots: Vec<EquitySnapshotView>,
    pub daily_stats: Vec<DailyStatView>,
    pub fill_counts_by_account: BTreeMap<String, usize>,
    pub ledger_regimes: BTreeMap<String, RegimeState>,
    pub health_regimes: BTreeMap<String, RegimeState>,
    pub feed_latency_ms: Option<u64>,
    pub selected_account: Option<String>,
    pub operator: OperatorUi,
    pub health_ledger_mismatch: Option<String>,
    pub viewport: (u16, u16),
    pub telemetry: Option<TelemetryReport>,
    pub selected_symbol_idx: usize,
    pub chart_timeframe: ChartTimeframe,
}

impl Default for ViewState {
    fn default() -> Self {
        Self::new()
    }
}

impl ViewState {
    #[must_use]
    pub fn new() -> Self {
        Self {
            mode: "paper".to_owned(),
            kill_switch_engaged: true,
            kill_switch_reason: "kill switch engaged by default".to_owned(),
            feed: FeedState::Unknown("not polled yet".to_owned()),
            health_status: "unknown".to_owned(),
            health_reachable: false,
            health_reason: None,
            stuck_orders: 0,
            ledger_loaded: false,
            ledger_error: None,
            open_orders: 0,
            fills: 0,
            accounts: Vec::new(),
            positions: Vec::new(),
            working_orders: Vec::new(),
            recent_fills: Vec::new(),
            recent_orders: Vec::new(),
            audit: Vec::new(),
            equity_snapshots: Vec::new(),
            daily_stats: Vec::new(),
            fill_counts_by_account: BTreeMap::new(),
            ledger_regimes: BTreeMap::new(),
            health_regimes: BTreeMap::new(),
            feed_latency_ms: None,
            selected_account: None,
            operator: OperatorUi::new(),
            health_ledger_mismatch: None,
            viewport: (0, 0),
            telemetry: None,
            selected_symbol_idx: 0,
            chart_timeframe: ChartTimeframe::M5,
        }
    }

    pub fn apply_telemetry(&mut self, telemetry: Option<TelemetryReport>) {
        if let Some(t) = telemetry {
            if !t.markets.is_empty() && self.selected_symbol_idx >= t.markets.len() {
                self.selected_symbol_idx = 0;
            }
            self.telemetry = Some(t);
        }
    }

    pub fn cycle_symbol(&mut self, forward: bool) {
        let len = self.telemetry.as_ref().map_or(0, |t| t.markets.len());
        if len == 0 {
            self.selected_symbol_idx = 0;
            return;
        }
        if forward {
            self.selected_symbol_idx = (self.selected_symbol_idx + 1) % len;
        } else {
            self.selected_symbol_idx = (self.selected_symbol_idx + len - 1) % len;
        }
    }

    pub fn toggle_timeframe(&mut self) {
        self.chart_timeframe = match self.chart_timeframe {
            ChartTimeframe::M5 => ChartTimeframe::H1,
            ChartTimeframe::H1 => ChartTimeframe::M5,
        };
    }

    #[must_use]
    pub fn selected_market(&self) -> Option<&MarketTelemetryView> {
        let t = self.telemetry.as_ref()?;
        t.markets
            .get(self.selected_symbol_idx)
            .or_else(|| t.markets.first())
    }

    /// Apply one poll result, keeping ledger facts authoritative for the kill
    /// switch and open-order count (mirroring the `status` CLI).
    pub fn apply_poll(&mut self, outcome: &PollOutcome) {
        self.apply_ledger(&outcome.ledger);
        self.apply_health(&outcome.health);
    }

    pub fn apply_ledger(&mut self, result: &Result<LedgerSnapshot, String>) {
        match result {
            Ok(snapshot) => {
                self.ledger_loaded = true;
                self.ledger_error = None;
                self.kill_switch_engaged = snapshot.kill_switch_engaged;
                self.kill_switch_reason = snapshot.kill_switch_reason.clone();
                self.open_orders = snapshot.open_orders;
                self.fills = snapshot.fills;
                self.accounts = snapshot.accounts.clone();
                self.positions = snapshot.positions.clone();
                self.working_orders = snapshot.working_orders.clone();
                self.recent_fills = snapshot.recent_fills.clone();
                self.recent_orders = snapshot.recent_orders.clone();
                self.audit = snapshot.audit.clone();
                self.equity_snapshots = snapshot.equity_snapshots.clone();
                self.daily_stats = snapshot.daily_stats.clone();
                self.fill_counts_by_account = snapshot.fill_counts_by_account.clone();
                self.ledger_regimes = snapshot.ledger_regimes.clone();
                if let Some(selected) = &self.selected_account {
                    if !self.accounts.iter().any(|a| &a.account_id == selected) {
                        self.selected_account = None;
                    }
                }
            }
            Err(err) => {
                self.ledger_loaded = false;
                self.ledger_error = Some(err.clone());
            }
        }
    }

    pub fn apply_health(&mut self, result: &Result<HealthReport, String>) {
        match result {
            Ok(report) => {
                self.mode = report.mode.clone();
                self.health_reachable = true;
                self.health_status = report.status.as_str().to_owned();
                self.health_reason = report.reason.clone();
                self.stuck_orders = report.stuck_orders;
                self.health_regimes = report.regimes.clone();
                self.feed_latency_ms = report.feed_latency_ms;
                self.feed = match report.status {
                    HealthStatus::Stale => FeedState::Stale(
                        report
                            .reason
                            .clone()
                            .unwrap_or_else(|| "feed stale".to_owned()),
                    ),
                    HealthStatus::Halt => {
                        FeedState::Unknown("not reported while halted".to_owned())
                    }
                    HealthStatus::Ok | HealthStatus::Stuck => FeedState::Fresh,
                };
                let health_engaged = report
                    .kill_switch_engaged
                    .or_else(|| (report.status == HealthStatus::Halt).then_some(true));
                if !self.ledger_loaded && health_engaged == Some(true) {
                    self.kill_switch_engaged = true;
                    self.kill_switch_reason = report
                        .reason
                        .clone()
                        .unwrap_or_else(|| "kill switch engaged".to_owned());
                }
                self.health_ledger_mismatch = match (self.ledger_loaded, health_engaged) {
                    (true, Some(health)) if health != self.kill_switch_engaged => Some(format!(
                        "health endpoint reports kill_switch_engaged={health} but ledger reports {}",
                        self.kill_switch_engaged
                    )),
                    _ => None,
                };
            }
            Err(err) => {
                self.health_reachable = false;
                self.health_status = "unreachable".to_owned();
                self.health_reason = Some(err.clone());
                self.feed = FeedState::Unknown(err.clone());
                self.stuck_orders = 0;
                self.feed_latency_ms = None;
                self.health_regimes.clear();
                self.health_ledger_mismatch = None;
            }
        }
    }

    #[must_use]
    pub fn kill_switch_label(&self) -> &'static str {
        if self.kill_switch_engaged {
            "ENGAGED"
        } else {
            "CLEAR"
        }
    }

    /// Per-symbol regimes: health-document values win, with ledger snapshots
    /// filling in symbols the health document does not report.
    #[must_use]
    pub fn effective_regimes(&self) -> BTreeMap<String, RegimeState> {
        let mut regimes = self.ledger_regimes.clone();
        for (symbol, regime) in &self.health_regimes {
            regimes.insert(symbol.clone(), *regime);
        }
        regimes
    }

    /// Cycle through `all accounts` and each paper account.
    pub fn cycle_account(&mut self, forward: bool) {
        let mut options: Vec<Option<String>> = vec![None];
        options.extend(self.accounts.iter().map(|a| Some(a.account_id.clone())));
        if options.len() <= 1 {
            self.selected_account = None;
            return;
        }
        let current = options
            .iter()
            .position(|option| *option == self.selected_account)
            .unwrap_or(0);
        let next = if forward {
            (current + 1) % options.len()
        } else {
            (current + options.len() - 1) % options.len()
        };
        self.selected_account = options[next].clone();
    }

    /// Select an account by id, or all accounts when `None` or unknown.
    pub fn select_account(&mut self, account_id: Option<String>) {
        self.selected_account = match account_id {
            Some(id) if self.accounts.iter().any(|a| a.account_id == id) => Some(id),
            _ => None,
        };
    }

    #[must_use]
    pub fn accounts_in_scope(&self) -> Vec<&AccountView> {
        match &self.selected_account {
            None => self.accounts.iter().collect(),
            Some(id) => self
                .accounts
                .iter()
                .filter(|a| &a.account_id == id)
                .collect(),
        }
    }

    #[must_use]
    pub fn positions_in_scope(&self) -> Vec<&PositionView> {
        self.positions
            .iter()
            .filter(|p| match &self.selected_account {
                None => true,
                Some(id) => &p.account_id == id,
            })
            .filter(|p| match Decimal::from_str(&p.quantity) {
                Ok(qty) => qty > Decimal::ZERO,
                Err(_) => true,
            })
            .collect()
    }

    #[must_use]
    pub fn working_orders_in_scope(&self) -> Vec<&OrderView> {
        self.working_orders
            .iter()
            .filter(|o| match &self.selected_account {
                None => true,
                Some(id) => &o.account_id == id,
            })
            .collect()
    }

    #[must_use]
    pub fn fills_in_scope(&self) -> Vec<&FillView> {
        self.recent_fills
            .iter()
            .filter(|f| match &self.selected_account {
                None => true,
                Some(id) => f.account_id.as_deref() == Some(id.as_str()),
            })
            .collect()
    }

    #[must_use]
    pub fn fills_in_scope_count(&self) -> usize {
        match &self.selected_account {
            None => self.fills,
            Some(id) => self.fill_counts_by_account.get(id).copied().unwrap_or(0),
        }
    }

    #[must_use]
    pub fn orders_in_scope(&self) -> Vec<&RecentOrderView> {
        self.recent_orders
            .iter()
            .filter(|o| match &self.selected_account {
                None => true,
                Some(id) => o.account_id.as_deref() == Some(id.as_str()),
            })
            .collect()
    }

    #[must_use]
    pub fn audit_in_scope(&self) -> Vec<&AuditEntry> {
        self.audit
            .iter()
            .filter(|row| match &self.selected_account {
                None => true,
                Some(id) => match &row.account_id {
                    None => true,
                    Some(account) => account == id,
                },
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ledger::{
        AccountView, AuditEntry, AuditKind, FillView, LedgerSnapshot, PositionView, RecentOrderView,
    };

    fn state_with_accounts() -> ViewState {
        let snapshot = LedgerSnapshot {
            kill_switch_engaged: false,
            kill_switch_reason: "ok".to_owned(),
            open_orders: 1,
            fills: 2,
            accounts: vec![
                AccountView {
                    account_id: "strategy_a".to_owned(),
                    strategy_id: "trend".to_owned(),
                    starting_equity_gbp: "1000.00".to_owned(),
                    cash_gbp: "1012.10".to_owned(),
                },
                AccountView {
                    account_id: "strategy_b".to_owned(),
                    strategy_id: "range".to_owned(),
                    starting_equity_gbp: "1000.00".to_owned(),
                    cash_gbp: "994.79".to_owned(),
                },
            ],
            positions: vec![
                PositionView {
                    account_id: "strategy_a".to_owned(),
                    symbol: "BTC/GBP".to_owned(),
                    quantity: "0.001".to_owned(),
                    avg_entry_price: "50000.25".to_owned(),
                    updated_at_utc: "2026-12-14T10:00:00Z".to_owned(),
                },
                PositionView {
                    account_id: "strategy_b".to_owned(),
                    symbol: "ETH/GBP".to_owned(),
                    quantity: "0.02".to_owned(),
                    avg_entry_price: "2000.50".to_owned(),
                    updated_at_utc: "2026-12-14T10:00:00Z".to_owned(),
                },
            ],
            working_orders: Vec::new(),
            recent_fills: vec![
                FillView {
                    fill_id: "fill-a".to_owned(),
                    order_id: "ord-a".to_owned(),
                    account_id: Some("strategy_a".to_owned()),
                    filled_at_utc: "2026-12-14T10:00:00Z".to_owned(),
                    symbol: "BTC/GBP".to_owned(),
                    side: Some("buy".to_owned()),
                    quantity: "0.001".to_owned(),
                    price: "50000.25".to_owned(),
                    fee_amount: "0.12".to_owned(),
                    fee_asset: "GBP".to_owned(),
                    gbp_value: "50.00025".to_owned(),
                    gbp_fx_rate: "1".to_owned(),
                    gbp_fx_source: "native_gbp".to_owned(),
                },
                FillView {
                    fill_id: "fill-b".to_owned(),
                    order_id: "ord-b".to_owned(),
                    account_id: Some("strategy_b".to_owned()),
                    filled_at_utc: "2026-12-14T11:00:00Z".to_owned(),
                    symbol: "ETH/GBP".to_owned(),
                    side: Some("sell".to_owned()),
                    quantity: "0.02".to_owned(),
                    price: "2000.50".to_owned(),
                    fee_amount: "0.08".to_owned(),
                    fee_asset: "GBP".to_owned(),
                    gbp_value: "40.01".to_owned(),
                    gbp_fx_rate: "1".to_owned(),
                    gbp_fx_source: "native_gbp".to_owned(),
                },
            ],
            recent_orders: vec![RecentOrderView {
                order_id: "ord-a".to_owned(),
                account_id: Some("strategy_a".to_owned()),
                created_at_utc: "2026-12-14T10:00:00Z".to_owned(),
                symbol: "BTC/GBP".to_owned(),
                side: "buy".to_owned(),
                order_type: "market".to_owned(),
                quantity: "0.001".to_owned(),
                limit_price: None,
                status: "filled".to_owned(),
            }],
            audit: vec![
                AuditEntry {
                    occurred_at_utc: "2026-12-14T10:00:01Z".to_owned(),
                    kind: AuditKind::Fill,
                    account_id: Some("strategy_a".to_owned()),
                    summary: "fill-a".to_owned(),
                },
                AuditEntry {
                    occurred_at_utc: "2026-12-14T11:00:01Z".to_owned(),
                    kind: AuditKind::Fill,
                    account_id: Some("strategy_b".to_owned()),
                    summary: "fill-b".to_owned(),
                },
                AuditEntry {
                    occurred_at_utc: "2026-12-14T12:00:00Z".to_owned(),
                    kind: AuditKind::KillSwitch,
                    account_id: None,
                    summary: "kill_switch CLEAR".to_owned(),
                },
            ],
            equity_snapshots: Vec::new(),
            daily_stats: Vec::new(),
            fill_counts_by_account: [("strategy_a".to_owned(), 1), ("strategy_b".to_owned(), 1)]
                .into_iter()
                .collect(),
            ledger_regimes: BTreeMap::new(),
        };
        let mut state = ViewState::new();
        state.apply_ledger(&Ok(snapshot));
        state
    }

    #[test]
    fn account_cycle_and_scope_filtering_isolate_account_rows() {
        let mut state = state_with_accounts();
        assert_eq!(state.selected_account, None);
        assert_eq!(state.accounts_in_scope().len(), 2);
        assert_eq!(state.fills_in_scope().len(), 2);
        assert_eq!(state.fills_in_scope_count(), 2);
        assert_eq!(state.audit_in_scope().len(), 3);

        state.cycle_account(true);
        assert_eq!(state.selected_account.as_deref(), Some("strategy_a"));
        assert_eq!(state.accounts_in_scope().len(), 1);
        assert_eq!(state.positions_in_scope().len(), 1);
        assert_eq!(state.positions_in_scope()[0].symbol, "BTC/GBP");
        assert_eq!(state.fills_in_scope().len(), 1);
        assert_eq!(state.fills_in_scope()[0].fill_id, "fill-a");
        assert_eq!(state.fills_in_scope_count(), 1);
        assert_eq!(state.orders_in_scope().len(), 1);
        assert_eq!(state.orders_in_scope()[0].order_id, "ord-a");
        // Account rows for strategy_b are hidden; the global kill-switch row stays.
        let audit = state.audit_in_scope();
        assert!(audit.iter().any(|row| row.summary == "fill-a"));
        assert!(audit.iter().any(|row| row.summary == "kill_switch CLEAR"));
        assert!(!audit.iter().any(|row| row.summary == "fill-b"));

        state.cycle_account(true);
        assert_eq!(state.selected_account.as_deref(), Some("strategy_b"));
        assert_eq!(state.fills_in_scope()[0].fill_id, "fill-b");
        assert_eq!(state.positions_in_scope()[0].symbol, "ETH/GBP");
        assert!(state.orders_in_scope().is_empty());

        state.cycle_account(true);
        assert_eq!(state.selected_account, None);
        assert_eq!(state.fills_in_scope().len(), 2);

        state.cycle_account(false);
        assert_eq!(state.selected_account.as_deref(), Some("strategy_b"));
    }

    #[test]
    fn ledger_refresh_keeps_valid_selection_and_resets_missing_account() {
        let mut state = state_with_accounts();
        state.select_account(Some("strategy_b".to_owned()));
        assert_eq!(state.selected_account.as_deref(), Some("strategy_b"));

        let mut snapshot = LedgerSnapshot {
            kill_switch_engaged: false,
            kill_switch_reason: "ok".to_owned(),
            open_orders: 0,
            fills: 0,
            accounts: vec![AccountView {
                account_id: "strategy_a".to_owned(),
                strategy_id: "trend".to_owned(),
                starting_equity_gbp: "1000.00".to_owned(),
                cash_gbp: "1000.00".to_owned(),
            }],
            positions: Vec::new(),
            working_orders: Vec::new(),
            recent_fills: Vec::new(),
            recent_orders: Vec::new(),
            audit: Vec::new(),
            equity_snapshots: Vec::new(),
            daily_stats: Vec::new(),
            fill_counts_by_account: BTreeMap::new(),
            ledger_regimes: BTreeMap::new(),
        };
        state.apply_ledger(&Ok(snapshot.clone()));
        assert_eq!(state.selected_account, None);

        state.select_account(Some("strategy_a".to_owned()));
        snapshot.kill_switch_reason = "again".to_owned();
        state.apply_ledger(&Ok(snapshot));
        assert_eq!(state.selected_account.as_deref(), Some("strategy_a"));
    }

    #[test]
    fn health_regimes_override_and_health_errors_fall_back_to_ledger_regimes() {
        let mut state = ViewState::new();
        state
            .ledger_regimes
            .insert("BTC/GBP".to_owned(), RegimeState::Range);
        state
            .ledger_regimes
            .insert("SOL/GBP".to_owned(), RegimeState::Illiquid);

        let report = HealthReport {
            status: HealthStatus::Ok,
            mode: "paper".to_owned(),
            reason: None,
            kill_switch_engaged: Some(false),
            stuck_orders: 0,
            regimes: [
                ("BTC/GBP".to_owned(), RegimeState::Trend),
                ("ETH/GBP".to_owned(), RegimeState::Chaos),
            ]
            .into_iter()
            .collect(),
            feed_latency_ms: Some(42),
            telemetry: false,
        };
        state.apply_health(&Ok(report));
        let regimes = state.effective_regimes();
        assert_eq!(regimes["BTC/GBP"], RegimeState::Trend);
        assert_eq!(regimes["ETH/GBP"], RegimeState::Chaos);
        assert_eq!(regimes["SOL/GBP"], RegimeState::Illiquid);
        assert_eq!(state.feed_latency_ms, Some(42));

        state.apply_health(&Err("connection refused".to_owned()));
        let regimes = state.effective_regimes();
        assert_eq!(regimes["BTC/GBP"], RegimeState::Range);
        assert_eq!(regimes["SOL/GBP"], RegimeState::Illiquid);
        assert_eq!(state.feed_latency_ms, None);
    }

    #[test]
    fn zero_quantity_positions_are_not_open_positions() {
        let mut state = ViewState::new();
        state.positions.push(PositionView {
            account_id: "strategy_a".to_owned(),
            symbol: "BTC/GBP".to_owned(),
            quantity: "0".to_owned(),
            avg_entry_price: "50000".to_owned(),
            updated_at_utc: "2026-12-14T10:00:00Z".to_owned(),
        });
        assert!(state.positions_in_scope().is_empty());
    }
}
