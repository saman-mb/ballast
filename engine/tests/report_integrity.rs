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
