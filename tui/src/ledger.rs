//! Read-only SQLite ledger access for the operator shell.
//!
//! The connection is opened with `SQLITE_OPEN_READ_ONLY` and `PRAGMA query_only = ON`.
//! The shell never creates, migrates, or writes the ledger.

use crate::regime::RegimeState;
use rusqlite::{Connection, OpenFlags};
use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

const BUSY_TIMEOUT: Duration = Duration::from_millis(250);
const RECENT_FILLS_LIMIT: i64 = 20;
const RECENT_ORDERS_LIMIT: i64 = 20;
const RECENT_AUDIT_LIMIT: usize = 20;
const REGIME_SCAN_LIMIT: i64 = 1000;

/// Account status from `paper_accounts`; decimal amounts stay exact text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountView {
    pub account_id: String,
    pub strategy_id: String,
    pub starting_equity_gbp: String,
    pub cash_gbp: String,
}

/// Open paper position from `paper_positions`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PositionView {
    pub account_id: String,
    pub symbol: String,
    pub quantity: String,
    pub avg_entry_price: String,
    pub updated_at_utc: String,
}

/// Working paper order from `paper_open_orders`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrderView {
    pub order_id: String,
    pub account_id: String,
    pub symbol: String,
    pub side: String,
    pub order_type: String,
    pub time_in_force: String,
    pub quantity: String,
    pub filled_quantity: String,
    pub limit_price: Option<String>,
    pub status: String,
    pub created_at_utc: String,
    pub updated_at_utc: String,
}

/// Recent fill joined with its working-order account and order side.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FillView {
    pub fill_id: String,
    pub order_id: String,
    pub account_id: Option<String>,
    pub filled_at_utc: String,
    pub symbol: String,
    pub side: Option<String>,
    pub quantity: String,
    pub price: String,
    pub fee_amount: String,
    pub fee_asset: String,
    pub gbp_value: String,
    pub gbp_fx_rate: String,
    pub gbp_fx_source: String,
}

/// Recent order audit row from `orders` with optional account attribution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecentOrderView {
    pub order_id: String,
    pub account_id: Option<String>,
    pub created_at_utc: String,
    pub symbol: String,
    pub side: String,
    pub order_type: String,
    pub quantity: String,
    pub limit_price: Option<String>,
    pub status: String,
}

/// Which ledger table an audit row came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuditKind {
    Signal,
    RiskRejection,
    Order,
    Fill,
    KillSwitch,
}

impl AuditKind {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Signal => "signal",
            Self::RiskRejection => "risk_rejection",
            Self::Order => "order",
            Self::Fill => "fill",
            Self::KillSwitch => "kill_switch",
        }
    }
}

/// One merged audit row across the five ledger audit tables.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuditEntry {
    pub occurred_at_utc: String,
    pub kind: AuditKind,
    pub account_id: Option<String>,
    pub summary: String,
}

/// Equity snapshot point from `equity_snapshots`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EquitySnapshotView {
    pub account_id: String,
    pub recorded_at_utc: String,
    pub equity_gbp: String,
}

/// Daily net PnL row from `daily_stats`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DailyStatView {
    pub account_id: String,
    pub utc_date: String,
    pub net_pnl_gbp: String,
    pub fees_gbp: String,
}

/// Facts read from the ledger, matching the operator `status` CLI plus the
/// dashboard panes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LedgerSnapshot {
    pub kill_switch_engaged: bool,
    pub kill_switch_reason: String,
    pub open_orders: usize,
    pub fills: usize,
    pub accounts: Vec<AccountView>,
    pub positions: Vec<PositionView>,
    pub working_orders: Vec<OrderView>,
    pub recent_fills: Vec<FillView>,
    pub recent_orders: Vec<RecentOrderView>,
    pub audit: Vec<AuditEntry>,
    pub equity_snapshots: Vec<EquitySnapshotView>,
    pub daily_stats: Vec<DailyStatView>,
    pub fill_counts_by_account: BTreeMap<String, usize>,
    pub ledger_regimes: BTreeMap<String, RegimeState>,
}

#[derive(Debug)]
pub struct ReadOnlyLedger {
    conn: Connection,
}

impl ReadOnlyLedger {
    /// Open the ledger strictly read-only with `query_only` enabled.
    pub fn open(path: &Path) -> Result<Self, String> {
        let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let conn = Connection::open_with_flags(path, flags)
            .map_err(|e| format!("open ledger {} read-only failed: {e}", path.display()))?;
        conn.busy_timeout(BUSY_TIMEOUT)
            .map_err(|e| format!("set ledger busy timeout failed: {e}"))?;
        conn.pragma_update(None, "query_only", true)
            .map_err(|e| format!("enable ledger query_only failed: {e}"))?;
        Ok(Self { conn })
    }

    /// Confirm SQLite reports `query_only` on this connection.
    pub fn is_query_only(&self) -> Result<bool, String> {
        let value: i64 = self
            .conn
            .query_row("PRAGMA query_only", [], |row| row.get(0))
            .map_err(|e| format!("read ledger query_only pragma failed: {e}"))?;
        Ok(value != 0)
    }

    /// Read the static operator facts plus dashboard panes.
    pub fn load_snapshot(&self) -> Result<LedgerSnapshot, String> {
        let (kill_switch_engaged, kill_switch_reason) = self.load_kill_switch()?;
        let open_orders = self.load_open_order_count()?;
        let fills = self.load_fill_count()?;
        let accounts = self.load_accounts()?;
        let positions = self.load_positions()?;
        let working_orders = self.load_working_orders()?;
        let recent_fills = self.load_recent_fills()?;
        let recent_orders = self.load_recent_orders()?;
        let equity_snapshots = self.load_equity_snapshots()?;
        let daily_stats = self.load_daily_stats()?;
        let fill_counts_by_account = self.load_fill_counts_by_account()?;
        let ledger_regimes = self.load_ledger_regimes()?;
        let audit = self.load_audit(&recent_fills, &recent_orders)?;

        Ok(LedgerSnapshot {
            kill_switch_engaged,
            kill_switch_reason,
            open_orders,
            fills,
            accounts,
            positions,
            working_orders,
            recent_fills,
            recent_orders,
            audit,
            equity_snapshots,
            daily_stats,
            fill_counts_by_account,
            ledger_regimes,
        })
    }

    fn load_kill_switch(&self) -> Result<(bool, String), String> {
        let latest: Option<(i64, String)> = {
            let mut stmt = self
                .conn
                .prepare(
                    "SELECT engaged, reason FROM kill_switch_events ORDER BY rowid DESC LIMIT 1",
                )
                .map_err(|e| format!("prepare kill switch query failed: {e}"))?;
            let mut rows = stmt
                .query([])
                .map_err(|e| format!("run kill switch query failed: {e}"))?;
            match rows
                .next()
                .map_err(|e| format!("read kill switch row failed: {e}"))?
            {
                Some(row) => Some((
                    row.get(0)
                        .map_err(|e| format!("read kill switch engaged failed: {e}"))?,
                    row.get(1)
                        .map_err(|e| format!("read kill switch reason failed: {e}"))?,
                )),
                None => None,
            }
        };
        Ok(match latest {
            Some((engaged, reason)) => (engaged != 0, reason),
            None => (
                true,
                "kill switch engaged by default (no kill-switch events)".to_owned(),
            ),
        })
    }

    fn load_open_order_count(&self) -> Result<usize, String> {
        let count: i64 = self
            .conn
            .query_row(
                "SELECT COUNT(*) FROM paper_open_orders WHERE status IN ('open', 'partially_filled')",
                [],
                |row| row.get(0),
            )
            .map_err(|e| format!("count open paper orders failed: {e}"))?;
        usize::try_from(count).map_err(|e| format!("invalid open order count {count}: {e}"))
    }

    fn load_fill_count(&self) -> Result<usize, String> {
        let count: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM fills", [], |row| row.get(0))
            .map_err(|e| format!("count fills failed: {e}"))?;
        usize::try_from(count).map_err(|e| format!("invalid fill count {count}: {e}"))
    }

    fn load_accounts(&self) -> Result<Vec<AccountView>, String> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT account_id, strategy_id, starting_equity_gbp, cash_gbp
                 FROM paper_accounts ORDER BY account_id",
            )
            .map_err(|e| format!("prepare accounts query failed: {e}"))?;
        let rows = stmt
            .query_map([], |row| {
                Ok(AccountView {
                    account_id: row.get(0)?,
                    strategy_id: row.get(1)?,
                    starting_equity_gbp: row.get(2)?,
                    cash_gbp: row.get(3)?,
                })
            })
            .map_err(|e| format!("run accounts query failed: {e}"))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("read accounts failed: {e}"))?;
        Ok(rows)
    }

    fn load_positions(&self) -> Result<Vec<PositionView>, String> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT account_id, symbol, quantity, avg_entry_price, updated_at_utc
                 FROM paper_positions ORDER BY account_id, symbol",
            )
            .map_err(|e| format!("prepare positions query failed: {e}"))?;
        let rows = stmt
            .query_map([], |row| {
                Ok(PositionView {
                    account_id: row.get(0)?,
                    symbol: row.get(1)?,
                    quantity: row.get(2)?,
                    avg_entry_price: row.get(3)?,
                    updated_at_utc: row.get(4)?,
                })
            })
            .map_err(|e| format!("run positions query failed: {e}"))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("read positions failed: {e}"))?;
        Ok(rows)
    }

    fn load_working_orders(&self) -> Result<Vec<OrderView>, String> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT order_id, account_id, symbol, side, order_type, time_in_force,
                        quantity, filled_quantity, limit_price, status, created_at_utc,
                        updated_at_utc
                 FROM paper_open_orders
                 WHERE status IN ('open', 'partially_filled')
                 ORDER BY created_at_utc ASC, rowid ASC",
            )
            .map_err(|e| format!("prepare open orders query failed: {e}"))?;
        let rows = stmt
            .query_map([], |row| {
                Ok(OrderView {
                    order_id: row.get(0)?,
                    account_id: row.get(1)?,
                    symbol: row.get(2)?,
                    side: row.get(3)?,
                    order_type: row.get(4)?,
                    time_in_force: row.get(5)?,
                    quantity: row.get(6)?,
                    filled_quantity: row.get(7)?,
                    limit_price: row.get(8)?,
                    status: row.get(9)?,
                    created_at_utc: row.get(10)?,
                    updated_at_utc: row.get(11)?,
                })
            })
            .map_err(|e| format!("run open orders query failed: {e}"))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("read open orders failed: {e}"))?;
        Ok(rows)
    }

    fn load_recent_fills(&self) -> Result<Vec<FillView>, String> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT f.fill_id, f.order_id, po.account_id, f.filled_at_utc,
                        f.base_asset || '/' || f.quote_asset, o.side,
                        f.quantity, f.price, f.fee_amount, f.fee_asset,
                        f.gbp_value, f.gbp_fx_rate, f.gbp_fx_source
                 FROM fills f
                 LEFT JOIN paper_open_orders po ON po.order_id = f.order_id
                 LEFT JOIN orders o ON o.order_id = f.order_id
                 ORDER BY f.filled_at_utc DESC, f.rowid DESC
                 LIMIT ?1",
            )
            .map_err(|e| format!("prepare fills query failed: {e}"))?;
        let rows = stmt
            .query_map([RECENT_FILLS_LIMIT], |row| {
                Ok(FillView {
                    fill_id: row.get(0)?,
                    order_id: row.get(1)?,
                    account_id: row.get(2)?,
                    filled_at_utc: row.get(3)?,
                    symbol: row.get(4)?,
                    side: row.get(5)?,
                    quantity: row.get(6)?,
                    price: row.get(7)?,
                    fee_amount: row.get(8)?,
                    fee_asset: row.get(9)?,
                    gbp_value: row.get(10)?,
                    gbp_fx_rate: row.get(11)?,
                    gbp_fx_source: row.get(12)?,
                })
            })
            .map_err(|e| format!("run fills query failed: {e}"))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("read fills failed: {e}"))?;
        Ok(rows)
    }

    fn load_recent_orders(&self) -> Result<Vec<RecentOrderView>, String> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT o.order_id, po.account_id, o.created_at_utc, o.symbol, o.side,
                        o.order_type, o.quantity, o.limit_price, o.status
                 FROM orders o
                 LEFT JOIN paper_open_orders po ON po.order_id = o.order_id
                 ORDER BY o.created_at_utc DESC, o.rowid DESC
                 LIMIT ?1",
            )
            .map_err(|e| format!("prepare orders query failed: {e}"))?;
        let rows = stmt
            .query_map([RECENT_ORDERS_LIMIT], |row| {
                Ok(RecentOrderView {
                    order_id: row.get(0)?,
                    account_id: row.get(1)?,
                    created_at_utc: row.get(2)?,
                    symbol: row.get(3)?,
                    side: row.get(4)?,
                    order_type: row.get(5)?,
                    quantity: row.get(6)?,
                    limit_price: row.get(7)?,
                    status: row.get(8)?,
                })
            })
            .map_err(|e| format!("run orders query failed: {e}"))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("read orders failed: {e}"))?;
        Ok(rows)
    }

    fn load_equity_snapshots(&self) -> Result<Vec<EquitySnapshotView>, String> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT account_id, recorded_at_utc, equity_gbp
                 FROM (SELECT rowid AS seq, * FROM equity_snapshots ORDER BY rowid DESC LIMIT 8192) ORDER BY recorded_at_utc ASC, seq ASC",
            )
            .map_err(|e| format!("prepare equity snapshots query failed: {e}"))?;
        let rows = stmt
            .query_map([], |row| {
                Ok(EquitySnapshotView {
                    account_id: row.get(0)?,
                    recorded_at_utc: row.get(1)?,
                    equity_gbp: row.get(2)?,
                })
            })
            .map_err(|e| format!("run equity snapshots query failed: {e}"))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("read equity snapshots failed: {e}"))?;
        Ok(rows)
    }

    fn load_daily_stats(&self) -> Result<Vec<DailyStatView>, String> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT account_id, utc_date, net_pnl_gbp, fees_gbp
                 FROM daily_stats ORDER BY utc_date ASC, account_id ASC",
            )
            .map_err(|e| format!("prepare daily stats query failed: {e}"))?;
        let rows = stmt
            .query_map([], |row| {
                Ok(DailyStatView {
                    account_id: row.get(0)?,
                    utc_date: row.get(1)?,
                    net_pnl_gbp: row.get(2)?,
                    fees_gbp: row.get(3)?,
                })
            })
            .map_err(|e| format!("run daily stats query failed: {e}"))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("read daily stats failed: {e}"))?;
        Ok(rows)
    }

    fn load_fill_counts_by_account(&self) -> Result<BTreeMap<String, usize>, String> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT po.account_id, COUNT(*)
                 FROM fills f
                 JOIN paper_open_orders po ON po.order_id = f.order_id
                 WHERE po.account_id IS NOT NULL
                 GROUP BY po.account_id",
            )
            .map_err(|e| format!("prepare fill counts query failed: {e}"))?;
        let rows = stmt
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
            })
            .map_err(|e| format!("run fill counts query failed: {e}"))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("read fill counts failed: {e}"))?;
        let mut counts = BTreeMap::new();
        for (account, count) in rows {
            let count = usize::try_from(count)
                .map_err(|e| format!("invalid fill count {count} for {account}: {e}"))?;
            counts.insert(account, count);
        }
        Ok(counts)
    }

    fn load_ledger_regimes(&self) -> Result<BTreeMap<String, RegimeState>, String> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT feature_snapshot_json FROM setup_features
                 ORDER BY recorded_at_utc DESC, rowid DESC LIMIT ?1",
            )
            .map_err(|e| format!("prepare setup_features query failed: {e}"))?;
        let rows = stmt
            .query_map([REGIME_SCAN_LIMIT], |row| row.get::<_, String>(0))
            .map_err(|e| format!("run setup_features query failed: {e}"))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("read setup_features failed: {e}"))?;
        let mut regimes = BTreeMap::new();
        for raw in rows {
            let Ok(value) = serde_json::from_str::<serde_json::Value>(&raw) else {
                continue;
            };
            let Some(symbol) = value.get("symbol").and_then(|v| v.as_str()) else {
                continue;
            };
            let Some(regime_raw) = value.get("regime").and_then(|v| v.as_str()) else {
                continue;
            };
            if regimes.contains_key(symbol) {
                continue;
            }
            if let Ok(regime) = RegimeState::parse(regime_raw) {
                regimes.insert(symbol.to_owned(), regime);
            }
        }
        Ok(regimes)
    }

    fn load_audit(
        &self,
        recent_fills: &[FillView],
        recent_orders: &[RecentOrderView],
    ) -> Result<Vec<AuditEntry>, String> {
        let mut entries = Vec::new();

        {
            let mut stmt = self
                .conn
                .prepare(
                    "SELECT signal_id, received_at_utc, symbol, side, intent FROM signals
                     ORDER BY received_at_utc DESC, rowid DESC LIMIT ?1",
                )
                .map_err(|e| format!("prepare signals audit query failed: {e}"))?;
            let rows = stmt
                .query_map([RECENT_FILLS_LIMIT], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, String>(4)?,
                    ))
                })
                .map_err(|e| format!("run signals audit query failed: {e}"))?
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| format!("read signals audit rows failed: {e}"))?;
            for (signal_id, received_at_utc, symbol, side, intent) in rows {
                entries.push(AuditEntry {
                    occurred_at_utc: received_at_utc,
                    kind: AuditKind::Signal,
                    account_id: None,
                    summary: format!("{symbol} {side} {intent} id={signal_id}"),
                });
            }
        }

        {
            let mut stmt = self
                .conn
                .prepare(
                    "SELECT rejection_id, signal_id, rejected_at_utc, code, detail
                     FROM risk_rejections
                     ORDER BY rejected_at_utc DESC, rowid DESC LIMIT ?1",
                )
                .map_err(|e| format!("prepare rejections audit query failed: {e}"))?;
            let rows = stmt
                .query_map([RECENT_FILLS_LIMIT], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, String>(4)?,
                    ))
                })
                .map_err(|e| format!("run rejections audit query failed: {e}"))?
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| format!("read rejections audit rows failed: {e}"))?;
            for (rejection_id, signal_id, rejected_at_utc, code, detail) in rows {
                entries.push(AuditEntry {
                    occurred_at_utc: rejected_at_utc,
                    kind: AuditKind::RiskRejection,
                    account_id: None,
                    summary: format!("{code}: {detail} signal={signal_id} id={rejection_id}"),
                });
            }
        }

        for order in recent_orders {
            entries.push(AuditEntry {
                occurred_at_utc: order.created_at_utc.clone(),
                kind: AuditKind::Order,
                account_id: order.account_id.clone(),
                summary: format!(
                    "{} {} {} status={}",
                    order.order_id, order.side, order.symbol, order.status
                ),
            });
        }

        for fill in recent_fills {
            entries.push(AuditEntry {
                occurred_at_utc: fill.filled_at_utc.clone(),
                kind: AuditKind::Fill,
                account_id: fill.account_id.clone(),
                summary: format!(
                    "{} {} {} qty={} price={} gbp_value={} fee={} {}",
                    fill.fill_id,
                    fill.side.as_deref().unwrap_or("unknown"),
                    fill.symbol,
                    fill.quantity,
                    fill.price,
                    fill.gbp_value,
                    fill.fee_amount,
                    fill.fee_asset
                ),
            });
        }

        {
            let mut stmt = self
                .conn
                .prepare(
                    "SELECT event_id, occurred_at_utc, engaged, reason, actor
                     FROM kill_switch_events
                     ORDER BY occurred_at_utc DESC, rowid DESC LIMIT ?1",
                )
                .map_err(|e| format!("prepare kill switch audit query failed: {e}"))?;
            let rows = stmt
                .query_map([RECENT_FILLS_LIMIT], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, i64>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, String>(4)?,
                    ))
                })
                .map_err(|e| format!("run kill switch audit query failed: {e}"))?
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| format!("read kill switch audit rows failed: {e}"))?;
            for (event_id, occurred_at_utc, engaged, reason, actor) in rows {
                entries.push(AuditEntry {
                    occurred_at_utc,
                    kind: AuditKind::KillSwitch,
                    account_id: None,
                    summary: format!(
                        "{}: {} actor={actor} id={event_id}",
                        if engaged != 0 { "ENGAGED" } else { "CLEAR" },
                        reason
                    ),
                });
            }
        }

        entries.sort_by(|a, b| b.occurred_at_utc.cmp(&a.occurred_at_utc));
        entries.truncate(RECENT_AUDIT_LIMIT);
        Ok(entries)
    }

    #[cfg(test)]
    fn attempt_write_for_test(&self, sql: &str) -> Result<usize, String> {
        self.conn.execute(sql, []).map_err(|e| e.to_string())
    }

    #[cfg(test)]
    fn attempt_batch_for_test(&self, sql: &str) -> Result<(), String> {
        self.conn.execute_batch(sql).map_err(|e| e.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn fixture_db(dir: &tempfile::TempDir) -> PathBuf {
        let path = dir.path().join("fixture.sqlite");
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(include_str!("../../db/schema.sql"))
            .unwrap();
        conn.execute(
            "INSERT INTO kill_switch_events (event_id, occurred_at_utc, engaged, reason, actor)
             VALUES ('evt-1', '2026-12-14T00:00:00Z', 0, 'operator cleared for paper validation', 'test')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO paper_accounts (account_id, strategy_id, starting_equity_gbp, cash_gbp, updated_at_utc)
             VALUES ('strategy_a', 'strategy_a', '1000.00', '1012.3456789012345678', '2026-12-14T00:00:00Z')",
            [],
        )
        .unwrap();
        path
    }

    #[test]
    fn connection_is_query_only_and_any_write_fails() {
        let dir = tempfile::tempdir().unwrap();
        let path = fixture_db(&dir);
        let ledger = ReadOnlyLedger::open(&path).unwrap();
        assert!(ledger.is_query_only().unwrap());

        let insert_err = ledger
            .attempt_write_for_test(
                "INSERT INTO paper_accounts (account_id, strategy_id, starting_equity_gbp, cash_gbp, updated_at_utc)
                 VALUES ('x', 'x', '1', '1', '2026-12-14T00:00:00Z')",
            )
            .unwrap_err();
        assert!(
            insert_err.contains("readonly") || insert_err.contains("query_only"),
            "{insert_err}"
        );

        let create_err = ledger
            .attempt_batch_for_test("CREATE TABLE tui_write_attempt (id TEXT)")
            .unwrap_err();
        assert!(
            create_err.contains("readonly") || create_err.contains("query_only"),
            "{create_err}"
        );

        let migrate_err = ledger
            .attempt_batch_for_test("PRAGMA user_version = 99")
            .unwrap_err();
        assert!(
            migrate_err.contains("readonly") || migrate_err.contains("query_only"),
            "{migrate_err}"
        );

        // The file still has the original schema version and rows.
        let verify = Connection::open(&path).unwrap();
        let version: u32 = verify
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap();
        assert_eq!(version, 8);
        let accounts: i64 = verify
            .query_row("SELECT COUNT(*) FROM paper_accounts", [], |row| row.get(0))
            .unwrap();
        assert_eq!(accounts, 1);
    }

    #[test]
    fn missing_ledger_is_an_error_and_is_not_created() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("does-not-exist.sqlite");
        let err = ReadOnlyLedger::open(&path).unwrap_err();
        assert!(err.contains("read-only"), "{err}");
        assert!(!path.exists());
    }

    #[test]
    fn snapshot_keeps_decimal_money_as_exact_text() {
        let dir = tempfile::tempdir().unwrap();
        let path = fixture_db(&dir);
        let ledger = ReadOnlyLedger::open(&path).unwrap();
        let snapshot = ledger.load_snapshot().unwrap();
        assert!(!snapshot.kill_switch_engaged);
        assert_eq!(
            snapshot.kill_switch_reason,
            "operator cleared for paper validation"
        );
        assert_eq!(snapshot.open_orders, 0);
        assert_eq!(snapshot.fills, 0);
        assert_eq!(snapshot.accounts.len(), 1);
        assert_eq!(snapshot.accounts[0].account_id, "strategy_a");
        assert_eq!(snapshot.accounts[0].strategy_id, "strategy_a");
        assert_eq!(snapshot.accounts[0].starting_equity_gbp, "1000.00");
        assert_eq!(snapshot.accounts[0].cash_gbp, "1012.3456789012345678");
    }

    #[test]
    fn snapshot_loads_positions_orders_fills_audit_curve_stats_and_ledger_regimes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rich.sqlite");
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(include_str!("../../db/schema.sql"))
            .unwrap();
        conn.execute_batch(
            "
            INSERT INTO kill_switch_events (event_id, occurred_at_utc, engaged, reason, actor)
            VALUES ('evt-1', '2026-12-14T00:00:00Z', 0, 'operator cleared for paper validation', 'fixture');

            INSERT INTO paper_accounts (account_id, strategy_id, starting_equity_gbp, cash_gbp, updated_at_utc)
            VALUES ('strategy_a', 'trend', '1000.00', '1012.104321', '2026-12-14T10:00:00Z');
            INSERT INTO paper_accounts (account_id, strategy_id, starting_equity_gbp, cash_gbp, updated_at_utc)
            VALUES ('strategy_b', 'range', '1000.00', '994.79', '2026-12-14T10:00:00Z');

            INSERT INTO signals (signal_id, received_at_utc, source, venue, symbol, base_asset, quote_asset, side, intent, confidence, horizon, rationale, raw_json)
            VALUES ('sig-a', '2026-12-14T09:00:00Z', 'strategy', 'paper', 'BTC/GBP', 'BTC', 'GBP', 'buy', 'enter', 'high', 'intraday', 'fixture', '{}');
            INSERT INTO risk_rejections (rejection_id, signal_id, rejected_at_utc, code, detail)
            VALUES ('rej-a', 'sig-a', '2026-12-14T09:00:01Z', 'cost_gate', 'expected move below cost gate');

            INSERT INTO orders (order_id, signal_id, created_at_utc, mode, venue, symbol, base_asset, quote_asset, side, order_type, time_in_force, quantity, limit_price, status)
            VALUES ('ord-a-1', 'sig-a', '2026-12-14T10:00:00Z', 'paper', 'paper', 'BTC/GBP', 'BTC', 'GBP', 'buy', 'market', 'ioc', '0.001', NULL, 'filled');
            INSERT INTO orders (order_id, signal_id, created_at_utc, mode, venue, symbol, base_asset, quote_asset, side, order_type, time_in_force, quantity, limit_price, status)
            VALUES ('ord-b-1', 'sig-a', '2026-12-14T11:00:00Z', 'paper', 'paper', 'ETH/GBP', 'ETH', 'GBP', 'sell', 'market', 'ioc', '0.02', NULL, 'filled');
            INSERT INTO orders (order_id, signal_id, created_at_utc, mode, venue, symbol, base_asset, quote_asset, side, order_type, time_in_force, quantity, limit_price, status)
            VALUES ('ord-a-open', 'sig-a', '2026-12-14T12:00:00Z', 'paper', 'paper', 'BTC/GBP', 'BTC', 'GBP', 'buy', 'limit', 'gtc', '0.01', '50000.00', 'open');

            INSERT INTO paper_open_orders (order_id, client_order_id, account_id, symbol, side, order_type, time_in_force, quantity, filled_quantity, limit_price, post_only, created_at_utc, status, updated_at_utc)
            VALUES ('ord-a-1', 'cid-a-1', 'strategy_a', 'BTC/GBP', 'buy', 'market', 'ioc', '0.001', '0.001', NULL, 0, '2026-12-14T10:00:00Z', 'filled', '2026-12-14T10:00:01Z');
            INSERT INTO paper_open_orders (order_id, client_order_id, account_id, symbol, side, order_type, time_in_force, quantity, filled_quantity, limit_price, post_only, created_at_utc, status, updated_at_utc)
            VALUES ('ord-b-1', 'cid-b-1', 'strategy_b', 'ETH/GBP', 'sell', 'market', 'ioc', '0.02', '0.02', NULL, 0, '2026-12-14T11:00:00Z', 'filled', '2026-12-14T11:00:02Z');
            INSERT INTO paper_open_orders (order_id, client_order_id, account_id, symbol, side, order_type, time_in_force, quantity, filled_quantity, limit_price, post_only, created_at_utc, status, updated_at_utc)
            VALUES ('ord-a-open', 'cid-a-open', 'strategy_a', 'BTC/GBP', 'buy', 'limit', 'gtc', '0.01', '0', '50000.00', 0, '2026-12-14T12:00:00Z', 'open', '2026-12-14T12:00:00Z');

            INSERT INTO fills (fill_id, order_id, filled_at_utc, base_asset, quote_asset, quantity, price, fee_amount, fee_asset, gbp_value, gbp_fx_rate, gbp_fx_source)
            VALUES ('fill-a-1', 'ord-a-1', '2026-12-14T10:00:01Z', 'BTC', 'GBP', '0.001', '50000.25', '0.12', 'GBP', '50.00025', '1', 'native_gbp');
            INSERT INTO fills (fill_id, order_id, filled_at_utc, base_asset, quote_asset, quantity, price, fee_amount, fee_asset, gbp_value, gbp_fx_rate, gbp_fx_source)
            VALUES ('fill-b-1', 'ord-b-1', '2026-12-14T11:00:02Z', 'ETH', 'GBP', '0.02', '2000.50', '0.08', 'GBP', '40.01', '1', 'native_gbp');

            INSERT INTO paper_positions (account_id, symbol, quantity, avg_entry_price, updated_at_utc)
            VALUES ('strategy_a', 'BTC/GBP', '0.001', '50000.25', '2026-12-14T10:00:01Z');
            INSERT INTO paper_positions (account_id, symbol, quantity, avg_entry_price, updated_at_utc)
            VALUES ('strategy_b', 'ETH/GBP', '0', '2000.50', '2026-12-14T11:00:02Z');

            INSERT INTO equity_snapshots (snapshot_id, account_id, recorded_at_utc, equity_gbp)
            VALUES ('eq-a-1', 'strategy_a', '2026-12-12T00:00:00Z', '1000.00');
            INSERT INTO equity_snapshots (snapshot_id, account_id, recorded_at_utc, equity_gbp)
            VALUES ('eq-a-2', 'strategy_a', '2026-12-13T00:00:00Z', '1005.50');
            INSERT INTO equity_snapshots (snapshot_id, account_id, recorded_at_utc, equity_gbp)
            VALUES ('eq-b-1', 'strategy_b', '2026-12-12T00:00:00Z', '1000.00');
            INSERT INTO equity_snapshots (snapshot_id, account_id, recorded_at_utc, equity_gbp)
            VALUES ('eq-b-2', 'strategy_b', '2026-12-13T00:00:00Z', '998.00');

            INSERT INTO daily_stats (utc_date, account_id, starting_equity_gbp, ending_equity_gbp, peak_equity_gbp, realized_pnl_gbp, unrealized_pnl_gbp, gross_edge_gbp, fees_gbp, slippage_gbp, net_pnl_gbp, trade_count, win_count, max_intraday_drawdown_bps, cost_gate_rejections, stale_feed_seconds, uptime_seconds, halt_count, profit_lock_count, regime_seconds_json)
            VALUES ('2026-12-13', 'strategy_a', '1000.00', '1005.50', '1005.50', '5.75', '0', '5.75', '0.50', '0', '5.25', 1, 1, 0, 0, 0, 86400, 0, 0, '{}');
            INSERT INTO daily_stats (utc_date, account_id, starting_equity_gbp, ending_equity_gbp, peak_equity_gbp, realized_pnl_gbp, unrealized_pnl_gbp, gross_edge_gbp, fees_gbp, slippage_gbp, net_pnl_gbp, trade_count, win_count, max_intraday_drawdown_bps, cost_gate_rejections, stale_feed_seconds, uptime_seconds, halt_count, profit_lock_count, regime_seconds_json)
            VALUES ('2026-12-14', 'strategy_a', '1005.50', '1012.104321', '1012.104321', '7.00', '0', '7.00', '0.15', '0', '6.854321', 1, 1, 0, 0, 0, 86400, 0, 0, '{}');

            INSERT INTO setup_features (feature_id, signal_id, account_id, recorded_at_utc, feature_schema_version, feature_snapshot_json, meta_filter_json, outcome_net_bps)
            VALUES ('sf-old', 'sig-a', 'strategy_a', '2026-12-14T08:00:00Z', 1, '{\"symbol\":\"BTC/GBP\",\"regime\":\"range\"}', NULL, NULL);
            INSERT INTO setup_features (feature_id, signal_id, account_id, recorded_at_utc, feature_schema_version, feature_snapshot_json, meta_filter_json, outcome_net_bps)
            VALUES ('sf-new', 'sig-a', 'strategy_a', '2026-12-14T09:00:00Z', 1, '{\"symbol\":\"BTC/GBP\",\"regime\":\"trend\"}', NULL, NULL);
            INSERT INTO setup_features (feature_id, signal_id, account_id, recorded_at_utc, feature_schema_version, feature_snapshot_json, meta_filter_json, outcome_net_bps)
            VALUES ('sf-sol', 'sig-a', 'strategy_b', '2026-12-14T09:30:00Z', 1, '{\"symbol\":\"SOL/GBP\",\"regime\":\"illiquid\"}', NULL, NULL);
            INSERT INTO setup_features (feature_id, signal_id, account_id, recorded_at_utc, feature_schema_version, feature_snapshot_json, meta_filter_json, outcome_net_bps)
            VALUES ('sf-bad', 'sig-a', 'strategy_b', '2026-12-14T09:40:00Z', 1, 'not json', NULL, NULL);
            ",
        )
        .unwrap();

        let ledger = ReadOnlyLedger::open(&path).unwrap();
        assert!(ledger.is_query_only().unwrap());
        let snapshot = ledger.load_snapshot().unwrap();

        assert!(ledger.is_query_only().unwrap());
        assert_eq!(snapshot.open_orders, 1);
        assert_eq!(snapshot.fills, 2);
        assert_eq!(snapshot.fill_counts_by_account["strategy_a"], 1);
        assert_eq!(snapshot.fill_counts_by_account["strategy_b"], 1);

        assert_eq!(snapshot.positions.len(), 2);
        assert_eq!(snapshot.positions[0].account_id, "strategy_a");
        assert_eq!(snapshot.positions[0].quantity, "0.001");
        assert_eq!(snapshot.positions[0].avg_entry_price, "50000.25");

        assert_eq!(snapshot.working_orders.len(), 1);
        assert_eq!(snapshot.working_orders[0].order_id, "ord-a-open");
        assert_eq!(snapshot.working_orders[0].account_id, "strategy_a");
        assert_eq!(
            snapshot.working_orders[0].limit_price.as_deref(),
            Some("50000.00")
        );

        assert_eq!(snapshot.recent_fills.len(), 2);
        let fill_a = snapshot
            .recent_fills
            .iter()
            .find(|f| f.fill_id == "fill-a-1")
            .unwrap();
        assert_eq!(fill_a.account_id.as_deref(), Some("strategy_a"));
        assert_eq!(fill_a.side.as_deref(), Some("buy"));
        assert_eq!(fill_a.symbol, "BTC/GBP");
        assert_eq!(fill_a.gbp_value, "50.00025");
        assert_eq!(fill_a.gbp_fx_rate, "1");
        assert_eq!(fill_a.gbp_fx_source, "native_gbp");
        assert_eq!(fill_a.fee_amount, "0.12");
        assert_eq!(fill_a.filled_at_utc, "2026-12-14T10:00:01Z");

        assert_eq!(snapshot.recent_orders.len(), 3);
        assert_eq!(snapshot.recent_orders[0].order_id, "ord-a-open");

        assert_eq!(snapshot.equity_snapshots.len(), 4);
        assert_eq!(snapshot.daily_stats.len(), 2);
        assert_eq!(
            snapshot.ledger_regimes.get("BTC/GBP"),
            Some(&RegimeState::Trend)
        );
        assert_eq!(
            snapshot.ledger_regimes.get("SOL/GBP"),
            Some(&RegimeState::Illiquid)
        );

        for kind in [
            AuditKind::Signal,
            AuditKind::RiskRejection,
            AuditKind::Order,
            AuditKind::Fill,
            AuditKind::KillSwitch,
        ] {
            assert!(
                snapshot.audit.iter().any(|row| row.kind == kind),
                "missing audit kind {}",
                kind.as_str()
            );
        }
        let fill_audit = snapshot
            .audit
            .iter()
            .find(|row| {
                row.kind == AuditKind::Fill && row.account_id.as_deref() == Some("strategy_a")
            })
            .unwrap();
        assert!(
            fill_audit.summary.contains("fill-a-1"),
            "{}",
            fill_audit.summary
        );

        // Every read above still ran on a query_only connection.
        assert!(ledger.is_query_only().unwrap());
        let err = ledger
            .attempt_write_for_test(
                "INSERT INTO kill_switch_events (event_id, occurred_at_utc, engaged, reason, actor)
                 VALUES ('evt-write', '2026-12-14T00:00:00Z', 1, 'x', 'tui')",
            )
            .unwrap_err();
        assert!(
            err.contains("readonly") || err.contains("query_only"),
            "{err}"
        );
    }
}
