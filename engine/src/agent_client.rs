//! Thin generic OpenAI-compatible meta-filter client, prompt guard, and
//! durable bounded signal spool queue.
//!
//! Strictly enforces `feature_schema_version == 1`. Can only approve, scale
//! down (`0.0 <= multiplier <= 1.0`), or veto. Never holds broker credentials
//! and never bypasses Rust risk ceilings, cost gate, or kill switch.

use crate::config::{AgentConfig, AgentMode};
use crate::regime::Regime;
use crate::signal::{Side, Signal, Venue};
use crate::strategy::Intent;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Default cap on pending spool documents. Enqueue evicts the oldest file
/// beyond this bound so the spool cannot grow without limit.
pub const DEFAULT_SPOOL_MAX_ENTRIES: usize = 256;

/// Instruction sent to the generic OpenAI-compatible endpoint. Contains no
/// numeric risk ceilings, drawdown thresholds, or allowlist entries.
pub const META_FILTER_SYSTEM_PROMPT: &str = "You are a trade entry meta-filter. Return MetaFilterResponseV1 JSON only. Approve, scale down, or veto the proposed entry. Never increase the entry size above the proposed quantity.";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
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

impl MetaFilterAction {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Approve => "approve",
            Self::Veto => "veto",
            Self::Scale => "scale",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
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

/// Token counts reported by an OpenAI-compatible chat-completions response.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TokenUsage {
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
}

impl TokenUsage {
    #[must_use]
    pub fn total_tokens(self) -> u64 {
        self.prompt_tokens.saturating_add(self.completion_tokens)
    }
}

/// A validated meta-filter response plus the token usage it reported.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MetaFilterEvaluation {
    pub response: MetaFilterResponseV1,
    pub usage: TokenUsage,
}

/// Apply a validated filter response to an entry quantity. An approval keeps
/// the quantity, a scale-down multiplies by `[0, 1]`, and a veto or zero
/// quantity yields `None`. Never returns a quantity larger than `original`.
pub fn filtered_quantity(
    original: Decimal,
    response: &MetaFilterResponseV1,
) -> Result<Option<Decimal>, String> {
    let multiplier = response.validated_multiplier()?;
    if multiplier <= Decimal::ZERO || original <= Decimal::ZERO {
        return Ok(None);
    }
    let scaled = (original * multiplier).min(original);
    if scaled <= Decimal::ZERO {
        Ok(None)
    } else {
        Ok(Some(scaled))
    }
}

/// Estimate reporting-only API cost in GBP from token usage and a price per
/// token in GBP decimal text. Costs are decimal, never binary floats.
#[must_use]
pub fn estimate_api_cost_gbp(usage: TokenUsage, price_per_token_gbp: Decimal) -> Decimal {
    let cost = Decimal::from(usage.total_tokens()) * price_per_token_gbp;
    crate::indicators::decimal_text(cost)
        .parse()
        .unwrap_or(Decimal::ZERO)
}

/// Detect numeric scaffold risk ceilings, drawdown thresholds, or allowlist
/// wording in a prompt. Used by fixture tests and before sending a request.
#[must_use]
pub fn prompt_contains_scaffold_ceilings(prompt: &str) -> bool {
    let lower = prompt.to_ascii_lowercase();
    let markers = [
        "max_position_notional",
        "max_gross_exposure",
        "max_daily_drawdown",
        "drawdown threshold",
        "position ceiling",
        "gross exposure",
        "allowlist",
    ];
    if markers.iter().any(|marker| lower.contains(marker)) {
        return true;
    }
    let normalized = prompt.replace([',', '£'], "");
    normalized
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '.' || c == '_'))
        .map(|token| token.trim_matches('_'))
        .any(|token| {
            matches!(
                token,
                "500"
                    | "1000"
                    | "200"
                    | "500.00"
                    | "1000.00"
                    | "50000"
                    | "100000"
                    | "50_000"
                    | "100_000"
            )
        })
}

/// Fail closed when a prompt carries scaffold ceilings or the allowlist.
pub fn validate_prompt_no_scaffold_ceilings(prompt: &str) -> Result<(), String> {
    if prompt_contains_scaffold_ceilings(prompt) {
        Err(
            "prompt must not contain risk ceilings, drawdown thresholds, or the allowlist"
                .to_owned(),
        )
    } else {
        Ok(())
    }
}

/// Build the OpenAI-compatible chat-completions request body for a snapshot.
pub fn meta_filter_request_payload(
    config: &AgentConfig,
    snapshot: &FeatureSnapshotV1,
) -> Result<serde_json::Value, String> {
    if snapshot.feature_schema_version != config.feature_schema_version {
        return Err("feature_schema_version mismatch".to_owned());
    }
    validate_prompt_no_scaffold_ceilings(META_FILTER_SYSTEM_PROMPT)?;
    let user_content = serde_json::to_string(snapshot)
        .map_err(|e| format!("snapshot serialization failed: {e}"))?;
    Ok(serde_json::json!({
        "model": config.model,
        "temperature": 0,
        "messages": [
            {"role": "system", "content": META_FILTER_SYSTEM_PROMPT},
            {"role": "user", "content": user_content}
        ]
    }))
}

struct RequestOutcome {
    usage: Option<TokenUsage>,
    reachable: bool,
    latency_ms: u64,
    result: Result<MetaFilterEvaluation, String>,
}

/// Outcome of `ballast check-agent`. Contains no credential material.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckAgentReport {
    pub disabled: bool,
    pub reachable: bool,
    pub latency_ms: u64,
    pub schema_valid: bool,
    pub action: Option<MetaFilterAction>,
    pub rationale: Option<String>,
    pub response: Option<MetaFilterResponseV1>,
    pub error: Option<String>,
}

impl CheckAgentReport {
    #[must_use]
    pub fn render(&self, base_url: &str) -> String {
        if self.disabled {
            return format!(
                "check-agent: disabled mode=off; no socket opened (base_url={base_url}); pass --probe to check the endpoint"
            );
        }
        let schema = if self.schema_valid { "pass" } else { "fail" };
        let mut out = format!(
            "check-agent: reachable={} latency_ms={} schema={}",
            self.reachable, self.latency_ms, schema
        );
        if let Some(action) = self.action {
            out.push_str(&format!(" action={}", action.as_str()));
        }
        if let Some(rationale) = &self.rationale {
            out.push_str(&format!(" rationale={rationale}"));
        }
        if let Some(error) = &self.error {
            out.push_str(&format!(" error={error}"));
        }
        out
    }
}

/// Thin generic OpenAI-compatible HTTP client (`<base_url>/chat/completions`).
pub struct OpenAiMetaFilterClient {
    config: AgentConfig,
    http: reqwest::Client,
}

impl OpenAiMetaFilterClient {
    pub fn new(config: AgentConfig) -> Result<Self, String> {
        config.validate()?;
        let http = reqwest::Client::builder()
            .timeout(Duration::from_millis(config.timeout_ms.max(200)))
            .build()
            .map_err(|e| format!("http client build failed: {e}"))?;
        Ok(Self { config, http })
    }

    pub fn config(&self) -> &AgentConfig {
        &self.config
    }

    pub async fn evaluate(
        &self,
        snapshot: &FeatureSnapshotV1,
    ) -> Result<MetaFilterResponseV1, String> {
        self.evaluate_with_usage(snapshot)
            .await
            .map(|evaluation| evaluation.response)
    }

    pub async fn evaluate_with_usage(
        &self,
        snapshot: &FeatureSnapshotV1,
    ) -> Result<MetaFilterEvaluation, String> {
        match self.config.mode {
            AgentMode::Off => Ok(disabled_approval()),
            AgentMode::Spool => {
                let doc = SignalDocumentV1::from_snapshot(snapshot);
                doc.validate()?;
                let queue = SpoolQueue::default_dir(self.config.resolved_spool_dir());
                queue.enqueue(&doc)?;
                Ok(MetaFilterEvaluation {
                    response: MetaFilterResponseV1 {
                        feature_schema_version: 1,
                        action: MetaFilterAction::Veto,
                        size_multiplier: "0".to_owned(),
                        confidence: "0".to_owned(),
                        rationale: "signal queued to spool; no synchronous decision".to_owned(),
                    },
                    usage: TokenUsage::default(),
                })
            }
            AgentMode::MetaFilter => self.request_once(snapshot).await.result,
        }
    }

    pub(crate) async fn metered_request(
        &self,
        snapshot: &FeatureSnapshotV1,
    ) -> (Option<TokenUsage>, Result<MetaFilterEvaluation, String>) {
        let outcome = self.request_once(snapshot).await;
        (outcome.usage, outcome.result)
    }

    async fn request_once(&self, snapshot: &FeatureSnapshotV1) -> RequestOutcome {
        let payload = match meta_filter_request_payload(&self.config, snapshot) {
            Ok(payload) => payload,
            Err(err) => {
                return RequestOutcome {
                    usage: None,
                    reachable: false,
                    latency_ms: 0,
                    result: Err(err),
                };
            }
        };
        let url = format!(
            "{}/chat/completions",
            self.config.base_url.trim_end_matches('/')
        );
        let mut req = self.http.post(&url).json(&payload);
        if !self.config.api_key_env.trim().is_empty() {
            if let Some(key) = resolve_model_key(self.config.api_key_env.trim()) {
                req = req.bearer_auth(key);
            }
        }

        let started = Instant::now();
        let resp = match req.send().await {
            Ok(resp) => resp,
            Err(err) => {
                return RequestOutcome {
                    usage: None,
                    reachable: false,
                    latency_ms: elapsed_ms(started),
                    result: Err(format!("agent request failed: {err}")),
                };
            }
        };
        let latency_ms = elapsed_ms(started);
        if !resp.status().is_success() {
            return RequestOutcome {
                usage: None,
                reachable: true,
                latency_ms,
                result: Err(format!("agent HTTP {}", resp.status())),
            };
        }
        let text = match bounded_text(resp, 128 * 1024).await {
            Some(text) => text,
            None => {
                return RequestOutcome {
                    usage: None,
                    reachable: true,
                    latency_ms,
                    result: Err("invalid or oversized model response".into()),
                };
            }
        };
        let body: serde_json::Value = match serde_json::from_str(&text) {
            Ok(body) => body,
            Err(err) => {
                return RequestOutcome {
                    usage: None,
                    reachable: true,
                    latency_ms,
                    result: Err(format!("invalid json: {err}")),
                };
            }
        };
        let usage = TokenUsage {
            prompt_tokens: body["usage"]["prompt_tokens"].as_u64().unwrap_or(0),
            completion_tokens: body["usage"]["completion_tokens"].as_u64().unwrap_or(0),
        };
        let Some(content) = body["choices"][0]["message"]["content"].as_str() else {
            return RequestOutcome {
                usage: Some(usage),
                reachable: true,
                latency_ms,
                result: Err("missing choices[0].message.content".to_owned()),
            };
        };
        let parsed: MetaFilterResponseV1 = match serde_json::from_str(content) {
            Ok(parsed) => parsed,
            Err(err) => {
                return RequestOutcome {
                    usage: Some(usage),
                    reachable: true,
                    latency_ms,
                    result: Err(format!("invalid MetaFilterResponseV1: {err}")),
                };
            }
        };
        if let Err(err) = parsed.validated_multiplier() {
            return RequestOutcome {
                usage: Some(usage),
                reachable: true,
                latency_ms,
                result: Err(err),
            };
        }
        RequestOutcome {
            usage: Some(usage),
            reachable: true,
            latency_ms,
            result: Ok(MetaFilterEvaluation {
                response: parsed,
                usage,
            }),
        }
    }

    /// Check endpoint reachability, latency, and response schema compliance.
    /// Never submits an order or touches the ledger. In `mode: off` no socket
    /// is opened unless `probe` is explicitly set.
    pub async fn check_agent_report(&self, probe: bool) -> CheckAgentReport {
        let should_probe = probe || self.config.mode == AgentMode::MetaFilter;
        if !should_probe {
            return CheckAgentReport {
                disabled: true,
                reachable: false,
                latency_ms: 0,
                schema_valid: false,
                action: None,
                rationale: None,
                response: None,
                error: None,
            };
        }
        let probe_snapshot = FeatureSnapshotV1 {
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
        let outcome = self.request_once(&probe_snapshot).await;
        match outcome.result {
            Ok(eval) => CheckAgentReport {
                disabled: false,
                reachable: outcome.reachable,
                latency_ms: outcome.latency_ms,
                schema_valid: true,
                action: Some(eval.response.action),
                rationale: Some(eval.response.rationale.clone()),
                response: Some(eval.response),
                error: None,
            },
            Err(err) => CheckAgentReport {
                disabled: false,
                reachable: outcome.reachable,
                latency_ms: outcome.latency_ms,
                schema_valid: false,
                action: None,
                rationale: None,
                response: None,
                error: Some(err),
            },
        }
    }

    /// Probe endpoint reachability and schema compliance.
    pub async fn check_agent(&self) -> Result<MetaFilterResponseV1, String> {
        let report = self.check_agent_report(false).await;
        if report.disabled {
            return Err("agent client disabled (mode=off)".to_owned());
        }
        report.response.ok_or_else(|| {
            report
                .error
                .unwrap_or_else(|| "check-agent failed".to_owned())
        })
    }
}

fn disabled_approval() -> MetaFilterEvaluation {
    MetaFilterEvaluation {
        response: MetaFilterResponseV1 {
            feature_schema_version: 1,
            action: MetaFilterAction::Approve,
            size_multiplier: "1".to_owned(),
            confidence: "1".to_owned(),
            rationale: "meta_filter disabled".to_owned(),
        },
        usage: TokenUsage::default(),
    }
}

fn elapsed_ms(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis())
        .unwrap_or(u64::MAX)
        .max(1)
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

    /// Build a schema-shaped signal from a meta-filter feature snapshot.
    #[must_use]
    pub fn from_snapshot(snapshot: &FeatureSnapshotV1) -> Self {
        let (base, quote) = snapshot
            .symbol
            .split_once('/')
            .map_or(("BTC", "GBP"), |(base, quote)| (base, quote));
        Self {
            signal_id: uuid::Uuid::new_v4().to_string(),
            emitted_at: snapshot.candle_close_utc.clone(),
            source: SignalSource::Api,
            venue: Venue::Paper,
            symbol: snapshot.symbol.clone(),
            base_asset: base.to_owned(),
            quote_asset: quote.to_owned(),
            side: Side::Buy,
            intent: SignalIntent::Enter,
            confidence: 0.5,
            horizon: SignalHorizon::Intraday,
            rationale: format!("meta-filter request from {}", snapshot.strategy_id),
            suggested_notional_quote: None,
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

/// Bound the actual body even when Content-Length is absent or incorrect.
pub(crate) async fn bounded_text(mut response: reqwest::Response, limit: usize) -> Option<String> {
    if !response.status().is_success()
        || response
            .content_length()
            .is_some_and(|len| len > limit as u64)
    {
        return None;
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.ok()? {
        if chunk.len() > limit - bytes.len() {
            return None;
        }
        bytes.extend_from_slice(&chunk);
    }
    String::from_utf8(bytes).ok()
}
