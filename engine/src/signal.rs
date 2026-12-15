//! Structural validation for agent signals.
//!
//! The Rust type is the decision subset. Free-text rationale from the wire
//! format is intentionally absent so it cannot influence a guardrail.
//! The full document shape lives in `schemas/signal.schema.json`.

use crate::kill_switch::KillSwitch;
use crate::risk::Allowlist;

use serde::{Deserialize, Serialize};

/// Buy or sell. The scaffold does not size either side.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Side {
    Buy,
    Sell,
}

/// Venue named on a signal. Only [`Venue::Paper`] passes validation here.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Venue {
    Paper,
    Kraken,
    CoinbaseAdvanced,
    Binance,
}

/// Decision fields copied from a signal document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Signal {
    pub signal_id: String,
    pub symbol: String,
    pub side: Side,
    pub venue: Venue,
}

/// Why a signal was refused before any broker call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignalReject {
    KillSwitchEngaged,
    InvalidSymbol,
    VenueNotPaper,
    SymbolNotAllowlisted,
}

impl std::fmt::Display for SignalReject {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::KillSwitchEngaged => "kill switch is engaged",
            Self::InvalidSymbol => "symbol is empty or contains whitespace",
            Self::VenueNotPaper => "scaffold accepts paper venue signals only",
            Self::SymbolNotAllowlisted => "symbol is not on the allowlist",
        })
    }
}

impl std::error::Error for SignalReject {}

/// Validate a signal against the kill switch, paper venue, and allowlist.
///
/// New entries are blocked while the kill switch is engaged. Risk-reducing
/// exits use [`validate_exit_signal`] instead: an engaged switch never traps
/// an open position behind it. This function does not submit an order.
pub fn validate_signal(
    signal: &Signal,
    allowlist: &Allowlist,
    kill_switch: &KillSwitch,
) -> Result<(), SignalReject> {
    if kill_switch.is_engaged() {
        return Err(SignalReject::KillSwitchEngaged);
    }
    validate_exit_signal(signal, allowlist)
}

/// Validate a risk-reducing exit (sell) signal. The kill switch is exempt —
/// an engaged switch must not block risk-reducing exits — but the paper-venue
/// and allowlist checks still apply.
pub fn validate_exit_signal(signal: &Signal, allowlist: &Allowlist) -> Result<(), SignalReject> {
    if !is_canonical_symbol(&signal.symbol) {
        return Err(SignalReject::InvalidSymbol);
    }
    if signal.venue != Venue::Paper {
        return Err(SignalReject::VenueNotPaper);
    }
    if !allowlist.contains(&signal.symbol) {
        return Err(SignalReject::SymbolNotAllowlisted);
    }
    Ok(())
}

fn is_canonical_symbol(symbol: &str) -> bool {
    crate::domain::Symbol::parse(symbol).is_ok()
}
