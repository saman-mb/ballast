#![allow(dead_code)]

use rusqlite::{params, Connection};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

const SCHEMA: &str = include_str!("../../../db/schema.sql");

/// Create a fixture ledger with schema v7, one kill-switch event, one filled
/// order/fill, `open_orders` open or partially-filled paper orders (plus one
/// filled order that must not be counted), and two paper accounts.
pub fn create_fixture_db(path: &Path, kill_engaged: bool, kill_reason: &str, open_orders: usize) {
    let conn = Connection::open(path).unwrap();
    conn.execute_batch(SCHEMA).unwrap();
    conn.execute(
        "INSERT INTO kill_switch_events (event_id, occurred_at_utc, engaged, reason, actor)
         VALUES (?1, ?2, ?3, ?4, 'fixture')",
        params![
            "evt-fixture",
            "2026-12-14T00:00:00Z",
            i32::from(kill_engaged),
            kill_reason
        ],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO signals (signal_id, received_at_utc, source, venue, symbol, base_asset, quote_asset, side, intent, confidence, horizon, rationale, raw_json)
         VALUES ('sig-fixture', '2026-12-14T00:00:00Z', 'strategy', 'paper', 'BTC/GBP', 'BTC', 'GBP', 'buy', 'enter', 'high', 'intraday', 'fixture', '{}')",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO orders (order_id, signal_id, created_at_utc, mode, venue, symbol, base_asset, quote_asset, side, order_type, time_in_force, quantity, limit_price, status)
         VALUES ('ord-filled', 'sig-fixture', '2026-12-14T00:00:00Z', 'paper', 'paper', 'BTC/GBP', 'BTC', 'GBP', 'buy', 'market', 'ioc', '0.001', NULL, 'filled')",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO fills (fill_id, order_id, filled_at_utc, base_asset, quote_asset, quantity, price, fee_amount, fee_asset, gbp_value, gbp_fx_rate, gbp_fx_source)
         VALUES ('fill-fixture', 'ord-filled', '2026-12-14T00:00:01Z', 'BTC', 'GBP', '0.001', '50000.25', '0.12', 'GBP', '50.00025', '1', 'native_gbp')",
        [],
    )
    .unwrap();
    for index in 0..open_orders {
        let status = if index % 2 == 0 {
            "open"
        } else {
            "partially_filled"
        };
        conn.execute(
            "INSERT INTO paper_open_orders (order_id, client_order_id, account_id, symbol, side, order_type, time_in_force, quantity, filled_quantity, limit_price, post_only, created_at_utc, status, updated_at_utc)
             VALUES (?1, ?2, 'strategy_a', 'BTC/GBP', 'buy', 'limit', 'gtc', '0.010', '0.000', '50000.00', 0, '2026-12-14T00:00:00Z', ?3, '2026-12-14T00:00:00Z')",
            params![
                format!("ord-open-{index}"),
                format!("cid-open-{index}"),
                status
            ],
        )
        .unwrap();
    }
    conn.execute(
        "INSERT INTO paper_open_orders (order_id, client_order_id, account_id, symbol, side, order_type, time_in_force, quantity, filled_quantity, limit_price, post_only, created_at_utc, status, updated_at_utc)
         VALUES ('ord-done', 'cid-done', 'strategy_a', 'BTC/GBP', 'buy', 'limit', 'gtc', '0.010', '0.010', '50000.00', 0, '2026-12-14T00:00:00Z', 'filled', '2026-12-14T00:00:00Z')",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO paper_accounts (account_id, strategy_id, starting_equity_gbp, cash_gbp, updated_at_utc)
         VALUES ('strategy_a', 'strategy_a', '1000.00', '1012.3456789012345678', '2026-12-14T00:00:00Z')",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO paper_accounts (account_id, strategy_id, starting_equity_gbp, cash_gbp, updated_at_utc)
         VALUES ('strategy_b', 'strategy_b', '500.00', '500.0000', '2026-12-14T00:00:00Z')",
        [],
    )
    .unwrap();
}

/// Create a fixture ledger with two accounts, positions, working and filled
/// orders, fills with GBP columns, audit rows, equity snapshots, daily stats,
/// and setup-feature regime snapshots.
pub fn create_dashboard_fixture_db(path: &Path) {
    let conn = Connection::open(path).unwrap();
    conn.execute_batch(SCHEMA).unwrap();
    conn.execute_batch(
        r#"
        INSERT INTO kill_switch_events (event_id, occurred_at_utc, engaged, reason, actor)
        VALUES ('evt-default', '2026-12-14T00:00:00Z', 1, 'scaffold default: trading disabled until an operator clears the kill switch', 'system');
        INSERT INTO kill_switch_events (event_id, occurred_at_utc, engaged, reason, actor)
        VALUES ('evt-cleared', '2026-12-14T12:45:00Z', 0, 'operator cleared for paper validation', 'operator_cli');

        INSERT INTO paper_accounts (account_id, strategy_id, starting_equity_gbp, cash_gbp, updated_at_utc)
        VALUES ('strategy_a', 'trend_breakout', '1000.00', '1012.104321', '2026-12-14T10:00:01Z');
        INSERT INTO paper_accounts (account_id, strategy_id, starting_equity_gbp, cash_gbp, updated_at_utc)
        VALUES ('strategy_b', 'range_mean_reversion', '1000.00', '994.79', '2026-12-14T11:00:02Z');

        INSERT INTO signals (signal_id, received_at_utc, source, venue, symbol, base_asset, quote_asset, side, intent, confidence, horizon, rationale, raw_json)
        VALUES ('sig-a-1', '2026-12-14T09:00:00Z', 'strategy', 'paper', 'BTC/GBP', 'BTC', 'GBP', 'buy', 'enter', 'high', 'intraday', 'fixture', '{}');
        INSERT INTO signals (signal_id, received_at_utc, source, venue, symbol, base_asset, quote_asset, side, intent, confidence, horizon, rationale, raw_json)
        VALUES ('sig-b-1', '2026-12-14T12:35:00Z', 'strategy', 'paper', 'ETH/GBP', 'ETH', 'GBP', 'sell', 'exit', 'medium', 'intraday', 'fixture', '{}');
        INSERT INTO risk_rejections (rejection_id, signal_id, rejected_at_utc, code, detail)
        VALUES ('rej-a-1', 'sig-a-1', '2026-12-14T12:44:00Z', 'cost_gate', 'expected move below cost gate');

        INSERT INTO orders (order_id, signal_id, created_at_utc, mode, venue, symbol, base_asset, quote_asset, side, order_type, time_in_force, quantity, limit_price, status)
        VALUES ('ord-a-filled', 'sig-a-1', '2026-12-14T10:00:00Z', 'paper', 'paper', 'BTC/GBP', 'BTC', 'GBP', 'buy', 'market', 'ioc', '0.001', NULL, 'filled');
        INSERT INTO orders (order_id, signal_id, created_at_utc, mode, venue, symbol, base_asset, quote_asset, side, order_type, time_in_force, quantity, limit_price, status)
        VALUES ('ord-b-filled', 'sig-b-1', '2026-12-14T11:00:00Z', 'paper', 'paper', 'ETH/GBP', 'ETH', 'GBP', 'sell', 'market', 'ioc', '0.02', NULL, 'filled');
        INSERT INTO orders (order_id, signal_id, created_at_utc, mode, venue, symbol, base_asset, quote_asset, side, order_type, time_in_force, quantity, limit_price, status)
        VALUES ('ord-a-open', 'sig-a-1', '2026-12-14T12:00:00Z', 'paper', 'paper', 'BTC/GBP', 'BTC', 'GBP', 'buy', 'limit', 'gtc', '0.01', '50000.00', 'open');
        INSERT INTO orders (order_id, signal_id, created_at_utc, mode, venue, symbol, base_asset, quote_asset, side, order_type, time_in_force, quantity, limit_price, status)
        VALUES ('ord-b-partial', 'sig-b-1', '2026-12-14T12:30:00Z', 'paper', 'paper', 'ETH/GBP', 'ETH', 'GBP', 'buy', 'limit', 'gtc', '0.05', '2000.00', 'partially_filled');

        INSERT INTO paper_open_orders (order_id, client_order_id, account_id, symbol, side, order_type, time_in_force, quantity, filled_quantity, limit_price, post_only, created_at_utc, status, updated_at_utc)
        VALUES ('ord-a-filled', 'cid-a-filled', 'strategy_a', 'BTC/GBP', 'buy', 'market', 'ioc', '0.001', '0.001', NULL, 0, '2026-12-14T10:00:00Z', 'filled', '2026-12-14T10:00:01Z');
        INSERT INTO paper_open_orders (order_id, client_order_id, account_id, symbol, side, order_type, time_in_force, quantity, filled_quantity, limit_price, post_only, created_at_utc, status, updated_at_utc)
        VALUES ('ord-b-filled', 'cid-b-filled', 'strategy_b', 'ETH/GBP', 'sell', 'market', 'ioc', '0.02', '0.02', NULL, 0, '2026-12-14T11:00:00Z', 'filled', '2026-12-14T11:00:02Z');
        INSERT INTO paper_open_orders (order_id, client_order_id, account_id, symbol, side, order_type, time_in_force, quantity, filled_quantity, limit_price, post_only, created_at_utc, status, updated_at_utc)
        VALUES ('ord-a-open', 'cid-a-open', 'strategy_a', 'BTC/GBP', 'buy', 'limit', 'gtc', '0.01', '0', '50000.00', 0, '2026-12-14T12:00:00Z', 'open', '2026-12-14T12:00:00Z');
        INSERT INTO paper_open_orders (order_id, client_order_id, account_id, symbol, side, order_type, time_in_force, quantity, filled_quantity, limit_price, post_only, created_at_utc, status, updated_at_utc)
        VALUES ('ord-b-partial', 'cid-b-partial', 'strategy_b', 'ETH/GBP', 'buy', 'limit', 'gtc', '0.05', '0.02', '2000.00', 0, '2026-12-14T12:30:00Z', 'partially_filled', '2026-12-14T12:31:00Z');

        INSERT INTO fills (fill_id, order_id, filled_at_utc, base_asset, quote_asset, quantity, price, fee_amount, fee_asset, gbp_value, gbp_fx_rate, gbp_fx_source)
        VALUES ('fill-a-1', 'ord-a-filled', '2026-12-14T10:00:01Z', 'BTC', 'GBP', '0.001', '50000.25', '0.12', 'GBP', '50.00025', '1', 'native_gbp');
        INSERT INTO fills (fill_id, order_id, filled_at_utc, base_asset, quote_asset, quantity, price, fee_amount, fee_asset, gbp_value, gbp_fx_rate, gbp_fx_source)
        VALUES ('fill-b-1', 'ord-b-filled', '2026-12-14T11:00:02Z', 'ETH', 'GBP', '0.02', '2000.50', '0.08', 'GBP', '40.01', '1', 'native_gbp');

        INSERT INTO paper_positions (account_id, symbol, quantity, avg_entry_price, updated_at_utc)
        VALUES ('strategy_a', 'BTC/GBP', '0.001', '50000.25', '2026-12-14T10:00:01Z');
        INSERT INTO paper_positions (account_id, symbol, quantity, avg_entry_price, updated_at_utc)
        VALUES ('strategy_b', 'ETH/GBP', '0.02', '2000.50', '2026-12-14T11:00:02Z');
        INSERT INTO paper_positions (account_id, symbol, quantity, avg_entry_price, updated_at_utc)
        VALUES ('strategy_b', 'SOL/GBP', '0', '120.00', '2026-12-14T11:00:03Z');

        INSERT INTO equity_snapshots (snapshot_id, account_id, recorded_at_utc, equity_gbp)
        VALUES ('eq-a-1', 'strategy_a', '2026-12-12T00:00:00Z', '1000.00');
        INSERT INTO equity_snapshots (snapshot_id, account_id, recorded_at_utc, equity_gbp)
        VALUES ('eq-a-2', 'strategy_a', '2026-12-13T00:00:00Z', '1010.00');
        INSERT INTO equity_snapshots (snapshot_id, account_id, recorded_at_utc, equity_gbp)
        VALUES ('eq-a-3', 'strategy_a', '2026-12-14T00:00:00Z', '1013.354321');
        INSERT INTO equity_snapshots (snapshot_id, account_id, recorded_at_utc, equity_gbp)
        VALUES ('eq-b-1', 'strategy_b', '2026-12-12T00:00:00Z', '1000.00');
        INSERT INTO equity_snapshots (snapshot_id, account_id, recorded_at_utc, equity_gbp)
        VALUES ('eq-b-2', 'strategy_b', '2026-12-13T00:00:00Z', '990.00');
        INSERT INTO equity_snapshots (snapshot_id, account_id, recorded_at_utc, equity_gbp)
        VALUES ('eq-b-3', 'strategy_b', '2026-12-14T00:00:00Z', '995.29');

        INSERT INTO daily_stats (utc_date, account_id, starting_equity_gbp, ending_equity_gbp, peak_equity_gbp, realized_pnl_gbp, unrealized_pnl_gbp, gross_edge_gbp, fees_gbp, slippage_gbp, net_pnl_gbp, trade_count, win_count, max_intraday_drawdown_bps, cost_gate_rejections, stale_feed_seconds, uptime_seconds, halt_count, profit_lock_count, regime_seconds_json)
        VALUES ('2026-12-13', 'strategy_a', '1000.00', '1005.75', '1005.75', '5.75', '0', '5.75', '0.50', '0', '5.25', 1, 1, 0, 0, 0, 86400, 0, 0, '{}');
        INSERT INTO daily_stats (utc_date, account_id, starting_equity_gbp, ending_equity_gbp, peak_equity_gbp, realized_pnl_gbp, unrealized_pnl_gbp, gross_edge_gbp, fees_gbp, slippage_gbp, net_pnl_gbp, trade_count, win_count, max_intraday_drawdown_bps, cost_gate_rejections, stale_feed_seconds, uptime_seconds, halt_count, profit_lock_count, regime_seconds_json)
        VALUES ('2026-12-14', 'strategy_a', '1005.75', '1013.354321', '1013.354321', '7.604321', '0', '7.604321', '0.15', '0', '7.454321', 1, 1, 0, 0, 0, 86400, 0, 0, '{}');
        INSERT INTO daily_stats (utc_date, account_id, starting_equity_gbp, ending_equity_gbp, peak_equity_gbp, realized_pnl_gbp, unrealized_pnl_gbp, gross_edge_gbp, fees_gbp, slippage_gbp, net_pnl_gbp, trade_count, win_count, max_intraday_drawdown_bps, cost_gate_rejections, stale_feed_seconds, uptime_seconds, halt_count, profit_lock_count, regime_seconds_json)
        VALUES ('2026-12-13', 'strategy_b', '1000.00', '998.00', '1000.00', '-2.00', '0', '0', '0.10', '0', '-2.10', 1, 0, 0, 0, 0, 86400, 0, 0, '{}');
        INSERT INTO daily_stats (utc_date, account_id, starting_equity_gbp, ending_equity_gbp, peak_equity_gbp, realized_pnl_gbp, unrealized_pnl_gbp, gross_edge_gbp, fees_gbp, slippage_gbp, net_pnl_gbp, trade_count, win_count, max_intraday_drawdown_bps, cost_gate_rejections, stale_feed_seconds, uptime_seconds, halt_count, profit_lock_count, regime_seconds_json)
        VALUES ('2026-12-14', 'strategy_b', '998.00', '995.29', '998.00', '-2.71', '0', '0', '0.10', '0', '-2.81', 1, 0, 0, 0, 0, 86400, 0, 0, '{}');

        INSERT INTO setup_features (feature_id, signal_id, account_id, recorded_at_utc, feature_schema_version, feature_snapshot_json, meta_filter_json, outcome_net_bps)
        VALUES ('sf-a-btc', 'sig-a-1', 'strategy_a', '2026-12-14T09:30:00Z', 1, '{"feature_schema_version":1,"symbol":"BTC/GBP","regime":"range"}', NULL, NULL);
        INSERT INTO setup_features (feature_id, signal_id, account_id, recorded_at_utc, feature_schema_version, feature_snapshot_json, meta_filter_json, outcome_net_bps)
        VALUES ('sf-b-eth', 'sig-b-1', 'strategy_b', '2026-12-14T10:15:00Z', 1, '{"feature_schema_version":1,"symbol":"ETH/GBP","regime":"chaos"}', NULL, NULL);
        INSERT INTO setup_features (feature_id, signal_id, account_id, recorded_at_utc, feature_schema_version, feature_snapshot_json, meta_filter_json, outcome_net_bps)
        VALUES ('sf-b-sol', 'sig-b-1', 'strategy_b', '2026-12-14T10:16:00Z', 1, '{"feature_schema_version":1,"symbol":"SOL/GBP","regime":"illiquid"}', NULL, NULL);
        "#
    )
    .unwrap();
}

/// Serve one loopback health response on an ephemeral port.
pub fn serve_once(body: &'static str) -> (SocketAddr, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    listener.set_nonblocking(true).unwrap();
    let handle = thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_nonblocking(false);
                    let mut buf = [0u8; 1024];
                    let _ = stream.read(&mut buf);
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = stream.write_all(response.as_bytes());
                    return;
                }
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(10));
                }
                Err(_) => return,
            }
        }
    });
    (addr, handle)
}
