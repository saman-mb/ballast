//! View state for the operator shell.

use crate::chart::ChartIndicators;
use crate::health::{
    ActiveStrategyView, AgentBrainView, DecisionCoverage, HealthReport, HealthStatus,
    MarketTelemetryView, StrategySpecView, TelemetryCandleView, TelemetryReport,
};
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
    fn from_health(report: &HealthReport) -> Self {
        let journal_fault = report.decisions.journal_fault == Some(true);
        let stale = match report.feed_stale {
            Some(stale) => stale,
            None if journal_fault || report.decisions.session_id.is_some() => {
                return Self::Unknown("feed status unavailable".to_owned());
            }
            // Older engines only identify feed state through the overall status.
            None => match report.status {
                HealthStatus::Halt => return Self::Unknown("not reported while halted".to_owned()),
                HealthStatus::Ok | HealthStatus::Stuck => false,
                HealthStatus::Stale => true,
            },
        };
        if !stale {
            return Self::Fresh;
        }
        let reason = report
            .reason
            .as_deref()
            .filter(|_| !journal_fault && report.status == HealthStatus::Stale)
            .unwrap_or("feed stale");
        Self::Stale(reason.to_owned())
    }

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

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ChartTimeframe {
    M1,
    M5,
    M15,
    H1,
    H4,
    D1,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActiveView {
    Dashboard,
    FullscreenChart,
    StrategyLibrary,
    AgentBrain,
}

impl ChartTimeframe {
    #[must_use]
    pub const fn all() -> [Self; 6] {
        [Self::M1, Self::M5, Self::M15, Self::H1, Self::H4, Self::D1]
    }

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::M1 => "1m",
            Self::M5 => "5m",
            Self::M15 => "15m",
            Self::H1 => "1h",
            Self::H4 => "4h",
            Self::D1 => "1d",
        }
    }

    #[must_use]
    pub const fn next(self) -> Self {
        match self {
            Self::M1 => Self::M5,
            Self::M5 => Self::H1,
            Self::H1 => Self::M15,
            Self::M15 => Self::H4,
            Self::H4 => Self::D1,
            Self::D1 => Self::M1,
        }
    }
}

/// Everything the shell renders. Initial state is fail-safe: mode paper and
/// the kill switch engaged until the ledger or health endpoint says otherwise.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ViewState {
    pub mode: String,
    pub kill_switch_engaged: bool,
    pub health_kill_switch_engaged: Option<bool>,
    pub kill_switch_reason: String,
    pub feed: FeedState,
    pub health_status: String,
    pub health_reachable: bool,
    pub health_reason: Option<String>,
    pub decisions: DecisionCoverage,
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
    pub active_view: ActiveView,
    pub selected_strategy_idx: usize,
    pub chart_indicators: ChartIndicators,
    pub chart_zoom_bars: usize,
    pub chart_cursor_col: Option<usize>,
    pub cached_candles: BTreeMap<(String, ChartTimeframe), Vec<TelemetryCandleView>>,
    pub selected_decision_idx: usize,
    pub news_scroll: usize,
}

impl Default for ViewState {
    fn default() -> Self {
        Self::new()
    }
}

fn control(id: &str) -> bool {
    matches!(id, "strategy_a" | "strategy_b")
}

impl ViewState {
    #[must_use]
    pub fn new() -> Self {
        Self {
            mode: "paper".to_owned(),
            kill_switch_engaged: true,
            health_kill_switch_engaged: None,
            kill_switch_reason: "kill switch engaged by default".to_owned(),
            feed: FeedState::Unknown("not polled yet".to_owned()),
            health_status: "unknown".to_owned(),
            health_reachable: false,
            health_reason: None,
            decisions: DecisionCoverage::default(),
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
            active_view: ActiveView::Dashboard,
            selected_strategy_idx: 0,
            chart_indicators: ChartIndicators::default(),
            chart_zoom_bars: 80,
            chart_cursor_col: None,
            cached_candles: BTreeMap::new(),
            selected_decision_idx: 0,
            news_scroll: 0,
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
        self.chart_timeframe = self.chart_timeframe.next();
        self.chart_cursor_col = None;
    }

    pub fn set_timeframe(&mut self, tf: ChartTimeframe) {
        self.chart_timeframe = tf;
        self.chart_cursor_col = None;
    }

    pub fn apply_candles(
        &mut self,
        symbol: String,
        tf: ChartTimeframe,
        candles: Vec<TelemetryCandleView>,
    ) {
        if !candles.is_empty() {
            self.cached_candles.insert((symbol, tf), candles);
        }
    }

    #[must_use]
    pub fn active_candles(&self) -> Vec<TelemetryCandleView> {
        let Some(market) = self.selected_market() else {
            return Vec::new();
        };
        if let Some(cached) = self
            .cached_candles
            .get(&(market.symbol.clone(), self.chart_timeframe))
        {
            if !cached.is_empty() {
                return cached.clone();
            }
        }
        match self.chart_timeframe {
            ChartTimeframe::M5 => market.candles_m5.clone(),
            ChartTimeframe::H1 => market.candles_h1.clone(),
            _ => Vec::new(),
        }
    }

    pub fn zoom_chart(&mut self, delta: isize) {
        let next = (self.chart_zoom_bars as isize + delta).clamp(20, 120);
        self.chart_zoom_bars = next as usize;
        self.chart_cursor_col = None;
    }

    pub fn move_chart_cursor(&mut self, delta: isize, visible_count: usize, start_col: usize) {
        if visible_count == 0 {
            self.chart_cursor_col = None;
            return;
        }
        let max_col = start_col + visible_count - 1;
        let cur = self.chart_cursor_col.unwrap_or(max_col);
        let next = (cur as isize + delta).clamp(start_col as isize, max_col as isize) as usize;
        self.chart_cursor_col = Some(next);
    }

    #[must_use]
    pub fn agent_brain(&self) -> Option<&AgentBrainView> {
        self.telemetry.as_ref()?.agent_brain.as_ref()
    }

    pub fn cycle_decision(&mut self, forward: bool) {
        let len = self.agent_brain().map_or(0, |b| b.recent_decisions.len());
        if len == 0 {
            self.selected_decision_idx = 0;
            return;
        }
        if forward {
            self.selected_decision_idx = (self.selected_decision_idx + 1) % len;
        } else {
            self.selected_decision_idx = (self.selected_decision_idx + len - 1) % len;
        }
    }

    pub fn scroll_news(&mut self, delta: isize) {
        let total = self.agent_brain().map_or(0, |b| b.headlines.len());
        let max_scroll = total.saturating_sub(1);
        let next = (self.news_scroll as isize + delta).clamp(0, max_scroll as isize) as usize;
        self.news_scroll = next;
    }

    #[must_use]
    pub fn selected_market(&self) -> Option<&MarketTelemetryView> {
        let t = self.telemetry.as_ref()?;
        t.markets
            .get(self.selected_symbol_idx)
            .or_else(|| t.markets.first())
    }

    pub fn toggle_strategy_library(&mut self) {
        self.active_view = match self.active_view {
            ActiveView::StrategyLibrary => ActiveView::Dashboard,
            _ => ActiveView::StrategyLibrary,
        };
    }

    pub fn close_strategy_library(&mut self) {
        self.active_view = ActiveView::Dashboard;
    }

    #[must_use]
    pub fn strategy_library(&self) -> Vec<StrategySpecView> {
        if let Some(t) = &self.telemetry {
            if !t.strategy_library.is_empty() {
                return t.strategy_library.clone();
            }
        }
        fallback_strategy_library()
    }

    #[must_use]
    pub fn active_strategies(&self) -> Vec<ActiveStrategyView> {
        if let Some(t) = &self.telemetry {
            if !t.active_strategies.is_empty() {
                return t.active_strategies.clone();
            }
        }
        let lib = self.strategy_library();
        ["strategy_a", "strategy_b"]
            .into_iter()
            .map(|acct| {
                let raw_id = self
                    .accounts
                    .iter()
                    .find(|a| a.account_id == acct)
                    .map(|a| a.strategy_id.as_str())
                    .unwrap_or(acct);
                let canon = normalize_strategy_id(raw_id);
                let spec = lib.iter().find(|s| s.id == canon);
                ActiveStrategyView {
                    account_id: acct.to_owned(),
                    strategy_id: canon.to_owned(),
                    name: spec.map_or_else(|| canon.to_owned(), |s| s.name.clone()),
                    timeframe: spec.map_or_else(|| "-".to_owned(), |s| s.timeframe.clone()),
                    regime_requirement: spec
                        .map_or_else(|| "-".to_owned(), |s| s.regime_requirement.clone()),
                    tagline: spec.map_or_else(String::new, |s| s.tagline.clone()),
                    parameters: spec.map_or_else(String::new, |s| s.parameters_summary.clone()),
                }
            })
            .collect()
    }

    pub fn cycle_strategy(&mut self, forward: bool) {
        let len = self.strategy_library().len();
        if len == 0 {
            self.selected_strategy_idx = 0;
            return;
        }
        if forward {
            self.selected_strategy_idx = (self.selected_strategy_idx + 1) % len;
        } else {
            self.selected_strategy_idx = (self.selected_strategy_idx + len - 1) % len;
        }
    }

    #[must_use]
    pub fn selected_strategy(&self) -> Option<StrategySpecView> {
        let lib = self.strategy_library();
        lib.get(self.selected_strategy_idx)
            .cloned()
            .or_else(|| lib.into_iter().next())
    }

    #[must_use]
    pub fn slots_for_strategy(&self, strategy_id: &str) -> Vec<&'static str> {
        let mut out = Vec::new();
        for active in self.active_strategies() {
            if active.strategy_id == strategy_id {
                if active.account_id == "strategy_a" {
                    out.push("A");
                } else if active.account_id == "strategy_b" {
                    out.push("B");
                }
            }
        }
        out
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
                self.decisions = report.decisions.clone();
                self.stuck_orders = report.stuck_orders;
                self.health_regimes = report.regimes.clone();
                self.feed_latency_ms = report.feed_latency_ms;
                self.feed = FeedState::from_health(report);
                let health_engaged = report
                    .kill_switch_engaged
                    .or_else(|| (report.status == HealthStatus::Halt).then_some(true));
                self.health_kill_switch_engaged = health_engaged;
                if !self.ledger_loaded {
                    self.kill_switch_engaged = health_engaged.unwrap_or(true);
                    self.kill_switch_reason = match health_engaged {
                        Some(true) => report
                            .reason
                            .clone()
                            .unwrap_or_else(|| "kill switch engaged".to_owned()),
                        Some(false) => "reported clear by health endpoint".to_owned(),
                        None => "unavailable".to_owned(),
                    };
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
                self.health_kill_switch_engaged = None;
                if !self.ledger_loaded {
                    self.kill_switch_engaged = true;
                    self.kill_switch_reason = "unavailable".to_owned();
                }
                self.health_status = "unreachable".to_owned();
                self.health_reason = Some(err.clone());
                self.decisions = DecisionCoverage::default();
                self.feed = FeedState::Unknown(err.clone());
                self.stuck_orders = 0;
                self.feed_latency_ms = None;
                self.health_regimes.clear();
                self.health_ledger_mismatch = None;
            }
        }
    }

    #[must_use]
    pub fn observed_kill_switch(&self) -> Option<bool> {
        self.ledger_loaded
            .then_some(self.kill_switch_engaged)
            .or(self.health_kill_switch_engaged)
    }

    #[must_use]
    pub fn kill_switch_label(&self) -> &'static str {
        match self.observed_kill_switch() {
            _ if self.health_ledger_mismatch.is_some() => "MISMATCH",
            Some(true) => "ENGAGED",
            Some(false) => "CLEAR",
            None => "UNKNOWN",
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
            None => self
                .accounts
                .iter()
                .filter(|a| control(&a.account_id))
                .collect(),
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
                None => control(&p.account_id),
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
                None => control(&o.account_id),
                Some(id) => &o.account_id == id,
            })
            .collect()
    }

    #[must_use]
    pub fn fills_in_scope(&self) -> Vec<&FillView> {
        self.recent_fills
            .iter()
            .filter(|f| match &self.selected_account {
                None => f.account_id.as_deref().is_some_and(control),
                Some(id) => f.account_id.as_deref() == Some(id.as_str()),
            })
            .collect()
    }

    #[must_use]
    pub fn fills_in_scope_count(&self) -> usize {
        match &self.selected_account {
            None if self.accounts.iter().all(|a| control(&a.account_id)) => self.fills,
            None => self
                .fill_counts_by_account
                .iter()
                .filter(|(id, _)| control(id))
                .map(|(_, count)| *count)
                .sum(),
            Some(id) => self.fill_counts_by_account.get(id).copied().unwrap_or(0),
        }
    }

    #[must_use]
    pub fn orders_in_scope(&self) -> Vec<&RecentOrderView> {
        self.recent_orders
            .iter()
            .filter(|o| match &self.selected_account {
                None => o.account_id.as_deref().is_some_and(control),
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

fn normalize_strategy_id(raw: &str) -> &str {
    match raw.trim() {
        "trend_breakout" | "strategy_a" | "strategy_a_trend_breakout" => "trend_breakout",
        "range_mean_reversion" | "strategy_b" | "strategy_b_range_mean_reversion" => {
            "range_mean_reversion"
        }
        "ema_momentum" => "ema_momentum",
        "volatility_squeeze" => "volatility_squeeze",
        "paused" | "off" | "none" => "paused",
        other => other,
    }
}

#[must_use]
pub fn fallback_strategy_library() -> Vec<StrategySpecView> {
    vec![
        StrategySpecView {
            id: "trend_breakout".to_owned(),
            name: "Trend Breakout".to_owned(),
            tagline: "Rides sustained 1h/4h breakouts when ADX confirms a real trend.".to_owned(),
            timeframe: "1h / 4h".to_owned(),
            regime_requirement: "Trend".to_owned(),
            order_style: "Maker post-only limit at close".to_owned(),
            how_it_works: "Waits patiently on hourly candles for price to break above its 20-bar or 40-bar Donchian high while ADX >= 25 confirms trend strength. Sizes positions by ATR volatility (1% equity risk, capped at £500).".to_owned(),
            entry_rules: "Buys when regime is Trend, ADX(14) >= 25, and an H1/H4 candle closes above the prior 20-bar or 40-bar high.".to_owned(),
            exit_rules: "Market exit on 2x ATR trailing stop, 3% hard stop (also watched intra-bar on ticks), or 24-bar time stop.".to_owned(),
            warmup_bars: "41 hourly bars".to_owned(),
            parameters_summary: "fast=20 slow=40 adx>=25 atr_trail=2x max_hold=24".to_owned(),
        },
        StrategySpecView {
            id: "range_mean_reversion".to_owned(),
            name: "Range Mean Reversion".to_owned(),
            tagline: "Buys sharp 5m/15m oversold dips inside sideways markets.".to_owned(),
            timeframe: "5m / 15m".to_owned(),
            regime_requirement: "Range".to_owned(),
            order_style: "Maker post-only limit (no taker fallback)".to_owned(),
            how_it_works: "Designed for calm, sideways markets where extremes snap back toward the average. Looks for stretched downside moves on 5-minute candles and places a passive maker bid expecting a bounce to the middle band.".to_owned(),
            entry_rules: "Buys when regime is Range, RSI(14) < 30, and price is at/below the lower Bollinger Band (20, 2) or z-score < -2.".to_owned(),
            exit_rules: "Market exit when price reverts to the Bollinger midline, hits the 2% hard stop (intra-bar), or reaches 18 bars held.".to_owned(),
            warmup_bars: "20 M5 bars".to_owned(),
            parameters_summary: "bb=(20,2) rsi(14)<30 z<-2 max_hold=18 [hypothesis]".to_owned(),
        },
        StrategySpecView {
            id: "ema_momentum".to_owned(),
            name: "EMA Momentum".to_owned(),
            tagline: "Catches fast 5m/15m trend waves on a 9/21 EMA cross.".to_owned(),
            timeframe: "5m / 15m".to_owned(),
            regime_requirement: "Trend".to_owned(),
            order_style: "Maker post-only limit at close".to_owned(),
            how_it_works: "More active than 1h Trend Breakout: tracks the 9-bar and 21-bar exponential moving averages on 5-minute candles and enters when short-term momentum crosses above the slower trend without being overbought.".to_owned(),
            entry_rules: "Buys when regime is Trend, EMA(9) crosses above EMA(21), and RSI(14) is between 50 and 70.".to_owned(),
            exit_rules: "Market exit on 2x ATR trailing stop, 2% hard stop (intra-bar), bearish EMA(9) < EMA(21) cross, or 18 bars held.".to_owned(),
            warmup_bars: "22 M5 bars".to_owned(),
            parameters_summary: "ema=(9,21) rsi=(50..70) atr_trail=2x hard_stop=2% max_hold=18".to_owned(),
        },
        StrategySpecView {
            id: "volatility_squeeze".to_owned(),
            name: "Volatility Squeeze".to_owned(),
            tagline: "Buys explosive breakouts right after quiet Bollinger compression.".to_owned(),
            timeframe: "5m / 15m".to_owned(),
            regime_requirement: "Trend or Range".to_owned(),
            order_style: "Maker post-only limit at close".to_owned(),
            how_it_works: "Spots periods when Bollinger Bands pinch tight (bandwidth <= 1.2%), signaling coiling energy, then enters when a candle expands and closes cleanly above the upper band with bullish RSI.".to_owned(),
            entry_rules: "Buys in Trend or Range when prior Bollinger bandwidth <= 1.2%, close > upper band, and RSI(14) >= 55.".to_owned(),
            exit_rules: "Market exit on 2x ATR trailing stop, 2.5% hard stop (intra-bar), close below Bollinger midline, or 20 bars held.".to_owned(),
            warmup_bars: "21 M5 bars".to_owned(),
            parameters_summary: "bb=(20,2) bw<=0.012 rsi>=55 atr_trail=2x hard_stop=2.5% max_hold=20".to_owned(),
        },
        StrategySpecView {
            id: "paused".to_owned(),
            name: "Paused (Off)".to_owned(),
            tagline: "Stops new entries on this slot while keeping protective stops active.".to_owned(),
            timeframe: "All".to_owned(),
            regime_requirement: "None (idle)".to_owned(),
            order_style: "No new entries".to_owned(),
            how_it_works: "Parks the account slot safely in cash. No new buy orders will be emitted, while any existing open position keeps a 3% protective hard stop and remains manageable by the kill switch.".to_owned(),
            entry_rules: "Never opens new positions.".to_owned(),
            exit_rules: "Market exit if an inherited open position breaches a 3% hard stop.".to_owned(),
            warmup_bars: "0 bars".to_owned(),
            parameters_summary: "entries=off protective_hard_stop=3%".to_owned(),
        },
    ]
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
            feed_stale: None,
            telemetry: false,
            decisions: DecisionCoverage::default(),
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
