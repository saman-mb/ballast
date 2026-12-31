//! Loopback-only health endpoint URL validation and HTTP JSON polling.

use crate::regime::RegimeState;
use serde::Deserialize;
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpStream};
use std::time::Duration;
use url::{Host, Url};

const CONNECT_TIMEOUT: Duration = Duration::from_millis(500);
const IO_TIMEOUT: Duration = Duration::from_millis(750);
const MAX_RESPONSE_BYTES: usize = 1024 * 1024;

/// A validated loopback HTTP endpoint for the engine `/health` JSON document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HealthUrl {
    raw: String,
    addr: SocketAddr,
    host_header: String,
    path: String,
}

impl HealthUrl {
    /// Parse and validate a health URL. Only plain HTTP to a loopback address is
    /// accepted; hostnames other than `localhost` are refused without DNS lookup.
    pub fn parse(raw: &str) -> Result<Self, String> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err("health URL is empty".to_owned());
        }
        let url = Url::parse(trimmed).map_err(|e| format!("invalid health URL: {e}"))?;
        if url.scheme() != "http" {
            return Err(format!(
                "unsupported health URL scheme {:?}; only http on loopback is allowed",
                url.scheme()
            ));
        }
        if !url.username().is_empty() || url.password().is_some() {
            return Err("health URL must not include credentials".to_owned());
        }
        let host = url
            .host()
            .ok_or_else(|| "health URL has no host".to_owned())?;
        let ip = match host {
            Host::Ipv4(v4) => IpAddr::V4(v4),
            Host::Ipv6(v6) => IpAddr::V6(v6),
            Host::Domain(domain) if domain.eq_ignore_ascii_case("localhost") => {
                IpAddr::V4(Ipv4Addr::LOCALHOST)
            }
            Host::Domain(domain) => {
                return Err(format!(
                    "refusing non-loopback health URL host {domain:?}; only loopback endpoints are allowed"
                ));
            }
        };
        if !ip.is_loopback() {
            return Err(format!(
                "refusing non-loopback health URL {trimmed}; only loopback endpoints are allowed"
            ));
        }
        let port = url.port().unwrap_or(80);
        let addr = SocketAddr::new(ip, port);
        let host_header = match addr {
            SocketAddr::V4(v4) => {
                if port == 80 {
                    v4.ip().to_string()
                } else {
                    format!("{}:{port}", v4.ip())
                }
            }
            SocketAddr::V6(v6) => {
                if port == 80 {
                    format!("[{}]", v6.ip())
                } else {
                    format!("[{}]:{port}", v6.ip())
                }
            }
        };
        let mut path = url.path().to_owned();
        if path.is_empty() {
            path.push('/');
        }
        if let Some(query) = url.query() {
            path.push('?');
            path.push_str(query);
        }
        Ok(Self {
            raw: trimmed.to_owned(),
            addr,
            host_header,
            path,
        })
    }

    #[must_use]
    pub fn raw(&self) -> &str {
        &self.raw
    }

    #[must_use]
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// Perform one HTTP GET against the configured loopback endpoint.
    pub fn fetch(&self) -> Result<HealthReport, String> {
        let body = self.get_path(&self.path)?;
        parse_health_json(&body)
    }

    /// Perform one HTTP GET against `/telemetry` on the same loopback address.
    pub fn fetch_telemetry(&self) -> Result<TelemetryReport, String> {
        let body = self.get_path("/telemetry")?;
        parse_telemetry_json(&body)
    }

    /// Perform one HTTP GET against `/candles?symbol=...&interval=...` on the same loopback address.
    pub fn fetch_candles(
        &self,
        symbol: &str,
        interval: &str,
    ) -> Result<Vec<TelemetryCandleView>, String> {
        let encoded_sym = symbol.replace('/', "%2F");
        let path = format!("/candles?symbol={encoded_sym}&interval={interval}");
        let body = self.get_path(&path)?;
        let parsed: CandleQueryView =
            serde_json::from_str(&body).map_err(|e| format!("invalid candle query JSON: {e}"))?;
        Ok(parsed.candles)
    }

    fn get_path(&self, path: &str) -> Result<String, String> {
        let mut stream = TcpStream::connect_timeout(&self.addr, CONNECT_TIMEOUT)
            .map_err(|e| format!("health endpoint {} unreachable: {e}", self.raw))?;
        stream
            .set_read_timeout(Some(IO_TIMEOUT))
            .map_err(|e| format!("health endpoint read timeout setup failed: {e}"))?;
        stream
            .set_write_timeout(Some(IO_TIMEOUT))
            .map_err(|e| format!("health endpoint write timeout setup failed: {e}"))?;
        let request = format!(
            "GET {} HTTP/1.1\r\nHost: {}\r\nAccept: application/json\r\nConnection: close\r\n\r\n",
            path, self.host_header
        );
        stream
            .write_all(request.as_bytes())
            .map_err(|e| format!("health endpoint request failed: {e}"))?;

        let mut bytes = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            match stream.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => {
                    if bytes.len().saturating_add(n) > MAX_RESPONSE_BYTES {
                        return Err("health endpoint response exceeds size limit".to_owned());
                    }
                    bytes.extend_from_slice(&chunk[..n]);
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(format!("health endpoint read failed: {e}")),
            }
        }
        extract_http_body(&bytes)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HealthStatus {
    Ok,
    Halt,
    Stale,
    Stuck,
}

impl HealthStatus {
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw {
            "ok" => Ok(Self::Ok),
            "halt" => Ok(Self::Halt),
            "stale" => Ok(Self::Stale),
            "stuck" => Ok(Self::Stuck),
            other => Err(format!("unknown health status {other:?}")),
        }
    }

    #[must_use]
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Halt => "halt",
            Self::Stale => "stale",
            Self::Stuck => "stuck",
        }
    }
}

/// Parsed health document served by the engine's localhost endpoint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HealthReport {
    pub status: HealthStatus,
    pub mode: String,
    pub reason: Option<String>,
    pub kill_switch_engaged: Option<bool>,
    pub stuck_orders: usize,
    /// Optional per-symbol regimes when the health document reports them.
    pub regimes: BTreeMap<String, RegimeState>,
    /// Optional adapter feed latency in milliseconds.
    pub feed_latency_ms: Option<u64>,
    /// Independent of journal faults on engines that report it.
    pub feed_stale: Option<bool>,
    /// True when `/telemetry` is served on the same loopback listener.
    pub telemetry: bool,
    pub decisions: DecisionCoverage,
}

/// Current poll only. Older engines report no decision evidence.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct DecisionCoverage {
    pub session_id: Option<String>,
    pub journal_fault: Option<bool>,
    pub decision_intervals: Vec<DecisionInterval>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct DecisionInterval {
    pub symbol: String,
    pub interval_seconds: u64,
    pub history_bars: u64,
    pub history_close_utc: Option<String>,
    pub evaluated_close_utc: Option<String>,
    pub state: String,
    pub regime: Option<String>,
    pub last_outcome: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct TelemetryCandleView {
    pub open_time_utc: String,
    pub open: String,
    pub high: String,
    pub low: String,
    pub close: String,
    pub volume: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct MarketTelemetryView {
    pub symbol: String,
    #[serde(default)]
    pub last: Option<String>,
    #[serde(default)]
    pub bid: Option<String>,
    #[serde(default)]
    pub ask: Option<String>,
    #[serde(default)]
    pub spread_bps: Option<String>,
    #[serde(default)]
    pub regime: Option<String>,
    #[serde(default)]
    pub adx: Option<String>,
    #[serde(default)]
    pub atr_bps: Option<String>,
    #[serde(default)]
    pub rsi: Option<String>,
    #[serde(default)]
    pub m5_bars: usize,
    #[serde(default)]
    pub h1_bars: usize,
    #[serde(default)]
    pub candles_m5: Vec<TelemetryCandleView>,
    #[serde(default)]
    pub candles_h1: Vec<TelemetryCandleView>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct ActiveStrategyView {
    pub account_id: String,
    pub strategy_id: String,
    pub name: String,
    #[serde(default)]
    pub timeframe: String,
    #[serde(default)]
    pub regime_requirement: String,
    #[serde(default)]
    pub tagline: String,
    #[serde(default)]
    pub parameters: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct StrategySpecView {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub tagline: String,
    #[serde(default)]
    pub timeframe: String,
    #[serde(default)]
    pub regime_requirement: String,
    #[serde(default)]
    pub order_style: String,
    #[serde(default)]
    pub how_it_works: String,
    #[serde(default)]
    pub entry_rules: String,
    #[serde(default)]
    pub exit_rules: String,
    #[serde(default)]
    pub warmup_bars: String,
    #[serde(default)]
    pub parameters_summary: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct NewsHeadlineView {
    #[serde(default)]
    pub published_utc: String,
    #[serde(default)]
    pub source: String,
    pub title: String,
    #[serde(default)]
    pub symbols: Vec<String>,
    #[serde(default)]
    pub sentiment: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct FearGreedView {
    pub value: u8,
    pub classification: String,
    #[serde(default)]
    pub updated_utc: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct AgentDecisionView {
    #[serde(default)]
    pub effective_sources: std::collections::BTreeMap<String, String>,
    #[serde(default)]
    pub timestamp_utc: String,
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub market_bias: String,
    #[serde(default)]
    pub summary: String,
    #[serde(default)]
    pub news_takeaway: String,
    #[serde(default)]
    pub regime_diagnosis: String,
    #[serde(default)]
    pub reasoning_steps: Vec<String>,
    #[serde(default)]
    pub recommended_slot_a: String,
    #[serde(default)]
    pub recommended_slot_b: String,
    #[serde(default)]
    pub action_taken: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct LocalModelView {
    pub mode: String,
    pub model: Option<String>,
    pub action: String,
    pub latency_ms: Option<u64>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct AgentBrainView {
    pub local_model: Option<LocalModelView>,
    #[serde(default)]
    pub auto_steer_enabled: bool,
    #[serde(default)]
    pub analyst_mode: String,
    #[serde(default)]
    pub updated_at_utc: String,
    #[serde(default)]
    pub fear_greed: Option<FearGreedView>,
    #[serde(default)]
    pub news_bias: String,
    #[serde(default)]
    pub headlines: Vec<NewsHeadlineView>,
    #[serde(default)]
    pub latest_decision: Option<AgentDecisionView>,
    #[serde(default)]
    pub recent_decisions: Vec<AgentDecisionView>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct CandleQueryView {
    pub symbol: String,
    pub interval: String,
    #[serde(default)]
    pub candles: Vec<TelemetryCandleView>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct TelemetryReport {
    pub venue: String,
    #[serde(default)]
    pub symbols: Vec<String>,
    #[serde(default)]
    pub updated_at_utc: String,
    #[serde(default)]
    pub markets: Vec<MarketTelemetryView>,
    #[serde(default)]
    pub active_strategies: Vec<ActiveStrategyView>,
    #[serde(default)]
    pub strategy_library: Vec<StrategySpecView>,
    #[serde(default)]
    pub agent_brain: Option<AgentBrainView>,
}

pub fn parse_telemetry_json(body: &str) -> Result<TelemetryReport, String> {
    serde_json::from_str(body).map_err(|e| format!("invalid telemetry JSON: {e}"))
}

#[derive(Debug, Deserialize)]
struct RawHealthPayload {
    status: String,
    mode: String,
    #[serde(default)]
    reason: Option<String>,
    #[serde(default)]
    kill_switch_engaged: Option<bool>,
    #[serde(default)]
    stuck_orders: Option<usize>,
    #[serde(default)]
    regimes: BTreeMap<String, String>,
    #[serde(default)]
    feed_latency_ms: Option<u64>,
    #[serde(default)]
    telemetry: bool,
    // A malformed optional field must not hide a halt from older clients.
    #[serde(default)]
    feed_stale: serde_json::Value,
    #[serde(default)]
    session_id: serde_json::Value,
    #[serde(default)]
    journal_fault: serde_json::Value,
    #[serde(default)]
    decision_intervals: serde_json::Value,
}

fn parse_decision_intervals(value: serde_json::Value) -> Option<Vec<DecisionInterval>> {
    let rows: Vec<DecisionInterval> = serde_json::from_value(value).ok()?;
    let mut seen = std::collections::BTreeSet::new();
    for row in &rows {
        if row.symbol.is_empty()
            || row.interval_seconds == 0
            || !seen.insert((&row.symbol, row.interval_seconds))
            || (row.state == "evaluated"
                && (row.history_bars == 0
                    || row.history_close_utc.is_none()
                    || row.evaluated_close_utc != row.history_close_utc))
        {
            return None;
        }
    }
    Some(rows)
}

/// Parse the `/health` JSON body and refuse anything other than paper mode.
pub fn parse_health_json(body: &str) -> Result<HealthReport, String> {
    let raw: RawHealthPayload =
        serde_json::from_str(body).map_err(|e| format!("invalid health JSON: {e}"))?;
    if !raw.mode.trim().eq_ignore_ascii_case("paper") {
        return Err(format!(
            "health endpoint reports unsupported mode {:?}; only paper mode is accepted",
            raw.mode
        ));
    }
    let status = HealthStatus::parse(raw.status.trim())?;
    let reason = raw
        .reason
        .map(|r| r.trim().to_owned())
        .filter(|r| !r.is_empty());
    let mut regimes = BTreeMap::new();
    for (symbol, raw_regime) in raw.regimes {
        let symbol = symbol.trim();
        if symbol.is_empty() {
            return Err("health document contains an empty regime symbol".to_owned());
        }
        let regime = RegimeState::parse(&raw_regime)
            .map_err(|e| format!("health regime for {symbol}: {e}"))?;
        regimes.insert(symbol.to_owned(), regime);
    }
    Ok(HealthReport {
        status,
        mode: "paper".to_owned(),
        reason,
        kill_switch_engaged: raw.kill_switch_engaged,
        stuck_orders: raw.stuck_orders.unwrap_or(0),
        regimes,
        feed_latency_ms: raw.feed_latency_ms,
        feed_stale: raw.feed_stale.as_bool(),
        telemetry: raw.telemetry,
        decisions: DecisionCoverage {
            session_id: raw.session_id.as_str().map(str::to_owned),
            journal_fault: raw.journal_fault.as_bool(),
            // Reject the whole denominator on incomplete evidence. An optional
            // interval must never suppress the health or kill-switch report.
            decision_intervals: parse_decision_intervals(raw.decision_intervals)
                .unwrap_or_default(),
        },
    })
}

fn extract_http_body(bytes: &[u8]) -> Result<String, String> {
    let (header_end, separator_len) = bytes
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map(|i| (i, 4))
        .or_else(|| bytes.windows(2).position(|w| w == b"\n\n").map(|i| (i, 2)))
        .ok_or_else(|| "malformed HTTP response from health endpoint".to_owned())?;
    let head = std::str::from_utf8(&bytes[..header_end])
        .map_err(|_| "health response headers are not UTF-8".to_owned())?;
    let mut lines = head.split(['\r', '\n']).filter(|l| !l.is_empty());
    let status_line = lines
        .next()
        .ok_or_else(|| "missing HTTP status line from health endpoint".to_owned())?;
    let status_code = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse::<u16>().ok())
        .ok_or_else(|| format!("invalid HTTP status line from health endpoint: {status_line}"))?;
    if !(200..300).contains(&status_code) {
        return Err(format!("health endpoint returned HTTP {status_code}"));
    }
    let content_length = lines.find_map(|line| {
        let (name, value) = line.split_once(':')?;
        if name.trim().eq_ignore_ascii_case("content-length") {
            value.trim().parse::<usize>().ok()
        } else {
            None
        }
    });
    let mut body = &bytes[header_end + separator_len..];
    if let Some(length) = content_length {
        if body.len() < length {
            return Err("truncated HTTP body from health endpoint".to_owned());
        }
        body = &body[..length];
    }
    let text =
        std::str::from_utf8(body).map_err(|_| "health response body is not UTF-8".to_owned())?;
    Ok(text.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::thread;

    #[test]
    fn loopback_urls_are_accepted_and_non_loopback_urls_are_refused() {
        let v4 = HealthUrl::parse("http://127.0.0.1:9100/health").unwrap();
        assert_eq!(v4.addr(), "127.0.0.1:9100".parse().unwrap());
        let localhost = HealthUrl::parse("http://localhost:9100/health").unwrap();
        assert_eq!(localhost.addr(), "127.0.0.1:9100".parse().unwrap());
        let v6 = HealthUrl::parse("http://[::1]:9100/health").unwrap();
        assert_eq!(v6.addr(), "[::1]:9100".parse().unwrap());

        for bad in [
            "http://0.0.0.0:9100/health",
            "http://10.0.0.30:9100/health",
            "http://192.168.1.20:9100/health",
            "http://example.com:9100/health",
            "http://127.0.0.1.example.com/health",
            "https://127.0.0.1:9100/health",
            "http://user:pass@127.0.0.1:9100/health",
            "not a url",
            "",
        ] {
            assert!(
                HealthUrl::parse(bad).is_err(),
                "expected refusal for {bad:?}"
            );
        }
    }

    #[test]
    fn parses_ok_halt_stale_stuck_health_documents_and_refuses_live() {
        let ok = parse_health_json(r#"{"status":"ok","mode":"paper"}"#).unwrap();
        assert_eq!(ok.status, HealthStatus::Ok);
        assert_eq!(ok.mode, "paper");
        assert_eq!(ok.stuck_orders, 0);

        let halt = parse_health_json(
            r#"{"status":"halt","mode":"paper","reason":"drawdown halt","kill_switch_engaged":true,"stuck_orders":0}"#,
        )
        .unwrap();
        assert_eq!(halt.status, HealthStatus::Halt);
        assert_eq!(halt.kill_switch_engaged, Some(true));
        assert_eq!(halt.reason.as_deref(), Some("drawdown halt"));

        let stale = parse_health_json(
            r#"{"status":"stale","mode":"paper","reason":"feed stale","kill_switch_engaged":false,"stuck_orders":0}"#,
        )
        .unwrap();
        assert_eq!(stale.status, HealthStatus::Stale);
        assert_eq!(stale.reason.as_deref(), Some("feed stale"));

        let stuck = parse_health_json(
            r#"{"status":"stuck","mode":"paper","reason":"2 open order(s) stuck","kill_switch_engaged":false,"stuck_orders":2}"#,
        )
        .unwrap();
        assert_eq!(stuck.status, HealthStatus::Stuck);
        assert_eq!(stuck.stuck_orders, 2);

        assert!(parse_health_json(r#"{"status":"ok","mode":"live"}"#).is_err());
        assert!(parse_health_json(r#"{"status":"unknown","mode":"paper"}"#).is_err());
        assert!(parse_health_json("not json").is_err());
    }

    #[test]
    fn parses_optional_regimes_and_feed_latency_while_missing_fields_default() {
        use crate::regime::RegimeState;

        let minimal = parse_health_json(r#"{"status":"ok","mode":"paper"}"#).unwrap();
        assert!(minimal.regimes.is_empty());
        assert_eq!(minimal.feed_latency_ms, None);

        let rich = parse_health_json(
            r#"{
                "status":"ok","mode":"paper","feed_latency_ms":42,
                "regimes":{"BTC/GBP":"trend","ETH/GBP":"range","SOL/GBP":"illiquid"}
            }"#,
        )
        .unwrap();
        assert_eq!(rich.feed_latency_ms, Some(42));
        assert_eq!(rich.regimes["BTC/GBP"], RegimeState::Trend);
        assert_eq!(rich.regimes["ETH/GBP"], RegimeState::Range);
        assert_eq!(rich.regimes["SOL/GBP"], RegimeState::Illiquid);

        assert!(parse_health_json(
            r#"{"status":"ok","mode":"paper","regimes":{"BTC/GBP":"moon"}}"#
        )
        .is_err());
        assert!(
            parse_health_json(r#"{"status":"ok","mode":"paper","regimes":{" ":"trend"}}"#).is_err()
        );
    }

    #[test]
    fn fetch_reads_one_loopback_response() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 1024];
            let _ = stream.read(&mut buf);
            let body = r#"{"status":"stale","mode":"paper","reason":"feed stale"}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            stream.write_all(resp.as_bytes()).unwrap();
        });
        let url = HealthUrl::parse(&format!("http://{addr}/health")).unwrap();
        let report = url.fetch().unwrap();
        server.join().unwrap();
        assert_eq!(report.status, HealthStatus::Stale);
        assert_eq!(report.reason.as_deref(), Some("feed stale"));
    }

    #[test]
    fn fetch_reports_rejected_http_status_and_unreachable_port() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 1024];
            let _ = stream.read(&mut buf);
            let _ =
                stream.write_all(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\n\r\n");
        });
        let url = HealthUrl::parse(&format!("http://{addr}/health")).unwrap();
        let err = url.fetch().unwrap_err();
        server.join().unwrap();
        assert!(err.contains("503"), "{err}");

        // Ephemeral port bound and dropped: connect is refused quickly.
        let closed_addr = {
            let l = TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap()
        };
        let closed = HealthUrl::parse(&format!("http://{closed_addr}/health")).unwrap();
        assert!(closed.fetch().is_err());
    }
}
