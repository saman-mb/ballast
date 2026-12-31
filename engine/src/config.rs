//! Process configuration types and fail-closed YAML loaders.
//!
//! Live mode is strictly refused (`ConfigError::LiveModeDisabled`).

use crate::domain::Symbol;
use crate::drift::DriftThresholds;
use crate::fx::GbpFxRates;
use crate::paper_broker::VenueFeeSchedule;
use crate::risk::{Allowlist, RiskLimits};
use rust_decimal::prelude::ToPrimitive;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::str::FromStr;

/// Where the engine is allowed to act.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TradingMode {
    Paper,
    Live,
}

impl TradingMode {
    /// Scaffold builds always come up in paper mode.
    #[must_use]
    pub const fn scaffold_default() -> Self {
        Self::Paper
    }

    #[must_use]
    pub const fn is_paper(self) -> bool {
        matches!(self, Self::Paper)
    }
}

impl std::fmt::Display for TradingMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Paper => "paper",
            Self::Live => "live",
        })
    }
}

/// Agent / Meta-Filter operating mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum AgentMode {
    #[default]
    Off,
    MetaFilter,
    Spool,
}

/// Optional OpenAI-compatible or spool agent configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AgentConfig {
    pub mode: AgentMode,
    /// Independent paper context classifier. It never uses meta-filter credentials.
    pub local_context: bool,
    pub local_providers: Vec<crate::agent_brain::local_model::Provider>,
    pub base_url: String,
    pub model: String,
    pub api_key_env: String,
    pub spool_dir: String,
    pub feature_schema_version: u32,
    pub timeout_ms: u64,
    /// Label selected from `api_cost_table` for reporting-only API cost estimates.
    #[serde(default = "default_api_cost_label")]
    pub api_cost_label: String,
    /// Reporting-only price per token table: label -> decimal GBP text.
    #[serde(default = "default_api_cost_table")]
    pub api_cost_table: BTreeMap<String, String>,
}

fn default_api_cost_label() -> String {
    "local".to_owned()
}

fn default_api_cost_table() -> BTreeMap<String, String> {
    BTreeMap::from([("local".to_owned(), "0".to_owned())])
}

impl Default for AgentConfig {
    fn default() -> Self {
        Self {
            mode: AgentMode::Off,
            local_context: false,
            local_providers: Vec::new(),
            base_url: "http://127.0.0.1:8080/v1".to_owned(),
            model: "ballast-qwen4-35b".to_owned(),
            api_key_env: String::new(),
            spool_dir: "agent/spool".to_owned(),
            feature_schema_version: 1,
            timeout_ms: 5000,
            api_cost_label: default_api_cost_label(),
            api_cost_table: default_api_cost_table(),
        }
    }
}

impl AgentConfig {
    /// Resolve the selected label's price per token from the configured table.
    /// Local inference is an explicit zero entry; missing/invalid labels fail closed.
    pub fn api_cost_price_gbp(&self) -> Result<Decimal, String> {
        let label = self.api_cost_label.trim();
        if label.is_empty() {
            return Err("api_cost_label must be non-empty".to_owned());
        }
        let raw = self
            .api_cost_table
            .get(label)
            .ok_or_else(|| format!("api_cost_label '{label}' missing from api_cost_table"))?;
        let price =
            Decimal::from_str(raw.trim()).map_err(|e| format!("api_cost_table[{label}]: {e}"))?;
        if price < Decimal::ZERO {
            return Err(format!("api_cost_table[{label}] must be non-negative"));
        }
        Ok(price)
    }

    pub fn validate_api_cost(&self) -> Result<(), String> {
        self.api_cost_price_gbp().map(|_| ())
    }

    /// Resolve the spool directory. `BALLAST_SIGNAL_SPOOL` overrides the
    /// configured path when set; otherwise `spool_dir` applies.
    #[must_use]
    pub fn resolved_spool_dir(&self) -> PathBuf {
        if let Ok(env_dir) = std::env::var("BALLAST_SIGNAL_SPOOL") {
            let trimmed = env_dir.trim();
            if !trimmed.is_empty() {
                return PathBuf::from(trimmed);
            }
        }
        let configured = self.spool_dir.trim();
        if configured.is_empty() {
            PathBuf::from("agent/spool")
        } else {
            PathBuf::from(configured)
        }
    }

    /// Fail-closed checks for the generic OpenAI-compatible endpoint settings.
    /// Credentials are referenced by env/keychain label only; literal secret
    /// values are refused.
    pub fn validate(&self) -> Result<(), String> {
        self.validate_api_cost()?;
        if self.local_providers.len() > 4 || (self.local_context && self.local_providers.is_empty())
        {
            return Err("local context requires one to four providers".into());
        }
        for provider in &self.local_providers {
            provider.validate()?;
        }
        if self.feature_schema_version != 1 {
            return Err("feature_schema_version must be 1".to_owned());
        }
        let key_ref = self.api_key_env.trim();
        if looks_like_credential(key_ref) {
            return Err(
                "api_key_env must be an environment variable name or Keychain label".to_owned(),
            );
        }
        let base_url = self.base_url.trim();
        if self.mode == AgentMode::MetaFilter && base_url.is_empty() {
            return Err("base_url must be set for meta_filter mode".to_owned());
        }
        if !base_url.is_empty() {
            if !(base_url.starts_with("http://") || base_url.starts_with("https://")) {
                return Err("base_url must start with http:// or https://".to_owned());
            }
            let authority = base_url
                .split_once("://")
                .map(|(_, rest)| rest.split('/').next().unwrap_or(""))
                .unwrap_or("");
            if authority.contains('@') {
                return Err("base_url must not embed credentials".to_owned());
            }
        }
        if self.mode == AgentMode::MetaFilter && self.model.trim().is_empty() {
            return Err("model must be set for meta_filter mode".to_owned());
        }
        Ok(())
    }
}

fn looks_like_credential(value: &str) -> bool {
    if value.is_empty() {
        return false;
    }
    let prefixes = ["sk-", "gsk_", "xai-", "AIza", "Bearer "];
    prefixes.iter().any(|p| value.starts_with(p))
        || value.len() > 128
        || value.chars().any(char::is_whitespace)
        || value.contains('=')
}

/// In-memory view of engine configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EngineConfig {
    pub mode: TradingMode,
}

impl EngineConfig {
    #[must_use]
    pub const fn scaffold_default() -> Self {
        Self {
            mode: TradingMode::Paper,
        }
    }
}

/// Configuration failures.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigError {
    /// `load_from_env_file` is a stub and does not read the path.
    NotImplemented,
    /// Live trading cannot be selected in Phase 1.
    LiveModeDisabled,
    /// Missing, unreadable, or malformed config file.
    InvalidFile(String),
    /// Configured risk ceilings are looser than the reviewed defaults.
    LoosenedLimits(String),
}

impl std::fmt::Display for ConfigError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotImplemented => f.write_str("config file loading is not implemented"),
            Self::LiveModeDisabled => f.write_str("live mode is disabled in this scaffold"),
            Self::InvalidFile(msg) => write!(f, "invalid config file: {msg}"),
            Self::LoosenedLimits(msg) => write!(f, "risk limits loosened beyond cap: {msg}"),
        }
    }
}

impl std::error::Error for ConfigError {}

pub fn enforce_scaffold_mode(mode: TradingMode) -> Result<(), ConfigError> {
    match mode {
        TradingMode::Paper => Ok(()),
        TradingMode::Live => Err(ConfigError::LiveModeDisabled),
    }
}

/// Placeholder loader. Ignores `path` so a missing file cannot change mode.
pub fn load_from_env_file(_path: &Path) -> Result<EngineConfig, ConfigError> {
    Err(ConfigError::NotImplemented)
}

#[derive(Debug, Deserialize)]
struct RiskYaml {
    mode: TradingMode,
    max_position_notional_gbp: String,
    max_gross_exposure_gbp: String,
    max_daily_drawdown_bps: i64,
    kill_switch_engaged_on_start: bool,
    allowlist_path: String,
}

#[derive(Debug, Deserialize)]
struct AllowlistYaml {
    venues: BTreeMap<String, VenuePairsYaml>,
}

#[derive(Debug, Deserialize)]
struct VenuePairsYaml {
    pairs: Vec<PairYaml>,
}

#[derive(Debug, Deserialize)]
struct PairYaml {
    symbol: String,
}

#[derive(Debug, Deserialize)]
struct FeesYaml {
    venues: BTreeMap<String, VenueFeeSchedule>,
}

#[derive(Debug, Deserialize)]
struct GbpFxYaml {
    gbp_fx: BTreeMap<String, String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CanaryYaml {
    max_position_notional_gbp: String,
    max_gross_exposure_gbp: String,
    max_daily_drawdown_bps: i64,
    drift_max_price_divergence_bps: String,
    drift_max_fee_divergence_bps: String,
    drift_max_latency_divergence_ms: i64,
    drift_sustained_window: u32,
    drift_min_pairs_for_go: usize,
}

/// Reviewed micro-capital canary profile and drift thresholds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CanaryConfig {
    pub limits: RiskLimits,
    pub drift: DriftThresholds,
}

/// Fail-closed loader for `config/risk.example.yaml`.
pub fn load_risk_limits_yaml(path: &Path) -> Result<(RiskLimits, String), ConfigError> {
    load_risk_limits_yaml_with_digest(path).map(|(parsed, _)| parsed)
}

pub(crate) fn load_risk_limits_yaml_with_digest(
    path: &Path,
) -> Result<((RiskLimits, String), String), ConfigError> {
    let raw = std::fs::read_to_string(path)
        .map_err(|e| ConfigError::InvalidFile(format!("{}: {e}", path.display())))?;
    let parsed: RiskYaml = serde_yaml::from_str(&raw)
        .map_err(|e| ConfigError::InvalidFile(format!("{}: {e}", path.display())))?;

    enforce_scaffold_mode(parsed.mode)?;
    if !parsed.kill_switch_engaged_on_start {
        return Err(ConfigError::LoosenedLimits(
            "kill_switch_engaged_on_start must be true".to_owned(),
        ));
    }

    let pos_gbp = Decimal::from_str(&parsed.max_position_notional_gbp)
        .map_err(|e| ConfigError::InvalidFile(format!("max_position_notional_gbp: {e}")))?;
    let gross_gbp = Decimal::from_str(&parsed.max_gross_exposure_gbp)
        .map_err(|e| ConfigError::InvalidFile(format!("max_gross_exposure_gbp: {e}")))?;

    let pos_scaled = pos_gbp * Decimal::new(100, 0);
    let gross_scaled = gross_gbp * Decimal::new(100, 0);
    if !pos_scaled.fract().is_zero() || !gross_scaled.fract().is_zero() {
        return Err(ConfigError::InvalidFile(
            "GBP ceilings must be whole pence".to_owned(),
        ));
    }
    let pos_pence = pos_scaled
        .to_i64()
        .ok_or_else(|| ConfigError::InvalidFile("invalid position pence".to_owned()))?;
    let gross_pence = gross_scaled
        .to_i64()
        .ok_or_else(|| ConfigError::InvalidFile("invalid gross pence".to_owned()))?;

    let defaults = RiskLimits::scaffold_defaults();
    if pos_pence > defaults.max_position_notional_gbp_pence
        || gross_pence > defaults.max_gross_exposure_gbp_pence
        || parsed.max_daily_drawdown_bps > defaults.max_daily_drawdown_bps
    {
        return Err(ConfigError::LoosenedLimits(
            "configured ceilings exceed reviewed scaffold_defaults".to_owned(),
        ));
    }

    Ok((
        (
            RiskLimits {
                max_position_notional_gbp_pence: pos_pence,
                max_gross_exposure_gbp_pence: gross_pence,
                max_daily_drawdown_bps: parsed.max_daily_drawdown_bps,
            },
            parsed.allowlist_path,
        ),
        yaml_digest(&raw),
    ))
}

/// Fail-closed loader for `config/allowlist.example.yaml`.
pub fn load_allowlist_yaml(path: &Path) -> Result<Allowlist, ConfigError> {
    load_allowlist_yaml_with_digest(path).map(|(parsed, _)| parsed)
}

pub(crate) fn load_allowlist_yaml_with_digest(
    path: &Path,
) -> Result<(Allowlist, String), ConfigError> {
    let raw = std::fs::read_to_string(path)
        .map_err(|e| ConfigError::InvalidFile(format!("{}: {e}", path.display())))?;
    let parsed: AllowlistYaml = serde_yaml::from_str(&raw)
        .map_err(|e| ConfigError::InvalidFile(format!("{}: {e}", path.display())))?;

    let defaults = Allowlist::example_liquid_crypto();
    let mut syms = Vec::new();
    for venue in parsed.venues.values() {
        for pair in &venue.pairs {
            if !defaults.contains(&pair.symbol) {
                return Err(ConfigError::LoosenedLimits(format!(
                    "symbol {} is outside reviewed allowlist",
                    pair.symbol
                )));
            }
            syms.push(pair.symbol.clone());
        }
    }
    if syms.is_empty() {
        return Err(ConfigError::InvalidFile("empty allowlist".to_owned()));
    }
    Ok((Allowlist::new(syms), yaml_digest(&raw)))
}

/// Load per-venue fee schedules from `config/fees.example.yaml`.
pub fn load_fees_yaml(path: &Path) -> Result<BTreeMap<String, VenueFeeSchedule>, ConfigError> {
    load_fees_yaml_with_digest(path).map(|(parsed, _)| parsed)
}

pub(crate) fn load_fees_yaml_with_digest(
    path: &Path,
) -> Result<(BTreeMap<String, VenueFeeSchedule>, String), ConfigError> {
    let raw = std::fs::read_to_string(path)
        .map_err(|e| ConfigError::InvalidFile(format!("{}: {e}", path.display())))?;
    let parsed: FeesYaml = serde_yaml::from_str(&raw)
        .map_err(|e| ConfigError::InvalidFile(format!("{}: {e}", path.display())))?;
    Ok((parsed.venues, yaml_digest(&raw)))
}

/// Load per-symbol GBP-per-quote-unit rates from `config/fx.example.yaml`.
///
/// Missing non-GBP conversions remain unavailable to callers.
pub fn load_gbp_fx_yaml(path: &Path) -> Result<GbpFxRates, ConfigError> {
    load_gbp_fx_yaml_with_digest(path).map(|(parsed, _)| parsed)
}

pub(crate) fn load_gbp_fx_yaml_with_digest(
    path: &Path,
) -> Result<(GbpFxRates, String), ConfigError> {
    let raw = std::fs::read_to_string(path)
        .map_err(|e| ConfigError::InvalidFile(format!("{}: {e}", path.display())))?;
    let parsed: GbpFxYaml = serde_yaml::from_str(&raw)
        .map_err(|e| ConfigError::InvalidFile(format!("{}: {e}", path.display())))?;
    let mut rates = GbpFxRates::new();
    for (symbol, rate_str) in parsed.gbp_fx {
        let sym = Symbol::parse(&symbol).map_err(|_| {
            ConfigError::InvalidFile(format!("invalid symbol in gbp_fx map: {symbol}"))
        })?;
        let rate = Decimal::from_str(&rate_str)
            .map_err(|e| ConfigError::InvalidFile(format!("gbp_fx[{symbol}]: {e}")))?;
        if rate <= Decimal::ZERO || (sym.quote() == "GBP" && rate != Decimal::ONE) {
            return Err(ConfigError::InvalidFile(format!(
                "invalid gbp_fx rate for {symbol}"
            )));
        }
        rates.set(sym, rate);
    }
    Ok((rates, yaml_digest(&raw)))
}

/// Fail-closed loader for `config/canary.example.yaml`.
///
/// Canary ceilings must stay at or below `RiskLimits::canary_defaults` (which
/// are themselves strictly tighter than the paper scaffold defaults), and
/// drift thresholds must not be looser than `DriftThresholds::reviewed_defaults`.
/// Tighter values are accepted; any loosening or unknown field is refused.
pub fn load_canary_config_yaml(path: &Path) -> Result<CanaryConfig, ConfigError> {
    let raw = std::fs::read_to_string(path)
        .map_err(|e| ConfigError::InvalidFile(format!("{}: {e}", path.display())))?;
    let parsed: CanaryYaml = serde_yaml::from_str(&raw)
        .map_err(|e| ConfigError::InvalidFile(format!("{}: {e}", path.display())))?;

    let parse_pence = |label: &str, value: &str| -> Result<i64, ConfigError> {
        let gbp = Decimal::from_str(value)
            .map_err(|e| ConfigError::InvalidFile(format!("{label}: {e}")))?;
        if gbp <= Decimal::ZERO {
            return Err(ConfigError::InvalidFile(format!(
                "{label} must be positive"
            )));
        }
        let scaled = gbp * Decimal::new(100, 0);
        if !scaled.fract().is_zero() {
            return Err(ConfigError::InvalidFile(format!(
                "{label} must be whole pence"
            )));
        }
        scaled
            .to_i64()
            .ok_or_else(|| ConfigError::InvalidFile(format!("invalid pence for {label}")))
    };
    let parse_bps = |label: &str, value: &str| -> Result<Decimal, ConfigError> {
        let bps = Decimal::from_str(value)
            .map_err(|e| ConfigError::InvalidFile(format!("{label}: {e}")))?;
        if bps <= Decimal::ZERO {
            return Err(ConfigError::InvalidFile(format!(
                "{label} must be positive"
            )));
        }
        Ok(bps)
    };

    let pos_pence = parse_pence(
        "max_position_notional_gbp",
        &parsed.max_position_notional_gbp,
    )?;
    let gross_pence = parse_pence("max_gross_exposure_gbp", &parsed.max_gross_exposure_gbp)?;
    if parsed.max_daily_drawdown_bps <= 0 {
        return Err(ConfigError::InvalidFile(
            "max_daily_drawdown_bps must be positive".to_owned(),
        ));
    }
    let price_bps = parse_bps(
        "drift_max_price_divergence_bps",
        &parsed.drift_max_price_divergence_bps,
    )?;
    let fee_bps = parse_bps(
        "drift_max_fee_divergence_bps",
        &parsed.drift_max_fee_divergence_bps,
    )?;
    if parsed.drift_max_latency_divergence_ms <= 0 {
        return Err(ConfigError::InvalidFile(
            "drift_max_latency_divergence_ms must be positive".to_owned(),
        ));
    }
    if parsed.drift_sustained_window == 0 {
        return Err(ConfigError::InvalidFile(
            "drift_sustained_window must be positive".to_owned(),
        ));
    }
    if parsed.drift_min_pairs_for_go == 0 {
        return Err(ConfigError::InvalidFile(
            "drift_min_pairs_for_go must be positive".to_owned(),
        ));
    }

    let canary_defaults = RiskLimits::canary_defaults();
    if pos_pence > canary_defaults.max_position_notional_gbp_pence
        || gross_pence > canary_defaults.max_gross_exposure_gbp_pence
        || parsed.max_daily_drawdown_bps > canary_defaults.max_daily_drawdown_bps
    {
        return Err(ConfigError::LoosenedLimits(
            "configured canary ceilings exceed canary_defaults".to_owned(),
        ));
    }
    let drift_defaults = DriftThresholds::reviewed_defaults();
    if price_bps > drift_defaults.max_price_divergence_bps
        || fee_bps > drift_defaults.max_fee_divergence_bps
        || parsed.drift_max_latency_divergence_ms > drift_defaults.max_latency_divergence_ms
        || parsed.drift_sustained_window > drift_defaults.sustained_window
        || parsed.drift_min_pairs_for_go < drift_defaults.min_pairs_for_go
    {
        return Err(ConfigError::LoosenedLimits(
            "configured drift thresholds exceed reviewed_defaults".to_owned(),
        ));
    }

    Ok(CanaryConfig {
        limits: RiskLimits {
            max_position_notional_gbp_pence: pos_pence,
            max_gross_exposure_gbp_pence: gross_pence,
            max_daily_drawdown_bps: parsed.max_daily_drawdown_bps,
        },
        drift: DriftThresholds {
            max_price_divergence_bps: price_bps,
            max_fee_divergence_bps: fee_bps,
            max_latency_divergence_ms: parsed.drift_max_latency_divergence_ms,
            sustained_window: parsed.drift_sustained_window,
            min_pairs_for_go: parsed.drift_min_pairs_for_go,
        },
    })
}

/// Load `config/agent.example.yaml`.
pub fn load_agent_config_yaml(path: &Path) -> Result<AgentConfig, ConfigError> {
    load_agent_config_yaml_with_digest(path).map(|(parsed, _)| parsed)
}

pub(crate) fn load_agent_config_yaml_with_digest(
    path: &Path,
) -> Result<(AgentConfig, String), ConfigError> {
    let raw = std::fs::read_to_string(path)
        .map_err(|e| ConfigError::InvalidFile(format!("{}: {e}", path.display())))?;
    Ok((
        parse_agent_config_yaml(&raw).map_err(ConfigError::InvalidFile)?,
        yaml_digest(&raw),
    ))
}

// Inspect only top-level YAML keys. The legacy library still accepts JSON providers.
struct AgentKeys;

impl<'de> serde::de::Visitor<'de> for AgentKeys {
    type Value = Option<String>;

    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("an agent configuration mapping")
    }

    fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        let mut obsolete = None;
        while let Some(key) = map.next_key::<String>()? {
            if obsolete.is_none() && matches!(key.as_str(), "local_context" | "local_providers") {
                obsolete = Some(key);
            }
            map.next_value::<serde::de::IgnoredAny>()?;
        }
        Ok(obsolete)
    }
}

fn parse_agent_config_yaml(raw: &str) -> Result<AgentConfig, String> {
    use serde::Deserializer;
    let obsolete = serde_yaml::Deserializer::from_str(raw)
        .deserialize_map(AgentKeys)
        .map_err(|_| "invalid agent YAML")?;
    if let Some(key) = obsolete {
        return Err(format!("obsolete agent setting: {key}"));
    }
    // Decode the original input so duplicate and unknown fields still fail.
    let cfg: AgentConfig = serde_yaml::from_str(raw).map_err(|e| e.to_string())?;
    cfg.validate()?;
    Ok(cfg)
}

// The run manifest must identify the bytes actually parsed, even if the
// operator replaces a config file while the daemon is starting.
fn yaml_digest(raw: &str) -> String {
    use sha2::{Digest, Sha256};
    format!("{:x}", Sha256::digest(raw.as_bytes()))
}

#[cfg(test)]
mod local_disconnect {
    use super::*;

    fn rejects_key(key: &str, values: &[&str]) {
        for value in values {
            let raw = format!("mode: off\n{key}: {value}\n");
            let err = parse_agent_config_yaml(&raw).expect_err("obsolete key accepted");
            assert_eq!(err, format!("obsolete agent setting: {key}"));
        }
    }

    #[test]
    fn local_context_is_rejected_by_presence() {
        rejects_key(
            "local_context",
            &["false", "true", "", "null", "''", "private_marker"],
        );
    }

    #[test]
    fn local_providers_is_rejected_by_presence() {
        rejects_key(
            "local_providers",
            &["[]", "false", "", "null", "{}", "[{kind: private_marker}]"],
        );
    }

    #[test]
    fn obsolete_keys_precede_typed_errors_without_echoing_values() {
        let raw = "mode: invalid_marker\n'local_context': private_marker\nlocal_providers: []";
        assert_eq!(
            parse_agent_config_yaml(raw).unwrap_err(),
            "obsolete agent setting: local_context"
        );
    }

    #[test]
    fn strict_mapping_and_off_spool_defaults_survive() {
        let defaults = AgentConfig::default();
        assert_eq!(defaults.mode, AgentMode::Off);
        assert_eq!(parse_agent_config_yaml("{}").unwrap(), defaults);
        assert_eq!(parse_agent_config_yaml("mode: off").unwrap(), defaults);
        assert_eq!(
            parse_agent_config_yaml("mode: spool").unwrap(),
            AgentConfig {
                mode: AgentMode::Spool,
                ..defaults
            }
        );
        let spool = parse_agent_config_yaml("mode: spool\nspool_dir: synthetic").unwrap();
        assert_eq!(spool.spool_dir, "synthetic");
        for bad in [
            "unrecognized: false",
            "mode: off\nmode: spool",
            "mode: invalid",
        ] {
            assert!(parse_agent_config_yaml(bad).is_err());
        }
    }

    #[test]
    fn library_json_retains_legacy_fields() {
        let cfg: AgentConfig = serde_json::from_value(serde_json::json!({
            "local_context": true,
            "local_providers": [{"kind": "omlx", "base_url": "http://127.0.0.1:8000/v1"}]
        }))
        .unwrap();
        assert!(cfg.local_context);
        assert_eq!(cfg.local_providers.len(), 1);
    }
}
