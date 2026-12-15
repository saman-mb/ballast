//! Read-only terminal shell for the ballast paper trading engine.
//!
//! The shell polls the localhost-only engine health endpoint and reads the
//! SQLite audit ledger with `query_only` enabled. It never writes to the
//! ledger, never binds a listening socket, and never accepts live mode.

#![forbid(unsafe_code)]

pub mod app;
pub mod chart;
pub mod dashboard;
pub mod health;
pub mod ledger;
pub mod operator;
pub mod regime;
pub mod render;
pub mod state;
pub mod theme;

pub use app::{App, RestoreGuard};
pub use chart::{ChartIndicators, IndicatorKind};
pub use dashboard::{AccountSummary, EquityCurve};
pub use health::{parse_health_json, HealthReport, HealthStatus, HealthUrl};
pub use ledger::{
    AccountView, AuditEntry, AuditKind, DailyStatView, EquitySnapshotView, FillView,
    LedgerSnapshot, OrderView, PositionView, ReadOnlyLedger, RecentOrderView,
};
pub use operator::{
    CliOperator, OperatorAction, OperatorPrompt, OperatorRequest, OperatorRunner, OperatorUi,
    SetStrategyRequest,
};
pub use regime::RegimeState;
pub use render::{render_plain, render_ui, render_ui_with_layout, ClickAction, LayoutMap};
pub use state::{ActiveView, ChartTimeframe, FeedState, PollOutcome, ViewState};
pub use theme::{ColorDepth, Theme, Tone};
