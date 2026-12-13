//! Fixed-point technical indicators using `rust_decimal::Decimal` only.
//! Zero `f32` or `f64` arithmetic.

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
    let start = bars.len() - period;
    let mut sum = Decimal::ZERO;
    for i in start..bars.len() {
        let prev_close = bars[i - 1].close;
        let hl = bars[i].high - bars[i].low;
        let hc = (bars[i].high - prev_close).abs();
        let lc = (bars[i].low - prev_close).abs();
        sum += hl.max(hc).max(lc);
    }
    Some(sum / Decimal::from(period as u64))
}

#[must_use]
pub fn adx(bars: &[OhlcBar], period: usize) -> Option<Decimal> {
    if period == 0 || bars.len() < period + 1 {
        return None;
    }
    let start = bars.len() - period;
    let mut plus_dm_sum = Decimal::ZERO;
    let mut minus_dm_sum = Decimal::ZERO;
    let mut tr_sum = Decimal::ZERO;

    for i in start..bars.len() {
        let up_move = bars[i].high - bars[i - 1].high;
        let down_move = bars[i - 1].low - bars[i].low;
        if up_move > down_move && up_move > Decimal::ZERO {
            plus_dm_sum += up_move;
        }
        if down_move > up_move && down_move > Decimal::ZERO {
            minus_dm_sum += down_move;
        }
        let hl = bars[i].high - bars[i].low;
        let hc = (bars[i].high - bars[i - 1].close).abs();
        let lc = (bars[i].low - bars[i - 1].close).abs();
        tr_sum += hl.max(hc).max(lc);
    }
    if tr_sum <= Decimal::ZERO {
        return Some(Decimal::ZERO);
    }
    let hundred = Decimal::new(100, 0);
    let plus_di = hundred * plus_dm_sum / tr_sum;
    let minus_di = hundred * minus_dm_sum / tr_sum;
    let di_sum = plus_di + minus_di;
    if di_sum <= Decimal::ZERO {
        Some(Decimal::ZERO)
    } else {
        Some(hundred * (plus_di - minus_di).abs() / di_sum)
    }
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
    let start = closes.len() - period;
    let mut gains = Decimal::ZERO;
    let mut losses = Decimal::ZERO;
    for i in start..closes.len() {
        let diff = closes[i] - closes[i - 1];
        if diff > Decimal::ZERO {
            gains += diff;
        } else if diff < Decimal::ZERO {
            losses += -diff;
        }
    }
    let n = Decimal::from(period as u64);
    let avg_gain = gains / n;
    let avg_loss = losses / n;
    let hundred = Decimal::new(100, 0);
    if avg_loss <= Decimal::ZERO {
        return Some(hundred);
    }
    let rs = avg_gain / avg_loss;
    Some(hundred - (hundred / (Decimal::ONE + rs)))
}
