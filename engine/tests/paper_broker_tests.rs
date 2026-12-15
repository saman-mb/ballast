#[path = "support/paper_depth.rs"]
mod paper_depth;

use ballast_engine::paper_broker::{PaperFillBroker, VenueFeeSchedule};
use ballast_engine::{
    BookLevel, Broker, BrokerError, InstrumentMeta, MarketEvent, OrderRequest, OrderStatus,
    OrderType, Side, Symbol, TimeInForce,
};
use chrono::{Duration, TimeZone, Utc};
use proptest::prelude::*;
use rust_decimal::Decimal;
use std::str::FromStr;

#[test]
fn paper_broker_no_look_ahead_and_l2_market_walk_with_slippage() {
    let broker = PaperFillBroker::new(
        "kraken",
        Decimal::new(100_000, 0),
        VenueFeeSchedule::default(),
    );
    broker.set_latency_ms(0);
    let sym = Symbol::parse("BTC/GBP").unwrap();
    let t0 = Utc.with_ymd_and_hms(2026, 12, 12, 18, 0, 0).unwrap();

    broker.on_market_event(&MarketEvent::BookSnapshot {
        symbol: sym.clone(),
        timestamp: t0,
        bids: vec![BookLevel {
            price: Decimal::new(9990, 0),
            quantity: Decimal::new(10, 0),
        }],
        asks: vec![
            BookLevel {
                price: Decimal::new(10_000, 0),
                quantity: Decimal::new(1, 0),
            },
            BookLevel {
                price: Decimal::new(10_100, 0),
                quantity: Decimal::new(2, 0),
            },
        ],
        sequence: 1,
    });

    let mut req = OrderRequest::market("cid-1", "BTC/GBP", Side::Buy, "2");
    req.created_at_utc = Some(t0);
    let ack = broker.submit(&req).unwrap();
    assert_eq!(ack.status, OrderStatus::Open);

    // Same timestamp as signal candle -> MUST NOT fill (no look-ahead).
    let fills_same = broker.on_market_event(&MarketEvent::Tick {
        symbol: sym.clone(),
        timestamp: t0,
        bid: Decimal::new(9990, 0),
        ask: Decimal::new(10_000, 0),
        last: Decimal::new(10_000, 0),
    });
    assert!(fills_same.is_empty());

    // Even when a tiny Trade arrives first, market order MUST walk L2 depth + slippage (not fill at raw trade price).
    let fills_next = broker.on_market_event(&MarketEvent::Trade {
        symbol: sym,
        timestamp: t0 + Duration::seconds(1),
        price: Decimal::new(9995, 0),
        quantity: Decimal::new(1, 3),
        is_buyer_maker: false,
    });
    assert_eq!(fills_next.len(), 1);
    assert!(fills_next[0].price > Decimal::new(10_050, 0));
    assert!(fills_next[0].fee_amount > Decimal::ZERO);
    assert_eq!(broker.position_qty("BTC/GBP"), Decimal::new(2, 0));

    // Terminal order cannot be cancelled.
    assert!(matches!(
        broker.cancel(&ack.broker_order_id),
        Err(BrokerError::Rejected(_))
    ));
}

#[test]
fn paper_broker_tif_fok_and_ioc_respect_available_depth() {
    let broker = PaperFillBroker::new(
        "kraken",
        Decimal::new(100_000, 0),
        VenueFeeSchedule::default(),
    );
    broker.set_latency_ms(0);
    let sym = Symbol::parse("BTC/GBP").unwrap();
    let t0 = Utc.with_ymd_and_hms(2026, 12, 12, 18, 0, 0).unwrap();

    broker.on_market_event(&MarketEvent::BookSnapshot {
        symbol: sym.clone(),
        timestamp: t0,
        bids: vec![],
        asks: vec![BookLevel {
            price: Decimal::new(10_000, 0),
            quantity: Decimal::new(1, 0),
        }],
        sequence: 1,
    });

    let mut fok = OrderRequest::market("cid-fok", "BTC/GBP", Side::Buy, "2");
    fok.time_in_force = TimeInForce::Fok;
    fok.created_at_utc = Some(t0);
    broker.submit(&fok).unwrap();
    let fills_fok = broker.on_market_event(&MarketEvent::Tick {
        symbol: sym.clone(),
        timestamp: t0 + Duration::seconds(1),
        bid: Decimal::new(9990, 0),
        ask: Decimal::new(10_000, 0),
        last: Decimal::new(10_000, 0),
    });
    assert!(fills_fok.is_empty());
    assert!(broker.open_orders().unwrap().is_empty());

    let mut ioc = OrderRequest::market("cid-ioc", "BTC/GBP", Side::Buy, "2");
    ioc.time_in_force = TimeInForce::Ioc;
    ioc.created_at_utc = Some(t0);
    broker.submit(&ioc).unwrap();
    let fills_ioc = broker.on_market_event(&MarketEvent::Tick {
        symbol: sym,
        timestamp: t0 + Duration::seconds(2),
        bid: Decimal::new(9990, 0),
        ask: Decimal::new(10_000, 0),
        last: Decimal::new(10_000, 0),
    });
    assert_eq!(fills_ioc.len(), 1);
    assert_eq!(fills_ioc[0].quantity, Decimal::new(1, 0));
    assert!(broker.open_orders().unwrap().is_empty());
}

#[test]
fn paper_broker_limit_trade_through_latency_partial_post_only_and_idempotency() {
    let broker = PaperFillBroker::new(
        "kraken",
        Decimal::new(100_000, 0),
        VenueFeeSchedule::default(),
    );
    broker.set_latency_ms(100);
    let sym = Symbol::parse("BTC/GBP").unwrap();
    let t0 = Utc.with_ymd_and_hms(2026, 12, 12, 18, 0, 0).unwrap();

    // Post-only with no book snapshot is rejected.
    let no_book = OrderRequest {
        client_order_id: "cid-nobook".to_owned(),
        symbol: "BTC/GBP".to_owned(),
        side: Side::Buy,
        order_type: OrderType::Limit,
        time_in_force: TimeInForce::Gtc,
        quantity: "1".to_owned(),
        limit_price: Some(Decimal::new(9995, 0)),
        post_only: true,
        created_at_utc: Some(t0),
    };
    assert!(matches!(
        broker.submit(&no_book),
        Err(BrokerError::Rejected(_))
    ));

    broker.on_market_event(&MarketEvent::BookSnapshot {
        symbol: sym.clone(),
        timestamp: t0,
        bids: vec![BookLevel {
            price: Decimal::new(9990, 0),
            quantity: Decimal::new(5, 0),
        }],
        asks: vec![BookLevel {
            price: Decimal::new(10_000, 0),
            quantity: Decimal::new(5, 0),
        }],
        sequence: 1,
    });

    // Post-only crossing ask is rejected.
    let crossing = OrderRequest {
        client_order_id: "cid-post-fail".to_owned(),
        symbol: "BTC/GBP".to_owned(),
        side: Side::Buy,
        order_type: OrderType::Limit,
        time_in_force: TimeInForce::Gtc,
        quantity: "1".to_owned(),
        limit_price: Some(Decimal::new(10_000, 0)),
        post_only: true,
        created_at_utc: Some(t0),
    };
    assert!(matches!(
        broker.submit(&crossing),
        Err(BrokerError::Rejected(_))
    ));

    // Valid maker limit at 9995.
    let maker = OrderRequest {
        client_order_id: "cid-maker".to_owned(),
        symbol: "BTC/GBP".to_owned(),
        side: Side::Buy,
        order_type: OrderType::Limit,
        time_in_force: TimeInForce::Gtc,
        quantity: "1".to_owned(),
        limit_price: Some(Decimal::new(9995, 0)),
        post_only: true,
        created_at_utc: Some(t0),
    };
    let ack1 = broker.submit(&maker).unwrap();
    let ack2 = broker.submit(&maker).unwrap();
    assert_eq!(ack1.broker_order_id, ack2.broker_order_id);

    // Mismatched params with same client_order_id -> rejected.
    let mut conflict = maker.clone();
    conflict.quantity = "2".to_owned();
    assert!(matches!(
        broker.submit(&conflict),
        Err(BrokerError::Rejected(_))
    ));

    // Before latency (50ms < 100ms) -> no fill.
    let early = broker.on_market_event(&MarketEvent::Trade {
        symbol: sym.clone(),
        timestamp: t0 + Duration::milliseconds(50),
        price: Decimal::new(9990, 0),
        quantity: Decimal::new(1, 0),
        is_buyer_maker: true,
    });
    assert!(early.is_empty());

    // After latency, trade size 1.0 * 0.5 max fraction -> partial fill of 0.5.
    let partial = broker.on_market_event(&MarketEvent::Trade {
        symbol: sym,
        timestamp: t0 + Duration::milliseconds(150),
        price: Decimal::new(9990, 0),
        quantity: Decimal::new(1, 0),
        is_buyer_maker: true,
    });
    assert_eq!(partial.len(), 1);
    assert_eq!(partial[0].quantity, Decimal::new(5, 1));
    assert!(partial[0].is_maker);
    assert_eq!(broker.open_orders().unwrap().len(), 1);
}

#[test]
fn paper_broker_enforces_instrument_minimums_and_long_only_inventory() {
    let broker = PaperFillBroker::new(
        "kraken",
        Decimal::new(10_000, 0),
        VenueFeeSchedule::default(),
    );
    let sym = Symbol::parse("BTC/GBP").unwrap();
    broker.register_instrument(InstrumentMeta {
        symbol: sym.clone(),
        order_min: Decimal::from_str("0.001").unwrap(),
        cost_min: Decimal::new(100, 0),
        tick_decimals: 1,
        lot_decimals: 4,
    });
    broker.on_market_event(&MarketEvent::Tick {
        symbol: sym,
        timestamp: Utc::now(),
        bid: Decimal::new(10_000, 0),
        ask: Decimal::new(10_010, 0),
        last: Decimal::new(10_005, 0),
    });

    let too_small = OrderRequest::market("cid-small", "BTC/GBP", Side::Buy, "0.0005");
    assert!(matches!(
        broker.submit(&too_small),
        Err(BrokerError::Rejected(_))
    ));

    // Market order below cost_min (0.005 * 10010 = 50.05 < 100) rejected.
    let below_cost = OrderRequest::market("cid-cost", "BTC/GBP", Side::Buy, "0.005");
    assert!(matches!(
        broker.submit(&below_cost),
        Err(BrokerError::Rejected(_))
    ));

    let short_sell = OrderRequest::market("cid-short", "BTC/GBP", Side::Sell, "0.01");
    assert!(matches!(
        broker.submit(&short_sell),
        Err(BrokerError::Rejected(_))
    ));
}

proptest! {
    #[test]
    fn prop_idempotent_submit_and_non_negative_fee_and_inventory(qty_millis in 1u64..100u64) {
        let broker = PaperFillBroker::new("kraken", Decimal::new(1_000_000, 0), VenueFeeSchedule::default());
        broker.set_latency_ms(0);
        let qty = Decimal::new(qty_millis as i64, 3);
        let t0 = Utc.with_ymd_and_hms(2026, 12, 12, 18, 0, 0).unwrap();
        broker.on_market_event(&paper_depth::snapshot("BTC/GBP", t0, 1000, 1001));
        let mut req = OrderRequest::market("same-id", "BTC/GBP", Side::Buy, qty.to_string());
        req.created_at_utc = Some(t0);

        let a1 = broker.submit(&req).unwrap();
        let a2 = broker.submit(&req).unwrap();
        prop_assert_eq!(a1.broker_order_id, a2.broker_order_id);

        let fills = broker.on_market_event(&MarketEvent::Tick {
            symbol: Symbol::parse("BTC/GBP").unwrap(),
            timestamp: t0 + Duration::seconds(1),
            bid: Decimal::new(1000, 0),
            ask: Decimal::new(1001, 0),
            last: Decimal::new(1000, 0),
        });
        prop_assert_eq!(fills.len(), 1);
        prop_assert!(fills[0].fee_amount >= Decimal::ZERO);
        prop_assert!(broker.position_qty("BTC/GBP") >= Decimal::ZERO);
    }
}

#[test]
fn tick_lot_rounding_cost_min_and_open_cancel_happy_path() {
    use ballast_engine::broker::{Broker, OrderRequest, OrderStatus, OrderType, TimeInForce};
    use ballast_engine::domain::{BookLevel, InstrumentMeta, MarketEvent, Symbol};
    use ballast_engine::paper_broker::{PaperFillBroker, VenueFeeSchedule};
    use ballast_engine::signal::Side;
    use chrono::Utc;
    use rust_decimal::Decimal;
    use std::str::FromStr;

    let sym = Symbol::parse("BTC/GBP").unwrap();
    let broker = PaperFillBroker::new_for_account(
        "strategy_a",
        "kraken",
        Decimal::new(1000, 0),
        VenueFeeSchedule::default(),
    );
    broker.set_latency_ms(0);
    broker.register_instrument(InstrumentMeta {
        symbol: sym.clone(),
        order_min: Decimal::new(1, 4),
        cost_min: Decimal::new(10, 0),
        tick_decimals: 1,
        lot_decimals: 3,
    });

    let t0 = Utc::now();
    broker.on_market_event(&MarketEvent::BookSnapshot {
        symbol: sym.clone(),
        timestamp: t0,
        bids: vec![BookLevel {
            price: Decimal::new(49_990, 0),
            quantity: Decimal::ONE,
        }],
        asks: vec![BookLevel {
            price: Decimal::new(50_000, 0),
            quantity: Decimal::ONE,
        }],
        sequence: 1,
    });

    // Market order below cost_min (£10) rejected.
    let small_mkt = OrderRequest {
        client_order_id: "c-small".to_owned(),
        symbol: "BTC/GBP".to_owned(),
        side: Side::Buy,
        order_type: OrderType::Market,
        time_in_force: TimeInForce::Ioc,
        quantity: "0.0001".to_owned(),
        limit_price: None,
        post_only: false,
        created_at_utc: Some(t0),
    };
    assert!(broker.submit(&small_mkt).is_err());

    // Limit order rounded to tick_decimals=1, lot_decimals=3, then cancelled before trade.
    let lim = OrderRequest {
        client_order_id: "c-lim-cancel".to_owned(),
        symbol: "BTC/GBP".to_owned(),
        side: Side::Buy,
        order_type: OrderType::Limit,
        time_in_force: TimeInForce::Gtc,
        quantity: "0.012345".to_owned(),
        limit_price: Some(Decimal::from_str("49900.16").unwrap()),
        post_only: true,
        created_at_utc: Some(t0),
    };
    let ack = broker.submit(&lim).unwrap();
    assert_eq!(ack.status, OrderStatus::Open);

    // The resting order must match the instrument's lot and tick steps, not the
    // raw off-step quantities submitted by the caller.
    let open = broker.open_orders().unwrap();
    assert_eq!(open.len(), 1);
    let resting = &open[0];
    let expected_qty = Decimal::from_str("0.012").unwrap();
    let expected_price = Decimal::from_str("49900.2").unwrap();
    assert_eq!(
        resting.quantity, expected_qty,
        "quantity must be lot-rounded"
    );
    assert_eq!(
        resting.limit_price,
        Some(expected_price),
        "limit price must be tick-rounded"
    );
    assert_eq!(resting.quantity % Decimal::new(1, 3), Decimal::ZERO);
    assert_eq!(
        resting.limit_price.unwrap() % Decimal::new(1, 1),
        Decimal::ZERO
    );
    assert_ne!(resting.quantity, Decimal::from_str("0.012345").unwrap());
    assert_ne!(
        resting.limit_price,
        Some(Decimal::from_str("49900.16").unwrap())
    );

    let cancel_ack = broker.cancel(&ack.broker_order_id).unwrap();
    assert_eq!(cancel_ack.status, OrderStatus::Cancelled);

    // Subsequent trade-through must NOT fill cancelled order.
    let fills = broker.on_market_event(&MarketEvent::Trade {
        symbol: sym,
        timestamp: t0 + chrono::Duration::seconds(1),
        price: Decimal::new(49_000, 0),
        quantity: Decimal::ONE,
        is_buyer_maker: true,
    });
    assert!(fills.is_empty());
}

#[test]
fn paper_broker_reports_ioc_zero_fill_and_remainder_cancellations() {
    let broker = PaperFillBroker::new(
        "kraken",
        Decimal::new(100_000, 0),
        VenueFeeSchedule::default(),
    );
    broker.set_latency_ms(0);
    let sym = Symbol::parse("BTC/GBP").unwrap();
    let t0 = Utc.with_ymd_and_hms(2026, 12, 12, 18, 0, 0).unwrap();

    // Zero-fill IOC against an empty bid/ask side cancels and is reported.
    broker.on_market_event(&MarketEvent::BookSnapshot {
        symbol: sym.clone(),
        timestamp: t0,
        bids: vec![],
        asks: vec![],
        sequence: 1,
    });
    let mut zero_req = OrderRequest::market("cid-zero", "BTC/GBP", Side::Buy, "1");
    zero_req.created_at_utc = Some(t0);
    let zero_ack = broker.submit(&zero_req).unwrap();
    let zero_fills = broker.on_market_event(&MarketEvent::Tick {
        symbol: sym.clone(),
        timestamp: t0 + Duration::seconds(1),
        bid: Decimal::new(9990, 0),
        ask: Decimal::new(10_000, 0),
        last: Decimal::new(10_000, 0),
    });
    assert!(zero_fills.is_empty());
    let cancels = broker.take_cancelled_orders();
    assert_eq!(cancels.len(), 1);
    assert_eq!(cancels[0].broker_order_id, zero_ack.broker_order_id);
    assert_eq!(cancels[0].client_order_id, "cid-zero");
    assert_eq!(cancels[0].symbol, "BTC/GBP");
    assert_eq!(cancels[0].side, Side::Buy);
    assert!(broker.take_cancelled_orders().is_empty());

    // IOC partial fill publishes the remainder cancellation too.
    broker.on_market_event(&MarketEvent::BookSnapshot {
        symbol: sym.clone(),
        timestamp: t0 + Duration::seconds(2),
        bids: vec![BookLevel {
            price: Decimal::new(9_990, 0),
            quantity: Decimal::new(1, 0),
        }],
        asks: vec![BookLevel {
            price: Decimal::new(10_000, 0),
            quantity: Decimal::new(1, 0),
        }],
        sequence: 2,
    });
    let mut rem_req = OrderRequest::market("cid-rem", "BTC/GBP", Side::Buy, "2");
    rem_req.created_at_utc = Some(t0 + Duration::seconds(2));
    let rem_ack = broker.submit(&rem_req).unwrap();
    let rem_fills = broker.on_market_event(&MarketEvent::Tick {
        symbol: sym,
        timestamp: t0 + Duration::seconds(3),
        bid: Decimal::new(9_990, 0),
        ask: Decimal::new(10_000, 0),
        last: Decimal::new(10_000, 0),
    });
    assert_eq!(rem_fills.len(), 1);
    assert_eq!(rem_fills[0].quantity, Decimal::new(1, 0));
    let cancels = broker.take_cancelled_orders();
    assert_eq!(cancels.len(), 1);
    assert_eq!(cancels[0].broker_order_id, rem_ack.broker_order_id);
    assert_eq!(cancels[0].client_order_id, "cid-rem");
}

#[test]
fn paper_broker_default_latency_is_nonzero_and_configurable() {
    let broker = PaperFillBroker::new(
        "kraken",
        Decimal::new(100_000, 0),
        VenueFeeSchedule::default(),
    );
    let sym = Symbol::parse("BTC/GBP").unwrap();
    let t0 = Utc.with_ymd_and_hms(2026, 12, 12, 18, 0, 0).unwrap();

    broker.on_market_event(&paper_depth::snapshot("BTC/GBP", t0, 9990, 10000));
    let mut req = OrderRequest::market("cid-default-latency", "BTC/GBP", Side::Buy, "0.01");
    req.created_at_utc = Some(t0);
    broker.submit(&req).unwrap();

    let early = broker.on_market_event(&MarketEvent::Tick {
        symbol: sym.clone(),
        timestamp: t0 + Duration::milliseconds(10),
        bid: Decimal::new(9990, 0),
        ask: Decimal::new(10_000, 0),
        last: Decimal::new(10_000, 0),
    });
    assert!(early.is_empty(), "default latency must block a 10ms fill");

    let filled = broker.on_market_event(&MarketEvent::Tick {
        symbol: sym.clone(),
        timestamp: t0 + Duration::milliseconds(60),
        bid: Decimal::new(9990, 0),
        ask: Decimal::new(10_000, 0),
        last: Decimal::new(10_000, 0),
    });
    assert_eq!(filled.len(), 1);

    let tuned = PaperFillBroker::new(
        "kraken",
        Decimal::new(100_000, 0),
        VenueFeeSchedule::default(),
    );
    tuned.set_latency_ms(200);
    tuned.on_market_event(&paper_depth::snapshot("BTC/GBP", t0, 9990, 10000));
    let mut req2 = OrderRequest::market("cid-tuned-latency", "BTC/GBP", Side::Buy, "0.01");
    req2.created_at_utc = Some(t0);
    tuned.submit(&req2).unwrap();
    let not_yet = tuned.on_market_event(&MarketEvent::Tick {
        symbol: sym.clone(),
        timestamp: t0 + Duration::milliseconds(60),
        bid: Decimal::new(9990, 0),
        ask: Decimal::new(10_000, 0),
        last: Decimal::new(10_000, 0),
    });
    assert!(not_yet.is_empty());
    let after_tuned = tuned.on_market_event(&MarketEvent::Tick {
        symbol: sym,
        timestamp: t0 + Duration::milliseconds(250),
        bid: Decimal::new(9990, 0),
        ask: Decimal::new(10_000, 0),
        last: Decimal::new(10_000, 0),
    });
    assert_eq!(after_tuned.len(), 1);
}

#[test]
fn paper_broker_books_non_gbp_cash_at_fx_rate_and_gbp_at_identity() {
    use ballast_engine::fx::GbpFxRates;

    let fees = VenueFeeSchedule {
        maker_bps: Decimal::new(25, 0),
        taker_bps: Decimal::new(40, 0),
        default_slippage_bps: Decimal::ZERO,
    };
    let sym_usd = Symbol::parse("BTC/USD").unwrap();
    let t0 = Utc.with_ymd_and_hms(2026, 12, 12, 18, 0, 0).unwrap();

    // Scalar setter applies to non-GBP quotes.
    let broker = PaperFillBroker::new("kraken", Decimal::new(100_000, 0), fees.clone());
    broker.set_latency_ms(0);
    broker.set_gbp_fx_rate(Decimal::from_str("0.79").unwrap());
    broker.on_market_event(&paper_depth::snapshot("BTC/USD", t0, 9990, 10000));
    let mut req = OrderRequest::market("cid-fx-usd", "BTC/USD", Side::Buy, "1");
    req.created_at_utc = Some(t0);
    broker.submit(&req).unwrap();
    broker.on_market_event(&MarketEvent::Tick {
        symbol: sym_usd.clone(),
        timestamp: t0 + Duration::seconds(1),
        bid: Decimal::new(9990, 0),
        ask: Decimal::new(10_000, 0),
        last: Decimal::new(10_000, 0),
    });
    let fills = broker.fills();
    assert_eq!(fills.len(), 1);
    assert_eq!(
        fills[0].economics.gbp_fx_source.as_deref(),
        Some("paper_fx")
    );
    assert_eq!(fills[0].economics.gbp_fx_rate, "0.79");
    assert_eq!(
        Decimal::from_str(&fills[0].economics.gbp_value).unwrap(),
        Decimal::from_str("7900").unwrap()
    );
    // 100000 - (£10000 + £40 fee) * 0.79 = 92068.4
    assert_eq!(broker.quote_cash(), Decimal::from_str("92068.4").unwrap());

    // GBP quote ignores the non-GBP FX rate and stays 1:1 native_gbp.
    let broker_gbp = PaperFillBroker::new("kraken", Decimal::new(100_000, 0), fees.clone());
    broker_gbp.set_latency_ms(0);
    broker_gbp.set_gbp_fx_rate(Decimal::from_str("0.79").unwrap());
    broker_gbp.on_market_event(&paper_depth::snapshot("BTC/GBP", t0, 999, 1000));
    let mut req_gbp = OrderRequest::market("cid-fx-gbp", "BTC/GBP", Side::Buy, "1");
    req_gbp.created_at_utc = Some(t0);
    broker_gbp.submit(&req_gbp).unwrap();
    broker_gbp.on_market_event(&MarketEvent::Tick {
        symbol: Symbol::parse("BTC/GBP").unwrap(),
        timestamp: t0 + Duration::seconds(1),
        bid: Decimal::new(999, 0),
        ask: Decimal::new(1000, 0),
        last: Decimal::new(1000, 0),
    });
    let gbp_fills = broker_gbp.fills();
    assert_eq!(gbp_fills.len(), 1);
    assert_eq!(
        gbp_fills[0].economics.gbp_fx_source.as_deref(),
        Some("native_gbp")
    );
    assert_eq!(gbp_fills[0].economics.gbp_fx_rate, "1");
    assert_eq!(
        Decimal::from_str(&gbp_fills[0].economics.gbp_value).unwrap(),
        Decimal::from_str("1000").unwrap()
    );
    assert_eq!(broker_gbp.quote_cash(), Decimal::new(98_996, 0));

    // Per-symbol map takes precedence for non-GBP and still ignores GBP entries.
    let mut rates = GbpFxRates::new();
    rates.set(sym_usd.clone(), Decimal::new(4, 1));
    rates.set(Symbol::parse("BTC/GBP").unwrap(), Decimal::new(4, 1));
    let broker_map = PaperFillBroker::new("kraken", Decimal::new(100_000, 0), fees);
    broker_map.set_latency_ms(0);
    broker_map.set_gbp_fx_rates(rates);
    broker_map.on_market_event(&paper_depth::snapshot("BTC/USD", t0, 1990, 2000));
    let mut req_map = OrderRequest::market("cid-fx-map", "BTC/USD", Side::Buy, "1");
    req_map.created_at_utc = Some(t0);
    broker_map.submit(&req_map).unwrap();
    broker_map.on_market_event(&MarketEvent::Tick {
        symbol: sym_usd,
        timestamp: t0 + Duration::seconds(1),
        bid: Decimal::new(1990, 0),
        ask: Decimal::new(2000, 0),
        last: Decimal::new(2000, 0),
    });
    let map_fills = broker_map.fills();
    assert_eq!(
        map_fills[0].economics.gbp_fx_source.as_deref(),
        Some("paper_fx")
    );
    assert_eq!(map_fills[0].economics.gbp_fx_rate, "0.4");
    // 100000 - (£2000 + £8 fee) * 0.4 = 99196.8
    assert_eq!(
        broker_map.quote_cash(),
        Decimal::from_str("99196.8").unwrap()
    );
}

#[test]
fn paper_broker_reports_stuck_open_orders_after_max_age() {
    let broker = PaperFillBroker::new(
        "kraken",
        Decimal::new(10_000, 0),
        VenueFeeSchedule::default(),
    );
    broker.set_latency_ms(0);
    broker.set_gbp_fx_rate(Decimal::new(79, 2));
    let t0 = Utc.with_ymd_and_hms(2026, 12, 12, 18, 0, 0).unwrap();
    let limit = OrderRequest {
        client_order_id: "cid-stuck".to_owned(),
        symbol: "BTC/USD".to_owned(),
        side: Side::Buy,
        order_type: OrderType::Limit,
        time_in_force: TimeInForce::Gtc,
        quantity: "0.01".to_owned(),
        limit_price: Some(Decimal::new(9_000, 0)),
        post_only: false,
        created_at_utc: Some(t0),
    };
    let ack = broker.submit(&limit).unwrap();
    let max_age = Duration::minutes(5);
    assert_eq!(
        broker.stuck_open_orders(t0 + Duration::minutes(2), max_age),
        0
    );
    assert_eq!(
        broker.stuck_open_orders(t0 + Duration::minutes(6), max_age),
        1
    );
    broker.cancel(&ack.broker_order_id).unwrap();
    assert_eq!(
        broker.stuck_open_orders(t0 + Duration::minutes(6), max_age),
        0
    );
}

/// A resting limit order joins the queue behind the book's resting size at and
/// better than its price. Prints smaller than the queue must not fill it; only
/// the volume left after clearing the queue can reach it, still capped by the
/// participation limit.
#[test]
fn paper_broker_resting_limit_respects_queue_ahead() {
    let broker = PaperFillBroker::new(
        "kraken",
        Decimal::new(100_000, 0),
        VenueFeeSchedule::default(),
    );
    broker.set_latency_ms(0);
    let sym = Symbol::parse("BTC/GBP").unwrap();
    let t0 = Utc.with_ymd_and_hms(2026, 12, 12, 18, 0, 0).unwrap();

    // Five units already bid at 9,995: a new post-only buy at 9,995 queues
    // behind them.
    broker.on_market_event(&MarketEvent::BookSnapshot {
        symbol: sym.clone(),
        timestamp: t0,
        bids: vec![BookLevel {
            price: Decimal::new(9_995, 0),
            quantity: Decimal::new(5, 0),
        }],
        asks: vec![BookLevel {
            price: Decimal::new(10_000, 0),
            quantity: Decimal::new(5, 0),
        }],
        sequence: 1,
    });
    let req = OrderRequest {
        client_order_id: "cid-queue".to_owned(),
        symbol: "BTC/GBP".to_owned(),
        side: Side::Buy,
        order_type: OrderType::Limit,
        time_in_force: TimeInForce::Gtc,
        quantity: "2".to_owned(),
        limit_price: Some(Decimal::new(9_995, 0)),
        post_only: true,
        created_at_utc: Some(t0),
    };
    broker.submit(&req).unwrap();

    // A 3-unit print at the limit is fully absorbed by the queue ahead.
    let absorbed = broker.on_market_event(&MarketEvent::Trade {
        symbol: sym.clone(),
        timestamp: t0 + Duration::seconds(1),
        price: Decimal::new(9_995, 0),
        quantity: Decimal::new(3, 0),
        is_buyer_maker: true,
    });
    assert!(
        absorbed.is_empty(),
        "a print smaller than the queue ahead must not fill the resting order"
    );
    assert_eq!(broker.position_qty("BTC/GBP"), Decimal::ZERO);

    // A 4-unit print clears the remaining 2 ahead and leaves 2 for us; the
    // 50% participation cap fills half of that.
    let filled = broker.on_market_event(&MarketEvent::Trade {
        symbol: sym.clone(),
        timestamp: t0 + Duration::seconds(2),
        price: Decimal::new(9_995, 0),
        quantity: Decimal::new(4, 0),
        is_buyer_maker: true,
    });
    assert_eq!(filled.len(), 1);
    assert_eq!(filled[0].quantity, Decimal::ONE);
    assert!(filled[0].is_maker);
    assert_eq!(filled[0].price, Decimal::new(9_995, 0));
}

/// Marketable fills pay the venue slippage allowance scaled by realized
/// volatility: a calm book prints near the base 5 bps, a symbol that has been
/// swinging hard prints well beyond it.
#[test]
fn paper_broker_market_slippage_scales_with_realized_volatility() {
    let base = VenueFeeSchedule::default(); // 5 bps default slippage
    let t0 = Utc.with_ymd_and_hms(2026, 12, 12, 18, 0, 0).unwrap();

    let run = |volatile: bool| -> Decimal {
        let broker = PaperFillBroker::new("kraken", Decimal::new(1_000_000, 0), base.clone());
        broker.set_latency_ms(0);
        let sym = Symbol::parse("BTC/GBP").unwrap();
        broker.on_market_event(&MarketEvent::BookSnapshot {
            symbol: sym.clone(),
            timestamp: t0,
            bids: vec![BookLevel {
                price: Decimal::new(9_999, 0),
                quantity: Decimal::new(10, 0),
            }],
            asks: vec![BookLevel {
                price: Decimal::new(10_000, 0),
                quantity: Decimal::new(10, 0),
            }],
            sequence: 1,
        });
        // Feed a few prints. The volatile run swings 2% per tick, building a
        // realized-volatility estimate; the calm run sits still.
        let steps: [i64; 4] = if volatile {
            [10_200, 9_996, 10_196, 10_000]
        } else {
            [10_000, 10_000, 10_000, 10_000]
        };
        for (i, px) in steps.into_iter().enumerate() {
            broker.on_market_event(&MarketEvent::Tick {
                symbol: sym.clone(),
                timestamp: t0 + Duration::seconds(i as i64 + 1),
                bid: Decimal::new(px - 1, 0),
                ask: Decimal::new(px + 1, 0),
                last: Decimal::new(px, 0),
            });
        }
        broker.on_market_event(&MarketEvent::BookSnapshot {
            symbol: sym.clone(),
            timestamp: t0 + Duration::seconds(10),
            bids: vec![BookLevel {
                price: Decimal::new(9_999, 0),
                quantity: Decimal::new(10, 0),
            }],
            asks: vec![BookLevel {
                price: Decimal::new(10_000, 0),
                quantity: Decimal::new(10, 0),
            }],
            sequence: 2,
        });
        let mut req = OrderRequest::market("cid-slip", "BTC/GBP", Side::Buy, "1");
        req.created_at_utc = Some(t0 + Duration::seconds(10));
        broker.submit(&req).unwrap();
        let fills = broker.on_market_event(&MarketEvent::Tick {
            symbol: sym.clone(),
            timestamp: t0 + Duration::seconds(12),
            bid: Decimal::new(9_999, 0),
            ask: Decimal::new(10_000, 0),
            last: Decimal::new(10_000, 0),
        });
        assert_eq!(fills.len(), 1);
        fills[0].price
    };

    let calm_price = run(false);
    let volatile_price = run(true);
    // Calm: 10,000 * (1 + ~5 bps) ≈ 10,005.
    let calm_slip_bps =
        (calm_price - Decimal::new(10_000, 0)) / Decimal::new(10_000, 0) * Decimal::new(10_000, 0);
    let volatile_slip_bps = (volatile_price - Decimal::new(10_000, 0)) / Decimal::new(10_000, 0)
        * Decimal::new(10_000, 0);
    assert!(
        calm_slip_bps <= Decimal::new(6, 0),
        "calm slippage stays near the 5 bps base: {calm_slip_bps}"
    );
    assert!(
        volatile_slip_bps > Decimal::new(7, 0),
        "elevated volatility must print beyond the 5 bps base: {volatile_slip_bps}"
    );
    assert!(volatile_price > calm_price);
}

/// Consuming more of the top-of-book depth costs more: a market order for the
/// entire level prints worse than a small order against the same book and
/// volatility.
#[test]
fn paper_broker_market_slippage_scales_with_depth_consumed() {
    let t0 = Utc.with_ymd_and_hms(2026, 12, 12, 18, 0, 0).unwrap();
    let run = |qty: &str| -> Decimal {
        let broker = PaperFillBroker::new(
            "kraken",
            Decimal::new(1_000_000, 0),
            VenueFeeSchedule::default(),
        );
        broker.set_latency_ms(0);
        let sym = Symbol::parse("BTC/GBP").unwrap();
        broker.on_market_event(&MarketEvent::BookSnapshot {
            symbol: sym.clone(),
            timestamp: t0,
            bids: vec![BookLevel {
                price: Decimal::new(9_999, 0),
                quantity: Decimal::new(10, 0),
            }],
            asks: vec![BookLevel {
                price: Decimal::new(10_000, 0),
                quantity: Decimal::new(10, 0),
            }],
            sequence: 1,
        });
        let mut req = OrderRequest::market("cid-depth", "BTC/GBP", Side::Buy, qty);
        req.created_at_utc = Some(t0);
        broker.submit(&req).unwrap();
        let fills = broker.on_market_event(&MarketEvent::Tick {
            symbol: sym,
            timestamp: t0 + Duration::seconds(1),
            bid: Decimal::new(9_999, 0),
            ask: Decimal::new(10_000, 0),
            last: Decimal::new(10_000, 0),
        });
        assert_eq!(fills.len(), 1);
        fills[0].price
    };
    let small = run("0.1"); // 1% of top-of-book depth
    let full = run("10"); // the entire level (100% of top-of-book depth)
    assert!(
        full > small,
        "consuming the full level must cost more than tapping 1%: {full} vs {small}"
    );
}

#[test]
fn slippage_is_the_market_execution_cost_in_gbp() {
    let broker = PaperFillBroker::new("paper", Decimal::from(1000), VenueFeeSchedule::default());
    let symbol = Symbol::parse("BTC/USD").unwrap();
    let now = Utc::now();
    broker.set_gbp_fx_rate(Decimal::new(8, 1));
    broker.on_market_event(&MarketEvent::BookSnapshot {
        symbol: symbol.clone(),
        timestamp: now,
        sequence: 1,
        bids: vec![BookLevel {
            price: Decimal::from(99),
            quantity: Decimal::TWO,
        }],
        asks: vec![BookLevel {
            price: Decimal::from(100),
            quantity: Decimal::TWO,
        }],
    });
    let mut req = OrderRequest::market("buy", "BTC/USD", Side::Buy, "2");
    req.created_at_utc = Some(now);
    broker.submit(&req).unwrap();
    let fills = broker.on_market_event(&MarketEvent::Tick {
        symbol,
        timestamp: now + Duration::seconds(1),
        bid: Decimal::from(99),
        ask: Decimal::from(100),
        last: Decimal::from(100),
    });
    assert_eq!(
        fills[0].slippage_gbp,
        (fills[0].price - Decimal::from(100)) * Decimal::new(16, 1)
    );
}
