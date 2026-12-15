//! Read-only terminal shell for the ballast paper trading engine.
//!
//! The shell polls the localhost-only engine health endpoint and reads the
//! SQLite audit ledger with `query_only` enabled. It never writes to the
//! ledger, never binds a listening socket, and never accepts live mode.

#![forbid(unsafe_code)]

pub mod app;
pub mod health;
pub mod ledger;
pub mod render;
pub mod state;
pub mod theme;

pub use app::{App, RestoreGuard};
pub use health::{parse_health_json, HealthReport, HealthStatus, HealthUrl};
pub use ledger::{AccountView, LedgerSnapshot, ReadOnlyLedger};
pub use render::{render_plain, render_ui};
pub use state::{FeedState, PollOutcome, ViewState};
pub use theme::{ColorDepth, Theme, Tone};
