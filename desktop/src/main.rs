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
mod controls;
mod overview;
mod pages;
mod style;
use chrono::{Timelike, Utc};
use clap::Parser;
use egui::*;
use rust_decimal::prelude::ToPrimitive;
use serde_json::Value as V;
use std::{
    path::PathBuf,
    time::{Duration, Instant},
};
use style::{mark, title, Ink};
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
    #[arg(long)]
    page: Option<String>,
    #[arg(long, requires = "demo")]
    capture: Option<PathBuf>,
    #[arg(long, default_value_t = 1320)]
    width: u32,
    #[arg(long, default_value_t = 860)]
    height: u32,
}
fn main() -> eframe::Result {
    let opt = Options::parse();
    let mut profile = opt.profile.clone().unwrap_or_else(|| {
        directories::ProjectDirs::from("dev", "Ballast", "Ballast")
            .expect("User profile missing")
            .data_local_dir()
            .to_owned()
    });
    if opt.demo {
        profile.push("Preview")
    }
    let root = std::path::absolute(profile).expect("profile path");
    let prefs = Prefs::read(&root).expect("Cannot read Ballast desktop preferences");
    let mut viewport = ViewportBuilder::default()
        .with_title("Ballast")
        .with_inner_size([opt.width as f32, opt.height as f32])
        .with_min_inner_size([780., 560.]);
    if let Ok(icon) = resident::icon() {
        viewport = viewport.with_icon(icon)
    }
    let native = eframe::NativeOptions {
        viewport,
        renderer: eframe::Renderer::Wgpu,
        persist_window: opt.capture.is_none(),
        persistence_path: Some(root.join("layout.ron")),
        ..Default::default()
    };
    #[cfg(target_os = "linux")]
    let native = {
        let mut n = native;
        resident::configure(&mut n);
        n
    };
    eframe::run_native(
        "Ballast",
        native,
        Box::new(move |cc| Ok(Box::new(Desk::new(&cc.egui_ctx, root, prefs, opt)))),
    )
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
    reason: String,
}
fn disconnected(pending: &mut Option<Pending>) {
    pending.take_if(|p| !matches!(p.action, Change::Start | Change::Clear));
}
struct Desk {
    awaiting_source: bool,
    root: PathBuf,
    page: Page,
    prefs: Prefs,
    link: Link,
    tray: Option<resident::Resident>,
    k: Ink,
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
    path: String,
    monitor: u16,
    slot: usize,
    query: String,
    palette: bool,
    filter: String,
    tab: usize,
    ask: String,
    waiting: bool,
    models: Vec<String>,
    research: usize,
    stress: u32,
    testing: bool,
    pending_save: Option<Instant>,
    last_notice: Option<Instant>,
    last_fill: String,
    health: String,
    quit: bool,
    background: bool,
    capture: Option<PathBuf>,
    frames: u8,
    forced_demo: bool,
    local: local::Local,
}
impl Desk {
    fn new(ctx: &Context, root: PathBuf, mut prefs: Prefs, opt: Options) -> Self {
        style::fonts(ctx);
        let mut err = String::new();
        let tray = if opt.capture.is_some() {
            None
        } else {
            match resident::Resident::new(ctx.clone()) {
                Ok(t) => Some(t),
                Err(e) => {
                    err = e;
                    None
                }
            }
        };
        if let Some(t) = &tray {
            t.set_private(prefs.privacy)
        }
        let link = worker::run(root.clone(), ctx.clone());
        if opt.demo {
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
        let _ = link.tx.send(Job::Connect(prefs.source.clone()));
        if opt.resume
            && prefs.resume
            && prefs.source == Source::Managed
            && root.join("Paper/paper.sqlite").exists()
        {
            let _ = link
                .tx
                .send(Job::Launch(prefs.venue.clone(), prefs.symbols.clone()));
        }
        let (snap, bars) = if prefs.source == Source::Demo {
            (demo(), sample_bars(&prefs.pair, &prefs.interval))
        } else {
            (V::Null, vec![])
        };
        let p = Portfolio::from_snapshot(&snap);
        let theme = &prefs.theme;
        let k = Ink::new(if theme == "System" {
            ctx.system_theme() != Some(Theme::Light)
        } else {
            theme == "Dark"
        });
        k.apply(ctx, k.bg.r() < 128);
        let mut app = Self {
            awaiting_source: true,
            root,
            page,
            prefs,
            link,
            tray,
            k,
            snap,
            p,
            err: String::new(),
            notice: err,
            noted: Instant::now(),
            pending: None,
            bars,
            charts: Default::default(),
            chart_err: String::new(),
            busy: false,
            path: String::new(),
            monitor: 9100,
            slot: 0,
            query: String::new(),
            palette: false,
            filter: String::new(),
            tab: 0,
            ask: String::new(),
            waiting: false,
            models: vec![],
            research: 0,
            stress: 150,
            testing: false,
            pending_save: None,
            last_notice: None,
            last_fill: String::new(),
            health: String::new(),
            quit: false,
            background: opt.background,
            capture: opt.capture,
            frames: 0,
            forced_demo: opt.demo,
            local: local::Local::default(),
        };
        app.request_chart();
        app
    }
    fn say(&mut self, t: impl Into<String>) {
        self.notice = t.into();
        self.noted = Instant::now()
    }
    fn save(&mut self) {
        self.pending_save = Some(Instant::now());
    }
    fn commit(&self) {
        let _ = self.link.tx.send(Job::Save(Box::new(self.prefs.clone())));
    }
    fn send(&self, j: Job) {
        let _ = self.link.tx.send(j);
    }
    fn writable(&self) -> bool {
        self.err.is_empty()
            && !self.snap.is_null()
            && matches!(self.prefs.source, Source::Managed | Source::Attach(_))
    }
    fn confirm(&mut self, action: Change) {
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
            reason: String::new(),
        });
    }
    fn switch(&mut self, source: Source) {
        self.prefs.source = source;
        self.prefs.history.clear();
        self.awaiting_source = true;
        self.busy = false;
        self.ask.clear();
        self.waiting = false;
        self.pending = None;
        self.snap = V::Null;
        self.p = Portfolio::default();
        self.err.clear();
        self.last_fill.clear();
        self.health.clear();
        self.charts = Default::default();
        self.send(Job::Connect(self.prefs.source.clone()));
        self.page = Page::Overview;
        self.request_chart();
        self.save()
    }
    fn request_chart(&mut self) {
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
        self.save()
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
    fn process(&mut self, ctx: &Context) {
        while let Ok(msg) = self.link.rx.try_recv() {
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
                        self.charts = Default::default();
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
                        self.request_chart()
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
                                self.chart_err.clear()
                            }
                            Err(e) => {
                                self.bars.clear();
                                self.chart_err = e
                            }
                        }
                    }
                }
                Event::Message(t) => {
                    self.busy = false;
                    self.say(t)
                }
                Event::Reply(id, t, page) => {
                    self.waiting = false;
                    if self.snap["session_id"] == id {
                        self.prefs.history.push(("Analyst".into(), t, page));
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
            self.say(msg)
        }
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
            );
        }
        while let Some(a) = self.tray.as_mut().and_then(resident::Resident::poll) {
            use resident::Action::*;
            match a {
                Privacy => {
                    self.prefs.privacy = !self.prefs.privacy;
                    self.save()
                }
                Quit => {
                    self.quit = true;
                    ctx.send_viewport_cmd(ViewportCommand::Close)
                }
                Open => self.page = Page::Overview,
                Activity => self.page = Page::Activity,
                Settings => self.page = Page::Settings,
                Ask => self.page = Page::Analyst,
                Halt => self.confirm(Change::Halt),
            }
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
    fn panels(&mut self, ctx: &Context) {
        let k = self.k;
        let wide = ctx.screen_rect().width() > 1020.;
        let mode = match &self.prefs.source {
            Source::Demo => "Demonstration",
            Source::Managed => "Paper portfolio",
            Source::Legacy(_) => "Monitor only",
            Source::Attach(_) => "Attached session",
            Source::Welcome => "Welcome",
        };
        SidePanel::left("rail")
            .resizable(false)
            .exact_width(if wide { 191. } else { 70. })
            .frame(
                Frame::new()
                    .fill(k.card)
                    .inner_margin(Margin::symmetric(14, 22)),
            )
            .show(ctx, |ui| {
                let (r, _) =
                    ui.allocate_exact_size(vec2(ui.available_width(), 36.), Sense::hover());
                mark(ui.painter(), r.left_center() + vec2(20., 0.), 15., k.gold);
                if wide {
                    ui.painter().text(
                        r.left_center() + vec2(44., 0.),
                        Align2::LEFT_CENTER,
                        "Ballast",
                        title(24.),
                        k.fg,
                    );
                }
                ui.add_space(23.);
                for page in PAGES[..8].iter().copied() {
                    if page == Page::Analyst {
                        ui.add_space(9.);
                        k.line(ui);
                        ui.add_space(9.)
                    }
                    if style::nav(ui, page, self.page == page, k, wide) {
                        self.page = page
                    }
                }
                ui.with_layout(Layout::bottom_up(Align::Min), |ui| {
                    if style::nav(ui, Page::Settings, self.page == Page::Settings, k, wide) {
                        self.page = Page::Settings
                    }
                    if wide
                        && ui.available_height() > 65.
                        && ui
                            .add_sized(
                                [ui.available_width(), 31.],
                                Button::new("Search   ⌘ / Ctrl K").frame(false),
                            )
                            .clicked()
                    {
                        self.palette = true
                    }
                });
            });
        TopBottomPanel::top("toolbar")
            .frame(
                Frame::new()
                    .fill(k.bg)
                    .inner_margin(Margin::symmetric(26, 13)),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.label(RichText::new(self.page.label()).font(title(19.)));
                    ui.separator();
                    if k.tag(ui, mode, k.gold).clicked() {
                        self.page = Page::Settings
                    }
                    if !self.snap.is_null() {
                        k.text(ui, s(&self.snap["telemetry"]["venue"]).to_uppercase());
                    }
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if self.writable() && k.tag(ui, "Halt trading", k.down).clicked() {
                            self.confirm(Change::Halt)
                        }
                        let status = self.status();
                        if k.tag(
                            ui,
                            format!("●  {status}"),
                            if status == "Running" { k.up } else { k.gold },
                        )
                        .clicked()
                        {
                            self.page = Page::Risk
                        }
                        if wide
                            && !self.forced_demo
                            && self.prefs.source == Source::Demo
                            && ui.button("Connect engine").clicked()
                        {
                            self.page = Page::Settings
                        }
                    });
                });
            });
        TopBottomPanel::bottom("footer")
            .frame(
                Frame::new()
                    .fill(k.card)
                    .inner_margin(Margin::symmetric(20, 8)),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    if self.noted.elapsed().as_secs() < 9 && !self.notice.is_empty() {
                        ui.add(Label::new(RichText::new(&self.notice).color(k.gold)).truncate())
                            .on_hover_text(&self.notice);
                    } else if !self.err.is_empty() {
                        k.text(ui, format!("{}  •  Controls disabled", self.err))
                    } else if !self.snap.is_null() {
                        let h = &self.snap["health"];
                        let brain = &self.snap["telemetry"]["agent_brain"];
                        k.text(
                            ui,
                            format!(
                                "Feed   {} ms",
                                h["feed_latency_ms"]
                                    .as_u64()
                                    .map_or("—".into(), |n| n.to_string())
                            ),
                        );
                        ui.separator();
                        k.text(
                            ui,
                            format!("Classifier   {}", s(&brain["local_model"]["mode"])),
                        );
                        ui.separator();
                        k.text(
                            ui,
                            format!(
                                "Open positions    {}",
                                controls(&self.snap["positions"]).count()
                            ),
                        );
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            k.text(
                                ui,
                                self.clock(ts(&self.snap["telemetry"]["updated_at_utc"])),
                            )
                        });
                    } else {
                        k.text(ui, "Local workspace     /     Paper only")
                    }
                });
            });
        CentralPanel::default()
            .frame(
                Frame::new()
                    .fill(k.bg)
                    .inner_margin(Margin::symmetric(if wide { 28 } else { 16 }, 16)),
            )
            .show(ctx, |ui| {
                if self.snap.is_null() && self.page != Page::Settings {
                    self.welcome(ui);
                    return;
                }
                if matches!(self.status(), "Disconnected" | "Stale data") {
                    ui.colored_label(k.down, "No fresh telemetry. Last known data is shown.");
                }
                if self.page == Page::Markets {
                    self.markets(ui);
                    return;
                }
                ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .id_salt(self.page.label())
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        match self.page {
                            Page::Overview => self.overview(ui),
                            Page::Activity => self.activity(ui),
                            Page::Analytics => self.analytics(ui),
                            Page::Strategies => self.strategies(ui),
                            Page::Analyst => self.analyst_ui(ui),
                            Page::Risk => self.risk(ui),
                            Page::Settings => self.settings(ui),
                            Page::Research => self.research_ui(ui),
                            Page::Markets => {}
                        }
                    });
            });
    }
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
    fn dialogs(&mut self, ctx: &Context) {
        let k = self.k;
        if self.palette {
            let panel = Modal::new(Id::new("find")).show(ctx, |ui| {
                ui.set_width(380.);
                k.heading(ui, "Go to");
                ui.text_edit_singleline(&mut self.query).request_focus();
                let keyword = self.query.trim().to_lowercase();
                let mut first = ui.input(|i| i.key_pressed(Key::Enter));
                for p in PAGES {
                    if p.label().to_lowercase().contains(&keyword)
                        && (ui.button(p.label()).clicked() || first)
                    {
                        self.page = p;
                        self.palette = false;
                        first = false;
                    }
                }
                for m in rows(&self.snap["telemetry"]["markets"]) {
                    let symbol = s(&m["symbol"]);
                    if symbol.to_lowercase().contains(&keyword)
                        && (ui.button(symbol).clicked() || first)
                    {
                        self.prefs.pair = symbol.into();
                        self.page = Page::Markets;
                        self.palette = false;
                        break;
                    }
                }
            });
            if panel.should_close() {
                self.palette = false
            }
            if !self.palette {
                self.query.clear();
                self.request_chart()
            }
        }
        if let Some(mut p) = self.pending.take() {
            let mut cancel = false;
            let mut apply = false;
            let panel=Modal::new(Id::new("review")).show(ctx,|ui|{
 ui.set_width(420.);
 k.text(ui,format!("Paper   /   Session {}",p.session.chars().take(10).collect::<String>()));
 ui.heading(p.action.describe());
 ui.label(match &p.action{
 Change::Strategy(a,_)=>format!("Currently {}. New entries use this assignment. Existing inventory keeps its original exit policy. Manual changes pause experimental steering temporarily.",controls(&self.snap["accounts"]).find(|r|r["account_id"]==*a).map_or("unavailable".into(),|r|s(&r["strategy_id"]).replace('_'," "))),
 Change::Halt=>"Blocks entries and requests risk-reducing exits. Check for remaining inventory in Risk.".into(),
 Change::Clear=>"Allows paper entries on the next start. Only available with the managed engine stopped.".into(),
 Change::Start=>format!("Start {} with {}. The engine restores this ledger’s switch state. A new ledger starts halted.",self.prefs.venue,self.prefs.symbols),
 Change::Shutdown=>"Stops market monitoring and position management. Existing paper inventory may remain open.".into(),
 Change::Shadows(_)=>"Changes experimental portfolios only. Your two primary assignments remain unchanged.".into()
 });
 let reason=matches!(p.action,Change::Clear|Change::Halt);
 if reason{ui.add(TextEdit::singleline(&mut p.reason).desired_width(f32::INFINITY).hint_text("Reason for the audit log").char_limit(250));}
 ui.horizontal(|ui|{cancel=ui.button("Cancel").clicked();ui.add_enabled_ui((!self.busy||p.action==Change::Halt)&&(!reason||!p.reason.trim().is_empty()) && (!matches!(p.action, Change::Strategy(..) | Change::Shadows(_)) || fresh(&self.snap)),|ui|{apply=k.action(ui,"Confirm change")});});
 });
            if cancel || panel.should_close() {
                return;
            }
            if !apply {
                self.pending = Some(p);
                return;
            }
            self.busy = true;
            match p.action {
                Change::Start => self.send(Job::Launch(
                    self.prefs.venue.clone(),
                    self.prefs.symbols.clone(),
                )),
                Change::Clear => self.send(Job::ClearStopped(p.reason)),
                change => self.send(Job::Apply {
                    change,
                    reason: p.reason,
                    session: p.session,
                    revision: p.revision,
                }),
            }
        }
    }
}
impl eframe::App for Desk {
    fn update(&mut self, ctx: &Context, _: &mut eframe::Frame) {
        self.process(ctx);
        let tray = self.tray.is_some();
        if tray
            && !self.quit
            && (ctx.input(|i| i.viewport().close_requested())
                || self.background && self.frames >= 1)
        {
            self.background = false;
            ctx.send_viewport_cmd(ViewportCommand::CancelClose);
            ctx.send_viewport_cmd(ViewportCommand::Visible(false));
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND, Key::K)) && self.pending.is_none() {
            self.palette = !self.palette
        }
        self.panels(ctx);
        self.dialogs(ctx);
        if self
            .pending_save
            .is_some_and(|i| i.elapsed().as_millis() >= 300)
        {
            self.pending_save = None;
            self.commit()
        }
        if self.frames == 4 && self.capture.is_some() {
            ctx.send_viewport_cmd(ViewportCommand::Screenshot(Default::default()));
        }
        self.frames = self.frames.saturating_add(1);
        if self.frames < 6 {
            ctx.request_repaint()
        } else {
            ctx.request_repaint_after(Duration::from_secs(1));
        }
        for e in ctx.input(|i| i.events.clone()) {
            if let EventGui::Screenshot { image, .. } = e {
                if let Some(path) = self.capture.take() {
                    worker::write_png(&path, &image).expect("screenshot failed");
                    self.quit = true;
                    ctx.send_viewport_cmd(ViewportCommand::Close);
                } else {
                    self.send(Job::Image((*image).clone()))
                }
            }
        }
    }
    fn on_exit(&mut self) {
        // A queued save must finish before eframe tears down the process.
        self.commit();
        let (tx, rx) = std::sync::mpsc::channel();
        self.send(Job::Flush(tx));
        let _ = rx.recv_timeout(Duration::from_secs(3));
    }
    fn save(&mut self, _: &mut dyn eframe::Storage) {
        if self.pending_save.is_some() {
            self.commit()
        }
    }
}
use egui::Event as EventGui;
