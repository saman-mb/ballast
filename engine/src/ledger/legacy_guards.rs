//! Synthetic compatibility checks for legacy configuration and stored evidence.

use super::{column_exists, PaperLedger};
use crate::agent_brain::local_model::{Kind, Provider};
use crate::config::AgentConfig;
use crate::report::weekly_report;
use chrono::NaiveDate;
use rusqlite::{params, Connection};

#[test]
fn direct_agent_validation_rejects_unsafe_legacy_providers() {
    const LOCAL: &str = "http://127.0.0.1:8080/v1";
    const MODEL: &str = "synthetic-v1";
    let validate = |url: &str, model: &str| {
        AgentConfig {
            local_context: true,
            local_providers: vec![Provider {
                kind: Kind::Omlx,
                base_url: url.to_owned(),
                model: Some(model.to_owned()),
            }],
            ..AgentConfig::default()
        }
        .validate()
    };
    assert_eq!(validate(LOCAL, MODEL), Ok(()));
    for (url, model) in [
        ("http://example.invalid:8080/v1", MODEL),
        ("http://user@127.0.0.1:8080/v1", MODEL),
        ("http://127.0.0.1:8080/v2", MODEL),
        ("http://127.0.0.1:8080/v1?unexpected=1", MODEL),
        (LOCAL, "invalid model"),
    ] {
        assert_eq!(
            validate(url, model).unwrap_err(),
            "expected an http://loopback:port/v1 local provider",
            "case {url} / {model}"
        );
    }
}

const V8_COLUMNS: [(&str, &str); 4] = [
    ("fills", "slippage_gbp"),
    ("fills", "is_maker"),
    ("risk_rejections", "account_id"),
    ("daily_stats", "accounting_json"),
];

// Stable account keys, distinct strategies and uptime markers for each slot.
const ACCOUNTS: [(&str, &str, u32); 4] = [
    ("strategy_a", "trend_breakout", 1),
    ("strategy_b", "ema_momentum", 2),
    ("local_model_a", "volatility_squeeze", 4),
    ("local_model_b", "range_mean_reversion", 8),
];

const META: &str = r#"{ "feature_schema_version":1, "action":"approve", "size_multiplier":"1.00", "confidence":"0.75", "rationale":"synthetic" }"#;
const EVIDENCE: &str = r#"{ "local_model": { "mode":"local", "model":"synthetic-v1", "provider":"omlx", "action":"trend", "latency_ms":12, "error":null } }"#;
const SNAPSHOT: &str = concat!(
    r#"{"feature_schema_version":1,"symbol":"TEST/GBP","regime":"trend","#,
    r#""strategy_id":"trend_breakout","candle_close_utc":"2026-01-05T12:00:00Z","#,
    r#""spread_bps":"1","expected_move_bps":3,"round_trip_cost_bps":2,"#,
    r#""day_pnl_bps":0,"open_positions":0,"indicators":{},"fee_tier":"synthetic"}"#
);

fn fixture(version: u32) -> Connection {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(include_str!("../../../db/schema.sql"))
        .unwrap();
    if version == 7 {
        // Keep the actual schema constraints and remove only the v8 additions.
        conn.execute_batch(
            "ALTER TABLE fills DROP COLUMN slippage_gbp;
             ALTER TABLE fills DROP COLUMN is_maker;
             ALTER TABLE risk_rejections DROP COLUMN account_id;
             ALTER TABLE daily_stats DROP COLUMN accounting_json;
             PRAGMA user_version = 7;",
        )
        .unwrap();
    }
    let before: u32 = conn
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap();
    assert_eq!(before, version);
    for (table, column) in V8_COLUMNS {
        assert_eq!(column_exists(&conn, table, column).unwrap(), version == 8);
    }

    // Same table and index as runtime/accounts.rs, without starting the runtime.
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS context_decisions(
      id INTEGER PRIMARY KEY, decided_at TEXT NOT NULL, expires_at TEXT NOT NULL, evidence TEXT NOT NULL);
      CREATE INDEX IF NOT EXISTS context_by_time ON context_decisions(decided_at);",
    ).unwrap();
    conn.execute(
        "INSERT INTO context_decisions (id, decided_at, expires_at, evidence)
         VALUES (17, '2026-01-05T12:00:00Z', '2026-01-05T12:05:00Z', ?1)",
        [EVIDENCE],
    )
    .unwrap();

    for (account, strategy, uptime) in ACCOUNTS {
        conn.execute(
            "INSERT INTO paper_accounts
             (account_id, strategy_id, starting_equity_gbp, cash_gbp, updated_at_utc)
             VALUES (?1, ?2, '100', '100', '2026-01-05T12:00:00Z')",
            [account, strategy],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO daily_stats
             (utc_date, account_id, starting_equity_gbp, ending_equity_gbp, peak_equity_gbp,
              realized_pnl_gbp, unrealized_pnl_gbp, gross_edge_gbp, fees_gbp, slippage_gbp,
              net_pnl_gbp, trade_count, win_count, max_intraday_drawdown_bps,
              cost_gate_rejections, stale_feed_seconds, uptime_seconds, halt_count,
              profit_lock_count, regime_seconds_json)
             VALUES ('2026-01-05', ?1, '100', '100', '100',
                     '0', '0', '0', '0', '0', '0', 0, 0, 0, 0, 0, ?2, 0, 0, '{}')",
            params![account, uptime],
        )
        .unwrap();
    }

    // Raw historical rows only. No execution APIs or order simulation.
    conn.execute_batch(
        "INSERT INTO signals
         (signal_id, received_at_utc, source, venue, symbol, base_asset, quote_asset,
          side, intent, confidence, horizon, rationale, raw_json)
         VALUES ('s1', '2026-01-05T12:00:00Z', 'strategy', 'paper', 'TEST/GBP', 'TEST',
                 'GBP', 'buy', 'enter', '0.5', 'intraday', 'synthetic', '{}'),
                ('s2', '2026-01-05T12:01:00Z', 'strategy', 'paper', 'TEST/GBP', 'TEST',
                 'GBP', 'buy', 'enter', '0.5', 'intraday', 'synthetic', '{}');
         INSERT INTO orders
         (order_id, signal_id, created_at_utc, mode, venue, symbol, base_asset, quote_asset,
          side, order_type, time_in_force, quantity, limit_price, status)
         VALUES ('o1', 's1', '2026-01-05T12:00:00Z', 'paper', 'paper', 'TEST/GBP',
                 'TEST', 'GBP', 'buy', 'limit', 'gtc', '1', '1', 'filled');
         INSERT INTO fills
         (fill_id, order_id, filled_at_utc, base_asset, quote_asset, quantity, price,
          fee_amount, fee_asset, gbp_value, gbp_fx_rate, gbp_fx_source)
         VALUES ('f1', 'o1', '2026-01-05T12:00:00Z', 'TEST', 'GBP', '1', '1',
                 '0', 'GBP', '1', '1', 'synthetic');
         INSERT INTO risk_rejections
         (rejection_id, signal_id, rejected_at_utc, code, detail)
         VALUES ('r1', 's2', '2026-01-05T12:01:00Z', 'fixture', 'synthetic');",
    )
    .unwrap();
    conn.execute(
        "INSERT INTO setup_features
         (feature_id, signal_id, account_id, symbol, recorded_at_utc, feature_schema_version,
          feature_snapshot_json, meta_filter_json, closed_at_utc, net_pnl_gbp)
         VALUES ('with-meta', 's1', 'strategy_a', 'TEST/GBP', '2026-01-05T12:00:00Z',
                 1, ?1, ?2, '2026-01-05T12:04:00Z', '0'),
                ('without-meta', 's2', 'strategy_b', 'TEST/GBP', '2026-01-05T12:01:00Z',
                 1, ?1, NULL, NULL, NULL)",
        params![SNAPSHOT, META],
    )
    .unwrap();
    conn
}

fn assert_sql_survival(conn: &Connection) {
    let meta: String = conn.query_row(
        "SELECT meta_filter_json FROM setup_features WHERE feature_id='with-meta' AND account_id='strategy_a'",
        [], |r| r.get(0),
    ).unwrap();
    assert_eq!(meta, META);
    let evidence: String = conn
        .query_row(
            "SELECT evidence FROM context_decisions WHERE id=17",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(evidence, EVIDENCE);

    for sql in [
        "SELECT meta_filter_json IS NULL AND closed_at_utc IS NULL AND net_pnl_gbp IS NULL
         FROM setup_features WHERE feature_id='without-meta' AND account_id='strategy_b'",
        "SELECT slippage_gbp IS NULL AND is_maker IS NULL FROM fills WHERE fill_id='f1'",
        "SELECT account_id IS NULL FROM risk_rejections WHERE rejection_id='r1'",
        "SELECT COUNT(*) = 4 FROM daily_stats WHERE accounting_json IS NULL",
    ] {
        assert!(
            conn.query_row(sql, [], |r| r.get::<_, bool>(0)).unwrap(),
            "{sql}"
        );
    }
}

fn assert_application_readback(ledger: &PaperLedger) {
    // The closed-feature reader exposes the snapshot, not meta_filter_json.
    let features = ledger.load_closed_trade_features(None).unwrap();
    assert_eq!(features.len(), 1);
    assert_eq!(features[0].feature_id, "with-meta");
    assert_eq!(features[0].account_id, "strategy_a");
    assert_eq!(features[0].feature_snapshot_json, SNAPSHOT);

    let strategies = ledger.load_account_strategies().unwrap();
    assert_eq!(strategies.len(), ACCOUNTS.len());
    let today = NaiveDate::from_ymd_opt(2026, 1, 12).unwrap();
    let report = weekly_report(ledger, None, today).unwrap();
    assert_eq!(report.accounts.len(), ACCOUNTS.len());
    for (account, strategy, uptime) in ACCOUNTS {
        assert_eq!(strategies[account], strategy);
        let records = ledger.load_daily_records(account, 1).unwrap();
        assert_eq!(records.len(), 1);
        assert!(records[0].accounting.is_none());
        assert_eq!(records[0].day.uptime_seconds, u64::from(uptime));
        assert_eq!(
            report.accounts[account].weeks[0].totals.uptime_seconds,
            u64::from(uptime)
        );
    }

    // Only one legacy day is present. Check cohort membership, not economics.
    for (cohort, uptime) in [("control", 3), ("local_model", 12)] {
        let summary = &report.cohorts[cohort];
        assert_eq!(summary.complete_weeks, 0);
        assert_eq!(summary.incomplete_weeks, 1);
        assert_eq!(summary.weeks[0].totals.uptime_seconds, uptime);
        assert_eq!(summary.weeks[0].missing_days.len(), 6);
        assert!(summary.weeks[0].outcome.is_none());
    }
    assert_eq!(report.comparisons["local_model"].matched_weeks, 0);
}

fn check_history(version: u32) {
    let ledger = PaperLedger::init_conn(fixture(version)).unwrap();
    assert_eq!(ledger.schema_version().unwrap(), 9);
    for (table, column) in V8_COLUMNS {
        assert!(
            column_exists(&ledger.conn, table, column).unwrap(),
            "{table}.{column}"
        );
    }
    assert_sql_survival(&ledger.conn);
    assert_application_readback(&ledger);
}

#[test]
fn v7_migration_preserves_legacy_evidence_and_cohorts() {
    check_history(7);
}

#[test]
fn native_v8_preserves_legacy_evidence_and_cohorts() {
    check_history(8);
}
