//! Per-symbol market regime labels shown by the operator shell.

/// Regime state produced by the engine's regime router.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum RegimeState {
    Trend,
    Range,
    Chaos,
    Illiquid,
    Stale,
}

impl RegimeState {
    /// Parse the engine's snake_case regime name.
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "trend" => Ok(Self::Trend),
            "range" => Ok(Self::Range),
            "chaos" => Ok(Self::Chaos),
            "illiquid" => Ok(Self::Illiquid),
            "stale" => Ok(Self::Stale),
            other => Err(format!("unknown market regime {other:?}")),
        }
    }

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Trend => "Trend",
            Self::Range => "Range",
            Self::Chaos => "Chaos",
            Self::Illiquid => "Illiquid",
            Self::Stale => "Stale",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_all_regime_states_case_insensitively() {
        assert_eq!(RegimeState::parse("trend").unwrap(), RegimeState::Trend);
        assert_eq!(RegimeState::parse("Range").unwrap(), RegimeState::Range);
        assert_eq!(RegimeState::parse("  CHAOS ").unwrap(), RegimeState::Chaos);
        assert_eq!(
            RegimeState::parse("illiquid").unwrap(),
            RegimeState::Illiquid
        );
        assert_eq!(RegimeState::parse("stale").unwrap(), RegimeState::Stale);
        assert!(RegimeState::parse("bogus").is_err());
        assert!(RegimeState::parse("").is_err());
    }

    #[test]
    fn labels_match_operator_copy() {
        assert_eq!(RegimeState::Trend.label(), "Trend");
        assert_eq!(RegimeState::Range.label(), "Range");
        assert_eq!(RegimeState::Chaos.label(), "Chaos");
        assert_eq!(RegimeState::Illiquid.label(), "Illiquid");
        assert_eq!(RegimeState::Stale.label(), "Stale");
    }
}
