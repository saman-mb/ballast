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

/// Daily closes preserve long-run history. Only combine recent marks written
/// together. A missing leg or an old asynchronously-timestamped mark is a gap.
fn portfolio_history(ledger: &PaperLedger, equity: &[Value]) -> Result<Vec<Value>, String> {
    use rust_decimal::Decimal;
    use std::collections::BTreeMap;

    let mut marks = BTreeMap::new();
    for row in equity {
        let index = match row["account_id"].as_str() {
            Some("strategy_a") => 0,
            Some("strategy_b") => 1,
            _ => continue,
        };
        let ts = row["recorded_at_utc"]
            .as_str()
            .ok_or("missing equity timestamp")?;
        marks.entry(ts).or_insert([None; 2])[index] = row["equity_gbp"]
            .as_str()
            .and_then(|v| v.parse::<Decimal>().ok());
    }
    let recent = marks
        .into_iter()
        .filter_map(|(ts, pair)| {
            let [Some(left), Some(right)] = pair else {
                return None;
            };
            Some((ts, left.checked_add(right)?))
        })
        .collect::<Vec<_>>();
    let daily = rows(
        ledger,
        "SELECT a.utc_date, a.ending_equity_gbp AS a, b.ending_equity_gbp AS b
        FROM daily_stats a JOIN daily_stats b ON a.utc_date=b.utc_date
        WHERE a.account_id='strategy_a' AND b.account_id='strategy_b'
        AND a.utc_date < date('now') ORDER BY a.utc_date DESC LIMIT 365",
    )?;
    let mut result = Vec::new();
    for row in daily.iter().rev() {
        let day = row["utc_date"].as_str().ok_or("missing equity day")?;
        let ts = format!("{day}T23:59:59Z");
        if recent
            .first()
            .is_some_and(|(first, _)| *first <= ts.as_str())
        {
            continue;
        }
        let leg = |key: &str| {
            row[key]
                .as_str()
                .and_then(|value| value.parse::<Decimal>().ok())
        };
        if let Some(total) = leg("a").and_then(|a| a.checked_add(leg("b")?)) {
            result.push(
                json!({"recorded_at_utc":ts,"equity_gbp":total.to_string(),"source":"day_end"}),
            );
        }
    }
    result.extend(recent.into_iter().map(
        |(ts, total)| json!({"recorded_at_utc":ts,"equity_gbp":total.to_string(),"source":"mark"}),
    ));
    Ok(result)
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
        "SELECT a.account_id,a.strategy_id,a.starting_equity_gbp,a.cash_gbp,a.updated_at_utc,c.owner AS exit_owner
        FROM paper_accounts a LEFT JOIN execution_checkpoint c USING(account_id) ORDER BY a.account_id",
    )?;
    let positions = rows(
        ledger,
        "SELECT p.account_id,p.symbol,p.quantity,p.avg_entry_price,p.updated_at_utc,
        c.owner AS exit_owner,s.peak_since_entry,s.bars_held,CAST(t.value AS TEXT) AS trailing_stop
        FROM paper_positions p LEFT JOIN execution_checkpoint c USING(account_id)
        LEFT JOIN strategy_state s ON s.account_id=p.account_id AND s.symbol=p.symbol
        LEFT JOIN json_each(c.trailing_json) t ON t.key=p.symbol
        WHERE CAST(p.quantity AS NUMERIC) != 0 ORDER BY p.account_id,p.symbol",
    )?;
    let orders = rows(
        ledger,
        "SELECT o.order_id,o.signal_id,p.account_id,o.created_at_utc,o.symbol,o.side,
        o.order_type,o.quantity,o.limit_price,o.status,p.filled_quantity
        FROM orders o LEFT JOIN paper_open_orders p ON o.order_id=p.order_id
        WHERE o.mode='paper' ORDER BY o.rowid DESC LIMIT 256",
    )?;
    let trades = rows(ledger,"SELECT f.fill_id,f.order_id,o.signal_id,p.account_id,f.filled_at_utc,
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
    let portfolio_equity = portfolio_history(ledger, &equity)?;
    let risk = rows(ledger,"SELECT account_id,utc_date,daily_loss_halted,profit_locked,manual_or_error_halted,
        stale_feed_halted,day_peak_pnl_bps,day_open_equity_gbp,day_peak_equity_gbp,max_intraday_drawdown_bps,
        error_streak,orders_today,updated_at_utc FROM risk_state ORDER BY account_id")?;
    let rejections = rows(ledger,"SELECT r.rejection_id,r.signal_id,r.rejected_at_utc,r.code,r.detail AS reason,
        r.account_id,s.symbol,s.side,s.intent FROM risk_rejections r LEFT JOIN signals s USING(signal_id)
        ORDER BY r.rowid DESC LIMIT 256")?;
    let signals = rows(ledger,"WITH attributed AS (
        SELECT o.signal_id,p.account_id,o.order_id,NULL AS rejection_code FROM
        (SELECT signal_id,order_id FROM orders WHERE mode='paper' ORDER BY rowid DESC LIMIT 256) o
        LEFT JOIN paper_open_orders p USING(order_id)
        UNION ALL SELECT signal_id,account_id,NULL,code FROM
        (SELECT signal_id,account_id,code FROM risk_rejections ORDER BY rowid DESC LIMIT 256))
        SELECT s.signal_id,s.received_at_utc,a.account_id,s.symbol,s.side,s.intent,a.order_id,a.rejection_code
        FROM attributed a JOIN signals s USING(signal_id) ORDER BY s.rowid DESC LIMIT 256")?;
    let strategy_changes = rows(
        ledger,
        "SELECT account_id,changed_at,previous,active
        FROM strategy_changes ORDER BY rowid DESC LIMIT 128",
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
        portfolio_equity,
        risk,
        rejections,
        signals,
        strategy_changes,
        audit,
        daily_stats,
    })
}
