//! Structured JSON observability, localhost-only health endpoint, and optional webhook.

use crate::domain::{CandleInterval, FeedStatus, Symbol};
use crate::indicators::decimal_text;
use crate::regime::Regime;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::net::SocketAddr;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::{watch, RwLock as AsyncRwLock};

/// Initialize structured JSON tracing (idempotent across tests/restarts).
pub fn init_json_tracing() {
    let _ = tracing_subscriber::fmt()
        .json()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .try_init();
}

#[derive(Debug, Clone)]
pub struct ObservabilityConfig {
    pub health_bind: SocketAddr,
    pub alert_webhook_url: Option<String>,
}

impl Default for ObservabilityConfig {
    fn default() -> Self {
        Self {
            health_bind: "127.0.0.1:9100".parse().unwrap(),
            alert_webhook_url: None,
        }
    }
}

impl ObservabilityConfig {
    pub fn validate(&self) -> Result<(), String> {
        if !self.health_bind.ip().is_loopback() {
            return Err(format!(
                "refusing non-loopback health bind address: {}",
                self.health_bind
            ));
        }
        Ok(())
    }
}

/// One closed OHLCV bar rendered as decimal text for loopback `/telemetry`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TelemetryCandle {
    pub open_time_utc: String,
    pub open: String,
    pub high: String,
    pub low: String,
    pub close: String,
    pub volume: String,
}

/// Live market-data, indicator, and candle snapshot for one symbol in scope.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MarketTelemetry {
    pub symbol: String,
    pub last: Option<String>,
    pub bid: Option<String>,
    pub ask: Option<String>,
    pub spread_bps: Option<String>,
    pub regime: Option<Regime>,
    pub adx: Option<String>,
    pub atr_bps: Option<String>,
    pub rsi: Option<String>,
    pub m5_bars: usize,
    pub h1_bars: usize,
    pub candles_m5: Vec<TelemetryCandle>,
    pub candles_h1: Vec<TelemetryCandle>,
}

/// Live active strategy summary for one account slot on `/telemetry`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActiveStrategyTelemetry {
    pub account_id: String,
    pub strategy_id: String,
    pub name: String,
    pub timeframe: String,
    pub regime_requirement: String,
    pub tagline: String,
    pub parameters: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CandleQueryResponse {
    pub symbol: String,
    pub interval: String,
    pub candles: Vec<TelemetryCandle>,
}

/// Read-only loopback telemetry snapshot served on `GET /telemetry`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TelemetrySnapshot {
    pub venue: String,
    pub symbols: Vec<String>,
    pub updated_at_utc: String,
    pub markets: Vec<MarketTelemetry>,
    #[serde(default)]
    pub active_strategies: Vec<ActiveStrategyTelemetry>,
    #[serde(default)]
    pub strategy_library: Vec<crate::strategy::library::StrategySpec>,
    #[serde(default)]
    pub agent_brain: Option<crate::agent_brain::AgentBrainSnapshot>,
}

/// Snapshot of daemon runtime state served by `/health`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HealthSnapshot {
    pub session_id: Option<String>,
    pub journal_fault: bool,
    pub decision_intervals: Vec<DecisionInterval>,
    pub kill_switch_engaged: bool,
    pub kill_switch_reason: String,
    pub feed_status: Option<FeedStatus>,
    pub stuck_orders: usize,
    pub open_positions: usize,
    pub regimes: BTreeMap<String, Regime>,
    pub feed_latency_ms: Option<u64>,
    pub telemetry: Option<TelemetrySnapshot>,
}

/// Interval-specific history and decisions. Quote health is independent.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct DecisionInterval {
    pub symbol: String,
    pub interval_seconds: i64,
    pub history_bars: usize,
    pub history_close_utc: Option<chrono::DateTime<chrono::Utc>>,
    pub evaluated_close_utc: Option<chrono::DateTime<chrono::Utc>>,
    pub state: &'static str,
    pub regime: Option<Regime>,
    pub last_outcome: Option<String>,
}

type CandleCache = Arc<AsyncRwLock<HashMap<(String, String), (Instant, Vec<TelemetryCandle>)>>>;

/// Shared mutable health state updated by the daemon and read by `/health`.
#[derive(Debug, Clone, Default)]
pub struct HealthState {
    inner: Arc<RwLock<HealthSnapshot>>,
    live_candle_rest: Arc<RwLock<bool>>,
    candle_cache: CandleCache,
}

impl HealthState {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub(crate) fn set_session(&self, id: &str, journal_fault: bool) {
        let mut st = self.inner.write().unwrap_or_else(|e| e.into_inner());
        st.session_id = Some(id.to_owned());
        st.journal_fault = journal_fault;
    }

    pub(crate) fn set_decision_intervals(&self, intervals: Vec<DecisionInterval>) {
        self.inner
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .decision_intervals = intervals;
    }

    pub fn set_kill_switch(&self, engaged: bool, reason: impl Into<String>) {
        let mut st = self.inner.write().unwrap_or_else(|e| e.into_inner());
        st.kill_switch_engaged = engaged;
        st.kill_switch_reason = reason.into();
    }

    pub fn set_feed_status(&self, status: FeedStatus) {
        self.inner
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .feed_status = Some(status);
    }

    pub fn set_open_positions(&self, count: usize) {
        self.inner
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .open_positions = count;
    }

    pub fn set_stuck_orders(&self, count: usize) {
        self.inner
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .stuck_orders = count;
    }

    pub fn set_regimes(&self, regimes: BTreeMap<String, Regime>) {
        self.inner
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .regimes = regimes;
    }

    pub fn set_feed_latency_ms(&self, latency_ms: Option<u64>) {
        self.inner
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .feed_latency_ms = latency_ms;
    }

    pub fn set_telemetry(&self, snapshot: TelemetrySnapshot) {
        self.inner
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .telemetry = Some(snapshot);
    }

    pub fn set_live_candle_rest(&self, enabled: bool) {
        *self
            .live_candle_rest
            .write()
            .unwrap_or_else(|e| e.into_inner()) = enabled;
    }

    #[must_use]
    pub fn render_telemetry_body(&self) -> String {
        let s = self.snapshot();
        match s.telemetry {
            Some(ref t) => serde_json::to_string(t).unwrap_or_else(|_| "{}".to_owned()),
            None => serde_json::json!({
                "venue": "",
                "symbols": [],
                "updated_at_utc": "",
                "markets": [],
                "active_strategies": [],
                "strategy_library": [],
                "agent_brain": null
            })
            .to_string(),
        }
    }

    #[must_use]
    pub fn snapshot(&self) -> HealthSnapshot {
        self.inner.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Render the `/health` JSON body; paper mode is always reported.
    #[must_use]
    pub fn render_body(&self) -> String {
        let s = self.snapshot();
        let mut body = if s.kill_switch_engaged {
            serde_json::json!({
                "status": "halt",
                "mode": "paper",
                "reason": s.kill_switch_reason,
                "kill_switch_engaged": true,
                "stuck_orders": s.stuck_orders,
            })
        } else {
            let stale_reason = match s.feed_status {
                Some(FeedStatus::Stale) => Some("feed stale"),
                Some(FeedStatus::Disconnected) => Some("feed disconnected"),
                Some(FeedStatus::Reconnecting) => Some("feed reconnecting"),
                _ => None,
            };
            if let Some(reason) = stale_reason {
                serde_json::json!({
                    "status": "stale",
                    "mode": "paper",
                    "reason": reason,
                    "kill_switch_engaged": false,
                    "stuck_orders": s.stuck_orders,
                })
            } else if s.stuck_orders > 0 {
                serde_json::json!({
                    "status": "stuck",
                    "mode": "paper",
                    "reason": format!("{} open order(s) stuck", s.stuck_orders),
                    "kill_switch_engaged": false,
                    "stuck_orders": s.stuck_orders,
                })
            } else {
                serde_json::json!({"status": "ok", "mode": "paper"})
            }
        };
        if let Some(id) = s.session_id {
            body["decision_intervals"] = serde_json::json!(s.decision_intervals);
            body["session_id"] = serde_json::json!(id);
            body["kill_switch_engaged"] = serde_json::json!(s.kill_switch_engaged);
            body["journal_fault"] = serde_json::json!(s.journal_fault);
            body["feed_stale"] =
                serde_json::json!(s.feed_status.map(|status| status != FeedStatus::Connected));
            if s.journal_fault && !s.kill_switch_engaged {
                body["status"] = serde_json::json!("stale");
                body["reason"] =
                    serde_json::json!("decision journal unavailable, entries suspended");
            }
        }
        body["open_positions"] = serde_json::json!(s.open_positions);
        body["regimes"] = serde_json::json!(s.regimes);
        body["feed_latency_ms"] = serde_json::json!(s.feed_latency_ms);
        if s.telemetry.is_some() {
            body["telemetry"] = serde_json::json!(true);
        }
        body.to_string()
    }
}

/// Bind and serve `/health` and `/metrics` on a loopback address only.
pub async fn serve_health_endpoint(
    cfg: ObservabilityConfig,
    shutdown_rx: watch::Receiver<bool>,
) -> Result<SocketAddr, String> {
    serve_health_endpoint_with_state(cfg, shutdown_rx, HealthState::new()).await
}

/// Bind and serve `/health` on loopback with live daemon health state.
pub async fn serve_health_endpoint_with_state(
    cfg: ObservabilityConfig,
    mut shutdown_rx: watch::Receiver<bool>,
    health: HealthState,
) -> Result<SocketAddr, String> {
    cfg.validate()?;
    let listener = TcpListener::bind(cfg.health_bind)
        .await
        .map_err(|e| format!("health bind failed: {e}"))?;
    let local_addr = listener.local_addr().map_err(|e| e.to_string())?;

    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = shutdown_rx.changed() => {
                    if *shutdown_rx.borrow() {
                        return;
                    }
                }
                res = listener.accept() => {
                    if let Ok((mut stream, _)) = res {
                        let health = health.clone();
                        tokio::spawn(async move {
                            let mut buf = [0u8; 512];
                            let n = stream.read(&mut buf).await.unwrap_or(0);
                            let req = String::from_utf8_lossy(&buf[..n]);
                            let path = req
                                .lines()
                                .next()
                                .and_then(|line| line.split_whitespace().nth(1))
                                .unwrap_or("/");
                            let (status_line, body) = if path == "/telemetry"
                                || path.starts_with("/telemetry?")
                            {
                                ("200 OK", health.render_telemetry_body())
                            } else if path.starts_with("/candles") {
                                handle_candles_query(&health, path).await
                            } else {
                                ("200 OK", health.render_body())
                            };
                            let resp = format!(
                                "HTTP/1.1 {status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                                body.len(),
                                body
                            );
                            let _ = stream.write_all(resp.as_bytes()).await;
                        });
                    }
                }
            }
        }
    });

    Ok(local_addr)
}

/// POST a small JSON alert to the configured webhook. `None` is a no-op.
pub async fn send_alert(
    cfg: &ObservabilityConfig,
    alert_type: &str,
    message: &str,
) -> Result<bool, String> {
    let Some(url) = &cfg.alert_webhook_url else {
        return Ok(false);
    };
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .build()
        .map_err(|e| e.to_string())?;
    let resp = client
        .post(url)
        .json(&serde_json::json!({
            "type": alert_type,
            "text": message,
            "mode": "paper",
        }))
        .send()
        .await
        .map_err(|e| e.to_string())?;
    if !resp.status().is_success() {
        return Err(format!("alert webhook returned HTTP {}", resp.status()));
    }
    Ok(true)
}

/// Send an alert only if `alert_webhook_url` is explicitly configured.
pub async fn maybe_send_alert(cfg: &ObservabilityConfig, message: &str) -> Result<bool, String> {
    send_alert(cfg, "alert", message).await
}

fn parse_candle_interval_label(raw: &str) -> Option<CandleInterval> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "1m" | "m1" => Some(CandleInterval::M1),
        "5m" | "m5" => Some(CandleInterval::M5),
        "15m" | "m15" => Some(CandleInterval::M15),
        "1h" | "h1" => Some(CandleInterval::H1),
        "4h" | "h4" => Some(CandleInterval::H4),
        "1d" | "d1" => Some(CandleInterval::D1),
        _ => None,
    }
}

pub(crate) async fn handle_candles_query(
    health: &HealthState,
    path: &str,
) -> (&'static str, String) {
    let query = path.split_once('?').map_or("", |(_, q)| q);
    let mut symbol_raw: Option<String> = None;
    let mut interval_raw: Option<String> = None;
    for pair in query.split('&') {
        let Some((k, v)) = pair.split_once('=') else {
            continue;
        };
        let decoded = v.replace("%2F", "/").replace("%2f", "/");
        if k == "symbol" {
            symbol_raw = Some(decoded);
        } else if k == "interval" {
            interval_raw = Some(decoded);
        }
    }
    let Some(sym_str) = symbol_raw else {
        return (
            "400 Bad Request",
            r#"{"error":"missing symbol"}"#.to_owned(),
        );
    };
    let Ok(sym) = Symbol::parse(&sym_str) else {
        return (
            "400 Bad Request",
            r#"{"error":"invalid symbol"}"#.to_owned(),
        );
    };
    let iv_str = interval_raw.unwrap_or_else(|| "5m".to_owned());
    let Some(iv) = parse_candle_interval_label(&iv_str) else {
        return (
            "400 Bad Request",
            r#"{"error":"invalid interval"}"#.to_owned(),
        );
    };

    let telemetry = health.snapshot().telemetry;
    let Some(tel) = telemetry
        .as_ref()
        .filter(|t| t.symbols.iter().any(|s| s == sym.as_str()))
    else {
        return (
            "400 Bad Request",
            r#"{"error":"symbol unavailable"}"#.to_owned(),
        );
    };
    let cache_key = (
        format!("{}/{}", tel.venue, sym.as_str()),
        iv.seconds().to_string(),
    );
    {
        let cache = health.candle_cache.read().await;
        if let Some((fetched_at, candles)) = cache.get(&cache_key) {
            if fetched_at.elapsed() < Duration::from_secs(30) {
                let body = serde_json::to_string(&CandleQueryResponse {
                    symbol: sym.as_str().to_owned(),
                    interval: iv_str,
                    candles: candles.clone(),
                })
                .unwrap_or_else(|_| "{}".to_owned());
                return ("200 OK", body);
            }
        }
    }

    let use_rest = *health
        .live_candle_rest
        .read()
        .unwrap_or_else(|e| e.into_inner());
    let mut candles: Vec<TelemetryCandle> = Vec::new();
    if use_rest && tel.venue == "kraken" {
        if let Ok(http) = crate::transport::PublicHttpClient::new(5) {
            let kraken = crate::adapter::kraken::KrakenAdapter::default();
            if let Ok(bars) = kraken.fetch_ohlc_backfill(&http, &sym, iv, 120).await {
                candles = bars
                    .into_iter()
                    .map(|c| TelemetryCandle {
                        open_time_utc: c.open_time.to_rfc3339(),
                        open: decimal_text(c.open),
                        high: decimal_text(c.high),
                        low: decimal_text(c.low),
                        close: decimal_text(c.close),
                        volume: decimal_text(c.volume),
                    })
                    .collect();
            }
        }
    }
    if candles.is_empty() {
        if let Some(mkt) = tel.markets.iter().find(|m| m.symbol == sym.as_str()) {
            candles = match iv {
                CandleInterval::H1 => mkt.candles_h1.clone(),
                CandleInterval::M5 => mkt.candles_m5.clone(),
                _ => Vec::new(),
            };
        }
    } else {
        let mut cache = health.candle_cache.write().await;
        cache.insert(cache_key, (Instant::now(), candles.clone()));
    }

    let body = serde_json::to_string(&CandleQueryResponse {
        symbol: sym.as_str().to_owned(),
        interval: iv_str,
        candles,
    })
    .unwrap_or_else(|_| "{}".to_owned());
    ("200 OK", body)
}
