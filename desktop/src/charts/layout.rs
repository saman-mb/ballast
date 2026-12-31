//! The two views share time and navigation. Only display preferences persist.
use super::*;
use rune::{Key, SharedWindowSpec, WindowPlacement};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, PartialEq, Serialize, Deserialize)]
pub(super) struct Plot {
    pub style: Style,
    pub enabled: [bool; STUDIES.len()],
    pub overview: bool,
    pub events: bool,
    pub previous: bool,
}

impl Default for Plot {
    fn default() -> Self {
        let mut enabled = [false; STUDIES.len()];
        enabled[Study::Volume as usize] = true;
        enabled[Study::Ema as usize] = true;
        Self {
            style: Style::Candles,
            enabled,
            overview: true,
            events: true,
            previous: false,
        }
    }
}

impl Plot {
    pub(super) fn comparison() -> Self {
        let mut enabled = [false; STUDIES.len()];
        enabled[Study::Rsi as usize] = true;
        enabled[Study::Macd as usize] = true;
        Self {
            style: Style::Area,
            enabled,
            overview: false,
            events: true,
            previous: false,
        }
    }
}

const WINDOW: &str = "ballast-chart-comparison";

#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct Layout {
    plots: [Plot; 2],
    detached: bool,
    window_size: [f32; 2],
    // Fit all is independent of platform word size.
    zoom: Option<usize>,
}

impl Default for Layout {
    fn default() -> Self {
        Charts::default().layout()
    }
}

impl Charts {
    /// Drop all market state on session changes. Preserve the actual native window
    /// so the next poll does not try to open a duplicate window with the same key.
    pub fn reset(&mut self, prefs: Layout) {
        *self = Self {
            window_open: self.window_open,
            ..Self::default()
        };
        self.plots = prefs.plots;
        self.detached = prefs.detached;
        self.view.count = prefs.zoom.map_or(usize::MAX, |z| z.max(1));
        if prefs.window_size.iter().all(|n| n.is_finite() && *n > 0.) {
            self.window_size = prefs.window_size;
        }
    }

    pub(super) fn layout(&self) -> Layout {
        Layout {
            plots: self.plots,
            detached: self.detached,
            window_size: self.window_size,
            zoom: (self.view.count != usize::MAX).then_some(self.view.count),
        }
    }

    fn comparison_spec(&self) -> SharedWindowSpec<Desk> {
        let [w, h] = self.window_size;
        SharedWindowSpec::new(
            WINDOW,
            "Ballast  ·  Market comparison",
            (w, h),
            Desk::comparison,
        )
        .min_size((370., 310.))
        .on_placement(Desk::chart_placement)
        .on_key(|s, event, _| {
            event.key == Key::Escape && (s.charts.menus[1].take().is_some() || s.charts.escape())
        })
        .on_open_failed(|s, _, _| s.say("Could not open the comparison window."))
        .on_close(Desk::comparison_closed)
    }

    pub(super) fn open_comparison(&mut self, tx: &mut Tx) {
        if !self.window_open {
            self.window_open = true;
            tx.open_shared_window(self.comparison_spec());
        }
    }

    pub(super) fn close_comparison(&mut self, tx: &mut Tx) {
        self.window_open = false;
        self.menus[1] = None;
        self.crosshair[1] = None;
        self.pointer[1] = None;
        tx.in_window(WINDOW, Tx::close_window);
    }
}

impl Desk {
    pub(super) fn save_chart_layout(&mut self) {
        let prefs = self.charts.layout();
        if self.prefs.chart_layout != prefs {
            self.prefs.chart_layout = prefs;
            self.save();
        }
    }

    pub(super) fn toggle_comparison(&mut self, tx: &mut Tx) {
        self.charts.detached = !self.charts.detached;
        if self.charts.detached {
            self.charts.open_comparison(tx);
        } else {
            self.charts.close_comparison(tx);
        }
        self.save_chart_layout();
    }

    pub(super) fn comparison_closed(&mut self, _: &mut Tx) {
        // Leaving Markets temporarily closes the native window. In that case keep
        // the preference so that returning restores comparison and its studies.
        if self.charts.window_open {
            self.charts.window_open = false;
            self.charts.detached = false;
            self.charts.pointer[1] = None;
            self.charts.crosshair[1] = None;
            self.charts.menus[1] = None;
            self.save_chart_layout();
        }
    }

    pub(super) fn chart_placement(&mut self, p: WindowPlacement, _: &mut Tx) -> bool {
        // Save points, not physical pixels or a position on a potentially unplugged display.
        if !p.maximized && !p.full_screen && !p.minimized && p.scale.is_finite() && p.scale > 0. {
            let (w, h) = p.content_size;
            if w > 0 && h > 0 {
                self.charts.window_size = [w as f32 / p.scale as f32, h as f32 / p.scale as f32];
                self.save_chart_layout();
            }
        }
        false
    }
}

/// Overlay the immediately previous equal-length window on the current
/// opening price. A partial prior period is not a like-for-like comparison.
pub(super) fn prior_curve(bars: &[Bar], range: Range<usize>) -> Option<Vec<f64>> {
    let prior = bars.get(range.start.checked_sub(range.len())?..range.start)?;
    let base = prior.first()?.open;
    if base <= 0. || range.end > bars.len() {
        return None;
    }
    let ratio = bars[range.start].open / base;
    Some(prior.iter().map(|b| b.close * ratio).collect())
}
