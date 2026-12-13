//! SQLite paper ledger, v1 -> v2 schema migration, and idempotent restart recovery.
//!
//! All monetary amounts are stored as `TEXT` decimal strings, timestamps as UTC
//! ISO-8601, and fills require `gbp_value`, `gbp_fx_rate`, and `gbp_fx_source`.
//! A freshly initialized database starts with the kill switch engaged.

use crate::audit::{AuditEvent, MemoryAuditLog};
use crate::kill_switch::KillSwitch;
use crate::paper_broker::PaperFill;
use rusqlite::{params, Connection};
use rust_decimal::Decimal;
use std::path::Path;
use std::str::FromStr;

pub const CURRENT_SCHEMA_VERSION: u32 = 2;

#[derive(Debug)]
pub enum LedgerError {
    Sqlite(rusqlite::Error),
    UnsupportedSchemaVersion(u32),
    InvalidDecimal(String),
}

impl std::fmt::Display for LedgerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Sqlite(e) => write!(f, "sqlite error: {e}"),
            Self::UnsupportedSchemaVersion(v) => {
                write!(f, "unsupported future database schema version: {v}")
            }
            Self::InvalidDecimal(s) => write!(f, "invalid decimal in ledger: {s}"),
        }
    }
}

impl std::error::Error for LedgerError {}

impl From<rusqlite::Error> for LedgerError {
    fn from(value: rusqlite::Error) -> Self {
        Self::Sqlite(value)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecoveredState {
    pub kill_switch: KillSwitch,
    pub accounts: Vec<(String, Decimal)>,
    pub positions: Vec<(String, String, Decimal)>,
    pub open_order_ids: Vec<String>,
    pub fill_count: usize,
}

pub struct PaperLedger {
    conn: Connection,
}

impl PaperLedger {
    pub fn open(path: &Path) -> Result<Self, LedgerError> {
        let conn = Connection::open(path)?;
        Self::init_conn(conn)
    }

    pub fn open_in_memory() -> Result<Self, LedgerError> {
        let conn = Connection::open_in_memory()?;
        Self::init_conn(conn)
    }

    fn init_conn(conn: Connection) -> Result<Self, LedgerError> {
        conn.execute_batch("PRAGMA foreign_keys = ON; PRAGMA journal_mode = WAL;")?;
        let version: u32 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        if version > CURRENT_SCHEMA_VERSION {
            return Err(LedgerError::UnsupportedSchemaVersion(version));
        }

        if version == 0 {
            conn.execute_batch(include_str!("../../db/schema.sql"))?;
        } else if version == 1 {
            migrate_v1_to_v2(&conn)?;
        }

        // Ensure fresh DB starts with an engaged kill switch if no events exist.
        let ks_count: i64 =
            conn.query_row("SELECT COUNT(*) FROM kill_switch_events", [], |r| r.get(0))?;
        if ks_count == 0 {
            let default_ks = KillSwitch::engaged_by_default();
            conn.execute(
                "INSERT INTO kill_switch_events (event_id, occurred_at_utc, engaged, reason, actor)
                 VALUES (?1, ?2, 1, ?3, 'system')",
                params![
                    uuid::Uuid::new_v4().to_string(),
                    chrono::Utc::now().to_rfc3339(),
                    default_ks.reason(),
                ],
            )?;
        }

        Ok(Self { conn })
    }

    pub fn schema_version(&self) -> Result<u32, LedgerError> {
        Ok(self
            .conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))?)
    }

    pub fn ensure_account(
        &self,
        account_id: &str,
        starting_equity_gbp: Decimal,
    ) -> Result<(), LedgerError> {
        self.conn.execute(
            "INSERT OR IGNORE INTO paper_accounts (account_id, strategy_id, starting_equity_gbp, cash_gbp, updated_at_utc)
             VALUES (?1, ?1, ?2, ?2, ?3)",
            params![
                account_id,
                starting_equity_gbp.to_string(),
                chrono::Utc::now().to_rfc3339(),
            ],
        )?;
        Ok(())
    }

    pub fn record_kill_switch(
        &self,
        ks: &KillSwitch,
        actor: &str,
        audit: &mut MemoryAuditLog,
    ) -> Result<(), LedgerError> {
        let now = chrono::Utc::now().to_rfc3339();
        self.conn.execute(
            "INSERT INTO kill_switch_events (event_id, occurred_at_utc, engaged, reason, actor)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                uuid::Uuid::new_v4().to_string(),
                now,
                i32::from(ks.is_engaged()),
                ks.reason(),
                actor,
            ],
        )?;
        audit.append(AuditEvent::KillSwitch {
            occurred_at_utc: now,
            engaged: ks.is_engaged(),
            reason: ks.reason().to_owned(),
        });
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn record_signal_and_order_accepted(
        &self,
        signal_id: &str,
        order_id: &str,
        client_order_id: &str,
        account_id: &str,
        symbol: &str,
        side: &str,
        qty: Decimal,
        audit: &mut MemoryAuditLog,
    ) -> Result<(), LedgerError> {
        let now = chrono::Utc::now().to_rfc3339();
        let parts: Vec<&str> = symbol.split('/').collect();
        let base = parts.first().copied().unwrap_or("BTC");
        let quote = parts.get(1).copied().unwrap_or("USD");

        let tx = self.conn.unchecked_transaction()?;
        tx.execute(
            "INSERT OR IGNORE INTO signals (signal_id, received_at_utc, source, venue, symbol, base_asset, quote_asset, side, intent, confidence, horizon, rationale, raw_json)
             VALUES (?1, ?2, 'strategy', 'paper', ?3, ?4, ?5, ?6, 'enter', '1.0', 'intraday', 'deterministic', '{}')",
            params![signal_id, now, symbol, base, quote, side],
        )?;
        tx.execute(
            "INSERT OR IGNORE INTO orders (order_id, signal_id, created_at_utc, mode, venue, symbol, base_asset, quote_asset, side, order_type, time_in_force, quantity, limit_price, status)
             VALUES (?1, ?2, ?3, 'paper', 'paper', ?4, ?5, ?6, ?7, 'market', 'ioc', ?8, NULL, 'open')",
            params![order_id, signal_id, now, symbol, base, quote, side, qty.to_string()],
        )?;
        tx.execute(
            "INSERT OR IGNORE INTO paper_open_orders (order_id, client_order_id, account_id, symbol, side, quantity, filled_quantity, status, updated_at_utc)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, '0', 'open', ?7)",
            params![order_id, client_order_id, account_id, symbol, side, qty.to_string(), now],
        )?;
        tx.commit()?;

        audit.append(AuditEvent::OrderSubmitted {
            order_id: order_id.to_owned(),
            submitted_at_utc: now,
        });
        Ok(())
    }

    /// Idempotently record a paper fill and update position + order status in one transaction.
    pub fn record_fill_idempotent(
        &self,
        account_id: &str,
        fill: &PaperFill,
        audit: &mut MemoryAuditLog,
    ) -> Result<bool, LedgerError> {
        let tx = self.conn.unchecked_transaction()?;
        let exists: i64 = tx.query_row(
            "SELECT COUNT(*) FROM fills WHERE fill_id = ?1",
            params![fill.fill_id],
            |r| r.get(0),
        )?;
        if exists > 0 {
            return Ok(false);
        }

        tx.execute(
            "INSERT INTO fills (fill_id, order_id, filled_at_utc, base_asset, quote_asset, quantity, price, fee_amount, fee_asset, gbp_value, gbp_fx_rate, gbp_fx_source)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, 'paper_fx')",
            params![
                fill.fill_id,
                fill.broker_order_id,
                fill.filled_at_utc.to_rfc3339(),
                fill.economics.base_asset,
                fill.economics.quote_asset,
                fill.quantity.to_string(),
                fill.price.to_string(),
                fill.fee_amount.to_string(),
                fill.fee_asset,
                fill.economics.gbp_value,
                fill.economics.gbp_fx_rate,
            ],
        )?;

        let cur_qty_str: Option<String> = tx
            .query_row(
                "SELECT quantity FROM paper_positions WHERE account_id = ?1 AND symbol = ?2",
                params![account_id, fill.symbol],
                |r| r.get(0),
            )
            .ok();
        let cur_qty = cur_qty_str
            .as_deref()
            .map(Decimal::from_str)
            .transpose()
            .map_err(|e| LedgerError::InvalidDecimal(e.to_string()))?
            .unwrap_or(Decimal::ZERO);
        let new_qty = match fill.side {
            crate::signal::Side::Buy => cur_qty + fill.quantity,
            crate::signal::Side::Sell => (cur_qty - fill.quantity).max(Decimal::ZERO),
        };
        tx.execute(
            "INSERT INTO paper_positions (account_id, symbol, quantity, avg_entry_price, updated_at_utc)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(account_id, symbol) DO UPDATE SET quantity = excluded.quantity, updated_at_utc = excluded.updated_at_utc",
            params![
                account_id,
                fill.symbol,
                new_qty.to_string(),
                fill.price.to_string(),
                fill.filled_at_utc.to_rfc3339(),
            ],
        )?;

        tx.execute(
            "UPDATE paper_open_orders SET status = 'filled', filled_quantity = quantity, updated_at_utc = ?2 WHERE order_id = ?1",
            params![fill.broker_order_id, fill.filled_at_utc.to_rfc3339()],
        )?;
        tx.commit()?;

        audit.append(AuditEvent::Fill {
            fill_id: fill.fill_id.clone(),
            economics: fill.economics.clone(),
        });
        Ok(true)
    }

    pub fn record_setup_feature(
        &self,
        feature_id: &str,
        signal_id: &str,
        account_id: &str,
        feature_schema_version: u32,
        feature_snapshot_json: &str,
        meta_filter_json: Option<&str>,
    ) -> Result<(), LedgerError> {
        self.conn.execute(
            "INSERT OR IGNORE INTO setup_features (feature_id, signal_id, account_id, recorded_at_utc, feature_schema_version, feature_snapshot_json, meta_filter_json, outcome_net_bps)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, NULL)",
            params![
                feature_id,
                signal_id,
                account_id,
                chrono::Utc::now().to_rfc3339(),
                feature_schema_version,
                feature_snapshot_json,
                meta_filter_json,
            ],
        )?;
        Ok(())
    }

    pub fn recover(&self) -> Result<RecoveredState, LedgerError> {
        let (engaged, reason): (i32, String) = self.conn.query_row(
            "SELECT engaged, reason FROM kill_switch_events ORDER BY rowid DESC LIMIT 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let kill_switch = if engaged != 0 {
            KillSwitch::engage(reason).unwrap_or_else(|_| KillSwitch::engaged_by_default())
        } else {
            KillSwitch::clear(reason).unwrap_or_else(|_| KillSwitch::engaged_by_default())
        };

        let mut stmt = self
            .conn
            .prepare("SELECT account_id, cash_gbp FROM paper_accounts")?;
        let accounts = stmt
            .query_map([], |r| {
                let id: String = r.get(0)?;
                let cash: String = r.get(1)?;
                Ok((id, cash))
            })?
            .collect::<Result<Vec<_>, _>>()?
            .into_iter()
            .map(|(id, c)| {
                let d = Decimal::from_str(&c)
                    .map_err(|e| LedgerError::InvalidDecimal(e.to_string()))?;
                Ok((id, d))
            })
            .collect::<Result<Vec<_>, LedgerError>>()?;

        let mut pstmt = self
            .conn
            .prepare("SELECT account_id, symbol, quantity FROM paper_positions")?;
        let positions = pstmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                ))
            })?
            .collect::<Result<Vec<_>, _>>()?
            .into_iter()
            .map(|(a, s, q)| {
                let d = Decimal::from_str(&q)
                    .map_err(|e| LedgerError::InvalidDecimal(e.to_string()))?;
                Ok((a, s, d))
            })
            .collect::<Result<Vec<_>, LedgerError>>()?;

        let mut ostmt = self.conn.prepare(
            "SELECT order_id FROM paper_open_orders WHERE status IN ('open', 'partially_filled')",
        )?;
        let open_order_ids = ostmt
            .query_map([], |r| r.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;

        let fill_count: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM fills", [], |r| r.get(0))?;

        Ok(RecoveredState {
            kill_switch,
            accounts,
            positions,
            open_order_ids,
            fill_count: fill_count as usize,
        })
    }
}

fn migrate_v1_to_v2(conn: &Connection) -> Result<(), LedgerError> {
    conn.execute_batch(
        "
        PRAGMA user_version = 2;

        CREATE TABLE IF NOT EXISTS paper_accounts (
          account_id TEXT PRIMARY KEY,
          strategy_id TEXT NOT NULL,
          starting_equity_gbp TEXT NOT NULL,
          cash_gbp TEXT NOT NULL,
          updated_at_utc TEXT NOT NULL
        );

        CREATE TABLE IF NOT EXISTS paper_balances (
          account_id TEXT NOT NULL,
          asset TEXT NOT NULL,
          available TEXT NOT NULL,
          PRIMARY KEY (account_id, asset)
        );

        CREATE TABLE IF NOT EXISTS paper_positions (
          account_id TEXT NOT NULL,
          symbol TEXT NOT NULL,
          quantity TEXT NOT NULL,
          avg_entry_price TEXT NOT NULL,
          updated_at_utc TEXT NOT NULL,
          PRIMARY KEY (account_id, symbol)
        );

        CREATE TABLE IF NOT EXISTS paper_open_orders (
          order_id TEXT PRIMARY KEY,
          client_order_id TEXT NOT NULL UNIQUE,
          account_id TEXT NOT NULL,
          symbol TEXT NOT NULL,
          side TEXT NOT NULL,
          quantity TEXT NOT NULL,
          filled_quantity TEXT NOT NULL,
          status TEXT NOT NULL,
          updated_at_utc TEXT NOT NULL
        );

        CREATE TABLE IF NOT EXISTS equity_snapshots (
          snapshot_id TEXT PRIMARY KEY,
          account_id TEXT NOT NULL,
          recorded_at_utc TEXT NOT NULL,
          equity_gbp TEXT NOT NULL
        );

        CREATE TABLE IF NOT EXISTS daily_stats (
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

        CREATE TABLE IF NOT EXISTS setup_features (
          feature_id TEXT PRIMARY KEY,
          signal_id TEXT NOT NULL,
          account_id TEXT NOT NULL,
          recorded_at_utc TEXT NOT NULL,
          feature_schema_version INTEGER NOT NULL,
          feature_snapshot_json TEXT NOT NULL,
          meta_filter_json TEXT,
          outcome_net_bps TEXT
        );
        ",
    )?;
    Ok(())
}
