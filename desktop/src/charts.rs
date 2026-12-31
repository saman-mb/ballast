//! Read-only chart workstation. All times are UTC seconds.

#[cfg(test)]
#[path = "charts/tests.rs"]
mod tests;

#[path = "charts/layout.rs"]
mod layout;
pub use layout::Layout;
use layout::{prior_curve, Plot};
#[path = "charts/controls.rs"]
mod controls;
#[path = "charts/input.rs"]
mod input;
#[path = "charts/paint.rs"]
mod paint;
#[path = "charts/studies.rs"]
mod studies;

use crate::{
    model::{fixed, markers, market, rows, s, PERIODS},
    style::{figure, flow, font, line, space, Ink},
    Desk,
};
use rune::{col, el, row, text, Color, Cx, El, TextEdit, Tx};
use std::{
    cell::RefCell,
    collections::{HashMap, VecDeque},
    ops::Range,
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

    fn play_pause(&mut self, now: f64) {
        if self.next_step.take().is_none() {
            if self.end == self.bars.len() {
                self.end = 1;
            }
            self.next_step = Some(now + 1. / self.speed as f64);
        }
    }

    fn advance(&mut self, now: f64) -> bool {
        if !self.next_step.is_some_and(|step| now >= step) {
            return false;
        }
        self.end = (self.end + 1).min(self.bars.len());
        self.next_step = (self.end < self.bars.len()).then_some(now + 1. / self.speed as f64);
        true
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Menu {
    Instrument,
    Style,
    Indicators,
    Draw,
    Alerts,
}

struct Alert {
    id: u64,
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
    studies: [RefCell<Studies>; 2],
    view: View,
    detached: bool,
    window_size: [f32; 2],
    window_open: bool,
    menus: [Option<Menu>; 2],
    pointer: [Option<[f32; 2]>; 2],
    crosshair: [Option<i64>; 2],
    tool: Tool,
    drawings: Vec<Drawing>,
    anchor: Option<Anchor>,
    replay: Option<Replay>,
    quotes: HashMap<String, f64>,
    alerts: Vec<Alert>,
    next_alert: u64,
    target: TextEdit,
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
            window_open: false,
            menus: [None; 2],
            pointer: [None; 2],
            crosshair: [None; 2],
            tool: Tool::Cursor,
            drawings: Vec::new(),
            anchor: None,
            replay: None,
            quotes: HashMap::new(),
            alerts: vec![],
            next_alert: 0,
            target: TextEdit::new(""),
            fired: VecDeque::new(),
        }
    }
}

impl Charts {
    pub fn take_alert(&mut self) -> Option<String> {
        self.fired.pop_front()
    }

    fn arm(&mut self, symbol: &str, at: f64, price: f64) {
        if self.replaying()
            || !at.is_finite()
            || !price.is_finite()
            || at <= 0.
            || price <= 0.
            || at == price
        {
            return;
        }
        self.alerts.push(Alert {
            id: self.next_alert,
            symbol: symbol.into(),
            at,
            above: at > price,
        });
        self.next_alert += 1;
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
        self.menus = [None; 2];
        self.pointer = [None; 2];
        self.anchor = None;
        self.tool = Tool::Cursor;
        self.drawings.clear();
        self.target.clear();
    }

    pub fn select(&mut self, symbol: &str, interval: &str) {
        if self.symbol != symbol || self.interval != interval {
            self.symbol = symbol.into();
            self.interval = interval.into();
            self.replay = None;
            self.reset_view();
        }
    }

    pub fn candles(&mut self, bars: &[Bar]) {
        if let Some(last) = bars
            .last()
            .filter(|_| !self.quotes.contains_key(&self.symbol))
        {
            self.check_alerts(&self.symbol.clone(), last.close);
        }
    }

    fn visible<'a>(&'a self, bars: &'a [Bar]) -> &'a [Bar] {
        self.replay.as_ref().map_or(bars, Replay::visible)
    }

    fn toggle_replay(&mut self, bars: &[Bar]) {
        self.replay = (self.replay.is_none() && bars.len() > 1).then(|| Replay::new(bars));
        self.reset_view();
    }

    fn cursor_changed(&mut self) {
        self.view.offset = 0.;
        self.anchor = None;
        self.crosshair = [None; 2];
        self.pointer = [None; 2];
    }

    fn seek(&mut self, end: usize) {
        if let Some(replay) = &mut self.replay {
            replay.end = end.clamp(1, replay.bars.len());
            replay.next_step = None;
            self.cursor_changed();
        }
    }

    pub fn poll(&mut self, now: f64, tx: &mut Tx) -> bool {
        if self.detached && !self.window_open {
            self.open_comparison(tx);
        }
        let Some(session) = &mut self.replay else {
            return false;
        };
        let moved = session.advance(now);
        if let Some(next) = session.next_step {
            tx.wake_at(next);
        }
        if moved {
            self.cursor_changed();
        }
        moved
    }

    /// The layout remembers whether to reopen comparison on returning to Markets.
    pub fn suspend(&mut self, tx: &mut Tx) {
        if self.window_open {
            self.close_comparison(tx);
        }
        if let Some(replay) = &mut self.replay {
            replay.next_step = None;
        }
        self.pointer = [None; 2];
        self.crosshair = [None; 2];
        self.menus = [None; 2];
    }

    pub fn escape(&mut self) -> bool {
        if self.menus[0].take().is_some() {
            return true;
        }
        if self.tool == Tool::Cursor {
            return false;
        }
        self.tool = Tool::Cursor;
        self.anchor = None;
        true
    }
}

fn timestamp(secs: i64, format: &str) -> String {
    chrono::DateTime::from_timestamp(secs, 0)
        .map(|t| t.format(format).to_string())
        .unwrap_or_default()
}
