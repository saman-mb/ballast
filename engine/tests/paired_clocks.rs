//! Synthetic clock comparisons, no venue connection or ledger.
use ballast_engine::{
    backtest::paired::compare, config::load_fees_yaml, domain::UtcTimestamp,
    risk::DailyControlsConfig, Symbol,
};
use chrono::Duration;
use serde_json::{json, Value};
use std::path::Path;

fn base() -> UtcTimestamp {
    "2026-12-07T00:00:00Z".parse().unwrap()
}

fn push(stream: &mut String, seconds: i64, kind: &str, payload: Value) {
    let time = (base() + Duration::seconds(seconds))
        .timestamp_nanos_opt()
        .unwrap();
    stream.push_str(&format!("{time}\t{kind}\t{payload}\n"));
}

fn rest(stream: &mut String, seconds: i64, period: i64, close: i64, occupied: bool) {
    let end = base().timestamp() + close;
    let count = if close == 0 { 60 } else { 1 };
    let mut rows = Vec::new();
    for i in (1..=count).rev() {
        let ts = end - i * period;
        if occupied {
            rows.push(json!([ts, "100", "101", "99", "100", "100", "1", 1]));
        } else {
            rows.push(json!([ts, "100", "100", "100", "100", "0", "0", 0]));
        }
    }
    // This uncommitted row cannot be used, even for warming history.
    rows.push(json!([end, "999", "999", "999", "999", "999", "1", 1]));
    push(
        stream,
        seconds,
        "rest",
        json!({"symbol":"BTC/GBP","interval_seconds":period,"close_epoch":end,"response":{"error":[],"result":{"XXBTZGBP":rows,"last":end-period}}}),
    );
}

fn warm() -> String {
    let mut stream = String::new();
    rest(&mut stream, 1, 300, 0, true);
    rest(&mut stream, 2, 3600, 0, true);
    stream
}

fn book(stream: &mut String, received: i64, age: i64) {
    let checksum = crc32fast::hash(b"10001199991");
    push(
        stream,
        received,
        "book",
        json!({"channel":"book","type":"snapshot","data":[{
            "symbol":"BTC/GBP","asks":[{"price":"100.01","qty":"1"}],
            "bids":[{"price":"99.99","qty":"1"}],"checksum":checksum,
            "timestamp": (base()+Duration::seconds(received-age)).to_rfc3339()
        }]}),
    );
}

fn update(stream: &mut String, seconds: i64, open: i64) {
    push(
        stream,
        seconds,
        "ohlc",
        json!({"channel":"ohlc","type":"update","data":[{
            "symbol":"BTC/GBP","interval":5,"interval_begin": (base()+Duration::seconds(open)).to_rfc3339(),
            "open":"100","high":"101","low":"99","close":"100","volume":"1","trades":1
        }]}),
    );
}

fn run(stream: &str, delay_ms: u32) -> Result<Value, String> {
    let fees = load_fees_yaml(Path::new("../config/fees.example.yaml")).unwrap();
    let summary = compare(
        stream.as_bytes(),
        base() + Duration::seconds(4),
        base() + Duration::hours(2),
        &[Symbol::parse("BTC/GBP").unwrap()],
        delay_ms,
        &fees["kraken"],
    )?;
    Ok(serde_json::to_value(summary).unwrap())
}

fn row<'a>(summary: &'a Value, path: &str, seconds: i64, period: i64) -> &'a Value {
    let close = base().timestamp() + seconds;
    let rows: Vec<_> = summary["rows"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|r| {
            r["path"] == path && r["close_epoch"] == close && r["interval_seconds"] == period
        })
        .collect();
    assert_eq!(rows.len(), 1, "{path} {seconds} {period}");
    rows[0]
}

#[test]
fn independent_hour_can_be_ready_when_a_rolled_hour_has_no_inputs() {
    let mut stream = warm();
    rest(&mut stream, 301, 300, 300, true);
    rest(&mut stream, 601, 300, 600, false);
    rest(&mut stream, 3602, 3600, 3600, true);
    book(&mut stream, 7200, 1);
    rest(&mut stream, 7201, 3600, 7200, true);
    let s = run(&stream, 0).unwrap();
    assert_eq!(row(&s, "rest", 600, 300)["disposition"], "empty");
    let h = row(&s, "rest", 7200, 3600);
    assert_eq!(h["disposition"], "evaluated");
    assert_eq!(h["quote_age_ms"], 2000);
    assert_eq!(h["history_bars"], 60);
    assert!(h["outcome"].is_string());
    assert_eq!(row(&s, "rollup", 7200, 3600)["disposition"], "missing");
    assert!(s["rows"]
        .as_array()
        .unwrap()
        .iter()
        .all(|r| r["close_epoch"].as_i64().unwrap() > base().timestamp() + 300));
}

#[test]
fn same_inputs_match_then_a_late_rollover_cannot_issue_an_intent() {
    let mut stream = warm();
    update(&mut stream, 60, 0);
    update(&mut stream, 301, 300);
    rest(&mut stream, 302, 300, 300, true);
    book(&mut stream, 600, 0);
    update(&mut stream, 601, 600);
    rest(&mut stream, 601, 300, 600, true);
    book(&mut stream, 900, 0);
    rest(&mut stream, 902, 300, 900, true);
    let max_age = DailyControlsConfig::default().stale_feed_halt_seconds;
    update(&mut stream, 901 + max_age, 900);
    let s = run(&stream, 0).unwrap();
    let a = row(&s, "rollup", 600, 300);
    let b = row(&s, "rest", 600, 300);
    for key in [
        "outcome",
        "disposition",
        "quote_age_ms",
        "regime",
        "history_bars",
    ] {
        assert_eq!(a[key], b[key], "{key}");
    }
    assert_eq!(a["disposition"], "evaluated");
    assert_eq!(row(&s, "rollup", 900, 300)["disposition"], "late");
    assert_eq!(row(&s, "rest", 900, 300)["disposition"], "evaluated");
    let delayed = run(&stream, (max_age * 1000) as u32).unwrap();
    assert_eq!(row(&delayed, "rest", 600, 300)["disposition"], "late");
    assert!(row(&delayed, "rest", 600, 300)["outcome"].is_null());
    assert_eq!(row(&delayed, "rest", 600, 300)["history_bars"], 60);
    assert_eq!(row(&delayed, "rest", 900, 300)["history_reset"], false);
}

#[test]
fn a_missing_book_or_recovered_row_can_only_warm_history() {
    let mut stream = warm();
    rest(&mut stream, 302, 300, 300, true);
    rest(&mut stream, 602, 300, 600, true);
    book(&mut stream, 900, 0);
    push(&mut stream, 901, "book_reset", Value::Null);
    rest(&mut stream, 902, 300, 900, true);
    book(&mut stream, 1500, 0);
    rest(&mut stream, 1501, 300, 1500, true);
    let s = run(&stream, 0).unwrap();
    for seconds in [600, 900] {
        assert_eq!(row(&s, "rest", seconds, 300)["disposition"], "stale_book");
        assert!(row(&s, "rest", seconds, 300)["outcome"].is_null());
    }
    assert_eq!(row(&s, "rest", 1200, 300)["disposition"], "missing");
    assert_eq!(row(&s, "rest", 1500, 300)["disposition"], "gap");
}

#[test]
fn no_clock_can_rewrite_a_scored_slot_or_run_with_unproven_inputs() {
    let mut s = warm();
    rest(&mut s, 302, 300, 300, true);
    book(&mut s, 600, 0);
    rest(&mut s, 601, 300, 600, true);
    rest(&mut s, 602, 300, 600, true);
    assert!(run(&s, 0).is_err(), "duplicate slot");
    assert!(run("", 0).is_err(), "no bootstrap");
    let mut incomplete = warm();
    update(&mut incomplete, 1, 0);
    assert!(run(&incomplete, 0).is_err(), "time reversal");
    let mut forged = warm();
    push(
        &mut forged,
        600,
        "book",
        json!({"channel":"book","type":"snapshot","data":[{"symbol":"BTC/GBP","bids":[],"asks":[]}]}),
    );
    assert!(run(&forged, 0).is_err(), "missing checksum");
    let mut injected = warm();
    push(
        &mut injected,
        600,
        "ohlc",
        json!({"channel":"ohlc","type":"snapshot","data":[]}),
    );
    assert!(run(&injected, 0).is_err(), "snapshot as live update");
}

#[test]
fn future_books_cannot_mature_in_a_queue() {
    let mut stream = warm();
    rest(&mut stream, 301, 300, 300, true);
    book(&mut stream, 600, -3);
    rest(&mut stream, 601, 300, 600, true);
    assert!(run(&stream, 5000).is_err());
}

#[test]
fn a_resumed_cumulative_update_cannot_hide_a_mid_bar_disconnect() {
    let mut stream = warm();
    update(&mut stream, 60, 0);
    update(&mut stream, 301, 300);
    push(&mut stream, 460, "ohlc_reset", Value::Null);
    update(&mut stream, 520, 300);
    book(&mut stream, 600, 0);
    update(&mut stream, 601, 600);
    book(&mut stream, 900, 0);
    update(&mut stream, 901, 900);
    let s = run(&stream, 0).unwrap();
    let r = row(&s, "rollup", 600, 300);
    assert_eq!(r["disposition"], "interrupted");
    assert!(r["outcome"].is_null());
    assert_eq!(row(&s, "rollup", 900, 300)["history_reset"], true);
}

#[test]
fn publication_and_occupancy_are_distinct_from_eligibility() {
    let mut stream = warm();
    rest(&mut stream, 301, 300, 300, true);
    rest(&mut stream, 601, 300, 600, false);
    let max = DailyControlsConfig::default().stale_feed_halt_seconds;
    rest(&mut stream, 901 + max, 300, 900, true);
    let s = run(&stream, 0).unwrap();
    let empty = row(&s, "rest", 600, 300);
    assert_eq!(empty["occupied"], false);
    assert_eq!(empty["target_trades"], 0);
    assert_eq!(empty["received_in_time"], true);
    let late = row(&s, "rest", 900, 300);
    assert_eq!(late["target_trades"], 1);
    assert_eq!(late["occupied"], true);
    assert_eq!(late["received_in_time"], false);
    assert_eq!(late["processed_in_time"], false);
    assert_eq!(late["disposition"], "late");
    assert!(row(&s, "rollup", 900, 300)["occupied"].is_null());
}

#[test]
fn stale_spreads_cannot_poison_the_next_fresh_regime() {
    fn with_prior(wide: bool) -> Value {
        let mut s = warm();
        rest(&mut s, 301, 300, 300, true);
        if wide {
            push(
                &mut s,
                305,
                "book",
                json!({"channel":"book","type":"snapshot","data":[{
                    "symbol":"BTC/GBP","asks":[{"price":"150","qty":"1"}],"bids":[{"price":"50","qty":"1"}],
                    "checksum":crc32fast::hash(b"1501501"),"timestamp":(base()+Duration::seconds(305)).to_rfc3339()
                }]}),
            );
        }
        rest(&mut s, 601, 300, 600, true);
        book(&mut s, 900, 0);
        rest(&mut s, 901, 300, 900, true);
        row(&run(&s, 0).unwrap(), "rest", 900, 300).clone()
    }
    assert_eq!(with_prior(true), with_prior(false));
}

#[test]
fn captures_can_preserve_prints_without_turning_them_into_execution_assumptions() {
    let mut s = warm();
    book(&mut s, 300, 0);
    rest(&mut s, 301, 300, 300, true);
    let mut prints = s.clone();
    push(
        &mut prints,
        350,
        "trade",
        json!({"channel":"trade","type":"update","data":[
        {"symbol":"BTC/GBP","trade_id":17,"price":"100","qty":"1","side":"sell",
        "timestamp":(base()+Duration::seconds(350)).to_rfc3339()}]}),
    );
    for stream in [&mut s, &mut prints] {
        book(stream, 600, 0);
        rest(stream, 601, 300, 600, true);
    }
    let reference = run(&s, 0).unwrap();
    let with_trade = run(&prints, 0).unwrap();
    assert_eq!(reference["rows"], with_trade["rows"]);
    assert_eq!(with_trade["trade_frames"], 1);
    assert_eq!(
        with_trade["first_receipt_ns"],
        (base() + Duration::seconds(1))
            .timestamp_nanos_opt()
            .unwrap()
    );
    assert_eq!(
        with_trade["last_receipt_ns"],
        (base() + Duration::seconds(601))
            .timestamp_nanos_opt()
            .unwrap()
    );
    push(
        &mut prints,
        602,
        "trade",
        json!({"channel":"book","type":"snapshot"}),
    );
    assert!(run(&prints, 0).is_err());
}

#[test]
fn schedule_must_include_a_whole_bar() {
    let fees = load_fees_yaml(Path::new("../config/fees.example.yaml")).unwrap();
    assert!(compare(
        warm().as_bytes(),
        base() + Duration::seconds(4),
        base() + Duration::seconds(300),
        &[Symbol::parse("BTC/GBP").unwrap()],
        0,
        &fees["kraken"]
    )
    .is_err());
}

#[test]
fn verified_recovery_is_history_and_leaves_the_original_gap_visible() {
    let mut stream = warm();
    rest(&mut stream, 302, 300, 300, true);
    let end = base().timestamp() + 900;
    book(&mut stream, 900, 0);
    let rows = vec![
        json!([end - 600, "100", "101", "99", "100", "100", "2", 2]),
        json!([end - 300, "100", "101", "99", "100", "100", "1", 1]),
        json!([end, "900", "900", "900", "900", "900", "1", 1]),
    ];
    push(
        &mut stream,
        901,
        "rest",
        json!({"symbol":"BTC/GBP","interval_seconds":300,"close_epoch":end,"response":{"error":[],"result":{"XXBTZGBP":rows,"last":end-300}}}),
    );
    book(&mut stream, 1200, 0);
    rest(&mut stream, 1201, 300, 1200, true);
    let s = run(&stream, 0).unwrap();
    assert_eq!(row(&s, "rest", 600, 300)["disposition"], "missing");
    assert_eq!(row(&s, "rest", 900, 300)["disposition"], "recovered");
    assert!(row(&s, "rest", 900, 300)["outcome"].is_null());
    assert_eq!(row(&s, "rest", 1200, 300)["disposition"], "evaluated");
}

#[test]
fn excluded_partial_hour_cannot_cost_rollup_the_next_hourly_proposal() {
    // Share a rising hourly history, then two hours of perfectly matched M5s.
    // At 00:00:04 cutover, 01:00 is a full M5 close but a partial H1 close.
    fn matched(wide_at_0100: bool) -> Value {
        let mut s = String::new();
        let start = base().timestamp();
        for period in [300, 3600] {
            let mut rows = Vec::new();
            for i in (0..=60).rev() {
                let px = (98 - (i * period + 3599) / 3600).to_string();
                let n = period / 300;
                rows.push(json!([
                    start - i * period,
                    px,
                    px,
                    px,
                    px,
                    px,
                    n.to_string(),
                    n
                ]));
            }
            push(
                &mut s,
                1,
                "rest",
                json!({
                    "symbol":"BTC/GBP","interval_seconds":period,"close_epoch":start,
                    "response":{"error":[],"result":{"XXBTZGBP":rows,"last":start-period}}
                }),
            );
        }
        for open in (0..=7200).step_by(300) {
            if open == 3600 && wide_at_0100 {
                push(
                    &mut s,
                    open,
                    "book",
                    json!({"channel":"book","type":"snapshot","data":[{
                        "symbol":"BTC/GBP","asks":[{"price":"101","qty":"1"}],"bids":[{"price":"97","qty":"1"}],
                        "checksum":crc32fast::hash(b"1011971"),"timestamp":(base()+Duration::seconds(open)).to_rfc3339()
                    }]}),
                );
            } else if open > 0 {
                book(&mut s, open, 0);
            }
            let px = if open >= 3600 { "100" } else { "99" };
            push(
                &mut s,
                open + 5,
                "ohlc",
                json!({"channel":"ohlc","type":"update","data":[{
                    "symbol":"BTC/GBP","interval":5,"interval_begin": (base()+Duration::seconds(open)).to_rfc3339(),
                    "open":px,"high":px,"low":px,"close":px,"volume":"1","trades":1
                }]}),
            );
            let prev = if open > 3600 { "100" } else { "99" };
            for period in [300, 3600] {
                if open == 0 || open % period != 0 {
                    continue;
                }
                let end = start + open;
                let n = period / 300;
                let rows = [
                    json!([end - period, prev, prev, prev, prev, prev, n.to_string(), n]),
                    json!([end, px, px, px, px, px, "1", 1]),
                ];
                push(
                    &mut s,
                    open + 5,
                    "rest",
                    json!({
                        "symbol":"BTC/GBP","interval_seconds":period,"close_epoch":end,
                        "response":{"error":[],"result":{"XXBTZGBP":rows,"last":end-period}}
                    }),
                );
            }
        }
        run(&s, 0).unwrap()
    }
    for wide in [false, true] {
        let s = matched(wide);
        let a = row(&s, "rollup", 7200, 3600);
        let b = row(&s, "rest", 7200, 3600);
        assert_eq!(b["outcome"], "cost_survivor");
        assert_eq!(a["outcome"], b["outcome"], "wide partial hour = {wide}");
        assert_eq!(a["regime"], b["regime"]);
        assert_eq!(a["quote_age_ms"], b["quote_age_ms"]);
        if wide {
            for path in ["rollup", "rest"] {
                assert_eq!(row(&s, path, 3600, 300)["regime"], "illiquid");
            }
        }
    }
}

#[test]
fn a_reconnect_snapshot_cannot_regress_behind_a_known_exchange_update() {
    fn tape(with_reset: bool) -> String {
        let mut s = warm();
        rest(&mut s, 301, 300, 300, true);
        push(
            &mut s,
            595,
            "book",
            json!({"channel":"book","type":"snapshot","data":[{
                "symbol":"BTC/GBP","asks":[{"price":"101","qty":"1"}],"bids":[{"price":"97","qty":"1"}],
                "checksum":crc32fast::hash(b"1011971"),"timestamp":(base()+Duration::seconds(595)).to_rfc3339()
            }]}),
        );
        if with_reset {
            push(&mut s, 596, "book_reset", Value::Null);
            push(&mut s, 599, "book_reset", Value::Null);
        }
        // Arrives after reconnect but superseded by the wide update above.
        book(&mut s, 600, 10);
        rest(&mut s, 601, 300, 600, true);
        s
    }
    assert!(run(&tape(false), 0).is_err());
    assert!(run(&tape(true), 0)
        .unwrap_err()
        .contains("timestamp moved backwards"));
}

#[test]
fn uniform_delay_must_preserve_order_across_a_near_boundary_bootstrap() {
    let mut s = String::new();
    rest(&mut s, 298, 3600, 0, true);
    rest(&mut s, 299, 300, 0, true);
    rest(&mut s, 302, 300, 300, true);
    book(&mut s, 600, 0);
    let end = base().timestamp() + 600;
    let rows = vec![
        json!([end - 600, "100", "101", "99", "100", "100", "1", 1]),
        json!([end - 300, "100", "101", "99", "100", "100", "1", 1]),
        json!([end, "100", "101", "99", "100", "100", "1", 1]),
    ];
    push(
        &mut s,
        602,
        "rest",
        json!({
            "symbol":"BTC/GBP","interval_seconds":300,"close_epoch":end,
            "response":{"error":[],"result":{"XXBTZGBP":rows,"last":end-300}}
        }),
    );
    let fees = load_fees_yaml(Path::new("../config/fees.example.yaml")).unwrap();
    for delay_ms in [0, 5000] {
        let report = compare(
            s.as_bytes(),
            base() + Duration::seconds(299),
            base() + Duration::seconds(600),
            &[Symbol::parse("BTC/GBP").unwrap()],
            delay_ms,
            &fees["kraken"],
        )
        .unwrap();
        let report = serde_json::to_value(report).unwrap();
        let r = row(&report, "rest", 600, 300);
        assert_eq!(r["received_in_time"], true);
        assert_eq!(r["processed_in_time"], true);
        assert_eq!(r["disposition"], "evaluated", "{delay_ms}ms delay");
    }
}

#[test]
fn quote_requires_a_later_verified_update() {
    let mut stream = warm();
    update(&mut stream, 60, 0);
    update(&mut stream, 301, 300);
    rest(&mut stream, 302, 300, 300, true);
    book(&mut stream, 598, 0);
    book(&mut stream, 600, -3);
    update(&mut stream, 601, 600);
    rest(&mut stream, 601, 300, 600, true);
    book(&mut stream, 900, 0);
    update(&mut stream, 901, 900);
    rest(&mut stream, 902, 300, 900, true);
    use ballast_engine::backtest::paired::{compare_with_book_policy, FutureBooks};
    let fees = load_fees_yaml(Path::new("../config/fees.example.yaml")).unwrap();
    for delay in [0, 5000] {
        assert!(run(&stream, delay).is_err());
        let report = compare_with_book_policy(
            stream.as_bytes(),
            base() + Duration::seconds(4),
            base() + Duration::hours(2),
            &[Symbol::parse("BTC/GBP").unwrap()],
            delay,
            &fees["kraken"],
            FutureBooks::Withhold,
        )
        .unwrap();
        let s = serde_json::to_value(report).unwrap();
        assert_eq!(s["future_books"], "withhold");
        assert_eq!(s["withheld_book_events"], 1);
        for arm in ["rest", "rollup"] {
            let withheld = row(&s, arm, 600, 300);
            assert_eq!(withheld["disposition"], "stale_book");
            assert!(withheld["outcome"].is_null());
            assert!(withheld["quote_age_ms"].is_null());
            assert_eq!(row(&s, arm, 900, 300)["disposition"], "evaluated");
        }
    }
}

#[test]
fn a_verified_update_cannot_hide_a_delta_without_a_snapshot() {
    use ballast_engine::backtest::paired::{compare_with_book_policy, FutureBooks};
    let mut stream = warm();
    book(&mut stream, 600, 0);
    let at = (base() + Duration::seconds(601)).to_rfc3339();
    let checksum = crc32fast::hash(b"10001199991");
    push(
        &mut stream,
        601,
        "book",
        json!({"channel":"book","type":"update","data":[
            {"symbol":"BTC/GBP","bids":[{"price":"99.99","qty":"1"}],"asks":[],"timestamp":at,"checksum":checksum},
            {"symbol":"ETH/GBP","bids":[{"price":"99.99","qty":"1"}],"asks":[],"timestamp":at,"checksum":checksum}
        ]}),
    );
    let fees = load_fees_yaml(Path::new("../config/fees.example.yaml")).unwrap();
    for policy in [FutureBooks::Reject, FutureBooks::Withhold] {
        let error = compare_with_book_policy(
            stream.as_bytes(),
            base() + Duration::seconds(4),
            base() + Duration::hours(2),
            &[Symbol::parse("BTC/GBP").unwrap()],
            0,
            &fees["kraken"],
            policy,
        )
        .unwrap_err();
        assert!(error.contains("incomplete or unverified book"), "{error}");
    }
}
