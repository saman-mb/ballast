#![forbid(unsafe_code)]

use ballast_engine::broker::{OrderType, TimeInForce};
use ballast_engine::ledger::EntryFeatureRecord;
use ballast_engine::{FillEconomics, MemoryAuditLog, PaperFill, PaperLedger, Side};
use chrono::Utc;
use rust_decimal::Decimal;
use serde_json::Value;
use std::process::{Command, Stdio};
use tempfile::tempdir;

fn sample_snapshot_json(symbol: &str, close: &str) -> String {
    serde_json::json!({
        "feature_schema_version": 1,
        "symbol": symbol,
        "regime": "trend",
        "strategy_id": "strategy_a_trend_breakout",
        "candle_close_utc": close,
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

#[allow(clippy::too_many_arguments)]
fn fill(
    fill_id: &str,
    order_id: &str,
    client_id: &str,
    side: Side,
    price: i64,
    fee: &str,
    gbp_value: &str,
    at: chrono::DateTime<Utc>,
) -> PaperFill {
    PaperFill {
        fill_id: fill_id.to_owned(),
        broker_order_id: order_id.to_owned(),
        client_order_id: client_id.to_owned(),
        symbol: "BTC/GBP".to_owned(),
        side,
        quantity: Decimal::new(1, 2),
        price: Decimal::new(price, 0),
        fee_amount: fee.parse().unwrap(),
        fee_asset: "GBP".to_owned(),
        slippage_gbp: Decimal::ZERO,
        is_maker: side == Side::Buy,
        filled_at_utc: at,
        economics: FillEconomics {
            filled_at_utc: at.to_rfc3339(),
            base_asset: "BTC".to_owned(),
            quote_asset: "GBP".to_owned(),
            quantity: "0.01".to_owned(),
            fee_amount: fee.to_owned(),
            fee_asset: "GBP".to_owned(),
            gbp_value: gbp_value.to_owned(),
            gbp_fx_rate: "1".to_owned(),
            gbp_fx_source: Some("native_gbp".to_owned()),
        },
    }
}

fn assert_no_binary_floats(value: &Value) {
    match value {
        Value::Number(n) => {
            assert!(
                n.is_i64() || n.is_u64(),
                "binary float or non-integer number in export: {n}"
            );
        }
        Value::Array(items) => {
            for item in items {
                assert_no_binary_floats(item);
            }
        }
        Value::Object(map) => {
            for item in map.values() {
                assert_no_binary_floats(item);
            }
        }
        _ => {}
    }
}

#[test]
fn export_dataset_cli_writes_closed_trades_only_and_never_writes_the_database() {
    let dir = tempdir().unwrap();
    let db = dir.path().join("dataset.sqlite");
    let ledger = PaperLedger::open(&db).unwrap();
    ledger
        .ensure_account("strategy_a", Decimal::new(1000, 0))
        .unwrap();
    ledger
        .ensure_account("strategy_b", Decimal::new(1000, 0))
        .unwrap();
    let mut audit = MemoryAuditLog::new();
    let t0 = Utc::now();

    let closed_feature = EntryFeatureRecord {
        feature_id: "feat-closed".to_owned(),
        feature_schema_version: 1,
        feature_snapshot_json: sample_snapshot_json("BTC/GBP", "2026-12-15T10:00:00+00:00"),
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
            &closed_feature,
            &mut audit,
        )
        .unwrap();
    let buy_at = t0 + chrono::Duration::seconds(1);
    assert!(ledger
        .record_fill_idempotent(
            "strategy_a",
            &fill(
                "fill-buy-1",
                "paper-strategy_a-kraken-1",
                "stra-ent-1",
                Side::Buy,
                50_000,
                "1.25",
                "500.00",
                buy_at,
            ),
            &mut audit,
        )
        .unwrap());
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
    assert!(ledger
        .record_fill_idempotent(
            "strategy_a",
            &fill(
                "fill-sell-1",
                "paper-strategy_a-kraken-2",
                "stra-exit-1",
                Side::Sell,
                51_000,
                "1.275",
                "510.00",
                sell_order_at + chrono::Duration::seconds(1),
            ),
            &mut audit,
        )
        .unwrap());

    // An open entry stays in setup_features and is omitted from the export.
    let open_feature = EntryFeatureRecord {
        feature_id: "feat-open".to_owned(),
        feature_schema_version: 1,
        feature_snapshot_json: sample_snapshot_json("ETH/GBP", "2026-12-15T11:00:00+00:00"),
        meta_filter_json: None,
        recorded_at_utc: t0 + chrono::Duration::seconds(10),
    };
    ledger
        .record_entry_order_accepted(
            "strb-ent-1",
            "paper-strategy_b-kraken-3",
            "strb-ent-1",
            "strategy_b",
            "ETH/GBP",
            "buy",
            OrderType::Limit,
            TimeInForce::Gtc,
            Decimal::new(1, 1),
            Some(Decimal::new(3_000, 0)),
            true,
            t0 + chrono::Duration::seconds(10),
            &open_feature,
            &mut audit,
        )
        .unwrap();
    drop(ledger);
    {
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
            .unwrap();
    }

    let before = std::fs::read(&db).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = std::fs::metadata(&db).unwrap().permissions();
        perms.set_mode(0o444);
        std::fs::set_permissions(&db, perms).unwrap();
    }

    let out = dir.path().join("dataset.jsonl");
    let bin = env!("CARGO_BIN_EXE_ballast-engine");
    let status = Command::new(bin)
        .args([
            "export-dataset",
            "--db",
            db.to_str().unwrap(),
            "--out",
            out.to_str().unwrap(),
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .expect("run export-dataset");
    assert!(status.success(), "export-dataset must succeed");

    let raw = std::fs::read_to_string(&out).unwrap();
    let lines: Vec<&str> = raw.lines().filter(|l| !l.trim().is_empty()).collect();
    assert_eq!(lines.len(), 1, "only closed trades are exported: {raw}");
    let value: Value = serde_json::from_str(lines[0]).unwrap();
    assert_no_binary_floats(&value);
    assert_eq!(value["feature_schema_version"], 1);
    assert_eq!(value["feature_id"], "feat-closed");
    assert_eq!(value["account_id"], "strategy_a");
    assert_eq!(value["regime"], "trend");
    assert_eq!(value["spread_bps"], "5");
    assert_eq!(value["expected_move_bps"], 250);
    assert_eq!(value["round_trip_cost_bps"], 180);
    assert_eq!(value["net_pnl_gbp"], "7.475");
    assert!(value["candle_close_utc"]
        .as_str()
        .is_some_and(|s| s.starts_with("2026-12-15T10:00:00")));
    assert_eq!(
        value["fee_tier"],
        "maker_bps=40;taker_bps=80;slippage_bps=5"
    );
    let indicators = value["indicators"].as_object().unwrap();
    for key in [
        "donchian_upper",
        "donchian_lower",
        "donchian_mid",
        "adx",
        "bollinger_upper",
        "bollinger_mid",
        "bollinger_lower",
        "bollinger_std_dev",
        "atr",
        "rsi",
        "z_score",
    ] {
        assert!(
            indicators.get(key).is_some_and(Value::is_string),
            "indicator {key} must be present as decimal text"
        );
    }

    // The database file is read-only to the process and byte-identical after export.
    assert_eq!(std::fs::read(&db).unwrap(), before);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = std::fs::metadata(&db).unwrap().permissions();
        perms.set_mode(0o644);
        std::fs::set_permissions(&db, perms).unwrap();
    }

    // A missing database fails closed without creating a file.
    let missing = dir.path().join("missing.sqlite");
    let out2 = dir.path().join("missing.jsonl");
    let status = Command::new(bin)
        .args([
            "export-dataset",
            "--db",
            missing.to_str().unwrap(),
            "--out",
            out2.to_str().unwrap(),
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .expect("run export-dataset on missing db");
    assert!(!status.success());
    assert!(!missing.exists());
}

#[test]
fn export_dataset_cli_refuses_a_newer_database_schema_version() {
    let dir = tempdir().unwrap();
    let db = dir.path().join("future.sqlite");
    {
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute_batch("PRAGMA user_version = 99;").unwrap();
    }
    let before = std::fs::read(&db).unwrap();
    let out = dir.path().join("future.jsonl");
    let bin = env!("CARGO_BIN_EXE_ballast-engine");
    let status = Command::new(bin)
        .args([
            "export-dataset",
            "--db",
            db.to_str().unwrap(),
            "--out",
            out.to_str().unwrap(),
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .expect("run export-dataset on future schema");
    assert!(!status.success());
    assert!(!out.exists());
    assert_eq!(std::fs::read(&db).unwrap(), before);
}
