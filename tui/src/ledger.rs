//! Read-only SQLite ledger access for the operator shell.
//!
//! The connection is opened with `SQLITE_OPEN_READ_ONLY` and `PRAGMA query_only = ON`.
//! The shell never creates, migrates, or writes the ledger.

use rusqlite::{Connection, OpenFlags};
use std::path::Path;
use std::time::Duration;

const BUSY_TIMEOUT: Duration = Duration::from_millis(250);

/// Account status from `paper_accounts`; decimal amounts stay exact text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountView {
    pub account_id: String,
    pub starting_equity_gbp: String,
    pub cash_gbp: String,
}

/// Facts read from the ledger, matching the operator `status` CLI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LedgerSnapshot {
    pub kill_switch_engaged: bool,
    pub kill_switch_reason: String,
    pub open_orders: usize,
    pub fills: usize,
    pub accounts: Vec<AccountView>,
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

    /// Read the same static facts as the operator `status` CLI.
    pub fn load_snapshot(&self) -> Result<LedgerSnapshot, String> {
        let latest_kill_switch: Option<(i64, String)> = {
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
        let (kill_switch_engaged, kill_switch_reason) = match latest_kill_switch {
            Some((engaged, reason)) => (engaged != 0, reason),
            None => (
                true,
                "kill switch engaged by default (no kill-switch events)".to_owned(),
            ),
        };

        let open_order_count: i64 = self
            .conn
            .query_row(
                "SELECT COUNT(*) FROM paper_open_orders WHERE status IN ('open', 'partially_filled')",
                [],
                |row| row.get(0),
            )
            .map_err(|e| format!("count open paper orders failed: {e}"))?;
        let open_orders = usize::try_from(open_order_count)
            .map_err(|e| format!("invalid open order count {open_order_count}: {e}"))?;

        let fill_count: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM fills", [], |row| row.get(0))
            .map_err(|e| format!("count fills failed: {e}"))?;
        let fills = usize::try_from(fill_count)
            .map_err(|e| format!("invalid fill count {fill_count}: {e}"))?;

        let mut stmt = self
            .conn
            .prepare(
                "SELECT account_id, starting_equity_gbp, cash_gbp FROM paper_accounts ORDER BY account_id",
            )
            .map_err(|e| format!("prepare accounts query failed: {e}"))?;
        let accounts = stmt
            .query_map([], |row| {
                Ok(AccountView {
                    account_id: row.get(0)?,
                    starting_equity_gbp: row.get(1)?,
                    cash_gbp: row.get(2)?,
                })
            })
            .map_err(|e| format!("run accounts query failed: {e}"))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("read accounts failed: {e}"))?;

        Ok(LedgerSnapshot {
            kill_switch_engaged,
            kill_switch_reason,
            open_orders,
            fills,
            accounts,
        })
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
        assert_eq!(version, 4);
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
        assert_eq!(snapshot.accounts[0].starting_equity_gbp, "1000.00");
        assert_eq!(snapshot.accounts[0].cash_gbp, "1012.3456789012345678");
    }
}
