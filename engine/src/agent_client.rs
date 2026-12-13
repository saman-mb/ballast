//! Thin OpenAI-compatible meta-filter client & file-spool reader.
//!
//! Strictly enforces `feature_schema_version == 1`. Can only approve, scale
//! down (`0.0 <= multiplier <= 1.0`), or veto. Never holds broker credentials
//! and never bypasses Rust risk ceilings, cost gate, or kill switch.

use crate::config::{AgentConfig, AgentMode};
use crate::regime::Regime;
use crate::signal::Signal;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FeatureSnapshotV1 {
    pub feature_schema_version: u32,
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
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MetaFilterAction {
    Approve,
    Veto,
    Scale,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MetaFilterResponseV1 {
    pub feature_schema_version: u32,
    pub action: MetaFilterAction,
    pub size_multiplier: String,
    pub confidence: String,
    pub rationale: String,
}

impl MetaFilterResponseV1 {
    pub fn validated_multiplier(&self) -> Result<Decimal, String> {
        if self.feature_schema_version != 1 {
            return Err("feature_schema_version mismatch".to_owned());
        }
        let m: Decimal = self
            .size_multiplier
            .parse()
            .map_err(|_| "invalid size_multiplier".to_owned())?;
        if m < Decimal::ZERO || m > Decimal::ONE {
            return Err("size_multiplier must be in [0, 1]".to_owned());
        }
        Ok(match self.action {
            MetaFilterAction::Approve => Decimal::ONE,
            MetaFilterAction::Veto => Decimal::ZERO,
            MetaFilterAction::Scale => m,
        })
    }
}

/// Thin OpenAI-compatible HTTP client (`/v1/chat/completions`).
pub struct OpenAiMetaFilterClient {
    config: AgentConfig,
    http: reqwest::Client,
}

impl OpenAiMetaFilterClient {
    pub fn new(config: AgentConfig) -> Result<Self, String> {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_millis(config.timeout_ms.max(200)))
            .build()
            .map_err(|e| format!("http client build failed: {e}"))?;
        Ok(Self { config, http })
    }

    pub async fn evaluate(
        &self,
        snapshot: &FeatureSnapshotV1,
    ) -> Result<MetaFilterResponseV1, String> {
        if self.config.mode != AgentMode::MetaFilter {
            return Ok(MetaFilterResponseV1 {
                feature_schema_version: 1,
                action: MetaFilterAction::Approve,
                size_multiplier: "1".to_owned(),
                confidence: "1".to_owned(),
                rationale: "meta_filter disabled".to_owned(),
            });
        }
        if snapshot.feature_schema_version != self.config.feature_schema_version {
            return Err("feature_schema_version mismatch".to_owned());
        }

        let url = format!(
            "{}/chat/completions",
            self.config.base_url.trim_end_matches('/')
        );
        let payload = serde_json::json!({
            "model": self.config.model,
            "temperature": 0,
            "messages": [
                {"role": "system", "content": "Return MetaFilterResponseV1 JSON only."},
                {"role": "user", "content": serde_json::to_string(snapshot).unwrap_or_default()}
            ]
        });

        let mut req = self.http.post(&url).json(&payload);
        if !self.config.api_key_env.is_empty() {
            if let Some(key) = resolve_model_key(&self.config.api_key_env) {
                req = req.bearer_auth(key);
            }
        }

        let resp = req
            .send()
            .await
            .map_err(|e| format!("agent request failed: {e}"))?;
        if !resp.status().is_success() {
            return Err(format!("agent HTTP {}", resp.status()));
        }
        let body: serde_json::Value = resp
            .json()
            .await
            .map_err(|e| format!("invalid json: {e}"))?;
        let content = body["choices"][0]["message"]["content"]
            .as_str()
            .ok_or_else(|| "missing choices[0].message.content".to_owned())?;
        let parsed: MetaFilterResponseV1 = serde_json::from_str(content)
            .map_err(|e| format!("invalid MetaFilterResponseV1: {e}"))?;
        let _ = parsed.validated_multiplier()?;
        Ok(parsed)
    }

    /// Probe endpoint reachability and schema compliance (`ballast-engine check-agent`).
    pub async fn check_agent(&self) -> Result<MetaFilterResponseV1, String> {
        let mut probe_cfg = self.config.clone();
        probe_cfg.mode = AgentMode::MetaFilter;
        let probe_client = Self::new(probe_cfg)?;
        let snapshot = FeatureSnapshotV1 {
            feature_schema_version: self.config.feature_schema_version,
            symbol: "BTC/GBP".to_owned(),
            regime: Regime::Trend,
            strategy_id: "probe".to_owned(),
            candle_close_utc: "2026-12-12T18:00:00Z".to_owned(),
            spread_bps: "5".to_owned(),
            expected_move_bps: 150,
            round_trip_cost_bps: 50,
            day_pnl_bps: 0,
            open_positions: 0,
            indicators: BTreeMap::new(),
        };
        probe_client.evaluate(&snapshot).await
    }
}

fn resolve_model_key(label: &str) -> Option<String> {
    if let Ok(val) = std::env::var(label) {
        if !val.trim().is_empty() {
            return Some(val);
        }
    }
    #[cfg(target_os = "macos")]
    {
        if let Ok(out) = std::process::Command::new("security")
            .args(["find-generic-password", "-s", "ballast", "-a", label, "-w"])
            .output()
        {
            if out.status.success() {
                let s = String::from_utf8_lossy(&out.stdout).trim().to_owned();
                if !s.is_empty() {
                    return Some(s);
                }
            }
        }
    }
    None
}

/// Read JSON signal files from `spool_dir` (`mode: spool`).
pub fn read_spool_signals(spool_dir: &Path) -> Result<Vec<Signal>, String> {
    if !spool_dir.exists() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    let entries = std::fs::read_dir(spool_dir).map_err(|e| format!("read_dir failed: {e}"))?;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) != Some("json") {
            continue;
        }
        let raw = std::fs::read_to_string(&path).map_err(|e| format!("read failed: {e}"))?;
        let v: serde_json::Value =
            serde_json::from_str(&raw).map_err(|e| format!("invalid signal json: {e}"))?;
        let side = match v["side"].as_str() {
            Some("buy") => crate::signal::Side::Buy,
            Some("sell") => crate::signal::Side::Sell,
            _ => continue,
        };
        let venue = match v["venue"].as_str() {
            Some("paper") => crate::signal::Venue::Paper,
            Some("kraken") => crate::signal::Venue::Kraken,
            Some("coinbase_advanced") => crate::signal::Venue::CoinbaseAdvanced,
            Some("binance") => crate::signal::Venue::Binance,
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
