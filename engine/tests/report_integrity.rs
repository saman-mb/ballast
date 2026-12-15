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
