//! Realistic in-process paper fill simulator.
//!
//! Consumes [`MarketEvent`]s, enforces strict no-look-ahead (`event_time > created_at_utc`),
//! walks L2 depth for market orders with configurable slippage, fills limits on
//! trade-through with latency and partial fills, enforces `post_only`, rounds to
//! [`InstrumentMeta`], and maintains long-only spot inventory.

use crate::audit::FillEconomics;
use crate::broker::{
    Broker, BrokerError, CancelAck, OpenOrder, OrderAck, OrderRequest, OrderStatus, OrderType,
};
use crate::domain::{BookLevel, InstrumentMeta, MarketEvent, UtcTimestamp};
use crate::signal::Side;
use chrono::{DateTime, Duration, Utc};
use rust_decimal::Decimal;
use rust_decimal::RoundingStrategy;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::str::FromStr;
use std::sync::Mutex;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VenueFeeSchedule {
    pub maker_bps: Decimal,
    pub taker_bps: Decimal,
    pub default_slippage_bps: Decimal,
}

impl Default for VenueFeeSchedule {
    fn default() -> Self {
        Self {
            maker_bps: Decimal::new(25, 0),
            taker_bps: Decimal::new(40, 0),
            default_slippage_bps: Decimal::new(5, 0),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaperFill {
    pub fill_id: String,
    pub broker_order_id: String,
    pub client_order_id: String,
    pub symbol: String,
    pub side: Side,
    pub quantity: Decimal,
    pub price: Decimal,
    pub fee_amount: Decimal,
    pub fee_asset: String,
    pub is_maker: bool,
    pub filled_at_utc: UtcTimestamp,
    pub economics: FillEconomics,
}

#[derive(Debug, Clone)]
struct OrderBookState {
    bids: Vec<BookLevel>,
    asks: Vec<BookLevel>,
}

#[derive(Debug, Clone)]
struct PaperOrderState {
    broker_order_id: String,
    req: OrderRequest,
    qty: Decimal,
    filled_qty: Decimal,
    status: OrderStatus,
    created_at: UtcTimestamp,
    eligible_at: UtcTimestamp,
}

#[derive(Debug)]
struct SimInner {
    venue_name: String,
    fee_schedule: VenueFeeSchedule,
    latency: Duration,
    max_fill_fraction_of_trade: Decimal,
    gbp_fx_rate: Decimal,
    quote_cash: Decimal,
    inventory: HashMap<String, Decimal>,
    instruments: HashMap<String, InstrumentMeta>,
    books: HashMap<String, OrderBookState>,
    orders: BTreeMap<String, PaperOrderState>,
    client_id_index: HashMap<String, String>,
    fills: Vec<PaperFill>,
    next_seq: u64,
}

/// Thread-safe realistic paper broker implementing [`Broker`].
#[derive(Debug)]
pub struct PaperFillBroker {
    inner: Mutex<SimInner>,
}

impl PaperFillBroker {
    #[must_use]
    pub fn new(
        venue_name: impl Into<String>,
        starting_quote_cash: Decimal,
        fee_schedule: VenueFeeSchedule,
    ) -> Self {
        Self {
            inner: Mutex::new(SimInner {
                venue_name: venue_name.into(),
                fee_schedule,
                latency: Duration::milliseconds(50),
                max_fill_fraction_of_trade: Decimal::new(5, 1), // 0.5
                gbp_fx_rate: Decimal::ONE,
                quote_cash: starting_quote_cash,
                inventory: HashMap::new(),
                instruments: HashMap::new(),
                books: HashMap::new(),
                orders: BTreeMap::new(),
                client_id_index: HashMap::new(),
                fills: Vec::new(),
                next_seq: 1,
            }),
        }
    }

    pub fn set_latency_ms(&self, ms: i64) {
        self.inner.lock().unwrap().latency = Duration::milliseconds(ms.max(0));
    }

    pub fn set_gbp_fx_rate(&self, rate: Decimal) {
        self.inner.lock().unwrap().gbp_fx_rate = rate;
    }

    pub fn register_instrument(&self, meta: InstrumentMeta) {
        self.inner
            .lock()
            .unwrap()
            .instruments
            .insert(meta.symbol.as_str().to_owned(), meta);
    }

    #[must_use]
    pub fn quote_cash(&self) -> Decimal {
        self.inner.lock().unwrap().quote_cash
    }

    #[must_use]
    pub fn position_qty(&self, symbol: &str) -> Decimal {
        self.inner
            .lock()
            .unwrap()
            .inventory
            .get(symbol)
            .copied()
            .unwrap_or(Decimal::ZERO)
    }

    #[must_use]
    pub fn fills(&self) -> Vec<PaperFill> {
        self.inner.lock().unwrap().fills.clone()
    }

    /// Feed a normalized [`MarketEvent`] into the simulator.
    pub fn on_market_event(&self, event: &MarketEvent) -> Vec<PaperFill> {
        let mut st = self.inner.lock().unwrap();
        let mut new_fills = Vec::new();

        match event {
            MarketEvent::BookSnapshot {
                symbol, bids, asks, ..
            } => {
                let mut b = bids.clone();
                b.sort_by_key(|x| std::cmp::Reverse(x.price));
                let mut a = asks.clone();
                a.sort_by_key(|x| x.price);
                st.books.insert(
                    symbol.as_str().to_owned(),
                    OrderBookState { bids: b, asks: a },
                );
            }
            MarketEvent::BookDelta {
                symbol, bids, asks, ..
            } => {
                if let Some(book) = st.books.get_mut(symbol.as_str()) {
                    apply_levels(&mut book.bids, bids, true);
                    apply_levels(&mut book.asks, asks, false);
                }
            }
            MarketEvent::Trade {
                symbol,
                timestamp,
                price,
                quantity,
                ..
            } => {
                let order_ids: Vec<String> = st.orders.keys().cloned().collect();
                for oid in order_ids {
                    if let Some(fill) = try_fill_on_trade(
                        &mut st,
                        &oid,
                        symbol.as_str(),
                        *timestamp,
                        *price,
                        *quantity,
                    ) {
                        new_fills.push(fill);
                    }
                }
            }
            MarketEvent::Tick {
                symbol,
                timestamp,
                bid,
                ask,
                ..
            } => {
                let order_ids: Vec<String> = st.orders.keys().cloned().collect();
                for oid in order_ids {
                    let is_market = st
                        .orders
                        .get(&oid)
                        .is_some_and(|o| o.req.order_type == OrderType::Market);
                    if is_market {
                        if let Some(fill) =
                            try_fill_market(&mut st, &oid, symbol.as_str(), *timestamp, *bid, *ask)
                        {
                            new_fills.push(fill);
                        }
                    }
                }
            }
            _ => {}
        }

        new_fills
    }
}

fn apply_levels(side: &mut Vec<BookLevel>, deltas: &[BookLevel], desc: bool) {
    for d in deltas {
        side.retain(|l| l.price != d.price);
        if d.quantity > Decimal::ZERO {
            side.push(d.clone());
        }
    }
    if desc {
        side.sort_by_key(|x| std::cmp::Reverse(x.price));
    } else {
        side.sort_by_key(|x| x.price);
    }
}

fn try_fill_market(
    st: &mut SimInner,
    oid: &str,
    sym: &str,
    ts: UtcTimestamp,
    bid: Decimal,
    ask: Decimal,
) -> Option<PaperFill> {
    let ord = st.orders.get(oid)?.clone();
    if ord.req.symbol != sym
        || !matches!(ord.status, OrderStatus::Open | OrderStatus::PartiallyFilled)
        || ts <= ord.created_at
        || ts < ord.eligible_at
    {
        return None;
    }
    let rem = ord.qty - ord.filled_qty;
    if rem <= Decimal::ZERO {
        return None;
    }

    let raw_price = if let Some(book) = st.books.get(sym) {
        let levels = match ord.req.side {
            Side::Buy => &book.asks,
            Side::Sell => &book.bids,
        };
        walk_book_vwap(levels, rem).unwrap_or(match ord.req.side {
            Side::Buy => ask,
            Side::Sell => bid,
        })
    } else {
        match ord.req.side {
            Side::Buy => ask,
            Side::Sell => bid,
        }
    };

    let slip = st.fee_schedule.default_slippage_bps / Decimal::new(10_000, 0);
    let exec_price = match ord.req.side {
        Side::Buy => raw_price * (Decimal::ONE + slip),
        Side::Sell => raw_price * (Decimal::ONE - slip),
    };

    record_fill(st, oid, rem, exec_price, false, ts)
}

fn try_fill_on_trade(
    st: &mut SimInner,
    oid: &str,
    sym: &str,
    ts: UtcTimestamp,
    trade_price: Decimal,
    trade_qty: Decimal,
) -> Option<PaperFill> {
    let ord = st.orders.get(oid)?.clone();
    if ord.req.symbol != sym
        || !matches!(ord.status, OrderStatus::Open | OrderStatus::PartiallyFilled)
        || ts <= ord.created_at
        || ts < ord.eligible_at
    {
        return None;
    }

    let rem = ord.qty - ord.filled_qty;
    if rem <= Decimal::ZERO {
        return None;
    }

    let (exec_price, fill_qty, is_maker) = match ord.req.order_type {
        OrderType::Market => (trade_price, rem, false),
        OrderType::Limit => {
            let limit = ord.req.limit_price?;
            let crosses = match ord.req.side {
                Side::Buy => trade_price <= limit,
                Side::Sell => trade_price >= limit,
            };
            if !crosses {
                return None;
            }
            let max_q = (trade_qty * st.max_fill_fraction_of_trade).max(Decimal::new(1, 8));
            (limit, rem.min(max_q), true)
        }
    };

    record_fill(st, oid, fill_qty, exec_price, is_maker, ts)
}

fn walk_book_vwap(levels: &[BookLevel], target_qty: Decimal) -> Option<Decimal> {
    let mut rem = target_qty;
    let mut cost = Decimal::ZERO;
    for lvl in levels {
        let take = rem.min(lvl.quantity);
        cost += take * lvl.price;
        rem -= take;
        if rem <= Decimal::ZERO {
            break;
        }
    }
    if rem > Decimal::ZERO || target_qty <= Decimal::ZERO {
        None
    } else {
        Some(cost / target_qty)
    }
}

fn record_fill(
    st: &mut SimInner,
    oid: &str,
    fill_qty: Decimal,
    exec_price: Decimal,
    is_maker: bool,
    ts: DateTime<Utc>,
) -> Option<PaperFill> {
    let ord = st.orders.get_mut(oid)?;
    let notional = fill_qty * exec_price;
    let fee_bps = if is_maker {
        st.fee_schedule.maker_bps
    } else {
        st.fee_schedule.taker_bps
    };
    let fee_amount = (notional * fee_bps / Decimal::new(10_000, 0)).round_dp(8);

    match ord.req.side {
        Side::Buy => {
            let total_debit = notional + fee_amount;
            if st.quote_cash < total_debit {
                return None;
            }
            st.quote_cash -= total_debit;
            *st.inventory
                .entry(ord.req.symbol.clone())
                .or_insert(Decimal::ZERO) += fill_qty;
        }
        Side::Sell => {
            let avail = st
                .inventory
                .get(&ord.req.symbol)
                .copied()
                .unwrap_or(Decimal::ZERO);
            if avail < fill_qty {
                return None;
            }
            *st.inventory
                .entry(ord.req.symbol.clone())
                .or_insert(Decimal::ZERO) -= fill_qty;
            st.quote_cash += notional - fee_amount;
        }
    }

    ord.filled_qty += fill_qty;
    ord.status = if ord.filled_qty >= ord.qty {
        OrderStatus::Filled
    } else {
        OrderStatus::PartiallyFilled
    };

    let seq = st.next_seq;
    st.next_seq += 1;
    let parts: Vec<&str> = ord.req.symbol.split('/').collect();
    let base_asset = parts.first().copied().unwrap_or("BTC").to_owned();
    let quote_asset = parts.get(1).copied().unwrap_or("USD").to_owned();
    let gbp_value = (notional * st.gbp_fx_rate).round_dp(4);

    let fill = PaperFill {
        fill_id: format!("pfill-{seq}"),
        broker_order_id: ord.broker_order_id.clone(),
        client_order_id: ord.req.client_order_id.clone(),
        symbol: ord.req.symbol.clone(),
        side: ord.req.side,
        quantity: fill_qty,
        price: exec_price,
        fee_amount,
        fee_asset: quote_asset.clone(),
        is_maker,
        filled_at_utc: ts,
        economics: FillEconomics {
            filled_at_utc: ts.to_rfc3339(),
            base_asset,
            quote_asset,
            quantity: fill_qty.to_string(),
            fee_amount: fee_amount.to_string(),
            fee_asset: parts.get(1).copied().unwrap_or("USD").to_owned(),
            gbp_value: gbp_value.to_string(),
            gbp_fx_rate: st.gbp_fx_rate.to_string(),
        },
    };
    st.fills.push(fill.clone());
    Some(fill)
}

impl Broker for PaperFillBroker {
    fn name(&self) -> &'static str {
        "paper"
    }

    fn submit(&self, order: &OrderRequest) -> Result<OrderAck, BrokerError> {
        let mut st = self.inner.lock().unwrap();
        if let Some(existing_oid) = st.client_id_index.get(&order.client_order_id) {
            let existing = st
                .orders
                .get(existing_oid)
                .ok_or_else(|| BrokerError::Rejected("corrupt idempotency index".to_owned()))?;
            return Ok(OrderAck {
                broker_order_id: existing.broker_order_id.clone(),
                client_order_id: existing.req.client_order_id.clone(),
                status: existing.status,
            });
        }

        let mut qty = Decimal::from_str(&order.quantity)
            .map_err(|e| BrokerError::Rejected(format!("invalid quantity: {e}")))?;
        if qty <= Decimal::ZERO {
            return Err(BrokerError::Rejected(
                "quantity must be positive".to_owned(),
            ));
        }

        let mut req = order.clone();
        if let Some(meta) = st.instruments.get(&order.symbol) {
            qty = qty.round_dp_with_strategy(meta.lot_decimals, RoundingStrategy::ToZero);
            if qty < meta.order_min {
                return Err(BrokerError::Rejected(format!(
                    "quantity {qty} below order_min {}",
                    meta.order_min
                )));
            }
            if let Some(lp) = req.limit_price {
                let rounded = lp.round_dp(meta.tick_decimals);
                req.limit_price = Some(rounded);
                if qty * rounded < meta.cost_min {
                    return Err(BrokerError::Rejected(format!(
                        "notional below cost_min {}",
                        meta.cost_min
                    )));
                }
            }
        }

        if req.side == Side::Sell {
            let avail = st
                .inventory
                .get(&req.symbol)
                .copied()
                .unwrap_or(Decimal::ZERO);
            if qty > avail {
                return Err(BrokerError::Rejected(format!(
                    "sell qty {qty} exceeds long inventory {avail}"
                )));
            }
        }

        if req.post_only && req.order_type == OrderType::Limit {
            if let (Some(limit), Some(book)) = (req.limit_price, st.books.get(&req.symbol)) {
                let crosses = match req.side {
                    Side::Buy => book.asks.first().is_some_and(|a| limit >= a.price),
                    Side::Sell => book.bids.first().is_some_and(|b| limit <= b.price),
                };
                if crosses {
                    return Err(BrokerError::Rejected(
                        "post_only limit would cross top of book".to_owned(),
                    ));
                }
            }
        }

        let seq = st.next_seq;
        st.next_seq += 1;
        let oid = format!("paper-{}-{seq}", st.venue_name);
        let created_at = req.created_at_utc.unwrap_or_else(Utc::now);
        let eligible_at = created_at + st.latency;

        let state = PaperOrderState {
            broker_order_id: oid.clone(),
            req: req.clone(),
            qty,
            filled_qty: Decimal::ZERO,
            status: OrderStatus::Open,
            created_at,
            eligible_at,
        };
        st.client_id_index
            .insert(req.client_order_id.clone(), oid.clone());
        st.orders.insert(oid.clone(), state);

        Ok(OrderAck {
            broker_order_id: oid,
            client_order_id: req.client_order_id,
            status: OrderStatus::Open,
        })
    }

    fn cancel(&self, broker_order_id: &str) -> Result<CancelAck, BrokerError> {
        let mut st = self.inner.lock().unwrap();
        let ord = st
            .orders
            .get_mut(broker_order_id)
            .ok_or_else(|| BrokerError::NotFound(broker_order_id.to_owned()))?;
        ord.status = OrderStatus::Cancelled;
        Ok(CancelAck {
            broker_order_id: broker_order_id.to_owned(),
            status: OrderStatus::Cancelled,
        })
    }

    fn open_orders(&self) -> Result<Vec<OpenOrder>, BrokerError> {
        let st = self.inner.lock().unwrap();
        Ok(st
            .orders
            .values()
            .filter(|o| matches!(o.status, OrderStatus::Open | OrderStatus::PartiallyFilled))
            .map(|o| OpenOrder {
                broker_order_id: o.broker_order_id.clone(),
                client_order_id: o.req.client_order_id.clone(),
                symbol: o.req.symbol.clone(),
                side: o.req.side,
                order_type: o.req.order_type,
                quantity: o.qty,
                filled_quantity: o.filled_qty,
                limit_price: o.req.limit_price,
                status: o.status,
            })
            .collect())
    }
}
