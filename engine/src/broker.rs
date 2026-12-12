//! Broker adapter contract.
//!
//! The trait is the only future path to an exchange. It has no withdraw,
//! transfer, or key-export method. [`PaperBroker`] refuses every submit.

use crate::signal::Side;

/// Order the engine would hand to an adapter. Routing is not implemented.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrderRequest {
    pub symbol: String,
    pub side: Side,
    pub quantity: String,
}

/// Acknowledgement from a broker. No adapter returns this in the scaffold.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrderAck {
    pub broker_order_id: String,
}

/// Broker failures.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BrokerError {
    NotImplemented,
}

impl std::fmt::Display for BrokerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotImplemented => f.write_str("broker order routing is not implemented"),
        }
    }
}

impl std::error::Error for BrokerError {}

/// Exchange or paper adapter. Implementations must not move funds off-venue.
pub trait Broker {
    fn name(&self) -> &'static str;

    fn submit(&self, order: &OrderRequest) -> Result<OrderAck, BrokerError>;
}

/// Paper adapter stub. `submit` does not record a fill or touch the network.
#[derive(Debug, Default, Clone, Copy)]
pub struct PaperBroker;

impl Broker for PaperBroker {
    fn name(&self) -> &'static str {
        "paper"
    }

    fn submit(&self, _order: &OrderRequest) -> Result<OrderAck, BrokerError> {
        Err(BrokerError::NotImplemented)
    }
}
