use ballast_engine::paper_broker::{PaperFillBroker, RehydratedOrder, VenueFeeSchedule};
use ballast_engine::{
    BookLevel, Broker, FeedStatus, InstrumentMeta, MarketEvent, OrderRequest, OrderStatus,
    OrderType, Side, Symbol, TimeInForce,
};
use chrono::{TimeZone, Utc};
use rust_decimal::Decimal;

fn time(seconds: i64) -> chrono::DateTime<Utc> {
    Utc.timestamp_opt(seconds, 0).unwrap()
}
fn symbol() -> Symbol {
    Symbol::parse("BTC/GBP").unwrap()
}
fn level(price: i64, quantity: i64) -> BookLevel {
    BookLevel {
        price: price.into(),
        quantity: quantity.into(),
    }
}
fn book() -> MarketEvent {
    MarketEvent::BookSnapshot {
        symbol: symbol(),
        timestamp: time(1),
        sequence: 1,
        bids: vec![level(99, 2)],
        asks: vec![level(101, 1)],
    }
}
fn print(t: i64, buyer_maker: bool, qty: i64) -> MarketEvent {
    MarketEvent::Trade {
        symbol: symbol(),
        timestamp: time(t),
        price: Decimal::from(99),
        quantity: qty.into(),
        is_buyer_maker: buyer_maker,
    }
}
fn broker() -> PaperFillBroker {
    let broker = PaperFillBroker::new("paper", Decimal::from(10000), VenueFeeSchedule::default());
    broker.on_market_event(&book());
    broker
}
fn market(id: &str, side: Side, qty: &str) -> OrderRequest {
    let mut req = OrderRequest::market(id, "BTC/GBP", side, qty);
    req.created_at_utc = Some(time(1));
    req
}
fn limit(id: &str) -> OrderRequest {
    OrderRequest {
        order_type: OrderType::Limit,
        limit_price: Some(100.into()),
        post_only: true,
        time_in_force: TimeInForce::Gtc,
        ..market(id, Side::Buy, "2")
    }
}

#[test]
fn an_exit_cancels_partial_entries_and_reserves_the_inventory() {
    let brk = broker();
    brk.submit(&limit("entry")).unwrap();
    assert_eq!(
        brk.on_market_event(&print(2, true, 2))[0].quantity,
        Decimal::ONE
    );
    let mut exit = market("exit", Side::Sell, "1");
    exit.created_at_utc = Some(time(2));
    brk.submit(&exit).unwrap();
    assert_eq!(brk.take_cancelled_orders().len(), 1);
    assert!(brk.submit(&market("second", Side::Sell, "1")).is_err());
    assert!(brk.submit(&limit("new_entry")).is_err());
    let fills = brk.on_market_event(&print(3, true, 2));
    assert_eq!(fills.len(), 1);
    assert_eq!(fills[0].side, Side::Sell);
    assert!(brk.open_orders().unwrap().is_empty());
    assert_eq!(brk.position_qty("BTC/GBP"), Decimal::ZERO);
}

#[test]
fn feed_loss_invalidates_depth_and_cancels_open_buys() {
    let brk = broker();
    brk.submit(&limit("entry")).unwrap();
    brk.on_market_event(&MarketEvent::Status {
        timestamp: time(2),
        status: FeedStatus::Stale,
        detail: String::new(),
    });
    assert!(brk.open_orders().unwrap().is_empty());
    assert!(brk.submit(&limit("again")).is_err());
    assert!(brk.on_market_event(&print(3, true, 4)).is_empty());
}

#[test]
fn a_restarted_limit_waits_for_a_snapshot_then_rejoins_the_queue() {
    let brk = broker();
    let resting = RehydratedOrder {
        account_id: "acct".into(),
        broker_order_id: "order-1".into(),
        client_order_id: "entry".into(),
        symbol: "BTC/GBP".into(),
        side: Side::Buy,
        order_type: OrderType::Limit,
        time_in_force: TimeInForce::Gtc,
        quantity: Decimal::TWO,
        filled_quantity: Decimal::ZERO,
        limit_price: Some(99.into()),
        post_only: true,
        created_at_utc: time(0),
        status: OrderStatus::Open,
    };
    brk.rehydrate(1000.into(), Default::default(), vec![resting], 2);
    assert!(brk.on_market_event(&print(1, true, 4)).is_empty());
    brk.on_market_event(&book());
    assert!(brk.on_market_event(&print(2, true, 2)).is_empty());
    assert_eq!(
        brk.on_market_event(&print(3, true, 2))[0].quantity,
        Decimal::ONE
    );
}

#[test]
fn the_last_sell_can_close_partial_fill_dust_without_shorting() {
    let brk = broker();
    brk.register_instrument(InstrumentMeta {
        symbol: symbol(),
        order_min: Decimal::ONE,
        cost_min: Decimal::from(50),
        tick_decimals: 2,
        lot_decimals: 2,
    });
    brk.rehydrate(
        1000.into(),
        [("BTC/GBP".to_owned(), Decimal::new(5, 3))].into(),
        vec![],
        1,
    );
    brk.on_market_event(&book());
    assert!(brk.submit(&market("dust-buy", Side::Buy, "0.005")).is_err());
    assert!(brk.submit(&market("short", Side::Sell, "0.006")).is_err());
    brk.submit(&market("close", Side::Sell, "0.005")).unwrap();
    assert_eq!(
        brk.on_market_event(&print(2, false, 2))[0].quantity,
        Decimal::new(5, 3)
    );
    assert_eq!(brk.position_qty("BTC/GBP"), Decimal::ZERO);
}
