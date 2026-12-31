//! Resilient shared public market-data transport layer.
//!
//! Provides jittered exponential backoff, token-bucket rate limiting with
//! HTTP 429 `Retry-After` support, heartbeat/staleness watchdog, and a
//! public-only WebSocket reconnect + book-resync loop.
//!
//! Security invariant: this module accepts public URLs only. It has no API-key,
//! secret, or signing hook.

use crate::adapter::{AdapterError, MarketDataAdapter, MarketIntegrity};
use crate::domain::{FeedStatus, MarketEvent};
use futures_util::{SinkExt, StreamExt};
use reqwest::header::RETRY_AFTER;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, Mutex};
use tokio::time::{sleep, Instant};
use tokio_tungstenite::{connect_async, tungstenite::Message};

/// Jittered exponential backoff policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BackoffPolicy {
    pub base: Duration,
    pub max: Duration,
    pub max_jitter_ms: u64,
}

impl Default for BackoffPolicy {
    fn default() -> Self {
        Self {
            base: Duration::from_millis(200),
            max: Duration::from_secs(30),
            max_jitter_ms: 100,
        }
    }
}

impl BackoffPolicy {
    #[must_use]
    pub fn delay_for_attempt(&self, attempt: u32, jitter_seed: u64) -> Duration {
        let shift = attempt.min(16);
        let mult = 1u64.checked_shl(shift).unwrap_or(u64::MAX);
        let raw_ms = self.base.as_millis().min(u128::from(u64::MAX)) as u64;
        let exp_ms = raw_ms.saturating_mul(mult);
        let max_ms = self.max.as_millis().min(u128::from(u64::MAX)) as u64;
        let capped = exp_ms.min(max_ms);
        let jitter = if self.max_jitter_ms == 0 {
            0
        } else {
            jitter_seed % (self.max_jitter_ms + 1)
        };
        Duration::from_millis(capped.saturating_add(jitter))
    }
}

/// Token-bucket rate limiter with `Retry-After` backpressure.
#[derive(Debug)]
pub struct TokenBucketRateLimiter {
    max_per_sec: u32,
    state: Mutex<LimiterState>,
}

#[derive(Debug)]
struct LimiterState {
    tokens: f64,
    last_refill: Instant,
    blocked_until: Option<Instant>,
}

impl TokenBucketRateLimiter {
    #[must_use]
    pub fn new(max_per_sec: u32) -> Self {
        let cap = max_per_sec.max(1);
        Self {
            max_per_sec: cap,
            state: Mutex::new(LimiterState {
                tokens: f64::from(cap),
                last_refill: Instant::now(),
                blocked_until: None,
            }),
        }
    }

    /// Block future acquires for at least `duration` (e.g. from HTTP 429 `Retry-After`).
    pub async fn apply_retry_after(&self, duration: Duration) {
        let mut st = self.state.lock().await;
        let until = Instant::now() + duration;
        st.blocked_until = Some(match st.blocked_until {
            Some(prev) if prev > until => prev,
            _ => until,
        });
        st.tokens = 0.0;
    }

    /// Acquire one token, waiting if the bucket is empty or a `Retry-After` is active.
    pub async fn acquire(&self) {
        loop {
            let wait_for = {
                let mut st = self.state.lock().await;
                let now = Instant::now();
                if let Some(until) = st.blocked_until {
                    if now < until {
                        until.duration_since(now)
                    } else {
                        st.blocked_until = None;
                        self.refill_and_take(&mut st, now)
                    }
                } else {
                    self.refill_and_take(&mut st, now)
                }
            };

            if wait_for.is_zero() {
                return;
            }
            sleep(wait_for).await;
        }
    }

    fn refill_and_take(&self, st: &mut LimiterState, now: Instant) -> Duration {
        let elapsed = now.duration_since(st.last_refill).as_secs_f64();
        let rate = f64::from(self.max_per_sec);
        st.tokens = (st.tokens + elapsed * rate).min(rate);
        st.last_refill = now;
        if st.tokens >= 1.0 {
            st.tokens -= 1.0;
            Duration::ZERO
        } else {
            let deficit = 1.0 - st.tokens;
            Duration::from_secs_f64((deficit / rate).max(0.005))
        }
    }
}

/// Tracks inbound feed activity and flags staleness.
#[derive(Debug, Clone)]
pub struct HeartbeatWatchdog {
    pub ping_interval: Duration,
    pub stale_timeout: Duration,
    last_inbound: Instant,
}

impl HeartbeatWatchdog {
    #[must_use]
    pub fn new(ping_interval: Duration, stale_timeout: Duration) -> Self {
        Self {
            ping_interval,
            stale_timeout,
            last_inbound: Instant::now(),
        }
    }

    pub fn record_inbound(&mut self) {
        self.last_inbound = Instant::now();
    }

    #[must_use]
    pub fn is_stale(&self) -> bool {
        self.last_inbound.elapsed() >= self.stale_timeout
    }
}

/// Public-only HTTP GET client with rate limiting and 429 `Retry-After` handling.
#[derive(Clone)]
pub struct PublicHttpClient {
    client: reqwest::Client,
    limiter: Arc<TokenBucketRateLimiter>,
}

impl PublicHttpClient {
    pub fn new(max_per_sec: u32) -> Result<Self, AdapterError> {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(15))
            .build()
            .map_err(|e| AdapterError::Fatal(format!("http client init failed: {e}")))?;
        Ok(Self {
            client,
            limiter: Arc::new(TokenBucketRateLimiter::new(max_per_sec)),
        })
    }

    pub async fn get_text(&self, url: &str) -> Result<String, AdapterError> {
        self.limiter.acquire().await;
        let resp = self
            .client
            .get(url)
            .send()
            .await
            .map_err(|e| AdapterError::Transient(format!("http get error: {e}")))?;

        let status = resp.status().as_u16();
        if status == 429 {
            let retry_after = resp
                .headers()
                .get(RETRY_AFTER)
                .and_then(|v| v.to_str().ok())
                .and_then(parse_retry_after);
            if let Some(delay) = retry_after {
                self.limiter.apply_retry_after(delay).await;
            }
            return Err(AdapterError::RateLimited {
                retry_after,
                detail: format!("HTTP 429 from {url}"),
            });
        }
        if status == 418 {
            return Err(AdapterError::RateLimited {
                retry_after: None,
                detail: format!("HTTP 418 from {url}"),
            });
        }
        if status == 451 {
            return Err(AdapterError::Unsupported(format!("HTTP 451 from {url}")));
        }
        if !resp.status().is_success() {
            return Err(AdapterError::Transient(format!("HTTP {status} from {url}")));
        }

        resp.text()
            .await
            .map_err(|e| AdapterError::Transient(format!("http body error: {e}")))
    }
}

fn parse_retry_after(raw: &str) -> Option<Duration> {
    let trimmed = raw.trim();
    if let Ok(secs) = trimmed.parse::<u64>() {
        return Some(Duration::from_secs(secs));
    }
    if let Ok(dt) = chrono::DateTime::parse_from_rfc2822(trimmed) {
        let diff = dt.with_timezone(&chrono::Utc) - chrono::Utc::now();
        if let Ok(std_dur) = diff.to_std() {
            return Some(std_dur);
        }
    }
    None
}

/// Future returned by a [`BookResync`] hook.
pub type BookResyncFuture = Pin<Box<dyn Future<Output = Result<Vec<MarketEvent>, String>> + Send>>;
type BookResyncFn = Arc<dyn Fn() -> BookResyncFuture + Send + Sync>;

/// Hook that re-fetches order-book snapshots (e.g. REST `/api/v3/depth`)
/// after subscribing to each new socket when `require_book_resync` is set.
#[derive(Clone)]
pub struct BookResync {
    hook: BookResyncFn,
}

impl std::fmt::Debug for BookResync {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("BookResync")
    }
}

impl BookResync {
    pub fn new<F, Fut>(hook: F) -> Self
    where
        F: Fn() -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Vec<MarketEvent>, String>> + Send + 'static,
    {
        Self {
            hook: Arc::new(move || Box::pin(hook())),
        }
    }

    /// Fetch fresh snapshot events for the upcoming connection.
    pub async fn fetch(&self) -> Result<Vec<MarketEvent>, String> {
        (self.hook)().await
    }
}

/// Configuration for [`PublicWsTransport`]. No credential or signing fields.
#[derive(Debug, Clone)]
pub struct WsTransportConfig {
    pub url: String,
    pub subscribe_frames: Vec<String>,
    pub ping_frame: Option<String>,
    pub backoff: BackoffPolicy,
    pub ping_interval: Duration,
    pub stale_timeout: Duration,
    pub require_book_resync: bool,
    pub book_resync: Option<BookResync>,
    pub max_session_duration: Option<Duration>,
}

/// Stamp a market frame before parsing or waiting for space in the runtime queue.
/// The existing transport entry point also serves consumers without timestamps.
pub(crate) enum EventSink {
    Plain(mpsc::Sender<MarketEvent>),
    Timed(mpsc::Sender<(chrono::DateTime<chrono::Utc>, MarketEvent)>),
}

impl EventSink {
    async fn send_at(
        &self,
        event: MarketEvent,
        received: chrono::DateTime<chrono::Utc>,
    ) -> Result<(), ()> {
        match self {
            Self::Plain(tx) => tx.send(event).await.map_err(|_| ()),
            Self::Timed(tx) => tx.send((received, event)).await.map_err(|_| ()),
        }
    }
    async fn send(&self, event: MarketEvent) -> Result<(), ()> {
        self.send_at(event, chrono::Utc::now()).await
    }
}

async fn send_status(events_tx: &EventSink, status: FeedStatus, detail: String) {
    let _ = events_tx
        .send(MarketEvent::Status {
            timestamp: chrono::Utc::now(),
            status,
            detail,
        })
        .await;
}

/// Drives a public WebSocket connection with automatic reconnect, resubscribe,
/// staleness detection, malformed-frame isolation, and book-resync gating.
pub async fn run_public_ws_loop(
    config: WsTransportConfig,
    adapter: Arc<dyn MarketDataAdapter>,
    events_tx: mpsc::Sender<MarketEvent>,
    shutdown_rx: tokio::sync::watch::Receiver<bool>,
) {
    run_ws(config, adapter, EventSink::Plain(events_tx), shutdown_rx).await
}

pub(crate) async fn run_ws(
    config: WsTransportConfig,
    adapter: Arc<dyn MarketDataAdapter>,
    events_tx: EventSink,
    mut shutdown_rx: tokio::sync::watch::Receiver<bool>,
) {
    let mut attempt: u32 = 0;

    loop {
        if *shutdown_rx.borrow() {
            return;
        }

        adapter.reset_session();
        match connect_async(&config.url).await {
            Ok((ws_stream, _)) => {
                let (mut write, mut read) = ws_stream.split();
                let mut session_connected = false;
                let mut sub_ok = true;
                for frame in &config.subscribe_frames {
                    if write
                        .send(Message::Text(frame.clone().into()))
                        .await
                        .is_err()
                    {
                        sub_ok = false;
                        break;
                    }
                }

                if sub_ok {
                    // Subscribe first. The socket buffers deltas during the bounded
                    // REST read. The adapter discards updates covered by its snapshot
                    // and requires the first newer range to bridge its lastUpdateId.
                    let mut preloaded_snapshots: Vec<MarketEvent> = Vec::new();
                    if config.require_book_resync {
                        if let Some(resync) = &config.book_resync {
                            let fetched = tokio::select! {
                                r = resync.fetch() => Some(r),
                                _ = shutdown_rx.changed() => {
                                    if *shutdown_rx.borrow() {
                                        return;
                                    }
                                    None
                                }
                            };
                            let Some(fetched) = fetched else { continue };
                            match fetched {
                                Ok(events) => preloaded_snapshots = events,
                                Err(err) => {
                                    tracing::warn!(error = %err, "book resync failed; resubscribing after backoff");
                                    send_status(
                                        &events_tx,
                                        FeedStatus::Reconnecting,
                                        format!("book resync failed: {err}"),
                                    )
                                    .await;
                                    let delay = config.backoff.delay_for_attempt(
                                        attempt,
                                        u64::from(attempt).wrapping_mul(17),
                                    );
                                    attempt = attempt.saturating_add(1);
                                    tokio::select! {
                                        _ = sleep(delay) => {}
                                        _ = shutdown_rx.changed() => {
                                            if *shutdown_rx.borrow() {
                                                return;
                                            }
                                        }
                                    }
                                    continue;
                                }
                            }
                        }
                    }

                    let mut watchdog =
                        HeartbeatWatchdog::new(config.ping_interval, config.stale_timeout);
                    let mut feed = MarketIntegrity::default();
                    for ev in preloaded_snapshots.drain(..) {
                        if let Err(err) = feed.observe(&ev) {
                            tracing::warn!(error = %err, "invalid seeded snapshot");
                            continue;
                        }
                        if events_tx.send(ev).await.is_err() {
                            return;
                        }
                    }
                    let mut ping_tick = tokio::time::interval(config.ping_interval);
                    ping_tick.tick().await;
                    let mut stale_tick = tokio::time::interval(Duration::from_millis(50));
                    stale_tick.tick().await;

                    let session_start = Instant::now();
                    'session: loop {
                        if let Some(max_dur) = config.max_session_duration {
                            if session_start.elapsed() >= max_dur {
                                let _ = write.close().await;
                                break;
                            }
                        }
                        tokio::select! {
                            _ = shutdown_rx.changed() => {
                                if *shutdown_rx.borrow() {
                                    let _ = write.close().await;
                                    return;
                                }
                            }
                            _ = ping_tick.tick() => {
                                if let Some(ping) = &config.ping_frame {
                                    if write.send(Message::Text(ping.clone().into())).await.is_err() {
                                        break;
                                    }
                                } else if write.send(Message::Ping(Vec::new().into())).await.is_err() {
                                    break;
                                }
                            }
                            _ = stale_tick.tick() => {
                                if watchdog.is_stale() {
                                    let _ = events_tx.send(MarketEvent::Status {
                                        timestamp: chrono::Utc::now(),
                                        status: FeedStatus::Stale,
                                        detail: "feed silence exceeded stale_timeout".to_owned(),
                                    }).await;
                                    break;
                                }
                            }
                            msg = read.next() => {
                                match msg {
                                    Some(Ok(Message::Text(text))) => {
                                        let received = chrono::Utc::now();
                                        match adapter.parse_ws_message_at(&text, received) {
                                            Ok(events) => {
                                                for ev in events {
                                                    if let MarketEvent::BookDelta { symbol, .. } = &ev {
                                                        if config.require_book_resync && !feed.has_book(symbol) {
                                                            continue;
                                                        }
                                                    }
                                                    let market_data = match feed.observe(&ev) {
                                                        Err(AdapterError::Desync(reason)) if !matches!(ev, MarketEvent::Candle { .. }) => {
                                                            send_status(&events_tx, FeedStatus::Reconnecting, reason).await;
                                                            break 'session;
                                                        }
                                                        // Pass gap candles through so consumers can reset their warmup.
                                                        Err(AdapterError::Desync(_)) => false,
                                                        Err(_) => continue,
                                                        Ok(()) => match &ev {
                                                            MarketEvent::Tick { .. } | MarketEvent::Trade { .. } => true,
                                                            MarketEvent::BookSnapshot { symbol, .. } | MarketEvent::BookDelta { symbol, .. } =>
                                                                feed.best_quote(symbol).is_some(),
                                                            _ => false,
                                                        },
                                                    };
                                                    if market_data {
                                                        watchdog.record_inbound();
                                                        if !session_connected {
                                                            send_status(&events_tx, FeedStatus::Connected, format!("market data from {}", config.url)).await;
                                                            session_connected = true;
                                                            attempt = 0;
                                                        }
                                                    }
                                                    if events_tx.send_at(ev,received).await.is_err() {
                                                        return;
                                                    }
                                                }
                                            }
                                            Err(AdapterError::Desync(reason)) => {
                                                tracing::warn!(%reason,"market feed out of sequence, resubscribing");
                                                let _ = events_tx.send(MarketEvent::Status {
                                                    timestamp: chrono::Utc::now(),
                                                    status: FeedStatus::Reconnecting,
                                                    detail: format!("desync: {reason}"),
                                                }).await;
                                                break;
                                            }
                                            Err(AdapterError::Reconnect(reason)) => {
                                                let _ = events_tx.send(MarketEvent::Status {
                                                    timestamp: chrono::Utc::now(),
                                                    status: FeedStatus::Reconnecting,
                                                    detail: format!("reconnect: {reason}"),
                                                }).await;
                                                break;
                                            }
                                            Err(AdapterError::Transient(reason)) => {
                                                tracing::warn!(error = %reason, "ignoring malformed/transient ws frame");
                                            }
                                            Err(AdapterError::Fatal(reason)) => {
                                                tracing::error!(error = %reason, "fatal adapter error");
                                                return;
                                            }
                                            Err(other) => {
                                                tracing::warn!(error = %other, "adapter error");
                                            }
                                        }
                                    }
                                    Some(Ok(Message::Ping(payload))) => {
                                        if write.send(Message::Pong(payload)).await.is_err() {
                                            break;
                                        }
                                    }
                                    Some(Ok(Message::Close(_))) | None | Some(Err(_)) => {
                                        break;
                                    }
                                    Some(Ok(_)) => {}
                                }
                            }
                        }
                    }
                }
            }
            Err(err) => {
                tracing::warn!(error = %err, url = %config.url, "ws connect failed");
            }
        }

        send_status(
            &events_tx,
            FeedStatus::Disconnected,
            format!("feed disconnected; reconnecting attempt={attempt}"),
        )
        .await;
        let _ = events_tx
            .send(MarketEvent::Status {
                timestamp: chrono::Utc::now(),
                status: FeedStatus::Reconnecting,
                detail: format!("reconnecting attempt={attempt}"),
            })
            .await;

        let delay = config
            .backoff
            .delay_for_attempt(attempt, u64::from(attempt).wrapping_mul(31));
        attempt = attempt.saturating_add(1);

        tokio::select! {
            _ = sleep(delay) => {}
            _ = shutdown_rx.changed() => {
                if *shutdown_rx.borrow() {
                    return;
                }
            }
        }
    }
}
