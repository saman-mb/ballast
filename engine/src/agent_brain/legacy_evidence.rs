//! Historical context evidence data retained for serialization and readback.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Omlx,
    LlamaCpp,
    LmStudio,
    Openai,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContextFeatures {
    pub trend: usize,
    pub range: usize,
    pub disrupted: usize,
    pub bullish: usize,
    pub bearish: usize,
    pub fear_greed: Option<u8>,
    pub macro_window: bool,
}

impl ContextFeatures {
    /// A generated label cannot override disruption, missing or conflicting evidence.
    pub fn permits(&self, action: Action) -> bool {
        action != Action::Constructive
            || (!self.macro_window
                && self.disrupted == 0
                && self.trend > self.range
                && self.bullish > self.bearish
                && self
                    .fear_greed
                    .is_some_and(|score| (56..=100).contains(&score)))
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    #[default]
    Neutral,
    Defensive,
    Constructive,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelStatus {
    pub mode: String,
    pub model: Option<String>,
    pub provider: Option<Kind>,
    pub action: Action,
    pub latency_ms: Option<u64>,
    pub error: Option<String>,
    pub observed_at_utc: Option<DateTime<Utc>>,
    pub completed_at_utc: Option<DateTime<Utc>>,
    pub expires_at_utc: Option<DateTime<Utc>>,
}
