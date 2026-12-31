//! All guard evidence here is simulated. These cases provide no live guard proof.
use ballast_engine::advice_coverage as coverage;
use ballast_engine::advice_shadow::{
    decide, Guard, GuardFailure, OptIn, Pair, SimulatedEvidence, SimulatedGuards, Suppression,
    Verdict,
};
use ballast_engine::hermes_advice::{
    Autonomy, Availability, Boundary, Class, Evidence, InputError, Opportunity, Receipt, Schedule,
    Target, Time,
};
use chrono::TimeDelta;

const TREND: &str = include_str!("fixtures/advice/trend.json");
const RANGE: &str = include_str!("fixtures/advice/range.json");

fn time(minute: i64) -> Time {
    "2026-01-01T00:00:00Z".parse::<Time>().unwrap() + TimeDelta::minutes(minute)
}

fn event(id: u64, minute: i64, baseline: Target) -> Opportunity {
    Opportunity {
        id,
        decision: time(minute),
        baseline,
        schedule: Schedule::Expected,
        complete: true,
        history_known: true,
        availability: Availability::Online,
        autonomy: Autonomy::Enabled,
        journal: (7, [0x11; 32]),
    }
}

fn receipt(o: Opportunity, id: u64, body: &str) -> Receipt {
    Receipt::new(o.id, id, Some(time(1)), body.as_bytes(), Evidence::Verified)
}

fn simulated(o: Opportunity) -> SimulatedGuards {
    let allow = |guard| {
        Some(SimulatedEvidence {
            guard,
            opportunity_id: o.id,
            decision: o.decision,
            journal: o.journal,
            observed_at: o.decision,
            expires_at: o.decision + TimeDelta::minutes(1),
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

fn single(o: Opportunity, body: &str, opt_in: OptIn, guards: SimulatedGuards) -> Pair {
    decide(
        &mut Boundary::default(),
        o,
        vec![receipt(o, 4, body)],
        opt_in,
        &guards,
    )
    .unwrap()
}

fn suppressed(pair: &Pair, o: Opportunity, class: Class, reason: Suppression) {
    assert_eq!(pair.opportunity_id(), o.id);
    assert_eq!(pair.decision(), o.decision);
    assert_eq!(pair.journal(), o.journal);
    assert_eq!(pair.baseline(), o.baseline);
    assert_eq!(pair.advisory(), o.baseline);
    assert_eq!(pair.class(), class);
    assert_eq!(pair.suppressions(), &[reason]);
}

#[test]
fn both_fixtures_preserve_same_event_provenance_and_boundary_selection() {
    for (body, baseline, target, advice_id) in [
        (TREND, Target::Range, Target::Trend, 10),
        (RANGE, Target::Trend, Target::Range, 11),
    ] {
        let o = event(3, 2, baseline);
        let batch = vec![receipt(o, 9, body), receipt(o, 2, body)];
        let expected = Boundary::default().decide(o, batch.clone()).unwrap();
        let pair = decide(
            &mut Boundary::default(),
            o,
            batch.clone(),
            OptIn::Enabled,
            &simulated(o),
        )
        .unwrap();
        let reversed = decide(
            &mut Boundary::default(),
            o,
            batch.into_iter().rev().collect(),
            OptIn::Enabled,
            &simulated(o),
        )
        .unwrap();
        assert_eq!(pair, reversed);
        assert_eq!(
            (pair.opportunity_id(), pair.decision(), pair.journal()),
            (o.id, o.decision, o.journal)
        );
        assert_eq!((pair.baseline(), pair.advisory()), (baseline, target));
        assert_eq!(pair.class(), Class::V);
        assert_eq!(pair.selected(), Some(2));
        assert_eq!(pair.audit(), expected.audit.as_slice());
        assert_eq!(pair.independent_origins(), expected.independent_origins);
        assert_eq!(pair.audit()[0].advice_id, Some(advice_id));
        assert_eq!(pair.audit()[0].at, Some(time(1)));
        assert!(pair.audit()[0].digest.is_some());
        assert!(pair.suppressions().is_empty());
    }
}

#[test]
fn hold_is_guarded_and_neutral_keeps_the_current_baseline() {
    let o = event(1, 2, Target::Trend);
    let hold = TREND.replace("\"action\": \"trend\"", "\"action\": \"hold\"");
    let neutral = RANGE.replace("\"action\": \"range\"", "\"action\": \"neutral\"");
    let paused = single(o, &hold, OptIn::Enabled, simulated(o));
    assert_eq!(paused.class(), Class::V);
    assert_eq!(paused.baseline(), Target::Trend);
    assert_eq!(paused.advisory(), Target::Paused);
    assert!(paused.suppressions().is_empty());
    let mut guards = simulated(o);
    guards.disruption.as_mut().unwrap().verdict = Verdict::Veto;
    suppressed(
        &single(o, &hold, OptIn::Enabled, guards),
        o,
        Class::V,
        Suppression::Guard(Guard::Disruption, GuardFailure::Veto),
    );
    suppressed(
        &single(o, &neutral, OptIn::Enabled, simulated(o)),
        o,
        Class::V,
        Suppression::Neutral,
    );
}

#[test]
fn every_simulated_guard_is_independently_required_and_bound_to_this_event() {
    let o = event(1, 2, Target::Range);
    for guard in [
        Guard::Regime,
        Guard::Disruption,
        Guard::Macro,
        Guard::Freshness,
        Guard::Sentiment,
    ] {
        for (case, failure) in [
            ("absent", GuardFailure::Missing),
            ("unknown", GuardFailure::Unknown),
            ("veto", GuardFailure::Veto),
            ("id", GuardFailure::Mismatch),
            ("journal", GuardFailure::Mismatch),
            ("decision", GuardFailure::Mismatch),
            ("kind", GuardFailure::Mismatch),
            ("future", GuardFailure::Future),
            ("expired", GuardFailure::Expired),
            ("equality", GuardFailure::Expired),
        ] {
            let mut inputs = simulated(o);
            let slot = match guard {
                Guard::Regime => &mut inputs.regime,
                Guard::Disruption => &mut inputs.disruption,
                Guard::Macro => &mut inputs.macro_event,
                Guard::Freshness => &mut inputs.freshness,
                Guard::Sentiment => &mut inputs.sentiment,
            };
            let mut e = slot.take().unwrap();
            match case {
                "absent" => {}
                "unknown" => e.verdict = Verdict::Unknown,
                "veto" => e.verdict = Verdict::Veto,
                "id" => e.opportunity_id = 9,
                "journal" => e.journal.1 = [0; 32],
                "decision" => e.decision = time(1),
                "kind" => {
                    e.guard = if guard == Guard::Macro {
                        Guard::Regime
                    } else {
                        Guard::Macro
                    }
                }
                "future" => e.observed_at = time(3),
                "expired" => e.expires_at = time(1),
                "equality" => e.expires_at = o.decision,
                _ => unreachable!(),
            }
            if case != "absent" {
                *slot = Some(e);
            }
            let pair = single(o, TREND, OptIn::Enabled, inputs);
            suppressed(&pair, o, Class::V, Suppression::Guard(guard, failure));
            assert_eq!(pair.selected(), Some(4));
        }
    }
}

#[test]
fn opt_in_autonomy_and_paused_baseline_are_independent() {
    let o = event(1, 2, Target::Range);
    suppressed(
        &single(o, TREND, OptIn::default(), simulated(o)),
        o,
        Class::V,
        Suppression::NoOptIn,
    );
    for autonomy in [
        Autonomy::OptOut,
        Autonomy::ManualPause,
        Autonomy::Malformed,
        Autonomy::Missing,
    ] {
        let disabled = Opportunity { autonomy, ..o };
        suppressed(
            &single(disabled, TREND, OptIn::Enabled, simulated(disabled)),
            disabled,
            Class::V,
            Suppression::Disabled(autonomy),
        );
    }
    let paused = event(1, 2, Target::Paused);
    suppressed(
        &single(paused, TREND, OptIn::Enabled, simulated(paused)),
        paused,
        Class::V,
        Suppression::PausedBaseline,
    );
}

#[test]
fn suppressed_selection_is_consumed_and_boundary_errors_propagate() {
    let mut stream = Boundary::default();
    let first = event(1, 2, Target::Range);
    let next = event(2, 3, Target::Range);
    let pair = decide(
        &mut stream,
        first,
        vec![receipt(first, 1, TREND)],
        OptIn::Enabled,
        &SimulatedGuards::default(),
    )
    .unwrap();
    assert_eq!(pair.selected(), Some(1));
    assert_eq!(pair.suppressions().len(), 5);
    assert_eq!(pair.advisory(), Target::Range);
    assert_eq!(
        decide(
            &mut stream,
            first,
            vec![],
            OptIn::Enabled,
            &simulated(first)
        ),
        Err(InputError::Sequence)
    );
    assert_eq!(
        decide(
            &mut stream,
            next,
            vec![receipt(next, 1, RANGE)],
            OptIn::Enabled,
            &simulated(next)
        ),
        Err(InputError::ReceiptId)
    );
    let replay = decide(
        &mut stream,
        next,
        vec![receipt(next, 2, TREND)],
        OptIn::Enabled,
        &simulated(next),
    )
    .unwrap();
    suppressed(&replay, next, Class::D, Suppression::Ineligible(Class::D));
    assert_eq!(replay.selected(), None);
}

#[test]
fn changing_baselines_expiry_conflict_and_outage_feed_actual_classes_to_coverage() {
    let mut stream = Boundary::default();
    let mut rows = Vec::new();
    let first = event(1, 2, Target::Range);
    let missing = event(2, 3, Target::Paused);
    let conflict = event(3, 4, Target::Range);
    let outage = Opportunity {
        availability: Availability::Outage,
        ..event(4, 5, Target::Trend)
    };
    let expired = event(5, 10, Target::Trend);
    let changed = TREND.replace("\"action\": \"trend\"", "\"action\": \"hold\"");
    for (o, batch, class) in [
        (first, vec![receipt(first, 1, TREND)], Class::V),
        (missing, vec![], Class::L),
        (
            conflict,
            vec![receipt(conflict, 2, &changed), receipt(conflict, 3, RANGE)],
            Class::D,
        ),
        (outage, vec![receipt(outage, 4, RANGE)], Class::P),
        (expired, vec![receipt(expired, 5, RANGE)], Class::S),
    ] {
        let pair = decide(&mut stream, o, batch, OptIn::Enabled, &simulated(o)).unwrap();
        assert_eq!(pair.class(), class);
        assert_eq!(pair.baseline(), o.baseline);
        assert_eq!(pair.availability(), o.availability);
        if class == Class::V {
            assert_eq!(pair.advisory(), Target::Trend);
        } else {
            assert_eq!(pair.advisory(), o.baseline);
            assert_eq!(pair.selected(), None);
            assert!(pair
                .suppressions()
                .contains(&Suppression::Ineligible(class)));
        }
        rows.push(coverage::Opportunity {
            id: pair.opportunity_id(),
            class: pair.class(),
            interval: Some((pair.decision() - TimeDelta::minutes(1), pair.decision())),
        });
    }
    let summary = coverage::Register::freeze(1, rows)
        .unwrap()
        .summarize([])
        .unwrap();
    let counts = summary.counts.unwrap();
    assert_eq!(
        (counts.m, counts.r, counts.v, counts.l, counts.d, counts.p, counts.s),
        (5, 4, 1, 1, 1, 1, 1)
    );
    assert_eq!(summary.count_rates[1], coverage::Rate::Fraction(1, 5));
}

#[test]
fn outage_only_uses_current_prevalidated_unexpired_receipts() {
    let mut stream = Boundary::default();
    for (id, minute, body, class) in [(1, 9, TREND, Class::V), (2, 10, RANGE, Class::S)] {
        let o = Opportunity {
            availability: Availability::Outage,
            ..event(id, minute, Target::Range)
        };
        let cached = receipt(o, id, body).validate_for_cache(o.journal).unwrap();
        let pair = decide(&mut stream, o, vec![cached], OptIn::Enabled, &simulated(o)).unwrap();
        assert_eq!(pair.class(), class);
        assert_eq!(pair.availability(), Availability::Outage);
        if class == Class::V {
            assert_eq!(pair.advisory(), Target::Trend);
        } else {
            suppressed(&pair, o, class, Suppression::Ineligible(class));
        }
    }
}
