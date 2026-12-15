//! Versioned trade-feature snapshot persistence shape and JSONL dataset
//! exporter.
//!
//! The exporter opens the SQLite ledger read-only (`PRAGMA query_only`), reads
//! only closed trade snapshots whose close-time join attached realized
//! post-fee PnL, and writes one JSON object per closed trade. It opens no
//! sockets, writes no database rows, calls no model, and downloads no weights.
//! Decimal values stay decimal text and basis points stay integers.

use crate::agent_client::FeatureSnapshotV1;
use crate::ledger::{LedgerError, PaperLedger};
use crate::regime::Regime;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::Path;

/// Persisted v1 feature snapshot: the agent-compatible `FeatureSnapshotV1`
/// fields plus the fee schedule applied to the entry as decimal text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistedFeatureSnapshotV1 {
    #[serde(flatten)]
    pub snapshot: FeatureSnapshotV1,
    pub fee_tier: String,
}

impl PersistedFeatureSnapshotV1 {
    #[must_use]
    pub fn new(snapshot: FeatureSnapshotV1, fee_tier: impl Into<String>) -> Self {
        Self {
            snapshot,
            fee_tier: fee_tier.into(),
        }
    }

    /// Serialize the snapshot in the persisted shape recorded in
    /// `setup_features.feature_snapshot_json`.
    pub fn to_json_string(&self) -> Result<String, serde_json::Error> {
        serde_json::to_string(self)
    }
}

/// One trainable JSONL row: a closed trade's v1 snapshot plus its account id
/// and realized PnL net of fees in decimal GBP text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClosedTradeExampleV1 {
    pub feature_schema_version: u32,
    pub feature_id: String,
    pub signal_id: String,
    pub account_id: String,
    pub closed_at_utc: String,
    pub net_pnl_gbp: String,
    pub symbol: String,
    pub regime: Regime,
    pub strategy_id: String,
    pub candle_close_utc: String,
    pub spread_bps: String,
    pub expected_move_bps: i64,
    pub round_trip_cost_bps: i64,
    pub day_pnl_bps: i64,
    pub open_positions: usize,
    pub indicators: BTreeMap<String, String>,
    pub fee_tier: String,
}

#[derive(Debug)]
pub enum DatasetError {
    Ledger(LedgerError),
    Io(std::io::Error),
    Json(String),
    UnsupportedFeatureSchemaVersion(u32),
}

impl std::fmt::Display for DatasetError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Ledger(e) => write!(f, "{e}"),
            Self::Io(e) => write!(f, "dataset output error: {e}"),
            Self::Json(s) => write!(f, "invalid feature snapshot json: {s}"),
            Self::UnsupportedFeatureSchemaVersion(v) => {
                write!(f, "unsupported feature_schema_version in ledger: {v}")
            }
        }
    }
}

impl std::error::Error for DatasetError {}

impl From<LedgerError> for DatasetError {
    fn from(value: LedgerError) -> Self {
        Self::Ledger(value)
    }
}

impl From<std::io::Error> for DatasetError {
    fn from(value: std::io::Error) -> Self {
        Self::Io(value)
    }
}

/// Read closed trade rows from a read-only ledger and build export examples.
/// Open entries (no close-time PnL join yet) are omitted.
pub fn closed_trade_examples(
    ledger: &PaperLedger,
    account_id: Option<&str>,
) -> Result<Vec<ClosedTradeExampleV1>, DatasetError> {
    let rows = ledger.load_closed_trade_features(account_id)?;
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let persisted: PersistedFeatureSnapshotV1 =
            serde_json::from_str(&row.feature_snapshot_json)
                .map_err(|e| DatasetError::Json(format!("{}: {e}", row.feature_id)))?;
        if persisted.snapshot.feature_schema_version != 1 || row.feature_schema_version != 1 {
            return Err(DatasetError::UnsupportedFeatureSchemaVersion(
                persisted.snapshot.feature_schema_version,
            ));
        }
        if persisted.snapshot.symbol != row.symbol {
            return Err(DatasetError::Json(format!(
                "{}: symbol mismatch between snapshot ({}) and row ({})",
                row.feature_id, persisted.snapshot.symbol, row.symbol
            )));
        }
        out.push(ClosedTradeExampleV1 {
            feature_schema_version: persisted.snapshot.feature_schema_version,
            feature_id: row.feature_id,
            signal_id: row.signal_id,
            account_id: row.account_id,
            closed_at_utc: row.closed_at_utc,
            net_pnl_gbp: row.net_pnl_gbp,
            symbol: persisted.snapshot.symbol,
            regime: persisted.snapshot.regime,
            strategy_id: persisted.snapshot.strategy_id,
            candle_close_utc: persisted.snapshot.candle_close_utc,
            spread_bps: persisted.snapshot.spread_bps,
            expected_move_bps: persisted.snapshot.expected_move_bps,
            round_trip_cost_bps: persisted.snapshot.round_trip_cost_bps,
            day_pnl_bps: persisted.snapshot.day_pnl_bps,
            open_positions: persisted.snapshot.open_positions,
            indicators: persisted.snapshot.indicators,
            fee_tier: persisted.fee_tier,
        });
    }
    Ok(out)
}

/// Export closed trades from `db_path` to `out_path` as JSONL, opening the
/// ledger read-only. Returns the number of rows written.
pub fn export_dataset_jsonl(
    db_path: &Path,
    out_path: &Path,
    account_id: Option<&str>,
) -> Result<usize, DatasetError> {
    let ledger = PaperLedger::open_read_only(db_path)?;
    let examples = closed_trade_examples(&ledger, account_id)?;
    let mut lines = Vec::with_capacity(examples.len());
    for example in &examples {
        let line = serde_json::to_string(example)
            .map_err(|e| DatasetError::Json(format!("{}: {e}", example.feature_id)))?;
        lines.push(line);
    }
    let file = File::create(out_path)?;
    let mut writer = BufWriter::new(file);
    for line in &lines {
        writer.write_all(line.as_bytes())?;
        writer.write_all(b"\n")?;
    }
    writer.flush()?;
    Ok(lines.len())
}
