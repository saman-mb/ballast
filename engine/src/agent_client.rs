//! Thin generic OpenAI-compatible meta-filter client, prompt guard, and
//! durable bounded signal spool queue.
//!
//! Strictly enforces `feature_schema_version == 1`. Can only approve, scale
//! down (`0.0 <= multiplier <= 1.0`), or veto. Never holds broker credentials
//! and never bypasses Rust risk ceilings, cost gate, or kill switch.

use crate::config::{AgentConfig, AgentMode};
use crate::regime::Regime;
use crate::signal::{Side, Venue};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

pub use crate::signal_spool::{
    read_spool_signals, SignalDocumentV1, SignalHorizon, SignalIntent, SignalSource, SpoolQueue,
    SpoolRecoveryReport, DEFAULT_SPOOL_MAX_ENTRIES,
};

/// Instruction sent to the generic OpenAI-compatible endpoint. Contains no
/// numeric risk ceilings, drawdown thresholds, or allowlist entries.
pub const META_FILTER_SYSTEM_PROMPT: &str = "You are a trade entry meta-filter. Return MetaFilterResponseV1 JSON only. Approve, scale down, or veto the proposed entry. Never increase the entry size above the proposed quantity.";

pub use crate::feature::FeatureSnapshotV1;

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

impl SignalDocumentV1 {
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
