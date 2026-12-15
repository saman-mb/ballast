//! Snapshot queries use a separate query-only SQLite handle. Explicit columns
//! prevent new ledger fields silently becoming desktop data.
use super::*;
use ballast_protocol::{SessionMode, Snapshot};
use rusqlite::types::ValueRef;
use serde_json::{json, Value};

fn rows(ledger: &PaperLedger, sql: &str) -> Result<Vec<Value>, String> {
    let mut statement = ledger.conn.prepare(sql).map_err(db)?;
    let values = statement
        .query_map([], |row| {
            let mut item = serde_json::Map::new();
            for (i, name) in row.as_ref().column_names().enumerate() {
                let value = match row.get_ref(i)? {
                    ValueRef::Null => Value::Null,
                    ValueRef::Integer(v) => Value::from(v),
                    ValueRef::Real(v) => Value::from(v),
                    ValueRef::Text(_) => Value::String(row.get(i)?),
                    ValueRef::Blob(_) => return Err(rusqlite::Error::InvalidQuery),
                };
                item.insert(name.into(), value);
            }
            Ok(Value::Object(item))
        })
        .map_err(db)?
        .collect::<Result<_, _>>()
        .map_err(db)?;
    Ok(values)
}

pub(super) fn read(
    service: &Service,
    ledger: &PaperLedger,
    revision: u64,
) -> Result<Snapshot, String> {
    let weekly =
        crate::report::weekly_report(ledger, None, chrono::Utc::now().date_naive()).map_err(db)?;
    let tx = ledger.transaction().map_err(db)?;
    let mut health: Value = serde_json::from_str(&service.health.render_body()).map_err(db)?;
    let telemetry: Value =
        serde_json::from_str(&service.health.render_telemetry_body()).map_err(db)?;
    let kill = ledger.latest_kill_switch().map_err(db)?;
    // Newly persisted HALT is effective even before the next telemetry tick.
    if kill.is_engaged() {
        health["status"] = json!("halt");
        health["reason"] = json!(kill.reason());
        health["kill_switch_engaged"] = json!(true);
    } else if health.get("kill_switch_engaged").is_none() {
        health["kill_switch_engaged"] = json!(false);
    }
    let mut history = ledger
        .conn
        .prepare("SELECT evidence FROM context_decisions ORDER BY rowid DESC LIMIT 32")
        .map_err(db)?;
    let decisions = history
        .query_map([], |r| r.get::<_, String>(0))
        .map_err(db)?
        .map(|s| serde_json::from_str::<Value>(&s.map_err(db)?).map_err(db))
        .collect::<Result<Vec<_>, _>>()?;
    let accounts = rows(
        ledger,
        "SELECT account_id,strategy_id,starting_equity_gbp,cash_gbp,updated_at_utc
        FROM paper_accounts ORDER BY account_id",
    )?;
    let positions = rows(
        ledger,
        "SELECT account_id,symbol,quantity,avg_entry_price,updated_at_utc
        FROM paper_positions WHERE CAST(quantity AS NUMERIC) != 0 ORDER BY account_id,symbol",
    )?;
    let orders = rows(
        ledger,
        "SELECT o.order_id,p.account_id,o.created_at_utc,o.symbol,o.side,
        o.order_type,o.quantity,o.limit_price,o.status,p.filled_quantity
        FROM orders o LEFT JOIN paper_open_orders p ON o.order_id=p.order_id
        WHERE o.mode='paper' ORDER BY o.rowid DESC LIMIT 256",
    )?;
    let trades = rows(ledger,"SELECT f.fill_id,f.order_id,p.account_id,f.filled_at_utc,
        o.symbol,o.side,f.quantity,f.price,f.fee_amount,f.fee_asset,f.gbp_value,f.gbp_fx_rate,
        f.gbp_fx_source,f.slippage_gbp,f.is_maker FROM fills f
        JOIN orders o ON o.order_id=f.order_id LEFT JOIN paper_open_orders p ON f.order_id=p.order_id
        WHERE o.mode='paper' ORDER BY f.rowid DESC LIMIT 256")?;
    let equity = rows(
        ledger,
        "SELECT account_id,recorded_at_utc,equity_gbp FROM
        (SELECT rowid AS seq,account_id,recorded_at_utc,equity_gbp FROM equity_snapshots
        ORDER BY rowid DESC LIMIT 4096) ORDER BY recorded_at_utc,seq",
    )?;
    let audit = rows(ledger,"SELECT occurred_at_utc,
        CASE WHEN engaged THEN 'halt' ELSE 'clear' END AS kind,actor,reason FROM kill_switch_events
        UNION ALL SELECT changed_at,'strategy',account_id,previous || ' -> ' || active FROM strategy_changes
        UNION ALL SELECT rejected_at_utc,'rejection',account_id,code || ': ' || detail FROM risk_rejections
        ORDER BY occurred_at_utc DESC LIMIT 128")?;
    let daily_stats = rows(
        ledger,
        "SELECT utc_date,account_id,starting_equity_gbp,ending_equity_gbp,
        peak_equity_gbp,realized_pnl_gbp,unrealized_pnl_gbp,gross_edge_gbp,fees_gbp,slippage_gbp,
        net_pnl_gbp,estimated_api_cost_gbp,trade_count,win_count,max_intraday_drawdown_bps,
        cost_gate_rejections,stale_feed_seconds,uptime_seconds,halt_count,profit_lock_count
        FROM daily_stats ORDER BY utc_date DESC,account_id LIMIT 512",
    )?;
    tx.commit().map_err(db)?;
    Ok(Snapshot {
        session_id: service.session.session_id.clone(),
        revision,
        mode: SessionMode::Paper,
        health,
        telemetry,
        weekly: serde_json::to_value(weekly).map_err(db)?,
        autonomy_enabled: load_autonomy_enabled(&service.path),
        decisions,
        accounts,
        positions,
        orders,
        trades,
        equity,
        audit,
        daily_stats,
    })
}
