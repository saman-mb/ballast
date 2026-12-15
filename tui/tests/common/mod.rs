#![allow(dead_code)]

use rusqlite::{params, Connection};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

const SCHEMA: &str = include_str!("../../../db/schema.sql");

/// Create a fixture ledger with schema v4, one kill-switch event, one filled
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
