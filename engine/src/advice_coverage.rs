//! Offline paired coverage. Each register belongs to one comparison pair.
//! Boundary classifications are frozen independently of outcome availability.

use crate::hermes_advice::{Class, Time};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Opportunity {
    pub id: u64,
    pub class: Class,
    /// Half-open UTC window. None means the duration is undocumented.
    pub interval: Option<(Time, Time)>,
}

impl Opportunity {
    /// Normalize supplied timestamps to UTC. A malformed endpoint is never
    /// treated as an undocumented window.
    pub fn from_rfc3339(id: u64, class: Class, start: &str, end: &str) -> Result<Self, Error> {
        let parse = |s: &str| {
            chrono::DateTime::parse_from_rfc3339(s)
                .map(|t| t.to_utc())
                .map_err(|_| Error::MalformedInterval(id))
        };
        let row = Self {
            id,
            class,
            interval: Some((parse(start)?, parse(end)?)),
        };
        row.check_interval()?;
        Ok(row)
    }

    fn check_interval(&self) -> Result<(), Error> {
        if self.interval.is_some_and(|(start, end)| start > end) {
            return Err(Error::ReversedInterval(self.id));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Required {
    Market,
    Timing,
    Observer,
    Ledger,
    Valuation,
    Cost,
    /// Includes any prior state needed to attribute this outcome.
    Attribution,
    Outcome,
}

const REQUIRED: [Required; 8] = [
    Required::Market,
    Required::Timing,
    Required::Observer,
    Required::Ledger,
    Required::Valuation,
    Required::Cost,
    Required::Attribution,
    Required::Outcome,
];

/// Supply only documented evidence. None denotes an absent arm.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Observation {
    pub id: u64,
    pub a: Option<BTreeSet<Required>>,
    pub b: Option<BTreeSet<Required>>,
    /// All required comparison-level values are known, independently of arm coverage.
    pub paired_values_known: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Missing {
    Absent,
    Fields(Vec<Required>),
}

fn missing(arm: Option<&BTreeSet<Required>>) -> Option<Missing> {
    let Some(known) = arm else {
        return Some(Missing::Absent);
    };
    let fields: Vec<_> = REQUIRED
        .into_iter()
        .filter(|f| !known.contains(f))
        .collect();
    (!fields.is_empty()).then_some(Missing::Fields(fields))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Record {
    pub opportunity: Opportunity,
    pub missing_a: Option<Missing>,
    pub missing_b: Option<Missing>,
    pub paired_values_known: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Counts {
    pub m: u64,
    pub c: u64,
    pub a_only: u64,
    pub b_only: u64,
    pub neither: u64,
    pub x: u64,
    pub z: u64,
    pub e: u64,
    pub r: u64,
    pub l: u64,
    pub u: u64,
    pub q: u64,
    pub d: u64,
    pub v: u64,
    pub i: u64,
    pub s: u64,
    pub p: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    MalformedInterval(u64),
    ReversedInterval(u64),
    DuplicateOpportunity(u64),
    DuplicateObservation(u64),
    UnregisteredObservation(u64),
    Overflow,
}

fn increment(n: &mut u64) -> Result<(), Error> {
    *n = n.checked_add(1).ok_or(Error::Overflow)?;
    Ok(())
}

impl Counts {
    fn record(&mut self, row: &Record) -> Result<(), Error> {
        increment(&mut self.m)?;
        increment(match (row.missing_a.is_none(), row.missing_b.is_none()) {
            (true, true) => &mut self.c,
            (true, false) => &mut self.a_only,
            (false, true) => &mut self.b_only,
            (false, false) => &mut self.neither,
        })?;
        let class = row.opportunity.class;
        if !matches!(class, Class::X | Class::Z) {
            increment(&mut self.e)?;
        }
        if received(class) {
            increment(&mut self.r)?;
        }
        increment(match class {
            Class::X => &mut self.x,
            Class::Z => &mut self.z,
            Class::L => &mut self.l,
            Class::U => &mut self.u,
            Class::Q => &mut self.q,
            Class::D => &mut self.d,
            Class::V => &mut self.v,
            Class::I => &mut self.i,
            Class::S => &mut self.s,
            Class::P => &mut self.p,
        })
    }
}

fn received(class: Class) -> bool {
    matches!(
        class,
        Class::Q | Class::D | Class::V | Class::I | Class::S | Class::P
    )
}

/// Exact, unreduced measures. Fraction(0, positive) is zero percent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rate {
    Unknown,
    NotApplicable,
    Fraction(u64, u64),
}

/// R/E, V/E, L/E, V/R, C/M, V/M, in that order.
pub type Rates = [Rate; 6];

/// Raw unions for known members, in nanoseconds. None indicates missing timing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Measures {
    pub m: Option<u64>,
    pub c: Option<u64>,
    pub e: Option<u64>,
    pub r: Option<u64>,
    pub l: Option<u64>,
    pub v: Option<u64>,
}

impl Measures {
    fn rates(self, counts: Counts) -> Rates {
        let uncertain = counts.x != 0 || counts.u != 0;
        let usable_uncertain = uncertain || counts.q != 0;
        let ratio = |n, d, masked| match (masked, n, d) {
            (false, Some(_), Some(0)) => Rate::NotApplicable,
            (false, Some(n), Some(d)) => Rate::Fraction(n, d),
            _ => Rate::Unknown,
        };
        [
            ratio(self.r, self.e, uncertain),
            ratio(self.v, self.e, usable_uncertain),
            ratio(self.l, self.e, uncertain),
            ratio(self.v, self.r, usable_uncertain),
            ratio(self.c, self.m, false),
            ratio(self.v, self.m, usable_uncertain),
        ]
    }
}

/// Joint evidence status for the full after-cost effect and its uncertainty.
/// Eligible only describes availability. No effect or statistic is computed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrimaryEvidence {
    Unknown,
    NotApplicable,
    Eligible,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Summary {
    pub pair: u64,
    pub counts: Option<Counts>,
    pub duration_ns: Option<Measures>,
    pub count_rates: Rates,
    pub duration_rates: Rates,
    pub primary: PrimaryEvidence,
    pub sensitivity_pairs: Option<u64>,
    /// Stable opportunity ID order, including rows with neither outcome.
    pub records: Vec<Record>,
}

#[derive(Debug)]
pub struct Register {
    pair: u64,
    rows: Option<BTreeMap<u64, Opportunity>>,
}

impl Register {
    pub fn unknown(pair: u64) -> Self {
        Self { pair, rows: None }
    }

    pub fn freeze(
        pair: u64,
        opportunities: impl IntoIterator<Item = Opportunity>,
    ) -> Result<Self, Error> {
        let mut rows = BTreeMap::new();
        for row in opportunities {
            row.check_interval()?;
            if rows.insert(row.id, row).is_some() {
                return Err(Error::DuplicateOpportunity(row.id));
            }
        }
        Ok(Self {
            pair,
            rows: Some(rows),
        })
    }

    /// Observations are scoped to this pair and cannot add opportunities.
    pub fn summarize(
        &self,
        observations: impl IntoIterator<Item = Observation>,
    ) -> Result<Summary, Error> {
        let mut outcomes = BTreeMap::new();
        for outcome in observations {
            let id = outcome.id;
            if outcomes.insert(id, outcome).is_some() {
                return Err(Error::DuplicateObservation(id));
            }
        }
        let Some(rows) = &self.rows else {
            return Ok(Summary {
                pair: self.pair,
                counts: None,
                duration_ns: None,
                count_rates: [Rate::Unknown; 6],
                duration_rates: [Rate::Unknown; 6],
                primary: PrimaryEvidence::Unknown,
                sensitivity_pairs: None,
                records: Vec::new(),
            });
        };
        let mut counts = Counts::default();
        let mut records = Vec::with_capacity(rows.len());
        for &opportunity in rows.values() {
            let outcome = outcomes.remove(&opportunity.id);
            let record = Record {
                opportunity,
                missing_a: missing(outcome.as_ref().and_then(|o| o.a.as_ref())),
                missing_b: missing(outcome.as_ref().and_then(|o| o.b.as_ref())),
                paired_values_known: outcome.is_some_and(|o| o.paired_values_known),
            };
            counts.record(&record)?;
            records.push(record);
        }
        if let Some((&id, _)) = outcomes.first_key_value() {
            return Err(Error::UnregisteredObservation(id));
        }

        let durations = Measures {
            m: union(&records, |_| true)?,
            c: union(&records, |r| r.missing_a.is_none() && r.missing_b.is_none())?,
            e: union(&records, |r| {
                !matches!(r.opportunity.class, Class::X | Class::Z)
            })?,
            r: union(&records, |r| received(r.opportunity.class))?,
            l: union(&records, |r| r.opportunity.class == Class::L)?,
            v: union(&records, |r| r.opportunity.class == Class::V)?,
        };
        let sizes = Measures {
            m: Some(counts.m),
            c: Some(counts.c),
            e: Some(counts.e),
            r: Some(counts.r),
            l: Some(counts.l),
            v: Some(counts.v),
        };
        let primary = if counts.m == 0 {
            PrimaryEvidence::NotApplicable
        } else if counts.c == counts.m && records.iter().all(|r| r.paired_values_known) {
            PrimaryEvidence::Eligible
        } else {
            PrimaryEvidence::Unknown
        };
        Ok(Summary {
            pair: self.pair,
            counts: Some(counts),
            duration_ns: Some(durations),
            count_rates: sizes.rates(counts),
            duration_rates: durations.rates(counts),
            primary,
            sensitivity_pairs: Some(counts.c),
            records,
        })
    }
}

// Each selected subset gets its own sweep. Add only the uncovered suffix.
fn union(records: &[Record], include: impl Fn(&Record) -> bool) -> Result<Option<u64>, Error> {
    let mut spans = Vec::new();
    let mut incomplete = false;
    for row in records.iter().filter(|r| include(r)) {
        match row.opportunity.interval {
            Some(span) => spans.push(span),
            None => incomplete = true,
        }
    }
    spans.sort_unstable();
    let mut covered_until = None;
    let mut total = 0u64;
    for (start, end) in spans {
        let left = start.max(covered_until.unwrap_or(start));
        if end > left {
            let delta = end
                .signed_duration_since(left)
                .to_std()
                .map_err(|_| Error::Overflow)?;
            let nanos = u64::try_from(delta.as_nanos()).map_err(|_| Error::Overflow)?;
            total = total.checked_add(nanos).ok_or(Error::Overflow)?;
            covered_until = Some(end);
        }
    }
    Ok((!incomplete).then_some(total))
}
