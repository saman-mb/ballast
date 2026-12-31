use ballast_engine::hermes_advice::*;
use chrono::{DateTime, TimeDelta, Utc};
use serde_json::{json, Value};

const TREND: &str = include_str!("fixtures/advice/trend.json");
const RANGE: &str = include_str!("fixtures/advice/range.json");

fn time(m: i64) -> DateTime<Utc> {
    "2026-01-01T00:00:00Z".parse::<DateTime<Utc>>().unwrap() + TimeDelta::minutes(m)
}

fn receipt(id: u64, s: &str) -> Receipt {
    Receipt::new(1, id, Some(time(1)), s.as_bytes(), Evidence::Verified)
}

fn opportunity() -> Opportunity {
    Opportunity {
        id: 1,
        decision: time(2),
        schedule: Schedule::Expected,
        complete: true,
        history_known: true,
        availability: Availability::Online,
        autonomy: Autonomy::Enabled,
        baseline: Target::Range,
        journal: (7, [0x11; 32]),
    }
}

fn score(o: Opportunity, batch: Vec<Receipt>) -> ResultRow {
    Boundary::default().decide(o, batch).unwrap()
}

fn altered(key: &str, v: Value) -> String {
    let mut a: Value = serde_json::from_str(TREND).unwrap();
    a[key] = v;
    a.to_string()
}

#[test]
fn producer_bytes_map_only_to_advisory_pairs() {
    for (s, pair) in [
        (TREND, Some(("trend_breakout", "ema_momentum"))),
        (RANGE, Some(("volatility_squeeze", "range_mean_reversion"))),
        (
            &altered("action", json!("hold")),
            Some(("paused", "paused")),
        ),
        (&altered("action", json!("neutral")), None),
    ] {
        let r = score(opportunity(), vec![receipt(3, s)]);
        assert_eq!(r.class, Class::V);
        assert_eq!(r.recommendation.map(Target::pair), pair);
        assert_eq!(r.baseline, Target::Range);
        assert_eq!(r.selected, Some(3));
        assert_eq!(r.independent_origins, 1);
    }
}

#[test]
fn canonical_identity_excludes_id_and_receipt_but_includes_content() {
    let digest = |s: &str| receipt(3, s).digest().unwrap();
    let base = digest(TREND);
    let renamed = altered("advice_id", json!(42))
        .replace("2026-01-01T00:00:00Z", "2026-01-01T01:00:00+01:00");
    assert_eq!(
        Receipt::new(2, 8, Some(time(2)), renamed.as_bytes(), Evidence::Verified).digest(),
        Some(base)
    );
    for (key, v) in [
        ("action", json!("range")),
        ("model_version", json!(2)),
        ("journal_id", json!(8)),
        ("rationale", json!("calendar")),
        ("expires_at", json!("2026-01-01T00:09:00Z")),
    ] {
        assert_ne!(digest(&altered(key, v)), base);
    }
    let mut a: Value = serde_json::from_str(TREND).unwrap();
    a["news"].as_array_mut().unwrap().reverse();
    assert_ne!(digest(&a.to_string()), base);
}

fn fallback(r: ResultRow, class: Class) {
    assert_eq!(r.class, class);
    assert_eq!(r.recommendation, None);
    assert_eq!(r.target(), r.baseline);
}

#[test]
fn hostile_bytes_are_never_partially_accepted_or_echoed() {
    let mut cases = vec![
        "{".into(),
        TREND.replace("\"gap\":", "\"gap\": true, \"gap\":"),
        TREND.replace("\"schema\":", "\"schema\": 1, \"schema\":"),
        TREND.replace("\"journal_id\": 7,", ""),
        altered("schema", json!(2)),
        altered("action", json!("buy")),
        altered("observed_at", json!("tomorrow")),
        altered("rationale", json!("execute SECRET")),
        altered("journal_hash", json!("SECRET")),
        format!("{TREND}{}", " ".repeat(MAX_BYTES)),
    ];
    for key in [
        "order",
        "quantity",
        "notional",
        "risk_limit",
        "allowlist",
        "kill_switch",
        "primary_account",
        "venue",
        "credential",
        "instruction",
        "model_client",
        "digest",
    ] {
        cases.push(altered(key, json!(1)));
    }
    for s in cases {
        let msg = receipt(1, &s);
        assert!(msg.digest().is_none());
        let r = score(opportunity(), vec![msg]);
        assert_eq!(r.audit.len(), 1);
        assert!(!format!("{r:?}").contains("SECRET"));
        fallback(r, Class::I);
    }
}

#[test]
fn calendar_only_and_every_dependency_checked() {
    for (from, to, class) in [
        ("\"event\":", "\"outcome\": 1, \"event\":", Class::I),
        ("\"classifier_version\": 2", "\"other\": 2", Class::I),
        ("\"stale\": false", "\"stale\": true", Class::S),
        ("\"gap\": false", "\"gap\": true", Class::P),
        ("00:00:00Z", "00:02:00Z", Class::S),
        ("00:10:00Z", "00:02:00Z", Class::S),
        ("\"journal_id\": 7", "\"journal_id\": 8", Class::P),
    ] {
        fallback(
            score(opportunity(), vec![receipt(1, &TREND.replace(from, to))]),
            class,
        );
    }
    for path in [
        "/calendar/stamp",
        "/market/stamp",
        "/news/1/stamp",
        "/sentiment/document/stamp",
    ] {
        let mut a: Value = serde_json::from_str(TREND).unwrap();
        a.pointer_mut(path).unwrap()["expires_at"] = json!("2026-01-01T00:02:00Z");
        fallback(
            score(opportunity(), vec![receipt(1, &a.to_string())]),
            Class::S,
        );
    }
}

fn both(o: Opportunity, mut messages: Vec<Receipt>, expected: Class) -> ResultRow {
    let r = score(o, messages.clone());
    messages.reverse();
    assert_eq!(r, score(o, messages));
    assert_eq!(r.class, expected);
    if expected != Class::V {
        fallback(r.clone(), expected);
    }
    r
}

#[test]
fn interval_precedence_and_frozen_selection() {
    let o = opportunity();
    let a = receipt(5, TREND);
    let b = receipt(2, RANGE);
    let bad = receipt(4, "{");
    let expired = receipt(6, &RANGE.replace("00:10:", "00:02:"));
    let changed = receipt(3, &altered("action", json!("hold")));
    let late = Receipt::new(1, 7, Some(time(3)), TREND.as_bytes(), Evidence::Verified);
    both(o, vec![bad.clone(), expired], Class::I);
    both(o, vec![a.clone(), changed.clone(), b.clone()], Class::D);
    both(o, vec![a.clone(), bad.clone()], Class::V);
    assert_eq!(both(o, vec![a.clone(), b], Class::V).selected, Some(5));
    both(o, vec![late.clone()], Class::L);
    both(o, vec![bad.clone(), late], Class::I);
    let copy = receipt(1, &altered("advice_id", json!(10)));
    let r = both(o, vec![a.clone(), copy], Class::V);
    assert_eq!(r.selected, Some(1));
    assert_eq!(r.audit.len(), 2);
    let unknown = Receipt::new(1, 8, Some(time(1)), RANGE.as_bytes(), Evidence::Unknown);
    for msg in [a.clone(), bad, changed.clone()] {
        both(o, vec![msg, unknown.clone()], Class::Q);
    }
    both(o, vec![a.clone(), changed, unknown], Class::Q);
    let uncertain = Receipt::new(1, 9, None, RANGE.as_bytes(), Evidence::Verified);
    both(o, vec![uncertain.clone()], Class::U);
    both(o, vec![a.clone(), uncertain], Class::Q);
    for (schedule, class) in [(Schedule::Unknown, Class::X), (Schedule::Zero, Class::Z)] {
        both(Opportunity { schedule, ..o }, vec![a.clone()], class);
    }
    both(
        Opportunity {
            complete: false,
            ..o
        },
        vec![],
        Class::U,
    );
    both(
        Opportunity {
            complete: false,
            ..o
        },
        vec![a.clone()],
        Class::Q,
    );
    both(
        Opportunity {
            history_known: false,
            ..o
        },
        vec![a],
        Class::Q,
    );
}

#[test]
fn prior_consumption_cannot_be_renamed_or_reapplied() {
    for s in [
        TREND.to_owned(),
        altered("advice_id", json!(20)),
        altered("model_version", json!(2)),
    ] {
        let mut boundary = Boundary::default();
        let o = opportunity();
        assert_eq!(
            boundary.decide(o, vec![receipt(1, TREND)]).unwrap().class,
            Class::V
        );
        let next = Opportunity { id: 2, ..o };
        let replay = Receipt::new(2, 2, Some(time(1)), s.as_bytes(), Evidence::Verified);
        fallback(boundary.decide(next, vec![replay]).unwrap(), Class::D);
        assert!(boundary.decide(o, vec![]).is_err());
    }
}

#[test]
fn no_inheritance_and_fail_closed_fallback() {
    for availability in [
        Availability::Online,
        Availability::Unreadable,
        Availability::Timeout,
        Availability::Outage,
    ] {
        let o = Opportunity {
            availability,
            baseline: Target::Paused,
            ..opportunity()
        };
        let r = score(o, vec![]);
        assert_eq!(r.availability, availability);
        fallback(r, Class::L);
    }
    for autonomy in [
        Autonomy::OptOut,
        Autonomy::ManualPause,
        Autonomy::Missing,
        Autonomy::Malformed,
    ] {
        let r = score(
            Opportunity {
                autonomy,
                ..opportunity()
            },
            vec![receipt(1, TREND)],
        );
        assert_eq!(r.disabled, Some(autonomy));
        fallback(r, Class::V);
    }
}

#[test]
fn outage_revalidates_only_same_opportunity_prevalidated_input() {
    let o = Opportunity {
        availability: Availability::Outage,
        ..opportunity()
    };
    fallback(score(o, vec![receipt(1, TREND)]), Class::P);
    let cached = receipt(1, TREND).validate_for_cache(o.journal).unwrap();
    assert!(receipt(2, "{").validate_for_cache(o.journal).is_err());
    assert!(receipt(2, TREND).validate_for_cache((8, [0; 32])).is_err());
    let mut boundary = Boundary::default();
    let r = boundary.decide(o, vec![cached.clone()]).unwrap();
    assert_eq!(r.availability, Availability::Outage);
    assert_eq!(r.class, Class::V);
    fallback(
        score(
            Opportunity {
                decision: time(10),
                ..o
            },
            vec![cached.clone()],
        ),
        Class::S,
    );
    fallback(
        boundary
            .decide(Opportunity { id: 2, ..o }, vec![cached])
            .unwrap(),
        Class::L,
    );
}

#[test]
fn fixed_canonical_sha256_and_selection_priority() {
    let digest = receipt(1, TREND).digest().unwrap();
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    assert_eq!(
        hex,
        "cb2e7d4d51363320d1414160bb61cb004b734085c01e8eb00c540a2f8c72d8e4"
    );
    let early = Receipt::new(1, 9, Some(time(0)), RANGE.as_bytes(), Evidence::Verified);
    let a = receipt(1, TREND);
    let r = both(opportunity(), vec![a.clone(), early.clone()], Class::V);
    assert_eq!(r.selected, Some(9));
    let older = receipt(4, &altered("observed_at", json!("2025-12-31T23:59:00Z")));
    assert_eq!(
        both(opportunity(), vec![older, early], Class::V).selected,
        Some(4)
    );
    let failed = Receipt::new(1, 7, Some(time(1)), RANGE.as_bytes(), Evidence::Failed);
    both(opportunity(), vec![failed], Class::P);
    let paused = Opportunity {
        baseline: Target::Paused,
        ..opportunity()
    };
    fallback(score(paused, vec![a]), Class::V);
}

#[test]
fn consumed_id_survives_schema_failure_without_accepting_the_body() {
    let invalid = altered("schema", json!(9));
    for reverse in [false, true] {
        let mut boundary = Boundary::default();
        boundary
            .decide(opportunity(), vec![receipt(1, TREND)])
            .unwrap();
        let mut messages = vec![
            Receipt::new(2, 2, Some(time(2)), invalid.as_bytes(), Evidence::Verified),
            Receipt::new(2, 3, Some(time(2)), RANGE.as_bytes(), Evidence::Verified),
        ];
        if reverse {
            messages.reverse();
        }
        let r = boundary
            .decide(
                Opportunity {
                    id: 2,
                    ..opportunity()
                },
                messages,
            )
            .unwrap();
        assert_eq!(r.class, Class::D);
        assert_eq!(r.audit[0].advice_id, Some(10));
        assert_eq!(r.audit[0].digest, None);
        fallback(r, Class::D);
    }
}

#[test]
fn cache_rechecks_external_evidence_at_decision() {
    let o = Opportunity {
        availability: Availability::Outage,
        ..opportunity()
    };
    let cached = receipt(1, TREND).validate_for_cache(o.journal).unwrap();
    for (evidence, class) in [(Evidence::Failed, Class::P), (Evidence::Unknown, Class::Q)] {
        let msg = cached.clone().with_decision_evidence(evidence);
        fallback(score(o, vec![msg]), class);
    }
}

#[test]
fn receipt_log_keeps_schema_failure_even_for_late_arrivals() {
    let late = Receipt::new(1, 9, Some(time(4)), b"{", Evidence::Verified);
    let r = score(opportunity(), vec![late]);
    assert_eq!(r.audit[0].reason, Reason::Late);
    assert_eq!(r.audit[0].digest, None);
    fallback(r, Class::L);
}

fn next_receipt(id: u64, body: &str) -> Receipt {
    Receipt::new(2, id, Some(time(2)), body.as_bytes(), Evidence::Verified)
}

fn assert_conflict(row: ResultRow) {
    assert_eq!(row.class, Class::D);
    assert_eq!(row.selected, None);
    fallback(row, Class::D);
}

fn malformed_collision(body: &str) {
    let o = opportunity();
    let bad = receipt(2, body);
    assert_eq!(bad.digest(), None);
    let pair = vec![receipt(1, TREND), bad];
    assert_conflict(both(o, pair.clone(), Class::D));
    for reverse in [false, true] {
        let mut boundary = Boundary::default();
        let mut batch = pair.clone();
        batch.push(receipt(3, RANGE));
        if reverse {
            batch.reverse();
        }
        assert_conflict(boundary.decide(o, batch).unwrap());
        let next = Opportunity { id: 2, ..o };
        let renamed = altered("advice_id", json!(42));
        let retry = vec![next_receipt(4, &renamed), next_receipt(5, RANGE)];
        let row = boundary.decide(next, retry).unwrap();
        assert_eq!(row.class, Class::V);
        assert_eq!(row.selected, Some(5));
    }
}

#[test]
fn invalid_schema_vetoes_same_id_before_selection() {
    malformed_collision(&altered("schema", json!(9)));
}

#[test]
fn duplicate_non_identity_key_vetoes_same_id_before_selection() {
    malformed_collision(&TREND.replace("\"gap\":", "\"gap\": true, \"gap\":"));
}

#[test]
fn invalid_identity_never_becomes_a_candidate_or_guessed_conflict() {
    let bad = altered("schema", json!(9));
    let distinct = RANGE.replace("\"schema\": 1", "\"schema\": 9");
    let o = opportunity();
    for body in [
        distinct.clone(),
        TREND.replace("\"advice_id\": 10,", ""),
        TREND.replace("\"advice_id\":", "\"advice_id\": 11, \"advice_id\":"),
    ] {
        let r = both(o, vec![receipt(1, &body), receipt(2, TREND)], Class::V);
        assert_eq!(r.selected, Some(2));
        assert_eq!(r.audit[0].reason, Reason::Candidate(Class::I));
        assert_eq!(r.audit[0].digest, None);
    }
    for other in [&bad, &distinct] {
        let r = both(o, vec![receipt(1, &bad), receipt(2, other)], Class::I);
        assert_eq!(r.selected, None);
    }
    let changed = altered("schema", json!(8));
    assert_conflict(both(
        o,
        vec![receipt(1, &bad), receipt(2, &changed)],
        Class::D,
    ));
}

#[test]
fn malformed_and_unconsumed_history_conflict_in_either_direction() {
    let bad = altered("schema", json!(9));
    let o = opportunity();
    for (first, second, expected) in [(TREND, bad.as_str(), Class::P), (&bad, TREND, Class::I)] {
        for reverse in [false, true] {
            let mut boundary = Boundary::default();
            let prior = Receipt::new(1, 1, Some(time(1)), first.as_bytes(), Evidence::Failed);
            let r = boundary.decide(o, vec![prior]).unwrap();
            assert_eq!(r.selected, None);
            fallback(r, expected);
            let mut batch = vec![next_receipt(2, second), next_receipt(3, RANGE)];
            if reverse {
                batch.reverse();
            }
            assert_conflict(boundary.decide(Opportunity { id: 2, ..o }, batch).unwrap());
        }
    }
}

#[test]
fn renamed_copies_collapse_before_advice_id_ordering() {
    let renamed = altered("advice_id", json!(99));
    for (id, minute, winner) in [(1, 1, 1), (9, 1, 5), (9, 0, 9), (1, 2, 5)] {
        let copy = Receipt::new(
            1,
            id,
            Some(time(minute)),
            renamed.as_bytes(),
            Evidence::Verified,
        );
        let row = both(opportunity(), vec![receipt(5, TREND), copy], Class::V);
        assert_eq!(row.selected, Some(winner));
        assert_eq!(row.audit[0].receipt, winner);
        assert_eq!(row.audit[0].reason, Reason::Candidate(Class::V));
        assert_eq!(row.audit[1].reason, Reason::Copy);
    }
}

fn cache_edges(availability: Availability) {
    let o = Opportunity {
        availability,
        ..opportunity()
    };
    let cached = receipt(1, TREND).validate_for_cache(o.journal).unwrap();
    let late = Receipt::new(1, 3, Some(time(3)), TREND.as_bytes(), Evidence::Verified)
        .validate_for_cache(o.journal)
        .unwrap();
    let next = Opportunity { id: 2, ..o };
    let expired = Opportunity {
        decision: time(10),
        ..o
    };
    let changed = Opportunity {
        journal: (9, [0; 32]),
        ..o
    };
    for (context, msg, class) in [
        (o, receipt(1, TREND), Class::P),
        (next, cached.clone(), Class::L),
        (o, late, Class::L),
        (expired, cached.clone(), Class::S),
        (changed, cached.clone(), Class::P),
        (
            o,
            cached.clone().with_decision_evidence(Evidence::Failed),
            Class::P,
        ),
        (
            o,
            cached.clone().with_decision_evidence(Evidence::Unknown),
            Class::Q,
        ),
    ] {
        let wrong = Receipt::new(9, 8, Some(time(1)), RANGE.as_bytes(), Evidence::Verified)
            .validate_for_cache(o.journal)
            .unwrap();
        let r = both(context, vec![msg, wrong], class);
        assert_eq!(r.selected, None);
    }
    let pair = vec![cached.clone(), receipt(2, RANGE)];
    let r = both(o, pair.clone(), Class::V);
    assert_eq!(r.selected, Some(1));
    assert_eq!(r.recommendation, Some(Target::Trend));
    let paused = Opportunity {
        baseline: Target::Paused,
        ..o
    };
    let disabled = Opportunity {
        autonomy: Autonomy::OptOut,
        ..o
    };
    for context in [paused, disabled] {
        fallback(both(context, pair.clone(), Class::V), Class::V);
    }
    let mut boundary = Boundary::default();
    assert_eq!(boundary.decide(o, pair).unwrap().selected, Some(1));
    let replay = next_receipt(4, TREND)
        .validate_for_cache(o.journal)
        .unwrap();
    assert_conflict(boundary.decide(next, vec![replay, cached]).unwrap());
}

#[test]
fn unreadable_cache_edges() {
    cache_edges(Availability::Unreadable);
}

#[test]
fn timeout_cache_edges() {
    cache_edges(Availability::Timeout);
}

#[test]
fn outage_cache_edges() {
    cache_edges(Availability::Outage);
}

#[test]
fn title_deduplication_is_local_to_each_origin() {
    let mut a: Value = serde_json::from_str(TREND).unwrap();
    a["news"][1]["origin"] = json!(8);
    let mut counts = Vec::new();
    for _ in 0..2 {
        let msg = receipt(1, &a.to_string());
        let r = both(opportunity(), vec![msg, receipt(2, "{")], Class::V);
        counts.push(r.independent_origins);
        a["news"].as_array_mut().unwrap().reverse();
    }
    assert_eq!(counts, [2, 2]);
}

fn outage_copy_case(
    cached_first: bool,
    tied: bool,
    reverse: bool,
    unknown: Option<usize>,
    conflict: bool,
) {
    let o = Opportunity {
        availability: Availability::Outage,
        ..opportunity()
    };
    // The higher advice ID wins by receipt time or, at equal times, receipt ID.
    let first_id = if tied { 1 } else { 9 };
    let renamed = altered("advice_id", json!(99));
    let first = Receipt::new(
        1,
        first_id,
        Some(time(if tied { 1 } else { 0 })),
        renamed.as_bytes(),
        Evidence::Verified,
    );
    let mut messages = Vec::new();
    for (index, mut msg) in [first, receipt(5, TREND)].into_iter().enumerate() {
        if (index == 0) == cached_first {
            msg = msg.validate_for_cache(o.journal).unwrap();
        }
        if unknown == Some(index) {
            msg = msg.with_decision_evidence(Evidence::Unknown);
        }
        messages.push(msg);
    }
    if conflict {
        let bad = RANGE.replace("\"schema\": 1", "\"schema\": 9");
        messages.push(receipt(12, RANGE).validate_for_cache(o.journal).unwrap());
        messages.push(receipt(13, &bad));
    }
    if reverse {
        messages.reverse();
    }

    let mut stream = Boundary::default();
    let row = stream.decide(o, messages).unwrap();
    assert_eq!(row.audit[0].receipt, first_id);
    assert_eq!(row.audit[1].receipt, 5);
    assert_eq!(row.audit[1].reason, Reason::Copy);
    let expected = if unknown.is_some() {
        Class::Q
    } else if conflict {
        Class::D
    } else if cached_first {
        Class::V
    } else {
        Class::P
    };
    assert_eq!(row.class, expected);
    if expected == Class::V {
        assert_eq!(row.selected, Some(first_id));
        assert_eq!(row.recommendation, Some(Target::Trend));
    } else {
        assert_eq!(row.selected, None);
        fallback(row, expected);
    }

    // A fresh ID isolates prior canonical consumption from same-ID replay.
    let fresh = altered("advice_id", json!(77));
    let cached = next_receipt(20, &fresh)
        .validate_for_cache(o.journal)
        .unwrap();
    let next = stream
        .decide(Opportunity { id: 2, ..o }, vec![cached])
        .unwrap();
    if expected == Class::V {
        assert_conflict(next);
    } else {
        assert_eq!(next.class, Class::V);
        assert_eq!(next.selected, Some(20));
    }
}

#[test]
fn outage_only_the_earliest_canonical_receipt_can_supply_validation() {
    for cached_first in [false, true] {
        for tied in [false, true] {
            for reverse in [false, true] {
                outage_copy_case(cached_first, tied, reverse, None, false);
            }
        }
    }
}

#[test]
fn unknown_copy_evidence_precedes_conflict_and_selection_without_consumption() {
    for cached_first in [false, true] {
        for tied in [false, true] {
            for reverse in [false, true] {
                outage_copy_case(cached_first, tied, reverse, None, true);
                for index in [0, 1] {
                    for conflict in [false, true] {
                        outage_copy_case(cached_first, tied, reverse, Some(index), conflict);
                    }
                }
            }
        }
    }
}
