//! Offline paired comparison only. All guard evidence is simulated, never live proof.
//! The advice wire has no way to provide guard verdicts or opt in.

use crate::hermes_advice::{
    Audit, Autonomy, Availability, Boundary, Class, InputError, Journal, Opportunity, Receipt,
    Target, Time,
};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum OptIn {
    #[default]
    Disabled,
    Enabled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Guard {
    Regime,
    Disruption,
    Macro,
    Freshness,
    Sentiment,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    Unknown,
    Veto,
    Allow,
}

/// Simulated Rust-side evidence for exactly one guard at one decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SimulatedEvidence {
    pub guard: Guard,
    pub opportunity_id: u64,
    pub decision: Time,
    pub journal: Journal,
    pub observed_at: Time,
    pub expires_at: Time,
    pub verdict: Verdict,
}

/// Independent simulated inputs. By default every guard is missing.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SimulatedGuards {
    pub regime: Option<SimulatedEvidence>,
    pub disruption: Option<SimulatedEvidence>,
    pub macro_event: Option<SimulatedEvidence>,
    pub freshness: Option<SimulatedEvidence>,
    pub sentiment: Option<SimulatedEvidence>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GuardFailure {
    Missing,
    Mismatch,
    Future,
    Expired,
    Unknown,
    Veto,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Suppression {
    Ineligible(Class),
    NoOptIn,
    Disabled(Autonomy),
    PausedBaseline,
    Neutral,
    Guard(Guard, GuardFailure),
}

impl SimulatedGuards {
    fn check(&self, o: &Opportunity, reasons: &mut Vec<Suppression>) {
        for (kind, input) in [
            (Guard::Regime, self.regime),
            (Guard::Disruption, self.disruption),
            (Guard::Macro, self.macro_event),
            (Guard::Freshness, self.freshness),
            (Guard::Sentiment, self.sentiment),
        ] {
            let failure = match input {
                None => GuardFailure::Missing,
                Some(e)
                    if e.guard != kind
                        || e.opportunity_id != o.id
                        || e.decision != o.decision
                        || e.journal != o.journal =>
                {
                    GuardFailure::Mismatch
                }
                Some(e) if e.observed_at > o.decision => GuardFailure::Future,
                Some(e) if e.expires_at <= o.decision => GuardFailure::Expired,
                Some(e) => match e.verdict {
                    Verdict::Unknown => GuardFailure::Unknown,
                    Verdict::Veto => GuardFailure::Veto,
                    Verdict::Allow => continue,
                },
            };
            reasons.push(Suppression::Guard(kind, failure));
        }
    }
}

/// Immutable comparison and the original boundary provenance for this event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pair {
    opportunity_id: u64,
    decision: Time,
    journal: Journal,
    baseline: Target,
    advisory: Target,
    class: Class,
    availability: Availability,
    selected: Option<u64>,
    independent_origins: usize,
    audit: Vec<Audit>,
    suppressions: Vec<Suppression>,
}

impl Pair {
    pub fn opportunity_id(&self) -> u64 {
        self.opportunity_id
    }
    pub fn decision(&self) -> Time {
        self.decision
    }
    pub fn journal(&self) -> Journal {
        self.journal
    }
    pub fn baseline(&self) -> Target {
        self.baseline
    }
    pub fn advisory(&self) -> Target {
        self.advisory
    }
    pub fn class(&self) -> Class {
        self.class
    }
    pub fn availability(&self) -> Availability {
        self.availability
    }
    /// Boundary selection survives suppression of the advisory override.
    pub fn selected(&self) -> Option<u64> {
        self.selected
    }
    pub fn independent_origins(&self) -> usize {
        self.independent_origins
    }
    pub fn audit(&self) -> &[Audit] {
        &self.audit
    }
    pub fn suppressions(&self) -> &[Suppression] {
        &self.suppressions
    }
}

/// Reuse one boundary for the whole chronological stream. Only the boundary
/// decides eligibility and consumption. Suppression affects the comparison alone.
pub fn decide(
    boundary: &mut Boundary,
    opportunity: Opportunity,
    receipts: Vec<Receipt>,
    opt_in: OptIn,
    guards: &SimulatedGuards,
) -> Result<Pair, InputError> {
    let row = boundary.decide(opportunity, receipts)?;
    let baseline = opportunity.baseline;
    let mut suppressions = Vec::new();
    if row.class != Class::V {
        suppressions.push(Suppression::Ineligible(row.class));
    }
    if opt_in != OptIn::Enabled {
        suppressions.push(Suppression::NoOptIn);
    }
    if opportunity.autonomy != Autonomy::Enabled {
        suppressions.push(Suppression::Disabled(opportunity.autonomy));
    }
    if baseline == Target::Paused {
        suppressions.push(Suppression::PausedBaseline);
    }
    if row.class == Class::V
        && row.recommendation.is_none()
        && opportunity.autonomy == Autonomy::Enabled
        && baseline != Target::Paused
    {
        suppressions.push(Suppression::Neutral);
    }
    guards.check(&opportunity, &mut suppressions);
    let advisory = if suppressions.is_empty() {
        row.recommendation.unwrap_or(baseline)
    } else {
        baseline
    };
    Ok(Pair {
        opportunity_id: opportunity.id,
        decision: opportunity.decision,
        journal: opportunity.journal,
        baseline,
        advisory,
        class: row.class,
        availability: row.availability,
        selected: row.selected,
        independent_origins: row.independent_origins,
        audit: row.audit,
        suppressions,
    })
}
