use ballast_engine::fx::GbpFxRates;
use ballast_engine::regime::Regime;
use ballast_engine::strategy::library::build_strategy;
use ballast_engine::strategy::{ClosedCandle, NoIntent};
use ballast_engine::{CandleInterval, Symbol};
use chrono::{Duration, TimeZone, Utc};
use rust_decimal::Decimal;

fn bar(interval: CandleInterval, n: i64) -> ClosedCandle {
    let step = Duration::seconds(interval.seconds());
    let open_time = Utc.with_ymd_and_hms(2026, 12, 7, 0, 0, 0).unwrap() + step * n as i32;
    let p = Decimal::from(100);
    ClosedCandle {
        symbol: Symbol::parse("BTC/GBP").unwrap(),
        interval,
        open_time,
        close_time: open_time + step,
        open: p,
        high: p + Decimal::ONE,
        low: p - Decimal::ONE,
        close: p,
        volume: Decimal::ONE,
    }
}

#[test]
fn entry_reasons_come_from_the_strategy_without_changing_its_intents() {
    use CandleInterval::{H1, M5};
    for (id, expected, other, regime) in [
        ("trend_breakout", H1, M5, Regime::Trend),
        ("range_mean_reversion", M5, H1, Regime::Range),
        ("ema_momentum", M5, H1, Regime::Trend),
        ("volatility_squeeze", M5, H1, Regime::Range),
    ] {
        let mut explain = build_strategy(id, GbpFxRates::new()).unwrap();
        let mut control = build_strategy(id, GbpFxRates::new()).unwrap();
        let cash = Decimal::from(1_000);
        let flat = Decimal::ZERO;
        assert_eq!(
            explain.evaluate_close(&bar(other, 0), regime, flat, cash),
            Err(NoIntent::OtherInterval)
        );
        let mut last = None;
        for i in 0..60 {
            let candle = bar(expected, i);
            let outcome = explain.evaluate_close(&candle, regime, flat, cash);
            assert_eq!(
                control.on_closed_candle(&candle, regime, flat, cash),
                outcome.clone().ok()
            );
            if i == 0 {
                assert_eq!(outcome, Err(NoIntent::WarmingUp), "{id}");
            }
            last = Some(outcome);
        }
        assert_eq!(last.unwrap(), Err(NoIntent::NoSetup), "{id}");
        assert_eq!(
            explain.evaluate_close(&bar(expected, 60), Regime::Stale, flat, cash),
            Err(NoIntent::RegimeExcluded),
            "{id}"
        );
        explain.reset_history(&bar(expected, 0).symbol, expected);
        assert_eq!(
            explain.evaluate_close(&bar(expected, 61), regime, flat, cash),
            Err(NoIntent::WarmingUp),
            "{id}"
        );
    }
}

#[test]
fn pending_and_paused_are_distinct_from_a_quiet_market() {
    let cash = Decimal::from(1000);
    let flat = Decimal::ZERO;
    let mut paused = build_strategy("paused", GbpFxRates::new()).unwrap();
    let mut active = build_strategy("ema_momentum", GbpFxRates::new()).unwrap();
    let mut proposed = false;
    for i in 0..60 {
        let mut candle = bar(CandleInterval::M5, i);
        candle.close += Decimal::from(i % 2);
        assert_eq!(
            paused.evaluate_close(&candle, Regime::Trend, flat, cash),
            Err(NoIntent::Paused)
        );
        let result = active.evaluate_close(&candle, Regime::Trend, flat, cash);
        if proposed {
            assert_eq!(result, Err(NoIntent::PendingEntry));
            return;
        }
        proposed = result.is_ok();
    }
    panic!("fixture must exercise a proposal and its pending state");
}

#[test]
fn v8_read_only_stays_unchanged_and_migrates_only_when_opened_for_writing() {
    use ballast_engine::PaperLedger;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("old.db");
    {
        let c = rusqlite::Connection::open(&path).unwrap();
        c.execute_batch(include_str!("../../db/schema.sql"))
            .unwrap();
        c.execute_batch(
            "DROP TABLE IF EXISTS decision_evaluations;
        DROP TABLE IF EXISTS decision_closes;
        DROP TABLE IF EXISTS decision_sessions;
        PRAGMA user_version=8;",
        )
        .unwrap();
    }
    let old = std::fs::read(&path).unwrap();
    assert_eq!(
        PaperLedger::open_read_only(&path)
            .unwrap()
            .schema_version()
            .unwrap(),
        8
    );
    assert_eq!(old, std::fs::read(&path).unwrap());
    for _ in 0..2 {
        let ledger = PaperLedger::open(&path).unwrap();
        assert_eq!(ledger.schema_version().unwrap(), 9);
        assert!(ledger.latest_kill_switch().unwrap().is_engaged());
        let c = rusqlite::Connection::open_with_flags(
            &path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap();
        for table in [
            "decision_sessions",
            "decision_closes",
            "decision_evaluations",
        ] {
            let n: i64 = c
                .query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get(0))
                .unwrap();
            assert_eq!(n, 0);
        }
    }
}

fn report(db: &std::path::Path) -> serde_json::Value {
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_ballast-engine"))
        .arg("decision-report")
        .arg("--db")
        .arg(db)
        .args([
            "--from",
            "2026-12-07T00:00:00Z",
            "--until",
            "2026-12-07T02:00:00Z",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).unwrap()
}

#[test]
fn old_ledgers_explain_the_cost_refusal_without_claiming_strategy_coverage() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("old.db");
    {
        let c = rusqlite::Connection::open(&path).unwrap();
        c.execute_batch(include_str!("../../db/schema.sql"))
            .unwrap();
        c.execute_batch("INSERT INTO signals VALUES ('old','2026-12-07T00:13:00Z','strategy','paper','BTC/GBP','BTC','GBP','buy','enter','0.8','intraday','example','{}');
            INSERT INTO risk_rejections VALUES ('r','old','2026-12-07T00:13:00Z','risk_or_kill_switch','expected move does not clear cost gate',NULL);").unwrap();
    }
    let before = std::fs::read(&path).unwrap();
    let v = report(&path);
    assert_eq!(v["ledger_all_time"]["entry_signals"], 1);
    assert_eq!(v["ledger_all_time"]["cost_refused"], 1);
    assert_eq!(v["ledger_all_time"]["orders"], 0);
    assert_eq!(v["ledger_all_time"]["fills"], 0);
    assert_eq!(v["decision_history_available"], false);
    assert_eq!(v["intervals"], serde_json::json!([]));
    assert_eq!(before, std::fs::read(path).unwrap());
}

#[test]
fn every_scheduled_close_is_visible_even_if_a_strategy_never_warmed() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("new.db");
    drop(ballast_engine::PaperLedger::open(&path).unwrap());
    {
        let c = rusqlite::Connection::open(&path).unwrap();
        let schedule = serde_json::json!({"symbols":["BTC/GBP"],"interval_seconds":[300,3600]});
        for s in ["s1", "s2"] {
            c.execute(
                "INSERT INTO decision_sessions(session_id,started_at_utc,stopped_at_utc,venue,manifest) VALUES (?, '2026-12-07T00:00:00Z', NULL,'kraken',?)",
                rusqlite::params![s, schedule.to_string()],
            )
            .unwrap();
        }
        c.execute_batch("INSERT INTO decision_closes (close_id,session_id,venue,symbol,interval_seconds,close_epoch,received_at_utc,disposition,history_bars,history_reset,quote_fresh)
          VALUES(1,'s1','kraken','BTC/GBP',300,unixepoch('2026-12-07 00:05'),'2026-12-07T00:05:06Z','evaluated',1,1,1),
                (2,'s2','kraken','BTC/GBP',300,unixepoch('2026-12-07 00:10'),'2026-12-07T00:13:00Z','late',NULL,NULL,NULL),
                (3,'s1','kraken','BTC/GBP',300,unixepoch('2026-12-07 00:00'),'2026-12-07T00:00:03Z','evaluated',2,0,1),
                (4,'s2','kraken','BTC/GBP',300,unixepoch('2026-12-07 02:00'),'2026-12-07T02:00:03Z','evaluated',3,0,0);
            INSERT INTO decision_evaluations VALUES (1,'strategy_a','range_mean_reversion','warming_up',NULL,NULL,NULL),(4,'strategy_a','range_mean_reversion','entry','missing',20,180);").unwrap();
    }
    let v = report(&path);
    let m = &v["intervals"][0];
    assert_eq!(m["scheduled"], 24);
    assert_eq!(m["missing"], 21);
    assert_eq!(m["first_missing_close_utc"], "2026-12-07T00:15:00Z");
    assert_eq!(
        m["longest_missing_run"],
        serde_json::json!({
            "first_close_utc": "2026-12-07T00:15:00Z",
            "last_close_utc": "2026-12-07T01:55:00Z",
            "slots": 21
        })
    );
    assert_eq!(m["dispositions"]["late"], 1);
    assert_eq!(m["dispositions"]["evaluated"], 2);
    assert_eq!(m["history_resets"], 1);
    assert_eq!(m["stale_quotes"], 1);
    assert_eq!(v["intervals"][1]["missing"], 2);
    assert_eq!(
        v["intervals"][1]["longest_missing_run"],
        serde_json::json!({
            "first_close_utc": "2026-12-07T01:00:00Z",
            "last_close_utc": "2026-12-07T02:00:00Z",
            "slots": 2
        })
    );
    assert_eq!(v["strategies"][0]["outcomes"]["warming_up"], 1);
    assert_eq!(v["strategies"][0]["outcomes"]["unreconciled"], 1);
    let bad = std::process::Command::new(env!("CARGO_BIN_EXE_ballast-engine"))
        .arg("decision-report")
        .arg("--db")
        .arg(&path)
        .args([
            "--until",
            "2026-12-07T00:00:00Z",
            "--from",
            "2026-12-07T02:00:00Z",
        ])
        .output()
        .unwrap();
    assert!(!bad.status.success());
}

#[test]
fn reports_use_the_historical_schedule_and_the_last_actual_evaluation() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("schedule.db");
    drop(ballast_engine::PaperLedger::open(&path).unwrap());
    let c = rusqlite::Connection::open(&path).unwrap();
    let schedule = serde_json::json!({"symbols":["BTC/GBP"],"interval_seconds":[300],
        "unrelated":"must-not-leak","controls":{"strategy_a":"trend_breakout","strategy_b":"range_mean_reversion"}});
    c.execute(
        "INSERT INTO decision_sessions(session_id, started_at_utc, venue,manifest)
      VALUES ('later','2026-12-12T00:00:00Z','kraken',?)",
        [schedule.to_string()],
    )
    .unwrap();
    assert_eq!(report(&path)["decision_history_available"], false);
    c.execute(
        "INSERT INTO decision_sessions(session_id,started_at_utc,stopped_at_utc,venue,manifest)
      VALUES ('now','2026-12-07T00:00:00Z','2026-12-07T00:12:00Z','kraken',?)",
        [schedule.to_string()],
    )
    .unwrap();
    c.execute_batch("UPDATE decision_sessions SET manifest=json_set(manifest,'$.symbols',json_array('ETH/GBP')) WHERE session_id='later';
      INSERT INTO decision_closes (close_id,session_id,venue,symbol,interval_seconds,close_epoch,received_at_utc,evaluated_at_utc,disposition,history_bars)
      VALUES (1,'now','kraken','BTC/GBP',300,unixepoch('2026-12-07 00:05'),'2026-12-07T00:05:01.125Z','2026-12-07T00:05:03.375Z','evaluated',31),
             (2,'now','kraken','BTC/GBP',300,unixepoch('2026-12-07 00:10'),'2026-12-07T00:11:01Z',NULL,'late',NULL);
      INSERT INTO decision_evaluations VALUES (1,'strategy_a','trend_breakout','other_interval',NULL,NULL,NULL);").unwrap();
    let v = report(&path);
    assert_eq!(v["sessions"].as_array().unwrap().len(), 1);
    assert_eq!(v["intervals"].as_array().unwrap().len(), 1);
    let m = &v["intervals"][0];
    assert_eq!(m["last_history_bars"], 31);
    assert!(v["sessions"][0]["manifest"].get("unrelated").is_none());
    assert_eq!(m["last_evaluated_close_utc"], "2026-12-07T00:05:00Z");
    assert_eq!(m["last_evaluated_at_utc"], "2026-12-07T00:05:03.375Z");
    assert!(m["last_queue_ms"].is_null());
    assert_eq!(m["last_publication_ms"], 61000);
    c.execute_batch(
        "UPDATE decision_closes SET processed_at_utc='2026-12-07T00:11:02.750Z' WHERE close_id=2",
    )
    .unwrap();
    let timing = report(&path);
    assert_eq!(timing["intervals"][0]["last_queue_ms"], 1750);
    assert_eq!(
        timing["intervals"][0]["last_processed_at_utc"],
        "2026-12-07T00:11:02.750Z"
    );
    assert_eq!(m["scheduled"], 24);
    assert_eq!(m["missing_control_evaluations"], 1);
    c.execute_batch(
        "UPDATE decision_sessions SET started_at_utc='2026-12-07T00:02:30Z' WHERE session_id='now'",
    )
    .unwrap();
    let unknown = report(&path);
    assert!(unknown["intervals"][0]["scheduled"].is_null());
    assert!(unknown["intervals"][0]["first_missing_close_utc"].is_null());
    assert!(unknown["intervals"][0]["longest_missing_run"].is_null());
}

#[test]
fn decision_review_distinguishes_priced_checks_and_real_proposals() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("new.db");
    drop(ballast_engine::PaperLedger::open(&path).unwrap());
    let c = rusqlite::Connection::open(&path).unwrap();
    let schedule = serde_json::json!({"symbols":["BTC/GBP"],"interval_seconds":[300]});
    c.execute(
        "INSERT INTO decision_sessions(session_id,started_at_utc,venue,manifest) VALUES ('s','2026-12-07T00:00:00Z','kraken',?)",
        [schedule.to_string()],
    ).unwrap();
    for (minute, outcome, fresh, signal) in [
        (5, "warming_up", Some(true), None),
        (10, "no_setup", Some(true), None),
        (15, "regime_excluded", Some(true), None),
        (20, "entry", Some(true), Some("e")),
        (25, "no_setup", Some(false), None),
        (30, "entry", Some(false), Some("lost")),
        (35, "entry", None, Some("unknown")),
        (40, "exit", Some(true), Some("x")),
        (45, "other_interval", Some(true), None),
        (50, "pending_entry", Some(true), None),
        (56, "entry", Some(true), Some("off-grid")),
    ] {
        c.execute(
            "INSERT INTO decision_closes(close_id,session_id,venue,symbol,interval_seconds,close_epoch,received_at_utc,disposition,quote_fresh)
            VALUES (?1,'s','kraken','BTC/GBP',300,unixepoch('2026-12-07')+?1*60,?2,'evaluated',?3)",
            rusqlite::params![minute,format!("2026-12-07T00:{minute:02}:01Z"), fresh],
        ).unwrap();
        c.execute(
            "INSERT INTO decision_evaluations VALUES (?,'strategy_a','range_mean_reversion',?,?,NULL,NULL)",
            rusqlite::params![minute, outcome, signal],
        ).unwrap();
    }
    c.execute_batch("INSERT INTO signals VALUES ('e','2026-12-07T00:20:01Z','strategy','paper','BTC/GBP','BTC','GBP','buy','enter','0.8','intraday','fixture','{}');
        INSERT INTO risk_rejections VALUES ('r','e','2026-12-07T00:20:01Z','cost_gate','expected move does not clear cost gate',NULL);").unwrap();
    let v = report(&path);
    assert_eq!(v["intervals"][0]["off_grid"], 1);
    assert_eq!(
        v["intervals"][0]["longest_missing_run"],
        serde_json::json!({
            "first_close_utc": "2026-12-07T00:55:00Z",
            "last_close_utc": "2026-12-07T02:00:00Z",
            "slots": 14
        })
    );
    assert_eq!(v["intervals"][0]["stale_quotes"], 2);
    let path = &v["strategies"][0]["entry_checks"];
    assert_eq!(path["with_fresh_quote"], 3);
    assert_eq!(path["proposals"], 3);
    assert_eq!(path["priced_proposals"], 1);
    assert_eq!(path["cost_refusals"], 1);
    assert_eq!(path["unreconciled"], 2);
    assert_eq!(path["ordered"], 0);
    assert_eq!(path["filled"], 0);
}

#[test]
fn distinguish_the_first_missing_close_from_the_longest_interruption() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("interruptions.db");
    drop(ballast_engine::PaperLedger::open(&path).unwrap());
    let c = rusqlite::Connection::open(&path).unwrap();
    c.execute_batch(r#"
        INSERT INTO decision_sessions(session_id,started_at_utc,venue,manifest)
        VALUES ('s','2026-12-07T00:00:00Z','kraken','{"symbols":["BTC/GBP"],"interval_seconds":[600]}');
        WITH RECURSIVE slots(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM slots WHERE n<12)
        INSERT INTO decision_closes(session_id,venue,symbol,interval_seconds,close_epoch,received_at_utc,disposition)
        SELECT 's','kraken','BTC/GBP',600,unixepoch('2026-12-07')+n*600,
               strftime('%Y-%m-%dT%H:%M:%SZ','2026-12-07','+'||(n*10)||' minutes'),'recovered' FROM slots;
    "#).unwrap();
    let full = report(&path);
    let interval = &full["intervals"][0];
    assert_eq!(interval["missing"], 0);
    assert!(interval["longest_missing_run"].is_null());
    assert!(interval["first_missing_close_utc"].is_null());

    // The first two-slot interruption wins a tie with the trailing gap.
    c.execute_batch("DELETE FROM decision_closes WHERE close_id IN (1, 4, 5, 11, 12)")
        .unwrap();
    let partial = report(&path);
    let interval = &partial["intervals"][0];
    assert_eq!(interval["missing"], 5);
    assert_eq!(interval["first_missing_close_utc"], "2026-12-07T00:10:00Z");
    assert_eq!(
        interval["longest_missing_run"],
        serde_json::json!({
            "slots": 2,
            "first_close_utc": "2026-12-07T00:40:00Z",
            "last_close_utc": "2026-12-07T00:50:00Z"
        })
    );
}
