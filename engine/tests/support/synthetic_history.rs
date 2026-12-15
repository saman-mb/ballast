//! Deterministic synthetic market history for the multi-year walk-forward
//! backtest.
//!
//! Provenance: no real historical market data is checked into this repository
//! (it would need a vendor licence and a refresh pipeline). Every bar below is
//! *generated* from a seeded 64-bit LCG, so a series is reproducible across
//! machines and runs and carries no vendor data. The shape is deliberately
//! regime-cycling: a 30-day bull phase, a 30-day chop phase, and a 30-day bear
//! phase repeat, so train, validation, and locked out-of-sample windows all see
//! both tradeable and untradeable conditions.

use ballast_engine::{BookLevel, CandleInterval, MarketEvent, Symbol};
use chrono::{DateTime, Duration, Utc};
use rust_decimal::Decimal;

/// 4h bars per regime phase (30 days).
const PHASE_BARS: usize = 180;

/// Deterministic multi-year event stream for one symbol.
pub struct SyntheticSeries {
    pub events: Vec<MarketEvent>,
}

/// Per-bar drift and volatility in bps for the bull, chop, and bear phases.
/// Calibrated to observed crypto H4 bars rather than a smooth ramp: ~1.1%
/// volatility per bar (~60% annualised) and an 8 bps per-bar drift in the
/// trend phases (about 0.5% a day, roughly BTC's 2023-2024 climb). Most
/// breakouts whipsaw, so the cost gate has to reject them and the surviving
/// trades are marginal.
const PHASES: [(i64, i64); 3] = [(8, 110), (0, 100), (-8, 120)];

fn lcg_unit(state: &mut u64) -> Decimal {
    *state = state
        .wrapping_mul(6_364_136_223_846_793_005)
        .wrapping_add(1_442_695_040_888_963_407);
    let high = (*state >> 32) as u32;
    Decimal::from(high) / Decimal::from(u32::MAX)
}

/// Generate `bars` closed 4h candles plus the book, trade, and tick events the
/// paper fill model needs to fill a maker entry and a marketable exit.
#[must_use]
pub fn synthetic_history(
    symbol: &str,
    start_price: i64,
    start: DateTime<Utc>,
    bars: usize,
    seed: u64,
) -> SyntheticSeries {
    let symbol = Symbol::parse(symbol).expect("valid synthetic symbol");
    let mut state = seed;
    let mut prev_close = Decimal::from(start_price);
    let mut events = Vec::with_capacity(bars * 4);

    for i in 0..bars {
        let (drift_bps, vol_bps) = PHASES[(i / PHASE_BARS) % PHASES.len()];
        let noise = lcg_unit(&mut state) * Decimal::TWO - Decimal::ONE;
        // Periodic volatility expansion, still far below the 500 bps chaos
        // cutoff, so entries keep being judged on their own measured move.
        let shock = if state.is_multiple_of(29) {
            Decimal::TWO
        } else {
            Decimal::ONE
        };
        let ret_bps = Decimal::from(drift_bps) + Decimal::from(vol_bps) * shock * noise;
        let close = (prev_close * (Decimal::ONE + ret_bps / Decimal::new(10_000, 0)))
            .round_dp(2)
            .max(Decimal::new(1, 2));
        let wick = Decimal::new(15, 2) + lcg_unit(&mut state) * Decimal::new(35, 2);
        let open = prev_close;
        let high = open.max(close) * (Decimal::ONE + wick / Decimal::new(100, 0));
        let low = (open.min(close) * (Decimal::ONE - wick / Decimal::new(100, 0)))
            .round_dp(2)
            .max(Decimal::new(1, 2));
        // Timestamp the bar open so `close_time` lands on the next 4h boundary.
        let open_time = start + Duration::hours(4 * i as i64);
        let close_time = open_time + Duration::hours(4);
        // A tight book around the close: the post-only entry at the close does
        // not cross, and no size rests at or above it.
        let bid = (close * Decimal::new(9_995, 4)).round_dp(2);
        let ask = (close * Decimal::new(10_005, 4)).round_dp(2);
        let depth = Decimal::new(25, 0);

        events.push(MarketEvent::BookSnapshot {
            symbol: symbol.clone(),
            timestamp: close_time,
            bids: vec![BookLevel {
                price: bid,
                quantity: depth,
            }],
            asks: vec![BookLevel {
                price: ask,
                quantity: depth,
            }],
            sequence: i as u64 + 1,
        });
        events.push(MarketEvent::Candle {
            symbol: symbol.clone(),
            interval: CandleInterval::H4,
            open_time,
            close_time,
            open,
            high: high.round_dp(2),
            low,
            close,
            volume: Decimal::new(120, 0),
            closed: true,
        });
        // A print at the close (fills a resting maker entry) and a tick just
        // after it (fills a marketable exit).
        events.push(MarketEvent::Trade {
            symbol: symbol.clone(),
            timestamp: close_time + Duration::seconds(1),
            price: close,
            quantity: Decimal::new(12, 0),
            is_buyer_maker: false,
        });
        events.push(MarketEvent::Tick {
            symbol: symbol.clone(),
            timestamp: close_time + Duration::seconds(2),
            bid,
            ask,
            last: close,
        });
        prev_close = close;
    }

    let _ = symbol;
    SyntheticSeries { events }
}
