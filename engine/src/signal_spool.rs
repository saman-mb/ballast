use crate::signal::{Side, Signal, Venue};
use crate::strategy::Intent;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// Default cap on pending spool documents. Enqueue evicts the oldest file
/// beyond this bound so the spool cannot grow without limit.
pub const DEFAULT_SPOOL_MAX_ENTRIES: usize = 256;

/// Ballast-owned signal source identifier. Never reintroduce external repo names.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SignalSource {
    Strategy,
    Api,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SignalIntent {
    Enter,
    Exit,
    Reduce,
    Hold,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SignalHorizon {
    Intraday,
    Swing,
    Position,
}

/// Signal document matching `schemas/signal.schema.json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SignalDocumentV1 {
    pub signal_id: String,
    pub emitted_at: String,
    pub source: SignalSource,
    pub venue: Venue,
    pub symbol: String,
    pub base_asset: String,
    pub quote_asset: String,
    pub side: Side,
    pub intent: SignalIntent,
    pub confidence: f64,
    pub horizon: SignalHorizon,
    pub rationale: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suggested_notional_quote: Option<String>,
}

impl SignalDocumentV1 {
    /// Build a schema-shaped signal from a deterministic strategy entry intent.
    #[must_use]
    pub fn from_intent(
        intent: &Intent,
        strategy_id: &str,
        suggested_notional_quote: Option<Decimal>,
    ) -> Self {
        let symbol = intent.symbol.as_str().to_owned();
        let (base, quote) = symbol
            .split_once('/')
            .map_or(("BTC".to_owned(), "GBP".to_owned()), |(base, quote)| {
                (base.to_owned(), quote.to_owned())
            });
        Self {
            signal_id: uuid::Uuid::new_v4().to_string(),
            emitted_at: intent.candle_close_utc.to_rfc3339(),
            source: SignalSource::Strategy,
            venue: Venue::Paper,
            symbol,
            base_asset: base,
            quote_asset: quote,
            side: Side::Buy,
            intent: SignalIntent::Enter,
            confidence: 0.5,
            horizon: SignalHorizon::Intraday,
            rationale: format!("deterministic strategy entry from {strategy_id}"),
            suggested_notional_quote: suggested_notional_quote.and_then(schema_decimal_text),
        }
    }

    /// Validate the document against the constraints in `schemas/signal.schema.json`.
    pub fn validate(&self) -> Result<(), String> {
        uuid::Uuid::parse_str(&self.signal_id)
            .map_err(|_| "signal_id must be a uuid".to_owned())?;
        chrono::DateTime::parse_from_rfc3339(&self.emitted_at)
            .map_err(|_| "emitted_at must be RFC3339 UTC".to_owned())?;
        crate::domain::Symbol::parse(&self.symbol).map_err(|e| format!("invalid symbol: {e}"))?;
        let (base, quote) = self
            .symbol
            .split_once('/')
            .ok_or_else(|| "symbol must be BASE/QUOTE".to_owned())?;
        if self.base_asset != base || self.quote_asset != quote {
            return Err("base_asset/quote_asset must match symbol".to_owned());
        }
        if !is_asset(&self.base_asset) || !is_asset(&self.quote_asset) {
            return Err("invalid asset code".to_owned());
        }
        if !(0.0..=1.0).contains(&self.confidence) || !self.confidence.is_finite() {
            return Err("confidence must be in [0, 1]".to_owned());
        }
        if self.rationale.is_empty() || self.rationale.chars().count() > 2000 {
            return Err("rationale length out of range".to_owned());
        }
        if let Some(notional) = &self.suggested_notional_quote {
            if !is_schema_decimal(notional) {
                return Err("suggested_notional_quote must be decimal text".to_owned());
            }
        }
        Ok(())
    }
}

fn is_asset(asset: &str) -> bool {
    !asset.is_empty()
        && asset.len() <= 12
        && asset
            .chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
}

fn is_schema_decimal(value: &str) -> bool {
    let Some((whole, frac)) = value.split_once('.') else {
        return value == "0"
            || (!value.is_empty()
                && !value.starts_with('0')
                && value.chars().all(|c| c.is_ascii_digit()));
    };
    if frac.is_empty() || frac.len() > 8 || !frac.chars().all(|c| c.is_ascii_digit()) {
        return false;
    }
    if whole == "0" {
        true
    } else {
        !whole.is_empty() && !whole.starts_with('0') && whole.chars().all(|c| c.is_ascii_digit())
    }
}

fn schema_decimal_text(value: Decimal) -> Option<String> {
    if value <= Decimal::ZERO {
        return None;
    }
    let rounded = value.round_dp(8).normalize();
    let text = rounded.to_string();
    is_schema_decimal(&text).then_some(text)
}

/// Summary returned by [`SpoolQueue::recover`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SpoolRecoveryReport {
    pub removed_temp_files: usize,
    pub quarantined_invalid: usize,
    pub evicted_overflow: usize,
    pub remaining: usize,
}

static SPOOL_SEQUENCE: AtomicU64 = AtomicU64::new(0);

/// Durable, bounded file-backed spool for `schemas/signal.schema.json`
/// documents. Writes are atomic (temp file + rename), dequeue is deterministic
/// (sorted filename order), corrupt documents are quarantined rather than
/// blocking the queue, and overflow evicts the oldest entries.
#[derive(Debug, Clone)]
pub struct SpoolQueue {
    dir: PathBuf,
    max_entries: usize,
}

impl SpoolQueue {
    pub fn new(dir: impl AsRef<Path>, max_entries: usize) -> Self {
        Self {
            dir: dir.as_ref().to_path_buf(),
            max_entries: max_entries.max(1),
        }
    }

    #[must_use]
    pub fn default_dir(dir: impl AsRef<Path>) -> Self {
        Self::new(dir, DEFAULT_SPOOL_MAX_ENTRIES)
    }

    #[must_use]
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn len(&self) -> usize {
        self.json_paths().map_or(0, |paths| paths.len())
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn enqueue(&self, signal: &SignalDocumentV1) -> Result<PathBuf, String> {
        signal.validate()?;
        std::fs::create_dir_all(&self.dir).map_err(|e| format!("spool dir create failed: {e}"))?;
        let temp_path = self.dir.join(format!(".{}.tmp", uuid::Uuid::new_v4()));
        let body = serde_json::to_string_pretty(signal)
            .map_err(|e| format!("signal serialization failed: {e}"))?;
        std::fs::write(&temp_path, body).map_err(|e| format!("spool write failed: {e}"))?;
        let seq = SPOOL_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let final_path = self
            .dir
            .join(format!("{nanos:020}-{seq:08}-{}.json", signal.signal_id));
        std::fs::rename(&temp_path, &final_path)
            .map_err(|e| format!("spool rename failed: {e}"))?;
        self.enforce_bound()?;
        Ok(final_path)
    }

    /// Remove abandoned temp files, quarantine invalid JSON documents, and
    /// evict overflow beyond the configured bound.
    pub fn recover(&self) -> Result<SpoolRecoveryReport, String> {
        std::fs::create_dir_all(&self.dir).map_err(|e| format!("spool dir create failed: {e}"))?;
        let mut report = SpoolRecoveryReport::default();
        let entries =
            std::fs::read_dir(&self.dir).map_err(|e| format!("spool read_dir failed: {e}"))?;
        for entry in entries.flatten() {
            let path = entry.path();
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if name.ends_with(".tmp") {
                if std::fs::remove_file(&path).is_ok() {
                    report.removed_temp_files += 1;
                }
                continue;
            }
            if path.extension().and_then(|s| s.to_str()) != Some("json") {
                continue;
            }
            let valid = std::fs::read_to_string(&path)
                .ok()
                .and_then(|raw| serde_json::from_str::<SignalDocumentV1>(&raw).ok())
                .and_then(|doc| doc.validate().ok())
                .is_some();
            if !valid && self.quarantine(&path) {
                report.quarantined_invalid += 1;
            }
        }
        let mut paths = self.json_paths()?;
        paths.sort();
        while paths.len() > self.max_entries {
            if let Some(oldest) = paths.first() {
                if std::fs::remove_file(oldest).is_ok() {
                    report.evicted_overflow += 1;
                    paths.remove(0);
                } else {
                    break;
                }
            } else {
                break;
            }
        }
        report.remaining = paths.len();
        Ok(report)
    }

    /// Pop the oldest valid signal document. Corrupt files are quarantined
    /// and skipped so one bad entry cannot block the queue.
    pub fn dequeue(&self) -> Result<Option<SignalDocumentV1>, String> {
        let mut paths = self.json_paths()?;
        paths.sort();
        for path in paths {
            let parsed = std::fs::read_to_string(&path)
                .ok()
                .and_then(|raw| serde_json::from_str::<SignalDocumentV1>(&raw).ok())
                .filter(|doc| doc.validate().is_ok());
            match parsed {
                Some(doc) => {
                    std::fs::remove_file(&path).map_err(|e| format!("spool remove failed: {e}"))?;
                    return Ok(Some(doc));
                }
                None => {
                    let _ = self.quarantine(&path);
                }
            }
        }
        Ok(None)
    }

    /// Drain all currently valid signal documents in deterministic FIFO order.
    /// Errors are logged and terminate the drain without halting trading.
    pub fn drain(&self) -> Vec<SignalDocumentV1> {
        let mut out = Vec::new();
        loop {
            match self.dequeue() {
                Ok(Some(doc)) => out.push(doc),
                Ok(None) => break,
                Err(err) => {
                    tracing::warn!(error = %err, "spool drain stopped fail-open");
                    break;
                }
            }
        }
        out
    }

    fn json_paths(&self) -> Result<Vec<PathBuf>, String> {
        if !self.dir.exists() {
            return Ok(Vec::new());
        }
        let entries =
            std::fs::read_dir(&self.dir).map_err(|e| format!("spool read_dir failed: {e}"))?;
        let mut paths = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_file() && path.extension().and_then(|s| s.to_str()) == Some("json") {
                paths.push(path);
            }
        }
        paths.sort();
        Ok(paths)
    }

    fn enforce_bound(&self) -> Result<(), String> {
        let mut paths = self.json_paths()?;
        paths.sort();
        while paths.len() > self.max_entries {
            if let Some(oldest) = paths.first() {
                std::fs::remove_file(oldest).map_err(|e| format!("spool eviction failed: {e}"))?;
                paths.remove(0);
            } else {
                break;
            }
        }
        Ok(())
    }

    fn quarantine(&self, path: &Path) -> bool {
        let rejected = self.dir.join("rejected");
        if std::fs::create_dir_all(&rejected).is_err() {
            return std::fs::remove_file(path).is_ok();
        }
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("invalid.json");
        let seq = SPOOL_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let dest = rejected.join(format!("{seq:08}-{name}"));
        std::fs::rename(path, dest).is_ok() || std::fs::remove_file(path).is_ok()
    }
}

/// Read JSON signal files from `spool_dir` without consuming them. Malformed
/// files are skipped fail-open rather than aborting the read.
pub fn read_spool_signals(spool_dir: &Path) -> Result<Vec<Signal>, String> {
    if !spool_dir.exists() {
        return Ok(Vec::new());
    }
    let mut entries: Vec<PathBuf> = std::fs::read_dir(spool_dir)
        .map_err(|e| format!("read_dir failed: {e}"))?
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().and_then(|s| s.to_str()) == Some("json"))
        .collect();
    entries.sort();
    let mut out = Vec::new();
    for path in entries {
        let Ok(raw) = std::fs::read_to_string(&path) else {
            continue;
        };
        let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw) else {
            continue;
        };
        let side = match v["side"].as_str() {
            Some("buy") => Side::Buy,
            Some("sell") => Side::Sell,
            _ => continue,
        };
        let venue = match v["venue"].as_str() {
            Some("paper") => Venue::Paper,
            Some("kraken") => Venue::Kraken,
            Some("coinbase_advanced") => Venue::CoinbaseAdvanced,
            Some("binance") => Venue::Binance,
            _ => continue,
        };
        if let (Some(id), Some(sym)) = (v["signal_id"].as_str(), v["symbol"].as_str()) {
            out.push(Signal {
                signal_id: id.to_owned(),
                symbol: sym.to_owned(),
                side,
                venue,
            });
        }
    }
    Ok(out)
}
