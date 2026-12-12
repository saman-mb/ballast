//! Process configuration types.
//!
//! File and environment loading is not implemented. Callers cannot accidentally
//! turn on live mode through this module.

use std::path::Path;

/// Where the engine is allowed to act.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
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

/// Configuration failures for the scaffold.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigError {
    /// `load_from_env_file` is a stub and does not read the path.
    NotImplemented,
    /// Live trading cannot be selected in this scaffold.
    LiveModeDisabled,
}

impl std::fmt::Display for ConfigError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::NotImplemented => "config file loading is not implemented",
            Self::LiveModeDisabled => "live mode is disabled in this scaffold",
        })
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
