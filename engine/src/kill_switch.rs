//! Manual kill switch.
//!
//! The scaffold starts engaged. Clearing it only affects in-memory validation.
//! It does not enable order routing.

/// Halt switch for signal acceptance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KillSwitch {
    engaged: bool,
    reason: String,
}

/// Rejected kill-switch transitions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KillSwitchError {
    EmptyReason,
}

impl std::fmt::Display for KillSwitchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::EmptyReason => f.write_str("kill switch reason must not be empty"),
        }
    }
}

impl std::error::Error for KillSwitchError {}

impl KillSwitch {
    /// Process default: engaged, with a fixed operator-visible reason.
    #[must_use]
    pub fn engaged_by_default() -> Self {
        Self {
            engaged: true,
            reason: "scaffold default: trading disabled until an operator clears the kill switch"
                .to_owned(),
        }
    }

    /// Engage the switch. The reason is stored trimmed.
    pub fn engage(reason: impl Into<String>) -> Result<Self, KillSwitchError> {
        Ok(Self {
            engaged: true,
            reason: require_reason(reason)?,
        })
    }

    /// Clear the switch for in-memory paper validation. Order routing stays off.
    pub fn clear(reason: impl Into<String>) -> Result<Self, KillSwitchError> {
        Ok(Self {
            engaged: false,
            reason: require_reason(reason)?,
        })
    }

    #[must_use]
    pub const fn is_engaged(&self) -> bool {
        self.engaged
    }

    #[must_use]
    pub fn reason(&self) -> &str {
        &self.reason
    }
}

fn require_reason(reason: impl Into<String>) -> Result<String, KillSwitchError> {
    let reason = reason.into();
    let trimmed = reason.trim();
    if trimmed.is_empty() {
        Err(KillSwitchError::EmptyReason)
    } else {
        Ok(trimmed.to_owned())
    }
}
