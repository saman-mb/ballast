//! Structured JSON observability, localhost-only health endpoint, and optional webhook.

use crate::domain::FeedStatus;
use crate::regime::Regime;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::{Arc, RwLock};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::watch;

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

/// Read-only loopback telemetry snapshot served on `GET /telemetry`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TelemetrySnapshot {
    pub venue: String,
    pub symbols: Vec<String>,
    pub updated_at_utc: String,
    pub markets: Vec<MarketTelemetry>,
}

/// Snapshot of daemon runtime state served by `/health`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HealthSnapshot {
    pub kill_switch_engaged: bool,
    pub kill_switch_reason: String,
    pub feed_status: Option<FeedStatus>,
    pub stuck_orders: usize,
    pub regimes: BTreeMap<String, Regime>,
    pub feed_latency_ms: Option<u64>,
    pub telemetry: Option<TelemetrySnapshot>,
}

/// Shared mutable health state updated by the daemon and read by `/health`.
#[derive(Debug, Clone, Default)]
pub struct HealthState {
    inner: Arc<RwLock<HealthSnapshot>>,
}

impl HealthState {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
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

    #[must_use]
    pub fn render_telemetry_body(&self) -> String {
        let s = self.snapshot();
        match s.telemetry {
            Some(ref t) => serde_json::to_string(t).unwrap_or_else(|_| "{}".to_owned()),
            None => serde_json::json!({
                "venue": "",
                "symbols": [],
                "updated_at_utc": "",
                "markets": []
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
                            let body = if path == "/telemetry" || path.starts_with("/telemetry?") {
                                health.render_telemetry_body()
                            } else {
                                health.render_body()
                            };
                            let resp = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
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
