use super::*;
use crate::adapter::mock::FixtureMockAdapter;
use crate::domain::BookLevel;
use crate::paper_broker::VenueFeeSchedule;
use crate::report::weekly_score;
use crate::risk::RiskLimits;
use chrono::Duration;

fn book_week(age_at_midnight: impl Fn(i64) -> Option<Duration>) -> serde_json::Value {
    let ledger = PaperLedger::open_in_memory().unwrap();
    let cfg = DaemonConfig::default();
    let sym = cfg.symbols[0].clone();
    let start: UtcTimestamp = "2025-01-06T00:00:00Z".parse().unwrap();
    let end = start + Duration::weeks(1);
    let previous = start - Duration::days(1);
    let controls = DailyControlsConfig::default();
    let ttl = controls.stale_feed_halt_seconds;
    let fx = GbpFxRates::default();
    let mut market = Market::default();
    let initial = Decimal::from(1000);
    ledger.ensure_account("strategy_a", initial).unwrap();
    ledger.conn.execute(
        "INSERT INTO paper_positions (account_id,symbol,quantity,avg_entry_price,updated_at_utc)
         VALUES ('strategy_a',?1,'1','100',?2)",
        params![sym.as_str(), (start - Duration::days(1)).to_rfc3339()],
    ).unwrap();
    let (mut pairs, _) = recover_pairs(
        &cfg,
        &ledger,
        &FixtureMockAdapter::new(),
        &fx,
        &VenueFeeSchedule::default(),
        RiskLimits::scaffold_defaults(),
        controls,
        &mut market,
        initial,
        false,
    )
    .unwrap();
    let pair = &mut pairs[0];
    for slot in &mut pair.slots {
        slot.risk.current_utc_date = (previous - Duration::days(1)).date_naive();
        slot.risk
            .on_utc_date(previous.date_naive(), slot.equity(&market, &fx));
    }
    // A constantly refreshed order book keeps quote coverage complete.
    // Only trades refresh the carried position's valuation in this stream.
    let level = |price: i64| BookLevel {
        price: price.into(),
        quantity: 10.into(),
    };
    let mut t = previous;
    let mut sequence = 1;
    while t < end {
        market
            .observe_at(
                &MarketEvent::BookSnapshot {
                    symbol: sym.clone(),
                    timestamp: t,
                    bids: vec![level(49)],
                    asks: vec![level(51)],
                    sequence,
                },
                false,
                Some((t, ttl)),
            )
            .unwrap();
        let midnight = t
            .date_naive()
            .succ_opt()
            .unwrap()
            .and_time(chrono::NaiveTime::MIN)
            .and_utc();
        let next = (t + Duration::seconds(ttl)).min(midnight);
        let rollover = next == midnight;
        let (prior, current) = Coverage::sample(t, next, rollover, &cfg, &market, ttl);
        accrue(std::slice::from_mut(pair), prior);
        if rollover {
            if let Some(age) = age_at_midnight((next - start).num_days()) {
                let timestamp = next - age;
                market
                    .observe_at(
                        &MarketEvent::Trade {
                            symbol: sym.clone(),
                            timestamp,
                            price: 100.into(),
                            quantity: Decimal::ONE,
                            is_buyer_maker: false,
                        },
                        false,
                        Some((timestamp, ttl)),
                    )
                    .unwrap();
            }
            let slots: Vec<_> = pair.slots.iter().collect();
            for slot in &slots {
                assert_eq!(slot.coverage.active, Duration::days(1));
                assert_eq!(slot.coverage.stale, Duration::zero());
            }
            flush_day_stats(
                &ledger,
                None,
                &slots,
                &market,
                &cfg.symbols,
                &fx,
                t.date_naive(),
                initial,
            )
            .unwrap();
            for slot in &mut pair.slots {
                slot.roll_coverage(&market, &cfg.symbols, next.date_naive());
                slot.risk
                    .on_utc_date(next.date_naive(), slot.equity(&market, &fx));
            }
        }
        accrue(std::slice::from_mut(pair), current);
        sequence += 1;
        t = next;
    }
    assert_eq!(market.quotes[sym.as_str()], (49.into(), 51.into()));
    assert_eq!(market.prices[sym.as_str()], 100.into());
    let score = |account| {
        serde_json::to_value(
            weekly_score(&ledger, account, start.date_naive(), end.date_naive()).unwrap(),
        )
        .unwrap()
    };
    assert_eq!(score(Some("strategy_b"))["flat_weeks"], 1, "cash only");
    let result = score(None);
    assert_eq!(
        result["weeks"][0]["unchecked_mark_days"],
        serde_json::json!([])
    );
    assert_eq!(
        result["complete_weeks"],
        score(Some("strategy_a"))["complete_weeks"]
    );
    result
}

#[test]
fn fresh_books_must_not_validate_a_week_of_stale_carried_marks() {
    let result = book_week(|_| None);
    assert_eq!(result["complete_weeks"], 0);
    assert_eq!(result["invalid_weeks"], 1);
    assert_eq!(
        result["weeks"][0]["invalid_mark_days"]
            .as_array()
            .unwrap()
            .len(),
        7
    );
    assert!(result["window"].is_null());
}

#[test]
fn stale_sunday_close_invalidates_only_the_next_opening_after_marks_resume() {
    let ttl = Duration::seconds(DailyControlsConfig::default().stale_feed_halt_seconds);
    let result = book_week(|day| {
        Some(if day == 0 {
            ttl + Duration::nanoseconds(1)
        } else {
            ttl
        })
    });
    assert_eq!(
        result["weeks"][0]["invalid_mark_days"],
        serde_json::json!(["2025-01-06"])
    );
    assert_eq!(result["invalid_weeks"], 1);
    assert!(result["window"].is_null());
}

#[test]
fn valuation_at_the_freshness_deadline_is_still_eligible() {
    let ttl = Duration::seconds(DailyControlsConfig::default().stale_feed_halt_seconds);
    let result = book_week(|_| Some(ttl));
    assert_eq!(result["flat_weeks"], 1);
    assert_eq!(result["window"]["closing_after_api_gbp"], "2100");
}

#[test]
fn stale_final_close_is_not_hidden_by_a_fresh_opening() {
    let ttl = Duration::seconds(DailyControlsConfig::default().stale_feed_halt_seconds);
    let result = book_week(|day| (day != 7).then_some(ttl));
    assert_eq!(
        result["weeks"][0]["invalid_mark_days"],
        serde_json::json!(["2025-01-12"])
    );
    assert_eq!(result["invalid_weeks"], 1);
    assert!(result["window"].is_null());
}
