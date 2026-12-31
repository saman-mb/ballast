//! Deterministic execution and risk skeleton.
//!
//! This crate does not place live orders or open private exchange sockets.
//! Live credentials are read only inside the engine's fail-closed preflight
//! boundary; live order routing stays disabled until a reviewed change.

#![forbid(unsafe_code)]

pub mod adapter;
pub mod advice_coverage;
pub mod advice_shadow;
pub mod agent_brain;
pub mod agent_client;
pub mod audit;
pub mod backtest;
pub mod broker;
pub mod canary;
pub mod config;
pub mod dataset;
pub mod domain;
pub mod drift;
pub mod feature;
pub mod fx;
pub mod hermes_advice;
pub mod indicators;
pub mod kill_switch;
pub mod ledger;
pub mod live;
pub mod observability;
pub mod paper_broker;
pub mod regime;
pub mod report;
pub mod risk;
pub mod runtime;
mod session;
pub mod signal;
pub mod signal_spool;
pub mod strategy;
pub mod transport;

pub use adapter::{AdapterError, AdapterRegistry, Capabilities, MarketDataAdapter, QuotePolicy};
pub use audit::{AuditEvent, FillEconomics, MemoryAuditLog};
pub use broker::{
    Broker, BrokerError, CancelAck, OpenOrder, OrderAck, OrderRequest, OrderStatus, OrderType,
    PaperBroker, TimeInForce,
};
pub use config::{load_from_env_file, ConfigError, EngineConfig, TradingMode};
pub use domain::{BookLevel, CandleInterval, FeedStatus, InstrumentMeta, MarketEvent, Symbol};
pub use fx::GbpFxRates;
pub use kill_switch::{KillSwitch, KillSwitchError};
pub use ledger::{LedgerError, PaperLedger, RecoveredState};
pub use live::{
    CredentialLabels, LiveAuthorization, LiveVenue, PreflightFailure, PreflightReport,
    SecretSource, SecretString, VenueCredentials,
};
pub use paper_broker::{CancelledOrder, PaperFill, PaperFillBroker, VenueFeeSchedule};
pub use risk::{assess, Allowlist, ExposureSnapshot, RiskLimits, RiskReject};
pub use signal::{validate_exit_signal, validate_signal, Side, Signal, SignalReject, Venue};

/// Safe process snapshot for the scaffold binary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScaffoldReport {
    pub mode: TradingMode,
    pub kill_switch_engaged: bool,
    pub broker_name: &'static str,
    pub submission_implemented: bool,
}

impl std::fmt::Display for ScaffoldReport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "ballast-engine scaffold: mode={} kill_switch_engaged={} broker={} submission_implemented={}",
            self.mode, self.kill_switch_engaged, self.broker_name, self.submission_implemented
        )
    }
}

/// Report the hard-coded safe defaults. Does not read config files or submit orders.
#[must_use]
pub fn run_scaffold() -> ScaffoldReport {
    let mode = TradingMode::scaffold_default();
    let kill_switch = KillSwitch::engaged_by_default();
    let broker = PaperBroker::default();

    ScaffoldReport {
        mode,
        kill_switch_engaged: kill_switch.is_engaged(),
        broker_name: broker.name(),
        submission_implemented: true,
    }
}

/// Reject live mode until a reviewed phase enables it.
pub fn enforce_scaffold_mode(mode: TradingMode) -> Result<(), ConfigError> {
    config::enforce_scaffold_mode(mode)
}
