#![forbid(unsafe_code)]

use ballast_engine::report::DailyDayInput;
use ballast_engine::PaperLedger;
use chrono::{Duration, NaiveDate};
use rusqlite::Connection;
use rust_decimal::Decimal;
use std::process::Command;
use tempfile::tempdir;

fn monday() -> NaiveDate {
    NaiveDate::from_ymd_opt(2025, 1, 6).unwrap()
}

fn day(offset: i64) -> DailyDayInput {
    DailyDayInput {
        utc_date: monday() + Duration::days(offset),
        realized_pnl_gbp: Decimal::new(5, 0),
        unrealized_pnl_gbp: Decimal::ZERO,
        gross_edge_gbp: Decimal::new(8, 0),
        fees_gbp: Decimal::new(2, 0),
        slippage_gbp: Decimal::ONE,
        trade_count: 1,
        win_count: 1,
        max_intraday_drawdown_bps: 20,
        cost_gate_rejections: 0,
        stale_feed_seconds: 0,
        uptime_seconds: 86_400,
        halt_events: 0,
        profit_lock_events: 0,
        regime_seconds: Default::default(),
        estimated_api_cost_gbp: Decimal::ONE,
    }
}

#[test]
fn persisted_net_uses_equity_change_without_subtracting_embedded_costs_again() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("test.sqlite");
    let ledger = PaperLedger::open(&path).unwrap();
    ledger
        .upsert_daily_stats("control", &day(0), 100.into(), 105.into(), 106.into())
        .unwrap();
    let net: String = Connection::open(&path)
        .unwrap()
        .query_row("SELECT net_pnl_gbp FROM daily_stats", [], |r| r.get(0))
        .unwrap();
    assert_eq!(net, "5");
    let row = ledger
        .load_daily_stats("control", 1)
        .unwrap()
        .pop()
        .unwrap();
    assert_eq!(row.net_pnl_after_fees_gbp(), Decimal::from(5));
    assert_eq!(row.net_pnl_after_api_cost_gbp(), Decimal::from(4));
}

#[test]
fn latest_n_days_are_loaded_in_chronological_order() {
    let ledger = PaperLedger::open_in_memory().unwrap();
    for i in 0..40 {
        ledger
            .upsert_daily_stats("control", &day(i), 100.into(), 105.into(), 106.into())
            .unwrap();
    }
    let history = ledger.load_daily_stats("control", 2).unwrap();
    assert_eq!(history.len(), 2);
    assert_eq!(history[0].utc_date, day(38).utc_date);
    assert_eq!(history[1].utc_date, day(39).utc_date);
}

#[test]
fn weekly_cli_excludes_missing_days_and_partial_weeks_from_streaks() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("test.sqlite");
    let ledger = PaperLedger::open(&path).unwrap();
    for i in 0..35 {
        if i == 8 {
            continue;
        }
        let mut row = day(i);
        if i == 28 {
            row.uptime_seconds = 100;
        }
        if i / 7 == 3 {
            row.estimated_api_cost_gbp = 6.into();
        }
        let start = 100 + i * 5;
        ledger
            .upsert_daily_stats(
                "regime_a",
                &row,
                start.into(),
                (start + 5).into(),
                (start + 6).into(),
            )
            .unwrap();
    }
    let output = Command::new(env!("CARGO_BIN_EXE_ballast-engine"))
        .arg("weekly-report")
        .arg("--db")
        .arg(&path)
        .args(["--account", "regime_a"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let summary = &report["accounts"]["regime_a"];
    assert_eq!(summary["complete_weeks"], 3);
    assert_eq!(summary["incomplete_weeks"], 2);
    assert_eq!(summary["green_weeks"], 2);
    assert_eq!(summary["red_weeks"], 1);
    assert_eq!(summary["current_red_streak"], 1);
    assert_eq!(summary["longest_green_streak"], 1);
    assert_eq!(summary["weeks"][0]["net_pnl_after_api_cost_gbp"], "28");
    assert_eq!(summary["weeks"][0]["fees_gbp"], "14");
    assert_eq!(summary["weeks"][0]["slippage_gbp"], "7");
    assert_eq!(summary["weeks"][1]["missing_days"][0], "2025-01-14");
    assert_eq!(summary["weeks"][4]["partial_days"][0], "2025-02-03");
}

#[test]
fn legacy_accounting_is_read_from_equity_and_excluded_from_full_weeks() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("v7.sqlite");
    Connection::open(&path)
        .unwrap()
        .execute_batch(
            "PRAGMA user_version=7;
         CREATE TABLE kill_switch_events(event_id TEXT PRIMARY KEY, occurred_at_utc TEXT,
             engaged INTEGER, reason TEXT, actor TEXT);
         CREATE TABLE daily_stats(utc_date TEXT, account_id TEXT,
             starting_equity_gbp TEXT, ending_equity_gbp TEXT, peak_equity_gbp TEXT,
             realized_pnl_gbp TEXT, unrealized_pnl_gbp TEXT, gross_edge_gbp TEXT,
             fees_gbp TEXT, slippage_gbp TEXT, net_pnl_gbp TEXT, trade_count INTEGER,
             win_count INTEGER, max_intraday_drawdown_bps INTEGER, cost_gate_rejections INTEGER,
             stale_feed_seconds INTEGER, uptime_seconds INTEGER, halt_count INTEGER,
             profit_lock_count INTEGER, regime_seconds_json TEXT, estimated_api_cost_gbp TEXT,
             PRIMARY KEY(utc_date, account_id));
         INSERT INTO daily_stats VALUES('2025-01-06','strategy_a','100','105','106',
             '5','0','5','2','0','3',2,0,0,0,0,86400,0,0,'{}','1');",
        )
        .unwrap();
    let ledger = PaperLedger::open(&path).unwrap();
    assert_eq!(
        ledger.load_daily_stats("strategy_a", 1).unwrap()[0].net_pnl_gbp(),
        5.into()
    );
    let output = Command::new(env!("CARGO_BIN_EXE_ballast-engine"))
        .arg("weekly-report")
        .arg("--db")
        .arg(&path)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        report["accounts"]["strategy_a"]["weeks"][0]["legacy_days"][0],
        "2025-01-06"
    );
}

#[test]
fn durable_fills_allocate_entry_costs_and_count_flattened_trades_after_restart() {
    use ballast_engine::strategy::{Intent, IntentKind};
    use ballast_engine::{FillEconomics, MemoryAuditLog, OrderType, PaperFill, Side};
    let dir = tempdir().unwrap();
    let path = dir.path().join("restart.sqlite");
    let ledger = PaperLedger::open(&path).unwrap();
    ledger.ensure_account("alpha", 1000.into()).unwrap();
    let mut audit = MemoryAuditLog::new();
    // Two units bought for £82 with fees. Sell each separately on successive days.
    for (id, side, qty, price, fee, offset) in [
        ("entry", Side::Buy, 2, 50, "2.5", 0),
        ("reduce", Side::Sell, 1, 50, "1.25", 0),
        ("exit", Side::Sell, 1, 60, "1.25", 1),
    ] {
        let ts = day(offset)
            .utc_date
            .and_hms_opt(12, 0, 0)
            .unwrap()
            .and_utc();
        ledger
            .record_signal_and_order_accepted(
                id,
                id,
                id,
                "alpha",
                "ETH/USD",
                if side == Side::Buy { "buy" } else { "sell" },
                qty.into(),
                &mut audit,
            )
            .unwrap();
        let fill = PaperFill {
            fill_id: id.to_owned(),
            broker_order_id: id.to_owned(),
            client_order_id: id.to_owned(),
            symbol: "ETH/USD".to_owned(),
            side,
            quantity: qty.into(),
            price: price.into(),
            fee_amount: fee.parse().unwrap(),
            fee_asset: "USD".to_owned(),
            slippage_gbp: Decimal::new(5, 1),
            is_maker: false,
            filled_at_utc: ts,
            economics: FillEconomics {
                filled_at_utc: ts.to_rfc3339(),
                base_asset: "ETH".to_owned(),
                quote_asset: "USD".to_owned(),
                quantity: qty.to_string(),
                fee_amount: fee.to_owned(),
                fee_asset: "USD".to_owned(),
                gbp_value: (price * qty * 8 / 10).to_string(),
                gbp_fx_rate: "0.8".to_owned(),
                gbp_fx_source: Some("paper_fx".to_owned()),
            },
        };
        ledger
            .record_fill_idempotent("alpha", &fill, &mut audit)
            .unwrap();
    }
    let rejected = Intent {
        intent_id: "reduction".to_owned(),
        symbol: "ETH/USD".parse().unwrap(),
        kind: IntentKind::ReduceLong,
        order_type: OrderType::Market,
        limit_price: None,
        post_only: false,
        quantity: Decimal::ONE,
        expected_move_bps: 0,
        candle_close_utc: monday().and_hms_opt(19, 0, 0).unwrap().and_utc(),
    };
    ledger
        .record_intent_rejection("alpha", &rejected, "risk_or_kill_switch", "test")
        .unwrap();
    ledger
        .record_intent_rejection(
            "alpha",
            &Intent {
                intent_id: "blocked".to_owned(),
                kind: IntentKind::EnterLong,
                ..rejected
            },
            "cost_gate",
            "test",
        )
        .unwrap();
    drop(ledger);
    let ledger = PaperLedger::open(&path).unwrap();
    let actual: (String,String,String,String) = Connection::open(&path).unwrap().query_row(
        "SELECT r.account_id,s.side,s.symbol,s.intent FROM risk_rejections r JOIN signals s USING(signal_id) WHERE s.signal_id='reduction'",
        [],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?))).unwrap();
    assert_eq!(
        actual,
        (
            "alpha".into(),
            "sell".into(),
            "ETH/USD".into(),
            "reduce".into()
        )
    );
    let a = ledger.day_accounting("alpha", monday()).unwrap();
    assert_eq!(a.totals.realized_pnl_gbp, Decimal::from(-2));
    assert_eq!(a.totals.fees_gbp, Decimal::from(3));
    assert_eq!(a.totals.slippage_gbp, Decimal::ONE);
    assert_eq!(a.totals.closes, 0);
    assert_eq!(a.rejections["cost_gate"], 1);
    let b = ledger.day_accounting("alpha", day(1).utc_date).unwrap();
    assert_eq!(b.totals.realized_pnl_gbp, Decimal::from(6));
    assert_eq!(b.totals.closes, 1);
    assert_eq!(b.totals.wins, 1);
    assert_eq!(b.by_symbol["ETH/USD"].closed_pnl_gbp, Decimal::from(4));
    assert!(b.rejections.is_empty());
}

#[test]
fn rollup_labels_open_days_and_reconciles_to_marks() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("rollup.sqlite");
    let ledger = PaperLedger::open(&path).unwrap();
    let row = DailyDayInput {
        uptime_seconds: 42,
        ..day(0)
    };
    ledger
        .upsert_daily_stats("strategy_a", &row, 100.into(), 104.into(), 108.into())
        .unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_ballast-engine"))
        .arg("rollup")
        .arg("--db")
        .arg(&path)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["partial"], true);
    assert_eq!(report["legacy"], false);
    assert_eq!(report["realized_pnl_gbp"], "5");
    assert_eq!(report["unrealized_pnl_gbp"], "-1");
    assert_eq!(report["net_pnl_after_fees_gbp"], "4");
    assert_eq!(report["net_pnl_after_api_cost_gbp"], "3");
    assert_eq!(report["complete_days"], 0);
}

#[test]
fn cohort_comparisons_match_both_accounts_on_complete_calendar_weeks() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("cohorts.sqlite");
    let ledger = PaperLedger::open(&path).unwrap();
    for account in [
        "strategy_a",
        "strategy_b",
        "news_a",
        "news_b",
        "regime_a",
        "regime_b",
        "macro_a",
        "macro_b",
        "local_model_a",
        "local_model_b",
    ] {
        let mut equity = 100;
        for i in 0..14 {
            if account == "news_b" && i == 0 {
                continue;
            }
            let mut row = day(i);
            let delta = if account.starts_with("news") { 3 } else { 1 };
            if account == "strategy_b" {
                row.trade_count = 0;
                row.win_count = 0;
                row.estimated_api_cost_gbp = Decimal::ZERO;
                row.realized_pnl_gbp = Decimal::ZERO;
                row.slippage_gbp = Decimal::ZERO;
                row.fees_gbp = Decimal::ZERO;
                ledger
                    .upsert_daily_stats(account, &row, equity.into(), equity.into(), equity.into())
                    .unwrap();
            } else {
                ledger
                    .upsert_daily_stats(
                        account,
                        &row,
                        equity.into(),
                        (equity + delta).into(),
                        (equity + delta).into(),
                    )
                    .unwrap();
                equity += delta;
            }
        }
    }
    let output = Command::new(env!("CARGO_BIN_EXE_ballast-engine"))
        .arg("weekly-report")
        .arg("--db")
        .arg(&path)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["accounts"]["strategy_b"]["active_weeks"], 0);
    assert_eq!(report["cohorts"]["control"]["flat_weeks"], 2);
    assert_eq!(report["cohorts"]["news"]["green_weeks"], 1);
    assert_eq!(report["comparisons"]["news"]["matched_weeks"], 1);
    assert_eq!(report["comparisons"]["news"]["delta_after_costs_gbp"], "28");
    assert_eq!(report["comparisons"]["news_a"]["matched_weeks"], 2);
    assert_eq!(report["comparisons"]["news_b"]["matched_weeks"], 1);
    assert_eq!(report["layer_comparisons"]["news"]["matched_weeks"], 1);
    assert_eq!(
        report["layer_comparisons"]["local_model"]["control"],
        "macro"
    );
    assert_eq!(
        report["layer_comparisons"]["local_model"]["matched_weeks"],
        2
    );
    assert_eq!(
        report["layer_comparisons"]["local_model"]["delta_after_costs_gbp"],
        "0"
    );
}

#[test]
fn weekly_report_shows_drawdown_and_intervening_absent_weeks() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("drawdown.sqlite");
    let ledger = PaperLedger::open(&path).unwrap();
    let mut start = 100;
    for i in (0..7).chain(14..21) {
        let delta = if i == 0 {
            100
        } else if i == 1 {
            -50
        } else {
            5
        };
        let mut row = day(i);
        row.estimated_api_cost_gbp = Decimal::ZERO;
        let end = start + delta;
        ledger
            .upsert_daily_stats(
                "strategy_a",
                &row,
                start.into(),
                end.into(),
                start.max(end).into(),
            )
            .unwrap();
        start = end;
    }
    let output = Command::new(env!("CARGO_BIN_EXE_ballast-engine"))
        .arg("weekly-report")
        .arg("--db")
        .arg(&path)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let summary = &report["accounts"]["strategy_a"];
    assert_eq!(summary["weeks"][0]["max_drawdown_bps"], 2500);
    assert_eq!(
        summary["weeks"][1]["missing_days"]
            .as_array()
            .unwrap()
            .len(),
        7
    );
    assert_eq!(summary["longest_green_streak"], 1);
}

#[test]
fn entry_only_day_is_active_and_no_losing_trades_means_undefined_profit_factor() {
    use ballast_engine::report::{daily_report, DailyRecord, DayAccounting};
    let mut accounting = DayAccounting::default();
    accounting.totals.fills = 1;
    let days = [DailyRecord {
        day: DailyDayInput {
            trade_count: 0,
            win_count: 0,
            realized_pnl_gbp: Decimal::ZERO,
            unrealized_pnl_gbp: 5.into(),
            ..day(0)
        },
        starting_equity_gbp: 100.into(),
        ending_equity_gbp: 105.into(),
        peak_equity_gbp: 106.into(),
        accounting: Some(accounting),
    }];
    let report = serde_json::to_value(daily_report(&days, day(1).utc_date).unwrap()).unwrap();
    assert_eq!(report["active_days"], 1);
    assert_eq!(report["green_days_active_pct"], "100");
    assert!(report["profit_factor"].is_null());
}

#[test]
fn nominal_uptime_cannot_hide_missing_model_evidence() {
    use ballast_engine::report::{DailyRecord, DayAccounting, ModelCoverage};
    let mut row = DailyRecord {
        day: day(0),
        starting_equity_gbp: 100.into(),
        ending_equity_gbp: 100.into(),
        peak_equity_gbp: 100.into(),
        accounting: Some(DayAccounting::default()),
    };
    let today = row.day.utc_date.succ_opt().unwrap();
    assert!(!row.partial(today));
    for (usable, total, partial) in [(0, 0, true), (1, 1400, true), (1200, 1400, false)] {
        row.accounting.as_mut().unwrap().model = Some(ModelCoverage { usable, total });
        assert_eq!(row.partial(today), partial);
    }
}

fn weekly_score_command(path: &std::path::Path, start: i64, end: i64) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_ballast-engine"));
    command
        .arg("weekly-score")
        .arg("--db")
        .arg(path)
        .arg("--start")
        .arg(day(start).utc_date.to_string())
        .arg("--end-exclusive")
        .arg(day(end).utc_date.to_string());
    command
}

fn score(command: &mut Command) -> serde_json::Value {
    let output = command.output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

#[test]
fn score_keeps_missing_first_and_last_weeks_in_the_calendar() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("calendar.sqlite");
    let ledger = PaperLedger::open(&path).unwrap();
    for i in 7..14 {
        let open = 100 + i - 7;
        ledger
            .upsert_daily_stats(
                "solo",
                &day(i),
                open.into(),
                (open + 1).into(),
                (open + 1).into(),
            )
            .unwrap();
    }
    let report = score(weekly_score_command(&path, 0, 21).args(["--account", "solo"]));
    assert_eq!(report["accounts"], serde_json::json!(["solo"]));
    assert_eq!(report["scheduled_full_weeks"], 3);
    assert_eq!(report["missing_weeks"], 2);
    assert_eq!(report["weeks"][0]["monday_utc"], "2025-01-06");
    assert_eq!(
        report["weeks"][0]["missing_days"].as_array().unwrap().len(),
        7
    );
    assert_eq!(report["weeks"][1]["status"], "complete");
    // Existing accounting records predate the held-mark check.
    assert_eq!(
        report["weeks"][1]["unchecked_mark_days"]
            .as_array()
            .unwrap()
            .len(),
        7
    );
    assert_eq!(report["weeks"][2]["missing_days"][6], "2025-01-26");
    assert_eq!(report["weeks"][2]["status"], "missing");
    assert_eq!(report["flat_weeks"], 1);
    assert_eq!(report["complete_weeks"], 1);
    assert!(report["window"].is_null());
}

#[test]
fn score_rejects_empty_or_reversed_windows_and_never_creates_a_ledger() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("missing.sqlite");
    let missing = weekly_score_command(&path, 0, 7).output().unwrap();
    assert!(!missing.status.success());
    assert!(!path.exists());
    PaperLedger::open(&path).unwrap();
    for end in [0, -1] {
        let invalid = weekly_score_command(&path, 0, end).output().unwrap();
        assert!(!invalid.status.success());
        assert!(String::from_utf8_lossy(&invalid.stderr)
            .contains("--start must precede --end-exclusive"));
    }
}

fn mark(ledger: &PaperLedger, account: &str, row: &DailyDayInput, open: i64, close: i64) {
    ledger
        .upsert_daily_stats(
            account,
            row,
            open.into(),
            close.into(),
            open.max(close).into(),
        )
        .unwrap();
}

fn idle(i: i64) -> DailyDayInput {
    DailyDayInput {
        trade_count: 0,
        win_count: 0,
        realized_pnl_gbp: Decimal::ZERO,
        fees_gbp: Decimal::ZERO,
        slippage_gbp: Decimal::ZERO,
        estimated_api_cost_gbp: Decimal::ZERO,
        ..day(i)
    }
}

#[test]
fn score_weights_only_the_controls_by_equity_and_keeps_idle_weeks() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("controls.sqlite");
    let ledger = PaperLedger::open(&path).unwrap();
    for i in 0..21 {
        // 100 + 900 opens. The first week gains 30 less 5 of API costs.
        // The second loses 41 on carried wealth of 1025, with no new fills.
        let mut a = idle(i);
        let mut b = idle(i);
        if i == 6 {
            a = day(i);
            b = day(i);
            a.estimated_api_cost_gbp = 2.into();
            b.estimated_api_cost_gbp = 3.into();
        }
        mark(
            &ledger,
            "strategy_a",
            &a,
            if i <= 6 { 100 } else { 110 },
            if i < 6 { 100 } else { 110 },
        );
        let (open, close) = match i {
            0..=5 => (900, 900),
            6 => (900, 920),
            7 => (920, 879),
            _ => (879, 879),
        };
        mark(&ledger, "strategy_b", &b, open, close);
        mark(&ledger, "strategy_a_shadow", &day(i), 500, 1500);
        mark(&ledger, "strategy_b_shadow", &day(i), 500, 1500);
    }
    let report = score(&mut weekly_score_command(&path, 0, 21));
    assert_eq!(
        report["accounts"],
        serde_json::json!(["strategy_a", "strategy_b"])
    );
    assert_eq!(report["complete_weeks"], 3);
    assert_eq!(report["active_weeks"], 1);
    assert_eq!(report["positive_weeks"], 1);
    assert_eq!(report["negative_weeks"], 1);
    assert_eq!(report["flat_weeks"], 1);
    assert_eq!(report["known_positive_scheduled_pct"], "33.33");
    let weeks = &report["weeks"];
    assert_eq!(weeks[0]["active_days"], 1);
    assert_eq!(weeks[0]["observed_net_after_api_gbp"], "25");
    assert_eq!(weeks[0]["observed_api_cost_gbp"], "5");
    assert_eq!(weeks[0]["observed_return_fraction"], "0.025");
    assert_eq!(weeks[1]["observed_return_fraction"], "-0.04");
    assert_eq!(weeks[1]["observed_opening_after_api_gbp"], "1025");
    assert_eq!(weeks[1]["active_days"], 0);
    assert_eq!(weeks[1]["outcome"], "negative");
    assert_eq!(weeks[2]["outcome"], "flat");
    assert_eq!(report["window"]["opening_gbp"], "1000");
    assert_eq!(report["window"]["closing_after_api_gbp"], "984");
    assert_eq!(report["window"]["return_fraction"], "-0.016");
    assert_eq!(report["window"]["max_daily_drawdown_fraction"], "0.04");
    assert_eq!(report["window"]["estimated_api_cost_gbp"], "5");
}

#[test]
fn score_carries_daily_drawdown_across_monday_and_both_partial_tails() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("tails.sqlite");
    let ledger = PaperLedger::open(&path).unwrap();
    mark(&ledger, "solo", &idle(6), 100, 95);
    mark(&ledger, "solo", &idle(7), 95, 90);
    let report = score(weekly_score_command(&path, 6, 8).args(["--account", "solo"]));
    assert_eq!(report["scheduled_full_weeks"], 0);
    assert_eq!(report["partial_weeks"], 2);
    assert_eq!(report["weeks"][0]["status"], "partial");
    assert_eq!(report["weeks"][1]["observed_net_after_api_gbp"], "-5");
    assert_eq!(report["negative_weeks"], 0);
    assert_eq!(
        report.get("downside_rms_fraction"),
        Some(&serde_json::Value::Null)
    );
    assert_eq!(
        report.get("worst_week_return_fraction"),
        Some(&serde_json::Value::Null)
    );
    assert_eq!(
        report["known_positive_scheduled_pct"],
        serde_json::Value::Null
    );
    assert_eq!(report["window"]["net_after_api_gbp"], "-10");
    assert_eq!(report["window"]["return_fraction"], "-0.1");
    assert_eq!(report["window"]["max_daily_drawdown_fraction"], "0.1");
}

#[test]
fn score_detects_offsetting_monday_capital_jumps_even_at_window_start() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("capital.sqlite");
    let ledger = PaperLedger::open(&path).unwrap();
    for i in 0..14 {
        let a = if i < 7 { 100 } else { 90 };
        mark(&ledger, "strategy_a", &idle(i), a, a);
        mark(&ledger, "strategy_b", &idle(i), 200 - a, 200 - a);
    }
    for start in [0, 7] {
        let report = score(&mut weekly_score_command(&path, start, 14));
        assert_eq!(report["invalid_weeks"], 1);
        assert_eq!(report["flat_weeks"], if start == 0 { 1 } else { 0 });
        let week = report["weeks"].as_array().unwrap().last().unwrap();
        assert_eq!(week["status"], "invalid");
        assert_eq!(
            week["discontinuous_days"],
            serde_json::json!(["2025-01-13"])
        );
        assert!(week["outcome"].is_null());
        assert!(week["observed_return_fraction"].is_null());
        assert!(report["window"].is_null());
    }
    let solo = score(weekly_score_command(&path, 0, 14).args(["--account", "strategy_a"]));
    assert_eq!(solo["weeks"][1]["observed_opening_after_api_gbp"], "90");
    assert_eq!(solo["weeks"][1]["observed_net_after_api_gbp"], "0");
    assert_eq!(solo["invalid_weeks"], 1);
    assert!(solo["window"].is_null());
}

#[test]
fn score_keeps_provisional_marks_visible_and_excludes_stale_partial_and_legacy_weeks() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("coverage.sqlite");
    let ledger = PaperLedger::open(&path).unwrap();
    for i in 0..28 {
        let mut row = idle(i);
        if i == 2 {
            row.stale_feed_seconds = 1;
        }
        if i == 9 {
            row.uptime_seconds = 86399;
        }
        mark(&ledger, "solo", &row, 100 + i, 101 + i);
    }
    Connection::open(&path)
        .unwrap()
        .execute(
            "UPDATE daily_stats SET accounting_json=NULL WHERE utc_date='2025-01-22'",
            [],
        )
        .unwrap();
    let report = score(weekly_score_command(&path, 0, 28).args(["--account", "solo"]));
    assert_eq!(report["complete_weeks"], 1);
    assert_eq!(report["invalid_weeks"], 3);
    assert_eq!(report["positive_weeks"], 1);
    assert_eq!(report["known_positive_scheduled_pct"], "25");
    let weeks = &report["weeks"];
    assert_eq!(weeks[0]["observed_days"], 7);
    assert_eq!(weeks[0]["stale_days"][0], "2025-01-08");
    assert_eq!(weeks[0]["stale_feed_account_seconds"], 1);
    assert_eq!(weeks[0]["observed_return_fraction"], "0.07");
    assert!(weeks[0]["outcome"].is_null());
    assert_eq!(weeks[1]["partial_days"][0], "2025-01-15");
    assert_eq!(weeks[2]["legacy_days"][0], "2025-01-22");
    assert_eq!(weeks[3]["outcome"], "positive");
    assert!(report["window"].is_null());
}

#[test]
fn score_withholds_ratios_on_unfunded_and_unobserved_accounts() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("undefined.sqlite");
    let ledger = PaperLedger::open(&path).unwrap();
    for i in 0..7 {
        mark(&ledger, "strategy_a", &idle(i), 0, 0);
        mark(&ledger, "strategy_a_shadow", &idle(i), 100, 100);
    }
    let control = score(&mut weekly_score_command(&path, 0, 7));
    assert_eq!(control["missing_weeks"], 1);
    assert_eq!(control["weeks"][0]["observed_days"], 0);
    assert!(control["weeks"][0]["observed_net_after_api_gbp"].is_null());
    let solo = score(weekly_score_command(&path, 0, 7).args(["--account", "strategy_a"]));
    assert_eq!(solo["invalid_weeks"], 1);
    assert_eq!(solo["missing_weeks"], 0);
    assert_eq!(solo["weeks"][0]["invalid_capital_days"][0], "2025-01-06");
    assert!(solo["weeks"][0]["observed_return_fraction"].is_null());
    assert!(solo["window"].is_null());
}

#[test]
fn score_is_accounting_only_even_with_complete_reports() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("accounting.sqlite");
    let ledger = PaperLedger::open(&path).unwrap();
    for i in 0..7 {
        mark(&ledger, "solo", &idle(i), 100, 100);
    }
    let report = score(weekly_score_command(&path, 0, 7).args(["--account", "solo"]));
    assert_eq!(report["flat_weeks"], 1);
    assert_eq!(
        report["basis"],
        "daily_ledger_marks_after_estimated_api_costs"
    );
    assert_eq!(report["execution_coverage"], "unverified");
    assert_eq!(report["downside_rms_fraction"], "0");
    assert_eq!(
        report.get("liquidation_return_fraction"),
        Some(&serde_json::Value::Null)
    );
}

fn week_of_marks(ledger: &PaperLedger, week: i64, open: i64, close: i64) {
    for i in 0..7 {
        mark(
            ledger,
            "solo",
            &idle(week * 7 + i),
            open,
            if i == 6 { close } else { open },
        );
    }
}

#[test]
fn score_measures_downside_against_all_complete_weeks_and_never_rolls_through_a_gap() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("downside.sqlite");
    let ledger = PaperLedger::open(&path).unwrap();
    // +25%, 0%, missing, -40%, 0% gives a downside RMS of 20% over four complete weeks.
    week_of_marks(&ledger, 0, 100, 125);
    week_of_marks(&ledger, 1, 125, 125);
    week_of_marks(&ledger, 3, 125, 75);
    week_of_marks(&ledger, 4, 75, 75);
    let report = score(weekly_score_command(&path, 0, 35).args(["--account", "solo"]));
    assert_eq!(report["downside_rms_fraction"], "0.2");
    assert_eq!(report["worst_week_return_fraction"], "-0.4");
    assert_eq!(report["worst_5pct_mean_return_fraction"], "-0.4");
    assert_eq!(report["longest_nonpositive_run"], 2);
    assert_eq!(
        report.get("worst_four_week_return_fraction"),
        Some(&serde_json::Value::Null)
    );
    assert_eq!(report["known_positive_scheduled_pct"], "20");
    assert!(report["window"].is_null());
}

#[test]
fn score_uses_the_worst_twentieth_rounded_up_and_links_four_consecutive_weeks() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("tail-risk.sqlite");
    let ledger = PaperLedger::open(&path).unwrap();
    week_of_marks(&ledger, 0, 100, 125);
    week_of_marks(&ledger, 1, 125, 125);
    week_of_marks(&ledger, 2, 125, 75);
    week_of_marks(&ledger, 3, 75, 75);
    week_of_marks(&ledger, 4, 75, 60);
    for i in 5..21 {
        week_of_marks(&ledger, i, 60, 60);
    }
    let report = score(weekly_score_command(&path, 0, 147).args(["--account", "solo"]));
    // Two outcomes in the tail, -40% and -20%. The worst four-week stretch took 125 to 60.
    assert_eq!(report["worst_5pct_mean_return_fraction"], "-0.3");
    assert_eq!(report["worst_four_week_return_fraction"], "-0.52");
    assert_eq!(report["longest_nonpositive_run"], 20);
    assert_eq!(report["window"]["max_daily_drawdown_fraction"], "0.52");
}

#[test]
fn score_rejects_an_opening_exhausted_by_prior_api_spend() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("untrusted.sqlite");
    let ledger = PaperLedger::open(&path).unwrap();
    for i in 0..21 {
        let mut row = idle(i);
        if i == 6 {
            row.estimated_api_cost_gbp = 100.into();
        }
        mark(&ledger, "solo", &row, 100, 100);
    }
    let report = score(weekly_score_command(&path, 0, 21).args(["--account", "solo"]));
    assert_eq!(report["weeks"][0]["observed_return_fraction"], "-1");
    assert_eq!(report["weeks"][1]["invalid_capital_days"][0], "2025-01-13");
    assert_eq!(report["invalid_weeks"], 2);
    assert_eq!(report["flat_weeks"], 0);
    assert!(report["window"].is_null());
}

#[test]
fn score_excludes_marks_above_the_recorded_peak() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("mark.sqlite");
    let ledger = PaperLedger::open(&path).unwrap();
    week_of_marks(&ledger, 0, 100, 100);
    ledger
        .upsert_daily_stats("solo", &idle(1), 100.into(), 100.into(), 99.into())
        .unwrap();
    let corrupt = score(weekly_score_command(&path, 0, 7).args(["--account", "solo"]));
    assert_eq!(corrupt["weeks"][0]["invalid_mark_days"][0], "2025-01-07");
    assert_eq!(corrupt["invalid_weeks"], 1);
    assert!(corrupt["window"].is_null());
}

#[test]
fn score_keeps_a_subpenny_loss_in_both_sign_and_downside() {
    let ledger = PaperLedger::open_in_memory().unwrap();
    week_of_marks(&ledger, 0, 100, 100);
    let mut row = idle(6);
    row.estimated_api_cost_gbp = Decimal::new(1, 13);
    mark(&ledger, "solo", &row, 100, 100);
    let report =
        ballast_engine::report::weekly_score(&ledger, Some("solo"), monday(), day(7).utc_date)
            .unwrap();
    let score = serde_json::to_value(report).unwrap();
    assert_eq!(score["negative_weeks"], 1);
    assert_eq!(score["worst_week_return_fraction"], "-0.000000000000001");
    assert_eq!(score["downside_rms_fraction"], "0.000000000000001");
}

#[test]
fn score_never_carries_an_invalid_cost_as_added_capital() {
    let ledger = PaperLedger::open_in_memory().unwrap();
    week_of_marks(&ledger, 0, 100, 100);
    week_of_marks(&ledger, 1, 100, 110);
    let mut row = idle(6);
    row.estimated_api_cost_gbp = (-10).into();
    mark(&ledger, "solo", &row, 100, 100);
    let report =
        ballast_engine::report::weekly_score(&ledger, Some("solo"), monday(), day(14).utc_date)
            .unwrap();
    let score = serde_json::to_value(report).unwrap();
    assert_eq!(score["invalid_weeks"], 1);
    assert_eq!(score["weeks"][1]["observed_opening_after_api_gbp"], "100");
    assert_eq!(score["weeks"][1]["observed_return_fraction"], "0.1");
    assert_eq!(score["weeks"][0]["invalid_cost_days"][0], "2025-01-12");
    assert!(score["window"].is_null());
}

fn score_two_weeks(ledger: &PaperLedger) -> serde_json::Value {
    let report =
        ballast_engine::report::weekly_score(ledger, Some("solo"), monday(), day(14).utc_date)
            .unwrap();
    serde_json::to_value(report).unwrap()
}

#[test]
fn score_keeps_sunday_api_spend_after_a_missing_monday() {
    let ledger = PaperLedger::open_in_memory().unwrap();
    for i in 1..14 {
        let mut row = idle(i);
        if i == 6 {
            row.estimated_api_cost_gbp = 100.into();
        }
        mark(&ledger, "solo", &row, 100, 100);
    }
    let result = score_two_weeks(&ledger);
    assert_eq!(result["weeks"][0]["status"], "missing");
    assert_eq!(result["weeks"][1]["observed_opening_after_api_gbp"], "0");
    assert_eq!(result["weeks"][1]["status"], "invalid");
    assert_eq!(result["flat_weeks"], 0);
    assert!(result["window"].is_null());
}

#[test]
fn score_carries_only_contiguous_spend_after_an_invalid_cost_or_balance_jump() {
    let ledger = PaperLedger::open_in_memory().unwrap();
    week_of_marks(&ledger, 0, 100, 100);
    week_of_marks(&ledger, 1, 100, 108);
    for (i, spend) in [(1, 12), (3, -1), (4, 5), (6, 15)] {
        let mut row = idle(i);
        row.estimated_api_cost_gbp = spend.into();
        mark(&ledger, "solo", &row, 100, 100);
    }
    let invalid = score_two_weeks(&ledger);
    assert_eq!(invalid["weeks"][1]["observed_opening_after_api_gbp"], "80");
    assert_eq!(invalid["weeks"][1]["observed_return_fraction"], "0.1");
    assert!(invalid["window"].is_null());

    // Replace the bad spend with a new opening and valid spending after the jump.
    let mut fresh = idle(3);
    fresh.estimated_api_cost_gbp = 16.into();
    mark(&ledger, "solo", &fresh, 95, 100);
    let jump = score_two_weeks(&ledger);
    assert_eq!(jump["weeks"][0]["discontinuous_days"][0], "2025-01-09");
    assert_eq!(jump["weeks"][1]["observed_opening_after_api_gbp"], "64");
    assert_eq!(jump["weeks"][1]["observed_return_fraction"], "0.125");
    assert!(jump["window"].is_null());
}

#[test]
fn score_requires_model_coverage_only_for_local_model_slots() {
    use ballast_engine::report::{DayAccounting, ModelCoverage};
    let dir = tempdir().unwrap();
    let path = dir.path().join("model.sqlite");
    let ledger = PaperLedger::open(&path).unwrap();
    let connection = Connection::open(&path).unwrap();
    for name in ["local_model_a", "local_model_b"] {
        for i in 0..21 {
            mark(&ledger, name, &idle(i), 100, 100);
        }
        for (start, end, usable) in [(7, 14, 0), (14, 21, 1440)] {
            let metadata = DayAccounting {
                model: Some(ModelCoverage {
                    total: 1440,
                    usable,
                }),
                ..Default::default()
            };
            connection
                .execute(
                    "UPDATE daily_stats SET accounting_json=?1
                    WHERE account_id=?2 AND utc_date >= ?3 AND utc_date < ?4",
                    rusqlite::params![
                        serde_json::to_string(&metadata).unwrap(),
                        name,
                        day(start).utc_date.to_string(),
                        day(end).utc_date.to_string()
                    ],
                )
                .unwrap();
        }
        let report = score(weekly_score_command(&path, 0, 21).args(["--account", name]));
        assert_eq!(report["weeks"][0]["status"], "invalid");
        assert_eq!(report["weeks"][0]["partial_days"][0], "2025-01-06");
        assert_eq!(report["weeks"][1]["status"], "invalid");
        assert_eq!(report["weeks"][1]["partial_days"][0], "2025-01-13");
        assert_eq!(report["weeks"][2]["status"], "complete");
        assert_eq!(report["flat_weeks"], 1);
        assert!(report["window"].is_null());
        let prior =
            ballast_engine::report::weekly_report(&ledger, Some(name), day(21).utc_date).unwrap();
        assert_eq!(prior.accounts[name].complete_weeks, 2);
    }
}

#[test]
fn score_reads_only_requested_dates_and_the_preceding_close() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("bounded.sqlite");
    let ledger = PaperLedger::open(&path).unwrap();
    for i in -2..=7 {
        mark(&ledger, "solo", &idle(i), 100, 100);
    }
    let connection = Connection::open(&path).unwrap();
    let mut command = weekly_score_command(&path, 0, 7);
    command.args(["--account", "solo"]);
    for date in ["2025-01-04", "2025-01-13", "2025-01-05"] {
        connection
            .execute(
                "UPDATE daily_stats SET accounting_json='broken' WHERE utc_date=?1",
                [date],
            )
            .unwrap();
        assert_eq!(score(&mut command)["complete_weeks"], 1);
    }
    connection
        .execute(
            "UPDATE daily_stats SET ending_equity_gbp='110' WHERE utc_date='2025-01-05'",
            [],
        )
        .unwrap();
    let jump = score(&mut command);
    assert_eq!(jump["weeks"][0]["discontinuous_days"][0], "2025-01-06");
    assert_eq!(jump["invalid_weeks"], 1);
    connection
        .execute(
            "UPDATE daily_stats SET ending_equity_gbp='broken' WHERE utc_date='2025-01-05'",
            [],
        )
        .unwrap();
    assert!(!command.output().unwrap().status.success());
    connection
        .execute(
            "UPDATE daily_stats SET ending_equity_gbp='100' WHERE utc_date='2025-01-05'",
            [],
        )
        .unwrap();
    connection
        .execute(
            "UPDATE daily_stats SET accounting_json='broken' WHERE utc_date='2025-01-12'",
            [],
        )
        .unwrap();
    assert!(!command.output().unwrap().status.success());
}
