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
        created_at_utc: time(4) - chrono::Duration::minutes(5),
        status: OrderStatus::Open,
    };
    brk.rehydrate(1000.into(), Default::default(), vec![resting], 2);
    assert!(brk.on_market_event(&print(1, true, 4)).is_empty());
    brk.on_market_event(&book());
    assert!(brk.on_market_event(&print(2, true, 2)).is_empty());
    brk.expire_entries(time(3));
    assert_eq!(
        brk.on_market_event(&print(3, true, 2))[0].quantity,
        Decimal::ONE
    );

    // Neither a restart nor the partial fill gives the remainder a new deadline.
    brk.expire_entries(time(4));
    assert!(brk.open_orders().unwrap().is_empty());
    assert_eq!(brk.take_cancelled_orders()[0].client_order_id, "entry");
    assert!(brk.on_market_event(&print(5, true, 4)).is_empty());
    assert_eq!(brk.position_qty("BTC/GBP"), Decimal::ONE);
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

#[test]
fn maker_buy_requires_a_seller_and_shares_print_volume_with_other_orders() {
    let brk = broker();
    brk.submit(&limit("a")).unwrap();
    brk.submit(&limit("b")).unwrap();
    assert!(brk.on_market_event(&print(2, false, 4)).is_empty());
    let fills = brk.on_market_event(&print(3, true, 6));
    assert_eq!(fills.len(), 2);
    assert_eq!(fills[0].quantity, Decimal::TWO);
    assert_eq!(fills[1].quantity, Decimal::ONE);
    let mut tiny = print(4, true, 1);
    if let MarketEvent::Trade { quantity, .. } = &mut tiny {
        *quantity = Decimal::new(2, 10);
    }
    assert_eq!(brk.on_market_event(&tiny)[0].quantity, Decimal::new(1, 10));
}

#[test]
fn market_orders_use_each_level_once_and_wait_for_new_depth() {
    let brk = broker();
    brk.submit(&market("a", Side::Buy, "0.7")).unwrap();
    brk.submit(&market("b", Side::Buy, "1")).unwrap();
    let fills = brk.on_market_event(&print(2, false, 100));
    assert_eq!(fills.len(), 2);
    assert_eq!(fills[0].quantity, Decimal::new(7, 1));
    assert_eq!(fills[1].quantity, Decimal::new(3, 1));
    brk.submit(&market("c", Side::Buy, "1")).unwrap();
    assert!(brk.on_market_event(&print(3, false, 100)).is_empty());
    assert_eq!(brk.take_cancelled_orders().len(), 2);
    brk.on_market_event(&MarketEvent::BookDelta {
        symbol: symbol(),
        timestamp: time(4),
        sequence: 2,
        bids: vec![],
        asks: vec![level(101, 1)],
    });
    let mut next = market("d", Side::Buy, "1");
    next.created_at_utc = Some(time(4));
    brk.submit(&next).unwrap();
    assert_eq!(
        brk.on_market_event(&print(5, false, 1))[0].quantity,
        Decimal::ONE
    );
}

#[test]
fn a_tick_or_historical_print_is_not_executable_market_depth() {
    let brk = PaperFillBroker::new("paper", Decimal::from(10000), VenueFeeSchedule::default());
    for (n, event) in [
        MarketEvent::Tick {
            symbol: symbol(),
            timestamp: time(2),
            bid: 99.into(),
            ask: 101.into(),
            last: 100.into(),
        },
        print(3, false, 100),
    ]
    .iter()
    .enumerate()
    {
        brk.submit(&market(&format!("buy{n}"), Side::Buy, "1"))
            .unwrap();
        assert!(brk.on_market_event(event).is_empty());
        assert!(brk.open_orders().unwrap().is_empty());
    }
}

#[test]
fn unknown_fx_and_failed_debits_do_not_leave_working_orders() {
    let brk = broker();
    let mut buy = market("usd", Side::Buy, "1");
    buy.symbol = "BTC/USD".into();
    assert!(brk.submit(&buy).is_err());
    brk.set_gbp_fx_rate(Decimal::ZERO);
    assert!(brk.submit(&buy).is_err());
    brk.set_gbp_fx_rate(Decimal::new(8, 1));
    buy.symbol = "BTC/EUR".into();
    assert!(brk.submit(&buy).is_err());

    let poor = PaperFillBroker::new("paper", Decimal::ONE, VenueFeeSchedule::default());
    poor.on_market_event(&book());
    poor.submit(&market("poor", Side::Buy, "1")).unwrap();
    assert!(poor.on_market_event(&print(3, false, 1)).is_empty());
    assert!(poor.open_orders().unwrap().is_empty());
    assert_eq!(poor.take_cancelled_orders().len(), 1);
}

#[test]
fn pause_cancels_entries_without_removing_working_exits() {
    let brk = broker();
    brk.submit(&limit("pause")).unwrap();
    brk.cancel_entries(None);
    brk.cancel_entries(None);
    assert_eq!(brk.take_cancelled_orders().len(), 1);
    assert!(brk.on_market_event(&print(3, true, 4)).is_empty());
    brk.submit(&market("reopen", Side::Buy, "1")).unwrap();
    brk.on_market_event(&print(4, false, 1));
    brk.submit(&market("reduce", Side::Sell, "1")).unwrap();
    brk.cancel_entries(Some("BTC/GBP"));
    assert_eq!(brk.open_orders().unwrap()[0].side, Side::Sell);
}

#[test]
fn a_repeat_print_cannot_fill_the_same_partial_entry_again() {
    let brk = broker();
    brk.submit(&limit("a")).unwrap();
    assert_eq!(brk.on_market_event(&print(2, true, 2)).len(), 1);
    assert!(brk.on_market_event(&print(2, true, 2)).is_empty());
    assert_eq!(brk.position_qty("BTC/GBP"), Decimal::ONE);
}

#[test]
fn stale_depth_and_one_sided_books_cannot_authorize_new_fills() {
    let brk = broker();
    brk.submit(&market("old", Side::Buy, "1")).unwrap();
    assert!(brk.on_market_event(&print(86400, false, 10)).is_empty());
    assert!(brk.open_orders().unwrap().is_empty());

    let mut no_asks = book();
    if let MarketEvent::BookSnapshot {
        asks,
        sequence,
        timestamp,
        ..
    } = &mut no_asks
    {
        asks.clear();
        *sequence = 2;
        *timestamp = time(86401);
    }
    brk.on_market_event(&no_asks);
    let mut order = limit("unchecked");
    order.created_at_utc = Some(time(86401));
    assert!(brk.submit(&order).is_err());
}

#[test]
fn stale_and_out_of_order_book_updates_do_not_create_fills() {
    let brk = broker();
    brk.submit(&market("a", Side::Buy, "1")).unwrap();
    brk.on_market_event(&MarketEvent::BookDelta {
        symbol: symbol(),
        timestamp: time(2),
        sequence: 3,
        bids: vec![],
        asks: vec![level(101, 100)],
    });
    assert!(brk.on_market_event(&print(3, false, 100)).is_empty());
    assert_eq!(brk.take_cancelled_orders().len(), 1);
}

#[test]
fn a_new_post_only_bid_requires_timely_depth_at_submission() {
    let limit_age = ballast_engine::risk::DailyControlsConfig::default().stale_feed_halt_seconds;
    let mut order = limit("expired");
    for at in [time(0), time(1 + limit_age)] {
        order.created_at_utc = Some(at);
        assert!(broker().submit(&order).is_err(), "unusable depth at {at}");
    }
    order.created_at_utc = Some(time(1 + limit_age) - chrono::Duration::nanoseconds(1));
    assert!(broker().submit(&order).is_ok());
}
