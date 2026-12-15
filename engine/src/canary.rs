//! Micro-capital canary rollout gate.
//!
//! A canary go decision requires the #29 live startup preflight (explicit
//! `--live`, recorded #22 soak pass, fail-closed credentials, trade-only key
//! scope, kill switch engaged at process start) plus a recorded clean
//! paper-vs-live drift summary. A go decision authorizes only the tighter
//! [`crate::risk::RiskLimits::canary_defaults`] ceiling, and live routing is
//! still refused end-to-end while `enforce_scaffold_mode` rejects live mode.

use crate::config::{enforce_scaffold_mode, TradingMode};
use crate::drift::{summarize_with_thresholds, DriftSummary, DriftThresholds};
use crate::kill_switch::KillSwitch;
use crate::ledger::PaperLedger;
use crate::live::{
    run_live_preflight, LiveAuthorization, LiveVenue, PreflightInput, PreflightReport,
};
use crate::risk::{assess, ExposureSnapshot, RiskLimits, RiskReject};
use std::fmt;

/// Why a canary go decision was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CanaryFailure {
    PreflightFailed { codes: Vec<&'static str> },
    DriftLedgerUnreadable,
    DriftInsufficientSamples { observed: usize, required: usize },
    DriftThresholdBreached { breached_samples: usize },
}

impl CanaryFailure {
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::PreflightFailed { .. } => "preflight_failed",
            Self::DriftLedgerUnreadable => "drift_ledger_unreadable",
            Self::DriftInsufficientSamples { .. } => "drift_insufficient_samples",
            Self::DriftThresholdBreached { .. } => "drift_threshold_breached",
        }
    }

    #[must_use]
    pub fn render_line(&self) -> String {
        match self {
            Self::PreflightFailed { codes } => {
                format!("[FAIL] preflight_failed: {}", codes.join(", "))
            }
            Self::DriftLedgerUnreadable => {
                "[FAIL] drift_ledger_unreadable: drift samples could not be read".to_owned()
            }
            Self::DriftInsufficientSamples { observed, required } => format!(
                "[FAIL] drift_insufficient_samples: observed={observed} required={required}"
            ),
            Self::DriftThresholdBreached { breached_samples } => {
                format!("[FAIL] drift_threshold_breached: breached_samples={breached_samples}")
            }
        }
    }
}

impl fmt::Display for CanaryFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.render_line())
    }
}

/// Safe-to-print canary go/no-go report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CanaryReport {
    pub venue: LiveVenue,
    pub live_requested: bool,
    pub preflight: PreflightReport,
    pub drift: Option<DriftSummary>,
    pub failures: Vec<CanaryFailure>,
    /// Always false in this build: `enforce_scaffold_mode` refuses live mode.
    pub live_routing_enabled: bool,
}

impl CanaryReport {
    #[must_use]
    pub fn is_go(&self) -> bool {
        self.failures.is_empty() && self.preflight.is_live_ready()
    }

    #[must_use]
    pub fn failure_codes(&self) -> Vec<&'static str> {
        self.failures.iter().map(CanaryFailure::code).collect()
    }

    #[must_use]
    pub fn render(&self) -> String {
        let verdict = if self.is_go() { "GO" } else { "NO-GO" };
        let mut lines = vec![format!(
            "canary venue={} live_requested={}: {verdict}",
            self.venue, self.live_requested
        )];
        lines.push(self.preflight.render());
        match &self.drift {
            Some(summary) => lines.push(format!(
                "drift venue={} utc_date={} pairs={} breaches={} avg_price_divergence_bps={} avg_fee_divergence_bps={} avg_latency_divergence_ms={}",
                summary.venue,
                summary.utc_date.as_deref().unwrap_or("all"),
                summary.pair_count,
                summary.breach_count,
                summary.avg_price_divergence_bps,
                summary.avg_fee_divergence_bps,
                summary.avg_latency_divergence_ms,
            )),
            None => lines.push(format!("drift venue={} status=unreadable", self.venue)),
        }
        if self.failures.is_empty() {
            lines.push("[PASS] drift_within_threshold".to_owned());
        } else {
            for failure in &self.failures {
                lines.push(failure.render_line());
            }
        }
        lines.push(if self.live_routing_enabled {
            "live_routing=enabled".to_owned()
        } else {
            format!(
                "live_routing=disabled: {}",
                enforce_scaffold_mode(TradingMode::Live)
                    .err()
                    .unwrap_or(crate::config::ConfigError::LiveModeDisabled)
            )
        });
        lines.join("\n")
    }
}

impl fmt::Display for CanaryReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.render())
    }
}

/// Inputs to the canary go/no-go gate. All external effects are injected.
pub struct CanaryInput<'a> {
    pub preflight: PreflightInput<'a>,
    pub ledger: Option<&'a PaperLedger>,
    pub drift_thresholds: &'a DriftThresholds,
}

/// Canary go/no-go outcome plus the micro-capital authorization when it passed.
pub struct CanaryOutcome {
    report: CanaryReport,
    authorization: Option<CanaryAuthorization>,
}

impl CanaryOutcome {
    #[must_use]
    pub fn report(&self) -> &CanaryReport {
        &self.report
    }

    #[must_use]
    pub fn is_go(&self) -> bool {
        self.report.is_go()
    }

    #[must_use]
    pub fn render(&self) -> String {
        self.report.render()
    }

    /// Consume the outcome. Returns micro-capital authorization only when every
    /// gate passed; otherwise returns the report with every refusal reason.
    pub fn authorize(self) -> Result<CanaryAuthorization, Box<CanaryReport>> {
        match (self.report.is_go(), self.authorization) {
            (true, Some(authorization)) => Ok(authorization),
            (_, _) => Err(Box::new(self.report)),
        }
    }
}

/// Micro-capital canary authorization. New live routing must go through this
/// token, and the scaffold gate still refuses live mode in this build.
#[derive(Debug)]
pub struct CanaryAuthorization {
    live: LiveAuthorization,
    drift_summary: Option<DriftSummary>,
}

impl CanaryAuthorization {
    #[must_use]
    pub const fn venue(&self) -> LiveVenue {
        self.live.venue()
    }

    /// Canary micro-capital limits, always strictly tighter than paper
    /// scaffold defaults.
    #[must_use]
    pub const fn limits(&self) -> RiskLimits {
        RiskLimits::canary_defaults()
    }

    #[must_use]
    pub fn drift_summary(&self) -> Option<&DriftSummary> {
        self.drift_summary.as_ref()
    }

    /// Release the underlying #29 authorization for a future reviewed live
    /// adapter wiring. Routing still goes through [`Self::authorize_submit`].
    #[must_use]
    pub fn into_live_authorization(self) -> LiveAuthorization {
        self.live
    }

    /// Guard a canary submit: the audited kill-switch clear must have happened
    /// (engaged switches refuse), the order must fit the tighter canary caps,
    /// and `enforce_scaffold_mode` must accept live mode. In this build the
    /// last check always refuses live routing.
    pub fn authorize_submit(
        &self,
        kill_switch: &KillSwitch,
        snapshot: ExposureSnapshot,
    ) -> Result<(), CanarySubmitReject> {
        self.live
            .guard_submit(kill_switch)
            .map_err(|_| CanarySubmitReject::KillSwitchEngaged)?;
        assess(&self.limits(), snapshot).map_err(CanarySubmitReject::Risk)?;
        enforce_scaffold_mode(TradingMode::Live)
            .map_err(|_| CanarySubmitReject::LiveRoutingDisabled)
    }
}

/// Closed refusal reasons for a canary submit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CanarySubmitReject {
    KillSwitchEngaged,
    Risk(RiskReject),
    LiveRoutingDisabled,
}

impl fmt::Display for CanarySubmitReject {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::KillSwitchEngaged => f.write_str("canary submit refused: kill switch is engaged"),
            Self::Risk(reject) => write!(f, "canary submit refused: {reject}"),
            Self::LiveRoutingDisabled => {
                f.write_str("canary submit refused: live routing is disabled in this scaffold")
            }
        }
    }
}

impl std::error::Error for CanarySubmitReject {}

/// Evaluate the micro-capital canary go/no-go gate: #29 preflight (including
/// the recorded #22 soak review) plus recorded drift samples that are clean and
/// at or above the minimum pair count. Any missing or unreadable input fails
/// closed.
pub fn evaluate_canary_go_no_go(input: &CanaryInput<'_>) -> CanaryOutcome {
    let venue = input.preflight.venue;
    let live_requested = input.preflight.live_requested;
    let preflight_outcome = run_live_preflight(&input.preflight);
    let preflight_report = preflight_outcome.report().clone();

    let mut failures = Vec::new();
    if !preflight_report.is_live_ready() {
        failures.push(CanaryFailure::PreflightFailed {
            codes: preflight_report.failure_codes(),
        });
    }

    let mut drift_summary = None;
    match input.ledger {
        None => failures.push(CanaryFailure::DriftInsufficientSamples {
            observed: 0,
            required: input.drift_thresholds.min_pairs_for_go,
        }),
        Some(ledger) => match ledger.load_drift_samples(venue.as_str(), None) {
            Err(_) => failures.push(CanaryFailure::DriftLedgerUnreadable),
            Ok(rows) => {
                match summarize_with_thresholds(venue, None, &rows, Some(input.drift_thresholds)) {
                    Err(_) => failures.push(CanaryFailure::DriftLedgerUnreadable),
                    Ok(summary) => {
                        if summary.pair_count < input.drift_thresholds.min_pairs_for_go {
                            failures.push(CanaryFailure::DriftInsufficientSamples {
                                observed: summary.pair_count,
                                required: input.drift_thresholds.min_pairs_for_go,
                            });
                        }
                        if summary.breach_count > 0 {
                            failures.push(CanaryFailure::DriftThresholdBreached {
                                breached_samples: summary.breach_count,
                            });
                        }
                        drift_summary = Some(summary);
                    }
                }
            }
        },
    }

    let authorization = if failures.is_empty() && preflight_report.is_live_ready() {
        match preflight_outcome.authorize() {
            Ok(live) => Some(CanaryAuthorization {
                live,
                drift_summary: drift_summary.clone(),
            }),
            Err(_) => {
                failures.push(CanaryFailure::PreflightFailed {
                    codes: vec!["preflight_not_authorized"],
                });
                None
            }
        }
    } else {
        None
    };

    let report = CanaryReport {
        venue,
        live_requested,
        preflight: preflight_report,
        drift: drift_summary,
        failures,
        live_routing_enabled: enforce_scaffold_mode(TradingMode::Live).is_ok(),
    };
    CanaryOutcome {
        report,
        authorization,
    }
}
