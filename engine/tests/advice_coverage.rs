use ballast_engine::advice_coverage::*;
use ballast_engine::hermes_advice::{self as advice, Class, Schedule, Time};
use chrono::TimeDelta;
use Rate::{Fraction as F, NotApplicable as Na, Unknown};

const MINUTE: u64 = 60_000_000_000;

fn time(minute: i64) -> Time {
    "2026-01-01T00:00:00Z".parse::<Time>().unwrap() + TimeDelta::minutes(minute)
}

fn row(id: u64, class: Class, start: i64, end: i64) -> Opportunity {
    Opportunity {
        id,
        class,
        interval: Some((time(start), time(end))),
    }
}

fn complete(id: u64) -> Observation {
    use Required::*;
    let evidence = std::collections::BTreeSet::from([
        Market,
        Timing,
        Observer,
        Ledger,
        Valuation,
        Cost,
        Attribution,
        Outcome,
    ]);
    Observation {
        id,
        a: Some(evidence.clone()),
        b: Some(evidence),
        paired_values_known: true,
    }
}

fn both(pair: u64, rows: Vec<Opportunity>, outcomes: Vec<Observation>) -> Summary {
    let register = Register::freeze(pair, rows.iter().copied()).unwrap();
    let reversed = Register::freeze(pair, rows.into_iter().rev()).unwrap();
    let result = register.summarize(outcomes.iter().cloned()).unwrap();
    assert_eq!(
        result,
        reversed.summarize(outcomes.iter().cloned()).unwrap()
    );
    assert_eq!(
        result,
        register.summarize(outcomes.iter().rev().cloned()).unwrap()
    );
    assert_eq!(
        result,
        reversed.summarize(outcomes.into_iter().rev()).unwrap()
    );
    let c = result.counts.unwrap();
    assert_eq!(c.m, c.c + c.a_only + c.b_only + c.neither);
    assert_eq!(c.m, c.x + c.z + c.e);
    assert_eq!(c.e, c.r + c.l + c.u);
    assert_eq!(c.r, c.q + c.d + c.v + c.i + c.s + c.p);
    result
}

fn series(classes: &[Class]) -> Vec<Opportunity> {
    classes
        .iter()
        .enumerate()
        .map(|(i, &class)| {
            let start = i as i64;
            row(i as u64, class, start, start + 1)
        })
        .collect()
}

fn documented(classes: &[Class]) -> Summary {
    let rows = series(classes);
    let outcomes = rows.iter().map(|r| complete(r.id)).collect();
    both(1, rows, outcomes)
}

#[test]
fn d1_incomplete_pairs_are_sensitivity_only() {
    let mut outcomes: Vec<_> = (0..10).map(complete).collect();
    outcomes[8].b = None;
    outcomes[9].a = None;
    let s = both(1, series(&[Class::V; 10]), outcomes);
    let c = s.counts.unwrap();
    assert_eq!((c.m, c.c, c.a_only, c.b_only, c.neither), (10, 8, 1, 1, 0));
    assert_eq!(s.count_rates[4], F(8, 10));
    assert_eq!(s.duration_rates[4], F(8 * MINUTE, 10 * MINUTE));
    assert_eq!(s.sensitivity_pairs, Some(8));
    assert_eq!(s.primary, PrimaryEvidence::Unknown);
    assert_eq!(s.records[8].missing_b, Some(Missing::Absent));
    assert_eq!(s.records[9].missing_a, Some(Missing::Absent));
}

#[test]
fn d2_frozen_empty_and_unknown_registers_are_distinct() {
    let empty = both(1, vec![], vec![]);
    assert_eq!(empty.counts, Some(Counts::default()));
    assert_eq!(empty.count_rates, [Na; 6]);
    assert_eq!(empty.duration_rates, [Na; 6]);
    assert_eq!(empty.primary, PrimaryEvidence::NotApplicable);
    assert_eq!(empty.sensitivity_pairs, Some(0));
    let unknown = Register::unknown(1).summarize([]).unwrap();
    assert_eq!(unknown.counts, None);
    assert_eq!(unknown.duration_ns, None);
    assert_eq!(unknown.count_rates, [Unknown; 6]);
    assert_eq!(unknown.duration_rates, [Unknown; 6]);
    assert_eq!(unknown.primary, PrimaryEvidence::Unknown);
    assert_eq!(unknown.sensitivity_pairs, None);
}

#[test]
fn d3_known_zero_schedule_has_zero_usable_share() {
    let s = documented(&[Class::Z; 10]);
    assert_eq!(s.counts.unwrap().z, 10);
    assert_eq!(s.count_rates, [Na, Na, Na, Na, F(10, 10), F(0, 10)]);
    let all = 10 * MINUTE;
    assert_eq!(s.duration_rates, [Na, Na, Na, Na, F(all, all), F(0, all)]);
}

#[test]
fn d4_proven_missing_has_no_received_denominator() {
    let s = documented(&[Class::L; 10]);
    let c = s.counts.unwrap();
    assert_eq!((c.e, c.r, c.l), (10, 0, 10));
    assert_eq!(
        s.count_rates,
        [F(0, 10), F(0, 10), F(10, 10), Na, F(10, 10), F(0, 10)]
    );
    let all = 10 * MINUTE;
    assert_eq!(
        s.duration_rates,
        [
            F(0, all),
            F(0, all),
            F(all, all),
            Na,
            F(all, all),
            F(0, all)
        ]
    );
}

#[test]
fn d5_overlaps_are_unioned_independently_and_never_across_pairs() {
    let rows = vec![row(1, Class::I, 0, 10), row(2, Class::L, 5, 15)];
    let s = both(1, rows, vec![complete(1), complete(2)]);
    let d = s.duration_ns.unwrap();
    assert_eq!(
        (d.e, d.r, d.v, d.l),
        (
            Some(15 * MINUTE),
            Some(10 * MINUTE),
            Some(0),
            Some(10 * MINUTE)
        )
    );
    let all = 15 * MINUTE;
    let ten = 10 * MINUTE;
    assert_eq!(
        s.duration_rates,
        [
            F(ten, all),
            F(0, all),
            F(ten, all),
            F(0, ten),
            F(all, all),
            F(0, all)
        ]
    );
    let other = both(2, vec![row(1, Class::V, 0, 10)], vec![complete(1)]);
    assert_eq!(
        other.duration_rates,
        [
            F(ten, ten),
            F(ten, ten),
            F(0, ten),
            F(ten, ten),
            F(ten, ten),
            F(ten, ten)
        ]
    );
    assert_eq!((s.pair, other.pair), (1, 2));
}

fn from_boundary(schedule: Schedule, evidence: advice::Evidence) -> Class {
    let o = advice::Opportunity {
        id: 1,
        decision: time(2),
        schedule,
        complete: true,
        history_known: true,
        availability: advice::Availability::Online,
        autonomy: advice::Autonomy::Enabled,
        baseline: advice::Target::Range,
        journal: (7, [0x11; 32]),
    };
    let msg = advice::Receipt::new(
        1,
        5,
        Some(time(1)),
        include_bytes!("fixtures/advice/trend.json"),
        evidence,
    );
    advice::Boundary::default()
        .decide(o, vec![msg])
        .unwrap()
        .class
}

#[test]
fn d6_zero_length_usable_boundary_result_counts() {
    let class = from_boundary(Schedule::Expected, advice::Evidence::Verified);
    assert_eq!(class, Class::V);
    let s = both(1, vec![row(1, class, 2, 2)], vec![complete(1)]);
    assert_eq!(
        s.count_rates,
        [F(1, 1), F(1, 1), F(0, 1), F(1, 1), F(1, 1), F(1, 1)]
    );
    assert_eq!(s.duration_rates, [Na; 6]);
    assert_eq!(s.primary, PrimaryEvidence::Eligible);
}

#[test]
fn d13_schedule_and_receipt_uncertainty_mask_even_empty_denominators() {
    let x = from_boundary(Schedule::Unknown, advice::Evidence::Verified);
    assert_eq!(x, Class::X);
    for class in [x, Class::U] {
        let s = both(1, vec![row(1, class, 0, 0)], vec![complete(1)]);
        assert_eq!(
            s.count_rates,
            [Unknown, Unknown, Unknown, Unknown, F(1, 1), Unknown]
        );
        assert_eq!(
            s.duration_rates,
            [Unknown, Unknown, Unknown, Unknown, Na, Unknown]
        );
    }
    use Class::*;
    let s = documented(&[V, D, I, S, P, L, L, U, U, U]);
    let c = s.counts.unwrap();
    assert_eq!((c.e, c.r, c.l, c.u), (10, 5, 2, 3));
    assert_eq!((c.v, c.d, c.i, c.s, c.p), (1, 1, 1, 1, 1));
    assert_eq!(
        s.count_rates,
        [Unknown, Unknown, Unknown, Unknown, F(10, 10), Unknown]
    );
    let all = 10 * MINUTE;
    assert_eq!(
        s.duration_rates,
        [Unknown, Unknown, Unknown, Unknown, F(all, all), Unknown]
    );
    assert_eq!(s.duration_ns.unwrap().r, Some(5 * MINUTE));
}

#[test]
fn d13_classification_unknown_masks_only_usable_rates() {
    let q = from_boundary(Schedule::Expected, advice::Evidence::Unknown);
    assert_eq!(q, Class::Q);
    let s = documented(&[q]);
    assert_eq!(
        s.count_rates,
        [F(1, 1), Unknown, F(0, 1), Unknown, F(1, 1), Unknown]
    );
    let full = F(MINUTE, MINUTE);
    assert_eq!(
        s.duration_rates,
        [full, Unknown, F(0, MINUTE), Unknown, full, Unknown]
    );
}

#[test]
fn d13_missing_outcomes_do_not_change_advice() {
    let rows = series(&[Class::V, Class::L]);
    let register = Register::freeze(1, rows).unwrap();
    let full = register.summarize([complete(0), complete(1)]).unwrap();
    let mut partial = complete(0);
    partial.b.as_mut().unwrap().remove(&Required::Outcome);
    let missing = register.summarize([partial, complete(1)]).unwrap();
    assert_eq!(full.primary, PrimaryEvidence::Eligible);
    let mut unknown_value = complete(1);
    unknown_value.paired_values_known = false;
    let withheld = register.summarize([unknown_value, complete(0)]).unwrap();
    assert_eq!(withheld.counts, full.counts);
    assert_eq!(withheld.count_rates, full.count_rates);
    assert_eq!(withheld.primary, PrimaryEvidence::Unknown);
    assert_eq!(missing.primary, PrimaryEvidence::Unknown);
    assert_eq!(
        missing.records[0].missing_b,
        Some(Missing::Fields(vec![Required::Outcome]))
    );
    for i in [0, 1, 2, 3, 5] {
        assert_eq!(missing.count_rates[i], full.count_rates[i]);
        assert_eq!(missing.duration_rates[i], full.duration_rates[i]);
    }
    let absent = register.summarize([]).unwrap();
    assert_eq!(absent.counts.unwrap().neither, 2);
    assert_eq!(absent.records.len(), 2);
    assert_eq!(absent.count_rates[4], F(0, 2));
    assert_eq!(absent.count_rates[3], F(1, 1));
}

#[test]
fn all_evidence_is_required_and_reasons_are_stable() {
    use Required::*;
    for field in [
        Market,
        Timing,
        Observer,
        Ledger,
        Valuation,
        Cost,
        Attribution,
        Outcome,
    ] {
        let mut o = complete(0);
        o.a.as_mut().unwrap().remove(&field);
        let s = both(1, series(&[Class::V]), vec![o]);
        assert_eq!(s.records[0].missing_a, Some(Missing::Fields(vec![field])));
        assert_eq!(s.counts.unwrap().b_only, 1);
        assert_eq!(s.primary, PrimaryEvidence::Unknown);
    }
}

#[test]
fn missing_window_only_withholds_affected_duration_ratios() {
    let mut rows = series(&[Class::V, Class::L]);
    rows[1].interval = None;
    let s = both(1, rows, vec![complete(0)]);
    assert_eq!(
        s.count_rates,
        [F(1, 2), F(1, 2), F(1, 2), F(1, 1), F(1, 2), F(1, 2)]
    );
    assert_eq!(
        s.duration_rates,
        [
            Unknown,
            Unknown,
            Unknown,
            F(MINUTE, MINUTE),
            Unknown,
            Unknown
        ]
    );
    assert_eq!(s.duration_ns.unwrap().e, None);
}

#[test]
fn rejects_duplicate_or_unregistered_ids_and_reversed_ranges() {
    let a = row(7, Class::V, 0, 1);
    let b = row(7, Class::Z, 1, 2);
    for rows in [[a, b], [b, a]] {
        assert_eq!(
            Register::freeze(1, rows).unwrap_err(),
            Error::DuplicateOpportunity(7)
        );
    }
    let register = Register::freeze(1, [a]).unwrap();
    assert_eq!(
        register.summarize([complete(7), complete(7)]),
        Err(Error::DuplicateObservation(7))
    );
    assert_eq!(
        register.summarize([complete(8)]),
        Err(Error::UnregisteredObservation(8))
    );
    assert_eq!(
        Register::freeze(1, [row(7, Class::V, 4, 3)]).unwrap_err(),
        Error::ReversedInterval(7)
    );
}

#[test]
fn malformed_endpoints_are_not_missing_and_offsets_normalize_to_utc() {
    let start = "2026-01-01T01:00:00+01:00";
    let end = "2026-01-01T00:01:00Z";
    assert_eq!(
        Opportunity::from_rfc3339(1, Class::V, start, end),
        Ok(row(1, Class::V, 0, 1))
    );
    for (a, b) in [("", end), (start, "2026-02-30T00:00:00Z")] {
        assert_eq!(
            Opportunity::from_rfc3339(1, Class::V, a, b),
            Err(Error::MalformedInterval(1))
        );
    }
    assert_eq!(
        Opportunity::from_rfc3339(1, Class::V, end, start),
        Err(Error::ReversedInterval(1))
    );
}

#[test]
fn checked_union_rejects_single_and_accumulated_overflow() {
    let at = |year: &str| format!("{year}-01-01T00:00:00Z").parse::<Time>().unwrap();
    let span = |id, start, end| Opportunity {
        id,
        class: Class::L,
        interval: Some((at(start), at(end))),
    };
    let a = span(1, "1000", "1400");
    let b = span(2, "1500", "1900");
    for rows in [vec![a, b], vec![b, a], vec![span(1, "1000", "1900")]] {
        let register = Register::freeze(1, rows).unwrap();
        assert_eq!(register.summarize([]), Err(Error::Overflow));
    }
}
