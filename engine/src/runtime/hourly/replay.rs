use super::*;
use chrono::Duration as Delta;

const MAX_AGE: i64 = 240;

#[test]
fn delayed_native_hour_only_changes_later_history() {
    let sym = Symbol::parse("BTC/GBP").unwrap();
    let key = (sym.clone(), H1);
    // Parse fixed historical fixtures before replay. The adapter's wall-clock
    // sanity check cannot decide availability on the replay clock.
    let adapter = crate::adapter::kraken::KrakenAdapter::default();
    let raw = r#"{"error":[],"result":{"XXBTZGBP":[
        [0,"99","99","99","99","99","12",12],
        [3600,"100","111","100","111","105","12",12],
        [7200,"112","999","112","999","112","1",1]
    ]}}"#;
    let rows = adapter.parse_ohlc_rest_json(&sym, H1, raw, 60).unwrap();
    let [seed, missing]: [ClosedCandle; 2] = rows.try_into().unwrap();
    assert_eq!(missing.close, Decimal::from(111));
    let end = missing.close_time;

    // At +5m expiry is still strict. A receipt just after +15m waits for +20m.
    for (delay, first_visible) in [(120, 600), (901, 1200)] {
        let mut control = Market::default();
        let mut treated = Market::default();
        for market in [&mut control, &mut treated] {
            market.seed(seed.clone()).unwrap();
        }
        let mut pending = Pending {
            received: end + Delta::seconds(delay),
            rows: vec![missing.clone()],
        };
        let mut probe = Probe::default();
        for i in (0..24).filter(|&i| i != 5) {
            let now = seed.close_time + Delta::minutes(5 * (i + 1));
            let event = five(&sym, now, i);
            pending.before_decision(&mut treated, &sym, now, &mut probe);
            assert_eq!(treated.prices, control.prices);
            let a = control.observe(&event, true).unwrap();
            let b = treated.observe(&event, true).unwrap();
            assert_eq!(a.len(), if i == 23 { 2 } else { 1 });
            assert_eq!(a.len(), b.len());
            for (left, right) in a.iter().zip(&b) {
                assert_eq!(left.candle, right.candle);
                assert_eq!(left.candle.close_time, now);
            }
            assert_eq!(a[0].candle.interval, M5);
            assert_eq!(a[0].gap, i == 6);
            assert_eq!(b[0].gap, a[0].gap);
            assert_eq!(treated.prices, control.prices);
            let visible = now >= end + Delta::seconds(first_visible);
            let expected = if visible {
                std::slice::from_ref(&missing)
            } else {
                &[]
            };
            assert_eq!(probe.0, expected, "delay={delay} at {now}");
            if i < 23 {
                assert_eq!(control.history[&key], std::slice::from_ref(&seed));
                assert_eq!(treated.history[&key][0], seed);
                assert_eq!(&treated.history[&key][1..], expected);
            } else {
                let live = &b[1].candle;
                assert_eq!(live.interval, H1);
                assert_eq!(live.volume, Decimal::from(12));
                assert!(a[1].gap && !b[1].gap);
                assert_eq!(control.history[&key], std::slice::from_ref(live));
                assert_eq!(
                    treated.history[&key],
                    [seed.clone(), missing.clone(), live.clone()]
                );
            }
        }
    }
}

// One committed response, held until the first eligible decision.
// Only market history and strategy warmup are in scope here.
struct Pending {
    received: UtcTimestamp,
    rows: Vec<ClosedCandle>,
}

impl Pending {
    fn before_decision(
        &mut self,
        market: &mut Market,
        sym: &Symbol,
        now: UtcTimestamp,
        strategy: &mut (dyn Strategy + 'static),
    ) {
        if now >= self.received && missed(market, sym, now, MAX_AGE) {
            apply(
                market,
                sym,
                std::mem::take(&mut self.rows),
                now,
                MAX_AGE,
                &mut [strategy],
            );
        }
    }
}

fn five(sym: &Symbol, now: UtcTimestamp, i: i64) -> MarketEvent {
    let price = Decimal::from(100 + i);
    MarketEvent::Candle {
        symbol: sym.clone(),
        interval: M5,
        open_time: now - Delta::minutes(5),
        close_time: now,
        open: price,
        high: price,
        low: price,
        close: price,
        volume: Decimal::ONE,
        closed: true,
    }
}

#[derive(Default)]
struct Probe(Vec<ClosedCandle>);

impl Strategy for Probe {
    fn id(&self) -> &'static str {
        "replay"
    }
    fn parameters_summary(&self) -> String {
        String::new()
    }
    fn warmup_candle(&mut self, candle: &ClosedCandle) {
        self.0.push(candle.clone());
    }
    fn on_closed_candle(
        &mut self,
        _: &ClosedCandle,
        _: Regime,
        _: Decimal,
        _: Decimal,
    ) -> Option<Intent> {
        panic!("recovery attempted a historical decision")
    }
}

#[cfg(test)]
mod d2;
