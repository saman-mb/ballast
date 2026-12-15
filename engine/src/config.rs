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
use std::path::Path;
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
pub struct AgentConfig {
    pub mode: AgentMode,
    pub base_url: String,
    pub model: String,
    pub api_key_env: String,
    pub spool_dir: String,
    pub feature_schema_version: u32,
    pub timeout_ms: u64,
}

impl Default for AgentConfig {
    fn default() -> Self {
        Self {
            mode: AgentMode::Off,
            base_url: "http://127.0.0.1:8080/v1".to_owned(),
            model: "ballast-qwen4-35b".to_owned(),
            api_key_env: String::new(),
            spool_dir: "agent/spool".to_owned(),
            feature_schema_version: 1,
            timeout_ms: 5000,
        }
    }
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
        RiskLimits {
            max_position_notional_gbp_pence: pos_pence,
            max_gross_exposure_gbp_pence: gross_pence,
            max_daily_drawdown_bps: parsed.max_daily_drawdown_bps,
        },
        parsed.allowlist_path,
    ))
}

/// Fail-closed loader for `config/allowlist.example.yaml`.
pub fn load_allowlist_yaml(path: &Path) -> Result<Allowlist, ConfigError> {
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
    Ok(Allowlist::new(syms))
}

/// Load per-venue fee schedules from `config/fees.example.yaml`.
pub fn load_fees_yaml(path: &Path) -> Result<BTreeMap<String, VenueFeeSchedule>, ConfigError> {
    let raw = std::fs::read_to_string(path)
        .map_err(|e| ConfigError::InvalidFile(format!("{}: {e}", path.display())))?;
    let parsed: FeesYaml = serde_yaml::from_str(&raw)
        .map_err(|e| ConfigError::InvalidFile(format!("{}: {e}", path.display())))?;
    Ok(parsed.venues)
}

/// Load per-symbol GBP-per-quote-unit rates from `config/fx.example.yaml`.
///
/// GBP-quoted pairs and symbols missing from the map convert 1:1; a zero or
/// negative rate is refused via the identity fallback inside [`GbpFxRates`].
pub fn load_gbp_fx_yaml(path: &Path) -> Result<GbpFxRates, ConfigError> {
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
        rates.set(sym, rate);
    }
    Ok(rates)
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
    let raw = std::fs::read_to_string(path)
        .map_err(|e| ConfigError::InvalidFile(format!("{}: {e}", path.display())))?;
    serde_yaml::from_str(&raw)
        .map_err(|e| ConfigError::InvalidFile(format!("{}: {e}", path.display())))
}
