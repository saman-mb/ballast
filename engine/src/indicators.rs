//! Fixed-point technical indicators using `rust_decimal::Decimal` only.
//! Uses Wilder smoothing for ATR, ADX, and RSI. Zero `f32` or `f64` arithmetic.

use rust_decimal::prelude::ToPrimitive;
use rust_decimal::Decimal;
use rust_decimal::MathematicalOps;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OhlcBar {
    pub high: Decimal,
    pub low: Decimal,
    pub close: Decimal,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DonchianChannel {
    pub upper: Decimal,
    pub lower: Decimal,
    pub mid: Decimal,
}

#[must_use]
pub fn donchian(bars: &[OhlcBar], lookback: usize) -> Option<DonchianChannel> {
    if lookback == 0 || bars.len() < lookback {
        return None;
    }
    let slice = &bars[bars.len() - lookback..];
    let upper = slice.iter().map(|b| b.high).max()?;
    let lower = slice.iter().map(|b| b.low).min()?;
    let mid = (upper + lower) / Decimal::TWO;
    Some(DonchianChannel { upper, lower, mid })
}

#[must_use]
pub fn atr(bars: &[OhlcBar], period: usize) -> Option<Decimal> {
    if period == 0 || bars.len() < period + 1 {
        return None;
    }
    let p_dec = Decimal::from(period as u64);
    let mut sum = Decimal::ZERO;
    for i in 1..=period {
        let prev_close = bars[i - 1].close;
        let tr = (bars[i].high - bars[i].low)
            .max((bars[i].high - prev_close).abs())
            .max((bars[i].low - prev_close).abs());
        sum += tr;
    }
    let mut wilder_atr = sum / p_dec;
    let p_minus_1 = Decimal::from((period - 1) as u64);
    for i in (period + 1)..bars.len() {
        let prev_close = bars[i - 1].close;
        let tr = (bars[i].high - bars[i].low)
            .max((bars[i].high - prev_close).abs())
            .max((bars[i].low - prev_close).abs());
        wilder_atr = (wilder_atr * p_minus_1 + tr) / p_dec;
    }
    Some(wilder_atr)
}

#[must_use]
pub fn adx(bars: &[OhlcBar], period: usize) -> Option<Decimal> {
    if period == 0 || bars.len() < period + 1 {
        return None;
    }
    let p_dec = Decimal::from(period as u64);
    let p_minus_1 = Decimal::from((period - 1) as u64);
    let hundred = Decimal::new(100, 0);

    let mut sm_plus_dm = Decimal::ZERO;
    let mut sm_minus_dm = Decimal::ZERO;
    let mut sm_tr = Decimal::ZERO;

    for i in 1..=period {
        let up = bars[i].high - bars[i - 1].high;
        let down = bars[i - 1].low - bars[i].low;
        if up > down && up > Decimal::ZERO {
            sm_plus_dm += up;
        }
        if down > up && down > Decimal::ZERO {
            sm_minus_dm += down;
        }
        let tr = (bars[i].high - bars[i].low)
            .max((bars[i].high - bars[i - 1].close).abs())
            .max((bars[i].low - bars[i - 1].close).abs());
        sm_tr += tr;
    }

    let calc_dx = |p_dm: Decimal, m_dm: Decimal, tr: Decimal| -> Decimal {
        if tr <= Decimal::ZERO {
            return Decimal::ZERO;
        }
        let p_di = hundred * p_dm / tr;
        let m_di = hundred * m_dm / tr;
        let sum = p_di + m_di;
        if sum <= Decimal::ZERO {
            Decimal::ZERO
        } else {
            hundred * (p_di - m_di).abs() / sum
        }
    };

    let mut dx_values = vec![calc_dx(sm_plus_dm, sm_minus_dm, sm_tr)];
    for i in (period + 1)..bars.len() {
        let up = bars[i].high - bars[i - 1].high;
        let down = bars[i - 1].low - bars[i].low;
        let plus_dm = if up > down && up > Decimal::ZERO {
            up
        } else {
            Decimal::ZERO
        };
        let minus_dm = if down > up && down > Decimal::ZERO {
            down
        } else {
            Decimal::ZERO
        };
        let tr = (bars[i].high - bars[i].low)
            .max((bars[i].high - bars[i - 1].close).abs())
            .max((bars[i].low - bars[i - 1].close).abs());

        sm_plus_dm = sm_plus_dm - (sm_plus_dm / p_dec) + plus_dm;
        sm_minus_dm = sm_minus_dm - (sm_minus_dm / p_dec) + minus_dm;
        sm_tr = sm_tr - (sm_tr / p_dec) + tr;
        dx_values.push(calc_dx(sm_plus_dm, sm_minus_dm, sm_tr));
    }

    if dx_values.len() < period {
        let sum: Decimal = dx_values.iter().copied().sum();
        return Some(sum / Decimal::from(dx_values.len() as u64));
    }

    let mut adx_val: Decimal = dx_values[..period].iter().copied().sum::<Decimal>() / p_dec;
    for &dx in &dx_values[period..] {
        adx_val = (adx_val * p_minus_1 + dx) / p_dec;
    }
    Some(adx_val)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BollingerBands {
    pub upper: Decimal,
    pub mid: Decimal,
    pub lower: Decimal,
    pub std_dev: Decimal,
}

#[must_use]
pub fn bollinger(closes: &[Decimal], period: usize, num_std: Decimal) -> Option<BollingerBands> {
    if period == 0 || closes.len() < period {
        return None;
    }
    let slice = &closes[closes.len() - period..];
    let n = Decimal::from(period as u64);
    let mid: Decimal = slice.iter().copied().sum::<Decimal>() / n;
    let var: Decimal = slice
        .iter()
        .map(|&c| {
            let d = c - mid;
            d * d
        })
        .sum::<Decimal>()
        / n;
    let std_dev = var.sqrt().unwrap_or(Decimal::ZERO);
    Some(BollingerBands {
        upper: mid + num_std * std_dev,
        mid,
        lower: mid - num_std * std_dev,
        std_dev,
    })
}

#[must_use]
pub fn z_score(closes: &[Decimal], period: usize) -> Option<Decimal> {
    let bb = bollinger(closes, period, Decimal::ONE)?;
    let last = *closes.last()?;
    if bb.std_dev <= Decimal::ZERO {
        Some(Decimal::ZERO)
    } else {
        Some((last - bb.mid) / bb.std_dev)
    }
}

#[must_use]
pub fn rsi(closes: &[Decimal], period: usize) -> Option<Decimal> {
    if period == 0 || closes.len() < period + 1 {
        return None;
    }
    let p_dec = Decimal::from(period as u64);
    let p_minus_1 = Decimal::from((period - 1) as u64);
    let hundred = Decimal::new(100, 0);

    let mut gains = Decimal::ZERO;
    let mut losses = Decimal::ZERO;
    for i in 1..=period {
        let diff = closes[i] - closes[i - 1];
        if diff > Decimal::ZERO {
            gains += diff;
        } else if diff < Decimal::ZERO {
            losses += -diff;
        }
    }
    let mut avg_gain = gains / p_dec;
    let mut avg_loss = losses / p_dec;

    for i in (period + 1)..closes.len() {
        let diff = closes[i] - closes[i - 1];
        let (g, l) = if diff > Decimal::ZERO {
            (diff, Decimal::ZERO)
        } else if diff < Decimal::ZERO {
            (Decimal::ZERO, -diff)
        } else {
            (Decimal::ZERO, Decimal::ZERO)
        };
        avg_gain = (avg_gain * p_minus_1 + g) / p_dec;
        avg_loss = (avg_loss * p_minus_1 + l) / p_dec;
    }

    if avg_loss <= Decimal::ZERO {
        return Some(hundred);
    }
    let rs = avg_gain / avg_loss;
    Some(hundred - (hundred / (Decimal::ONE + rs)))
}

/// ATR of `bars` expressed in basis points of the latest close, so the
/// regime router can classify volatility without hardcoded inputs.
#[must_use]
pub fn atr_bps(bars: &[OhlcBar], period: usize) -> Option<Decimal> {
    let last_close = bars.last()?.close;
    if last_close <= Decimal::ZERO {
        return None;
    }
    let a = atr(bars, period)?;
    Some(a / last_close * Decimal::new(10_000, 0))
}

/// Best-bid/best-ask spread in basis points of the mid price.
/// Returns `None` when the mid is not positive (no usable quote).
#[must_use]
pub fn spread_bps(bid: Decimal, ask: Decimal) -> Option<Decimal> {
    let mid = (bid + ask) / Decimal::TWO;
    if mid <= Decimal::ZERO {
        return None;
    }
    Some((ask - bid).abs() / mid * Decimal::new(10_000, 0))
}

/// Maximum bars/closes any indicator series keeps in memory.
///
/// Wilder smoothing seeded 128 bars back is indistinguishable from a
/// full-history seed for the 5–40 bar periods used here, and the cap keeps a
/// 24/7 daemon and a multi-year backtest bounded instead of quadratic in the
/// number of bars seen.
pub const MAX_INDICATOR_BARS: usize = 128;

/// Push `item` onto a bounded indicator buffer, dropping the oldest entry past
/// [`MAX_INDICATOR_BARS`].
pub fn push_capped<T>(buffer: &mut Vec<T>, item: T) {
    buffer.push(item);
    if buffer.len() > MAX_INDICATOR_BARS {
        buffer.remove(0);
    }
}

/// Distance from `from` to `to` in basis points of `from`, truncated toward
/// zero. Used for signal economics (measured moves and reversion distances)
/// where the cost gate needs whole basis points. `None` when `from` is not
/// positive or the value does not fit an `i64`.
#[must_use]
pub fn bps_between(from: Decimal, to: Decimal) -> Option<i64> {
    if from <= Decimal::ZERO {
        return None;
    }
    ((to - from) / from * Decimal::new(10_000, 0))
        .trunc()
        .to_i64()
}
