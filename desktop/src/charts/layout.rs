//! The two views share time and navigation. Only display preferences persist.
use super::*;
use egui::{Context, Id, ViewportBuilder, ViewportClass, ViewportId};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Serialize, Deserialize)]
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

    pub(super) fn controls(&mut self, ui: &mut Ui) {
        egui::ComboBox::from_id_salt("chart-type")
            .width(90.)
            .selected_text(self.style.title())
            .show_ui(ui, |ui| {
                for style in STYLES {
                    ui.selectable_value(&mut self.style, style, style.title());
                }
            });
        ui.menu_button("Indicators", |ui| {
            for study in STUDIES {
                if study == Study::Volume {
                    ui.separator();
                }
                ui.checkbox(&mut self.enabled[study as usize], study.title());
            }
            ui.separator();
            ui.checkbox(&mut self.events, "Event markers");
            ui.checkbox(&mut self.overview, "Overview strip");
            ui.checkbox(&mut self.previous, "Previous period")
                .on_hover_text(
                "Compare the preceding equal number of bars, rebased to this period’s first open.",
            );
        });
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct Layout {
    plots: [Plot; 2],
    detached: bool,
    window_size: [f32; 2],
    // Fit all is independent of platform word size.
    zoom: Option<usize>,
}
fn layout_id() -> Id {
    Id::new("ballast.chart.layout.v1")
}

impl Charts {
    pub(super) fn restore_layout(&mut self, ctx: &Context) {
        if self.restored {
            return;
        }
        self.restored = true;
        if let Some(prefs) = ctx.data_mut(|data| data.get_persisted::<Layout>(layout_id())) {
            self.plots = prefs.plots;
            self.detached = prefs.detached;
            self.window_size = prefs.window_size;
            self.view.count = prefs.zoom.map_or(usize::MAX, |z| z.max(1));
        }
    }
    pub(super) fn save_layout(&self, ctx: &Context) {
        let prefs = Layout {
            plots: self.plots,
            detached: self.detached,
            window_size: self.window_size,
            zoom: (self.view.count != usize::MAX).then_some(self.view.count),
        };
        ctx.data_mut(|data| data.insert_persisted(layout_id(), prefs));
    }

    pub(super) fn show_comparison(
        &mut self,
        ctx: &Context,
        bars: &[Bar],
        markers: &[Marker],
        replaying: bool,
    ) {
        let id = ViewportId::from_hash_of("ballast.chart.comparison");
        let title = format!(
            "{}  ·  {}  ·  Ballast comparison",
            self.symbol, self.interval
        );
        let builder = ViewportBuilder::default()
            .with_title(&title)
            .with_inner_size(self.window_size)
            .with_min_inner_size([370., 310.]);
        let mut open = true;
        let before = (self.view, self.crosshair[1]);
        ctx.show_viewport_immediate(id, builder, |ctx, class| {
            if class == ViewportClass::Embedded {
                egui::Window::new(&title)
                    .id(Id::new("ballast.chart.embedded"))
                    .default_size([740., 470.])
                    .min_size([320., 240.])
                    .open(&mut open)
                    .show(ctx, |ui| {
                        self.comparison_panel(ui, bars, markers, replaying)
                    });
            } else if ctx.input(|i| i.viewport().close_requested()) {
                open = false;
            } else {
                // Avoid restoring stale monitor coordinates after a display is unplugged.
                ctx.input(|i| {
                    let v = i.viewport();
                    if v.maximized != Some(true)
                        && v.fullscreen != Some(true)
                        && v.minimized != Some(true)
                    {
                        if let Some(rect) =
                            v.inner_rect.filter(|r| r.is_positive() && r.is_finite())
                        {
                            self.window_size = [rect.width(), rect.height()];
                        }
                    }
                });
                egui::CentralPanel::default().show(ctx, |ui| {
                    self.comparison_panel(ui, bars, markers, replaying)
                });
            }
        });
        self.detached &= open;
        if !self.detached || before != (self.view, self.crosshair[1]) {
            ctx.request_repaint_of(ViewportId::ROOT);
        }
    }

    fn comparison_panel(&mut self, ui: &mut Ui, bars: &[Bar], markers: &[Marker], replaying: bool) {
        ui.push_id("chart-comparison", |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.strong(format!("{}  {}", self.symbol, self.interval));
                self.plots[1].controls(ui);
                ui.toggle_value(&mut self.plots[1].previous, "Previous period")
                    .on_hover_text("Rebase the previous range to the current opening price.");
                let range = self.view.range(bars.len());
                if self.plots[1].previous
                    && bars.len() > 1
                    && range.start < range.len()
                    && ui.small_button("Fit two periods").clicked()
                {
                    self.view = View {
                        count: bars.len() / 2,
                        offset: 0.,
                    };
                }
                if ui.button("Close comparison").clicked() {
                    self.detached = false;
                }
            });
            if replaying {
                if let Some(bar) = bars.last() {
                    ui.weak(format!(
                        "Replay  ·  {} UTC  ·  Controlled from Markets",
                        timestamp(bar.time, "%d %b %Y %H:%M")
                    ));
                }
            } else {
                ui.weak("Zoom, cursor and drawings follow the main chart");
            }
            self.show_plot(ui, bars, markers, 1, replaying);
        });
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
