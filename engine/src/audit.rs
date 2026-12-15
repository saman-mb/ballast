//! In-memory audit events.
//!
//! SQLite persistence is described in `db/schema.sql` and is not opened here.
//! Fill events carry the GBP fields a later UK CGT export needs.

use serde::{Deserialize, Serialize};

/// Sterling valuation captured with a fill.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FillEconomics {
    pub filled_at_utc: String,
    pub base_asset: String,
    pub quote_asset: String,
    pub quantity: String,
    pub fee_amount: String,
    pub fee_asset: String,
    pub gbp_value: String,
    pub gbp_fx_rate: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gbp_fx_source: Option<String>,
}

/// One audit record. Variants match `schemas/audit-event.schema.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum AuditEvent {
    SignalReceived {
        signal_id: String,
        received_at_utc: String,
    },
    RiskRejection {
        signal_id: String,
        rejected_at_utc: String,
        code: String,
    },
    OrderSubmitted {
        order_id: String,
        submitted_at_utc: String,
    },
    Fill {
        fill_id: String,
        economics: FillEconomics,
    },
    KillSwitch {
        occurred_at_utc: String,
        engaged: bool,
        reason: String,
    },
    StrategyConfigured {
        occurred_at_utc: String,
        strategy_id: String,
        parameters: String,
    },
}

/// Process-local log. Dropping the value drops the events.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct MemoryAuditLog {
    events: Vec<AuditEvent>,
}

impl MemoryAuditLog {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn append(&mut self, event: AuditEvent) {
        self.events.push(event);
    }

    #[must_use]
    pub fn events(&self) -> &[AuditEvent] {
        &self.events
    }

    pub fn retain_recent(&mut self, max_len: usize) {
        if self.events.len() > max_len {
            let drain_count = self.events.len() - max_len;
            self.events.drain(..drain_count);
        }
    }
}
