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
    assert_eq!(ledger.schema_version().unwrap(), 8);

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
    assert_eq!(migrated.schema_version().unwrap(), 8);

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
             );
            CREATE TABLE setup_features (
              feature_id TEXT PRIMARY KEY,
              signal_id TEXT NOT NULL,
              account_id TEXT NOT NULL,
              recorded_at_utc TEXT NOT NULL,
              feature_schema_version INTEGER NOT NULL,
              feature_snapshot_json TEXT NOT NULL,
              meta_filter_json TEXT,
              outcome_net_bps TEXT
            )",
        )
        .unwrap();
    }
    let ledger = PaperLedger::open(&v2_path).unwrap();
    assert_eq!(ledger.schema_version().unwrap(), 8);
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
        slippage_gbp: Decimal::ZERO,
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
        slippage_gbp: Decimal::ZERO,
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
        .record_fill_idempotent("strategy_b", &pf1, &mut audit)
        .is_err());
    let wrong_side = PaperFill {
        side: Side::Sell,
        ..pf1.clone()
    };
    assert!(ledger
        .record_fill_idempotent("strategy_a", &wrong_side, &mut audit)
        .is_err());
    let too_large = PaperFill {
        quantity: Decimal::ONE,
        ..pf1.clone()
    };
    assert!(ledger
        .record_fill_idempotent("strategy_a", &too_large, &mut audit)
        .is_err());
    assert_eq!(ledger.recover().unwrap().fill_count, 0);
    assert!(ledger
        .record_fill_idempotent("strategy_a", &pf1, &mut audit)
        .unwrap());
    let collision = PaperFill {
        price: Decimal::ONE,
        ..pf1.clone()
    };
    assert!(ledger
        .record_fill_idempotent("strategy_a", &collision, &mut audit)
        .is_err());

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
        .record_intent_rejection(
            "strategy_a",
            &ballast_engine::strategy::Intent {
                intent_id: "sig-rej-1".to_owned(),
                symbol: "BTC/GBP".parse().unwrap(),
                kind: ballast_engine::strategy::IntentKind::EnterLong,
                order_type: OrderType::Limit,
                limit_price: Some(Decimal::new(50_000, 0)),
                post_only: true,
                quantity: Decimal::new(1, 2),
                expected_move_bps: 0,
                candle_close_utc: t0,
            },
            "cost_gate",
            "below cost gate",
        )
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
        estimated_api_cost_gbp: Decimal::ZERO,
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
    assert_eq!(rep.net_pnl_gbp, Decimal::new(10, 0));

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
             );
            CREATE TABLE setup_features (
              feature_id TEXT PRIMARY KEY,
              signal_id TEXT NOT NULL,
              account_id TEXT NOT NULL,
              recorded_at_utc TEXT NOT NULL,
              feature_schema_version INTEGER NOT NULL,
              feature_snapshot_json TEXT NOT NULL,
              meta_filter_json TEXT,
              outcome_net_bps TEXT
            )",
        )
        .unwrap();
    }
    let ledger = PaperLedger::open(&v3_path).unwrap();
    assert_eq!(ledger.schema_version().unwrap(), 8);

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
        slippage_gbp: Decimal::ZERO,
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
            estimated_api_cost_gbp: Decimal::ZERO,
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

fn sample_feature_snapshot_json() -> String {
    serde_json::json!({
        "feature_schema_version": 1,
        "symbol": "BTC/GBP",
        "regime": "trend",
        "strategy_id": "strategy_a_trend_breakout",
        "candle_close_utc": "2026-12-15T10:00:00+00:00",
        "spread_bps": "5",
        "expected_move_bps": 250,
        "round_trip_cost_bps": 180,
        "day_pnl_bps": 0,
        "open_positions": 0,
        "indicators": {
            "donchian_upper": "50100",
            "donchian_lower": "49900",
            "donchian_mid": "50000",
            "adx": "30",
            "bollinger_upper": "50100",
            "bollinger_mid": "50000",
            "bollinger_lower": "49900",
            "bollinger_std_dev": "50",
            "atr": "100",
            "rsi": "60",
            "z_score": "0.5"
        },
        "fee_tier": "maker_bps=40;taker_bps=80;slippage_bps=5"
    })
    .to_string()
}

#[test]
fn v4_database_migrates_to_v5_with_close_join_columns() {
    let dir = tempdir().unwrap();
    let v4_path = dir.path().join("v4.sqlite");
    {
        let conn = Connection::open(&v4_path).unwrap();
        conn.execute_batch(
            "PRAGMA user_version = 4;
             CREATE TABLE kill_switch_events (
               event_id TEXT PRIMARY KEY,
               occurred_at_utc TEXT NOT NULL,
               engaged INTEGER NOT NULL,
               reason TEXT NOT NULL,
               actor TEXT NOT NULL
             );
             CREATE TABLE setup_features (
               feature_id TEXT PRIMARY KEY,
               signal_id TEXT NOT NULL,
               account_id TEXT NOT NULL,
               recorded_at_utc TEXT NOT NULL,
               feature_schema_version INTEGER NOT NULL,
               feature_snapshot_json TEXT NOT NULL,
               meta_filter_json TEXT,
               outcome_net_bps TEXT
             );
             INSERT INTO setup_features VALUES (
               'feat-old', 'sig-old', 'strategy_a', '2026-12-14T00:00:00+00:00', 1, '{}', NULL, NULL
             );",
        )
        .unwrap();
    }
    let ledger = PaperLedger::open(&v4_path).unwrap();
    assert_eq!(ledger.schema_version().unwrap(), 8);
    let conn = Connection::open(&v4_path).unwrap();
    let mut stmt = conn.prepare("PRAGMA table_info(setup_features)").unwrap();
    let cols: Vec<String> = stmt
        .query_map([], |r| r.get::<_, String>(1))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    for expected in ["symbol", "closed_at_utc", "net_pnl_gbp"] {
        assert!(
            cols.iter().any(|c| c == expected),
            "missing column {expected}"
        );
    }
    let old_rows: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM setup_features WHERE feature_id = 'feat-old'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(old_rows, 1);
}

#[test]
fn entry_snapshot_is_written_with_order_and_close_joins_realized_net_pnl() {
    use ballast_engine::broker::{OrderType, TimeInForce};
    use ballast_engine::ledger::EntryFeatureRecord;

    let dir = tempdir().unwrap();
    let db = dir.path().join("snapshots.sqlite");
    let ledger = PaperLedger::open(&db).unwrap();
    ledger
        .ensure_account("strategy_a", Decimal::new(1000, 0))
        .unwrap();
    let mut audit = MemoryAuditLog::new();
    let t0 = Utc::now();
    let feature = EntryFeatureRecord {
        feature_id: "feat-entry-1".to_owned(),
        feature_schema_version: 1,
        feature_snapshot_json: sample_feature_snapshot_json(),
        meta_filter_json: None,
        recorded_at_utc: t0,
    };
    ledger
        .record_entry_order_accepted(
            "stra-ent-1",
            "paper-strategy_a-kraken-1",
            "stra-ent-1",
            "strategy_a",
            "BTC/GBP",
            "buy",
            OrderType::Limit,
            TimeInForce::Gtc,
            Decimal::new(1, 2),
            Some(Decimal::new(50_000, 0)),
            true,
            t0,
            &feature,
            &mut audit,
        )
        .unwrap();

    // A snapshot write failure rolls back the order in the same transaction.
    let err = ledger.record_entry_order_accepted(
        "stra-ent-dup",
        "paper-strategy_a-kraken-dup",
        "stra-ent-dup",
        "strategy_a",
        "BTC/GBP",
        "buy",
        OrderType::Limit,
        TimeInForce::Gtc,
        Decimal::new(1, 2),
        Some(Decimal::new(50_000, 0)),
        true,
        t0,
        &feature,
        &mut audit,
    );
    assert!(
        err.is_err(),
        "duplicate feature_id must fail the transaction"
    );
    let conn = Connection::open(&db).unwrap();
    let dup_orders: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM orders WHERE order_id = 'paper-strategy_a-kraken-dup'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        dup_orders, 0,
        "order must roll back with the failed snapshot"
    );

    let buy = PaperFill {
        fill_id: "fill-buy-1".to_owned(),
        broker_order_id: "paper-strategy_a-kraken-1".to_owned(),
        client_order_id: "stra-ent-1".to_owned(),
        symbol: "BTC/GBP".to_owned(),
        side: Side::Buy,
        quantity: Decimal::new(1, 2),
        price: Decimal::new(50_000, 0),
        fee_amount: Decimal::new(125, 2),
        fee_asset: "GBP".to_owned(),
        slippage_gbp: Decimal::ZERO,
        is_maker: true,
        filled_at_utc: t0 + chrono::Duration::seconds(1),
        economics: FillEconomics {
            filled_at_utc: (t0 + chrono::Duration::seconds(1)).to_rfc3339(),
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
        .record_fill_idempotent("strategy_a", &buy, &mut audit)
        .unwrap());
    assert!(
        ledger.load_closed_trade_features(None).unwrap().is_empty(),
        "open entry must stay out of the closed-trade export feed"
    );
    let open_rows: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM setup_features WHERE net_pnl_gbp IS NULL",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(open_rows, 1, "open entry stays in the table");

    let sell_order_at = t0 + chrono::Duration::seconds(2);
    ledger
        .record_order_accepted_full(
            "stra-exit-1",
            "paper-strategy_a-kraken-2",
            "stra-exit-1",
            "strategy_a",
            "BTC/GBP",
            "sell",
            OrderType::Market,
            TimeInForce::Ioc,
            Decimal::new(1, 2),
            None,
            false,
            sell_order_at,
            &mut audit,
        )
        .unwrap();
    let sell_at = sell_order_at + chrono::Duration::seconds(1);
    let sell = PaperFill {
        fill_id: "fill-sell-1".to_owned(),
        broker_order_id: "paper-strategy_a-kraken-2".to_owned(),
        client_order_id: "stra-exit-1".to_owned(),
        symbol: "BTC/GBP".to_owned(),
        side: Side::Sell,
        quantity: Decimal::new(1, 2),
        price: Decimal::new(51_000, 0),
        fee_amount: Decimal::new(1275, 3),
        fee_asset: "GBP".to_owned(),
        slippage_gbp: Decimal::ZERO,
        is_maker: false,
        filled_at_utc: sell_at,
        economics: FillEconomics {
            filled_at_utc: sell_at.to_rfc3339(),
            base_asset: "BTC".to_owned(),
            quote_asset: "GBP".to_owned(),
            quantity: "0.01".to_owned(),
            fee_amount: "1.275".to_owned(),
            fee_asset: "GBP".to_owned(),
            gbp_value: "510.00".to_owned(),
            gbp_fx_rate: "1".to_owned(),
            gbp_fx_source: Some("native_gbp".to_owned()),
        },
    };
    assert!(ledger
        .record_fill_idempotent("strategy_a", &sell, &mut audit)
        .unwrap());

    let closed = ledger.load_closed_trade_features(None).unwrap();
    assert_eq!(closed.len(), 1);
    assert_eq!(closed[0].feature_id, "feat-entry-1");
    assert_eq!(closed[0].signal_id, "stra-ent-1");
    assert_eq!(closed[0].account_id, "strategy_a");
    assert_eq!(closed[0].symbol, "BTC/GBP");
    assert_eq!(closed[0].net_pnl_gbp, "7.475");
    assert_eq!(closed[0].closed_at_utc, sell_at.to_rfc3339());

    // A second entry that stays open is preserved but excluded from closed rows.
    let feature2 = EntryFeatureRecord {
        feature_id: "feat-entry-2".to_owned(),
        recorded_at_utc: sell_at + chrono::Duration::seconds(10),
        ..feature
    };
    ledger
        .record_entry_order_accepted(
            "stra-ent-2",
            "paper-strategy_a-kraken-3",
            "stra-ent-2",
            "strategy_a",
            "BTC/GBP",
            "buy",
            OrderType::Limit,
            TimeInForce::Gtc,
            Decimal::new(1, 2),
            Some(Decimal::new(51_000, 0)),
            true,
            sell_at + chrono::Duration::seconds(10),
            &feature2,
            &mut audit,
        )
        .unwrap();
    let total_rows: i64 = conn
        .query_row("SELECT COUNT(*) FROM setup_features", [], |r| r.get(0))
        .unwrap();
    assert_eq!(total_rows, 2);
    assert_eq!(ledger.load_closed_trade_features(None).unwrap().len(), 1);
}

#[test]
fn v5_database_migrates_to_v6_with_api_costs_and_daily_stats_cost_column() {
    let dir = tempdir().unwrap();
    let v5_path = dir.path().join("v5.sqlite");
    {
        let conn = Connection::open(&v5_path).unwrap();
        conn.execute_batch(
            "PRAGMA user_version = 5;
             CREATE TABLE kill_switch_events (
               event_id TEXT PRIMARY KEY,
               occurred_at_utc TEXT NOT NULL,
               engaged INTEGER NOT NULL,
               reason TEXT NOT NULL,
               actor TEXT NOT NULL
             );
             CREATE TABLE daily_stats (
               utc_date TEXT NOT NULL,
               account_id TEXT NOT NULL,
               starting_equity_gbp TEXT NOT NULL,
               ending_equity_gbp TEXT NOT NULL,
               peak_equity_gbp TEXT NOT NULL,
               realized_pnl_gbp TEXT NOT NULL,
               unrealized_pnl_gbp TEXT NOT NULL,
               gross_edge_gbp TEXT NOT NULL,
               fees_gbp TEXT NOT NULL,
               slippage_gbp TEXT NOT NULL,
               net_pnl_gbp TEXT NOT NULL,
               trade_count INTEGER NOT NULL,
               win_count INTEGER NOT NULL,
               max_intraday_drawdown_bps INTEGER NOT NULL,
               cost_gate_rejections INTEGER NOT NULL,
               stale_feed_seconds INTEGER NOT NULL,
               uptime_seconds INTEGER NOT NULL,
               halt_count INTEGER NOT NULL,
               profit_lock_count INTEGER NOT NULL,
               regime_seconds_json TEXT NOT NULL,
               PRIMARY KEY (utc_date, account_id)
             );
             INSERT INTO daily_stats VALUES (
               '2026-12-14', 'strategy_a', '1000', '1000', '1000', '0', '0',
               '0', '0', '0', '0', 0, 0, 0, 0, 0, 0, 0, 0, '{}'
             );",
        )
        .unwrap();
    }
    let ledger = PaperLedger::open(&v5_path).unwrap();
    assert_eq!(ledger.schema_version().unwrap(), 8);
    let conn = Connection::open(&v5_path).unwrap();
    let api_table: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'api_costs'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(api_table, 1);
    let (old_row, cost): (i64, String) = conn
        .query_row(
            "SELECT trade_count, estimated_api_cost_gbp FROM daily_stats WHERE account_id = 'strategy_a'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(old_row, 0);
    assert_eq!(cost, "0");
    let hist = ledger.load_daily_stats("strategy_a", 30).unwrap();
    assert_eq!(hist.len(), 1);
    assert_eq!(hist[0].estimated_api_cost_gbp, Decimal::ZERO);
}

#[test]
fn api_cost_accumulates_decimal_text_per_account_day_and_label() {
    use ballast_engine::ledger::CURRENT_SCHEMA_VERSION;
    use chrono::NaiveDate;

    let dir = tempdir().unwrap();
    let db = dir.path().join("api_costs.sqlite");
    let ledger = PaperLedger::open(&db).unwrap();
    let day = NaiveDate::from_ymd_opt(2026, 12, 15).unwrap();
    let next_day = NaiveDate::from_ymd_opt(2026, 12, 16).unwrap();

    ledger
        .record_api_cost(
            "strategy_a_shadow",
            day,
            "hosted_example",
            1_000,
            500,
            Decimal::new(15, 3),
        )
        .unwrap();
    ledger
        .record_api_cost(
            "strategy_a_shadow",
            day,
            "hosted_example",
            200,
            100,
            Decimal::new(6, 3),
        )
        .unwrap();
    ledger
        .record_api_cost("strategy_a_shadow", day, "local", 10, 5, Decimal::ZERO)
        .unwrap();
    ledger
        .record_api_cost(
            "strategy_a_shadow",
            next_day,
            "hosted_example",
            10,
            0,
            Decimal::new(1, 2),
        )
        .unwrap();
    ledger
        .record_api_cost(
            "strategy_b_shadow",
            day,
            "hosted_example",
            10,
            0,
            Decimal::new(5, 3),
        )
        .unwrap();

    assert_eq!(
        ledger.load_api_cost_gbp("strategy_a_shadow", day).unwrap(),
        Decimal::new(21, 3)
    );
    assert_eq!(
        ledger
            .load_api_cost_gbp("strategy_a_shadow", next_day)
            .unwrap(),
        Decimal::new(1, 2)
    );
    assert_eq!(
        ledger.load_api_cost_gbp("strategy_b_shadow", day).unwrap(),
        Decimal::new(5, 3)
    );
    assert_eq!(
        ledger.load_api_cost_gbp("strategy_a", day).unwrap(),
        Decimal::ZERO
    );

    let conn = Connection::open(&db).unwrap();
    let (tokens_p, tokens_c, cost_text): (i64, i64, String) = conn
        .query_row(
            "SELECT prompt_tokens, completion_tokens, estimated_cost_gbp
             FROM api_costs
             WHERE utc_date = '2026-12-15' AND account_id = 'strategy_a_shadow'
               AND cost_label = 'hosted_example'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(tokens_p, 1_200);
    assert_eq!(tokens_c, 600);
    assert_eq!(cost_text, "0.021");
    assert_eq!(cost_text.parse::<Decimal>().unwrap(), Decimal::new(21, 3));
    assert_eq!(CURRENT_SCHEMA_VERSION, 8);
}

#[test]
fn v6_database_migrates_to_current_with_drift_samples() {
    let dir = tempdir().unwrap();
    let db = dir.path().join("v6.sqlite");
    {
        let conn = Connection::open(&db).unwrap();
        conn.execute_batch(
            "PRAGMA user_version = 6;
             CREATE TABLE kill_switch_events (
               event_id TEXT PRIMARY KEY,
               occurred_at_utc TEXT NOT NULL,
               engaged INTEGER NOT NULL,
               reason TEXT NOT NULL,
               actor TEXT NOT NULL
             );
             CREATE TABLE signals (signal_id TEXT PRIMARY KEY);
             CREATE TABLE orders (order_id TEXT PRIMARY KEY);
             CREATE TABLE fills (fill_id TEXT PRIMARY KEY);
             CREATE TABLE paper_accounts (
               account_id TEXT PRIMARY KEY,
               strategy_id TEXT NOT NULL,
               starting_equity_gbp TEXT NOT NULL,
               cash_gbp TEXT NOT NULL,
               updated_at_utc TEXT NOT NULL
             );
             CREATE TABLE paper_positions (
               account_id TEXT NOT NULL,
               symbol TEXT NOT NULL,
               quantity TEXT NOT NULL,
               avg_entry_price TEXT NOT NULL,
               updated_at_utc TEXT NOT NULL,
               PRIMARY KEY (account_id, symbol)
             );
             CREATE TABLE paper_open_orders (
               order_id TEXT PRIMARY KEY,
               client_order_id TEXT NOT NULL UNIQUE,
               account_id TEXT NOT NULL,
               symbol TEXT NOT NULL,
               side TEXT NOT NULL,
               order_type TEXT NOT NULL,
               time_in_force TEXT NOT NULL,
               quantity TEXT NOT NULL,
               filled_quantity TEXT NOT NULL,
               limit_price TEXT,
               post_only INTEGER NOT NULL,
               created_at_utc TEXT NOT NULL,
               status TEXT NOT NULL,
               updated_at_utc TEXT NOT NULL
             );",
        )
        .unwrap();
    }
    let ledger = PaperLedger::open(&db).unwrap();
    assert_eq!(ledger.schema_version().unwrap(), 8);
    assert!(ledger
        .load_drift_samples("kraken", None)
        .unwrap()
        .is_empty());
}

#[test]
fn duplicate_client_order_id_for_different_order_or_account_returns_conflict_error() {
    use ballast_engine::{OrderType, TimeInForce};
    let dir = tempdir().unwrap();
    let db = dir.path().join("conflict.sqlite");
    let ledger = PaperLedger::open(&db).unwrap();
    let mut audit = MemoryAuditLog::new();

    ledger
        .record_order_accepted_full(
            "sig-1",
            "paper-1",
            "shared-cid-1",
            "strategy_a",
            "BTC/GBP",
            "buy",
            OrderType::Limit,
            TimeInForce::Gtc,
            Decimal::new(1, 3),
            Some(Decimal::new(50_000, 0)),
            true,
            chrono::Utc::now(),
            &mut audit,
        )
        .unwrap();

    // Replaying the exact same order_id + account_id + client_order_id stays idempotent.
    ledger
        .record_order_accepted_full(
            "sig-1",
            "paper-1",
            "shared-cid-1",
            "strategy_a",
            "BTC/GBP",
            "buy",
            OrderType::Limit,
            TimeInForce::Gtc,
            Decimal::new(1, 3),
            Some(Decimal::new(50_000, 0)),
            true,
            chrono::Utc::now(),
            &mut audit,
        )
        .unwrap();

    // Different order_id or account_id with the same client_order_id must fail loudly.
    let err = ledger
        .record_order_accepted_full(
            "sig-2",
            "paper-2",
            "shared-cid-1",
            "strategy_a_shadow",
            "BTC/GBP",
            "sell",
            OrderType::Market,
            TimeInForce::Ioc,
            Decimal::new(1, 3),
            None,
            false,
            chrono::Utc::now(),
            &mut audit,
        )
        .unwrap_err();
    assert!(
        err.to_string().contains("shared-cid-1"),
        "expected conflict error, got {err}"
    );
}

#[test]
fn failed_outer_batch_rolls_back_accepted_order() {
    let ledger = PaperLedger::open_in_memory().unwrap();
    let mut audit = ballast_engine::MemoryAuditLog::new();
    ledger.ensure_account("control", 100.into()).unwrap();
    {
        let _transaction = ledger.transaction().unwrap();
        ledger
            .record_signal_and_order_accepted(
                "s",
                "o",
                "c",
                "control",
                "ETH/GBP",
                "buy",
                Decimal::ONE,
                &mut audit,
            )
            .unwrap();
        assert_eq!(ledger.recover().unwrap().open_orders.len(), 1);
    }
    assert!(ledger.recover().unwrap().open_orders.is_empty());
}

#[test]
fn reject_conflicting_order_and_signal_replays_without_partial_rows() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("conflict.sqlite");
    let ledger = PaperLedger::open(&path).unwrap();
    let mut audit = MemoryAuditLog::new();
    let mut accept = |s, o, c, account, side| {
        ledger.record_signal_and_order_accepted(
            s,
            o,
            c,
            account,
            "ETH/GBP",
            side,
            Decimal::ONE,
            &mut audit,
        )
    };
    accept("s1", "o1", "c1", "a", "buy").unwrap();
    assert!(accept("s2", "o1", "c2", "b", "buy").is_err());
    assert!(accept("s1", "o2", "c2", "b", "buy").is_err());
    assert!(accept("s1", "o1", "c1", "a", "sell").is_err());
    let count: i64 = Connection::open(&path)
        .unwrap()
        .query_row("SELECT COUNT(*) FROM signals", [], |r| r.get(0))
        .unwrap();
    assert_eq!(count, 1);
    assert_eq!(ledger.recover().unwrap().open_orders.len(), 1);
}

#[test]
fn recovery_refuses_corrupt_orders_instead_of_inventing_defaults() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("invalid.sqlite");
    let ledger = PaperLedger::open(&path).unwrap();
    ledger.ensure_account("a", 100.into()).unwrap();
    ledger
        .record_signal_and_order_accepted(
            "s",
            "o",
            "c",
            "a",
            "ETH/GBP",
            "sell",
            Decimal::ONE,
            &mut MemoryAuditLog::new(),
        )
        .unwrap();
    let db = Connection::open(path).unwrap();
    for update in [
        "side='invalid'",
        "time_in_force='invalid'",
        "order_type='invalid'",
        "created_at_utc='yesterday'",
        "status='invalid'",
        "quantity='0'",
        "filled_quantity='2'",
        "limit_price='-1'",
        "post_only=2",
        "symbol='bad'",
    ] {
        db.execute(&format!("UPDATE paper_open_orders SET {update}"), [])
            .unwrap();
        assert!(ledger.recover().is_err(), "accepted {update}");
        db.execute("UPDATE paper_open_orders SET side='sell', time_in_force='ioc', order_type='market',
                   created_at_utc='2025-01-01T00:00:00Z', status='open', quantity='1', filled_quantity='0',
                   limit_price=NULL, post_only=0, symbol='ETH/GBP'",[]).unwrap();
        assert_eq!(ledger.recover().unwrap().open_orders.len(), 1);
    }
}
