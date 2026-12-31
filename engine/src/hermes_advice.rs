//! Synthetic, in-memory advice only. No execution interfaces or ambient clock.
use chrono::{DateTime, Utc};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
mod wire;
use wire::Message;

pub const MAX_BYTES: usize = 16384;
pub type Time = DateTime<Utc>;
pub type Hash = [u8; 32];
pub type Journal = (u64, Hash);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target {
    Trend,
    Range,
    Paused,
}
impl Target {
    pub fn pair(self) -> (&'static str, &'static str) {
        match self {
            Self::Trend => ("trend_breakout", "ema_momentum"),
            Self::Range => ("volatility_squeeze", "range_mean_reversion"),
            Self::Paused => ("paused", "paused"),
        }
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Schedule {
    Unknown,
    Zero,
    Expected,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Availability {
    Online,
    Unreadable,
    Timeout,
    Outage,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Autonomy {
    Enabled,
    OptOut,
    ManualPause,
    Missing,
    Malformed,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Evidence {
    Verified,
    Failed,
    Unknown,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Class {
    X,
    Z,
    L,
    U,
    Q,
    D,
    V,
    I,
    S,
    P,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reason {
    Late,
    Unexpected,
    Uncertain,
    Copy,
    Candidate(Class),
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputError {
    Sequence,
    ReceiptId,
    NotCacheable,
}

#[derive(Clone, Copy)]
pub struct Opportunity {
    pub id: u64,
    pub decision: Time,
    pub schedule: Schedule,
    /// Complete cutoff receipt set, including evidence of absence.
    pub complete: bool,
    pub history_known: bool,
    pub availability: Availability,
    pub autonomy: Autonomy,
    pub baseline: Target,
    pub journal: Journal,
}

#[derive(Clone)]
pub struct Receipt {
    opportunity: u64,
    id: u64,
    at: Option<Time>,
    raw_hash: Hash,
    advice_id: Option<u64>,
    parsed: Option<(Message, Hash)>,
    evidence: Evidence,
    cached: bool,
}

impl Receipt {
    pub fn new(
        opportunity: u64,
        id: u64,
        at: Option<Time>,
        raw: &[u8],
        evidence: Evidence,
    ) -> Self {
        let parsed = Message::decode(raw);
        let advice_id = parsed
            .as_ref()
            .map(|p| p.0.advice_id)
            .or_else(|| wire::identity(raw));
        Self {
            opportunity,
            id,
            at,
            raw_hash: Sha256::digest(raw).into(),
            advice_id,
            parsed,
            evidence,
            cached: false,
        }
    }
    pub fn digest(&self) -> Option<Hash> {
        self.parsed.as_ref().map(|p| p.1)
    }
    /// Recheck external provenance without changing frozen receipt metadata.
    /// A later check cannot rehabilitate a failed or unverified input.
    pub fn with_decision_evidence(mut self, evidence: Evidence) -> Self {
        if self.evidence == Evidence::Verified {
            self.evidence = evidence;
        }
        self
    }
    fn assess(&self, now: Time, journal: Journal) -> Class {
        let Some((m, _)) = &self.parsed else {
            return Class::I;
        };
        let Some(at) = self.at else { return Class::Q };
        match self.evidence {
            Evidence::Unknown => Class::Q,
            Evidence::Failed if m.assess(at, now, journal) == Class::V => Class::P,
            _ => m.assess(at, now, journal),
        }
    }
    pub fn validate_for_cache(mut self, journal: Journal) -> Result<Self, InputError> {
        let at = self.at.ok_or(InputError::NotCacheable)?;
        if self.assess(at, journal) != Class::V {
            return Err(InputError::NotCacheable);
        }
        self.cached = true;
        Ok(self)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Audit {
    pub opportunity: u64,
    pub receipt: u64,
    pub at: Option<Time>,
    pub advice_id: Option<u64>,
    pub raw_hash: Hash,
    pub digest: Option<Hash>,
    pub reason: Reason,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResultRow {
    pub class: Class,
    pub availability: Availability,
    pub disabled: Option<Autonomy>,
    pub baseline: Target,
    pub recommendation: Option<Target>,
    pub selected: Option<u64>,
    pub independent_origins: usize,
    pub audit: Vec<Audit>,
}
impl ResultRow {
    /// Advisory comparison only. A paused baseline always stays paused.
    pub fn target(&self) -> Target {
        if self.baseline == Target::Paused {
            Target::Paused
        } else {
            self.recommendation.unwrap_or(self.baseline)
        }
    }
}

/// Conflict history only. An identifiable rejected envelope is at most MAX_BYTES.
/// Compare its exact wire SHA-256 separately from validated canonical digests.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum Fingerprint {
    Canonical(Hash),
    Rejected(Hash),
}

/// One chronological stream. Never stores a recommendation or message body.
#[derive(Default)]
pub struct Boundary {
    last: Option<(Time, u64)>,
    opportunities: BTreeSet<u64>,
    receipts: BTreeSet<u64>,
    seen: BTreeMap<u64, BTreeSet<Fingerprint>>,
    consumed_ids: BTreeSet<u64>,
    // The digest commits to source, journal hash and UTC observation as well.
    consumed: BTreeSet<Hash>,
}

impl Boundary {
    /// Supply frozen opportunities in ascending (decision, id) order.
    /// Sequence errors leave the stream untouched.
    pub fn decide(
        &mut self,
        o: Opportunity,
        mut batch: Vec<Receipt>,
    ) -> Result<ResultRow, InputError> {
        let key = (o.decision, o.id);
        if self.last.is_some_and(|last| last >= key) || self.opportunities.contains(&o.id) {
            return Err(InputError::Sequence);
        }
        batch.sort_by_key(|r| (r.at, r.id));
        let mut ids = BTreeSet::new();
        for r in batch.iter().filter(|r| r.opportunity == o.id) {
            if self.receipts.contains(&r.id) || !ids.insert(r.id) {
                return Err(InputError::ReceiptId);
            }
        }
        self.receipts.extend(ids);
        self.opportunities.insert(o.id);
        self.last = Some(key);
        let mut result = ResultRow {
            class: Class::L,
            availability: o.availability,
            disabled: (o.autonomy != Autonomy::Enabled).then_some(o.autonomy),
            baseline: o.baseline,
            recommendation: None,
            selected: None,
            independent_origins: 0,
            audit: vec![],
        };
        let mut uncertain = !o.complete;
        let mut received = false;
        let mut unknown = !o.history_known;
        let mut conflict = false;
        let mut copies = BTreeSet::new();
        let mut eligible = Vec::new();
        let mut invalid = false;
        let mut stale = false;
        for r in &batch {
            let mut audit = Audit {
                opportunity: r.opportunity,
                receipt: r.id,
                at: r.at,
                raw_hash: r.raw_hash,
                advice_id: r.advice_id,
                digest: r.digest(),
                reason: Reason::Unexpected,
            };
            if r.opportunity == o.id && o.schedule == Schedule::Expected {
                match r.at {
                    None => {
                        uncertain = true;
                        audit.reason = Reason::Uncertain;
                    }
                    Some(at) if at > o.decision => audit.reason = Reason::Late,
                    Some(at) => {
                        received = true;
                        if let Some(id) = r.advice_id {
                            let fingerprint = match r.digest() {
                                Some(hash) => Fingerprint::Canonical(hash),
                                None => Fingerprint::Rejected(r.raw_hash),
                            };
                            let seen = self.seen.entry(id).or_default();
                            seen.insert(fingerprint);
                            conflict |= seen.len() > 1 || self.consumed_ids.contains(&id);
                        }
                        let mut class = r.assess(o.decision, o.journal);
                        unknown |= class == Class::Q;
                        if class == Class::V && o.availability != Availability::Online && !r.cached
                        {
                            class = Class::P;
                        }
                        audit.reason = Reason::Candidate(class);
                        if let Some((m, h)) = &r.parsed {
                            conflict |= self.consumed.contains(h);
                            // The batch is already ordered by receipt time, then receipt ID.
                            if !copies.insert(*h) {
                                audit.reason = Reason::Copy;
                            } else if class == Class::V {
                                eligible.push((
                                    (m.observed_at, at, m.advice_id.to_be_bytes(), *h, r.id),
                                    m,
                                ));
                            } else {
                                stale |= class == Class::S;
                            }
                        } else {
                            invalid = true;
                        }
                    }
                }
            }
            result.audit.push(audit);
        }
        result.class = match o.schedule {
            Schedule::Unknown => Class::X,
            Schedule::Zero => Class::Z,
            _ if !received && uncertain => Class::U,
            _ if !received => Class::L,
            _ if unknown || uncertain => Class::Q,
            _ if conflict => Class::D,
            _ if !eligible.is_empty() => {
                let ((_, _, _, hash, id), m) = eligible.into_iter().min_by_key(|p| p.0).unwrap();
                self.consumed.insert(hash);
                self.consumed_ids.insert(m.advice_id);
                result.selected = Some(id);
                result.independent_origins = m.origins();
                if result.disabled.is_none() && o.baseline != Target::Paused {
                    result.recommendation = m.target();
                }
                Class::V
            }
            _ if invalid => Class::I,
            _ if stale => Class::S,
            _ => Class::P,
        };
        Ok(result)
    }
}
