use crate::{analyst, model::*, resident, Change, Page};
use ballast_client::{Client, Command};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use serde_json::Value as V;
use std::{
    fs,
    path::{Path, PathBuf},
    process::{Child, Command as Process, Stdio},
    sync::mpsc::{self, Receiver, Sender},
    time::{Duration, Instant},
};

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub enum Source {
    #[default]
    Welcome,
    Demo,
    Managed,
    Attach(String),
    Legacy(u16),
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Prefs {
    pub source: Source,
    pub venue: String,
    pub symbols: String,
    pub theme: String,
    pub privacy: bool,
    pub notifications: bool,
    pub launch: bool,
    pub resume: bool,
    pub quiet: bool,
    pub from: u32,
    pub to: u32,
    pub model_port: u16,
    pub model: String,
    pub remember: bool,
    pub history: Vec<(String, String, Page)>,
    pub notes: std::collections::BTreeMap<String, String>,
    pub reviewed: std::collections::BTreeMap<String, i64>,
    pub pair: String,
    pub interval: String,
    pub chart_layout: crate::charts::Layout,
    pub window: Option<crate::window::Placement>,
    pub range: usize,
    pub local_time: bool,
    pub filters: Vec<String>,
    pub studies: Vec<String>,
}
impl Default for Prefs {
    fn default() -> Self {
        Self {
            source: Source::Welcome,
            venue: "kraken".into(),
            symbols: "BTC/GBP,ETH/GBP".into(),
            theme: "System".into(),
            privacy: false,
            notifications: false,
            launch: false,
            resume: false,
            quiet: false,
            from: 22,
            to: 8,
            model_port: 8080,
            model: String::new(),
            remember: false,
            history: vec![],
            notes: Default::default(),
            reviewed: Default::default(),
            pair: "BTC/GBP".into(),
            interval: "5m".into(),
            chart_layout: Default::default(),
            window: None,
            range: 5,
            local_time: false,
            filters: vec![],
            studies: vec![],
        }
    }
}
pub fn store(path: &Path) -> Result<Connection, String> {
    fs::create_dir_all(path).map_err(|e| e.to_string())?;
    let c = Connection::open(path.join("preferences.sqlite")).map_err(|e| e.to_string())?;
    c.execute_batch("CREATE TABLE IF NOT EXISTS preferences(k TEXT PRIMARY KEY,v TEXT NOT NULL); PRAGMA secure_delete=ON;").map_err(|e|e.to_string())?;
    Ok(c)
}
impl Prefs {
    pub fn record_key(&self, id: &str) -> String {
        format!("{:?}/{id}", self.source)
    }
    pub fn read(root: &Path) -> Result<Self, String> {
        use rusqlite::OptionalExtension;
        let c = store(root)?;
        let raw: Option<String> = c
            .query_row("SELECT v FROM preferences WHERE k='desktop'", [], |r| {
                r.get(0)
            })
            .optional()
            .map_err(|e| e.to_string())?;
        let data: V =
            serde_json::from_str(raw.as_deref().unwrap_or("{}")).map_err(|e| e.to_string())?;
        let migrate = data.get("chart_layout").is_none();
        let mut prefs = serde_json::from_value(data).map_err(|e| e.to_string())?;
        if migrate {
            crate::window::import(root, &mut prefs);
        }
        Ok(prefs)
    }
    fn save(&self, root: &Path) -> Result<(), String> {
        let mut p = self.clone();
        if !p.remember {
            p.history.clear()
        }
        let text = serde_json::to_string(&p).map_err(|e| e.to_string())?;
        store(root)?
            .execute(
                "INSERT OR REPLACE INTO preferences VALUES ('desktop',?1)",
                [text],
            )
            .map_err(|e| e.to_string())?;
        Ok(())
    }
}
pub enum Job {
    Connect(Source),
    Flush(Sender<()>),
    Save(Box<Prefs>),
    Chart(String, String),
    Apply {
        change: Change,
        reason: String,
        session: String,
        revision: u64,
    },
    Launch(String, String),
    ClearStopped(String),
    Ask(u64, String, String, u16, String),
    Discover(u16),
    Login(bool, bool),
    Alert(String, String),
    Image(rune::FramePixels),
    Study(crate::research::Request),
}
#[derive(Debug)]
pub enum Event {
    Connected(Source),
    Snapshot(V),
    Disconnected(String),
    Bars(String, String, Result<V, String>),
    Message(String),
    Reply(u64, String, String, Page),
    ControlResult(String),
    Models(Vec<String>),
    Login(bool, bool),
    Study(String),
}
pub struct Link {
    pub tx: Sender<Job>,
    pub rx: Receiver<Event>,
}
fn engine(root: &Path) -> Result<Process, String> {
    let exe = std::env::current_exe()
        .map_err(|e| e.to_string())?
        .with_file_name(format!("ballast-engine{}", std::env::consts::EXE_SUFFIX));
    #[cfg(test)]
    let exe = exe
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join(exe.file_name().unwrap());
    if !exe.is_file() {
        return Err(
            "Engine missing. Install the complete desktop bundle or run make desktop-build.".into(),
        );
    }
    let mut p = Process::new(exe);
    p.env_clear();
    for k in [
        "HOME",
        "PATH",
        "USERPROFILE",
        "APPDATA",
        "LOCALAPPDATA",
        "SYSTEMROOT",
        "WINDIR",
        "TEMP",
        "TMP",
        "TMPDIR",
        "LANG",
    ] {
        if let Some(v) = std::env::var_os(k) {
            p.env(k, v);
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        p.creation_flags(0x08000000);
    }
    p.env("BALLAST_MODE", "paper")
        .current_dir(root)
        .stdin(Stdio::null())
        .stdout(Stdio::null());
    Ok(p)
}
fn launch(root: &Path, venue: &str, pairs: &str) -> Result<Child, String> {
    if !matches!(venue, "kraken" | "coinbase_advanced" | "binance") || pairs.is_empty() {
        return Err("Select a venue and markets.".into());
    }
    let config = root.join("config");
    fs::create_dir_all(&config).map_err(|e| e.to_string())?;
    for (name, body) in [
        ("agent", include_str!("../../config/agent.example.yaml")),
        ("fees", include_str!("../../config/fees.example.yaml")),
        ("fx", include_str!("../../config/fx.example.yaml")),
        ("risk", include_str!("../../config/risk.example.yaml")),
        (
            "allowlist",
            include_str!("../../config/allowlist.example.yaml"),
        ),
    ] {
        let path = config.join(format!("{name}.example.yaml"));
        if !path.exists() {
            fs::write(path, body).map_err(|e| e.to_string())?
        }
    }
    let log = fs::File::create(root.join("engine.log")).map_err(|e| e.to_string())?;
    engine(root)?
        .args([
            "run",
            "--db",
            "paper.sqlite",
            "--desktop-dir",
            "session",
            "--health-bind",
            "127.0.0.1:0",
            "--venue",
            venue,
            "--symbols",
            pairs,
            "--report-dir",
            "reports",
        ])
        .stderr(log)
        .spawn()
        .map_err(|e| e.to_string())
}
fn stopped_clear(root: &Path, reason: &str) -> Result<String, String> {
    if reason.trim().is_empty() || !root.join("paper.sqlite").is_file() {
        return Err("An existing stopped ledger and reason are required.".into());
    }
    let out = engine(root)?
        .args(["clear", "--db", "paper.sqlite", "--reason", reason.trim()])
        .output()
        .map_err(|e| e.to_string())?;
    if out.status.success() {
        Ok("Paper switch cleared. Start the engine when ready.".into())
    } else {
        Err(String::from_utf8_lossy(&out.stderr).to_string())
    }
}
fn control_command(change: Change, reason: String) -> Result<Command, String> {
    match change {
        Change::Strategy(account, strategy) => Ok(Command::SetStrategy { account, strategy }),
        Change::Shadows(enabled) => Ok(Command::SetAutonomy { enabled }),
        Change::Halt if !reason.trim().is_empty() => Ok(Command::Halt { reason }),
        Change::Shutdown => Ok(Command::Shutdown),
        _ => Err("This change requires a different session state.".into()),
    }
}
fn legacy(port: u16) -> Result<V, String> {
    let http = reqwest::blocking::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(3))
        .build()
        .map_err(|e| e.to_string())?;
    let get = |route: &str| -> Result<V, String> {
        use std::io::Read;
        let body = http
            .get(format!("http://127.0.0.1:{port}/{route}"))
            .send()
            .and_then(|r| r.error_for_status())
            .map_err(|e| e.to_string())?;
        serde_json::from_reader(body.take(4_000_000)).map_err(|e| e.to_string())
    };
    let health = get("health")?;
    if health["mode"] != "paper" {
        return Err("Only paper sessions can be monitored".into());
    }
    Ok(
        serde_json::json!({"mode":"paper","session_id":"legacy","health":health,"telemetry":get("telemetry")?}),
    )
}
fn export(root: &Path, image: rune::FramePixels) -> Result<String, String> {
    let path = root.join(format!(
        "Ballast-{}.png",
        chrono::Utc::now().format("%Y%m%d-%H%M%S")
    ));
    let png = image.to_png().ok_or("Unable to encode screenshot")?;
    fs::write(&path, png).map_err(|e| e.to_string())?;
    Ok(format!("Saved {}", path.display()))
}
type Emit = std::sync::Arc<dyn Fn(Event) + Sync + Send>;
pub fn run(root: PathBuf, wake: rune::Waker) -> Link {
    let (tx, requests) = mpsc::channel();
    let (events, rx) = mpsc::channel();
    let emit: Emit = std::sync::Arc::new(move |e| {
        if events.send(e).is_ok() {
            wake()
        }
    });
    std::thread::spawn(move || {
        let profile = root.join("Paper");
        let mut source = Source::Welcome;
        let mut child: Option<Child> = None;
        let mut client: Option<Client> = None;
        let mut latest = V::Null;
        let mut chart: Option<(String, String)> = None;
        let mut next = Instant::now();
        let mut candles = Instant::now();
        loop {
            let job = requests.recv_timeout(next.saturating_duration_since(Instant::now()));
            let completed = |message| emit(Event::ControlResult(message));
            match job {
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
                Ok(Job::Flush(done)) => {
                    let _ = done.send(());
                }
                Ok(Job::Connect(new)) => {
                    emit(Event::Connected(new.clone()));
                    source = new;
                    latest = V::Null;
                    client = None;
                    chart = None;
                    next = Instant::now();
                }
                Ok(Job::Save(p)) => {
                    if let Err(e) = p.save(&root) {
                        emit(Event::Message(e))
                    }
                }
                Ok(Job::Chart(pair, interval)) => {
                    chart = Some((pair, interval));
                    candles = Instant::now();
                    next = Instant::now();
                }
                Ok(Job::ClearStopped(reason)) => {
                    if source == Source::Managed && client.is_none() && child.is_none() {
                        completed(stopped_clear(&profile, &reason).unwrap_or_else(|e| e))
                    } else {
                        completed("Stop the managed paper session first.".into())
                    }
                }
                Ok(Job::Launch(venue, pairs)) => {
                    if source == Source::Managed
                        && child.is_none()
                        && client.is_none()
                        && Client::attach(&profile.join("session")).is_err()
                    {
                        match launch(&profile, &venue, &pairs) {
                            Ok(h) => {
                                child = Some(h);
                                completed("Starting paper engine…".into())
                            }
                            Err(e) => completed(e),
                        }
                    } else {
                        completed("A session already exists. No duplicate engine started.".into())
                    }
                    next = Instant::now();
                }
                Ok(Job::Apply {
                    change,
                    reason,
                    session,
                    revision,
                }) => {
                    if let Some(c) = client
                        .as_mut()
                        .filter(|c| c.session_id() == session && latest["revision"] == revision)
                    {
                        let result = control_command(change, reason).and_then(|cmd| c.command(cmd));
                        completed(result.unwrap_or_else(|e| e));
                        next = Instant::now()
                    } else {
                        completed("Session changed. Review the action again.".into())
                    }
                }
                Ok(other) => {
                    let send = emit.clone();
                    let home = root.clone();
                    let evidence = if matches!(other, Job::Ask(..)) {
                        latest.clone()
                    } else {
                        V::Null
                    };
                    std::thread::spawn(move || match other {
                        Job::Ask(request, q, session, port, id) => {
                            if evidence["session_id"] != session {
                                send(Event::Reply(
                                    request,
                                    session,
                                    "Session changed. Ask again.".into(),
                                    Page::Risk,
                                ));
                                return;
                            }
                            let use_model = !id.is_empty() && analyst::intent(&q) == "unknown";
                            let topic = if !use_model {
                                None
                            } else {
                                analyst::route(port, &id, &q).ok()
                            };
                            let (mut text, page) =
                                analyst::explain(&q, &evidence, topic.as_deref());
                            if use_model && topic.is_none() {
                                text.push_str(
                                    "\nLocal model unavailable or invalid. Used built-in analysis.",
                                )
                            }
                            send(Event::Reply(request, session, text, page))
                        }
                        Job::Study(request) => send(Event::Study(
                            crate::research::run(request).unwrap_or_else(|e| e),
                        )),
                        Job::Discover(port) => match analyst::models(port) {
                            Ok(m) => send(Event::Models(m)),
                            Err(e) => send(Event::Message(e)),
                        },
                        Job::Image(i) => {
                            send(Event::Message(export(&home, i).unwrap_or_else(|e| e)))
                        }
                        Job::Login(a, b) => match resident::autostart(a, b) {
                            Ok(()) => send(Event::Login(a, b)),
                            Err(e) => send(Event::Message(e)),
                        },
                        Job::Alert(title, msg) => resident::notify(&title, &msg),
                        _ => unreachable!(),
                    });
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
            if next > Instant::now() {
                continue;
            }
            next = Instant::now() + Duration::from_secs(2);
            if let Some(handle) = child.as_mut() {
                if let Ok(Some(status)) = handle.try_wait() {
                    child = None;
                    if !status.success() {
                        emit(Event::Message(format!(
                            "Engine exited. Review {}",
                            profile.join("engine.log").display()
                        )))
                    }
                }
            }
            let result = match &source {
                Source::Welcome => continue,
                Source::Demo if !latest.is_null() => continue,
                Source::Demo => Ok(demo()),
                Source::Legacy(port) => legacy(*port),
                other => {
                    let dir = match other {
                        Source::Attach(p) => PathBuf::from(p),
                        _ => profile.join("session"),
                    };
                    if client.is_none() {
                        match Client::attach(&dir) {
                            Ok(c) => client = Some(c),
                            Err(e) => {
                                emit(Event::Disconnected(e));
                                continue;
                            }
                        }
                    }
                    client.as_mut().unwrap().snapshot()
                }
            };
            match result {
                Err(e) => {
                    client = None;
                    emit(Event::Disconnected(e))
                }
                Ok(v) => {
                    latest = v;
                    emit(Event::Snapshot(latest.clone()));
                    if candles <= Instant::now() {
                        if let (Some(c), Some((pair, interval))) = (&client, &chart) {
                            let data = c.candles(pair, interval);
                            emit(Event::Bars(pair.clone(), interval.clone(), data));
                            candles = Instant::now() + Duration::from_secs(30)
                        }
                    }
                }
            }
        }
    });
    Link { tx, rx }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn existing_chart_display_settings_migrate_once_without_touching_the_old_file() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("layout.ron");
        let legacy = r#"{ "egui": "(data:([(42,(type_id:(12),ron:\"other\",generation:1)),(43,(type_id:(13),ron:\"(plots:((style:Line,enabled:(true,false,false,false,false,false,false,false,false,false),overview:true,events:false,previous:false),(style:Ohlc,enabled:(false,true,false,false,false,false,false,false,false,false),overview:false,events:true,previous:false)),detached:true,window_size:(920.0,610.0),zoom:Some(55))\",generation:1))]))","window":"(inner_size_points:Some((x:857.0,y:608.0)),fullscreen:false)" }"#;
        fs::write(&path, legacy).unwrap();
        let conn = store(root.path()).unwrap();
        conn.execute(
            "INSERT INTO preferences VALUES('desktop',?1)",
            [r#"{"theme":"Dark"}"#],
        )
        .unwrap();
        let mut p = Prefs::read(root.path()).unwrap();
        let chart = serde_json::to_value(&p.chart_layout).unwrap();
        assert_eq!(chart["zoom"], 55);
        assert_eq!(chart["plots"][0]["style"], "Line");
        assert_eq!(chart["detached"], true);
        assert_eq!(p.theme, "Dark");
        assert_eq!(p.window.unwrap().points(), (857., 608.));
        p.chart_layout = Default::default();
        p.save(root.path()).unwrap();
        assert!(Prefs::read(root.path()).unwrap().chart_layout == Default::default());
        assert_eq!(fs::read_to_string(&path).unwrap(), legacy);
    }

    #[test]
    fn history_is_local_and_opt_in() {
        let folder = tempfile::tempdir().unwrap();
        let mut prefs = Prefs::default();
        prefs
            .history
            .push(("You".into(), "question".into(), Page::Overview));
        prefs.save(folder.path()).unwrap();
        assert!(Prefs::read(folder.path()).unwrap().history.is_empty());
        prefs.remember = true;
        prefs.save(folder.path()).unwrap();
        assert_eq!(Prefs::read(folder.path()).unwrap().history, prefs.history);
    }
    #[test]
    #[ignore = "Requires the packaged engine and public Kraken data"]
    fn managed_profile_daemon_lifecycle() {
        let dir = tempfile::tempdir().unwrap();
        let mut child = launch(dir.path(), "kraken", "BTC/GBP,ETH/GBP").unwrap();
        let result = (|| -> Result<(), String> {
            let mut attempts = 0;
            let mut client = loop {
                if let Ok(c) = Client::attach(&dir.path().join("session")) {
                    break c;
                }
                if child.try_wait().unwrap().is_some() || attempts >= 120 {
                    return Err(
                        fs::read_to_string(dir.path().join("engine.log")).unwrap_or_default()
                    );
                }
                std::thread::sleep(Duration::from_millis(250));
                attempts += 1;
            };
            let snap = client.snapshot()?;
            if snap["mode"] != "paper" || snap["health"]["kill_switch_engaged"] != true {
                return Err("Unsafe startup".into());
            }
            drop(client);
            std::thread::sleep(Duration::from_secs(4));
            let mut client = Client::attach(&dir.path().join("session"))?;
            let data = client.snapshot()?;
            let portfolio = Portfolio::from_snapshot(&data);
            println!(
                "{} marks, {} accounts, {} markets",
                portfolio.points.len(),
                rows(&data["accounts"]).len(),
                rows(&data["telemetry"]["markets"]).len()
            );
            if portfolio.value.is_none() {
                return Err("Missing initial equity snapshot".into());
            }
            client.command(Command::Shutdown)?;
            for _ in 0..80 {
                if let Some(exit) = child.try_wait().unwrap() {
                    if !exit.success() {
                        return Err(format!("Daemon exit {exit}"));
                    }
                    return Ok(());
                }
                std::thread::sleep(Duration::from_millis(200));
            }
            Err("No shutdown".into())
        })();
        if child.try_wait().unwrap().is_none() {
            let _ = child.kill();
            let _ = child.wait();
        }
        result.unwrap();
    }
}
