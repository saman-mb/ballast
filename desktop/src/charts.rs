//! Read-only chart workstation. All times are UTC seconds.

#[cfg(test)]
#[path = "charts/tests.rs"]
mod tests;

#[path = "charts/layout.rs"]
mod layout;
use layout::{prior_curve, Plot};
#[path = "charts/paint.rs"]
mod paint;
#[path = "charts/studies.rs"]
mod studies;

use egui::{pos2, vec2, Color32, Pos2, Rect, Ui};
use std::{
    collections::{HashMap, VecDeque},
    ops::Range,
    time::Duration,
};
use studies::{Studies, Study, STUDIES};

#[derive(Clone, Debug, PartialEq)]
pub struct Bar {
    pub time: i64,
    pub open: f64,
    pub high: f64,
    pub low: f64,
    pub close: f64,
    pub volume: f64,
}

#[derive(Clone)]
pub struct Marker {
    pub time: i64,
    pub label: String,
    pub detail: String,
}

fn marker_index(bars: &[Bar], time: i64, replay: bool) -> Option<usize> {
    let last = bars.last()?.time;
    // A marker inside an unfinished candle is still in the future at replay's cursor.
    if time > last {
        let duration = last.saturating_sub(bars.get(bars.len().checked_sub(2)?)?.time);
        if replay || time >= last.saturating_add(duration) {
            return None;
        }
    }
    bars.partition_point(|b| b.time <= time).checked_sub(1)
}

#[derive(Debug, Clone, Copy, Default, PartialEq, serde::Serialize, serde::Deserialize)]
enum Style {
    #[default]
    Candles,
    Ohlc,
    Line,
    Area,
}
const STYLES: [Style; 4] = [Style::Candles, Style::Ohlc, Style::Line, Style::Area];
impl Style {
    fn title(self) -> &'static str {
        match self {
            Self::Candles => "Candles",
            Self::Ohlc => "OHLC",
            Self::Line => "Line",
            Self::Area => "Area",
        }
    }
}

#[derive(Clone, Copy, Default, PartialEq)]
enum Tool {
    #[default]
    Cursor,
    Level,
    Trend,
    Measure,
    Fib,
}
impl Tool {
    fn title(self) -> &'static str {
        match self {
            Self::Cursor => "Draw",
            Self::Level => "Horizontal level",
            Self::Trend => "Trend line",
            Self::Measure => "Measure",
            Self::Fib => "Fibonacci",
        }
    }
}

#[derive(Clone, Copy)]
struct Anchor {
    time: i64,
    price: f64,
}

#[derive(Clone, Copy)]
struct Drawing {
    tool: Tool,
    a: Anchor,
    b: Anchor,
}

struct Replay {
    bars: Vec<Bar>,
    end: usize,
    speed: usize,
    next_step: Option<f64>,
}

impl Replay {
    fn new(bars: &[Bar]) -> Self {
        Self {
            bars: bars.to_vec(),
            end: (bars.len() / 2).max(1),
            speed: 1,
            next_step: None,
        }
    }

    fn visible(&self) -> &[Bar] {
        &self.bars[..self.end]
    }

    fn controls(&mut self, ui: &mut Ui) {
        let now = ui.input(|i| i.time);
        let len = self.bars.len();
        if let Some(mut step) = self.next_step {
            if now >= step {
                self.end = (self.end + 1).min(len);
                step = now + 1. / self.speed as f64;
            }
            self.next_step = (self.end < len).then_some(step);
            ui.ctx()
                .request_repaint_after(Duration::from_secs_f64((step - now).max(0.)));
        }
        ui.horizontal_wrapped(|ui| {
            let play = if self.next_step.is_some() {
                "Pause"
            } else {
                "Play"
            };
            if ui.button(play).clicked() {
                if self.end == len {
                    self.end = 1;
                }
                self.next_step = if self.next_step.is_some() {
                    None
                } else {
                    ui.ctx().request_repaint();
                    Some(now + 1. / self.speed as f64)
                };
            }
            if ui
                .add_enabled(self.end > 1, egui::Button::new("−1"))
                .clicked()
            {
                self.end -= 1;
                self.next_step = None;
            }
            if ui
                .add_enabled(self.end < len, egui::Button::new("+1"))
                .clicked()
            {
                self.end += 1;
                self.next_step = None;
            }
            egui::ComboBox::from_id_salt("speed")
                .width(56.)
                .selected_text(format!("{}×", self.speed))
                .show_ui(ui, |ui| {
                    for speed in [1, 2, 5, 10] {
                        ui.selectable_value(&mut self.speed, speed, format!("{speed}×"));
                    }
                });
            ui.spacing_mut().slider_width = (ui.available_width() - 240.).clamp(90., 480.);
            if ui
                .add(egui::Slider::new(&mut self.end, 1..=len).show_value(false))
                .changed()
            {
                self.next_step = None;
            }
            ui.monospace(format!(
                "{} / {}   {} UTC",
                self.end,
                len,
                timestamp(self.visible().last().unwrap().time, "%d %b %H:%M")
            ));
        });
    }
}

struct Alert {
    symbol: String,
    at: f64,
    above: bool,
}

#[derive(Clone, Copy, PartialEq)]
struct View {
    count: usize,
    offset: f32,
}

impl Default for View {
    fn default() -> Self {
        Self {
            count: 100,
            offset: 0.,
        }
    }
}

impl View {
    fn range(&mut self, len: usize) -> Range<usize> {
        let count = self.count.min(len);
        self.offset = self.offset.clamp(0., (len - count) as f32);
        let end = len - self.offset.round() as usize;
        end - count..end
    }

    fn zoom(&mut self, len: usize, factor: f32, focus: f32) {
        if len == 0 {
            return;
        }
        let old = self.count.min(len);
        self.count = ((old as f32 * factor).round() as usize).clamp(8.min(len), len);
        self.offset += (old as f32 - self.count as f32) * (1. - focus.clamp(0., 1.));
    }
}

pub struct Charts {
    symbol: String,
    interval: String,
    plots: [Plot; 2],
    studies: [Studies; 2],
    view: View,
    detached: bool,
    window_size: [f32; 2],
    restored: bool,
    crosshair: [Option<i64>; 2],
    tool: Tool,
    drawings: Vec<Drawing>,
    anchor: Option<Anchor>,
    replay: Option<Replay>,
    quotes: HashMap<String, f64>,
    alerts: Vec<Alert>,
    target: String,
    fired: VecDeque<String>,
}

impl Default for Charts {
    fn default() -> Self {
        Self {
            symbol: String::new(),
            interval: String::new(),
            plots: [Plot::default(), Plot::comparison()],
            studies: Default::default(),
            view: View::default(),
            detached: false,
            window_size: [940., 640.],
            restored: false,
            crosshair: [None; 2],
            tool: Tool::Cursor,
            drawings: Vec::new(),
            anchor: None,
            replay: None,
            quotes: HashMap::new(),
            alerts: vec![],
            target: String::new(),
            fired: VecDeque::new(),
        }
    }
}

impl Charts {
    pub fn take_alert(&mut self) -> Option<String> {
        self.fired.pop_front()
    }

    fn arm(&mut self, symbol: &str, at: f64, price: f64) {
        self.alerts.push(Alert {
            symbol: symbol.into(),
            at,
            above: at > price,
        });
    }

    /// Call with observed market prices only. Replay never feeds this path.
    pub fn watch(&mut self, symbol: &str, price: f64) {
        if !price.is_finite() || price <= 0. {
            return;
        }
        self.quotes.insert(symbol.into(), price);
        self.check_alerts(symbol, price);
    }

    fn check_alerts(&mut self, symbol: &str, price: f64) {
        if self.replay.is_some() && symbol == self.symbol {
            return;
        }
        self.alerts.retain(|alert| {
            let reached = if alert.above {
                price >= alert.at
            } else {
                price <= alert.at
            };
            if symbol == alert.symbol && reached {
                let direction = if alert.above { "above" } else { "below" };
                self.fired.push_back(format!(
                    "{symbol} at {price} · alert at or {direction} {}",
                    alert.at
                ));
                false
            } else {
                true
            }
        });
    }

    pub fn replaying(&self) -> bool {
        self.replay.is_some()
    }

    fn reset_view(&mut self) {
        self.view.offset = 0.;
        self.crosshair = [None; 2];
        self.anchor = None;
        self.tool = Tool::Cursor;
        self.drawings.clear();
        self.target.clear();
    }

    pub fn show(
        &mut self,
        ui: &mut Ui,
        symbol: &str,
        interval: &str,
        bars: &[Bar],
        markers: &[Marker],
    ) {
        if self.symbol != symbol || self.interval != interval {
            self.symbol = symbol.into();
            self.interval = interval.into();
            self.replay = None;
            self.reset_view();
        }
        self.restore_layout(ui.ctx());
        self.toolbar(ui, symbol, bars);
        if let Some(latest) = bars.last().filter(|_| !self.quotes.contains_key(symbol)) {
            self.check_alerts(symbol, latest.close);
        }
        // Freeze the source and pass only the disclosed prefix to navigation,
        // scaling, indicators, inspection, markers and drawing tools.
        let mut replay = self.replay.take();
        let replaying = replay.is_some();
        let bars = if let Some(session) = &mut replay {
            let end = session.end;
            session.controls(ui);
            if session.end != end {
                self.view.offset = 0.;
                self.anchor = None;
            }
            session.visible()
        } else {
            bars
        };

        if !self.detached {
            self.crosshair[1] = None;
        }
        self.show_plot(ui, bars, markers, 0, replaying);
        if self.detached {
            self.show_comparison(ui.ctx(), bars, markers, replaying);
        }
        self.replay = replay;
        self.save_layout(ui.ctx());
    }

    fn show_plot(
        &mut self,
        ui: &mut Ui,
        bars: &[Bar],
        markers: &[Marker],
        pane: usize,
        replaying: bool,
    ) {
        self.studies[pane].update(bars, self.plots[pane].enabled);
        self.crosshair[pane] = None;
        let (rect, response) = ui.allocate_exact_size(
            ui.available_size().max(vec2(1., 1.)),
            egui::Sense::click_and_drag(),
        );
        if !bars.is_empty() && rect.width() >= 180. && rect.height() >= 100. {
            self.canvas(ui, response, bars, markers, pane, replaying);
        } else {
            let message = if bars.is_empty() {
                "No bars for this market and interval"
            } else {
                "Enlarge the chart to see prices"
            };
            ui.painter().text(
                rect.center(),
                egui::Align2::CENTER_CENTER,
                message,
                egui::FontId::proportional(14.),
                ui.visuals().weak_text_color(),
            );
        }
    }

    fn toolbar(&mut self, ui: &mut Ui, symbol: &str, bars: &[Bar]) {
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 5.;
            self.plots[0].controls(ui);
            ui.toggle_value(&mut self.detached, "Compare")
                .on_hover_text(
                    "Open a linked chart window with independent indicators for a second display.",
                );
            ui.menu_button(self.tool.title(), |ui| {
                for tool in [
                    Tool::Cursor,
                    Tool::Level,
                    Tool::Trend,
                    Tool::Measure,
                    Tool::Fib,
                ] {
                    let label = if tool == Tool::Cursor {
                        "Crosshair"
                    } else {
                        tool.title()
                    };
                    if ui.selectable_value(&mut self.tool, tool, label).clicked() {
                        self.anchor = None;
                        ui.close();
                    }
                }
                ui.separator();
                if ui
                    .add_enabled(!self.drawings.is_empty(), egui::Button::new("Undo last"))
                    .clicked()
                {
                    self.drawings.pop();
                }
                if ui.button("Clear drawings").clicked() {
                    self.drawings.clear();
                    self.anchor = None;
                }
                ui.weak("Drawings last until you switch charts.");
            });
            let alert_label = if self.alerts.is_empty() {
                "Alerts".into()
            } else {
                format!("Alerts ({})", self.alerts.len())
            };
            ui.add_enabled_ui(self.replay.is_none(), |ui| {
                ui.menu_button(alert_label, |ui| {
                    ui.strong("One-time price alert");
                    ui.weak("Active during this session. Paused in replay.");
                    if let Some(last) = self
                        .quotes
                        .get(symbol)
                        .copied()
                        .or_else(|| bars.last().map(|b| b.close))
                    {
                        ui.monospace(format!("{symbol}  {last}"));
                        ui.horizontal(|ui| {
                            let response = ui.add(
                                egui::TextEdit::singleline(&mut self.target)
                                    .hint_text("Target price")
                                    .desired_width(120.),
                            );
                            let value = self
                                .target
                                .trim()
                                .parse::<f64>()
                                .ok()
                                .filter(|v| v.is_finite() && *v > 0. && *v != last);
                            let label = if value.is_some_and(|x| x < last) {
                                "At or below"
                            } else {
                                "At or above"
                            };
                            let clicked = ui
                                .add_enabled(value.is_some(), egui::Button::new(label))
                                .clicked();
                            if let Some(at) = value.filter(|_| {
                                clicked
                                    || response.lost_focus()
                                        && ui.input(|i| i.key_pressed(egui::Key::Enter))
                            }) {
                                self.arm(symbol, at, last);
                                self.target.clear();
                            }
                        });
                    }
                    self.alerts.retain(|alert| {
                        let sign = if alert.above { "≥" } else { "≤" };
                        ui.horizontal(|ui| {
                            ui.monospace(format!("{} {sign} {}", alert.symbol, alert.at));
                            !ui.small_button("Remove").clicked()
                        })
                        .inner
                    });
                });
            });
            let replay_label = if self.replay.is_some() {
                "Exit replay"
            } else {
                "Replay"
            };
            if ui
                .add_enabled(
                    self.replay.is_some() || bars.len() > 1,
                    egui::Button::new(replay_label),
                )
                .clicked()
            {
                self.replay = self.replay.is_none().then(|| Replay::new(bars));
                self.reset_view();
            }
            if ui
                .button("Snapshot")
                .on_hover_text("Save a PNG of the window")
                .clicked()
            {
                ui.ctx()
                    .send_viewport_cmd(egui::ViewportCommand::Screenshot(Default::default()));
            }
            ui.separator();
            if ui.small_button("−").on_hover_text("Zoom out").clicked() {
                self.view
                    .zoom(self.replay.as_ref().map_or(bars.len(), |r| r.end), 1.35, 1.);
            }
            if ui.small_button("+").on_hover_text("Zoom in").clicked() {
                self.view
                    .zoom(self.replay.as_ref().map_or(bars.len(), |r| r.end), 0.75, 1.);
            }
            if ui
                .small_button("Fit")
                .on_hover_text("Show all available bars")
                .clicked()
            {
                self.view = View {
                    count: usize::MAX,
                    offset: 0.,
                };
            }
            if ui
                .small_button("Latest")
                .on_hover_text("Show the latest 100 bars")
                .clicked()
            {
                self.view = View::default();
            }
            if ui.available_width() > 194. {
                ui.weak("Drag to pan  ·  Scroll to zoom");
            }
        });
        if self.tool != Tool::Cursor {
            let text = if self.tool == Tool::Level {
                "Click a price to mark it"
            } else if self.anchor.is_some() {
                "Click the end point"
            } else {
                "Click the start point"
            };
            ui.weak(format!("{text}  ·  Esc to cancel"));
            if ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                self.tool = Tool::Cursor;
                self.anchor = None;
            }
        }
    }
}

fn timestamp(secs: i64, format: &str) -> String {
    chrono::DateTime::from_timestamp(secs, 0)
        .map(|t| t.format(format).to_string())
        .unwrap_or_default()
}
