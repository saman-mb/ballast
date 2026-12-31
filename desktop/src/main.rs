#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]
#![forbid(unsafe_code)]
mod analyst;
mod charts;
mod local;
mod model;
mod research;
mod resident;
#[cfg(test)]
mod tests;
mod window;
mod worker;
use analyst::proposal;
use model::*;
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
enum Page {
    Overview,
    Markets,
    Strategies,
    Activity,
    Analytics,
    Analyst,
    Research,
    Risk,
    Settings,
}
#[derive(Debug, Clone, PartialEq)]
enum Change {
    Strategy(String, String),
    Shadows(bool),
    Halt,
    Clear,
    Shutdown,
    Start,
}
mod calendar;
mod controls;
mod overview;
mod pages;
mod style;
use chrono::{Timelike, Utc};
use clap::Parser;
use rune::{col, el, row, text, AppSpec, Cx, El, Key, KeyEvent, ScrollSpec, TextEdit, Tx};
mod dialogs;
mod settings;
mod shell;
use rust_decimal::prelude::ToPrimitive;
use serde_json::Value as V;
use std::{
    path::PathBuf,
    time::{Duration, Instant},
};
use style::*;
use worker::{Event, Job, Link, Prefs, Source};

#[derive(Parser)]
#[command(about = "Portfolio and research desk for the Ballast paper engine")]
struct Options {
    #[arg(long)]
    demo: bool,
    #[arg(long)]
    background: bool,
    #[arg(long)]
    resume: bool,
    #[arg(long)]
    profile: Option<PathBuf>,
    /// Attach to an existing local session directory
    #[arg(long, conflicts_with = "demo")]
    attach: Option<PathBuf>,
    /// Open public engine telemetry, without any operator controls
    #[arg(long,conflicts_with_all=["demo","attach"])]
    monitor: Option<u16>,
    #[arg(long, value_parser = ["welcome","portfolio","markets","strategies","activity","analytics","analyst","research","risk","settings"])]
    page: Option<String>,
    /// Render at one or two physical pixels per point.
    #[arg(long, requires = "capture", value_parser=clap::value_parser!(u32).range(1..=2))]
    scale: Option<u32>,
    #[arg(long, requires = "demo")]
    capture: Option<PathBuf>,
    /// Override the sample theme when capturing the UI.
    #[arg(long, requires = "capture", value_parser = ["dark", "light"])]
    theme: Option<String>,
    #[arg(long, value_parser = clap::value_parser!(u32).range(780..=7680))]
    width: Option<u32>,
    #[arg(long, value_parser = clap::value_parser!(u32).range(560..=4320))]
    height: Option<u32>,
}
fn main() -> Result<(), String> {
    let opt = Options::parse();
    let use_placement = opt.width.is_none() && opt.height.is_none();
    let capture = opt.capture.clone();
    let scale = opt.scale.unwrap_or(1);
    let background = opt.background;
    let (root, prefs) = if capture.is_some() {
        // Never put saved paths, notes, analyst history or balances in published previews.
        (
            PathBuf::new(),
            Prefs {
                theme: if opt.theme.as_deref() == Some("light") {
                    "Light"
                } else {
                    "Dark"
                }
                .into(),
                ..Prefs::default()
            },
        )
    } else {
        let mut profile = match &opt.profile {
            Some(path) => path.clone(),
            None => directories::ProjectDirs::from("dev", "Ballast", "Ballast")
                .ok_or("User profile missing")?
                .data_local_dir()
                .to_owned(),
        };
        if opt.demo {
            profile.push("Preview");
        }
        let root = std::path::absolute(profile).map_err(|e| e.to_string())?;
        let prefs = Prefs::read(&root)?;
        (root, prefs)
    };
    let saved = prefs.window.filter(|_| use_placement);
    let size = saved.map(|w| w.points()).unwrap_or((
        opt.width.unwrap_or(1320) as f32,
        opt.height.unwrap_or(860) as f32,
    ));
    let state = Desk::new(root, prefs, opt);
    let app = AppSpec {
        min_size: Some((780., 560.)),
        setup: capture.is_none().then_some(Desk::setup),
        poll: Some(Desk::poll),
        ..AppSpec::without_init("Ballast", size, Desk::view)
    }
    .with_state(state)
    .on_key_capture(Desk::keyboard)
    .on_quit(Desk::quit);
    if let Some(path) = capture {
        app.args([
            "--snap".into(),
            path.to_string_lossy().into_owned(),
            "--settle".into(),
            "--scale".into(),
            scale.to_string(),
            "--size".into(),
            format!("{}x{}", size.0, size.1),
        ])
        .try_run()
    } else {
        let app = app
            .on_placement(Desk::placement)
            .offscreen_placement(rune::OffscreenPlacement::ClampToNearest);
        let app = if let Some(placement) = saved.and_then(|w| w.native()) {
            app.window_placement(placement)
        } else {
            app
        };
        resident::configure(app, background).args([]).try_run()
    }
}

const PAGES: [Page; 9] = [
    Page::Overview,
    Page::Markets,
    Page::Strategies,
    Page::Activity,
    Page::Analytics,
    Page::Analyst,
    Page::Research,
    Page::Risk,
    Page::Settings,
];
impl Page {
    fn label(self) -> &'static str {
        match self {
            Self::Overview => "Portfolio",
            Self::Markets => "Markets",
            Self::Strategies => "Strategies",
            Self::Activity => "Activity",
            Self::Analytics => "Analytics",
            Self::Analyst => "Analyst",
            Self::Research => "Research",
            Self::Risk => "Risk",
            Self::Settings => "Settings",
        }
    }
}
impl Change {
    fn describe(&self) -> String {
        match self {
            Self::Halt => "Halt paper trading".into(),
            Self::Clear => "Clear the paper kill switch".into(),
            Self::Shutdown => "Stop the managed engine".into(),
            Self::Start => "Start the paper engine".into(),
            Self::Shadows(on) => {
                format!("{} paper comparisons", if *on { "Enable" } else { "Pause" })
            }
            Self::Strategy(a, id) => {
                format!("Assign {} to {}", id.replace('_', " "), a.replace('_', " "))
            }
        }
    }
}
struct Pending {
    action: Change,
    session: String,
    revision: u64,
    reason: TextEdit,
}
fn disconnected(pending: &mut Option<Pending>) {
    pending.take_if(|p| !matches!(p.action, Change::Start | Change::Clear));
}
struct Desk {
    awaiting_source: bool,
    root: PathBuf,
    page: Page,
    prefs: Prefs,
    link: Option<Link>,
    tray: Option<resident::Resident>,
    snap: V,
    p: Portfolio,
    err: String,
    notice: String,
    noted: Instant,
    pending: Option<Pending>,
    bars: Vec<charts::Bar>,
    charts: charts::Charts,
    chart_err: String,
    busy: bool,
    path: TextEdit,
    monitor: TextEdit,
    model_port: TextEdit,
    note: TextEdit,
    selected_record: Option<String>,
    settings_tab: usize,
    setup_model: bool,
    range_cursor: Option<usize>,
    month: Option<chrono::NaiveDate>,
    slot: usize,
    query: TextEdit,
    selection: usize,
    palette: bool,
    filter: TextEdit,
    tab: usize,
    ask: TextEdit,
    waiting: bool,
    ask_id: u64,
    was_current: bool,
    tray_dirty: bool,
    models: Vec<String>,
    research: usize,
    stress: u32,
    testing: bool,
    pending_save: Option<Instant>,
    last_notice: Option<Instant>,
    last_fill: String,
    health: String,
    resume: bool,
    forced_demo: bool,
    local: local::Local,
}
impl Desk {
    #[cfg(test)]
    fn preview() -> Self {
        Self::new(
            PathBuf::new(),
            Prefs::default(),
            Options::parse_from(["ballast", "--demo"]),
        )
    }

    fn new(root: PathBuf, mut prefs: Prefs, opt: Options) -> Self {
        if !PERIODS.iter().any(|(p, _)| *p == prefs.interval) {
            prefs.interval = "5m".into();
        }
        let welcome = opt.capture.is_some() && opt.page.as_deref() == Some("welcome");
        if opt.demo && !welcome {
            prefs.source = Source::Demo;
            prefs.notifications = false;
            prefs.launch = false;
            prefs.resume = false
        }
        if let Some(path) = opt.attach {
            prefs.source = Source::Attach(path.display().to_string());
            prefs.history.clear()
        }
        if let Some(port) = opt.monitor {
            prefs.source = Source::Legacy(port);
            prefs.history.clear()
        }
        let page = PAGES
            .into_iter()
            .find(|p| Some(p.label().to_lowercase()) == opt.page)
            .unwrap_or(Page::Overview);
        let resume = opt.resume
            && prefs.resume
            && prefs.source == Source::Managed
            && root.join("Paper/paper.sqlite").exists();
        let (snap, bars) = if prefs.source == Source::Demo {
            (demo(), sample_bars(&prefs.pair, &prefs.interval))
        } else {
            (V::Null, vec![])
        };
        let p = Portfolio::from_snapshot(&snap);
        let model_port = TextEdit::new(prefs.model_port.to_string());
        let mut app = Self {
            awaiting_source: false,
            root,
            page,
            prefs,
            link: None,
            tray: None,
            snap,
            p,
            err: String::new(),
            notice: String::new(),
            noted: Instant::now(),
            pending: None,
            bars,
            charts: Default::default(),
            chart_err: String::new(),
            busy: false,
            path: TextEdit::new(""),
            monitor: TextEdit::new("9100"),
            model_port,
            note: TextEdit::new(""),
            selected_record: None,
            settings_tab: 0,
            setup_model: false,
            range_cursor: None,
            month: None,
            slot: 0,
            query: TextEdit::new(""),
            selection: 0,
            palette: false,
            filter: TextEdit::new(""),
            tab: 0,
            ask: TextEdit::new(""),
            waiting: false,
            ask_id: 0,
            was_current: false,
            tray_dirty: true,
            models: vec![],
            research: 0,
            stress: 150,
            testing: false,
            pending_save: None,
            last_notice: None,
            last_fill: String::new(),
            health: String::new(),
            resume,
            forced_demo: opt.demo && !welcome,
            local: local::Local::default(),
        };
        app.reset_charts();
        app
    }
    fn reset_charts(&mut self) {
        self.charts.reset(self.prefs.chart_layout.clone());
        self.charts.select(&self.prefs.pair, &self.prefs.interval);
    }
    fn setup(&mut self, wake: rune::Waker) {
        self.link = Some(worker::run(self.root.clone(), wake));
        self.awaiting_source = true;
        self.send(Job::Connect(self.prefs.source.clone()));
        if self.resume {
            self.send(Job::Launch(
                self.prefs.venue.clone(),
                self.prefs.symbols.clone(),
            ));
        }
        self.refresh_chart();
    }
    fn say(&mut self, t: impl Into<String>) {
        self.notice = t.into();
        self.noted = Instant::now()
    }
    fn save(&mut self) {
        self.pending_save = Some(Instant::now());
    }
    fn commit(&self) {
        self.send(Job::Save(Box::new(self.prefs.clone())));
    }
    fn send(&self, j: Job) {
        if let Some(link) = &self.link {
            let _ = link.tx.send(j);
        }
    }
    fn forget_conversation(&mut self) {
        self.ask_id = self.ask_id.wrapping_add(1);
        self.waiting = false;
        self.ask.clear();
        self.prefs.history.clear();
        self.save()
    }
    fn current(&self) -> bool {
        self.err.is_empty()
            && !self.snap.is_null()
            && (self.prefs.source == Source::Demo || fresh(&self.snap))
    }
    fn writable(&self) -> bool {
        self.err.is_empty()
            && !self.forced_demo
            && !self.awaiting_source
            && self.snap["mode"] == "paper"
            && self.snap["session_id"]
                .as_str()
                .is_some_and(|id| !id.is_empty())
            && self.snap["revision"].is_u64()
            && matches!(self.prefs.source, Source::Managed | Source::Attach(_))
    }
    fn confirm(&mut self, action: Change) {
        if matches!(action, Change::Clear | Change::Start) && !self.stopped() {
            self.say("Select the stopped local paper portfolio in Settings.");
            return;
        }
        if self.forced_demo || self.prefs.source == Source::Demo {
            self.say("The demo is read-only.");
            return;
        }
        self.palette = false;
        if matches!(action, Change::Strategy(..) | Change::Shadows(_)) && !fresh(&self.snap) {
            self.say("Wait for a current snapshot before changing strategy settings.");
            return;
        }
        if !matches!(action, Change::Clear | Change::Start) && !self.writable() {
            self.say("This session is for monitoring only.");
            return;
        }
        self.pending = Some(Pending {
            action,
            session: s(&self.snap["session_id"]).to_string(),
            revision: self.snap["revision"].as_u64().unwrap_or(0),
            reason: TextEdit::new(""),
        });
    }
    fn switch(&mut self, source: Source) {
        if self.forced_demo {
            return;
        }
        self.selected_record = None;
        self.note.clear();
        self.filter.clear();
        self.range_cursor = None;
        self.month = None;
        self.prefs.source = source;
        self.forget_conversation();
        self.tray_dirty = true;
        self.awaiting_source = true;
        self.busy = false;
        self.pending = None;
        self.snap = V::Null;
        self.p = Portfolio::default();
        self.err.clear();
        self.last_fill.clear();
        self.health.clear();
        self.reset_charts();
        self.send(Job::Connect(self.prefs.source.clone()));
        self.page = Page::Overview;
        self.request_chart();
        self.save()
    }
    fn request_chart(&mut self) {
        self.save();
        self.refresh_chart()
    }
    fn refresh_chart(&mut self) {
        self.charts.select(&self.prefs.pair, &self.prefs.interval);
        self.bars.clear();
        self.chart_err.clear();
        let pair = self.prefs.pair.clone();
        let iv = self.prefs.interval.clone();
        match self.prefs.source {
            Source::Demo => self.bars = sample_bars(&pair, &iv),
            Source::Legacy(_) => {
                let m = market(&self.snap, &pair);
                let vals = match iv.as_str() {
                    "5m" => &m["candles_m5"],
                    "1h" => &m["candles_h1"],
                    _ => &V::Null,
                };
                self.bars = decode_bars(
                    &serde_json::json!({"symbol":pair,"interval":iv,"candles":vals}),
                    &pair,
                    &iv,
                )
            }
            _ => self.send(Job::Chart(pair, iv)),
        }
        self.charts.candles(&self.bars);
    }
    fn alert(&mut self, msg: &str) {
        let h = chrono::Local::now().hour();
        let (a, b) = (self.prefs.from, self.prefs.to);
        if !self.prefs.notifications
            || self.prefs.source == Source::Demo
            || self.last_notice.is_some_and(|i| i.elapsed().as_secs() < 30)
            || self.prefs.quiet
                && (if a <= b {
                    (a..b).contains(&h)
                } else {
                    h >= a || h < b
                })
        {
            return;
        }
        self.last_notice = Some(Instant::now());
        self.send(Job::Alert(
            "Ballast".into(),
            if self.prefs.privacy {
                "A portfolio event needs your attention.".into()
            } else {
                msg.to_string()
            },
        ));
    }
    fn process(&mut self) -> bool {
        let mut changed = false;
        while let Some(msg) = self.link.as_ref().and_then(|l| l.rx.try_recv().ok()) {
            changed = true;
            match msg {
                Event::Connected(source) => self.awaiting_source = source != self.prefs.source,
                Event::Snapshot(_) | Event::Disconnected(_) | Event::Bars(..)
                    if self.awaiting_source =>
                {
                    continue
                }
                Event::Snapshot(v) => {
                    if self.snap.is_null() {
                        // An engine appeared while the offline form was open.
                        self.pending = None;
                    }
                    if !self.snap.is_null() && v["session_id"] != self.snap["session_id"] {
                        self.pending = None;
                        self.reset_charts();
                        self.selected_record = None;
                        self.note.clear();
                        self.forget_conversation();
                        self.range_cursor = None;
                        self.month = None;
                        self.last_fill.clear();
                        self.health.clear();
                        self.save();
                        self.bars.clear();
                        self.say("Engine session changed. Check current state.")
                    }
                    self.err.clear();
                    self.p = Portfolio::from_snapshot(&v);
                    self.snap = v;
                    let m = rows(&self.snap["telemetry"]["markets"]);
                    for r in m {
                        if let Some(n) = num(&r["last"]).and_then(|v| v.to_f64()) {
                            self.charts.watch(s(&r["symbol"]), n)
                        }
                    }
                    let first = m.first().map(|r| s(&r["symbol"]).to_string());
                    if !m.iter().any(|r| r["symbol"] == self.prefs.pair) {
                        if let Some(pair) = first {
                            self.prefs.pair = pair;
                            self.request_chart()
                        }
                    } else if matches!(self.prefs.source, Source::Legacy(_)) {
                        self.refresh_chart()
                    }
                    let h = self.status().to_string();
                    if !self.health.is_empty() && self.health != h {
                        self.alert(&format!("Paper session • {h}"))
                    }
                    let fill = controls(&self.snap["trades"])
                        .max_by_key(|t| ts(&t["filled_at_utc"]))
                        .map(|f| s(&f["fill_id"]).to_owned())
                        .unwrap_or_default();
                    if !self.health.is_empty() && !fill.is_empty() && fill != self.last_fill {
                        self.alert("New paper fill. Open Activity for details.")
                    }
                    self.health = h;
                    self.last_fill = fill;
                }
                Event::Disconnected(e) => {
                    if self.err.is_empty() && !self.snap.is_null() {
                        self.alert("Lost connection to the paper engine.")
                    }
                    self.err = e;
                    disconnected(&mut self.pending);
                    self.busy = false;
                }
                Event::Bars(p, i, r) => {
                    if p == self.prefs.pair && i == self.prefs.interval {
                        match r {
                            Ok(v) => {
                                self.bars = decode_bars(&v, &p, &i);
                                self.charts.candles(&self.bars);
                                self.chart_err.clear()
                            }
                            Err(e) => {
                                self.bars.clear();
                                self.chart_err = e
                            }
                        }
                    }
                }
                Event::Message(t) => self.say(t),
                Event::ControlResult(t) => {
                    self.busy = false;
                    self.say(t)
                }
                Event::Reply(request, id, t, page) => {
                    if !self.waiting || request != self.ask_id {
                        continue;
                    }
                    self.waiting = false;
                    if self.snap["session_id"] == id {
                        self.prefs.history.push(("Analyst".into(), t, page));
                        self.trim_history();
                        self.save()
                    }
                }
                Event::Models(m) => {
                    self.models = m;
                    self.say(format!("Found {} local model IDs", self.models.len()))
                }
                Event::Login(a, b) => {
                    self.prefs.launch = a;
                    self.prefs.resume = b;
                    self.save();
                    self.say("Updated login settings")
                }
                Event::Study(t) => {
                    self.testing = false;
                    self.prefs.studies.insert(0, t);
                    self.prefs.studies.truncate(30);
                    self.save()
                }
            }
        }
        if let Some(msg) = self.charts.take_alert() {
            self.alert(&msg);
            self.say(msg);
            changed = true;
        }
        let current = self.current();
        if self.was_current != current {
            changed = true;
            self.was_current = current;
        }
        if self.tray.is_none() || (!changed && !self.tray_dirty) {
            return changed;
        }
        self.tray_dirty = false;
        let status = self.status();
        let value = if self.prefs.privacy {
            "Hidden".into()
        } else if !self.err.is_empty() {
            "Disconnected".into()
        } else {
            resident::with_chart(
                format!("Week  {}", signed(Portfolio::week(&self.snap))),
                &self.p.points,
            )
        };
        if let Some(t) = self.tray.as_mut() {
            t.update(
                &value,
                &format!(
                    "{}  •  {status}",
                    if self.prefs.source == Source::Demo {
                        "Demo"
                    } else {
                        "Paper"
                    }
                ),
                self.prefs.privacy,
            );
        }
        changed
    }
    fn privacy(&mut self) {
        self.prefs.privacy = !self.prefs.privacy;
        self.tray_dirty = true;
        if let Some(t) = &mut self.tray {
            t.set_private(self.prefs.privacy);
        }
        self.save();
    }
    fn menu(&mut self, action: resident::Action, tx: &mut Tx) {
        use resident::Action::*;
        match action {
            Privacy => self.privacy(),
            Quit => tx.quit(),
            Open => self.go(Page::Overview),
            Activity => self.go(Page::Activity),
            Settings => self.go(Page::Settings),
            Ask => self.go(Page::Analyst),
            Halt => self.confirm(Change::Halt),
        }
    }
    fn status(&self) -> &'static str {
        if !self.err.is_empty() {
            "Disconnected"
        } else if self.snap.is_null() {
            "No session"
        } else if self.snap["health"]["kill_switch_engaged"] == true
            || self.snap["health"]["status"] == "halt"
        {
            "Halted"
        } else if self.prefs.source == Source::Demo {
            "Simulated"
        } else if !fresh(&self.snap) {
            "Stale data"
        } else if self.snap["health"]["status"] == "ok" {
            "Running"
        } else {
            "Check feed"
        }
    }
}

impl Desk {
    fn clock(&self, t: i64) -> String {
        if self.prefs.local_time && t > 0 {
            chrono::DateTime::from_timestamp(t, 0).map_or("—".into(), |d| {
                d.with_timezone(&chrono::Local)
                    .format("%d %b  %H:%M:%S %Z")
                    .to_string()
            })
        } else {
            date(t, "%d %b  %H:%M:%S UTC")
        }
    }
    fn capture(&mut self, tx: &mut Tx) {
        tx.capture_frame(|app: &mut Self, frame, _| match frame {
            Ok(image) => app.send(Job::Image(image)),
            Err(_) => app.say("Could not capture the chart. Try again with the window visible."),
        });
    }
    fn quit(&mut self, _: &mut Tx) {
        if self.link.is_none() {
            return;
        }
        self.commit();
        let (tx, rx) = std::sync::mpsc::channel();
        self.send(Job::Flush(tx));
        let _ = rx.recv_timeout(Duration::from_secs(3));
    }
    fn poll(&mut self, now: f64, tx: &mut Tx) -> bool {
        let mut changed = self.process();
        if self.was_current && self.prefs.source != Source::Demo {
            tx.wake_after(Duration::from_secs(1));
        }
        if self.page == Page::Markets {
            changed |= self.charts.poll(now, tx);
        } else {
            self.charts.suspend(tx);
        }
        if self.local.refresh(tx) {
            changed = true;
        }
        if let Some(last) = self.pending_save {
            if let Some(wait) = Duration::from_millis(300).checked_sub(last.elapsed()) {
                tx.wake_after(wait)
            } else {
                self.pending_save = None;
                self.commit()
            }
        }
        if !self.notice.is_empty() {
            if let Some(wait) = Duration::from_secs(8).checked_sub(self.noted.elapsed()) {
                tx.wake_after(wait)
            } else {
                self.notice.clear();
                changed = true;
            }
        }
        changed
    }
}
