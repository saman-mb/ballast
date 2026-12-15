//! View state for the read-only operator shell.

use crate::health::{HealthReport, HealthStatus};
use crate::ledger::{AccountView, LedgerSnapshot};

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
    pub health_ledger_mismatch: Option<String>,
    pub viewport: (u16, u16),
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
            health_ledger_mismatch: None,
            viewport: (0, 0),
        }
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
}
