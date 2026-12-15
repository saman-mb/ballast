use ballast_engine::{
    assess, AuditEvent, ExposureSnapshot, FillEconomics, KillSwitch, MemoryAuditLog, PaperFill,
    PaperLedger, RiskLimits, Side,
};
use chrono::Utc;
use rusqlite::Connection;
use rust_decimal::Decimal;
use tempfile::tempdir;

#[test]
fn fresh_db_starts_with_engaged_kill_switch_and_current_schema() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("ballast.sqlite");
    let ledger = PaperLedger::open(&db_path).unwrap();
    assert_eq!(ledger.schema_version().unwrap(), 4);

    let recovered = ledger.recover().unwrap();
    assert!(recovered.kill_switch.is_engaged());
}

#[test]
fn v1_database_migrates_to_current_schema_and_future_version_fails_closed() {
    let dir = tempdir().unwrap();
    let v1_path = dir.path().join("v1.sqlite");
    {
        let conn = Connection::open(&v1_path).unwrap();
        conn.execute_batch(
            "PRAGMA user_version = 1;
             CREATE TABLE signals (signal_id TEXT PRIMARY KEY, received_at_utc TEXT NOT NULL, source TEXT NOT NULL, venue TEXT NOT NULL, symbol TEXT NOT NULL, base_asset TEXT NOT NULL, quote_asset TEXT NOT NULL, side TEXT NOT NULL, intent TEXT NOT NULL, confidence TEXT NOT NULL, horizon TEXT NOT NULL, rationale TEXT NOT NULL, raw_json TEXT NOT NULL);
             CREATE TABLE orders (order_id TEXT PRIMARY KEY, signal_id TEXT NOT NULL, created_at_utc TEXT NOT NULL, mode TEXT NOT NULL, venue TEXT NOT NULL, symbol TEXT NOT NULL, base_asset TEXT NOT NULL, quote_asset TEXT NOT NULL, side TEXT NOT NULL, order_type TEXT NOT NULL, time_in_force TEXT NOT NULL, quantity TEXT NOT NULL, limit_price TEXT, status TEXT NOT NULL);
             CREATE TABLE fills (fill_id TEXT PRIMARY KEY, order_id TEXT NOT NULL, filled_at_utc TEXT NOT NULL, base_asset TEXT NOT NULL, quote_asset TEXT NOT NULL, quantity TEXT NOT NULL, price TEXT NOT NULL, fee_amount TEXT NOT NULL, fee_asset TEXT NOT NULL, gbp_value TEXT NOT NULL, gbp_fx_rate TEXT NOT NULL, gbp_fx_source TEXT);
             CREATE TABLE kill_switch_events (event_id TEXT PRIMARY KEY, occurred_at_utc TEXT NOT NULL, engaged INTEGER NOT NULL, reason TEXT NOT NULL, actor TEXT NOT NULL);",
        )
        .unwrap();
    }
    let migrated = PaperLedger::open(&v1_path).unwrap();
    assert_eq!(migrated.schema_version().unwrap(), 4);

    let future_path = dir.path().join("future.sqlite");
    {
        let conn = Connection::open(&future_path).unwrap();
        conn.execute_batch("PRAGMA user_version = 99;").unwrap();
    }
    assert!(PaperLedger::open(&future_path).is_err());
}

#[test]
fn v2_database_migrates_to_current_schema_and_day_open_equity_roundtrips() {
    use ballast_engine::risk::{DailyControlsConfig, RiskManager};
    use ballast_engine::RiskLimits;
    use chrono::NaiveDate;

    let dir = tempdir().unwrap();
    let v2_path = dir.path().join("v2.sqlite");
    {
        // A pre-v3 risk_state table without the day-open column.
        let conn = Connection::open(&v2_path).unwrap();
        conn.execute_batch(
            "PRAGMA user_version = 2;
             CREATE TABLE kill_switch_events (
               event_id TEXT PRIMARY KEY,
               occurred_at_utc TEXT NOT NULL,
               engaged INTEGER NOT NULL,
               reason TEXT NOT NULL,
               actor TEXT NOT NULL
             );
             CREATE TABLE paper_accounts (
               account_id TEXT PRIMARY KEY,
               strategy_id TEXT NOT NULL,
               starting_equity_gbp TEXT NOT NULL,
               cash_gbp TEXT NOT NULL,
               updated_at_utc TEXT NOT NULL
             );
             CREATE TABLE risk_state (
               account_id TEXT PRIMARY KEY,
               utc_date TEXT NOT NULL,
               daily_loss_halted INTEGER NOT NULL,
               profit_locked INTEGER NOT NULL,
               manual_or_error_halted INTEGER NOT NULL,
               stale_feed_halted INTEGER NOT NULL,
               day_peak_pnl_bps INTEGER NOT NULL,
               day_peak_equity_gbp TEXT NOT NULL,
               max_intraday_drawdown_bps INTEGER NOT NULL,
               error_streak INTEGER NOT NULL,
               orders_today INTEGER NOT NULL,
               updated_at_utc TEXT NOT NULL
             );",
        )
        .unwrap();
    }
    let ledger = PaperLedger::open(&v2_path).unwrap();
    assert_eq!(ledger.schema_version().unwrap(), 4);
    ledger
        .ensure_account("strategy_a", Decimal::new(1000, 0))
        .unwrap();

    let d1 = NaiveDate::from_ymd_opt(2026, 12, 13).unwrap();
    let mut rm = RiskManager::new(
        RiskLimits::scaffold_defaults(),
        DailyControlsConfig::default(),
        d1,
    );
    rm.day_open_equity_gbp = Decimal::new(1075, 0);
    ledger.save_risk_state("strategy_a", &rm).unwrap();

    let mut rm_load = RiskManager::new(
        RiskLimits::scaffold_defaults(),
        DailyControlsConfig::default(),
        d1,
    );
    ledger.load_risk_state("strategy_a", &mut rm_load).unwrap();
    assert_eq!(rm_load.day_open_equity_gbp, Decimal::new(1075, 0));
}

#[test]
fn kill_mid_order_restart_recovery_and_idempotent_fill() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("recovery.sqlite");
    let mut audit = MemoryAuditLog::new();

    // 1. Start, clear kill switch, accept order, then "crash" (drop ledger) before fill.
    {
        let ledger = PaperLedger::open(&db_path).unwrap();
        ledger
            .ensure_account("strategy_a", Decimal::new(1000, 0))
            .unwrap();
        let ks = KillSwitch::clear("paper soak").unwrap();
        ledger
            .record_kill_switch(&ks, "operator", &mut audit)
            .unwrap();
        ledger
            .record_signal_and_order_accepted(
                "sig-1",
                "ord-1",
                "cid-1",
                "strategy_a",
                "BTC/GBP",
                "buy",
                Decimal::new(1, 2),
                &mut audit,
            )
            .unwrap();
    }

    // 2. Restart, recover, commit fill, and replay duplicate fill.
    let ledger = PaperLedger::open(&db_path).unwrap();
    let recovered = ledger.recover().unwrap();
    assert!(!recovered.kill_switch.is_engaged());
    assert_eq!(recovered.open_order_ids, vec!["ord-1".to_owned()]);

    let fill = PaperFill {
        fill_id: "fill-1".to_owned(),
        broker_order_id: "ord-1".to_owned(),
        client_order_id: "cid-1".to_owned(),
        symbol: "BTC/GBP".to_owned(),
        side: Side::Buy,
        quantity: Decimal::new(1, 2),
        price: Decimal::new(50_000, 0),
        fee_amount: Decimal::new(125, 2),
        fee_asset: "GBP".to_owned(),
        is_maker: true,
        filled_at_utc: Utc::now(),
        economics: FillEconomics {
            filled_at_utc: Utc::now().to_rfc3339(),
            base_asset: "BTC".to_owned(),
            quote_asset: "GBP".to_owned(),
            quantity: "0.01".to_owned(),
            fee_amount: "1.25".to_owned(),
            fee_asset: "GBP".to_owned(),
            gbp_value: "500.00".to_owned(),
            gbp_fx_rate: "1".to_owned(),
            gbp_fx_source: Some("native_gbp".to_owned()),
        },
    };
    assert!(ledger
        .record_fill_idempotent("strategy_a", &fill, &mut audit)
        .unwrap());
    // Replay same fill_id -> must be ignored (returns false).
    assert!(!ledger
        .record_fill_idempotent("strategy_a", &fill, &mut audit)
        .unwrap());

    let after = ledger.recover().unwrap();
    assert_eq!(after.fill_count, 1);
    assert!(after.open_order_ids.is_empty());
    assert_eq!(after.positions.len(), 1);
    assert_eq!(after.positions[0].2, Decimal::new(1, 2));
    // Cash updated from 1000.00 - (0.01 * 50000) - 1.25 = 498.75.
    assert_eq!(after.accounts[0].1, Decimal::new(49875, 2));
    assert!(after.next_seq >= 2);

    // Risk checks still use integer pence.
    assert_eq!(
        assess(
            &RiskLimits::scaffold_defaults(),
            ExposureSnapshot {
                order_notional_gbp_pence: 50_000,
                open_gross_exposure_gbp_pence: 0,
                day_drawdown_bps: 0,
            }
        ),
        Ok(())
    );
    assert!(audit
        .events()
        .iter()
        .any(|e| matches!(e, AuditEvent::Fill { .. })));
}

#[test]
fn ledger_partial_fills_tables_and_dual_account_partitioning() {
    use ballast_engine::broker::{OrderType, TimeInForce};
    use ballast_engine::report::{compute_report, DailyDayInput};
    use chrono::NaiveDate;
    use std::collections::BTreeMap;

    let dir = tempdir().unwrap();
    let db = dir.path().join("full_roundtrip.sqlite");
    let ledger = PaperLedger::open(&db).unwrap();
    ledger
        .ensure_account("strategy_a", Decimal::new(1000, 0))
        .unwrap();
    ledger
        .ensure_account("strategy_b", Decimal::new(1000, 0))
        .unwrap();

    let mut audit = MemoryAuditLog::new();
    let t0 = Utc::now();
    // Strategy A submits order with seq 1, Strategy B submits order with seq 2 (non-colliding).
    ledger
        .record_order_accepted_full(
            "sig-a-1",
            "paper-strategy_a-kraken-1",
            "cid-a-1",
            "strategy_a",
            "BTC/GBP",
            "buy",
            OrderType::Limit,
            TimeInForce::Gtc,
            Decimal::new(2, 2), // 0.02
            Some(Decimal::new(50_000, 0)),
            true,
            t0,
            &mut audit,
        )
        .unwrap();
    ledger
        .record_order_accepted_full(
            "sig-b-1",
            "paper-strategy_b-kraken-2",
            "cid-b-1",
            "strategy_b",
            "ETH/GBP",
            "buy",
            OrderType::Limit,
            TimeInForce::Gtc,
            Decimal::new(1, 1), // 0.1
            Some(Decimal::new(3_000, 0)),
            true,
            t0,
            &mut audit,
        )
        .unwrap();

    // Partial fill on strategy_a (0.01 of 0.02).
    let pf1 = PaperFill {
        fill_id: "pfill-strategy_a-3".to_owned(),
        broker_order_id: "paper-strategy_a-kraken-1".to_owned(),
        client_order_id: "cid-a-1".to_owned(),
        symbol: "BTC/GBP".to_owned(),
        side: Side::Buy,
        quantity: Decimal::new(1, 2),
        price: Decimal::new(50_000, 0),
        fee_amount: Decimal::new(125, 2),
        fee_asset: "GBP".to_owned(),
        is_maker: true,
        filled_at_utc: t0,
        economics: FillEconomics {
            filled_at_utc: t0.to_rfc3339(),
            base_asset: "BTC".to_owned(),
            quote_asset: "GBP".to_owned(),
            quantity: "0.01".to_owned(),
            fee_amount: "1.25".to_owned(),
            fee_asset: "GBP".to_owned(),
            gbp_value: "500.00".to_owned(),
            gbp_fx_rate: "1".to_owned(),
            gbp_fx_source: Some("native_gbp".to_owned()),
        },
    };
    assert!(ledger
        .record_fill_idempotent("strategy_a", &pf1, &mut audit)
        .unwrap());

    let rec = ledger.recover().unwrap();
    assert_eq!(rec.open_orders.len(), 2);
    assert_eq!(
        rec.open_orders
            .iter()
            .filter(|o| o.account_id == "strategy_a")
            .count(),
        1
    );
    assert_eq!(
        rec.open_orders
            .iter()
            .filter(|o| o.account_id == "strategy_b")
            .count(),
        1
    );
    assert!(rec.next_seq >= 4);

    // Remaining fill marks strategy_a order filled.
    let pf2 = PaperFill {
        fill_id: "pfill-strategy_a-4".to_owned(),
        ..pf1
    };
    assert!(ledger
        .record_fill_idempotent("strategy_a", &pf2, &mut audit)
        .unwrap());
    let rec2 = ledger.recover().unwrap();
    assert_eq!(
        rec2.open_orders
            .iter()
            .filter(|o| o.account_id == "strategy_a")
            .count(),
        0
    );

    // Exercise equity_snapshots, daily_stats, risk_rejections, setup_features.
    ledger
        .record_equity_snapshot("strategy_a", Decimal::new(1010, 0))
        .unwrap();
    ledger
        .record_risk_rejection("sig-rej-1", "cost_gate", "below 2.5x")
        .unwrap();
    ledger
        .record_setup_feature("feat-1", "sig-a-1", "strategy_a", 1, "{}", None)
        .unwrap();
    let day = DailyDayInput {
        utc_date: NaiveDate::from_ymd_opt(2026, 12, 13).unwrap(),
        realized_pnl_gbp: Decimal::new(10, 0),
        unrealized_pnl_gbp: Decimal::ZERO,
        gross_edge_gbp: Decimal::new(12, 0),
        fees_gbp: Decimal::new(2, 0),
        slippage_gbp: Decimal::ZERO,
        trade_count: 2,
        win_count: 1,
        max_intraday_drawdown_bps: 20,
        cost_gate_rejections: 1,
        stale_feed_seconds: 0,
        uptime_seconds: 86_400,
        halt_events: 0,
        profit_lock_events: 0,
        regime_seconds: BTreeMap::new(),
    };
    ledger
        .upsert_daily_stats(
            "strategy_a",
            &day,
            Decimal::new(1000, 0),
            Decimal::new(1010, 0),
            Decimal::new(1015, 0),
        )
        .unwrap();
    let hist = ledger.load_daily_stats("strategy_a", 30).unwrap();
    assert_eq!(hist.len(), 1);
    let rep = compute_report(&day, &hist);
    assert_eq!(rep.net_pnl_gbp, Decimal::new(8, 0));

    // Read back the persisted columns directly instead of trusting the writer.
    let conn = Connection::open(&db).unwrap();
    let fills: Vec<(String, String, String, String)> = conn
        .prepare(
            "SELECT fill_id, gbp_fx_source, gbp_value, gbp_fx_rate FROM fills\n             WHERE fill_id IN ('pfill-strategy_a-3', 'pfill-strategy_a-4')\n             ORDER BY fill_id",
        )
        .unwrap()
        .query_map([], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
        })
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(fills.len(), 2);
    for (fill_id, fx_source, gbp_value, gbp_fx_rate) in &fills {
        assert_eq!(fx_source, "native_gbp", "{fill_id} gbp_fx_source");
        assert_eq!(gbp_value, "500.00", "{fill_id} gbp_value");
        assert_eq!(gbp_fx_rate, "1", "{fill_id} gbp_fx_rate");
    }

    let snapshot: (String, String) = conn
        .query_row(
            "SELECT account_id, equity_gbp FROM equity_snapshots",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(snapshot.0, "strategy_a");
    assert_eq!(snapshot.1, "1010");

    let balances: Vec<(String, String)> = conn
        .prepare("SELECT asset, available FROM paper_balances WHERE account_id = 'strategy_a' ORDER BY asset")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(
        balances,
        vec![
            ("BTC".to_owned(), "0.02".to_owned()),
            ("GBP".to_owned(), "-2.50".to_owned()),
        ]
    );
    let cash_a = rec2
        .accounts
        .iter()
        .find(|(a, _)| a == "strategy_a")
        .unwrap()
        .1;
    assert_eq!(cash_a, Decimal::new(-250, 2));
}

#[test]
fn strategy_state_roundtrips_per_account_and_migrates_v3_to_v4() {
    use ballast_engine::strategy::SymbolTradeState;
    use ballast_engine::Symbol;

    let dir = tempdir().unwrap();
    let v3_path = dir.path().join("v3.sqlite");
    {
        let conn = Connection::open(&v3_path).unwrap();
        conn.execute_batch(
            "PRAGMA user_version = 3;
             CREATE TABLE kill_switch_events (
               event_id TEXT PRIMARY KEY,
               occurred_at_utc TEXT NOT NULL,
               engaged INTEGER NOT NULL,
               reason TEXT NOT NULL,
               actor TEXT NOT NULL
             );",
        )
        .unwrap();
    }
    let ledger = PaperLedger::open(&v3_path).unwrap();
    assert_eq!(ledger.schema_version().unwrap(), 4);

    let btc = Symbol::parse("BTC/GBP").unwrap();
    let state_a = SymbolTradeState {
        entry_price: Some(Decimal::new(50_000, 0)),
        peak_since_entry: Some(Decimal::new(51_000, 0)),
        pending_entry: false,
        pending_exit: true,
        bars_held: 7,
    };
    let state_b = SymbolTradeState {
        entry_price: None,
        peak_since_entry: None,
        pending_entry: true,
        pending_exit: false,
        bars_held: 0,
    };
    ledger
        .save_strategy_state("strategy_a", btc.as_str(), &state_a)
        .unwrap();
    ledger
        .save_strategy_state("strategy_b", btc.as_str(), &state_b)
        .unwrap();

    let loaded_a = ledger.load_strategy_states("strategy_a").unwrap();
    assert_eq!(loaded_a.len(), 1);
    assert_eq!(loaded_a[0].0, btc);
    assert_eq!(loaded_a[0].1, state_a);

    let loaded_b = ledger.load_strategy_states("strategy_b").unwrap();
    assert_eq!(loaded_b.len(), 1);
    assert_eq!(loaded_b[0].1, state_b);

    // Upsert replaces the stored state for the same (account, symbol).
    let updated = SymbolTradeState {
        entry_price: Some(Decimal::new(49_500, 0)),
        peak_since_entry: Some(Decimal::new(50_500, 0)),
        pending_entry: false,
        pending_exit: false,
        bars_held: 9,
    };
    ledger
        .save_strategy_state("strategy_a", btc.as_str(), &updated)
        .unwrap();
    let loaded_a = ledger.load_strategy_states("strategy_a").unwrap();
    assert_eq!(loaded_a[0].1, updated);
}

#[test]
fn ledger_cash_gbp_converts_non_gbp_fill_at_recorded_fx_rate() {
    use ballast_engine::broker::{OrderType, TimeInForce};
    use std::str::FromStr;

    let dir = tempdir().unwrap();
    let db = dir.path().join("fx_cash.sqlite");
    let ledger = PaperLedger::open(&db).unwrap();
    ledger
        .ensure_account("strategy_a", Decimal::new(1000, 0))
        .unwrap();
    let mut audit = MemoryAuditLog::new();
    let t0 = Utc::now();
    ledger
        .record_order_accepted_full(
            "sig-fx",
            "ord-fx",
            "cid-fx",
            "strategy_a",
            "ETH/USD",
            "buy",
            OrderType::Market,
            TimeInForce::Ioc,
            Decimal::new(1, 2),
            None,
            false,
            t0,
            &mut audit,
        )
        .unwrap();
    let fill = PaperFill {
        fill_id: "fill-fx".to_owned(),
        broker_order_id: "ord-fx".to_owned(),
        client_order_id: "cid-fx".to_owned(),
        symbol: "ETH/USD".to_owned(),
        side: Side::Buy,
        quantity: Decimal::new(1, 2),
        price: Decimal::new(2000, 0),
        fee_amount: Decimal::new(8, 2),
        fee_asset: "USD".to_owned(),
        is_maker: false,
        filled_at_utc: t0,
        economics: FillEconomics {
            filled_at_utc: t0.to_rfc3339(),
            base_asset: "ETH".to_owned(),
            quote_asset: "USD".to_owned(),
            quantity: "0.01".to_owned(),
            fee_amount: "0.08".to_owned(),
            fee_asset: "USD".to_owned(),
            gbp_value: "15.8".to_owned(),
            gbp_fx_rate: "0.79".to_owned(),
            gbp_fx_source: Some("paper_fx".to_owned()),
        },
    };
    assert!(ledger
        .record_fill_idempotent("strategy_a", &fill, &mut audit)
        .unwrap());
    let rec = ledger.recover().unwrap();
    let cash = rec
        .accounts
        .iter()
        .find(|(a, _)| a == "strategy_a")
        .unwrap()
        .1;
    // 1000 - (£20 notional + £0.08 fee) * 0.79 = 984.1368
    assert_eq!(cash, Decimal::from_str("984.1368").unwrap());
}

#[test]
fn daily_stats_upsert_preserves_distinct_utc_days_with_real_uptime() {
    use ballast_engine::report::DailyDayInput;
    use chrono::NaiveDate;
    use std::collections::BTreeMap;

    let dir = tempdir().unwrap();
    let db = dir.path().join("rollover.sqlite");
    let ledger = PaperLedger::open(&db).unwrap();
    let day1 = NaiveDate::from_ymd_opt(2026, 12, 14).unwrap();
    let day2 = NaiveDate::from_ymd_opt(2026, 12, 15).unwrap();
    for (d, up) in [(day1, 37u64), (day2, 12u64)] {
        let input = DailyDayInput {
            utc_date: d,
            realized_pnl_gbp: Decimal::ZERO,
            unrealized_pnl_gbp: Decimal::ZERO,
            gross_edge_gbp: Decimal::ZERO,
            fees_gbp: Decimal::ZERO,
            slippage_gbp: Decimal::ZERO,
            trade_count: 0,
            win_count: 0,
            max_intraday_drawdown_bps: 0,
            cost_gate_rejections: 0,
            stale_feed_seconds: 0,
            uptime_seconds: up,
            halt_events: 0,
            profit_lock_events: 0,
            regime_seconds: BTreeMap::new(),
        };
        ledger
            .upsert_daily_stats(
                "strategy_a",
                &input,
                Decimal::new(1000, 0),
                Decimal::new(1000, 0),
                Decimal::new(1000, 0),
            )
            .unwrap();
    }
    let hist = ledger.load_daily_stats("strategy_a", 30).unwrap();
    assert_eq!(hist.len(), 2);
    assert_eq!(hist[0].utc_date, day1);
    assert_eq!(hist[0].uptime_seconds, 37);
    assert_eq!(hist[1].utc_date, day2);
    assert_eq!(hist[1].uptime_seconds, 12);
}
