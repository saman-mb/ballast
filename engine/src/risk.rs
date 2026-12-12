//! Hard-coded risk guardrails.
//!
//! Amounts are integer pence so the checks do not use binary floating point.
//! A drawdown at the cap is a breach. Position and gross exposure are allowed
//! when they land exactly on the cap.

use std::collections::BTreeSet;

/// Canonical liquid pairs used until an allowlist file loader exists.
pub const EXAMPLE_LIQUID_CRYPTO: &[&str] = &["BTC/USD", "ETH/USD", "BTC/GBP", "ETH/GBP", "SOL/USD"];

/// Ceilings enforced by [`assess`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RiskLimits {
    pub max_position_notional_gbp_pence: i64,
    pub max_gross_exposure_gbp_pence: i64,
    pub max_daily_drawdown_bps: i64,
}

impl RiskLimits {
    /// £500 position, £1,000 gross exposure, 2% daily drawdown.
    #[must_use]
    pub const fn scaffold_defaults() -> Self {
        Self {
            max_position_notional_gbp_pence: 50_000,
            max_gross_exposure_gbp_pence: 100_000,
            max_daily_drawdown_bps: 200,
        }
    }
}

/// Point-in-time figures for one prospective order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExposureSnapshot {
    pub order_notional_gbp_pence: i64,
    pub open_gross_exposure_gbp_pence: i64,
    pub day_drawdown_bps: i64,
}

/// Why a snapshot was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RiskReject {
    NonPositiveNotional,
    InvalidSnapshot,
    PositionTooLarge,
    ExposureTooLarge,
    DailyDrawdown,
    ArithmeticOverflow,
}

impl std::fmt::Display for RiskReject {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::NonPositiveNotional => "order notional must be positive",
            Self::InvalidSnapshot => "exposure snapshot is invalid",
            Self::PositionTooLarge => "order notional exceeds the position cap",
            Self::ExposureTooLarge => "order would exceed the gross exposure cap",
            Self::DailyDrawdown => "daily drawdown is at or beyond the kill threshold",
            Self::ArithmeticOverflow => "exposure addition overflowed",
        })
    }
}

impl std::error::Error for RiskReject {}

/// Compare one snapshot with the hard-coded ceilings. No I/O.
pub fn assess(limits: &RiskLimits, snapshot: ExposureSnapshot) -> Result<(), RiskReject> {
    if snapshot.order_notional_gbp_pence <= 0 {
        return Err(RiskReject::NonPositiveNotional);
    }
    if snapshot.open_gross_exposure_gbp_pence < 0 || snapshot.day_drawdown_bps < 0 {
        return Err(RiskReject::InvalidSnapshot);
    }
    if snapshot.order_notional_gbp_pence > limits.max_position_notional_gbp_pence {
        return Err(RiskReject::PositionTooLarge);
    }

    let next_exposure = snapshot
        .open_gross_exposure_gbp_pence
        .checked_add(snapshot.order_notional_gbp_pence)
        .ok_or(RiskReject::ArithmeticOverflow)?;
    if next_exposure > limits.max_gross_exposure_gbp_pence {
        return Err(RiskReject::ExposureTooLarge);
    }
    if snapshot.day_drawdown_bps >= limits.max_daily_drawdown_bps {
        return Err(RiskReject::DailyDrawdown);
    }

    Ok(())
}

/// Exact-match symbol allowlist. Matching is case-sensitive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Allowlist {
    symbols: BTreeSet<String>,
}

impl Allowlist {
    pub fn new<I, S>(symbols: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self {
            symbols: symbols.into_iter().map(Into::into).collect(),
        }
    }

    #[must_use]
    pub fn example_liquid_crypto() -> Self {
        Self::new(EXAMPLE_LIQUID_CRYPTO.iter().copied())
    }

    #[must_use]
    pub fn contains(&self, symbol: &str) -> bool {
        self.symbols.contains(symbol)
    }
}
