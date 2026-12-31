//! Finite public Kraken tape for compare_clocks. Redirect stderr to keep the run metadata.
#![forbid(unsafe_code)]

use ballast_engine::{
    adapter::{
        kraken::{
            clocks::{ClockStatus, ShadowClock},
            KrakenAdapter, KRAKEN_MAX_OHLC_CANDLES, KRAKEN_REST_BASE, KRAKEN_WS_URL,
        },
        MarketIntegrity,
    },
    backtest::paired::FutureBooks,
    config::{load_allowlist_yaml, load_risk_limits_yaml},
    domain::UtcTimestamp,
    risk::DailyControlsConfig,
    runtime::{validate_env_mode, DaemonConfig},
    transport::TokenBucketRateLimiter,
    CandleInterval::{self, H1, M5},
    MarketDataAdapter, MarketEvent, Symbol,
};
use chrono::{Duration, Utc};
use clap::Parser;
use futures_util::{stream, SinkExt, StreamExt};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    error::Error,
    fs::File,
    io::{BufWriter, Write},
    path::{Path, PathBuf},
    process::ExitCode,
    time::Duration as Timeout,
};
use tokio::sync::mpsc;
use tokio::time::{sleep, timeout};
use tokio_tungstenite::{
    connect_async_with_config,
    tungstenite::{protocol::WebSocketConfig, Message},
};

type Result<T> = std::result::Result<T, Box<dyn Error + Send + Sync>>;
const MAX_BYTES: usize = 512 * 1024 * 1024;
const MAX_FRAME: usize = 1024 * 1024;
const OFFSET: i64 = 2;
const IDLE: i64 = 20;
const QUEUE: usize = 128;
const REQUESTS_PER_SECOND: u32 = 2;
const HTTP_TIMEOUT: u64 = 15;

#[derive(Parser)]
#[command(about = "Record a finite public paper tape, with JSON metadata on stderr")]
struct Args {
    /// Comma-separated canonical GBP markets from the reviewed configuration.
    #[arg(long, value_delimiter = ',', required = true)]
    symbols: Vec<Symbol>,
    /// Full five-minute slots after the partial startup bucket, from 1 through 288.
    #[arg(long, value_parser=clap::value_parser!(u32).range(1..=288))]
    slots: u32,
    /// Keep verified future depth in an explicitly incomplete diagnostic tape.
    #[arg(long)]
    withhold_future_books: bool,
    /// New local file. Never append to or replace a previous observation.
    #[arg(long)]
    output: PathBuf,
}

#[derive(Clone)]
struct Target {
    symbol: Symbol,
    interval: CandleInterval,
    close: UtcTimestamp,
    seed: bool,
}

enum Input {
    Ws(String),
    Rest(Target, Option<String>),
}

struct Recorder {
    clocks: BTreeMap<(Symbol, CandleInterval), ShadowClock>,
    adapter: KrakenAdapter,
    integrity: MarketIntegrity,
    pending: BTreeSet<(String, String)>,
    unseeded: usize,
    remaining: usize,
    unavailable: usize,
    future_books: FutureBooks,
    withheld_book_events: usize,
    started: UtcTimestamp,
    cutover: Option<UtcTimestamp>,
    through: UtcTimestamp,
    until: UtcTimestamp,
    last: UtcTimestamp,
    last_ws: UtcTimestamp,
    bytes: usize,
    sha: Sha256,
}

fn floor(time: UtcTimestamp, interval: CandleInterval) -> UtcTimestamp {
    let width = interval.seconds();
    UtcTimestamp::from_timestamp(time.timestamp().div_euclid(width) * width, 0).expect("UTC grid")
}

impl Recorder {
    fn new(symbols: &[Symbol], slots: u32, started: UtcTimestamp) -> Result<(Self, Vec<Target>)> {
        let mut clocks = BTreeMap::new();
        let mut plan = Vec::new();
        let mut pending = BTreeSet::new();
        for symbol in symbols {
            for name in ["ohlc", "trade", "book", "depth"] {
                pending.insert((symbol.to_string(), name.to_owned()));
            }
            for iv in [M5, H1] {
                let clock = ShadowClock::new(symbol.clone(), iv, started)?;
                for (i, close) in clock.scheduled_closes(slots + 1).enumerate() {
                    plan.push(Target {
                        symbol: symbol.clone(),
                        interval: iv,
                        close,
                        seed: i == 0,
                    });
                }
                clocks.insert((symbol.clone(), iv), clock);
            }
        }
        plan.sort_by_key(|x| x.close);
        let through = plan.last().ok_or("empty schedule")?.close;
        let until =
            through + Duration::seconds(DailyControlsConfig::default().stale_feed_halt_seconds);
        Ok((
            Self {
                unseeded: clocks.len(),
                clocks,
                adapter: KrakenAdapter::default(),
                integrity: MarketIntegrity::default(),
                pending,
                remaining: plan.len(),
                unavailable: 0,
                future_books: FutureBooks::Reject,
                withheld_book_events: 0,
                started,
                cutover: None,
                through,
                until,
                last: started,
                last_ws: started,
                bytes: 0,
                sha: Sha256::new(),
            },
            plan,
        ))
    }

    fn finished(&self) -> bool {
        self.cutover.is_some() && self.remaining == 0 && self.last_ws >= self.until
    }

    fn complete(&self, captured: bool) -> bool {
        captured
            && self.future_books == FutureBooks::Reject
            && self.unavailable == 0
            && self.withheld_book_events == 0
    }

    fn write(&mut self, out: &mut impl Write, kind: &str, raw: &str) -> Result<()> {
        if raw.contains(['\r', '\n']) {
            return Err("multiline payload cannot be preserved in a tape record".into());
        }
        let line = format!(
            "{}\t{kind}\t{raw}\n",
            self.last.timestamp_nanos_opt().ok_or("clock overflow")?
        );
        if self.bytes + line.len() > MAX_BYTES {
            return Err("tape byte limit exceeded".into());
        }
        out.write_all(line.as_bytes())?;
        self.sha.update(line.as_bytes());
        self.bytes += line.len();
        Ok(())
    }

    fn accept(&mut self, at: UtcTimestamp, input: Input, out: &mut impl Write) -> Result<()> {
        if at < self.last || at - self.last_ws > Duration::seconds(IDLE) {
            return Err("backwards clock or WebSocket observation gap".into());
        }
        if self.cutover.is_none() && floor(at, M5) != floor(self.started, M5) {
            return Err("bootstrap crossed a UTC boundary".into());
        }
        self.last = at;
        match input {
            Input::Ws(raw) => {
                self.last_ws = at;
                if let Some(kind) = self.websocket(&raw)? {
                    self.write(out, kind, &raw)?;
                }
            }
            Input::Rest(t, body) => {
                let raw = body.as_deref().map(str::trim).unwrap_or("null");
                let clock = self
                    .clocks
                    .get_mut(&(t.symbol.clone(), t.interval))
                    .ok_or("undeclared target")?;
                if !t.seed && (at < t.close || self.cutover.is_none()) {
                    return Err("premature target observation".into());
                }
                let status = if body.is_some() {
                    let step = clock.observe(t.close, raw, at, at);
                    if t.seed && (step.status != ClockStatus::Bootstrap || step.history.len() < 60)
                    {
                        return Err(format!(
                            "invalid or short bootstrap for {} {:?}",
                            t.symbol, t.interval
                        )
                        .into());
                    }
                    if step.status == ClockStatus::Partial && !step.in_time_at(at) {
                        ClockStatus::Late
                    } else {
                        step.status
                    }
                } else {
                    ClockStatus::Timeout
                };
                match status {
                    ClockStatus::Bootstrap if t.seed => self.unseeded -= 1,
                    ClockStatus::Timely | ClockStatus::Partial | ClockStatus::Empty => (),
                    ClockStatus::Missing
                    | ClockStatus::Timeout
                    | ClockStatus::Late
                    | ClockStatus::Recovered => {
                        self.unavailable += 1;
                        eprintln!(
                            "{}",
                            json!({"phase":"unavailable", "symbol":t.symbol.as_str(),
                            "interval_seconds":t.interval.seconds(), "close_epoch":t.close.timestamp(),
                            "observed":at, "status":status})
                        );
                    }
                    _ => return Err(format!("unusable Kraken REST observation {status:?}").into()),
                }
                // Symbols come from the reviewed canonical set. Embed the original response object.
                let record = format!(
                    r#"{{"symbol":"{}","interval_seconds":{},"close_epoch":{},"response":{raw}}}"#,
                    t.symbol,
                    t.interval.seconds(),
                    t.close.timestamp()
                );
                self.write(out, "rest", &record)?;
                if t.seed && body.is_none() {
                    return Err("bootstrap timeout".into());
                }
                self.remaining -= 1;
            }
        }
        if self.cutover.is_none() && self.unseeded == 0 && self.pending.is_empty() {
            self.cutover = Some(at);
            eprintln!(
                "{}",
                json!({"phase":"cutover","cutover":at,"through":self.through})
            );
        }
        Ok(())
    }

    fn websocket(&mut self, raw: &str) -> Result<Option<&'static str>> {
        let v: Value = serde_json::from_str(raw)?;
        if v["method"] == "subscribe" && v["success"] == true {
            let channel = v["result"]["channel"].as_str().ok_or("missing channel")?;
            let symbol = v["result"]["symbol"].as_str().ok_or("missing market")?;
            let ack = &v["result"];
            if !v["error"].is_null()
                || !matches!(channel, "book" | "trade" | "ohlc")
                || (channel == "ohlc" && ack.get("interval").is_some_and(|iv| iv != 5))
                || (channel == "book"
                    && ack
                        .get("depth")
                        .is_some_and(|d| d != self.adapter.book_depth as u32))
                || !self.pending.remove(&(symbol.into(), channel.into()))
            {
                return Err("unexpected subscription".into());
            }
            return Ok(None);
        }
        let kind = match (v["channel"].as_str(), v["type"].as_str()) {
            (Some("heartbeat"), _) => return Ok(None),
            (Some("status"), _) if v["data"][0]["system"] == "online" => return Ok(None),
            (Some("ohlc" | "trade"), Some("snapshot")) => return Ok(None),
            (Some("book"), Some("snapshot" | "update")) => "book",
            (Some("ohlc"), Some("update")) => "ohlc",
            (Some("trade"), Some("update")) => "trade",
            _ => return Err("unexpected Kraken status, frame or subscription failure".into()),
        };
        let data = v["data"].as_array().ok_or("market data missing")?;
        for item in data {
            let sym = Symbol::parse(item["symbol"].as_str().ok_or("market missing")?)?;
            if !self.clocks.contains_key(&(sym, M5)) || (kind == "ohlc" && item["interval"] != 5) {
                return Err("undeclared pair or interval".into());
            }
        }
        let events = self.adapter.parse_ws_message_at(raw, self.last)?;
        if data.is_empty() || (kind != "ohlc" && events.len() != data.len()) {
            return Err("unusable market frame or missing book snapshot".into());
        }
        for e in events {
            match &e {
                MarketEvent::BookSnapshot { symbol, .. } => {
                    self.pending.remove(&(symbol.to_string(), "depth".into()));
                }
                MarketEvent::Candle { .. } => continue,
                _ => (),
            }
            self.integrity.observe(&e)?;
            match &e {
                MarketEvent::BookSnapshot {
                    symbol, timestamp, ..
                }
                | MarketEvent::BookDelta {
                    symbol, timestamp, ..
                } => {
                    if self.future_books.check(symbol, *timestamp, self.last)? {
                        self.withheld_book_events += 1;
                    }
                }
                MarketEvent::Trade {
                    symbol, timestamp, ..
                } if *timestamp > self.last => {
                    return Err(format!(
                        "future trade for {symbol} at {timestamp:?}, received {:?}",
                        self.last
                    )
                    .into());
                }
                _ => {}
            }
        }
        Ok(Some(kind))
    }
}

impl Args {
    fn validate(&self) -> Result<()> {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        let (_, path) =
            load_risk_limits_yaml(&root.join(DaemonConfig::default().risk_config_path))?;
        let reviewed = load_allowlist_yaml(&root.join(path))?;
        let mut seen = BTreeSet::new();
        for symbol in &self.symbols {
            if !seen.insert(symbol)
                || symbol.quote() != "GBP"
                || !reviewed.contains(symbol.as_str())
            {
                return Err("require distinct reviewed canonical GBP pairs".into());
            }
        }
        Ok(())
    }

    fn open(&self) -> Result<File> {
        Ok(File::create_new(&self.output)?)
    }
}

impl Target {
    fn url(&self) -> Result<String> {
        let pair = KrakenAdapter::default()
            .to_native_symbol(&self.symbol)?
            .replace('/', "");
        Ok(format!(
            "{KRAKEN_REST_BASE}/OHLC?pair={pair}&interval={}&count={KRAKEN_MAX_OHLC_CANDLES}",
            self.interval.seconds() / 60
        ))
    }

    async fn fetch(self, client: &reqwest::Client, rate: &TokenBucketRateLimiter) -> Result<Input> {
        if !self.seed {
            let due = self.close + Duration::seconds(OFFSET);
            if let Ok(wait) = (due - Utc::now()).to_std() {
                sleep(wait).await;
            }
        }
        let get = async {
            rate.acquire().await;
            let mut response = client.get(self.url()?).send().await?;
            if !response.status().is_success() {
                return Err(format!("public OHLC returned {}", response.status()).into());
            }
            let mut body = Vec::new();
            while let Some(chunk) = response.chunk().await? {
                if body.len() + chunk.len() > MAX_FRAME {
                    return Err("oversize OHLC response".into());
                }
                body.extend_from_slice(&chunk);
            }
            Result::Ok(String::from_utf8(body)?)
        };
        let response = timeout(Timeout::from_secs(HTTP_TIMEOUT), get)
            .await
            .ok()
            .transpose()?;
        Ok(Input::Rest(self, response))
    }
}

type Sender = mpsc::Sender<(UtcTimestamp, Input)>;

fn socket_input(message: Message) -> Result<Option<Input>> {
    match message {
        Message::Text(raw) => Ok(Some(Input::Ws(raw.to_string()))),
        Message::Ping(_) | Message::Pong(_) => Ok(None),
        _ => Err("unexpected WebSocket message or disconnect".into()),
    }
}

fn enqueue(tx: &Sender, input: Input) -> Result<()> {
    match tx.try_send((Utc::now(), input)) {
        Ok(()) | Err(mpsc::error::TrySendError::Closed(_)) => Ok(()),
        Err(mpsc::error::TrySendError::Full(_)) => Err("input overflow, frame dropped".into()),
    }
}

// Only one task stamps receipts, before validation and disk I/O. Never block it on a full queue.
async fn stream_inputs(tx: Sender, symbols: Vec<Symbol>, plan: Vec<Target>) -> Result<()> {
    let config = WebSocketConfig::default()
        .max_frame_size(Some(MAX_FRAME))
        .max_message_size(Some(MAX_FRAME));
    let (mut ws, _) = timeout(
        Timeout::from_secs(15),
        connect_async_with_config(KRAKEN_WS_URL, Some(config), false),
    )
    .await??;
    for msg in KrakenAdapter::default().subscribe_messages(&symbols, &[M5])? {
        if serde_json::from_str::<Value>(&msg)?["params"]["channel"] != "ticker" {
            ws.send(Message::text(msg)).await?;
        }
    }
    // This capture needs one attempt, a bounded body and no redirect to a different origin.
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .build()?;
    let rate = TokenBucketRateLimiter::new(REQUESTS_PER_SECOND);
    let mut rest = stream::iter(plan)
        .map(|target| target.fetch(&client, &rate))
        .buffer_unordered(symbols.len() * 2)
        .fuse();
    loop {
        let input = tokio::select! {
            _=tx.closed()=>return Ok(()),
            _=sleep(Timeout::from_secs(IDLE as u64))=>return Err("WebSocket idle timeout".into()),
            msg=ws.next()=>socket_input(msg.ok_or("WebSocket ended")??)?,
            Some(result)=rest.next()=>Some(result?),
        };
        if let Some(input) = input {
            enqueue(&tx, input)?;
        }
    }
}

#[tokio::main(worker_threads = 2)]
async fn main() -> Result<ExitCode> {
    let args = Args::parse();
    validate_env_mode()?;
    args.validate()?;
    let (mut r, plan) = Recorder::new(&args.symbols, args.slots, Utc::now())?;
    if args.withhold_future_books {
        r.future_books = FutureBooks::Withhold;
    }
    let mut out = BufWriter::new(args.open()?);
    let symbols = args
        .symbols
        .iter()
        .map(Symbol::as_str)
        .collect::<Vec<_>>()
        .join(",");
    eprintln!(
        "{}",
        json!({"phase":"recording","complete":false,"symbols":symbols,"started":r.started,
        "slots":args.slots,"through":r.through,"observe_until":r.until,
        "max_bytes":MAX_BYTES,"max_frame_bytes":MAX_FRAME,"rest_offset_seconds":OFFSET,
        "queue_records":QUEUE,"idle_timeout_seconds":IDLE,"rest_timeout_seconds":HTTP_TIMEOUT,
        "requests_per_second":REQUESTS_PER_SECOND,"attempts_per_target":1,
        "future_books":r.future_books,"requests":r.remaining,"bootstraps":r.unseeded,"book_depth":r.adapter.book_depth as u32})
    );
    let (tx, mut rx) = mpsc::channel(QUEUE);
    let limit = (r.until - r.started + Duration::seconds(IDLE)).to_std()?;
    let task =
        tokio::spawn(async move { timeout(limit, stream_inputs(tx, args.symbols, plan)).await? });
    let mut result = Ok(());
    while let Some((at, input)) = rx.recv().await {
        result = r.accept(at, input, &mut out);
        if result.is_err() || r.finished() {
            break;
        }
    }
    drop(rx);
    let network = task.await.unwrap_or_else(|e| Err(e.into()));
    let result = result.and(network).and(
        out.flush()
            .and_then(|()| out.get_ref().sync_all())
            .map_err(Into::into),
    );
    let captured = result.is_ok() && r.finished();
    let complete = r.complete(captured);
    eprintln!(
        "{}",
        json!({"phase":if complete {"complete"} else {"incomplete"},"complete":complete,"window_captured":captured,
        "symbols":symbols,"slots":args.slots,"cutover":r.cutover,"through":r.through,"observed_until":r.last_ws,
        "remaining":r.remaining,"unavailable":r.unavailable,"bytes":r.bytes,
        "future_books":r.future_books,"withheld_book_events":r.withheld_book_events,
        "sha256":format!("{:x}",r.sha.finalize()),"error":result.err().map(|e|e.to_string())})
    );
    Ok(if complete {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}
#[cfg(test)]
mod tests {
    use super::*;

    fn at(epoch: i64) -> UtcTimestamp {
        UtcTimestamp::from_timestamp(epoch, 0).unwrap()
    }

    fn setup() -> (Recorder, Vec<Target>) {
        Recorder::new(&[Symbol::parse("BTC/GBP").unwrap()], 1, at(360_001)).unwrap()
    }

    fn reply(target: &Target, count: i64) -> String {
        let rows: Vec<_> = (0..=count)
            .rev()
            .map(|n| {
                json!([
                    target.close.timestamp() - n * target.interval.seconds(),
                    "100",
                    "101",
                    "99",
                    "100",
                    "100",
                    "1.0000",
                    1
                ])
            })
            .collect();
        json!({"error":[], "result":{"XXBTZGBP":rows, "last":1}}).to_string()
    }

    fn feed(rec: &mut Recorder, at: UtcTimestamp, raw: &str) -> Result<()> {
        rec.accept(at, Input::Ws(raw.to_owned()), &mut std::io::sink())
    }

    #[test]
    fn require_reviewed_markets_positive_bounded_window_and_new_output() {
        let tmp = tempfile::NamedTempFile::new().unwrap();
        let parse = |pair: &str, slots: &str| {
            Args::try_parse_from([
                "tape",
                "--symbols",
                pair,
                "--slots",
                slots,
                "--output",
                tmp.path().to_str().unwrap(),
            ])
        };
        assert!(parse("BTC/GBP", "0").is_err());
        assert!(parse("BTC/GBP", "9999").is_err());
        for bad in ["BTC/USD", "BTC/GBP,BTC/GBP", "AAA/GBP"] {
            assert!(parse(bad, "1").unwrap().validate().is_err());
        }
        let valid = parse("BTC/GBP", "1").unwrap();
        valid.validate().unwrap();
        assert!(valid.open().is_err());
    }

    #[test]
    fn hourly_requests_reach_the_five_minute_horizon_when_starting_between_hours() {
        // At hh:56 there is one partial M5 and H1 close, then 12 full M5 and one H1.
        let (r, plan) =
            Recorder::new(&[Symbol::parse("BTC/GBP").unwrap()], 12, at(363_360)).unwrap();
        assert_eq!(r.through, at(367_200));
        assert_eq!(
            plan.iter()
                .filter(|x| x.interval == H1)
                .map(|x| x.close.timestamp())
                .collect::<Vec<_>>(),
            [360_000, 363_600, 367_200]
        );
    }

    #[test]
    fn bootstrap_and_partial_slot_are_separate_from_the_requested_window() {
        let (mut r, plan) = setup();
        assert_eq!(r.through, at(360_600));
        assert_eq!(
            plan.iter().map(|x| x.close.timestamp()).collect::<Vec<_>>(),
            [360_000, 360_000, 360_300, 360_600]
        );
        for t in plan.into_iter().take(2) {
            let raw = reply(&t, 60);
            let mut out = Vec::new();
            r.accept(at(360_002), Input::Rest(t, Some(raw.clone())), &mut out)
                .unwrap();
            assert!(String::from_utf8(out)
                .unwrap()
                .contains(&format!("\"response\":{raw}")));
        }
        assert!(
            r.cutover.is_none(),
            "still waiting for subscriptions and depth"
        );
        r.pending.clear();
        feed(&mut r, at(360_003), r#"{"channel":"heartbeat"}"#).unwrap();
        assert_eq!(r.cutover, Some(at(360_003)));
        assert!(!r.finished());
        r.remaining = 0;
        r.last_ws = r.until - Duration::nanoseconds(1);
        assert!(!r.finished());
        r.last_ws = r.until;
        assert!(r.finished());
    }

    #[test]
    fn reject_short_mismatched_invalid_and_missing_seeds() {
        for bad in [
            None,
            Some(String::from("{}")),
            Some(reply(&setup().1[0], 59)),
            Some(reply(&setup().1[0], 60).replace("XXBTZGBP", "XETHZGBP")),
        ] {
            let (mut r, plan) = setup();
            assert!(r
                .accept(
                    at(360_003),
                    Input::Rest(plan[0].clone(), bad),
                    &mut Vec::new()
                )
                .is_err());
        }
        let (mut r, _) = setup();
        r.last_ws = at(360_299);
        assert!(feed(&mut r, at(360_300), r#"{"channel":"heartbeat"}"#).is_err());
    }

    #[test]
    fn reject_bad_ack_and_alignment_and_do_not_substitute_a_missing_tail() {
        let (mut r, plan) = setup();
        let wrong = json!({"method":"subscribe","success":true,
            "result":{"channel":"ohlc","symbol":"BTC/GBP","interval":60}});
        assert!(feed(&mut r, at(360_002), &wrong.to_string()).is_err());
        let mut misaligned = plan[0].clone();
        misaligned.close -= Duration::seconds(1);
        let raw = reply(&misaligned, 60);
        assert!(r
            .accept(
                at(360_002),
                Input::Rest(plan[0].clone(), Some(raw)),
                &mut Vec::new()
            )
            .is_err());
        let (mut r, plan) = setup();
        r.pending.clear();
        let mut out = Vec::new();
        for t in &plan[..2] {
            r.accept(
                at(360_002),
                Input::Rest(t.clone(), Some(reply(t, 60))),
                &mut out,
            )
            .unwrap();
        }
        r.last_ws = at(360_300);
        let previous = plan.iter().find(|t| t.seed && t.interval == M5).unwrap();
        let next = &plan[2];
        let cached = reply(previous, 60);
        r.accept(
            at(360_302),
            Input::Rest(next.clone(), Some(cached.clone())),
            &mut out,
        )
        .unwrap();
        assert_eq!(r.unavailable, 1);
        let text = String::from_utf8(out).unwrap();
        let last = text.lines().last().unwrap();
        assert!(last.contains("\"close_epoch\":360300"));
        assert!(last.contains(&cached));
    }

    #[test]
    fn timeouts_are_null_and_do_not_count_as_publications() {
        let (mut r, plan) = setup();
        r.cutover = Some(at(360_003));
        r.last_ws = at(360_600);
        let mut out = Vec::new();
        r.accept(
            at(360_610),
            Input::Rest(plan.last().unwrap().clone(), None),
            &mut out,
        )
        .unwrap();
        let line = String::from_utf8(out).unwrap();
        assert!(line.ends_with("\"response\":null}\n"));
        assert_eq!(r.unavailable, 1);
    }

    #[test]
    fn preserve_wire_precision_filter_snapshots_and_disallow_loss() {
        let (mut r, _) = setup();
        let now = at(360_003);
        let snapshot = r#"{"channel":"book","type":"snapshot","data":[{"symbol":"BTC/GBP","timestamp":"1970-01-05T04:00:02Z","checksum":2642521834,"asks":[{"price":101.00,"qty":1.00}],"bids":[{"price":100.00,"qty":1.00}]}]}"#;
        let mut out = Vec::new();
        r.accept(now, Input::Ws(snapshot.into()), &mut out).unwrap();
        let before = out.clone();
        assert_eq!(
            String::from_utf8(before.clone()).unwrap(),
            format!("360003000000000\tbook\t{snapshot}\n")
        );
        for kind in ["ohlc", "trade"] {
            let snapshot = json!({"channel":kind,"type":"snapshot","data":[]});
            r.accept(now, Input::Ws(snapshot.to_string()), &mut out)
                .unwrap();
        }
        assert_eq!(out, before);
        assert!(feed(&mut r, now, &snapshot.replace("2642521834", "1")).is_err());
        assert!(feed(&mut r, at(360_002), r#"{"channel":"heartbeat"}"#).is_err());
        assert!(feed(&mut r, now, r#"{"method":"subscribe","success":false}"#).is_err());
        r.bytes = MAX_BYTES;
        assert!(feed(&mut r, now, snapshot).is_err());
    }

    #[test]
    fn future_depth_is_strict_by_default_and_diagnostic_only_by_request() {
        let snapshot = r#"{"channel":"book","type":"snapshot","data":[{"symbol":"BTC/GBP","timestamp":"1970-01-05T04:00:02Z","checksum":2642521834,"asks":[{"price":101.00,"qty":1.00}],"bids":[{"price":100.00,"qty":1.00}]}]}"#;
        let raw = snapshot.replace("04:00:02Z", "04:00:03.000001Z");
        let now = at(360_003);
        let (mut strict, _) = setup();
        let mut out = Vec::new();
        let error = strict
            .accept(now, Input::Ws(raw.clone()), &mut out)
            .unwrap_err();
        assert!(error.to_string().contains("BTC/GBP"), "{error}");
        assert!(out.is_empty());
        let (mut diagnostic, _) = setup();
        assert!(diagnostic.complete(true));
        diagnostic.future_books = FutureBooks::Withhold;
        assert!(
            !diagnostic.complete(true),
            "diagnostics cannot certify a strict capture"
        );
        diagnostic
            .accept(now, Input::Ws(raw.clone()), &mut out)
            .unwrap();
        assert_eq!(diagnostic.withheld_book_events, 1);
        assert!(!diagnostic.complete(true));
        let trade = r#"{"channel":"trade","type":"update","data":[{"symbol":"BTC/GBP","price":"101","qty":"1","side":"buy","timestamp":"1970-01-05T04:00:03.000001Z"}]}"#;
        let before = out.clone();
        let error = diagnostic
            .accept(now, Input::Ws(trade.into()), &mut out)
            .unwrap_err();
        assert_eq!(before, out);
        assert!(error.to_string().contains("future trade"), "{error}");
        assert_eq!(diagnostic.withheld_book_events, 1);
        assert!(String::from_utf8(out).unwrap().contains(&raw));
        assert!(feed(&mut diagnostic, now, &raw.replace("2642521834", "1")).is_err());
    }

    #[test]
    fn disconnect_and_queue_loss_are_terminal() {
        assert!(socket_input(Message::Close(None)).is_err());
        let (tx, _rx) = mpsc::channel(1);
        let next = || {
            socket_input(Message::text(r#"{"channel":"heartbeat"}"#))
                .unwrap()
                .unwrap()
        };
        enqueue(&tx, next()).unwrap();
        assert!(enqueue(&tx, next()).is_err());
    }

    #[test]
    fn public_frames_use_acknowledged_pairs_and_fixed_kraken_spot_urls() {
        let (mut r, plan) = setup();
        for channel in ["book", "trade", "ohlc"] {
            let msg = json!({"method":"subscribe","result":{"channel":channel,"symbol":"BTC/GBP"},"success":true});
            feed(&mut r, at(360_002), &msg.to_string()).unwrap();
        }
        assert_eq!(r.pending.len(), 1);
        for t in &plan {
            let url = t.url().unwrap();
            assert!(url.starts_with("https://api.kraken.com/0/public/OHLC?pair=XBTGBP&interval="));
            assert!(url.ends_with("&count=720"));
        }
        for (kind, raw) in [
            (
                "trade",
                r#"{"channel":"trade","type":"update","data":[{"symbol":"BTC/GBP","side":"buy","qty":0.123,"price":100.00,"timestamp":"1970-01-05T04:00:00Z"}]}"#,
            ),
            (
                "ohlc",
                r#"{"channel":"ohlc","type":"update","data":[{"symbol":"BTC/GBP","interval":5,"interval_begin":"1970-01-05T04:00:00Z","open":100,"high":101,"low":99,"close":101,"volume":0.123,"trades":2}]}"#,
            ),
        ] {
            let mut output = Vec::new();
            r.accept(at(360_003), Input::Ws(raw.into()), &mut output)
                .unwrap();
            assert!(String::from_utf8(output)
                .unwrap()
                .contains(&format!("\t{kind}\t{raw}\n")));
        }
    }

    #[test]
    fn late_partial_response_counts_as_incomplete_even_after_full_success() {
        let (mut r, plan) = setup();
        r.pending.clear(); // Already subscribed. This test isolates the REST schedule.
        let mut out = Vec::new();
        let mut ws = at(360_001);
        let late = Duration::seconds(DailyControlsConfig::default().stale_feed_halt_seconds + 1);
        for (i, t) in plan.into_iter().enumerate() {
            let receipt = match i {
                0 | 1 => at(360_002),
                2 => t.close + late,
                _ => t.close + Duration::seconds(2),
            };
            while ws + Duration::seconds(10) < receipt {
                ws += Duration::seconds(10);
                feed(&mut r, ws, r#"{"channel":"heartbeat"}"#).unwrap();
            }
            let raw = reply(&t, 60);
            r.accept(receipt, Input::Rest(t, Some(raw)), &mut out)
                .unwrap();
        }
        while ws < r.until {
            ws += Duration::seconds(10);
            feed(&mut r, ws, r#"{"channel":"heartbeat"}"#).unwrap();
        }
        assert!(r.finished());
        assert_eq!(
            r.unavailable, 1,
            "late opening target was silently accepted"
        );
    }
}
