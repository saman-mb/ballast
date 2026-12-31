//! Synthetic receipts and simulated guards only. These tests provide no live
//! guard, external provenance, runtime, trading, economic or production proof.
//! Outcomes are deliberately absent so documented completeness stays zero.

use ballast_engine::advice_coverage::{
    self as coverage,
    Rate::{Fraction as F, Unknown},
};
use ballast_engine::advice_shadow::{
    decide, Guard, OptIn, Pair, SimulatedEvidence, SimulatedGuards, Suppression, Verdict,
};
use ballast_engine::hermes_advice::{
    Autonomy, Availability, Boundary, Class, Evidence, Opportunity, Reason, Receipt, Schedule,
    Target, Time,
};
use chrono::TimeDelta;

const TREND: &str = include_str!("fixtures/advice/trend.json");
const RANGE: &str = include_str!("fixtures/advice/range.json");
const VALID: Reason = Reason::Candidate(Class::V);
const INVALID: Reason = Reason::Candidate(Class::I);
const MINUTE: u64 = 60_000_000_000;

fn event(id: u64, baseline: Target) -> Opportunity {
    Opportunity {
        id,
        decision: "2026-01-01T00:01:00Z".parse::<Time>().unwrap()
            + TimeDelta::minutes(i64::try_from(id).unwrap()),
        schedule: Schedule::Expected,
        complete: true,
        history_known: true,
        journal: (7, [0x11; 32]),
        availability: Availability::Online,
        autonomy: Autonomy::Enabled,
        baseline,
    }
}

fn receipt(o: Opportunity, id: u64, body: &str) -> Receipt {
    Receipt::new(
        o.id,
        id,
        Some(o.decision - TimeDelta::seconds(20)),
        body.as_bytes(),
        Evidence::Verified,
    )
}

fn simulated(o: Opportunity) -> SimulatedGuards {
    let allow = |guard| {
        Some(SimulatedEvidence {
            guard,
            opportunity_id: o.id,
            decision: o.decision,
            journal: o.journal,
            observed_at: o.decision,
            expires_at: o.decision + TimeDelta::seconds(1),
            verdict: Verdict::Allow,
        })
    };
    SimulatedGuards {
        regime: allow(Guard::Regime),
        disruption: allow(Guard::Disruption),
        macro_event: allow(Guard::Macro),
        freshness: allow(Guard::Freshness),
        sentiment: allow(Guard::Sentiment),
    }
}

#[derive(Default)]
struct Streams {
    forward: Boundary,
    reversed: Boundary,
    pairs: Vec<Pair>,
}

impl Streams {
    fn check(
        &mut self,
        o: Opportunity,
        mut batch: Vec<Receipt>,
        expected: Class,
        selection: Option<(u64, Target)>,
        audit: &[(u64, Reason)],
    ) {
        let guards = simulated(o);
        let pair = decide(&mut self.forward, o, batch.clone(), OptIn::Enabled, &guards).unwrap();
        batch.reverse();
        let other = decide(&mut self.reversed, o, batch, OptIn::Enabled, &guards).unwrap();
        assert_eq!(pair, other);
        assert_eq!(pair.opportunity_id(), o.id);
        assert_eq!(pair.decision(), o.decision);
        assert_eq!(pair.journal(), o.journal);
        assert_eq!(pair.baseline(), o.baseline);
        assert_eq!(pair.class(), expected);
        let reasons: Vec<_> = pair.audit().iter().map(|a| (a.receipt, a.reason)).collect();
        assert_eq!(reasons.as_slice(), audit);
        if pair.class() == Class::V {
            let (id, target) = selection.unwrap();
            assert_eq!(pair.selected(), Some(id));
            assert_eq!(pair.advisory(), target);
            assert!(pair.suppressions().is_empty());
        } else {
            assert!(selection.is_none());
            assert_eq!(pair.selected(), None);
            assert_eq!(pair.advisory(), o.baseline);
            assert_eq!(pair.suppressions(), &[Suppression::Ineligible(expected)]);
        }
        self.pairs.push(pair);
    }

    // Every event has a distinct one-minute window. Only actual decisions enter the register.
    fn coverage(&self, v: u64, d: u64, q: u64, x: u64) {
        let rows = self.pairs.iter().map(|pair| coverage::Opportunity {
            id: pair.opportunity_id(),
            interval: Some((pair.decision() - TimeDelta::minutes(1), pair.decision())),
            class: pair.class(),
        });
        let summary = coverage::Register::freeze(1, rows)
            .unwrap()
            .summarize([])
            .unwrap();
        let r = v + d + q;
        let m = r + x;
        assert_eq!(
            summary.counts.unwrap(),
            coverage::Counts {
                m,
                neither: m,
                e: r,
                r,
                v,
                d,
                q,
                x,
                ..Default::default()
            }
        );
        let rates = |unit: u64| {
            let total = m * unit;
            let zero = F(0, total);
            let full = F(total, total);
            let usable = F(v * unit, total);
            if x > 0 {
                [Unknown, Unknown, Unknown, Unknown, zero, Unknown]
            } else if q > 0 {
                [full, Unknown, zero, Unknown, zero, Unknown]
            } else {
                [full, usable, zero, usable, zero, usable]
            }
        };
        assert_eq!(summary.count_rates, rates(1));
        assert_eq!(summary.duration_rates, rates(MINUTE));
    }
}

#[test]
fn copies_choose_earliest_then_smallest_id_and_replay_blocks_an_alternative() {
    for tied in [false, true] {
        let mut streams = Streams::default();
        let first = event(1, Target::Range);
        let high = Receipt::new(
            first.id,
            9,
            Some(first.decision - TimeDelta::seconds(if tied { 20 } else { 40 })),
            TREND.as_bytes(),
            Evidence::Verified,
        );
        let (winner, copy) = if tied { (2, 9) } else { (9, 2) };
        streams.check(
            first,
            vec![high, receipt(first, 2, TREND)],
            Class::V,
            Some((winner, Target::Trend)),
            &[(winner, VALID), (copy, Reason::Copy)],
        );
        let audit = streams.pairs[0].audit();
        assert!(audit[0].digest.is_some());
        assert_eq!(audit[0].digest, audit[1].digest);
        streams.coverage(1, 0, 0, 0);

        let replay = event(2, Target::Range);
        streams.check(
            replay,
            vec![receipt(replay, 10, RANGE), receipt(replay, 11, TREND)],
            Class::D,
            None,
            &[(10, VALID), (11, VALID)],
        );
        streams.coverage(1, 1, 0, 0);
        // The alternative remained unconsumed in the conflicting interval.
        let last = event(3, Target::Trend);
        streams.check(
            last,
            vec![receipt(last, 12, RANGE), receipt(last, 13, RANGE)],
            Class::V,
            Some((12, Target::Range)),
            &[(12, VALID), (13, Reason::Copy)],
        );
        streams.coverage(2, 1, 0, 0);
    }
}

#[test]
fn unrelated_malformed_receipt_is_audited_separately() {
    let o = event(1, Target::Range);
    let mut streams = Streams::default();
    streams.check(
        o,
        vec![receipt(o, 1, "{"), receipt(o, 2, TREND)],
        Class::V,
        Some((2, Target::Trend)),
        &[(1, INVALID), (2, VALID)],
    );
    streams.coverage(1, 0, 0, 0);
}

#[test]
fn divergent_id_blocks_valid_alternative_unless_evidence_is_unknown_first() {
    let changed = TREND.replace(r#""action": "trend""#, r#""action": "hold""#);
    for unknown in [false, true] {
        let mut streams = Streams::default();
        let o = event(1, Target::Range);
        let mut batch = vec![
            receipt(o, 1, TREND),
            receipt(o, 2, &changed),
            receipt(o, 3, RANGE),
        ];
        let mut reasons = vec![(1, VALID), (2, VALID), (3, VALID)];
        if unknown {
            batch.push(receipt(o, 4, RANGE).with_decision_evidence(Evidence::Unknown));
            reasons.push((4, Reason::Copy));
        }
        streams.check(
            o,
            batch,
            if unknown { Class::Q } else { Class::D },
            None,
            &reasons,
        );
        let audit = streams.pairs[0].audit();
        assert_eq!(audit[0].advice_id, Some(10));
        assert_eq!(audit[1].advice_id, audit[0].advice_id);
        assert_ne!(audit[1].digest, audit[0].digest);
        assert_eq!(audit[2].advice_id, Some(11));
        if unknown {
            streams.coverage(0, 0, 1, 0);
        } else {
            streams.coverage(0, 1, 0, 0);
        }
        let next = event(2, Target::Trend);
        streams.check(
            next,
            vec![receipt(next, 5, RANGE), receipt(next, 6, "{")],
            Class::V,
            Some((5, Target::Range)),
            &[(5, VALID), (6, INVALID)],
        );
        if unknown {
            streams.coverage(1, 0, 1, 0);
        } else {
            streams.coverage(1, 1, 0, 0);
        }
    }
}

#[test]
fn missing_history_or_candidate_evidence_precedes_selection() {
    for missing_history in [true, false] {
        let mut streams = Streams::default();
        let o = Opportunity {
            history_known: !missing_history,
            ..event(1, Target::Range)
        };
        let alternative = receipt(o, 2, RANGE);
        let (alternative, reason) = if missing_history {
            (alternative, VALID)
        } else {
            (
                alternative.with_decision_evidence(Evidence::Unknown),
                Reason::Candidate(Class::Q),
            )
        };
        streams.check(
            o,
            vec![receipt(o, 1, TREND), alternative],
            Class::Q,
            None,
            &[(1, VALID), (2, reason)],
        );
        streams.coverage(0, 0, 1, 0);
        let next = event(2, Target::Range);
        streams.check(
            next,
            vec![receipt(next, 3, TREND), receipt(next, 4, RANGE)],
            Class::V,
            Some((3, Target::Trend)),
            &[(3, VALID), (4, VALID)],
        );
        streams.coverage(1, 0, 1, 0);
    }
}

#[test]
fn unknown_schedule_masks_advice_even_with_valid_receipts() {
    let mut streams = Streams::default();
    let o = Opportunity {
        schedule: Schedule::Unknown,
        ..event(1, Target::Range)
    };
    streams.check(
        o,
        vec![receipt(o, 1, TREND), receipt(o, 2, RANGE)],
        Class::X,
        None,
        &[(1, Reason::Unexpected), (2, Reason::Unexpected)],
    );
    streams.coverage(0, 0, 0, 1);
    let next = event(2, Target::Range);
    streams.check(
        next,
        vec![receipt(next, 3, TREND), receipt(next, 4, RANGE)],
        Class::V,
        Some((3, Target::Trend)),
        &[(3, VALID), (4, VALID)],
    );
    streams.coverage(1, 0, 0, 1);
}
