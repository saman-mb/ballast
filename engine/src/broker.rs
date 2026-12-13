//! Broker adapter contract.
//!
//! The trait is the only future path to an exchange. It has no withdraw,
//! transfer, or key-export method. [`PaperBroker`] refuses every submit until
//! the paper-engine phase.

use crate::domain::UtcTimestamp;
use crate::signal::Side;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

/// Order execution style.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OrderType {
    Market,
    Limit,
}

/// Time-in-force policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TimeInForce {
    Gtc,
    Ioc,
    Fok,
}

/// Lifecycle state of an order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OrderStatus {
    Pending,
    Open,
    PartiallyFilled,
    Filled,
    Cancelled,
    Rejected,
}

/// Order the engine hands to an adapter.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrderRequest {
    pub client_order_id: String,
    pub symbol: String,
    pub side: Side,
    pub order_type: OrderType,
    pub time_in_force: TimeInForce,
    pub quantity: String,
    pub limit_price: Option<Decimal>,
    pub post_only: bool,
    pub created_at_utc: Option<UtcTimestamp>,
}

impl OrderRequest {
    /// Convenience constructor for a market order.
    #[must_use]
    pub fn market(
        client_order_id: impl Into<String>,
        symbol: impl Into<String>,
        side: Side,
        quantity: impl Into<String>,
    ) -> Self {
        Self {
            client_order_id: client_order_id.into(),
            symbol: symbol.into(),
            side,
            order_type: OrderType::Market,
            time_in_force: TimeInForce::Ioc,
            quantity: quantity.into(),
            limit_price: None,
            post_only: false,
            created_at_utc: None,
        }
    }
}

/// Acknowledgement from a broker.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrderAck {
    pub broker_order_id: String,
    pub client_order_id: String,
    pub status: OrderStatus,
}

/// Acknowledgement of an order cancellation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CancelAck {
    pub broker_order_id: String,
    pub status: OrderStatus,
}

/// Open order summary returned by [`Broker::open_orders`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenOrder {
    pub broker_order_id: String,
    pub client_order_id: String,
    pub symbol: String,
    pub side: Side,
    pub order_type: OrderType,
    pub quantity: Decimal,
    pub filled_quantity: Decimal,
    pub limit_price: Option<Decimal>,
    pub status: OrderStatus,
}

/// Broker failures.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BrokerError {
    NotImplemented,
    Rejected(String),
    NotFound(String),
}

impl std::fmt::Display for BrokerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotImplemented => f.write_str("broker order routing is not implemented"),
            Self::Rejected(msg) => write!(f, "order rejected: {msg}"),
            Self::NotFound(id) => write!(f, "order not found: {id}"),
        }
    }
}

impl std::error::Error for BrokerError {}

/// Exchange or paper adapter. Implementations must not move funds off-venue.
pub trait Broker {
    fn name(&self) -> &'static str;

    fn submit(&self, order: &OrderRequest) -> Result<OrderAck, BrokerError>;

    fn cancel(&self, broker_order_id: &str) -> Result<CancelAck, BrokerError>;

    fn open_orders(&self) -> Result<Vec<OpenOrder>, BrokerError>;
}

/// Paper broker wrapping [`crate::paper_broker::PaperFillBroker`] with
/// £1,000 starting paper cash and default retail fee schedule.
#[derive(Debug)]
pub struct PaperBroker {
    inner: crate::paper_broker::PaperFillBroker,
}

impl Default for PaperBroker {
    fn default() -> Self {
        Self {
            inner: crate::paper_broker::PaperFillBroker::new(
                "paper",
                Decimal::new(1000, 0),
                crate::paper_broker::VenueFeeSchedule::default(),
            ),
        }
    }
}

impl Broker for PaperBroker {
    fn name(&self) -> &'static str {
        self.inner.name()
    }

    fn submit(&self, order: &OrderRequest) -> Result<OrderAck, BrokerError> {
        self.inner.submit(order)
    }

    fn cancel(&self, broker_order_id: &str) -> Result<CancelAck, BrokerError> {
        self.inner.cancel(broker_order_id)
    }

    fn open_orders(&self) -> Result<Vec<OpenOrder>, BrokerError> {
        self.inner.open_orders()
    }
}
