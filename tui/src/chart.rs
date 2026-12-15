//! Terminal candlestick, volume, and multi-row equity curve renderers.
//!
//! All price and equity scaling uses `rust_decimal::Decimal` arithmetic.

use crate::health::TelemetryCandleView;
use crate::theme::{Theme, Tone};
use ratatui::text::{Line, Span};
use rust_decimal::prelude::ToPrimitive;
use rust_decimal::Decimal;
use std::str::FromStr;

const SPARK_GLYPHS: [char; 8] = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];

#[derive(Debug, Clone)]
struct ParsedCandle {
    open_time_utc: String,
    open: Decimal,
    high: Decimal,
    low: Decimal,
    close: Decimal,
    volume: Decimal,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IndicatorKind {
    Ema,
    Sma,
    Bollinger,
    Donchian,
    Volume,
    Rsi,
    Macd,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChartIndicators {
    pub ema_9_21: bool,
    pub sma_20: bool,
    pub bollinger: bool,
    pub donchian: bool,
    pub volume: bool,
    pub rsi: bool,
    pub macd: bool,
}

impl Default for ChartIndicators {
    fn default() -> Self {
        Self {
            ema_9_21: true,
            sma_20: false,
            bollinger: true,
            donchian: false,
            volume: true,
            rsi: true,
            macd: false,
        }
    }
}

impl ChartIndicators {
    pub fn toggle(&mut self, kind: IndicatorKind) {
        match kind {
            IndicatorKind::Ema => self.ema_9_21 = !self.ema_9_21,
            IndicatorKind::Sma => self.sma_20 = !self.sma_20,
            IndicatorKind::Bollinger => self.bollinger = !self.bollinger,
            IndicatorKind::Donchian => self.donchian = !self.donchian,
            IndicatorKind::Volume => self.volume = !self.volume,
            IndicatorKind::Rsi => self.rsi = !self.rsi,
            IndicatorKind::Macd => self.macd = !self.macd,
        }
    }
}

#[derive(Debug, Clone)]
pub struct FullChartRender {
    pub lines: Vec<Line<'static>>,
    pub inspected_summary: String,
    pub indicator_readout: String,
    pub plot_start_col: usize,
    pub visible_count: usize,
}

fn parse_candles(candles: &[TelemetryCandleView]) -> Vec<ParsedCandle> {
    candles
        .iter()
        .filter_map(|c| {
            Some(ParsedCandle {
                open_time_utc: c.open_time_utc.clone(),
                open: Decimal::from_str(c.open.trim()).ok()?,
                high: Decimal::from_str(c.high.trim()).ok()?,
                low: Decimal::from_str(c.low.trim()).ok()?,
                close: Decimal::from_str(c.close.trim()).ok()?,
                volume: Decimal::from_str(c.volume.trim()).ok()?,
            })
        })
        .collect()
}

fn format_price_label(price: Decimal) -> String {
    let abs = price.abs();
    if abs >= Decimal::new(1_000, 0) {
        format!("{:.1}", price.round_dp(1))
    } else if abs >= Decimal::new(10, 0) {
        format!("{:.2}", price.round_dp(2))
    } else {
        format!("{:.4}", price.round_dp(4))
    }
}

/// Map a value into `[0, units_max]` half-cell units using exact Decimal math.
fn scale_half_cell(val: Decimal, min: Decimal, span: Decimal, total_half_cells: usize) -> usize {
    if span <= Decimal::ZERO || total_half_cells == 0 {
        return total_half_cells / 2;
    }
    let ratio = (val - min) / span;
    let max_idx = Decimal::from(total_half_cells.saturating_sub(1));
    (ratio * max_idx)
        .round()
        .to_isize()
        .unwrap_or(0)
        .clamp(0, total_half_cells.saturating_sub(1) as isize) as usize
}

/// Render Unicode OHLC candlesticks + right price axis + 2-row volume histogram.
#[must_use]
pub fn render_candlestick_lines(
    candles: &[TelemetryCandleView],
    width: usize,
    height: usize,
    theme: &Theme,
) -> Vec<Line<'static>> {
    let parsed = parse_candles(candles);
    if parsed.is_empty() || width < 16 || height < 5 {
        return vec![Line::from(Span::styled(
            "Waiting for candle telemetry from engine",
            theme.style(Tone::Muted),
        ))];
    }

    let axis_width = 10usize.min(width / 3);
    let plot_cols = width.saturating_sub(axis_width + 1).max(1);
    let visible = if parsed.len() > plot_cols {
        &parsed[parsed.len() - plot_cols..]
    } else {
        &parsed[..]
    };

    let mut min_low = visible[0].low;
    let mut max_high = visible[0].high;
    let mut max_vol = Decimal::ZERO;
    for c in visible {
        if c.low < min_low {
            min_low = c.low;
        }
        if c.high > max_high {
            max_high = c.high;
        }
        if c.volume > max_vol {
            max_vol = c.volume;
        }
    }
    let span = max_high - min_low;
    let mid_price = (min_low + max_high) / Decimal::TWO;
    let latest_close = visible.last().map(|c| c.close).unwrap_or(mid_price);

    let vol_rows = usize::from(height >= 6);
    let price_rows = height.saturating_sub(vol_rows).max(4);
    let total_half_cells = price_rows * 2;
    let pad_cols = plot_cols.saturating_sub(visible.len());

    let mut out = Vec::with_capacity(price_rows + vol_rows);
    for row in 0..price_rows {
        let top_half = (price_rows - 1 - row) * 2 + 1;
        let bot_half = (price_rows - 1 - row) * 2;
        let mut spans = Vec::with_capacity(visible.len() + 3);
        if pad_cols > 0 {
            spans.push(Span::raw(" ".repeat(pad_cols)));
        }

        for c in visible {
            let tone = if c.close >= c.open {
                Tone::Ok
            } else {
                Tone::Danger
            };
            let hi_h = scale_half_cell(c.high, min_low, span, total_half_cells);
            let lo_h = scale_half_cell(c.low, min_low, span, total_half_cells);
            let b_hi_v = c.open.max(c.close);
            let b_lo_v = c.open.min(c.close);
            let b_hi_h = scale_half_cell(b_hi_v, min_low, span, total_half_cells);
            let b_lo_h = scale_half_cell(b_lo_v, min_low, span, total_half_cells);

            let top_in_body = top_half >= b_lo_h && top_half <= b_hi_h;
            let bot_in_body = bot_half >= b_lo_h && bot_half <= b_hi_h;
            let in_wick = top_half >= lo_h && bot_half <= hi_h;

            let (ch, style) = if top_in_body && bot_in_body {
                ('█', theme.style(tone))
            } else if top_in_body {
                ('▀', theme.style(tone))
            } else if bot_in_body {
                ('▄', theme.style(tone))
            } else if in_wick {
                ('│', theme.style(tone))
            } else {
                (' ', theme.style(Tone::Muted))
            };
            spans.push(Span::styled(ch.to_string(), style));
        }

        let label = if row == 0 {
            format!(" {:>w$}", format_price_label(max_high), w = axis_width)
        } else if row == price_rows - 1 {
            format!(" {:>w$}", format_price_label(min_low), w = axis_width)
        } else if row == price_rows / 2 {
            format!(" {:>w$}", format_price_label(mid_price), w = axis_width)
        } else {
            " ".repeat(axis_width + 1)
        };
        spans.push(Span::styled(label, theme.style(Tone::Muted)));
        out.push(Line::from(spans));
    }

    if vol_rows > 0 {
        let mut spans = Vec::with_capacity(visible.len() + 3);
        if pad_cols > 0 {
            spans.push(Span::raw(" ".repeat(pad_cols)));
        }
        for c in visible {
            let tone = if c.close >= c.open {
                Tone::Ok
            } else {
                Tone::Danger
            };
            let idx = if max_vol <= Decimal::ZERO || c.volume <= Decimal::ZERO {
                0
            } else {
                ((c.volume / max_vol) * Decimal::from(7))
                    .round()
                    .to_usize()
                    .unwrap_or(0)
                    .min(7)
            };
            spans.push(Span::styled(
                SPARK_GLYPHS[idx].to_string(),
                theme.style(tone),
            ));
        }
        spans.push(Span::styled(
            format!(" {:>w$}", format_price_label(latest_close), w = axis_width),
            theme.bold(Tone::Accent),
        ));
        out.push(Line::from(spans));
    }

    out
}

/// Render a compact multi-row equity progression chart with min/max GBP labels.
#[must_use]
pub fn render_equity_chart_lines(
    points: &[Decimal],
    width: usize,
    rows: usize,
    theme: &Theme,
) -> Vec<Line<'static>> {
    if points.is_empty() || width < 16 || rows < 2 {
        return Vec::new();
    }
    let axis_width = 9usize.min(width / 3);
    let plot_cols = width.saturating_sub(axis_width + 1).max(1);
    let visible = if points.len() > plot_cols {
        &points[points.len() - plot_cols..]
    } else {
        points
    };
    let min_v = visible.iter().copied().min().unwrap_or(Decimal::ZERO);
    let max_v = visible.iter().copied().max().unwrap_or(Decimal::ZERO);
    let span = max_v - min_v;
    let total_levels = rows * 8;
    let pad_cols = plot_cols.saturating_sub(visible.len());

    let mut out = Vec::with_capacity(rows);
    for r in 0..rows {
        let row_floor = (rows - 1 - r) * 8;
        let mut bar = String::with_capacity(plot_cols);
        if pad_cols > 0 {
            bar.push_str(&" ".repeat(pad_cols));
        }
        for &val in visible {
            let level = if span <= Decimal::ZERO {
                total_levels / 2
            } else {
                ((val - min_v) / span * Decimal::from(total_levels.saturating_sub(1)))
                    .round()
                    .to_usize()
                    .unwrap_or(0)
                    .min(total_levels.saturating_sub(1))
            };
            if level >= row_floor + 8 {
                bar.push('█');
            } else if level >= row_floor {
                let idx = (level - row_floor).min(7);
                bar.push(SPARK_GLYPHS[idx]);
            } else {
                bar.push(' ');
            }
        }
        let label = if r == 0 {
            format!(" {:>w$}", format!("£{}", max_v.round_dp(2)), w = axis_width)
        } else if r == rows - 1 {
            format!(" {:>w$}", format!("£{}", min_v.round_dp(2)), w = axis_width)
        } else {
            " ".repeat(axis_width + 1)
        };
        let tone = if visible.last().copied().unwrap_or(min_v) >= visible[0] {
            Tone::Ok
        } else {
            Tone::Warn
        };
        out.push(Line::from(vec![
            Span::styled(bar, theme.style(tone)),
            Span::styled(label, theme.style(Tone::Muted)),
        ]));
    }
    out
}

fn decimal_sqrt(x: Decimal) -> Decimal {
    if x <= Decimal::ZERO {
        return Decimal::ZERO;
    }
    let mut g = x / Decimal::TWO;
    if g <= Decimal::ZERO {
        g = Decimal::ONE;
    }
    for _ in 0..14 {
        if g <= Decimal::ZERO {
            break;
        }
        g = (g + x / g) / Decimal::TWO;
    }
    g
}

fn ema_series(values: &[Decimal], period: usize) -> Vec<Option<Decimal>> {
    let mut out = vec![None; values.len()];
    if period == 0 || values.len() < period {
        return out;
    }
    let p_dec = Decimal::from(period as u64);
    let mut cur: Decimal = values[..period].iter().copied().sum::<Decimal>() / p_dec;
    out[period - 1] = Some(cur);
    let k = Decimal::TWO / Decimal::from((period + 1) as u64);
    let one_minus_k = Decimal::ONE - k;
    for i in period..values.len() {
        cur = values[i] * k + cur * one_minus_k;
        out[i] = Some(cur);
    }
    out
}

fn sma_series(values: &[Decimal], period: usize) -> Vec<Option<Decimal>> {
    let mut out = vec![None; values.len()];
    if period == 0 || values.len() < period {
        return out;
    }
    let p_dec = Decimal::from(period as u64);
    for i in (period - 1)..values.len() {
        let sum: Decimal = values[i + 1 - period..=i].iter().copied().sum();
        out[i] = Some(sum / p_dec);
    }
    out
}

fn bollinger_series(
    values: &[Decimal],
    period: usize,
    mult: Decimal,
) -> Vec<Option<(Decimal, Decimal, Decimal)>> {
    let mut out = vec![None; values.len()];
    if period == 0 || values.len() < period {
        return out;
    }
    let p_dec = Decimal::from(period as u64);
    for i in (period - 1)..values.len() {
        let slice = &values[i + 1 - period..=i];
        let mid: Decimal = slice.iter().copied().sum::<Decimal>() / p_dec;
        let var: Decimal = slice
            .iter()
            .map(|&v| {
                let d = v - mid;
                d * d
            })
            .sum::<Decimal>()
            / p_dec;
        let sd = decimal_sqrt(var);
        out[i] = Some((mid + mult * sd, mid, mid - mult * sd));
    }
    out
}

fn donchian_series(candles: &[ParsedCandle], period: usize) -> Vec<Option<(Decimal, Decimal)>> {
    let mut out = vec![None; candles.len()];
    if period == 0 || candles.len() < period {
        return out;
    }
    for i in (period - 1)..candles.len() {
        let slice = &candles[i + 1 - period..=i];
        let hi = slice.iter().map(|c| c.high).max().unwrap_or(Decimal::ZERO);
        let lo = slice.iter().map(|c| c.low).min().unwrap_or(Decimal::ZERO);
        out[i] = Some((hi, lo));
    }
    out
}

fn rsi_series(closes: &[Decimal], period: usize) -> Vec<Option<Decimal>> {
    let mut out = vec![None; closes.len()];
    if period == 0 || closes.len() <= period {
        return out;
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
    out[period] = Some(if avg_loss <= Decimal::ZERO {
        hundred
    } else {
        hundred - (hundred / (Decimal::ONE + avg_gain / avg_loss))
    });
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
        out[i] = Some(if avg_loss <= Decimal::ZERO {
            hundred
        } else {
            hundred - (hundred / (Decimal::ONE + avg_gain / avg_loss))
        });
    }
    out
}

fn macd_series(closes: &[Decimal]) -> Vec<Option<(Decimal, Decimal, Decimal)>> {
    let mut out = vec![None; closes.len()];
    let ema12 = ema_series(closes, 12);
    let ema26 = ema_series(closes, 26);
    let mut macd_vals = Vec::new();
    let mut macd_indices = Vec::new();
    for i in 0..closes.len() {
        if let (Some(e12), Some(e26)) = (ema12[i], ema26[i]) {
            macd_vals.push(e12 - e26);
            macd_indices.push(i);
        }
    }
    let sig = ema_series(&macd_vals, 9);
    for (k, &orig_idx) in macd_indices.iter().enumerate() {
        if let Some(s) = sig[k] {
            let m = macd_vals[k];
            out[orig_idx] = Some((m, s, m - s));
        }
    }
    out
}

/// Full-screen interactive candlestick chart with pure-Decimal indicator overlays,
/// optional Volume/RSI/MACD sub-panes, and crosshair bar inspector.
#[must_use]
pub fn render_full_chart(
    candles: &[TelemetryCandleView],
    width: usize,
    height: usize,
    indicators: ChartIndicators,
    max_bars: usize,
    cursor_col: Option<usize>,
    theme: &Theme,
) -> FullChartRender {
    let parsed = parse_candles(candles);
    if parsed.is_empty() || width < 20 || height < 8 {
        return FullChartRender {
            lines: vec![Line::from(Span::styled(
                "Waiting for candle data...",
                theme.style(Tone::Muted),
            ))],
            inspected_summary: "No candles loaded".to_owned(),
            indicator_readout: String::new(),
            plot_start_col: 0,
            visible_count: 0,
        };
    }

    let closes: Vec<Decimal> = parsed.iter().map(|c| c.close).collect();
    let ema9 = if indicators.ema_9_21 {
        ema_series(&closes, 9)
    } else {
        vec![None; parsed.len()]
    };
    let ema21 = if indicators.ema_9_21 {
        ema_series(&closes, 21)
    } else {
        vec![None; parsed.len()]
    };
    let sma20 = if indicators.sma_20 {
        sma_series(&closes, 20)
    } else {
        vec![None; parsed.len()]
    };
    let bb20 = if indicators.bollinger {
        bollinger_series(&closes, 20, Decimal::TWO)
    } else {
        vec![None; parsed.len()]
    };
    let dc20 = if indicators.donchian {
        donchian_series(&parsed, 20)
    } else {
        vec![None; parsed.len()]
    };
    let rsi14 = if indicators.rsi {
        rsi_series(&closes, 14)
    } else {
        vec![None; parsed.len()]
    };
    let macd = if indicators.macd {
        macd_series(&closes)
    } else {
        vec![None; parsed.len()]
    };

    let axis_width = 11usize.min(width / 3);
    let plot_cols = width.saturating_sub(axis_width + 1).max(1);
    let cap = max_bars.clamp(10, plot_cols.max(10)).min(plot_cols);
    let start_idx = parsed.len().saturating_sub(cap);
    let visible = &parsed[start_idx..];
    let pad_cols = plot_cols.saturating_sub(visible.len());

    let mut min_low = visible[0].low;
    let mut max_high = visible[0].high;
    let mut max_vol = Decimal::ZERO;
    for (offset, c) in visible.iter().enumerate() {
        let i = start_idx + offset;
        min_low = min_low.min(c.low);
        max_high = max_high.max(c.high);
        max_vol = max_vol.max(c.volume);
        for val in [ema9[i], ema21[i], sma20[i]].into_iter().flatten() {
            min_low = min_low.min(val);
            max_high = max_high.max(val);
        }
        if let Some((u, _, l)) = bb20[i] {
            min_low = min_low.min(l);
            max_high = max_high.max(u);
        }
        if let Some((u, l)) = dc20[i] {
            min_low = min_low.min(l);
            max_high = max_high.max(u);
        }
    }
    let span = max_high - min_low;
    let mid_price = (min_low + max_high) / Decimal::TWO;
    let latest_close = visible.last().map(|c| c.close).unwrap_or(mid_price);

    let vol_rows = if indicators.volume && height >= 12 {
        2
    } else {
        0
    };
    let rsi_rows = if indicators.rsi && height >= 18 { 5 } else { 0 };
    let macd_rows = if indicators.macd && height >= 24 {
        5
    } else {
        0
    };
    let price_rows = height
        .saturating_sub(vol_rows + rsi_rows + macd_rows)
        .max(6);
    let total_half_cells = price_rows * 2;

    let selected_vis_idx = cursor_col
        .and_then(|col| col.checked_sub(pad_cols))
        .filter(|&idx| idx < visible.len())
        .unwrap_or(visible.len() - 1);
    let sel_abs = start_idx + selected_vis_idx;
    let sel_c = &parsed[sel_abs];
    let short_ts = sel_c
        .open_time_utc
        .get(..16)
        .unwrap_or(&sel_c.open_time_utc)
        .replace('T', " ");
    let inspected_summary = format!(
        "{short_ts} UTC  O {}  H {}  L {}  C {}  Vol {}",
        format_price_label(sel_c.open),
        format_price_label(sel_c.high),
        format_price_label(sel_c.low),
        format_price_label(sel_c.close),
        sel_c.volume.round_dp(3).normalize()
    );

    let mut readout_parts = Vec::new();
    if indicators.ema_9_21 {
        let e9 = ema9[sel_abs].map_or("-".to_owned(), format_price_label);
        let e21 = ema21[sel_abs].map_or("-".to_owned(), format_price_label);
        readout_parts.push(format!("EMA9 {e9}  EMA21 {e21}"));
    }
    if indicators.sma_20 {
        let s20 = sma20[sel_abs].map_or("-".to_owned(), format_price_label);
        readout_parts.push(format!("SMA20 {s20}"));
    }
    if indicators.bollinger {
        if let Some((u, m, l)) = bb20[sel_abs] {
            readout_parts.push(format!(
                "BB({} / {} / {})",
                format_price_label(u),
                format_price_label(m),
                format_price_label(l)
            ));
        }
    }
    if indicators.donchian {
        if let Some((u, l)) = dc20[sel_abs] {
            readout_parts.push(format!(
                "DC({} / {})",
                format_price_label(u),
                format_price_label(l)
            ));
        }
    }
    if indicators.rsi {
        if let Some(r) = rsi14[sel_abs] {
            readout_parts.push(format!("RSI {}", r.round_dp(1)));
        }
    }
    if indicators.macd {
        if let Some((m, s, h)) = macd[sel_abs] {
            readout_parts.push(format!(
                "MACD {}/{} ({})",
                m.round_dp(2),
                s.round_dp(2),
                h.round_dp(2)
            ));
        }
    }

    let mut out = Vec::with_capacity(price_rows + vol_rows + rsi_rows + macd_rows);
    for row in 0..price_rows {
        let top_half = (price_rows - 1 - row) * 2 + 1;
        let bot_half = (price_rows - 1 - row) * 2;
        let mut spans = Vec::with_capacity(visible.len() + 3);
        if pad_cols > 0 {
            spans.push(Span::raw(" ".repeat(pad_cols)));
        }

        for (offset, c) in visible.iter().enumerate() {
            let i = start_idx + offset;
            let tone = if c.close >= c.open {
                Tone::Ok
            } else {
                Tone::Danger
            };
            let hi_h = scale_half_cell(c.high, min_low, span, total_half_cells);
            let lo_h = scale_half_cell(c.low, min_low, span, total_half_cells);
            let b_hi_h = scale_half_cell(c.open.max(c.close), min_low, span, total_half_cells);
            let b_lo_h = scale_half_cell(c.open.min(c.close), min_low, span, total_half_cells);

            let top_in_body = top_half >= b_lo_h && top_half <= b_hi_h;
            let bot_in_body = bot_half >= b_lo_h && bot_half <= b_hi_h;
            let in_wick = top_half >= lo_h && bot_half <= hi_h;

            let in_row = |val: Option<Decimal>| -> bool {
                val.is_some_and(|v| {
                    let h = scale_half_cell(v, min_low, span, total_half_cells);
                    h == top_half || h == bot_half
                })
            };

            let (ch, mut style) = if top_in_body && bot_in_body {
                ('█', theme.style(tone))
            } else if top_in_body {
                ('▀', theme.style(tone))
            } else if bot_in_body {
                ('▄', theme.style(tone))
            } else if in_wick {
                ('│', theme.style(tone))
            } else if in_row(ema9[i]) {
                ('─', theme.style(Tone::Accent))
            } else if in_row(ema21[i]) {
                ('─', theme.style(Tone::Warn))
            } else if in_row(sma20[i]) {
                ('~', theme.style(Tone::Text))
            } else if bb20[i].is_some_and(|(u, _, l)| in_row(Some(u)) || in_row(Some(l))) {
                ('·', theme.style(Tone::Muted))
            } else if dc20[i].is_some_and(|(u, l)| in_row(Some(u)) || in_row(Some(l))) {
                ('┄', theme.style(Tone::Accent))
            } else {
                (' ', theme.style(Tone::Muted))
            };
            if offset == selected_vis_idx && cursor_col.is_some() {
                style = style.bg(theme.surface_highlight().bg.unwrap_or_default());
            }
            spans.push(Span::styled(ch.to_string(), style));
        }

        let label = if row == 0 {
            format!(" {:>w$}", format_price_label(max_high), w = axis_width)
        } else if row == price_rows - 1 {
            format!(" {:>w$}", format_price_label(min_low), w = axis_width)
        } else if row == price_rows / 2 {
            format!(" {:>w$}", format_price_label(mid_price), w = axis_width)
        } else {
            " ".repeat(axis_width + 1)
        };
        spans.push(Span::styled(label, theme.style(Tone::Muted)));
        out.push(Line::from(spans));
    }

    for r in 0..vol_rows {
        let mut spans = Vec::with_capacity(visible.len() + 3);
        if pad_cols > 0 {
            spans.push(Span::raw(" ".repeat(pad_cols)));
        }
        let total_v_levels = vol_rows * 8;
        let floor = (vol_rows - 1 - r) * 8;
        for c in visible {
            let tone = if c.close >= c.open {
                Tone::Ok
            } else {
                Tone::Danger
            };
            let level = if max_vol <= Decimal::ZERO || c.volume <= Decimal::ZERO {
                0
            } else {
                ((c.volume / max_vol) * Decimal::from(total_v_levels.saturating_sub(1)))
                    .round()
                    .to_usize()
                    .unwrap_or(0)
                    .min(total_v_levels.saturating_sub(1))
            };
            let ch = if level >= floor + 8 {
                '█'
            } else if level >= floor {
                SPARK_GLYPHS[(level - floor).min(7)]
            } else {
                ' '
            };
            spans.push(Span::styled(ch.to_string(), theme.style(tone)));
        }
        let label = if r == 0 {
            format!(" {:>w$}", format_price_label(latest_close), w = axis_width)
        } else {
            format!(" {:>w$}", "VOL", w = axis_width)
        };
        spans.push(Span::styled(
            label,
            if r == 0 {
                theme.bold(Tone::Accent)
            } else {
                theme.style(Tone::Muted)
            },
        ));
        out.push(Line::from(spans));
    }

    if rsi_rows > 0 {
        let hundred = Decimal::new(100, 0);
        for r in 0..rsi_rows {
            let mut spans = Vec::with_capacity(visible.len() + 3);
            if pad_cols > 0 {
                spans.push(Span::raw(" ".repeat(pad_cols)));
            }
            let top_h = (rsi_rows - 1 - r) * 2 + 1;
            let bot_h = (rsi_rows - 1 - r) * 2;
            let total_h = rsi_rows * 2;
            let ob_h = scale_half_cell(Decimal::new(70, 0), Decimal::ZERO, hundred, total_h);
            let os_h = scale_half_cell(Decimal::new(30, 0), Decimal::ZERO, hundred, total_h);
            for offset in 0..visible.len() {
                let i = start_idx + offset;
                if let Some(val) = rsi14[i] {
                    let h = scale_half_cell(val, Decimal::ZERO, hundred, total_h);
                    if h == top_h || h == bot_h {
                        let tone = if val >= Decimal::new(70, 0) {
                            Tone::Danger
                        } else if val <= Decimal::new(30, 0) {
                            Tone::Ok
                        } else {
                            Tone::Accent
                        };
                        spans.push(Span::styled("•", theme.style(tone)));
                        continue;
                    }
                }
                if ob_h == top_h || ob_h == bot_h || os_h == top_h || os_h == bot_h {
                    spans.push(Span::styled("·", theme.style(Tone::Muted)));
                } else {
                    spans.push(Span::raw(" "));
                }
            }
            let label = if r == 0 {
                format!(" {:>w$}", "RSI 70", w = axis_width)
            } else if r == rsi_rows - 1 {
                format!(" {:>w$}", "RSI 30", w = axis_width)
            } else {
                " ".repeat(axis_width + 1)
            };
            spans.push(Span::styled(label, theme.style(Tone::Muted)));
            out.push(Line::from(spans));
        }
    }

    if macd_rows > 0 {
        let mut max_abs = Decimal::ZERO;
        for offset in 0..visible.len() {
            if let Some((m, s, h)) = macd[start_idx + offset] {
                max_abs = max_abs.max(m.abs()).max(s.abs()).max(h.abs());
            }
        }
        let span_m = max_abs * Decimal::TWO;
        let min_m = -max_abs;
        let total_h = macd_rows * 2;
        let zero_h = scale_half_cell(Decimal::ZERO, min_m, span_m, total_h);
        for r in 0..macd_rows {
            let mut spans = Vec::with_capacity(visible.len() + 3);
            if pad_cols > 0 {
                spans.push(Span::raw(" ".repeat(pad_cols)));
            }
            let top_h = (macd_rows - 1 - r) * 2 + 1;
            let bot_h = (macd_rows - 1 - r) * 2;
            for offset in 0..visible.len() {
                if let Some((_, _, hist)) = macd[start_idx + offset] {
                    let h_cell = scale_half_cell(hist, min_m, span_m, total_h);
                    let lo = h_cell.min(zero_h);
                    let hi = h_cell.max(zero_h);
                    if top_h >= lo && bot_h <= hi {
                        let tone = if hist >= Decimal::ZERO {
                            Tone::Ok
                        } else {
                            Tone::Danger
                        };
                        spans.push(Span::styled("┃", theme.style(tone)));
                        continue;
                    }
                }
                if zero_h == top_h || zero_h == bot_h {
                    spans.push(Span::styled("─", theme.style(Tone::Muted)));
                } else {
                    spans.push(Span::raw(" "));
                }
            }
            let label = if r == 0 {
                format!(" {:>w$}", "MACD", w = axis_width)
            } else {
                " ".repeat(axis_width + 1)
            };
            spans.push(Span::styled(label, theme.style(Tone::Muted)));
            out.push(Line::from(spans));
        }
    }

    FullChartRender {
        lines: out,
        inspected_summary,
        indicator_readout: readout_parts.join("  |  "),
        plot_start_col: pad_cols,
        visible_count: visible.len(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn candlestick_renderer_produces_ohlc_and_volume_rows() {
        let candles = vec![
            TelemetryCandleView {
                open_time_utc: "2026-12-15T12:00:00Z".to_owned(),
                open: "100".to_owned(),
                high: "110".to_owned(),
                low: "95".to_owned(),
                close: "108".to_owned(),
                volume: "1.5".to_owned(),
            },
            TelemetryCandleView {
                open_time_utc: "2026-12-15T12:05:00Z".to_owned(),
                open: "108".to_owned(),
                high: "109".to_owned(),
                low: "98".to_owned(),
                close: "99".to_owned(),
                volume: "2.5".to_owned(),
            },
        ];
        let theme = Theme::from_depth(crate::theme::ColorDepth::Mono);
        let lines = render_candlestick_lines(&candles, 32, 8, &theme);
        assert_eq!(lines.len(), 8);
        let joined: String = lines
            .iter()
            .map(|l| {
                l.spans
                    .iter()
                    .map(|s| s.content.as_ref())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(joined.contains("110.00"));
        assert!(joined.contains("95.00"));
        assert!(joined.contains("99.00"));
        assert!(joined.contains('█') || joined.contains('▀') || joined.contains('▄'));
    }

    #[test]
    fn full_chart_renders_all_decimal_overlays_and_subpanes() {
        let candles: Vec<TelemetryCandleView> = (0..40)
            .map(|i| {
                let base = 100 + (i % 7) * 2 + (i / 3);
                TelemetryCandleView {
                    open_time_utc: format!("2026-12-15T12:{:02}:00Z", i % 60),
                    open: format!("{base}"),
                    high: format!("{}", base + 3),
                    low: format!("{}", base - 2),
                    close: format!("{}", base + 1),
                    volume: format!("{}", 10 + i),
                }
            })
            .collect();
        let theme = Theme::from_depth(crate::theme::ColorDepth::Mono);
        let ind = ChartIndicators {
            ema_9_21: true,
            sma_20: true,
            bollinger: true,
            donchian: true,
            volume: true,
            rsi: true,
            macd: true,
        };
        let rendered = render_full_chart(&candles, 80, 30, ind, 60, Some(15), &theme);
        assert_eq!(rendered.lines.len(), 30);
        assert!(rendered.inspected_summary.contains("UTC"));
        assert!(rendered.indicator_readout.contains("EMA9"));
        assert!(rendered.indicator_readout.contains("SMA20"));
        assert!(rendered.indicator_readout.contains("BB("));
        assert!(rendered.indicator_readout.contains("DC("));
        assert!(rendered.indicator_readout.contains("RSI"));
        assert!(rendered.indicator_readout.contains("MACD"));
    }
}
