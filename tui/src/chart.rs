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
    open: Decimal,
    high: Decimal,
    low: Decimal,
    close: Decimal,
    volume: Decimal,
}

fn parse_candles(candles: &[TelemetryCandleView]) -> Vec<ParsedCandle> {
    candles
        .iter()
        .filter_map(|c| {
            Some(ParsedCandle {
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
}
