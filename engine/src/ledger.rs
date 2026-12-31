//! SQLite paper ledger, schema migrations, and idempotent restart recovery.
//!
//! All monetary amounts are stored as `TEXT` decimal strings, timestamps as UTC
//! ISO-8601, and fills require `gbp_value`, `gbp_fx_rate`, and `gbp_fx_source`.
//! A freshly initialized database starts with the kill switch engaged.

use crate::audit::{AuditEvent, MemoryAuditLog};
use crate::broker::{OrderStatus, OrderType, TimeInForce};
use crate::drift::DriftSampleRecord;
use crate::kill_switch::KillSwitch;
use crate::paper_broker::{PaperFill, RehydratedOrder};
use crate::report::{DailyDayInput, DailyRecord, DayAccounting};

mod accounting;
use crate::risk::RiskManager;
use crate::signal::Side;
use crate::strategy::SymbolTradeState;
use chrono::{DateTime, NaiveDate, Utc};
use rusqlite::{params, Connection, OpenFlags, OptionalExtension};
use rust_decimal::Decimal;
use std::collections::{BTreeMap, HashMap};
use std::fs::{File, OpenOptions};
use std::io::{Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::str::FromStr;

pub const CURRENT_SCHEMA_VERSION: u32 = 9;

#[derive(Debug)]
pub enum LedgerError {
    Sqlite(rusqlite::Error),
    UnsupportedSchemaVersion(u32),
    SchemaTooOld(u32),
    InvalidDecimal(String),
    InvalidSymbol(String),
    InvalidSnapshot(String),
    DatabaseLocked(String),
}

impl std::fmt::Display for LedgerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Sqlite(e) => write!(f, "sqlite error: {e}"),
            Self::UnsupportedSchemaVersion(v) => {
                write!(f, "unsupported future database schema version: {v}")
            }
            Self::SchemaTooOld(v) => write!(
                f,
                "database schema version {v} is older than required {CURRENT_SCHEMA_VERSION}; run the engine once to migrate"
            ),
            Self::InvalidDecimal(s) => write!(f, "invalid decimal in ledger: {s}"),
            Self::InvalidSymbol(s) => write!(f, "invalid symbol in ledger: {s}"),
            Self::InvalidSnapshot(s) => write!(f, "invalid feature snapshot in ledger: {s}"),
            Self::DatabaseLocked(detail) => {
                write!(f, "database is locked by another process: {detail}")
            }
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
    pub open_orders: Vec<RehydratedOrder>,
    pub next_seq: u64,
    pub fill_count: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EntryFeatureRecord {
    pub feature_id: String,
    pub feature_schema_version: u32,
    pub feature_snapshot_json: String,
    pub meta_filter_json: Option<String>,
    pub recorded_at_utc: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClosedTradeFeatureRow {
    pub feature_id: String,
    pub signal_id: String,
    pub account_id: String,
    pub symbol: String,
    pub feature_schema_version: u32,
    pub feature_snapshot_json: String,
    pub closed_at_utc: String,
    pub net_pnl_gbp: String,
}

fn decimal(raw: &str) -> Result<Decimal, LedgerError> {
    Decimal::from_str(raw).map_err(|e| LedgerError::InvalidDecimal(e.to_string()))
}

pub struct PaperLedger {
    pub(crate) conn: Connection,
}

impl PaperLedger {
    /// Group several ledger writes into a single checkpoint. Propagate errors
    /// before committing so dropping the transaction rolls back every write.
    pub fn transaction(&self) -> Result<rusqlite::Transaction<'_>, LedgerError> {
        Ok(self.conn.unchecked_transaction()?)
    }

    // Mutators join an existing checkpoint, or commit their own transaction.
    fn local_transaction(&self) -> Result<Option<rusqlite::Transaction<'_>>, LedgerError> {
        self.conn
            .is_autocommit()
            .then(|| self.transaction())
            .transpose()
    }

    pub fn open(path: &Path) -> Result<Self, LedgerError> {
        let conn = Connection::open(path)?;
        Self::init_conn(conn)
    }

    pub fn open_in_memory() -> Result<Self, LedgerError> {
        let conn = Connection::open_in_memory()?;
        Self::init_conn(conn)
    }

    fn init_conn(conn: Connection) -> Result<Self, LedgerError> {
        conn.execute_batch(
            "PRAGMA busy_timeout = 5000; PRAGMA foreign_keys = ON; PRAGMA journal_mode = WAL;",
        )?;
        let version: u32 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        if version > CURRENT_SCHEMA_VERSION {
            return Err(LedgerError::UnsupportedSchemaVersion(version));
        }

        if version == 0 {
            conn.execute_batch(include_str!("../../db/schema.sql"))?;
        } else {
            if version <= 1 {
                migrate_v1_to_v2(&conn)?;
            }
            if version <= 2 {
                migrate_v2_to_v3(&conn)?;
            }
            if version <= 3 {
                migrate_v3_to_v4(&conn)?;
            }
            if version <= 4 {
                migrate_v4_to_v5(&conn)?;
            }
            if version <= 5 {
                migrate_v5_to_v6(&conn)?;
            }
            if version <= 6 {
                migrate_v6_to_v7(&conn)?;
            }
            if version <= 7 {
                migrate_v7_to_v8(&conn)?;
            }
        }

        if version < 9 {
            let tx = conn.unchecked_transaction()?;
            tx.execute_batch(include_str!("../../db/decision_evidence.sql"))?;
            // Some early ledgers contain only a subset of the audit tables.
            for (table,column,sql) in [
                ("risk_rejections","signal_id","CREATE INDEX IF NOT EXISTS idx_rejected_signal ON risk_rejections(signal_id,rejected_at_utc)"),
                ("orders","signal_id","CREATE INDEX IF NOT EXISTS idx_order_signal ON orders(signal_id)"),
                ("fills","order_id","CREATE INDEX IF NOT EXISTS idx_fill_order ON fills(order_id)"),
            ] {
                if column_exists(&tx,table,column)? {tx.execute_batch(sql)?;}
            }
            tx.pragma_update(None, "user_version", CURRENT_SCHEMA_VERSION)?;
            tx.commit()?;
        }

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

    /// Open an existing ledger strictly read-only with `PRAGMA query_only=ON`.
    /// Used by the dataset exporter: no migrations, no kill-switch seeding, no
    /// WAL setup, and no writes to the database file.
    pub fn open_read_only(path: &Path) -> Result<Self, LedgerError> {
        let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        conn.execute_batch("PRAGMA busy_timeout = 5000; PRAGMA query_only = ON;")?;
        let version: u32 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        if version > CURRENT_SCHEMA_VERSION {
            return Err(LedgerError::UnsupportedSchemaVersion(version));
        }
        // v7 reports remain readable without migrating or writing to the file.
        if version < 7 {
            return Err(LedgerError::SchemaTooOld(version));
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

    /// Persist the active strategy ID for an account slot (and its shadow mirror
    /// if present).
    pub fn set_account_strategy(
        &self,
        account_id: &str,
        strategy_id: &str,
    ) -> Result<(), LedgerError> {
        let now = chrono::Utc::now().to_rfc3339();
        let updated = self.conn.execute(
            "UPDATE paper_accounts SET strategy_id = ?2, updated_at_utc = ?3 WHERE account_id = ?1",
            params![account_id, strategy_id, now],
        )?;
        if updated == 0 {
            self.ensure_account(account_id, Decimal::new(1000, 0))?;
            self.conn.execute(
                "UPDATE paper_accounts SET strategy_id = ?2, updated_at_utc = ?3 WHERE account_id = ?1",
                params![account_id, strategy_id, now],
            )?;
        }
        let shadow_id = match account_id {
            "strategy_a" => Some("strategy_a_shadow"),
            "strategy_b" => Some("strategy_b_shadow"),
            _ => None,
        };
        if let Some(shadow) = shadow_id {
            self.conn.execute(
                "UPDATE paper_accounts SET strategy_id = ?2, updated_at_utc = ?3 WHERE account_id = ?1",
                params![shadow, strategy_id, now],
            )?;
        }
        Ok(())
    }

    /// Load the configured `strategy_id` for each account in `paper_accounts`.
    pub fn load_account_strategies(&self) -> Result<HashMap<String, String>, LedgerError> {
        let mut stmt = self
            .conn
            .prepare("SELECT account_id, strategy_id FROM paper_accounts")?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
        let mut out = HashMap::new();
        for row in rows {
            let (acct, strat) = row?;
            out.insert(acct, strat);
        }
        Ok(out)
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

    pub fn latest_kill_switch(&self) -> Result<KillSwitch, LedgerError> {
        let (engaged, reason): (i32, String) = self.conn.query_row(
            "SELECT engaged, reason FROM kill_switch_events ORDER BY rowid DESC LIMIT 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        Ok(if engaged != 0 {
            KillSwitch::engage(reason).unwrap_or_else(|_| KillSwitch::engaged_by_default())
        } else {
            KillSwitch::clear(reason).unwrap_or_else(|_| KillSwitch::engaged_by_default())
        })
    }

    pub fn clear_error_halts(&self) -> Result<(), LedgerError> {
        self.conn.execute(
            "UPDATE risk_state SET manual_or_error_halted = 0, error_streak = 0, stale_feed_halted = 0",
            [],
        )?;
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
        self.record_order_accepted_full(
            signal_id,
            order_id,
            client_order_id,
            account_id,
            symbol,
            side,
            OrderType::Market,
            TimeInForce::Ioc,
            qty,
            None,
            false,
            Utc::now(),
            audit,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn record_order_accepted_full(
        &self,
        signal_id: &str,
        order_id: &str,
        client_order_id: &str,
        account_id: &str,
        symbol: &str,
        side: &str,
        order_type: OrderType,
        time_in_force: TimeInForce,
        qty: Decimal,
        limit_price: Option<Decimal>,
        post_only: bool,
        created_at: DateTime<Utc>,
        audit: &mut MemoryAuditLog,
    ) -> Result<(), LedgerError> {
        self.record_order_accepted_impl(
            signal_id,
            order_id,
            client_order_id,
            account_id,
            symbol,
            side,
            order_type,
            time_in_force,
            qty,
            limit_price,
            post_only,
            created_at,
            None,
            audit,
        )
    }

    /// Record an accepted entry order and its v1 feature snapshot in the same
    /// SQLite transaction. If either write fails, neither row is committed.
    #[allow(clippy::too_many_arguments)]
    pub fn record_entry_order_accepted(
        &self,
        signal_id: &str,
        order_id: &str,
        client_order_id: &str,
        account_id: &str,
        symbol: &str,
        side: &str,
        order_type: OrderType,
        time_in_force: TimeInForce,
        qty: Decimal,
        limit_price: Option<Decimal>,
        post_only: bool,
        created_at: DateTime<Utc>,
        feature: &EntryFeatureRecord,
        audit: &mut MemoryAuditLog,
    ) -> Result<(), LedgerError> {
        self.record_order_accepted_impl(
            signal_id,
            order_id,
            client_order_id,
            account_id,
            symbol,
            side,
            order_type,
            time_in_force,
            qty,
            limit_price,
            post_only,
            created_at,
            Some(feature),
            audit,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn record_order_accepted_impl(
        &self,
        signal_id: &str,
        order_id: &str,
        client_order_id: &str,
        account_id: &str,
        symbol: &str,
        side: &str,
        order_type: OrderType,
        time_in_force: TimeInForce,
        qty: Decimal,
        limit_price: Option<Decimal>,
        post_only: bool,
        created_at: DateTime<Utc>,
        feature: Option<&EntryFeatureRecord>,
        audit: &mut MemoryAuditLog,
    ) -> Result<(), LedgerError> {
        let now = created_at.to_rfc3339();
        let (base, quote) = symbol
            .split_once('/')
            .ok_or_else(|| LedgerError::InvalidSymbol(symbol.to_owned()))?;
        let ot_str = match order_type {
            OrderType::Market => "market",
            OrderType::Limit => "limit",
        };
        let tif_str = match time_in_force {
            TimeInForce::Gtc => "gtc",
            TimeInForce::Ioc => "ioc",
            TimeInForce::Fok => "fok",
        };
        let lp_str = limit_price.map(|p| p.to_string());

        let transaction = self.local_transaction()?;
        let tx = &self.conn;
        let replay: Option<bool> = tx
            .query_row(
                "SELECT p.order_id = ?2 AND p.account_id = ?3 AND p.symbol = ?4 AND p.side = ?5
                AND p.order_type = ?6 AND p.time_in_force = ?7 AND p.quantity = ?8
                AND p.limit_price IS ?9 AND p.post_only = ?10 AND o.signal_id = ?11
             FROM paper_open_orders p JOIN orders o USING(order_id)
             WHERE p.client_order_id = ?1",
                params![
                    client_order_id,
                    order_id,
                    account_id,
                    symbol,
                    side,
                    ot_str,
                    tif_str,
                    qty.to_string(),
                    lp_str,
                    post_only,
                    signal_id
                ],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(same_order) = replay {
            if !same_order {
                return Err(LedgerError::InvalidSnapshot(format!(
                    "conflicting replay for client_order_id {client_order_id}"
                )));
            }
            return Ok(());
        }
        tx.execute(
            "INSERT INTO signals (signal_id, received_at_utc, source, venue, symbol, base_asset, quote_asset, side, intent, confidence, horizon, rationale, raw_json)
             VALUES (?1, ?2, 'strategy', 'paper', ?3, ?4, ?5, ?6, CASE ?6 WHEN 'buy' THEN 'enter' ELSE 'exit' END, '1.0', 'intraday', 'deterministic', '{}')",
            params![signal_id, now, symbol, base, quote, side],
        )?;
        tx.execute(
            "INSERT INTO orders (order_id, signal_id, created_at_utc, mode, venue, symbol, base_asset, quote_asset, side, order_type, time_in_force, quantity, limit_price, status)
             VALUES (?1, ?2, ?3, 'paper', 'paper', ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, 'open')",
            params![order_id, signal_id, now, symbol, base, quote, side, ot_str, tif_str, qty.to_string(), lp_str],
        )?;
        tx.execute(
            "INSERT INTO paper_open_orders (order_id, client_order_id, account_id, symbol, side, order_type, time_in_force, quantity, filled_quantity, limit_price, post_only, created_at_utc, status, updated_at_utc)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, '0', ?9, ?10, ?11, 'open', ?11)",
            params![order_id, client_order_id, account_id, symbol, side, ot_str, tif_str, qty.to_string(), lp_str, i32::from(post_only), now],
        )?;
        if let Some(feature) = feature {
            tx.execute(
                "INSERT INTO setup_features (feature_id, signal_id, account_id, symbol, recorded_at_utc, feature_schema_version, feature_snapshot_json, meta_filter_json, outcome_net_bps, closed_at_utc, net_pnl_gbp)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, NULL, NULL, NULL)",
                params![
                    feature.feature_id,
                    signal_id,
                    account_id,
                    symbol,
                    feature.recorded_at_utc.to_rfc3339(),
                    feature.feature_schema_version,
                    feature.feature_snapshot_json,
                    feature.meta_filter_json,
                ],
            )?;
        }
        if let Some(tx) = transaction {
            tx.commit()?;
        }

        audit.append(AuditEvent::OrderSubmitted {
            order_id: order_id.to_owned(),
            submitted_at_utc: now,
        });
        Ok(())
    }

    pub fn record_order_cancelled(&self, order_id: &str) -> Result<(), LedgerError> {
        let now = Utc::now().to_rfc3339();
        let transaction = self.local_transaction()?;
        let tx = &self.conn;
        tx.execute(
            "UPDATE paper_open_orders SET status = 'cancelled', updated_at_utc = ?2 WHERE order_id = ?1",
            params![order_id, now],
        )?;
        tx.execute(
            "UPDATE orders SET status = 'cancelled' WHERE order_id = ?1",
            params![order_id],
        )?;
        if let Some(tx) = transaction {
            tx.commit()?;
        }
        Ok(())
    }

    /// A rejected signal retains its actual UTC timestamp, symbol, intent and account.
    pub fn record_intent_rejection(
        &self,
        account_id: &str,
        intent: &crate::strategy::Intent,
        code: &str,
        detail: &str,
    ) -> Result<(), LedgerError> {
        use crate::strategy::IntentKind;
        let (side, kind) = match intent.kind {
            IntentKind::EnterLong => ("buy", "enter"),
            IntentKind::ExitLong => ("sell", "exit"),
            IntentKind::ReduceLong => ("sell", "reduce"),
        };
        let now = intent.candle_close_utc.to_rfc3339();
        let transaction = self.local_transaction()?;
        self.conn.execute(
            "INSERT INTO signals (signal_id, received_at_utc, source, venue, symbol, base_asset, quote_asset, side, intent, confidence, horizon, rationale, raw_json)
             VALUES (?1, ?2, 'strategy', 'paper', ?3, ?4, ?5, ?6, ?7, '1.0', 'intraday', 'rejected', '{}')",
            params![intent.intent_id, now, intent.symbol.as_str(), intent.symbol.base(), intent.symbol.quote(), side, kind],
        )?;
        self.conn.execute(
            "INSERT INTO risk_rejections (rejection_id, signal_id, rejected_at_utc, code, detail, account_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![uuid::Uuid::new_v4().to_string(), intent.intent_id, now, code, detail, account_id],
        )?;
        if let Some(tx) = transaction {
            tx.commit()?;
        }
        Ok(())
    }

    /// Idempotently record a paper fill and atomically update cash, balances,
    /// position, and partial/full order status.
    pub fn record_fill_idempotent(
        &self,
        account_id: &str,
        fill: &PaperFill,
        audit: &mut MemoryAuditLog,
    ) -> Result<bool, LedgerError> {
        let transaction = self.local_transaction()?;
        let tx = &self.conn;
        let ts_str = fill.filled_at_utc.to_rfc3339();
        let side = match fill.side {
            Side::Buy => "buy",
            Side::Sell => "sell",
        };
        let (qty, filled, status): (String, String, String) = tx.query_row(
            "SELECT quantity, filled_quantity, status FROM paper_open_orders
             WHERE order_id = ?1 AND account_id = ?2 AND client_order_id = ?3
               AND symbol = ?4 AND side = ?5",
            params![
                fill.broker_order_id,
                account_id,
                fill.client_order_id,
                fill.symbol,
                side
            ],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        let replay: Option<bool> = tx
            .query_row(
                "SELECT order_id = ?2 AND filled_at_utc = ?3 AND quantity = ?4 AND price = ?5
                AND fee_amount = ?6 AND fee_asset = ?7 AND gbp_fx_rate = ?8
                AND (slippage_gbp IS NULL OR slippage_gbp = ?9)
                AND (is_maker IS NULL OR is_maker = ?10)
             FROM fills WHERE fill_id = ?1",
                params![
                    fill.fill_id,
                    fill.broker_order_id,
                    ts_str,
                    fill.quantity.to_string(),
                    fill.price.to_string(),
                    fill.fee_amount.to_string(),
                    fill.fee_asset,
                    fill.economics.gbp_fx_rate,
                    fill.slippage_gbp.to_string(),
                    fill.is_maker
                ],
                |r| r.get(0),
            )
            .optional()?;
        match replay {
            Some(true) => return Ok(false),
            Some(false) => {
                return Err(LedgerError::InvalidSnapshot(
                    "conflicting fill replay".into(),
                ))
            }
            None => {}
        }
        let ord_qty = decimal(&qty)?;
        let cur_filled = decimal(&filled)?;
        let new_filled = cur_filled + fill.quantity;
        if !matches!(status.as_str(), "open" | "partially_filled")
            || fill.quantity <= Decimal::ZERO
            || fill.price <= Decimal::ZERO
            || cur_filled < Decimal::ZERO
            || new_filled > ord_qty
            || fill.symbol.split_once('/')
                != Some((&fill.economics.base_asset, &fill.economics.quote_asset))
        {
            return Err(LedgerError::InvalidSnapshot(
                "fill does not match open order".into(),
            ));
        }

        tx.execute(
            "INSERT INTO fills (fill_id, order_id, filled_at_utc, base_asset, quote_asset, quantity, price, fee_amount, fee_asset, gbp_value, gbp_fx_rate, gbp_fx_source, slippage_gbp, is_maker)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
            params![
                fill.fill_id,
                fill.broker_order_id,
                ts_str,
                fill.economics.base_asset,
                fill.economics.quote_asset,
                fill.quantity.to_string(),
                fill.price.to_string(),
                fill.fee_amount.to_string(),
                fill.fee_asset,
                fill.economics.gbp_value,
                fill.economics.gbp_fx_rate,
                fill.economics.gbp_fx_source.as_deref().unwrap_or("paper_fx"),
                fill.slippage_gbp.to_string(),
                fill.is_maker,
            ],
        )?;
        let fill_rowid = tx.last_insert_rowid();

        // Update cash_gbp on paper_accounts.
        let cash_str: String = tx.query_row(
            "SELECT cash_gbp FROM paper_accounts WHERE account_id = ?1",
            params![account_id],
            |r| r.get(0),
        )?;
        let cur_cash =
            Decimal::from_str(&cash_str).map_err(|e| LedgerError::InvalidDecimal(e.to_string()))?;
        let quote_notional = fill.quantity * fill.price;
        let gbp_rate = if fill.economics.quote_asset == "GBP" {
            Decimal::ONE
        } else {
            Decimal::from_str(&fill.economics.gbp_fx_rate)
                .ok()
                .filter(|r| *r > Decimal::ZERO)
                .ok_or_else(|| LedgerError::InvalidDecimal("invalid fill FX rate".into()))?
        };
        let cash_notional = quote_notional * gbp_rate;
        let cash_fee = fill_fee_gbp(
            fill.fee_amount,
            &fill.fee_asset,
            &fill.economics.base_asset,
            &fill.economics.quote_asset,
            fill.price,
            gbp_rate,
        );
        let new_cash = match fill.side {
            Side::Buy => cur_cash - cash_notional - cash_fee,
            Side::Sell => cur_cash + cash_notional - cash_fee,
        };
        tx.execute(
            "UPDATE paper_accounts SET cash_gbp = ?2, updated_at_utc = ?3 WHERE account_id = ?1",
            params![account_id, new_cash.to_string(), ts_str],
        )?;
        tx.execute(
            "INSERT INTO paper_balances (account_id, asset, available) VALUES (?1, ?2, ?3)
             ON CONFLICT(account_id, asset) DO UPDATE SET available = excluded.available",
            params![account_id, fill.economics.quote_asset, new_cash.to_string()],
        )?;

        // Update position.
        let cur_pos: Option<(String, String)> = tx
            .query_row(
                "SELECT quantity, avg_entry_price FROM paper_positions WHERE account_id = ?1 AND symbol = ?2",
                params![account_id, fill.symbol],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let (cur_qty, cur_avg) = match cur_pos {
            Some((q, p)) => (
                Decimal::from_str(&q).map_err(|e| LedgerError::InvalidDecimal(e.to_string()))?,
                Decimal::from_str(&p).map_err(|e| LedgerError::InvalidDecimal(e.to_string()))?,
            ),
            None => (Decimal::ZERO, Decimal::ZERO),
        };
        let (new_qty, new_avg) = match fill.side {
            Side::Buy => {
                let total_q = cur_qty + fill.quantity;
                let avg = if total_q > Decimal::ZERO {
                    ((cur_qty * cur_avg) + (fill.quantity * fill.price)) / total_q
                } else {
                    Decimal::ZERO
                };
                (total_q, avg)
            }
            Side::Sell if cur_qty >= fill.quantity => (cur_qty - fill.quantity, cur_avg),
            Side::Sell => {
                return Err(LedgerError::InvalidSnapshot(
                    "fill exceeds held quantity".into(),
                ))
            }
        };
        tx.execute(
            "INSERT INTO paper_positions (account_id, symbol, quantity, avg_entry_price, updated_at_utc)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(account_id, symbol) DO UPDATE SET quantity = excluded.quantity, avg_entry_price = excluded.avg_entry_price, updated_at_utc = excluded.updated_at_utc",
            params![account_id, fill.symbol, new_qty.to_string(), new_avg.to_string(), ts_str],
        )?;
        tx.execute(
            "INSERT INTO paper_balances (account_id, asset, available) VALUES (?1, ?2, ?3)
             ON CONFLICT(account_id, asset) DO UPDATE SET available = excluded.available",
            params![account_id, fill.economics.base_asset, new_qty.to_string()],
        )?;

        // Update partial vs full order status.
        let new_status = if new_filled >= ord_qty {
            "filled"
        } else {
            "partially_filled"
        };

        tx.execute(
            "UPDATE paper_open_orders SET status = ?2, filled_quantity = ?3, updated_at_utc = ?4 WHERE order_id = ?1",
            params![fill.broker_order_id, new_status, new_filled.to_string(), ts_str],
        )?;
        tx.execute(
            "UPDATE orders SET status = ?2 WHERE order_id = ?1",
            params![fill.broker_order_id, new_status],
        )?;
        if fill.side == Side::Sell && cur_qty > Decimal::ZERO && new_qty <= Decimal::ZERO {
            attach_close_net_pnl(tx, account_id, &fill.symbol, &ts_str, fill_rowid)?;
        }
        if let Some(tx) = transaction {
            tx.commit()?;
        }

        audit.append(AuditEvent::Fill {
            fill_id: fill.fill_id.clone(),
            economics: fill.economics.clone(),
        });
        Ok(true)
    }

    pub fn record_equity_snapshot(
        &self,
        account_id: &str,
        equity_gbp: Decimal,
    ) -> Result<(), LedgerError> {
        self.record_equity_snapshot_at(account_id, equity_gbp, &Utc::now().to_rfc3339())
    }

    pub(crate) fn record_equity_snapshot_at(
        &self,
        account_id: &str,
        equity_gbp: Decimal,
        recorded_at_utc: &str,
    ) -> Result<(), LedgerError> {
        self.conn.execute(
            "INSERT INTO equity_snapshots (snapshot_id, account_id, recorded_at_utc, equity_gbp)
             VALUES (?1, ?2, ?3, ?4)",
            params![
                uuid::Uuid::new_v4().to_string(),
                account_id,
                recorded_at_utc,
                equity_gbp.to_string(),
            ],
        )?;
        Ok(())
    }

    pub fn upsert_daily_stats(
        &self,
        account_id: &str,
        day: &DailyDayInput,
        starting_equity_gbp: Decimal,
        ending_equity_gbp: Decimal,
        peak_equity_gbp: Decimal,
    ) -> Result<(), LedgerError> {
        self.save_daily_record(
            account_id,
            day,
            starting_equity_gbp,
            ending_equity_gbp,
            peak_equity_gbp,
            &DayAccounting::default(),
        )
    }

    pub(crate) fn save_daily_record(
        &self,
        account_id: &str,
        day: &DailyDayInput,
        starting_equity_gbp: Decimal,
        ending_equity_gbp: Decimal,
        peak_equity_gbp: Decimal,
        accounting: &DayAccounting,
    ) -> Result<(), LedgerError> {
        let regime_json = serde_json::to_string(&day.regime_seconds)
            .map_err(|e| LedgerError::InvalidSnapshot(e.to_string()))?;
        let accounting_json = serde_json::to_string(accounting)
            .map_err(|e| LedgerError::InvalidSnapshot(e.to_string()))?;
        let net = ending_equity_gbp - starting_equity_gbp;
        self.conn.execute(
            "INSERT INTO daily_stats (
                utc_date, account_id, starting_equity_gbp, ending_equity_gbp, peak_equity_gbp,
                realized_pnl_gbp, unrealized_pnl_gbp, gross_edge_gbp, fees_gbp, slippage_gbp,
                net_pnl_gbp, trade_count, win_count, max_intraday_drawdown_bps, cost_gate_rejections,
                stale_feed_seconds, uptime_seconds, halt_count, profit_lock_count, regime_seconds_json,
                estimated_api_cost_gbp, accounting_json
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22)
             ON CONFLICT(utc_date, account_id) DO UPDATE SET
                starting_equity_gbp = excluded.starting_equity_gbp,
                accounting_json = CASE WHEN daily_stats.accounting_json IS NULL THEN NULL ELSE excluded.accounting_json END,
                ending_equity_gbp = excluded.ending_equity_gbp,
                peak_equity_gbp = excluded.peak_equity_gbp,
                realized_pnl_gbp = excluded.realized_pnl_gbp,
                unrealized_pnl_gbp = excluded.unrealized_pnl_gbp,
                gross_edge_gbp = excluded.gross_edge_gbp,
                fees_gbp = excluded.fees_gbp,
                slippage_gbp = excluded.slippage_gbp,
                net_pnl_gbp = excluded.net_pnl_gbp,
                trade_count = excluded.trade_count,
                win_count = excluded.win_count,
                max_intraday_drawdown_bps = excluded.max_intraday_drawdown_bps,
                cost_gate_rejections = excluded.cost_gate_rejections,
                stale_feed_seconds = excluded.stale_feed_seconds,
                uptime_seconds = excluded.uptime_seconds,
                halt_count = excluded.halt_count,
                profit_lock_count = excluded.profit_lock_count,
                regime_seconds_json = excluded.regime_seconds_json,
                estimated_api_cost_gbp = excluded.estimated_api_cost_gbp",
            params![
                day.utc_date.to_string(),
                account_id,
                starting_equity_gbp.to_string(),
                ending_equity_gbp.to_string(),
                peak_equity_gbp.to_string(),
                day.realized_pnl_gbp.to_string(),
                (net - day.realized_pnl_gbp).to_string(),
                (net + day.fees_gbp + day.slippage_gbp).to_string(),
                day.fees_gbp.to_string(),
                day.slippage_gbp.to_string(),
                net.to_string(),
                day.trade_count as i64,
                day.win_count as i64,
                day.max_intraday_drawdown_bps,
                day.cost_gate_rejections as i64,
                day.stale_feed_seconds as i64,
                day.uptime_seconds as i64,
                day.halt_events as i64,
                day.profit_lock_events as i64,
                regime_json,
                day.estimated_api_cost_gbp.to_string(),
                accounting_json,
            ],
        )?;
        Ok(())
    }

    pub fn load_daily_stats(
        &self,
        account_id: &str,
        limit_days: usize,
    ) -> Result<Vec<DailyDayInput>, LedgerError> {
        Ok(self
            .load_daily_records(account_id, limit_days)?
            .into_iter()
            .map(|row| row.day)
            .collect())
    }

    pub fn load_daily_records(
        &self,
        account_id: &str,
        limit_days: usize,
    ) -> Result<Vec<DailyRecord>, LedgerError> {
        self.query_daily_records(account_id, limit_days, None)
    }

    pub(crate) fn daily_close(
        &self,
        account_id: &str,
        date: NaiveDate,
    ) -> Result<Option<Decimal>, LedgerError> {
        let value: Option<String> = self
            .conn
            .query_row(
                "SELECT ending_equity_gbp FROM daily_stats WHERE account_id = ?1 AND utc_date = ?2",
                params![account_id, date.to_string()],
                |row| row.get(0),
            )
            .optional()?;
        value.as_deref().map(decimal).transpose()
    }

    pub(crate) fn query_daily_records(
        &self,
        account_id: &str,
        limit_days: usize,
        dates: Option<std::ops::Range<NaiveDate>>,
    ) -> Result<Vec<DailyRecord>, LedgerError> {
        let accounting = if self.schema_version()? == 7 {
            "NULL"
        } else {
            "accounting_json"
        };
        let bounds = if dates.is_some() {
            "AND utc_date >= ?3 AND utc_date < ?4"
        } else {
            ""
        };
        let mut stmt = self.conn.prepare(&format!(
            "SELECT utc_date, starting_equity_gbp, ending_equity_gbp, peak_equity_gbp,
                    realized_pnl_gbp, fees_gbp, slippage_gbp, trade_count, win_count,
                    max_intraday_drawdown_bps, cost_gate_rejections, stale_feed_seconds,
                    uptime_seconds, halt_count, profit_lock_count, regime_seconds_json,
                    estimated_api_cost_gbp, {accounting}
             FROM daily_stats WHERE account_id = ?1 {bounds} ORDER BY utc_date DESC LIMIT ?2"
        ))?;
        let limit = i64::try_from(limit_days).unwrap_or(i64::MAX);
        let mut rows = match dates {
            Some(range) => stmt.query(params![
                account_id,
                limit,
                range.start.to_string(),
                range.end.to_string()
            ])?,
            None => stmt.query(params![account_id, limit])?,
        };
        let mut records = Vec::new();
        while let Some(row) = rows.next()? {
            let money = |i: usize| decimal(&row.get::<_, String>(i)?);
            let starting_equity_gbp = money(1)?;
            let ending_equity_gbp = money(2)?;
            let net = ending_equity_gbp - starting_equity_gbp;
            let realized_pnl_gbp = money(4)?;
            let fees_gbp = money(5)?;
            let slippage_gbp = money(6)?;
            let accounting = row
                .get::<_, Option<String>>(17)?
                .as_deref()
                .map(serde_json::from_str)
                .transpose()
                .map_err(|e| LedgerError::InvalidSnapshot(e.to_string()))?;
            let day = DailyDayInput {
                utc_date: NaiveDate::parse_from_str(&row.get::<_, String>(0)?, "%Y-%m-%d")
                    .map_err(|e| LedgerError::InvalidSnapshot(e.to_string()))?,
                realized_pnl_gbp,
                unrealized_pnl_gbp: net - realized_pnl_gbp,
                gross_edge_gbp: net + fees_gbp + slippage_gbp,
                fees_gbp,
                slippage_gbp,
                trade_count: row.get::<_, u32>(7)? as usize,
                win_count: row.get::<_, u32>(8)? as usize,
                max_intraday_drawdown_bps: row.get(9)?,
                cost_gate_rejections: row.get::<_, u32>(10)? as usize,
                stale_feed_seconds: row.get::<_, u32>(11)? as u64,
                uptime_seconds: row.get::<_, u32>(12)? as u64,
                halt_events: row.get::<_, u32>(13)? as usize,
                profit_lock_events: row.get::<_, u32>(14)? as usize,
                regime_seconds: serde_json::from_str(&row.get::<_, String>(15)?)
                    .map_err(|e| LedgerError::InvalidSnapshot(e.to_string()))?,
                estimated_api_cost_gbp: money(16)?,
            };
            records.push(DailyRecord {
                day,
                starting_equity_gbp,
                ending_equity_gbp,
                peak_equity_gbp: money(3)?,
                accounting,
            });
        }
        records.reverse();
        Ok(records)
    }

    pub fn daily_accounts(&self) -> Result<Vec<String>, LedgerError> {
        let mut stmt = self
            .conn
            .prepare("SELECT DISTINCT account_id FROM daily_stats ORDER BY account_id")?;
        let rows = stmt.query_map([], |r| r.get(0))?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }

    /// Accumulate reporting-only estimated API spend for one account and UTC
    /// day. The amount is decimal text; additions use `Decimal`, never floats.
    #[allow(clippy::too_many_arguments)]
    pub fn record_api_cost(
        &self,
        account_id: &str,
        utc_date: NaiveDate,
        cost_label: &str,
        prompt_tokens: u64,
        completion_tokens: u64,
        estimated_cost_gbp: Decimal,
    ) -> Result<(), LedgerError> {
        let transaction = self.local_transaction()?;
        let tx = &self.conn;
        let existing: Option<(i64, i64, String)> = tx
            .query_row(
                "SELECT prompt_tokens, completion_tokens, estimated_cost_gbp
                 FROM api_costs WHERE utc_date = ?1 AND account_id = ?2 AND cost_label = ?3",
                params![utc_date.to_string(), account_id, cost_label],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        let (prompt_total, completion_total, cost_total) = match existing {
            Some((p, c, cost_s)) => {
                let current = Decimal::from_str(&cost_s)
                    .map_err(|e| LedgerError::InvalidDecimal(e.to_string()))?;
                (
                    p.max(0) as u64 + prompt_tokens,
                    c.max(0) as u64 + completion_tokens,
                    current + estimated_cost_gbp,
                )
            }
            None => (prompt_tokens, completion_tokens, estimated_cost_gbp),
        };
        let cost_text = crate::indicators::decimal_text(cost_total);
        tx.execute(
            "INSERT INTO api_costs (utc_date, account_id, cost_label, prompt_tokens, completion_tokens, estimated_cost_gbp, updated_at_utc)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(utc_date, account_id, cost_label) DO UPDATE SET
                prompt_tokens = excluded.prompt_tokens,
                completion_tokens = excluded.completion_tokens,
                estimated_cost_gbp = excluded.estimated_cost_gbp,
                updated_at_utc = excluded.updated_at_utc",
            params![
                utc_date.to_string(),
                account_id,
                cost_label,
                prompt_total as i64,
                completion_total as i64,
                cost_text,
                Utc::now().to_rfc3339(),
            ],
        )?;
        if let Some(tx) = transaction {
            tx.commit()?;
        }
        Ok(())
    }

    /// Load the UTC day's estimated API cost for one account as a decimal sum.
    pub fn load_api_cost_gbp(
        &self,
        account_id: &str,
        utc_date: NaiveDate,
    ) -> Result<Decimal, LedgerError> {
        let mut stmt = self.conn.prepare(
            "SELECT estimated_cost_gbp FROM api_costs WHERE account_id = ?1 AND utc_date = ?2",
        )?;
        let rows = stmt
            .query_map(params![account_id, utc_date.to_string()], |r| {
                r.get::<_, String>(0)
            })?
            .collect::<Result<Vec<_>, _>>()?;
        let mut total = Decimal::ZERO;
        for raw in rows {
            total +=
                Decimal::from_str(&raw).map_err(|e| LedgerError::InvalidDecimal(e.to_string()))?;
        }
        Ok(total)
    }

    pub fn save_risk_state(&self, account_id: &str, rm: &RiskManager) -> Result<(), LedgerError> {
        self.conn.execute(
            "INSERT INTO risk_state (
                account_id, utc_date, daily_loss_halted, profit_locked, manual_or_error_halted,
                stale_feed_halted, day_peak_pnl_bps, day_open_equity_gbp, day_peak_equity_gbp,
                max_intraday_drawdown_bps, error_streak, orders_today, updated_at_utc
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
             ON CONFLICT(account_id) DO UPDATE SET
                utc_date = excluded.utc_date,
                daily_loss_halted = excluded.daily_loss_halted,
                profit_locked = excluded.profit_locked,
                manual_or_error_halted = excluded.manual_or_error_halted,
                stale_feed_halted = excluded.stale_feed_halted,
                day_peak_pnl_bps = excluded.day_peak_pnl_bps,
                day_open_equity_gbp = excluded.day_open_equity_gbp,
                day_peak_equity_gbp = excluded.day_peak_equity_gbp,
                max_intraday_drawdown_bps = excluded.max_intraday_drawdown_bps,
                error_streak = excluded.error_streak,
                orders_today = excluded.orders_today,
                updated_at_utc = excluded.updated_at_utc",
            params![
                account_id,
                rm.current_utc_date.to_string(),
                i32::from(rm.daily_loss_halted),
                i32::from(rm.profit_locked),
                i32::from(rm.manual_or_error_halted),
                i32::from(rm.stale_feed_halted),
                rm.day_peak_pnl_bps,
                rm.day_open_equity_gbp.to_string(),
                rm.day_peak_equity_gbp.to_string(),
                rm.max_intraday_drawdown_bps,
                i64::from(rm.error_streak),
                i64::from(rm.effective_orders_today()),
                Utc::now().to_rfc3339(),
            ],
        )?;
        Ok(())
    }

    #[allow(clippy::type_complexity)]
    pub fn load_risk_state(
        &self,
        account_id: &str,
        rm: &mut RiskManager,
    ) -> Result<(), LedgerError> {
        let row: Option<(
            String,
            i32,
            i32,
            i32,
            i32,
            i64,
            String,
            String,
            i64,
            i64,
            i64,
        )> = self
            .conn
            .query_row(
                "SELECT utc_date, daily_loss_halted, profit_locked, manual_or_error_halted,
                        stale_feed_halted, day_peak_pnl_bps, day_open_equity_gbp,
                        day_peak_equity_gbp, max_intraday_drawdown_bps, error_streak, orders_today
                 FROM risk_state WHERE account_id = ?1",
                params![account_id],
                |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                        r.get(6)?,
                        r.get(7)?,
                        r.get(8)?,
                        r.get(9)?,
                        r.get(10)?,
                    ))
                },
            )
            .optional()?;
        if let Some((d, dlh, pl, meh, sfh, dpp, doe, dpe, mdd, es, ot)) = row {
            rm.current_utc_date = NaiveDate::parse_from_str(&d, "%Y-%m-%d")
                .map_err(|e| LedgerError::InvalidSnapshot(e.to_string()))?;
            rm.daily_loss_halted = dlh != 0;
            rm.profit_locked = pl != 0;
            rm.manual_or_error_halted = meh != 0;
            rm.stale_feed_halted = sfh != 0;
            rm.day_peak_pnl_bps = dpp;
            rm.day_open_equity_gbp = decimal(&doe)?;
            rm.day_peak_equity_gbp = decimal(&dpe)?;
            rm.max_intraday_drawdown_bps = mdd;
            rm.error_streak = es.max(0) as u32;
            rm.orders_today = ot.max(0) as u32;
        }
        Ok(())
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

    /// Closed trade feature snapshots for dataset export: only rows whose
    /// close-time join attached realized post-fee PnL. Open entries stay in
    /// `setup_features` and are omitted here.
    pub fn load_closed_trade_features(
        &self,
        account_id: Option<&str>,
    ) -> Result<Vec<ClosedTradeFeatureRow>, LedgerError> {
        let sql = "SELECT feature_id, signal_id, account_id, symbol, feature_schema_version,
                          feature_snapshot_json, closed_at_utc, net_pnl_gbp
                   FROM setup_features
                   WHERE closed_at_utc IS NOT NULL AND net_pnl_gbp IS NOT NULL AND symbol IS NOT NULL
                     AND (?1 IS NULL OR account_id = ?1)
                   ORDER BY closed_at_utc ASC, rowid ASC";
        let mut stmt = self.conn.prepare(sql)?;
        let rows = stmt
            .query_map(params![account_id], |r| {
                Ok(ClosedTradeFeatureRow {
                    feature_id: r.get(0)?,
                    signal_id: r.get(1)?,
                    account_id: r.get(2)?,
                    symbol: r.get(3)?,
                    feature_schema_version: r.get(4)?,
                    feature_snapshot_json: r.get(5)?,
                    closed_at_utc: r.get(6)?,
                    net_pnl_gbp: r.get(7)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Persist one account's per-symbol strategy trade state.
    pub fn save_strategy_state(
        &self,
        account_id: &str,
        symbol: &str,
        state: &SymbolTradeState,
    ) -> Result<(), LedgerError> {
        self.conn.execute(
            "INSERT INTO strategy_state (
                account_id, symbol, entry_price, peak_since_entry, pending_entry,
                pending_exit, bars_held, updated_at_utc
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT(account_id, symbol) DO UPDATE SET
                entry_price = excluded.entry_price,
                peak_since_entry = excluded.peak_since_entry,
                pending_entry = excluded.pending_entry,
                pending_exit = excluded.pending_exit,
                bars_held = excluded.bars_held,
                updated_at_utc = excluded.updated_at_utc",
            params![
                account_id,
                symbol,
                state.entry_price.map(|d| d.to_string()),
                state.peak_since_entry.map(|d| d.to_string()),
                i32::from(state.pending_entry),
                i32::from(state.pending_exit),
                state.bars_held as i64,
                Utc::now().to_rfc3339(),
            ],
        )?;
        Ok(())
    }

    /// Load all stored per-symbol strategy trade states for an account.
    pub fn load_strategy_states(
        &self,
        account_id: &str,
    ) -> Result<Vec<(crate::domain::Symbol, SymbolTradeState)>, LedgerError> {
        let mut stmt = self.conn.prepare(
            "SELECT symbol, entry_price, peak_since_entry, pending_entry, pending_exit, bars_held
             FROM strategy_state WHERE account_id = ?1",
        )?;
        let rows = stmt
            .query_map(params![account_id], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, Option<String>>(1)?,
                    r.get::<_, Option<String>>(2)?,
                    r.get::<_, i64>(3)?,
                    r.get::<_, i64>(4)?,
                    r.get::<_, i64>(5)?,
                ))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        let mut out = Vec::with_capacity(rows.len());
        for (sym_s, entry_s, peak_s, pe, px, bars) in rows {
            let sym = crate::domain::Symbol::parse(&sym_s)
                .map_err(|e| LedgerError::InvalidSymbol(format!("{sym_s}: {e}")))?;
            let entry_price = entry_s
                .as_deref()
                .map(Decimal::from_str)
                .transpose()
                .map_err(|e| LedgerError::InvalidDecimal(e.to_string()))?;
            let peak_since_entry = peak_s
                .as_deref()
                .map(Decimal::from_str)
                .transpose()
                .map_err(|e| LedgerError::InvalidDecimal(e.to_string()))?;
            out.push((
                sym,
                SymbolTradeState {
                    entry_price,
                    peak_since_entry,
                    pending_entry: pe != 0,
                    pending_exit: px != 0,
                    bars_held: bars.max(0) as usize,
                },
            ));
        }
        Ok(out)
    }

    /// Per-asset balances recorded for one account, as fixed-point decimals
    /// parsed from the decimal-text `paper_balances` rows.
    pub fn balances_for_account(
        &self,
        account_id: &str,
    ) -> Result<BTreeMap<String, Decimal>, LedgerError> {
        let mut stmt = self
            .conn
            .prepare("SELECT asset, available FROM paper_balances WHERE account_id = ?1")?;
        let rows = stmt.query_map(params![account_id], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?;
        let mut out = BTreeMap::new();
        for row in rows {
            let (asset, amount) = row?;
            let parsed = Decimal::from_str(&amount)
                .map_err(|e| LedgerError::InvalidDecimal(e.to_string()))?;
            out.insert(asset, parsed);
        }
        Ok(out)
    }

    /// Persist one paper-vs-live drift sample. Decimal text is validated
    /// fail-closed before insert; nothing is stored for malformed input.
    pub fn record_drift_sample(&self, sample: &DriftSampleRecord) -> Result<(), LedgerError> {
        for (label, value) in [
            ("paper_price", sample.paper_price.as_str()),
            ("live_price", sample.live_price.as_str()),
            ("paper_fee_amount", sample.paper_fee_amount.as_str()),
            ("live_fee_amount", sample.live_fee_amount.as_str()),
            ("paper_quantity", sample.paper_quantity.as_str()),
            ("live_quantity", sample.live_quantity.as_str()),
            ("price_divergence_bps", sample.price_divergence_bps.as_str()),
            ("fee_divergence_bps", sample.fee_divergence_bps.as_str()),
        ] {
            Decimal::from_str(value)
                .map_err(|e| LedgerError::InvalidDecimal(format!("{label}: {e}")))?;
        }
        if !matches!(sample.side.as_str(), "buy" | "sell") {
            return Err(LedgerError::InvalidSnapshot(format!(
                "unknown drift side {}",
                sample.side
            )));
        }
        self.conn.execute(
            "INSERT INTO drift_samples (
                sample_id, recorded_at_utc, utc_date, venue, order_id, signal_id, symbol, side,
                paper_price, live_price, paper_fee_amount, live_fee_amount,
                paper_quantity, live_quantity, price_divergence_bps, fee_divergence_bps,
                latency_divergence_ms, breached
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18)",
            params![
                sample.sample_id,
                sample.recorded_at_utc,
                sample.utc_date,
                sample.venue,
                sample.order_id,
                sample.signal_id,
                sample.symbol,
                sample.side,
                sample.paper_price,
                sample.live_price,
                sample.paper_fee_amount,
                sample.live_fee_amount,
                sample.paper_quantity,
                sample.live_quantity,
                sample.price_divergence_bps,
                sample.fee_divergence_bps,
                sample.latency_divergence_ms,
                i32::from(sample.breached),
            ],
        )?;
        Ok(())
    }

    /// Load recorded drift samples for one venue, optionally filtered to a UTC
    /// day (`YYYY-MM-DD`).
    pub fn load_drift_samples(
        &self,
        venue: &str,
        utc_date: Option<&str>,
    ) -> Result<Vec<DriftSampleRecord>, LedgerError> {
        if let Some(date) = utc_date {
            NaiveDate::parse_from_str(date, "%Y-%m-%d")
                .map_err(|e| LedgerError::InvalidSnapshot(format!("invalid drift date: {e}")))?;
        }
        let mut stmt = self.conn.prepare(
            "SELECT sample_id, recorded_at_utc, utc_date, venue, order_id, signal_id, symbol,
                    side, paper_price, live_price, paper_fee_amount, live_fee_amount,
                    paper_quantity, live_quantity, price_divergence_bps, fee_divergence_bps,
                    latency_divergence_ms, breached
             FROM drift_samples
             WHERE venue = ?1 AND (?2 IS NULL OR utc_date = ?2)
             ORDER BY rowid ASC",
        )?;
        let rows = stmt
            .query_map(params![venue, utc_date], |r| {
                Ok(DriftSampleRecord {
                    sample_id: r.get(0)?,
                    recorded_at_utc: r.get(1)?,
                    utc_date: r.get(2)?,
                    venue: r.get(3)?,
                    order_id: r.get(4)?,
                    signal_id: r.get(5)?,
                    symbol: r.get(6)?,
                    side: r.get(7)?,
                    paper_price: r.get(8)?,
                    live_price: r.get(9)?,
                    paper_fee_amount: r.get(10)?,
                    live_fee_amount: r.get(11)?,
                    paper_quantity: r.get(12)?,
                    live_quantity: r.get(13)?,
                    price_divergence_bps: r.get(14)?,
                    fee_divergence_bps: r.get(15)?,
                    latency_divergence_ms: r.get(16)?,
                    breached: r.get::<_, i32>(17)? != 0,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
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
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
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
            "SELECT account_id, order_id, client_order_id, symbol, side, order_type, time_in_force,
                    quantity, filled_quantity, limit_price, post_only, created_at_utc, status
             FROM paper_open_orders WHERE status NOT IN ('filled', 'cancelled', 'rejected')",
        )?;
        let open_rows = ostmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, String>(5)?,
                    r.get::<_, String>(6)?,
                    r.get::<_, String>(7)?,
                    r.get::<_, String>(8)?,
                    r.get::<_, Option<String>>(9)?,
                    r.get::<_, i32>(10)?,
                    r.get::<_, String>(11)?,
                    r.get::<_, String>(12)?,
                ))
            })?
            .collect::<Result<Vec<_>, _>>()?;

        let mut open_order_ids = Vec::with_capacity(open_rows.len());
        let mut open_orders = Vec::with_capacity(open_rows.len());
        for (account_id, oid, cid, sym, side_s, ot_s, tif_s, q_s, fq_s, lp_s, po_i, cat_s, st_s) in
            open_rows
        {
            open_order_ids.push(oid.clone());
            let invalid = |field| {
                LedgerError::InvalidSnapshot(format!("invalid {field} on paper order {oid}"))
            };
            crate::domain::Symbol::parse(&sym).map_err(|_| invalid("symbol"))?;
            let side = match side_s.as_str() {
                "sell" => Side::Sell,
                "buy" => Side::Buy,
                _ => return Err(invalid("side")),
            };
            let order_type = match ot_s.as_str() {
                "market" => OrderType::Market,
                "limit" => OrderType::Limit,
                _ => return Err(invalid("order type")),
            };
            let time_in_force = match tif_s.as_str() {
                "gtc" => TimeInForce::Gtc,
                "fok" => TimeInForce::Fok,
                "ioc" => TimeInForce::Ioc,
                _ => return Err(invalid("time in force")),
            };
            let quantity = decimal(&q_s)?;
            let filled_quantity = decimal(&fq_s)?;
            let limit_price = lp_s.as_deref().map(decimal).transpose()?;
            if quantity <= Decimal::ZERO
                || filled_quantity < Decimal::ZERO
                || filled_quantity >= quantity
                || !matches!(po_i, 0 | 1)
                || (order_type == OrderType::Limit) != limit_price.is_some()
                || limit_price.is_some_and(|price| price <= Decimal::ZERO)
                || (po_i != 0 && order_type == OrderType::Market)
                || [account_id.as_str(), oid.as_str(), cid.as_str()]
                    .iter()
                    .any(|id| id.trim().is_empty())
            {
                return Err(invalid("order parameters"));
            }
            let created_at_utc = DateTime::parse_from_rfc3339(&cat_s)
                .map(|dt| dt.with_timezone(&Utc))
                .map_err(|_| invalid("creation timestamp"))?;
            let status = match st_s.as_str() {
                "partially_filled" if filled_quantity > Decimal::ZERO => {
                    OrderStatus::PartiallyFilled
                }
                "open" if filled_quantity.is_zero() => OrderStatus::Open,
                _ => return Err(invalid("status")),
            };
            open_orders.push(RehydratedOrder {
                account_id,
                broker_order_id: oid,
                client_order_id: cid,
                symbol: sym,
                side,
                order_type,
                time_in_force,
                quantity,
                filled_quantity,
                limit_price,
                post_only: po_i != 0,
                created_at_utc,
                status,
            });
        }

        let fill_count: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM fills", [], |r| r.get(0))?;
        let order_count: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM orders", [], |r| r.get(0))?;
        let signal_count: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM signals", [], |r| r.get(0))?;
        let mut max_parsed: u64 = 0;
        let mut id_stmt = self.conn.prepare(
            "SELECT order_id FROM orders
             UNION ALL SELECT fill_id FROM fills
             UNION ALL SELECT signal_id FROM signals
             UNION ALL SELECT client_order_id FROM paper_open_orders",
        )?;
        let ids = id_stmt
            .query_map([], |r| r.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        for id in ids {
            if let Some(seq_num) = id.rsplit('-').next().and_then(|s| s.parse::<u64>().ok()) {
                max_parsed = max_parsed.max(seq_num);
            }
        }
        let next_seq = max_parsed.max((order_count + fill_count + signal_count).max(0) as u64) + 1;

        Ok(RecoveredState {
            kill_switch,
            accounts,
            positions,
            open_order_ids,
            open_orders,
            next_seq,
            fill_count: fill_count as usize,
        })
    }
}

/// v5 -> v6: add the `api_costs` reporting table and the daily_stats API cost
/// column. A future schema version is still refused by `open`.
fn migrate_v5_to_v6(conn: &Connection) -> Result<(), LedgerError> {
    conn.execute_batch(
        "
        PRAGMA user_version = 6;

        CREATE TABLE IF NOT EXISTS api_costs (
          utc_date TEXT NOT NULL,
          account_id TEXT NOT NULL,
          cost_label TEXT NOT NULL,
          prompt_tokens INTEGER NOT NULL DEFAULT 0,
          completion_tokens INTEGER NOT NULL DEFAULT 0,
          estimated_cost_gbp TEXT NOT NULL,
          updated_at_utc TEXT NOT NULL,
          PRIMARY KEY (utc_date, account_id, cost_label)
        );

        CREATE INDEX IF NOT EXISTS idx_api_costs_account_date
          ON api_costs (account_id, utc_date);
        ",
    )?;
    let has_daily_stats: i64 = conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'daily_stats'",
        [],
        |r| r.get(0),
    )?;
    if has_daily_stats > 0 && !column_exists(conn, "daily_stats", "estimated_api_cost_gbp")? {
        conn.execute(
            "ALTER TABLE daily_stats ADD COLUMN estimated_api_cost_gbp TEXT NOT NULL DEFAULT '0'",
            [],
        )?;
    }
    Ok(())
}

/// A null accounting payload distinguishes historical, incomplete daily rows.
fn migrate_v7_to_v8(conn: &Connection) -> Result<(), LedgerError> {
    let tx = conn.unchecked_transaction()?;
    for (table, column, kind) in [
        ("fills", "slippage_gbp", "TEXT"),
        ("fills", "is_maker", "INTEGER"),
        ("risk_rejections", "account_id", "TEXT"),
        ("daily_stats", "accounting_json", "TEXT"),
    ] {
        // Early scaffold databases may contain only a subset of these tables.
        let exists: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1)",
            [table],
            |r| r.get(0),
        )?;
        if exists && !column_exists(&tx, table, column)? {
            tx.execute(
                &format!("ALTER TABLE {table} ADD COLUMN {column} {kind}"),
                [],
            )?;
        }
    }
    tx.pragma_update(None, "user_version", 8)?;
    tx.commit()?;
    Ok(())
}

/// v6 -> v7: `drift_samples` persists paper-vs-live paired fill divergence
/// as decimal text for the canary go/no-go drift gate and daily reports.
fn migrate_v6_to_v7(conn: &Connection) -> Result<(), LedgerError> {
    conn.execute_batch(
        "
        CREATE TABLE IF NOT EXISTS drift_samples (
          sample_id TEXT PRIMARY KEY,
          recorded_at_utc TEXT NOT NULL,
          utc_date TEXT NOT NULL,
          venue TEXT NOT NULL,
          order_id TEXT NOT NULL,
          signal_id TEXT NOT NULL,
          symbol TEXT NOT NULL,
          side TEXT NOT NULL CHECK (side IN ('buy', 'sell')),
          paper_price TEXT NOT NULL,
          live_price TEXT NOT NULL,
          paper_fee_amount TEXT NOT NULL,
          live_fee_amount TEXT NOT NULL,
          paper_quantity TEXT NOT NULL,
          live_quantity TEXT NOT NULL,
          price_divergence_bps TEXT NOT NULL,
          fee_divergence_bps TEXT NOT NULL,
          latency_divergence_ms INTEGER NOT NULL,
          breached INTEGER NOT NULL CHECK (breached IN (0, 1))
        );
        CREATE INDEX IF NOT EXISTS idx_drift_samples_venue_date ON drift_samples (venue, utc_date);

        PRAGMA user_version = 7;
        ",
    )?;
    Ok(())
}

/// v4 -> v5: `setup_features` gains the symbol and the close-time join
/// columns (`closed_at_utc`, `net_pnl_gbp`) used by the dataset exporter.
fn migrate_v4_to_v5(conn: &Connection) -> Result<(), LedgerError> {
    conn.execute_batch(
        "
        PRAGMA user_version = 5;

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
    for (column, sql) in [
        (
            "symbol",
            "ALTER TABLE setup_features ADD COLUMN symbol TEXT",
        ),
        (
            "closed_at_utc",
            "ALTER TABLE setup_features ADD COLUMN closed_at_utc TEXT",
        ),
        (
            "net_pnl_gbp",
            "ALTER TABLE setup_features ADD COLUMN net_pnl_gbp TEXT",
        ),
    ] {
        if !column_exists(conn, "setup_features", column)? {
            conn.execute(sql, [])?;
        }
    }
    Ok(())
}

fn column_exists(conn: &Connection, table: &str, column: &str) -> Result<bool, LedgerError> {
    let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let name: String = row.get(1)?;
        if name == column {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Join the latest open entry snapshot for `(account_id, symbol)` to realized
/// post-fee PnL derived from the fills of that round trip. Called inside
/// `record_fill_idempotent`'s transaction when the sell fill flattens the
/// position.
fn attach_close_net_pnl(
    conn: &Connection,
    account_id: &str,
    symbol: &str,
    closed_at_utc: &str,
    closing_fill_rowid: i64,
) -> Result<(), LedgerError> {
    let open: Option<(String, String)> = conn
        .query_row(
            "SELECT feature_id, signal_id FROM setup_features
             WHERE account_id = ?1 AND symbol = ?2 AND net_pnl_gbp IS NULL
             ORDER BY rowid DESC LIMIT 1",
            params![account_id, symbol],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let Some((feature_id, signal_id)) = open else {
        return Ok(());
    };

    let min_buy_rowid: Option<i64> = conn
        .query_row(
            "SELECT MIN(f.rowid) FROM fills f
             JOIN paper_open_orders p ON p.order_id = f.order_id
             JOIN orders o ON o.order_id = f.order_id
             WHERE p.account_id = ?1 AND p.symbol = ?2 AND p.side = 'buy' AND o.signal_id = ?3",
            params![account_id, symbol, signal_id],
            |r| r.get(0),
        )
        .optional()?
        .flatten();
    let Some(min_buy_rowid) = min_buy_rowid else {
        return Ok(());
    };

    let mut stmt = conn.prepare(
        "SELECT p.side, f.price, f.fee_amount, f.fee_asset, f.base_asset, f.quote_asset,
                f.gbp_value, f.gbp_fx_rate
         FROM fills f
         JOIN paper_open_orders p ON p.order_id = f.order_id
         WHERE p.account_id = ?1 AND p.symbol = ?2 AND f.rowid >= ?3 AND f.rowid <= ?4
         ORDER BY f.rowid ASC",
    )?;
    let mut buy_gbp = Decimal::ZERO;
    let mut sell_gbp = Decimal::ZERO;
    let rows = stmt.query_map(
        params![account_id, symbol, min_buy_rowid, closing_fill_rowid],
        |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, String>(5)?,
                r.get::<_, String>(6)?,
                r.get::<_, String>(7)?,
            ))
        },
    )?;
    for row in rows {
        let (side, price_s, fee_s, fee_asset, base_asset, quote_asset, gbp_value_s, fx_s) = row?;
        let price =
            Decimal::from_str(&price_s).map_err(|e| LedgerError::InvalidDecimal(e.to_string()))?;
        let fee_amount =
            Decimal::from_str(&fee_s).map_err(|e| LedgerError::InvalidDecimal(e.to_string()))?;
        let gbp_value = Decimal::from_str(&gbp_value_s)
            .map_err(|e| LedgerError::InvalidDecimal(e.to_string()))?;
        let gbp_fx_rate =
            Decimal::from_str(&fx_s).map_err(|e| LedgerError::InvalidDecimal(e.to_string()))?;
        let fee_gbp = fill_fee_gbp(
            fee_amount,
            &fee_asset,
            &base_asset,
            &quote_asset,
            price,
            gbp_fx_rate,
        );
        match side.as_str() {
            "buy" => buy_gbp += gbp_value + fee_gbp,
            "sell" => sell_gbp += gbp_value - fee_gbp,
            other => {
                return Err(LedgerError::InvalidSnapshot(format!(
                    "unknown fill side {other}"
                )))
            }
        }
    }
    let net_pnl = crate::indicators::decimal_text(sell_gbp - buy_gbp);
    conn.execute(
        "UPDATE setup_features SET closed_at_utc = ?2, net_pnl_gbp = ?3
         WHERE feature_id = ?1 AND net_pnl_gbp IS NULL",
        params![feature_id, closed_at_utc, net_pnl],
    )?;
    Ok(())
}

/// Convert a fill fee into GBP using the fill's `fee_asset`, `quote_asset`,
/// `gbp_fx_rate`, and (for a base-asset fee) its execution price.
fn fill_fee_gbp(
    fee_amount: Decimal,
    fee_asset: &str,
    base_asset: &str,
    quote_asset: &str,
    price: Decimal,
    gbp_fx_rate: Decimal,
) -> Decimal {
    if fee_asset == "GBP" {
        fee_amount
    } else if fee_asset == quote_asset {
        fee_amount * gbp_fx_rate
    } else if fee_asset == base_asset {
        fee_amount * price * gbp_fx_rate
    } else {
        fee_amount * gbp_fx_rate
    }
}

/// v3 -> v4: `strategy_state` persists per-symbol entry/peak/pending/bars so
/// stops and pending flags survive a daemon restart.
fn migrate_v3_to_v4(conn: &Connection) -> Result<(), LedgerError> {
    conn.execute_batch(
        "
        PRAGMA user_version = 4;

        CREATE TABLE IF NOT EXISTS strategy_state (
          account_id TEXT NOT NULL,
          symbol TEXT NOT NULL,
          entry_price TEXT,
          peak_since_entry TEXT,
          pending_entry INTEGER NOT NULL,
          pending_exit INTEGER NOT NULL,
          bars_held INTEGER NOT NULL,
          updated_at_utc TEXT NOT NULL,
          PRIMARY KEY (account_id, symbol)
        );
        ",
    )?;
    Ok(())
}

/// v2 -> v3: `risk_state` gains the UTC day-open equity mark so day P&L
/// baselines survive a restart mid-day.
fn migrate_v2_to_v3(conn: &Connection) -> Result<(), LedgerError> {
    conn.execute_batch(
        "
        PRAGMA user_version = 3;

        ALTER TABLE risk_state ADD COLUMN day_open_equity_gbp TEXT NOT NULL DEFAULT '0';
        ",
    )?;
    Ok(())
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
          order_type TEXT NOT NULL DEFAULT 'market',
          time_in_force TEXT NOT NULL DEFAULT 'ioc',
          quantity TEXT NOT NULL,
          filled_quantity TEXT NOT NULL,
          limit_price TEXT,
          post_only INTEGER NOT NULL DEFAULT 0,
          created_at_utc TEXT NOT NULL DEFAULT '',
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

        CREATE TABLE IF NOT EXISTS risk_state (
          account_id TEXT PRIMARY KEY,
          utc_date TEXT NOT NULL,
          daily_loss_halted INTEGER NOT NULL,
          profit_locked INTEGER NOT NULL,
          manual_or_error_halted INTEGER NOT NULL,
          stale_feed_halted INTEGER NOT NULL,
          day_peak_pnl_bps INTEGER NOT NULL,
          day_peak_equity_gbp TEXT NOT NULL,
          max_intraday_drawdown_bps INTEGER NOT NULL,
          error_streak INTEGER NOT NULL,
          orders_today INTEGER NOT NULL,
          updated_at_utc TEXT NOT NULL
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

/// Exclusive per-database process lease backed by an OS file lock next to the
/// SQLite path. Stale lease files are harmless because the OS releases the
/// lock when the process exits.
pub struct LedgerLease {
    _file: File,
}

impl LedgerLease {
    pub fn try_acquire(db_path: &Path) -> Result<Self, LedgerError> {
        let mut lock_name = db_path.as_os_str().to_os_string();
        lock_name.push(".lock");
        let lock_path = PathBuf::from(lock_name);
        let mut file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&lock_path)
            .map_err(|e| LedgerError::DatabaseLocked(format!("{}: {e}", lock_path.display())))?;
        file.try_lock()
            .map_err(|e| LedgerError::DatabaseLocked(format!("{}: {e}", lock_path.display())))?;
        let _ = file.set_len(0);
        let _ = file.seek(SeekFrom::Start(0));
        let _ = write!(file, "{}", std::process::id());
        let _ = file.flush();
        Ok(Self { _file: file })
    }
}
#[cfg(test)]
mod legacy_guards;
