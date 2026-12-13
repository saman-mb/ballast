use ballast_engine::{
    assess, AuditEvent, ExposureSnapshot, FillEconomics, KillSwitch, MemoryAuditLog, PaperFill,
    PaperLedger, RiskLimits, Side,
};
use chrono::Utc;
use rusqlite::Connection;
use rust_decimal::Decimal;
use tempfile::tempdir;

#[test]
fn fresh_db_starts_with_engaged_kill_switch_and_v2_schema() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("ballast.sqlite");
    let ledger = PaperLedger::open(&db_path).unwrap();
    assert_eq!(ledger.schema_version().unwrap(), 2);

    let recovered = ledger.recover().unwrap();
    assert!(recovered.kill_switch.is_engaged());
}

#[test]
fn v1_database_migrates_to_v2_and_future_version_fails_closed() {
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
    assert_eq!(migrated.schema_version().unwrap(), 2);

    let future_path = dir.path().join("future.sqlite");
    {
        let conn = Connection::open(&future_path).unwrap();
        conn.execute_batch("PRAGMA user_version = 99;").unwrap();
    }
    assert!(PaperLedger::open(&future_path).is_err());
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
