use ballast_engine::fx::GbpFxRates;
use ballast_engine::regime::Regime;
use ballast_engine::strategy::library::build_strategy;
use ballast_engine::strategy::{ClosedCandle, NoIntent};
use ballast_engine::{CandleInterval, Symbol};
use chrono::{Duration, TimeZone, Utc};
use rust_decimal::Decimal;

fn bar(interval: CandleInterval, n: i64) -> ClosedCandle {
    let step = Duration::seconds(interval.seconds());
    let open_time = Utc.with_ymd_and_hms(2026, 12, 7, 0, 0, 0).unwrap() + step * n as i32;
    let p = Decimal::from(100);
    ClosedCandle {
        symbol: Symbol::parse("BTC/GBP").unwrap(),
        interval,
        open_time,
        close_time: open_time + step,
        open: p,
        high: p + Decimal::ONE,
        low: p - Decimal::ONE,
        close: p,
        volume: Decimal::ONE,
    }
}

#[test]
fn entry_reasons_come_from_the_strategy_without_changing_its_intents() {
    use CandleInterval::{H1, M5};
    for (id, expected, other, regime) in [
        ("trend_breakout", H1, M5, Regime::Trend),
        ("range_mean_reversion", M5, H1, Regime::Range),
        ("ema_momentum", M5, H1, Regime::Trend),
        ("volatility_squeeze", M5, H1, Regime::Range),
    ] {
        let mut explain = build_strategy(id, GbpFxRates::new()).unwrap();
        let mut control = build_strategy(id, GbpFxRates::new()).unwrap();
        let cash = Decimal::from(1_000);
        let flat = Decimal::ZERO;
        assert_eq!(
            explain.evaluate_close(&bar(other, 0), regime, flat, cash),
            Err(NoIntent::OtherInterval)
        );
        let mut last = None;
        for i in 0..60 {
            let candle = bar(expected, i);
            let outcome = explain.evaluate_close(&candle, regime, flat, cash);
            assert_eq!(
                control.on_closed_candle(&candle, regime, flat, cash),
                outcome.clone().ok()
            );
            if i == 0 {
                assert_eq!(outcome, Err(NoIntent::WarmingUp), "{id}");
            }
            last = Some(outcome);
        }
        assert_eq!(last.unwrap(), Err(NoIntent::NoSetup), "{id}");
        assert_eq!(
            explain.evaluate_close(&bar(expected, 60), Regime::Stale, flat, cash),
            Err(NoIntent::RegimeExcluded),
            "{id}"
        );
        explain.reset_history(&bar(expected, 0).symbol, expected);
        assert_eq!(
            explain.evaluate_close(&bar(expected, 61), regime, flat, cash),
            Err(NoIntent::WarmingUp),
            "{id}"
        );
    }
}

#[test]
fn pending_and_paused_are_distinct_from_a_quiet_market() {
    let cash = Decimal::from(1000);
    let flat = Decimal::ZERO;
    let mut paused = build_strategy("paused", GbpFxRates::new()).unwrap();
    let mut active = build_strategy("ema_momentum", GbpFxRates::new()).unwrap();
    let mut proposed = false;
    for i in 0..60 {
        let mut candle = bar(CandleInterval::M5, i);
        candle.close += Decimal::from(i % 2);
        assert_eq!(
            paused.evaluate_close(&candle, Regime::Trend, flat, cash),
            Err(NoIntent::Paused)
        );
        let result = active.evaluate_close(&candle, Regime::Trend, flat, cash);
        if proposed {
            assert_eq!(result, Err(NoIntent::PendingEntry));
            return;
        }
        proposed = result.is_ok();
    }
    panic!("fixture must exercise a proposal and its pending state");
}
