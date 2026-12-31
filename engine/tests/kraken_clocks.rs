use ballast_engine::{
    adapter::kraken::clocks::{ClockStatus, ClockStep, ShadowClock},
    domain::UtcTimestamp,
    risk::DailyControlsConfig,
    CandleInterval::{H1, M5},
    Symbol,
};
use chrono::Duration;
use serde_json::{json, Value};

fn at(seconds: i64) -> UtcTimestamp {
    UtcTimestamp::from_timestamp(seconds, 0).unwrap()
}

fn row(start: i64) -> Value {
    json!([start, "100", "101", "98", "99", "99", "2", 2])
}

fn empty(start: i64) -> Value {
    json!([start, "99", "99", "99", "99", "0.0", "0.00000000", 0])
}

fn raw(rows: &[Value]) -> String {
    json!({"error":[],"result":{"XXBTZGBP":rows}}).to_string()
}

fn clock(start: i64) -> ShadowClock {
    ShadowClock::new(Symbol::parse("BTC/GBP").unwrap(), M5, at(start)).unwrap()
}

fn observe(c: &mut ShadowClock, end: i64, rows: &[Value]) -> ClockStep {
    c.observe(at(end), &raw(rows), at(end + 1), at(end + 2))
}

fn seeded() -> ShadowClock {
    let mut c = clock(200);
    assert_eq!(
        observe(&mut c, 300, &[row(0), row(300)]).status,
        ClockStatus::Bootstrap
    );
    c
}

#[test]
fn rejects_bad_trade_counts_prices_and_unverifiable_empty_bars() {
    let mut bad = vec![
        row(301),
        json!([300, "100", "101", "98", "99", "99", "2"]),
        json!([300, "100", "101", "98", "99", "99", "2", 2, 3]),
    ];
    for (column, value) in [
        (1, json!("0")),
        (2, json!("97")),
        (3, json!("-1")),
        (4, json!("102")),
        (5, json!("105")),
        (6, json!("-2")),
        (6, json!("0")),
        (7, json!(0)),
        (7, json!(-1)),
        (7, json!("1")),
        (7, json!(0.5)),
        (6, json!("0.00000000000000000000000000001")),
    ] {
        let mut invalid = row(300);
        invalid[column] = value;
        bad.push(invalid);
    }
    for column in [1, 2, 3, 4] {
        let mut invalid = empty(300);
        invalid[column] = json!("100");
        bad.push(invalid);
    }
    bad.push(json!([300, "101", "101", "101", "101", "0", "0", 0]));
    for invalid in bad {
        let step = observe(&mut seeded(), 600, &[row(0), invalid.clone(), row(600)]);
        assert!(step.candidate_at(at(602)).is_none(), "{invalid}");
        assert_eq!(step.contiguous, 0, "{invalid}");
        assert!(step.history.is_empty(), "{invalid}");
    }
    assert!(observe(&mut clock(100), 300, &[empty(0), row(300)])
        .history
        .is_empty());
}

#[test]
fn requires_exact_pair_interval_grid_committed_end_and_receipt() {
    for rows in [
        vec![row(0), row(300)],
        vec![row(0), row(300), row(301)],
        vec![row(0), row(300), row(900)],
        vec![row(0), row(300), row(600), row(900)],
        vec![row(300), row(300), row(600)],
        vec![row(300), row(0), row(600)],
        vec![row(0), row(300), json!(null)],
        vec![row(0), row(3600)],
    ] {
        let step = observe(&mut seeded(), 600, &rows);
        assert!(step.candidate_at(at(602)).is_none(), "{rows:?}");
        assert!(step.history.is_empty(), "{rows:?}");
    }
    let ok = raw(&[row(0), row(300), row(600)]);
    for malformed in [
        ok.replace("XXBTZGBP", "XETHZGBP"),
        ok.replace("XXBTZGBP", "XXBTZGBP\":[],\"XXBTZGBP"),
        ok.replace("[]", "[\"EGeneral:Invalid arguments\"]"),
    ] {
        let step = seeded().observe(at(600), &malformed, at(601), at(602));
        assert!(step.history.is_empty());
        assert!(step.candidate_at(at(602)).is_none());
    }
    for (target, received, processed) in [
        (at(600), at(600) - Duration::nanoseconds(1), at(602)),
        (at(600), at(602), at(601)),
        (at(600) + Duration::nanoseconds(1), at(601), at(602)),
    ] {
        let step = seeded().observe(target, &ok, received, processed);
        assert!(step.candidate_at(at(602)).is_none());
        assert!(step.history.is_empty());
    }
    let off_grid = observe(&mut clock(50), 301, &[row(1), row(301)]);
    assert!(off_grid.history.is_empty());
}

#[test]
fn refuses_a_fresh_candidate_one_nanosecond_after_the_original_deadline() {
    let close = at(600);
    let cutoff = close + Duration::seconds(DailyControlsConfig::default().stale_feed_halt_seconds);
    let later = cutoff + Duration::nanoseconds(1);
    let body = raw(&[row(0), row(300), row(600)]);
    let timely = seeded().observe(close, &body, close, cutoff);
    assert!(timely.candidate_at(cutoff).is_some());
    assert!(timely
        .candidate_at(cutoff - Duration::nanoseconds(1))
        .is_none());
    assert!(timely.candidate_at(later).is_none());
    for received in [close, later] {
        let late = seeded().observe(close, &body, received, later);
        assert_eq!(late.history.len(), 1);
        assert!(late.candidate_at(later).is_none());
    }
}

#[test]
fn hourly_clock_rejects_five_minute_responses() {
    let mut hourly = ShadowClock::new(Symbol::parse("BTC/GBP").unwrap(), H1, at(0)).unwrap();
    let step = observe(&mut hourly, 3600, &[row(0), row(300)]);
    assert!(step.history.is_empty());
}

#[test]
fn empty_extends_only_verified_depth_then_an_occupied_partial_batch_resumes() {
    let mut c = seeded();
    let silent = observe(&mut c, 600, &[row(0), empty(300), row(600)]);
    assert!(silent.candidate_at(at(602)).is_none());
    assert_eq!(silent.history.len(), 1);
    assert!(silent.history[0].volume.is_zero());
    assert_eq!((silent.contiguous, silent.occupied), (2, 0));
    let next = observe(&mut c, 900, &[row(600), row(900)]);
    assert!(next.candidate_at(at(902)).is_some());
    assert_eq!((next.contiguous, next.occupied), (3, 1));
    assert!(next.history.is_empty());
}

#[test]
fn missing_response_and_hole_force_history_only_recovery_in_order() {
    for bad in [
        vec![row(0), row(300)],
        vec![row(0), row(600), row(900)],
        vec![row(0), row(300), json!(null)],
    ] {
        let mut c = seeded();
        let missed = observe(&mut c, 600, &bad);
        assert!(missed.candidate_at(at(602)).is_none());
        assert_eq!(missed.contiguous, 0);
        let repair = observe(&mut c, 900, &[row(0), row(300), row(600), row(900)]);
        assert!(repair.candidate_at(at(902)).is_none());
        assert_eq!(
            repair
                .history
                .iter()
                .map(|r| r.close_time)
                .collect::<Vec<_>>(),
            [at(600), at(900)]
        );
        assert_eq!(repair.contiguous, 3);
        let next = observe(&mut c, 1200, &[row(900), row(1200)]);
        assert!(next.candidate_at(at(1202)).is_some());
    }
    let mut c = seeded();
    let gap = observe(&mut c, 900, &[row(600), row(900)]);
    assert!(gap.history.is_empty());
    assert_eq!(gap.contiguous, 0);
}

#[test]
fn overlap_conflict_never_becomes_a_candidate() {
    for (column, replacement) in [(4, json!("100")), (5, json!("100")), (7, json!(1))] {
        let mut c = seeded();
        let mut conflict = row(0);
        conflict[column] = replacement;
        let step = observe(&mut c, 600, &[conflict, row(300), row(600)]);
        assert!(step.candidate_at(at(602)).is_none());
        assert!(step.history.is_empty());
        assert_eq!(step.contiguous, 0);
    }
}

#[test]
fn duplicates_and_old_responses_cannot_rewind_or_publish_again() {
    let mut c = seeded();
    let body = raw(&[row(0), row(300), row(600)]);
    assert!(c
        .observe(at(600), &body, at(601), at(602))
        .candidate_at(at(602))
        .is_some());
    for replay in [
        c.observe(at(600), &body, at(603), at(604)),
        c.observe(at(300), &raw(&[row(0), row(300)]), at(605), at(606)),
    ] {
        assert!(replay.candidate_at(at(606)).is_none());
        assert!(replay.history.is_empty());
    }
    assert!(c
        .observe(at(600), &body, at(607), at(608))
        .candidate_at(at(608))
        .is_none());
    let next = observe(&mut c, 900, &[row(600), row(900)]);
    assert_eq!(next.contiguous, 3);
    assert!(next.candidate_at(at(902)).is_some());
}

#[test]
fn a_restart_halfway_through_a_bucket_cannot_replay_it() {
    let mut resumed = clock(450);
    let bootstrap = resumed.observe(at(300), &raw(&[row(0), row(300)]), at(451), at(452));
    assert_eq!(bootstrap.history.len(), 1);
    assert!(bootstrap.candidate_at(at(452)).is_none());
    let partial = observe(&mut resumed, 600, &[row(300), row(600)]);
    assert!(partial.candidate_at(at(602)).is_none());
    assert_eq!(partial.history.len(), 1);
    let full = observe(&mut resumed, 900, &[row(600), row(900)]);
    assert!(full.candidate_at(at(902)).is_some());
}

#[test]
fn a_failed_slot_is_never_reopened_by_a_correction() {
    let mut c = seeded();
    let _ = observe(&mut c, 600, &[row(0), row(300)]);
    let fixed = c.observe(
        at(600),
        &raw(&[row(0), row(300), row(600)]),
        at(603),
        at(604),
    );
    assert!(fixed.candidate_at(at(604)).is_none());
    assert!(fixed.history.is_empty());
}

#[test]
fn a_short_m5_observation_window_cannot_schedule_an_extra_hour() {
    // A run ending at 00:05 observes the midnight close on both clocks.
    let start = at(86_039) + Duration::nanoseconds(1);
    let schedule = |interval: ballast_engine::CandleInterval, n: u32| {
        let c = ShadowClock::new(Symbol::parse("BTC/GBP").unwrap(), interval, start).unwrap();
        c.scheduled_closes(n).collect::<Vec<_>>()
    };
    assert_eq!(
        schedule(M5, 3),
        [at(85800), at(86100), at(86400), at(86700)]
    );
    assert_eq!(schedule(H1, 3), [at(82800), at(86400)]);
    assert_eq!(schedule(H1, 1), [at(82800)]);
    assert_eq!(schedule(M5, 0), [at(85800)]);
}

#[test]
fn receipt_clock_reversal_is_not_an_eligible_close() {
    let mut c = seeded();
    let received = at(700);
    let invalid = c.observe(
        at(600),
        &raw(&[row(300), row(600)]),
        received,
        received - Duration::nanoseconds(1),
    );
    assert!(invalid.candidate_at(at(701)).is_none());
    let corrected = c.observe(at(600), &raw(&[row(300), row(600)]), received, at(701));
    assert!(corrected.candidate_at(at(701)).is_none());
}

#[test]
fn committed_data_with_the_wrong_symbol_or_interval_cannot_enter_a_clock() {
    let symbol = Symbol::parse("BTC/GBP").unwrap();
    assert!(ShadowClock::new(symbol, ballast_engine::CandleInterval::D1, at(0)).is_err());
    assert!(ShadowClock::new(Symbol::parse("UNKNOWN/ZZZ").unwrap(), M5, at(0)).is_err());
}

#[test]
fn rejects_nonstandard_decimal_fields_instead_of_rounding_or_normalizing() {
    for value in [
        "1_0",
        "1.0_",
        "+2",
        ".5",
        "2.",
        " 1.0",
        "0.00000000000000000000000000001",
    ] {
        let mut invalid = row(300);
        invalid[6] = json!(value);
        let step = observe(&mut seeded(), 600, &[row(0), invalid, row(600)]);
        assert_eq!(step.status, ClockStatus::Invalid, "{value}");
    }
}

#[test]
fn evidence_explains_availability_without_supplying_a_quote_or_signal() {
    let mut c = seeded();
    let end = at(600);
    let expiry = end + Duration::seconds(DailyControlsConfig::default().stale_feed_halt_seconds);
    let raw = raw(&[row(300), row(600)]);
    let step = c.observe(end, &raw, end, expiry + Duration::nanoseconds(1));
    assert_eq!(step.status, ClockStatus::Late);
    assert_eq!(step.sequence, 2);
    assert_eq!(step.target().unwrap().close_time, end);
    assert_eq!(step.target_trades, Some(2));
    assert_eq!(step.response_sha256.as_ref().unwrap().len(), 64);
    assert!(step.candidate_at(step.processed_utc).is_none());
    let evidence = serde_json::to_value(&step).unwrap();
    assert_eq!(evidence["received_in_time"], true);
    assert_eq!(evidence["processed_in_time"], false);
    for forbidden in ["candidate", "quote", "spread", "signal", "order", "history"] {
        assert!(evidence.get(forbidden).is_none());
    }
}

#[test]
fn delayed_websocket_candidate_does_not_reopen_rest_disposition() {
    use ballast_engine::{
        adapter::kraken::KrakenAdapter, strategy::CandleAggregator, MarketDataAdapter,
    };
    let adapter = KrakenAdapter::default();
    let frame = |begin| {
        json!({
            "channel":"ohlc","type":"update","data":[{
                "symbol":"BTC/GBP","interval":5,"interval_begin":at(begin).to_rfc3339(),
                "open":"100","high":"101","low":"98","close":"99","volume":"2"
            }]
        })
        .to_string()
    };
    assert!(adapter
        .parse_ws_message(&frame(300))
        .unwrap()
        .iter()
        .all(|ev| CandleAggregator::accept(ev).is_none()));
    let mut c = seeded();
    let timely = observe(&mut c, 600, &[row(0), row(300), row(600)]);
    let target = timely.candidate_at(at(602)).unwrap();
    let delayed = adapter.parse_ws_message(&frame(600)).unwrap();
    assert_eq!(
        delayed.iter().find_map(CandleAggregator::accept).as_ref(),
        Some(target)
    );
    let late = at(600)
        + Duration::seconds(DailyControlsConfig::default().stale_feed_halt_seconds)
        + Duration::nanoseconds(1);
    assert!(timely.candidate_at(late).is_none());
    let duplicate = c.observe(at(600), &raw(&[row(300), row(600)]), late, late);
    assert_eq!(duplicate.status, ClockStatus::Duplicate);
    assert!(duplicate.history.is_empty());
    assert!(duplicate.candidate_at(late).is_none());
}

#[test]
fn unverified_empty_prefix_cannot_hide_a_conflicting_previous_close() {
    let step = observe(&mut seeded(), 600, &[empty(0), row(300), row(600)]);
    assert_eq!(step.status, ClockStatus::Conflict);
    assert!(step.history.is_empty());
    assert!(step.candidate_at(at(602)).is_none());
}

#[test]
fn a_lone_uncommitted_row_is_never_a_source_even_if_the_client_clock_is_later() {
    let step = observe(&mut seeded(), 600, &[row(300)]);
    assert_eq!(step.status, ClockStatus::Missing);
    assert!(step.target().is_none());
    assert!(step.history.is_empty());
}

#[test]
fn historical_gap_recovery_does_not_renew_deadlines_or_invent_history() {
    let mut c = seeded();
    let missed = observe(&mut c, 900, &[row(600), row(900)]);
    assert_eq!(missed.status, ClockStatus::Gap);
    assert!(missed.target().is_none());
    let mut late = at(1200) + Duration::days(1);
    let recovery = c.observe(
        at(1200),
        &raw(&[row(300), empty(600), row(900), row(1200)]),
        late,
        late,
    );
    assert_eq!(recovery.status, ClockStatus::Recovered);
    assert!(!recovery.received_in_time);
    assert!(!recovery.processed_in_time);
    assert!(recovery.candidate_at(late).is_none());
    assert_eq!((recovery.contiguous, recovery.occupied), (4, 1));
    late += Duration::seconds(1);
    let next = c.observe(at(1500), &raw(&[row(1200), row(1500)]), late, late);
    assert_eq!(next.status, ClockStatus::Late);
    assert!(next.candidate_at(late).is_none());
}

#[test]
fn full_window_excludes_the_trailing_row_and_keeps_its_bound_while_advancing() {
    use ballast_engine::adapter::kraken::KRAKEN_MAX_OHLC_CANDLES;
    let bound = KRAKEN_MAX_OHLC_CANDLES as i64;
    let window: Vec<_> = (0..=bound + 1).map(|n| row(n * M5.seconds())).collect();
    let mut c = clock(0);
    let end = bound * M5.seconds();
    let boot = observe(&mut c, end, &window[..window.len() - 1]);
    assert_eq!(boot.contiguous, KRAKEN_MAX_OHLC_CANDLES);
    assert_eq!(boot.history.len(), KRAKEN_MAX_OHLC_CANDLES);
    let advanced = observe(&mut c, end + M5.seconds(), &window[1..]);
    assert_eq!(advanced.contiguous, KRAKEN_MAX_OHLC_CANDLES);
    assert!(advanced.history.is_empty());
    assert_eq!(advanced.target().unwrap().open_time, at(end));
    let excessive = observe(&mut clock(0), end + M5.seconds(), &window);
    assert_eq!(excessive.status, ClockStatus::Invalid);
    assert!(excessive.history.is_empty());
}

#[test]
fn a_partial_session_can_warm_up_only_from_a_whole_committed_replacement() {
    let resumed = || {
        let mut clock = clock(450);
        clock.observe(at(300), &raw(&[row(0), row(300)]), at(451), at(452));
        clock
    };
    for incomplete in [
        vec![row(0), row(300)],
        vec![row(450), row(600)],
        vec![row(300), row(750)],
    ] {
        let mut c = resumed();
        let step = observe(&mut c, 600, &incomplete);
        assert_eq!(step.contiguous, 0);
        assert!(step.history.is_empty());
        assert!(step.target().is_none());
        let recovered = observe(&mut c, 900, &[row(300), row(600), row(900)]);
        assert_eq!(recovered.status, ClockStatus::Recovered);
        assert!(recovered.candidate_at(at(902)).is_none());
    }
    let verified = observe(&mut resumed(), 600, &[row(300), row(600)]);
    assert_eq!(verified.status, ClockStatus::Partial);
    assert_eq!(verified.contiguous, 2);
    assert_eq!(verified.history[0].open_time, at(300));
    assert_eq!(verified.history[0].close_time, at(600));
    assert!(verified.candidate_at(at(602)).is_none());
}

#[test]
fn bad_processing_time_preserves_the_latest_known_receipt_across_slots() {
    let mut c = seeded();
    let broken = c.observe(at(600), &raw(&[row(300), row(600)]), at(930), at(610));
    assert_eq!(broken.status, ClockStatus::ClockError);
    let rewound = c.observe(
        at(900),
        &raw(&[row(300), row(600), row(900)]),
        at(920),
        at(921),
    );
    assert_eq!(rewound.status, ClockStatus::ClockError);
    assert!(rewound.history.is_empty());
}
