//! Realistic in-process paper fill simulator.
//!
//! Consumes [`MarketEvent`]s, enforces strict no-look-ahead (`event_time > created_at_utc`),
//! walks L2 depth for market orders with volatility- and depth-scaled slippage,
//! fills resting limits only after the queue ahead of them trades through
//! (with latency and partial fills), enforces `post_only`, rounds to
//! [`InstrumentMeta`], enforces `cost_min` and `TimeInForce`, and maintains long-only
//! spot inventory.

use crate::adapter::integrity::{update_book, OrderBookState};
use crate::audit::FillEconomics;
use crate::broker::{
    Broker, BrokerError, CancelAck, OpenOrder, OrderAck, OrderRequest, OrderStatus, OrderType,
    TimeInForce,
};
use crate::domain::{BookLevel, FeedStatus, InstrumentMeta, MarketEvent, Symbol, UtcTimestamp};
use crate::fx::GbpFxRates;
use crate::risk::DailyControlsConfig;
use crate::signal::Side;
use chrono::{DateTime, Duration, Utc};
use rust_decimal::prelude::ToPrimitive;
use rust_decimal::Decimal;
use rust_decimal::RoundingStrategy;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::str::FromStr;
use std::sync::Mutex;

/// Adverse-selection allowance charged on each leg of a marketable round trip:
/// a paper fill at the touch still pays for the book moving before the order
/// lands. Kept alongside the fee schedule because it is a fill-model cost, not
/// a risk ceiling.
pub const ADVERSE_SELECTION_BPS_PER_LEG: i64 = 5;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VenueFeeSchedule {
    pub maker_bps: Decimal,
    pub taker_bps: Decimal,
    pub default_slippage_bps: Decimal,
}

impl VenueFeeSchedule {
    /// Pessimistic cost of getting in and back out in basis points: both legs
    /// pay taker fees, the venue slippage allowance, and the adverse-selection
    /// buffer. The cost gate compares a signal's expected move with this, so a
    /// fixed taker fallback and a marketable stop are priced in.
    #[must_use]
    pub fn round_trip_cost_bps(&self) -> i64 {
        let adverse_selection = Decimal::from(ADVERSE_SELECTION_BPS_PER_LEG);
        let per_leg = self.taker_bps + self.default_slippage_bps + adverse_selection;
        (per_leg * Decimal::TWO).to_i64().unwrap_or(0)
    }

    /// Fee schedule applied to an entry, as decimal text for feature
    /// snapshots (`maker_bps=..;taker_bps=..;slippage_bps=..`).
    #[must_use]
    pub fn fee_tier_text(&self) -> String {
        format!(
            "maker_bps={};taker_bps={};slippage_bps={}",
            self.maker_bps.round_dp(8).normalize(),
            self.taker_bps.round_dp(8).normalize(),
            self.default_slippage_bps.round_dp(8).normalize()
        )
    }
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

/// Volatility- and depth-scaled slippage for marketable fills.
///
/// The venue's `default_slippage_bps` is the calm top-of-book floor. A
/// marketable fill pays more when the symbol's realized volatility is elevated
/// (`volatility_multiplier * realized_vol_bps / volatility_reference_bps`) and
/// when it consumes top-of-book depth (`depth_multiplier * filled / top_depth`),
/// capped at `max_multiple` times the floor. Every term scales with the venue
/// floor, so a zero-slippage fixture stays at zero.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlippageModel {
    pub volatility_multiplier: Decimal,
    pub volatility_reference_bps: Decimal,
    pub depth_multiplier: Decimal,
    pub max_multiple: Decimal,
}

impl Default for SlippageModel {
    fn default() -> Self {
        Self {
            volatility_multiplier: Decimal::new(5, 1), // 0.5x per reference vol
            volatility_reference_bps: Decimal::new(100, 0),
            depth_multiplier: Decimal::ONE, // +1x base per full top-of-book level
            max_multiple: Decimal::new(5, 0),
        }
    }
}

/// Realized one-print volatility is capped here so a single bad print cannot
/// make slippage unbounded (10%).
const MAX_REALIZED_VOL_BPS: i64 = 1_000;

/// EWMA smoothing for realized volatility: each new print carries 20%.
const REALIZED_VOL_ALPHA_BPS: i64 = 2; // 2 / 10 = 0.2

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
    /// Cost of execution beyond the displayed volume-weighted price.
    #[serde(default)]
    pub slippage_gbp: Decimal,
    pub fee_asset: String,
    pub is_maker: bool,
    pub filled_at_utc: UtcTimestamp,
    pub economics: FillEconomics,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RehydratedOrder {
    pub account_id: String,
    pub broker_order_id: String,
    pub client_order_id: String,
    pub symbol: String,
    pub side: Side,
    pub order_type: OrderType,
    pub time_in_force: TimeInForce,
    pub quantity: Decimal,
    pub filled_quantity: Decimal,
    pub limit_price: Option<Decimal>,
    pub post_only: bool,
    pub created_at_utc: UtcTimestamp,
    pub status: OrderStatus,
}

/// A working order cancelled by the simulator (IOC/FOK remainder or manual cancel).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CancelledOrder {
    pub broker_order_id: String,
    pub client_order_id: String,
    pub symbol: String,
    pub side: Side,
}

#[derive(Debug, Clone)]
struct PaperOrderState {
    broker_order_id: String,
    req: OrderRequest,
    qty: Decimal,
    filled_qty: Decimal,
    /// Book quantity resting ahead of this order at submission time. A trade
    /// must consume it before any of it can reach this order.
    queue_ahead: Option<Decimal>,
    status: OrderStatus,
    created_at: UtcTimestamp,
    eligible_at: UtcTimestamp,
}

#[derive(Debug)]
struct SimInner {
    account_id: String,
    venue_name: String,
    fee_schedule: VenueFeeSchedule,
    slippage_model: SlippageModel,
    latency: Duration,
    max_fill_fraction_of_trade: Decimal,
    /// Optional explicit USD rate for single-currency simulations.
    usd_rate: Option<Decimal>,
    fx_rates: GbpFxRates,
    quote_cash: Decimal,
    inventory: HashMap<String, Decimal>,
    instruments: HashMap<String, InstrumentMeta>,
    books: HashMap<String, OrderBookState>,
    quarantined: HashSet<String>,
    last_prices: HashMap<String, Decimal>,
    last_trades: HashMap<Symbol, MarketEvent>,
    /// EWMA of absolute print-to-print returns in bps, per symbol.
    realized_vol_bps: HashMap<String, Decimal>,
    orders: BTreeMap<String, PaperOrderState>,
    client_id_index: HashMap<String, String>,
    fills: Vec<PaperFill>,
    cancelled_orders: Vec<CancelledOrder>,
    next_seq: u64,
}

impl SimInner {
    fn usable_depth(&self, sym: &str, at: UtcTimestamp) -> bool {
        !self.quarantined.contains(sym)
            && self.books.get(sym).is_some_and(|book| fresh_book(book, at))
    }

    fn rate(&self, symbol: &Symbol) -> Option<Decimal> {
        self.fx_rates
            .rate(symbol)
            .or_else(|| self.usd_rate.filter(|_| symbol.quote() == "USD"))
    }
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
        Self::new_for_account("", venue_name, starting_quote_cash, fee_schedule)
    }

    #[must_use]
    pub fn new_for_account(
        account_id: impl Into<String>,
        venue_name: impl Into<String>,
        starting_quote_cash: Decimal,
        fee_schedule: VenueFeeSchedule,
    ) -> Self {
        Self {
            inner: Mutex::new(SimInner {
                account_id: account_id.into(),
                venue_name: venue_name.into(),
                fee_schedule,
                slippage_model: SlippageModel::default(),
                latency: Duration::milliseconds(50),
                max_fill_fraction_of_trade: Decimal::new(5, 1), // 0.5
                usd_rate: None,
                fx_rates: GbpFxRates::new(),
                quote_cash: starting_quote_cash,
                inventory: HashMap::new(),
                instruments: HashMap::new(),
                books: HashMap::new(),
                quarantined: HashSet::new(),
                last_prices: HashMap::new(),
                last_trades: HashMap::new(),
                realized_vol_bps: HashMap::new(),
                orders: BTreeMap::new(),
                client_id_index: HashMap::new(),
                fills: Vec::new(),
                cancelled_orders: Vec::new(),
                next_seq: 1,
            }),
        }
    }

    fn lock_inner(&self) -> std::sync::MutexGuard<'_, SimInner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The daemon persists settled activity in SQLite. Replay retains the full fill history.
    pub(crate) fn release_settled(&self) {
        let mut st = self.lock_inner();
        st.fills.clear();
        if st.orders.len() > 1024 {
            st.orders.retain(|_, o| {
                matches!(o.status, OrderStatus::Open | OrderStatus::PartiallyFilled)
            });
            let SimInner {
                orders,
                client_id_index,
                ..
            } = &mut *st;
            client_id_index.retain(|_, id| orders.contains_key(id));
        }
    }

    pub fn set_latency_ms(&self, ms: i64) {
        self.lock_inner().latency = Duration::milliseconds(ms.max(0));
    }

    /// Replace the volatility/depth slippage model used for marketable fills.
    pub fn set_slippage_model(&self, model: SlippageModel) {
        self.lock_inner().slippage_model = model;
    }

    /// Explicit GBP per USD for paper fixtures. Never apply it to other currencies.
    pub fn set_gbp_fx_rate(&self, rate: Decimal) {
        self.lock_inner().usd_rate = (rate > Decimal::ZERO).then_some(rate);
    }

    /// Configure per-symbol GBP-per-quote-unit rates (GBP-quoted symbols stay 1:1).
    pub fn set_gbp_fx_rates(&self, rates: GbpFxRates) {
        let mut st = self.lock_inner();
        st.fx_rates = rates;
        st.usd_rate = None;
    }

    /// Count open/partially-filled orders older than `max_age` at `now_utc`.
    #[must_use]
    pub fn stuck_open_orders(&self, now_utc: DateTime<Utc>, max_age: Duration) -> usize {
        self.lock_inner()
            .orders
            .values()
            .filter(|o| {
                matches!(o.status, OrderStatus::Open | OrderStatus::PartiallyFilled)
                    && now_utc - o.created_at >= max_age
            })
            .count()
    }

    /// Expire only aged buys. A fresh bid or protective sell survives another order timing out.
    pub fn expire_entries(&self, now: UtcTimestamp) {
        let mut st = self.lock_inner();
        let expired: Vec<_> = st
            .orders
            .iter()
            .filter(|(_, o)| {
                o.req.side == Side::Buy
                    && matches!(o.status, OrderStatus::Open | OrderStatus::PartiallyFilled)
                    && now - o.created_at >= Duration::minutes(5)
            })
            .map(|(k, _)| k.clone())
            .collect();
        for oid in expired {
            mark_cancelled(&mut st, &oid);
        }
    }

    pub fn register_instrument(&self, meta: InstrumentMeta) {
        self.lock_inner()
            .instruments
            .insert(meta.symbol.as_str().to_owned(), meta);
    }

    /// Restore persisted cash, inventory, working orders, and sequence counter after restart.
    pub fn rehydrate(
        &self,
        quote_cash: Decimal,
        positions: HashMap<String, Decimal>,
        open_orders: Vec<RehydratedOrder>,
        next_seq: u64,
    ) {
        let mut st = self.lock_inner();
        st.quote_cash = quote_cash;
        st.inventory = positions;
        st.books.clear();
        st.quarantined.clear();
        st.last_prices.clear();
        st.last_trades.clear();
        st.realized_vol_bps.clear();
        st.fills.clear();
        st.orders.clear();
        st.client_id_index.clear();
        st.cancelled_orders.clear();
        let latency = st.latency;
        for o in open_orders {
            let req = OrderRequest {
                client_order_id: o.client_order_id.clone(),
                symbol: o.symbol,
                side: o.side,
                order_type: o.order_type,
                time_in_force: o.time_in_force,
                quantity: o.quantity.to_string(),
                limit_price: o.limit_price,
                post_only: o.post_only,
                created_at_utc: Some(o.created_at_utc),
            };
            st.client_id_index
                .insert(o.client_order_id, o.broker_order_id.clone());
            st.orders.insert(
                o.broker_order_id.clone(),
                PaperOrderState {
                    broker_order_id: o.broker_order_id,
                    req,
                    qty: o.quantity,
                    filled_qty: o.filled_quantity,
                    // Queue state is unknown until the next book snapshot.
                    queue_ahead: None,
                    status: o.status,
                    created_at: o.created_at_utc,
                    eligible_at: o.created_at_utc + latency,
                },
            );
        }
        let exiting: Vec<_> = st
            .orders
            .values()
            .filter(|o| o.req.side == Side::Sell)
            .map(|o| o.req.symbol.clone())
            .collect();
        for symbol in exiting {
            cancel_entries(&mut st, Some(&symbol));
        }
        st.next_seq = next_seq.max(1);
    }

    #[must_use]
    pub fn quote_cash(&self) -> Decimal {
        self.lock_inner().quote_cash
    }

    #[must_use]
    pub fn position_qty(&self, symbol: &str) -> Decimal {
        self.lock_inner()
            .inventory
            .get(symbol)
            .copied()
            .unwrap_or(Decimal::ZERO)
    }

    #[must_use]
    pub fn fills(&self) -> Vec<PaperFill> {
        self.lock_inner().fills.clone()
    }

    /// Drain orders the simulator cancelled since the last market event.
    #[must_use]
    pub fn take_cancelled_orders(&self) -> Vec<CancelledOrder> {
        let mut st = self.lock_inner();
        std::mem::take(&mut st.cancelled_orders)
    }

    /// Cancel working entries on pause or before flattening. Drain the
    /// resulting cancellations into the ledger and strategy callbacks.
    pub fn cancel_entries(&self, symbol: Option<&str>) {
        cancel_entries(&mut self.lock_inner(), symbol);
    }

    /// Discard all executable depth and queued entries on transport loss.
    pub fn invalidate_market(&self) {
        let mut st = self.lock_inner();
        st.books.clear();
        st.quarantined.clear();
        st.last_prices.clear();
        cancel_entries(&mut st, None);
    }

    /// A ticker can confirm the spread but cannot refresh executable depth.
    pub(crate) fn entry_depth_ready(&self, sym: &Symbol, at: UtcTimestamp) -> bool {
        let st = self.lock_inner();
        let name = sym.as_str();
        st.usable_depth(name, at)
            && st
                .books
                .get(name)
                .is_some_and(|b| !b.bids.is_empty() && !b.asks.is_empty())
    }

    /// Feed a normalized [`MarketEvent`] into the simulator.
    pub fn on_market_event(&self, event: &MarketEvent) -> Vec<PaperFill> {
        self.receive(event, &mut Decimal::default(), None)
    }

    /// Allocate liquidity once across both slots, with deterministic slot priority.
    pub(crate) fn on_portfolio_event(
        &self,
        event: &MarketEvent,
        peer: &Self,
        used: &mut Decimal,
        received: Option<UtcTimestamp>,
    ) -> Vec<PaperFill> {
        let fills = self.receive(event, used, received);
        for fill in fills.iter().filter(|f| !f.is_maker) {
            if let Some(book) = peer.lock_inner().books.get_mut(&fill.symbol) {
                consume_depth(book, fill.side, fill.quantity);
            }
        }
        fills
    }

    fn receive(
        &self,
        event: &MarketEvent,
        used: &mut Decimal,
        received: Option<UtcTimestamp>,
    ) -> Vec<PaperFill> {
        let mut st = self.lock_inner();
        let mut new_fills = Vec::new();

        match event {
            MarketEvent::BookSnapshot { symbol, .. } | MarketEvent::BookDelta { symbol, .. } => {
                let sym = symbol.as_str();
                // Apply all validated sequence changes. An invalid receipt time cannot
                // become executable by waiting or receiving a newer ticker.
                st.quarantined.remove(sym);
                if update_book(&mut st.books, event).is_err() {
                    st.last_prices.remove(sym);
                    cancel_entries(&mut st, Some(sym));
                } else if received.is_some_and(|time| !fresh_book(&st.books[sym], time)) {
                    st.quarantined.insert(sym.to_owned());
                    cancel_entries(&mut st, Some(sym));
                } else if matches!(event, MarketEvent::BookSnapshot { .. }) {
                    let SimInner { books, orders, .. } = &mut *st;
                    let book = &books[sym];
                    for order in orders
                        .values_mut()
                        .filter(|o| o.req.symbol == sym && o.req.order_type == OrderType::Limit)
                    {
                        order.queue_ahead = Some(resting_ahead(book, &order.req));
                    }
                }
            }
            MarketEvent::Status { status, .. } if *status != FeedStatus::Connected => {
                drop(st);
                self.invalidate_market();
            }
            MarketEvent::Trade {
                symbol,
                timestamp,
                price,
                quantity,
                is_buyer_maker,
            } if *price > Decimal::ZERO && *quantity > Decimal::ZERO => {
                // A repeated frame must not replenish a partially used print.
                if st.last_trades.get(symbol).is_some_and(|prior| {
                    prior == event || matches!(prior, MarketEvent::Trade {timestamp: last, ..} if last > timestamp)
                }) {
                    return new_fills;
                }
                st.last_trades.insert(symbol.clone(), event.clone());
                observe_price(&mut st, symbol.as_str(), *price);
                let maker = if *is_buyer_maker {
                    Side::Buy
                } else {
                    Side::Sell
                };
                for oid in eligible_orders(&st, symbol, *timestamp, Some(maker)) {
                    let fill = if st.orders[&oid].req.order_type == OrderType::Market {
                        try_fill_market_from_book(&mut st, &oid, symbol.as_str(), *timestamp)
                    } else {
                        try_fill_limit_on_trade(&mut st, &oid, *timestamp, *price, *quantity, *used)
                    };
                    if let Some(f) = fill {
                        if f.is_maker {
                            *used += f.quantity;
                        }
                        new_fills.push(f);
                    }
                }
            }
            MarketEvent::Tick {
                symbol,
                timestamp,
                last,
                bid,
                ask,
            } if *last > Decimal::ZERO && *bid > Decimal::ZERO && ask > bid => {
                observe_price(&mut st, symbol.as_str(), *last);
                for oid in eligible_orders(&st, symbol, *timestamp, None) {
                    if let Some(fill) =
                        try_fill_market_from_book(&mut st, &oid, symbol.as_str(), *timestamp)
                    {
                        new_fills.push(fill);
                    }
                }
            }
            MarketEvent::Candle {
                symbol,
                close,
                closed: true,
                ..
            } => {
                observe_price(&mut st, symbol.as_str(), *close);
            }
            _ => {}
        }

        new_fills
    }
}

/// One price-time queue per print. The numeric sequence breaks ties when
/// multiple orders share a timestamp (lexical IDs would put 10 before 2).
fn eligible_orders(
    st: &SimInner,
    symbol: &Symbol,
    ts: UtcTimestamp,
    maker: Option<Side>,
) -> Vec<String> {
    let mut orders: Vec<_> = st
        .orders
        .values()
        .filter(|o| {
            o.req.symbol == symbol.as_str()
                && matches!(o.status, OrderStatus::Open | OrderStatus::PartiallyFilled)
                && ts > o.created_at
                && ts >= o.eligible_at
                && (o.req.order_type == OrderType::Market || Some(o.req.side) == maker)
        })
        .collect();
    orders.sort_by_key(|o| {
        let price = o
            .req
            .limit_price
            .map(|p| if o.req.side == Side::Buy { -p } else { p });
        let sequence = o
            .broker_order_id
            .rsplit('-')
            .next()
            .and_then(|n| n.parse::<u64>().ok());
        (price, o.created_at, sequence)
    });
    orders
        .into_iter()
        .map(|o| o.broker_order_id.clone())
        .collect()
}

/// Record a print for realized-volatility estimation, then store it as the
/// symbol's last price. Book snapshots and deltas do not count as prints.
fn observe_price(st: &mut SimInner, symbol: &str, price: Decimal) {
    if let Some(prev) = st.last_prices.get(symbol).copied() {
        if prev > Decimal::ZERO && price > Decimal::ZERO {
            let return_bps = ((price - prev).abs() / prev * Decimal::new(10_000, 0))
                .min(Decimal::from(MAX_REALIZED_VOL_BPS));
            let alpha = Decimal::new(REALIZED_VOL_ALPHA_BPS, 1);
            let previous = st.realized_vol_bps.get(symbol).copied().unwrap_or_default();
            st.realized_vol_bps.insert(
                symbol.to_owned(),
                previous * (Decimal::ONE - alpha) + return_bps * alpha,
            );
        }
    }
    st.last_prices.insert(symbol.to_owned(), price);
}

/// Book quantity resting ahead of a new limit order on the same side: every
/// level priced at or better than the limit, including the level at the limit.
fn resting_ahead(book: &OrderBookState, req: &OrderRequest) -> Decimal {
    let (levels, limit) = match (req.side, req.limit_price) {
        (Side::Buy, Some(limit)) => (&book.bids, limit),
        (Side::Sell, Some(limit)) => (&book.asks, limit),
        _ => return Decimal::ZERO,
    };
    levels
        .iter()
        .filter(|level| match req.side {
            Side::Buy => level.price >= limit,
            Side::Sell => level.price <= limit,
        })
        .map(|level| level.quantity)
        .sum()
}

/// Slippage in bps for a marketable fill: the venue floor scaled by realized
/// volatility and by the share of top-of-book depth the fill consumed.
fn market_slippage_bps(
    st: &SimInner,
    symbol: &str,
    filled_qty: Decimal,
    top_depth: Decimal,
) -> Decimal {
    let base = st.fee_schedule.default_slippage_bps;
    if base <= Decimal::ZERO {
        return Decimal::ZERO;
    }
    let model = &st.slippage_model;
    let realized = st
        .realized_vol_bps
        .get(symbol)
        .copied()
        .unwrap_or_default()
        .min(Decimal::from(MAX_REALIZED_VOL_BPS));
    let volatility_term = if model.volatility_reference_bps > Decimal::ZERO {
        model.volatility_multiplier * realized / model.volatility_reference_bps
    } else {
        Decimal::ZERO
    };
    let depth_term = if top_depth > Decimal::ZERO {
        model.depth_multiplier * (filled_qty / top_depth).min(Decimal::ONE)
    } else {
        Decimal::ZERO
    };
    let multiple =
        (Decimal::ONE + volatility_term + depth_term).min(model.max_multiple.max(Decimal::ONE));
    base * multiple
}

fn mark_cancelled(st: &mut SimInner, oid: &str) {
    let event = if let Some(o) = st.orders.get_mut(oid) {
        if matches!(o.status, OrderStatus::Open | OrderStatus::PartiallyFilled) {
            o.status = OrderStatus::Cancelled;
            Some(CancelledOrder {
                broker_order_id: o.broker_order_id.clone(),
                client_order_id: o.req.client_order_id.clone(),
                symbol: o.req.symbol.clone(),
                side: o.req.side,
            })
        } else {
            None
        }
    } else {
        None
    };
    if let Some(event) = event {
        st.cancelled_orders.push(event);
    }
}

fn cancel_entries(st: &mut SimInner, symbol: Option<&str>) {
    let ids: Vec<_> = st
        .orders
        .iter()
        .filter(|(_, o)| {
            o.req.side == Side::Buy
                && symbol.is_none_or(|sym| o.req.symbol == sym)
                && matches!(o.status, OrderStatus::Open | OrderStatus::PartiallyFilled)
        })
        .map(|(id, _)| id.clone())
        .collect();
    for id in ids {
        mark_cancelled(st, &id);
    }
}

fn fresh_book(book: &OrderBookState, at: UtcTimestamp) -> bool {
    let age = at - book.timestamp;
    age >= Duration::zero()
        && age.num_seconds() < DailyControlsConfig::default().stale_feed_halt_seconds
}

/// Walk only displayed depth. A failed order must not consume liquidity.
fn try_fill_market_from_book(
    st: &mut SimInner,
    oid: &str,
    sym: &str,
    ts: UtcTimestamp,
) -> Option<PaperFill> {
    let ord = st.orders.get(oid)?.clone();
    let rem = ord.qty - ord.filled_qty;
    if !st.usable_depth(sym, ts) {
        if ord.req.time_in_force != TimeInForce::Gtc {
            mark_cancelled(st, oid);
        }
        return None;
    }
    let book = &st.books[sym];
    let levels = match ord.req.side {
        Side::Buy => &book.asks,
        Side::Sell => &book.bids,
    };
    let top_depth = levels.first().map_or(Decimal::ZERO, |level| level.quantity);
    let (walked_qty, base_px) = walk_book_partial_vwap(levels, rem);
    if walked_qty <= Decimal::ZERO
        || (walked_qty < rem && ord.req.time_in_force == TimeInForce::Fok)
    {
        if ord.req.time_in_force != TimeInForce::Gtc {
            mark_cancelled(st, oid);
        }
        return None;
    }

    let base_px = base_px?;
    let slip = market_slippage_bps(st, sym, walked_qty, top_depth) / Decimal::new(10_000, 0);
    let exec_price = match ord.req.side {
        Side::Buy => base_px.checked_mul(Decimal::ONE + slip),
        Side::Sell => base_px.checked_mul(Decimal::ONE - slip),
    };
    let Some(fill) =
        exec_price.and_then(|price| record_fill(st, oid, walked_qty, price, base_px, false, ts))
    else {
        mark_cancelled(st, oid);
        return None;
    };
    let book = st.books.get_mut(sym)?;
    consume_depth(book, ord.req.side, walked_qty);
    if walked_qty < rem && ord.req.time_in_force == TimeInForce::Ioc {
        mark_cancelled(st, oid);
    }
    Some(fill)
}

fn consume_depth(book: &mut OrderBookState, side: Side, walked_qty: Decimal) {
    let levels = match side {
        Side::Buy => &mut book.asks,
        Side::Sell => &mut book.bids,
    };
    let mut remaining = walked_qty;
    for level in levels.iter_mut() {
        let used = remaining.min(level.quantity);
        level.quantity -= used;
        remaining -= used;
        if remaining.is_zero() {
            break;
        }
    }
    levels.retain(|l| !l.quantity.is_zero());
}

fn try_fill_limit_on_trade(
    st: &mut SimInner,
    oid: &str,
    ts: UtcTimestamp,
    trade_price: Decimal,
    trade_qty: Decimal,
    already_filled: Decimal,
) -> Option<PaperFill> {
    let ord = st.orders.get(oid)?.clone();
    let book = st.books.get(&ord.req.symbol)?;
    if !st.usable_depth(&ord.req.symbol, ts) {
        if ts >= book.timestamp {
            mark_cancelled(st, oid);
        }
        return None;
    }
    let rem = ord.qty - ord.filled_qty;
    let limit = ord.req.limit_price?;
    let crosses = match ord.req.side {
        Side::Buy => trade_price <= limit,
        Side::Sell => trade_price >= limit,
    };
    if !crosses {
        return None;
    }

    // Queue position: the print first trades against the size that was resting
    // ahead of us. Only the volume left over can reach our order.
    let mut available = trade_qty;
    let ahead = ord.queue_ahead?;
    if ahead > Decimal::ZERO {
        let consumed = available.min(ahead);
        available -= consumed;
        if let Some(state) = st.orders.get_mut(oid) {
            state.queue_ahead = Some(ahead - consumed);
        }
    }
    if available <= Decimal::ZERO {
        return None;
    }
    let max_q = available * st.max_fill_fraction_of_trade - already_filled;
    let mut fill_qty = rem.min(max_q);
    if let Some(meta) = st.instruments.get(&ord.req.symbol) {
        fill_qty = fill_qty.round_dp_with_strategy(meta.lot_decimals, RoundingStrategy::ToZero);
    }
    if fill_qty <= Decimal::ZERO {
        return None;
    }
    let fill = record_fill(st, oid, fill_qty, limit, limit, true, ts);
    if fill.is_none() {
        mark_cancelled(st, oid);
    }
    fill
}

fn walk_book_partial_vwap(levels: &[BookLevel], target_qty: Decimal) -> (Decimal, Option<Decimal>) {
    if target_qty <= Decimal::ZERO {
        return (Decimal::ZERO, None);
    }
    let mut rem = target_qty;
    let mut walked = Decimal::ZERO;
    let mut cost = Decimal::ZERO;
    for lvl in levels {
        let take = rem.min(lvl.quantity);
        if take > Decimal::ZERO {
            let Some(total) = take
                .checked_mul(lvl.price)
                .and_then(|n| cost.checked_add(n))
            else {
                return (Decimal::ZERO, None);
            };
            cost = total;
            walked += take;
            rem -= take;
        }
        if rem <= Decimal::ZERO {
            break;
        }
    }
    if walked <= Decimal::ZERO {
        (Decimal::ZERO, None)
    } else {
        (walked, Some(cost / walked))
    }
}

fn record_fill(
    st: &mut SimInner,
    oid: &str,
    fill_qty: Decimal,
    exec_price: Decimal,
    base_price: Decimal,
    is_maker: bool,
    ts: DateTime<Utc>,
) -> Option<PaperFill> {
    let symbol = Symbol::parse(&st.orders.get(oid)?.req.symbol).ok()?;
    let gbp_fx_rate = st.rate(&symbol)?;
    let gbp_fx_source = if symbol.quote() == "GBP" {
        "native_gbp"
    } else {
        "paper_fx"
    };
    let ord = st.orders.get_mut(oid)?;
    let notional = fill_qty.checked_mul(exec_price)?;
    if notional <= Decimal::ZERO {
        return None;
    }
    let fee_bps = if is_maker {
        st.fee_schedule.maker_bps
    } else {
        st.fee_schedule.taker_bps
    };
    let fee_amount = (notional.checked_mul(fee_bps)? / Decimal::new(10_000, 0)).round_dp(8);
    let cash_notional = notional.checked_mul(gbp_fx_rate)?;
    let cash_fee = fee_amount.checked_mul(gbp_fx_rate)?;
    let slippage_gbp = (exec_price - base_price)
        .abs()
        .checked_mul(fill_qty)?
        .checked_mul(gbp_fx_rate)?;

    match ord.req.side {
        Side::Buy => {
            let total_debit = cash_notional.checked_add(cash_fee)?;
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
            st.quote_cash += cash_notional - cash_fee;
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
    let gbp_value = cash_notional.round_dp(4);

    let fill_id = if st.account_id.is_empty() {
        format!("pfill-{seq}")
    } else {
        format!("pfill-{}-{seq}", st.account_id)
    };

    let fill = PaperFill {
        fill_id,
        broker_order_id: ord.broker_order_id.clone(),
        client_order_id: ord.req.client_order_id.clone(),
        symbol: ord.req.symbol.clone(),
        side: ord.req.side,
        quantity: fill_qty,
        price: exec_price,
        slippage_gbp,
        fee_amount,
        fee_asset: symbol.quote().to_owned(),
        is_maker,
        filled_at_utc: ts,
        economics: FillEconomics {
            filled_at_utc: ts.to_rfc3339(),
            base_asset: symbol.base().to_owned(),
            quote_asset: symbol.quote().to_owned(),
            quantity: fill_qty.to_string(),
            fee_amount: fee_amount.to_string(),
            fee_asset: symbol.quote().to_owned(),
            gbp_value: gbp_value.to_string(),
            gbp_fx_rate: gbp_fx_rate.to_string(),
            gbp_fx_source: Some(gbp_fx_source.to_owned()),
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
        let mut st = self.lock_inner();
        if order.client_order_id.trim().is_empty() {
            return Err(BrokerError::Rejected(
                "client_order_id must not be empty".to_owned(),
            ));
        }

        if let Some(existing_oid) = st.client_id_index.get(&order.client_order_id) {
            let existing = st
                .orders
                .get(existing_oid)
                .ok_or_else(|| BrokerError::Rejected("corrupt idempotency index".to_owned()))?;
            if existing.req.symbol != order.symbol
                || existing.req.side != order.side
                || existing.req.order_type != order.order_type
                || existing.req.quantity != order.quantity
                || existing.req.limit_price != order.limit_price
                || existing.req.post_only != order.post_only
                || existing.req.time_in_force != order.time_in_force
            {
                return Err(BrokerError::Rejected(
                    "client_order_id conflict with different order parameters".to_owned(),
                ));
            }
            return Ok(OrderAck {
                broker_order_id: existing.broker_order_id.clone(),
                client_order_id: existing.req.client_order_id.clone(),
                status: existing.status,
            });
        }

        let symbol =
            Symbol::parse(&order.symbol).map_err(|e| BrokerError::Rejected(e.to_string()))?;
        if st.rate(&symbol).is_none() {
            return Err(BrokerError::Rejected(format!(
                "GBP conversion required for {symbol}"
            )));
        }
        let mut qty = Decimal::from_str(&order.quantity)
            .map_err(|e| BrokerError::Rejected(format!("invalid quantity: {e}")))?;
        if qty <= Decimal::ZERO {
            return Err(BrokerError::Rejected(
                "quantity must be positive".to_owned(),
            ));
        }

        let mut req = order.clone();
        if (req.order_type == OrderType::Market && (req.post_only || req.limit_price.is_some()))
            || (req.order_type == OrderType::Limit && req.time_in_force != TimeInForce::Gtc)
        {
            return Err(BrokerError::Rejected(
                "unsupported paper order flags".to_owned(),
            ));
        }
        if req.order_type == OrderType::Limit && req.limit_price.is_none() {
            return Err(BrokerError::Rejected(
                "limit order requires limit_price".to_owned(),
            ));
        }

        let ref_price = req.limit_price.or_else(|| {
            st.books
                .get(&req.symbol)
                .and_then(|b| match req.side {
                    Side::Buy => b.asks.first().map(|l| l.price),
                    Side::Sell => b.bids.first().map(|l| l.price),
                })
                .or_else(|| st.last_prices.get(&req.symbol).copied())
        });

        let reserved: Decimal = st
            .orders
            .values()
            .filter(|o| {
                o.req.symbol == req.symbol
                    && o.req.side == Side::Sell
                    && matches!(o.status, OrderStatus::Open | OrderStatus::PartiallyFilled)
            })
            .map(|o| o.qty - o.filled_qty)
            .sum();
        let available = st.inventory.get(&req.symbol).copied().unwrap_or_default() - reserved;
        if req.side == Side::Sell && qty > available {
            return Err(BrokerError::Rejected(format!(
                "sell qty {qty} exceeds available inventory {available}"
            )));
        }
        if req.side == Side::Buy && reserved > Decimal::ZERO {
            return Err(BrokerError::Rejected("exit already working".to_owned()));
        }
        // A paper-only, exact residual market close can liquidate dust from
        // partial fills. Never round a close above the remaining inventory.
        let close_residual =
            req.side == Side::Sell && req.order_type == OrderType::Market && qty == available;
        if let Some(meta) = st.instruments.get(&order.symbol) {
            if let Some(lp) = req.limit_price {
                req.limit_price = Some(lp.round_dp(meta.tick_decimals));
            }
            if !close_residual {
                qty = qty.round_dp_with_strategy(meta.lot_decimals, RoundingStrategy::ToZero);
                if qty <= Decimal::ZERO || qty < meta.order_min {
                    return Err(BrokerError::Rejected(format!(
                        "quantity {qty} below order_min {}",
                        meta.order_min
                    )));
                }
                if let Some(px) = req.limit_price.or(ref_price) {
                    if qty
                        .checked_mul(px)
                        .is_none_or(|value| value < meta.cost_min)
                    {
                        return Err(BrokerError::Rejected(format!(
                            "notional below cost_min {}",
                            meta.cost_min
                        )));
                    }
                }
            }
        }

        if req.limit_price.is_some_and(|price| price <= Decimal::ZERO) {
            return Err(BrokerError::Rejected(
                "limit price must be positive".to_owned(),
            ));
        }
        let created_at = req.created_at_utc.unwrap_or_else(Utc::now);
        if req.side == Side::Buy
            && st.books.contains_key(&req.symbol)
            && !st.usable_depth(&req.symbol, created_at)
        {
            return Err(BrokerError::Rejected(
                "entry requires timely depth".to_owned(),
            ));
        }
        if req.post_only && req.order_type == OrderType::Limit {
            let Some(book) = st.books.get(&req.symbol) else {
                return Err(BrokerError::Rejected(
                    "post_only limit requires an active order book".to_owned(),
                ));
            };
            if book.bids.is_empty() || book.asks.is_empty() {
                return Err(BrokerError::Rejected(
                    "post_only requires a two-sided book".to_owned(),
                ));
            }
            if let Some(limit) = req.limit_price {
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

        if req.side == Side::Sell {
            cancel_entries(&mut st, Some(&req.symbol));
        }
        let seq = st.next_seq;
        st.next_seq += 1;
        let oid = if st.account_id.is_empty() {
            format!("paper-{}-{seq}", st.venue_name)
        } else {
            format!("paper-{}-{}-{seq}", st.account_id, st.venue_name)
        };
        let eligible_at = created_at + st.latency;

        // A resting limit order joins the queue behind the size already
        // resting at or better than its price on its own side.
        let queue_ahead = if req.order_type == OrderType::Limit {
            st.books
                .get(&req.symbol)
                .map(|book| resting_ahead(book, &req))
        } else {
            None
        };
        let state = PaperOrderState {
            broker_order_id: oid.clone(),
            req: req.clone(),
            qty,
            filled_qty: Decimal::ZERO,
            queue_ahead,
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
        let mut st = self.lock_inner();
        let event = {
            let ord = st
                .orders
                .get_mut(broker_order_id)
                .ok_or_else(|| BrokerError::NotFound(broker_order_id.to_owned()))?;
            if matches!(
                ord.status,
                OrderStatus::Filled | OrderStatus::Cancelled | OrderStatus::Rejected
            ) {
                return Err(BrokerError::Rejected(format!(
                    "cannot cancel terminal order {broker_order_id}"
                )));
            }
            ord.status = OrderStatus::Cancelled;
            CancelledOrder {
                broker_order_id: ord.broker_order_id.clone(),
                client_order_id: ord.req.client_order_id.clone(),
                symbol: ord.req.symbol.clone(),
                side: ord.req.side,
            }
        };
        st.cancelled_orders.push(event);
        Ok(CancelAck {
            broker_order_id: broker_order_id.to_owned(),
            status: OrderStatus::Cancelled,
        })
    }

    fn open_orders(&self) -> Result<Vec<OpenOrder>, BrokerError> {
        let st = self.lock_inner();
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

#[cfg(test)]
mod portfolio_tests {
    use super::*;
    #[test]
    fn two_slots_cannot_use_the_same_depth_or_print_twice() {
        for maker in [true, false] {
            let brokers = [
                PaperFillBroker::new("a", 1000.into(), Default::default()),
                PaperFillBroker::new("b", 1000.into(), Default::default()),
            ];
            let now = Utc::now();
            let sym = Symbol::parse("BTC/GBP").unwrap();
            let book = MarketEvent::BookSnapshot {
                symbol: sym.clone(),
                timestamp: now,
                bids: vec![BookLevel {
                    price: 99.into(),
                    quantity: 2.into(),
                }],
                asks: vec![BookLevel {
                    price: 101.into(),
                    quantity: 1.into(),
                }],
                sequence: 1,
            };
            let print = MarketEvent::Trade {
                symbol: sym,
                timestamp: now + Duration::seconds(1),
                price: 100.into(),
                quantity: 2.into(),
                is_buyer_maker: true,
            };
            for broker in &brokers {
                broker.on_market_event(&book);
                let mut order = OrderRequest::market("order", "BTC/GBP", Side::Buy, "1");
                order.created_at_utc = Some(now);
                if maker {
                    order.order_type = OrderType::Limit;
                    order.limit_price = Some(100.into());
                    order.time_in_force = TimeInForce::Gtc;
                }
                broker.submit(&order).unwrap();
            }
            let mut used = Decimal::ZERO;
            for (i, broker) in brokers.iter().enumerate() {
                broker.on_portfolio_event(&print, &brokers[1 - i], &mut used, None);
            }
            assert_eq!(
                brokers
                    .iter()
                    .map(|b| b.position_qty("BTC/GBP"))
                    .sum::<Decimal>(),
                Decimal::ONE
            );
        }
    }

    #[test]
    fn future_depth_cannot_mature_or_fill_and_the_next_delta_can_resume() {
        let broker = PaperFillBroker::new("paper", 1000.into(), Default::default());
        let peer = PaperFillBroker::new("peer", 1000.into(), Default::default());
        let now = UtcTimestamp::from_timestamp(1_800_000_000, 0).unwrap();
        let at = |secs| now + Duration::seconds(secs);
        let sym = Symbol::parse("BTC/GBP").unwrap();
        let level = |price: i64| BookLevel {
            price: price.into(),
            quantity: 2.into(),
        };
        let feed = |event, received| {
            broker.on_portfolio_event(&event, &peer, &mut Decimal::default(), Some(received))
        };
        let tick = |time| MarketEvent::Tick {
            symbol: sym.clone(),
            timestamp: at(time),
            bid: 99.into(),
            ask: 101.into(),
            last: 100.into(),
        };
        let depth = |seq, time| MarketEvent::BookDelta {
            symbol: sym.clone(),
            timestamp: at(time),
            sequence: seq,
            bids: vec![level(99)],
            asks: vec![],
        };
        let bid = |id, time| {
            let mut order = OrderRequest::market(id, "BTC/GBP", Side::Buy, "1");
            order.created_at_utc = Some(at(time));
            order.order_type = OrderType::Limit;
            order.post_only = true;
            order.limit_price = Some(100.into());
            order.time_in_force = TimeInForce::Gtc;
            order
        };
        feed(
            MarketEvent::BookSnapshot {
                symbol: sym.clone(),
                timestamp: at(0),
                sequence: 1,
                bids: vec![level(99)],
                asks: vec![level(101)],
            },
            at(0),
        );
        broker.submit(&bid("working", 0)).unwrap();
        feed(depth(2, 2), at(1));
        feed(tick(3), at(3));
        let trade = MarketEvent::Trade {
            symbol: sym.clone(),
            timestamp: at(4),
            price: 100.into(),
            quantity: 2.into(),
            is_buyer_maker: true,
        };
        assert!(
            feed(trade, at(4)).is_empty(),
            "future book let a maker fill"
        );
        assert!(broker.open_orders().unwrap().is_empty());
        assert!(broker.submit(&bid("quarantined", 4)).is_err());
        feed(depth(3, 5), at(5));
        assert!(broker.submit(&bid("resumed", 5)).is_ok());
        let trade = MarketEvent::Trade {
            symbol: sym.clone(),
            timestamp: at(6),
            price: 100.into(),
            quantity: 2.into(),
            is_buyer_maker: true,
        };
        assert_eq!(feed(trade, at(6)).len(), 1);
        let exit = |id, time| {
            let mut order = OrderRequest::market(id, "BTC/GBP", Side::Sell, "1");
            order.created_at_utc = Some(at(time));
            order
        };
        feed(depth(4, 8), at(7));
        broker.submit(&exit("protect", 8)).unwrap();
        assert!(feed(tick(9), at(9)).is_empty());
        assert_eq!(broker.position_qty(sym.as_str()), Decimal::ONE);
        // The unfilled IOC can be retried while depth is quarantined.
        broker.submit(&exit("retry", 9)).unwrap();
        feed(depth(5, 10), at(10));
        assert_eq!(feed(tick(11), at(11)).len(), 1);
        assert_eq!(broker.position_qty(sym.as_str()), Decimal::ZERO);
    }
}
