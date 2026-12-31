//! Chart-only series. Use the engine's rolling windows and EMA seed. Streaming
//! recurrences keep Wilder studies linear in the length of imported histories.
use super::Bar;
use ballast_engine::indicators::{self, OhlcBar};
use rust_decimal::{prelude::ToPrimitive, Decimal};

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub(super) enum Study {
    Ema,
    Sma,
    Bollinger,
    Donchian,
    Vwap,
    Volume,
    Rsi,
    Macd,
    Atr,
    Adx,
}

pub(super) const STUDIES: [Study; 10] = [
    Study::Ema,
    Study::Sma,
    Study::Bollinger,
    Study::Donchian,
    Study::Vwap,
    Study::Volume,
    Study::Rsi,
    Study::Macd,
    Study::Atr,
    Study::Adx,
];

impl Study {
    pub(super) fn title(self) -> &'static str {
        match self {
            Self::Ema => "EMA 20",
            Self::Sma => "SMA 50",
            Self::Bollinger => "Bollinger 20, 2σ",
            Self::Donchian => "Donchian 20",
            Self::Vwap => "VWAP · UTC day",
            Self::Volume => "Volume",
            Self::Rsi => "RSI 14",
            Self::Macd => "MACD 12, 26, 9",
            Self::Atr => "ATR 14",
            Self::Adx => "ADX 14",
        }
    }

    pub(super) fn overlay(self) -> bool {
        matches!(
            self,
            Self::Ema | Self::Sma | Self::Bollinger | Self::Donchian | Self::Vwap
        )
    }
}

type Values = [f64; 3];
const GAP: f64 = f64::NAN;

#[derive(Default)]
pub(super) struct Studies {
    source: Vec<Bar>,
    enabled: [bool; STUDIES.len()],
    data: [Vec<Values>; STUDIES.len()],
}

impl Studies {
    pub(super) fn values(&self, study: Study) -> &[Values] {
        &self.data[study as usize]
    }

    pub(super) fn update(&mut self, bars: &[Bar], enabled: [bool; STUDIES.len()]) {
        if self.source == bars && self.enabled == enabled {
            return;
        }
        self.source.clear();
        self.source.extend_from_slice(bars);
        self.enabled = enabled;
        for (series, active) in self.data.iter_mut().zip(enabled) {
            series.clear();
            if active {
                series.resize(bars.len(), [GAP; 3]);
            }
        }

        let active = |s: Study| enabled[s as usize];
        if active(Study::Volume) {
            for (v, b) in self.data[Study::Volume as usize].iter_mut().zip(bars) {
                v[0] = b.volume;
            }
        }
        if active(Study::Vwap) {
            let (mut day, mut total, mut vol) = (0, 0., 0.);
            for (v, b) in self.data[Study::Vwap as usize].iter_mut().zip(bars) {
                let utc_day = b.time.div_euclid(86400);
                if day != utc_day {
                    (day, total, vol) = (utc_day, 0., 0.);
                }
                total += (b.high + b.low + b.close) / 3. * b.volume;
                vol += b.volume;
                if vol > 0. {
                    v[0] = total / vol;
                }
            }
        }
        if [Study::Adx, Study::Atr, Study::Rsi].into_iter().any(active) {
            self.wilder(bars);
        }
        if active(Study::Sma) {
            for (v, w) in self.data[Study::Sma as usize]
                .iter_mut()
                .skip(49)
                .zip(bars.windows(50))
            {
                v[0] = w.iter().map(|b| b.close).sum::<f64>() / 50.;
            }
        }
        if active(Study::Donchian) {
            let prices: Vec<_> = bars
                .iter()
                .map(|bar| OhlcBar {
                    high: decimal(bar.high),
                    low: decimal(bar.low),
                    close: decimal(bar.close),
                })
                .collect();
            for (v, w) in self.data[Study::Donchian as usize]
                .iter_mut()
                .skip(19)
                .zip(prices.windows(20))
            {
                if let Some(channel) = indicators::donchian(w, 20) {
                    *v = [channel.upper, channel.lower, channel.mid].map(number);
                }
            }
        }
        if ![Study::Bollinger, Study::Ema, Study::Macd]
            .into_iter()
            .any(active)
        {
            return;
        }
        let closes: Vec<_> = bars.iter().map(|b| decimal(b.close)).collect();
        if active(Study::Bollinger) {
            for (v, w) in self.data[Study::Bollinger as usize]
                .iter_mut()
                .skip(19)
                .zip(closes.windows(20))
            {
                if let Some(bands) = indicators::bollinger(w, 20, Decimal::TWO) {
                    *v = [bands.upper, bands.lower, bands.mid].map(number);
                }
            }
        }
        if active(Study::Ema) {
            for (v, x) in self.data[Study::Ema as usize]
                .iter_mut()
                .skip(19)
                .zip(ema(&closes, 20))
            {
                v[0] = x;
            }
        }
        if active(Study::Macd) {
            let macd = &mut self.data[Study::Macd as usize];
            let lines = ema(&closes, 12).skip(14).zip(ema(&closes, 26));
            let mut diffs = Vec::new();
            for (v, (fast, slow)) in macd.iter_mut().skip(25).zip(lines) {
                v[0] = fast - slow;
                diffs.push(decimal(v[0]));
            }
            for (v, signal) in macd.iter_mut().skip(33).zip(ema(&diffs, 9)) {
                v[1] = signal;
                v[2] = v[0] - signal;
            }
        }
    }

    fn wilder(&mut self, bars: &[Bar]) {
        let (mut gains, mut losses, mut tr, mut plus, mut minus, mut adx) =
            (0., 0., 0., 0., 0., 0.);
        for i in 1..bars.len() {
            let (prev, b) = (&bars[i - 1], &bars[i]);
            let change = b.close - prev.close;
            let up = b.high - prev.high;
            let down = prev.low - b.low;
            let decay = if i > 14 { 13. / 14. } else { 1. };
            gains = gains * decay + change.max(0.);
            losses = losses * decay + (-change).max(0.);
            tr = tr * decay + b.high.max(prev.close) - b.low.min(prev.close);
            plus = plus * decay + if up > down { up.max(0.) } else { 0. };
            minus = minus * decay + if down > up { down.max(0.) } else { 0. };
            if i < 14 {
                continue;
            }
            let dx = if plus + minus > 0. {
                100. * (plus - minus).abs() / (plus + minus)
            } else {
                0.
            };
            adx += (dx - adx) / (i - 13).min(14) as f64;
            let rsi = if losses == 0. {
                100.
            } else {
                100. * gains / (gains + losses)
            };
            for (study, value) in [(Study::Rsi, rsi), (Study::Atr, tr / 14.), (Study::Adx, adx)] {
                if self.enabled[study as usize] {
                    self.data[study as usize][i][0] = value;
                }
            }
        }
    }
}

fn decimal(n: f64) -> Decimal {
    Decimal::try_from(n).unwrap_or_default()
}

fn number(d: Decimal) -> f64 {
    d.to_f64().unwrap_or(GAP)
}

fn ema(closes: &[Decimal], period: usize) -> impl Iterator<Item = f64> + '_ {
    let seed = indicators::ema(&closes[..closes.len().min(period)], period).map(number);
    let k = 2. / (period as f64 + 1.);
    let mut prev = seed.unwrap_or(GAP);
    seed.into_iter()
        .chain(closes.iter().skip(period).map(move |price| {
            prev += (number(*price) - prev) * k;
            prev
        }))
}
