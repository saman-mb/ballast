//! Binance public market-data adapter (data & paper venue only).
//!
//! Uses `https://data-api.binance.vision` and `wss://data-stream.binance.vision`
//! exclusively. No GBP pairs, no private endpoints, and no order routing.

use crate::adapter::{AdapterError, Capabilities, MarketDataAdapter, QuotePolicy};
use crate::domain::{BookLevel, CandleInterval, InstrumentMeta, MarketEvent, Symbol};
use crate::signal::Venue;
use chrono::{DateTime, TimeZone, Utc};
use rust_decimal::Decimal;
use serde::Deserialize;
use std::collections::HashMap;
use std::str::FromStr;
use std::sync::Mutex;
use std::time::Duration;

pub const BINANCE_WS_URL: &str = "wss://data-stream.binance.vision/stream";
pub const BINANCE_REST_BASE: &str = "https://data-api.binance.vision/api/v3";
pub const BINANCE_PING_INTERVAL_SECS: u64 = 20;
pub const BINANCE_MAX_SESSION_HOURS: u64 = 24;
pub const BINANCE_MAX_OUTBOUND_MSGS_PER_SEC: u32 = 5;

#[derive(Debug, Default)]
pub struct BinanceAdapter {
    pub last_update_id: Option<u64>,
    // Raw update ranges can span several IDs. Emit one sequence per accepted frame.
    symbol_update_ids: Mutex<HashMap<String, (u64, u64)>>,
}

impl Clone for BinanceAdapter {
    fn clone(&self) -> Self {
        Self {
            last_update_id: self.last_update_id,
            symbol_update_ids: Mutex::new(HashMap::new()),
        }
    }
}

impl BinanceAdapter {
    #[must_use]
    pub fn new() -> Self {
        Self {
            last_update_id: None,
            symbol_update_ids: Mutex::new(HashMap::new()),
        }
    }

    /// Seed per-symbol L2 book snapshot `lastUpdateId` from REST `/api/v3/depth`.
    pub fn apply_depth_snapshot(
        &self,
        symbol: &Symbol,
        last_update_id: u64,
        bids: Vec<BookLevel>,
        asks: Vec<BookLevel>,
    ) -> MarketEvent {
        self.symbol_update_ids
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(symbol.as_str().to_owned(), (last_update_id, last_update_id));
        MarketEvent::BookSnapshot {
            symbol: symbol.clone(),
            timestamp: Utc::now(),
            bids,
            asks,
            sequence: last_update_id,
        }
    }

    /// Build REST `/api/v3/depth` URL for a symbol.
    pub fn depth_snapshot_url(
        &self,
        rest_base: &str,
        symbol: &Symbol,
        limit: usize,
    ) -> Result<String, AdapterError> {
        let nat = self.to_native_symbol(symbol)?.to_ascii_uppercase();
        let base = rest_base.trim_end_matches('/');
        Ok(format!("{base}/depth?symbol={nat}&limit={limit}"))
    }

    /// Parse Binance REST `/api/v3/depth` JSON and seed per-symbol `lastUpdateId`.
    pub fn parse_depth_snapshot_json(
        &self,
        symbol: &Symbol,
        raw_json: &str,
    ) -> Result<MarketEvent, AdapterError> {
        let v: serde_json::Value = serde_json::from_str(raw_json)
            .map_err(|e| AdapterError::Transient(format!("invalid binance depth json: {e}")))?;
        let last_update_id = v["lastUpdateId"].as_u64().ok_or_else(|| {
            AdapterError::Transient("missing lastUpdateId in binance depth".to_owned())
        })?;
        let bids = parse_binance_levels(v["bids"].as_array())?;
        let asks = parse_binance_levels(v["asks"].as_array())?;
        Ok(self.apply_depth_snapshot(symbol, last_update_id, bids, asks))
    }

    /// Fetch and apply REST `/api/v3/depth` snapshots for all configured symbols.
    pub async fn seed_depth_snapshots(
        &self,
        rest_base: &str,
        http: &crate::transport::PublicHttpClient,
        symbols: &[Symbol],
        limit: usize,
    ) -> Result<Vec<MarketEvent>, AdapterError> {
        let mut events = Vec::with_capacity(symbols.len());
        for sym in symbols {
            let url = self.depth_snapshot_url(rest_base, sym, limit)?;
            // WebSocket deltas can arrive during the REST response. Its local
            // completion time is later than their venue timestamps. Use the
            // request start as a conservative bound on snapshot freshness.
            let requested = Utc::now();
            let body = http.get_text(&url).await?;
            let mut snapshot = self.parse_depth_snapshot_json(sym, &body)?;
            if let MarketEvent::BookSnapshot { timestamp, .. } = &mut snapshot {
                *timestamp = requested;
            }
            events.push(snapshot);
        }
        Ok(events)
    }

    /// Map HTTP status codes (451, 418, 429) to [`AdapterError`].
    #[must_use]
    pub fn map_http_status(status: u16, retry_after_secs: Option<u64>) -> AdapterError {
        match status {
            451 => AdapterError::Unsupported("HTTP 451: unavailable for legal reasons".to_owned()),
            418 => AdapterError::RateLimited {
                retry_after: retry_after_secs.map(Duration::from_secs),
                detail: "HTTP 418: IP auto-banned".to_owned(),
            },
            429 => AdapterError::RateLimited {
                retry_after: retry_after_secs.map(Duration::from_secs),
                detail: "HTTP 429: rate limit exceeded".to_owned(),
            },
            other => AdapterError::Transient(format!("HTTP {other}")),
        }
    }

    /// Sync L2 book update-id sequence against REST snapshot `lastUpdateId`.
    /// Never rewinds `last_update_id` on stale/duplicate events.
    pub fn check_depth_sequence(&mut self, first_u: u64, final_u: u64) -> Result<(), AdapterError> {
        if let Some(prev) = self.last_update_id {
            if final_u <= prev {
                return Ok(());
            }
            if first_u > prev + 1 {
                return Err(AdapterError::Desync(format!(
                    "binance depth gap: prev={prev} first_u={first_u}"
                )));
            }
        }
        self.last_update_id = Some(final_u);
        Ok(())
    }
}

fn parse_ms(ms: i64) -> Result<DateTime<Utc>, AdapterError> {
    Utc.timestamp_millis_opt(ms)
        .single()
        .ok_or_else(|| AdapterError::Transient(format!("invalid binance ms timestamp: {ms}")))
}

fn parse_dec(raw: &str) -> Result<Decimal, AdapterError> {
    Decimal::from_str(raw)
        .map_err(|e| AdapterError::Transient(format!("invalid binance decimal {raw}: {e}")))
}

#[derive(Debug, Deserialize)]
struct BinanceCombined {
    stream: Option<String>,
    data: Option<serde_json::Value>,
    event: Option<String>,
}

impl MarketDataAdapter for BinanceAdapter {
    fn name(&self) -> &'static str {
        "binance"
    }

    fn venue(&self) -> Venue {
        Venue::Binance
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            has_gbp_pairs: false,
            quote_policy: QuotePolicy::UsdtOnly,
            supports_l2_checksum: false,
            supports_rest_backfill: true,
            max_candles_per_request: 1000,
            max_outbound_msgs_per_sec: BINANCE_MAX_OUTBOUND_MSGS_PER_SEC,
        }
    }

    fn ws_url(&self) -> &'static str {
        BINANCE_WS_URL
    }

    fn to_native_symbol(&self, symbol: &Symbol) -> Result<String, AdapterError> {
        if symbol.quote() != "USDT" {
            return Err(AdapterError::Unsupported(format!(
                "binance UsdtOnly policy rejects {symbol}"
            )));
        }
        Ok(format!("{}{}", symbol.base(), symbol.quote()).to_lowercase())
    }

    fn from_native_symbol(&self, native: &str) -> Result<Symbol, AdapterError> {
        let up = native.to_ascii_uppercase();
        if let Some(base) = up.strip_suffix("USDT") {
            return Symbol::parse(&format!("{base}/USDT"))
                .map_err(|_| AdapterError::Unsupported(format!("invalid symbol: {native}")));
        }
        Err(AdapterError::Unsupported(format!(
            "binance UsdtOnly policy rejects {native}"
        )))
    }

    fn subscribe_messages(
        &self,
        symbols: &[Symbol],
        intervals: &[CandleInterval],
    ) -> Result<Vec<String>, AdapterError> {
        let mut params = Vec::new();
        for s in symbols {
            let nat = self.to_native_symbol(s)?;
            params.push(format!("{nat}@trade"));
            params.push(format!("{nat}@depth@100ms"));
            for iv in intervals {
                let tag = match iv {
                    CandleInterval::M1 => "1m",
                    CandleInterval::M5 => "5m",
                    CandleInterval::M15 => "15m",
                    CandleInterval::H1 => "1h",
                    CandleInterval::H4 => "4h",
                    CandleInterval::D1 => "1d",
                };
                params.push(format!("{nat}@kline_{tag}"));
            }
        }
        Ok(vec![serde_json::json!({
            "method": "SUBSCRIBE",
            "params": params,
            "id": 1
        })
        .to_string()])
    }

    fn reset_session(&self) {
        self.symbol_update_ids
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }

    fn parse_ws_message(&self, raw: &str) -> Result<Vec<MarketEvent>, AdapterError> {
        let msg: BinanceCombined = serde_json::from_str(raw)
            .map_err(|e| AdapterError::Transient(format!("invalid binance json: {e}")))?;

        if msg.event.as_deref() == Some("serverShutdown") {
            return Err(AdapterError::Reconnect("binance serverShutdown".to_owned()));
        }

        let Some(data) = msg.data else {
            return Ok(Vec::new());
        };
        let ev_type = data["e"].as_str().unwrap_or_default();
        match ev_type {
            "trade" => {
                let sym = self.from_native_symbol(data["s"].as_str().unwrap_or_default())?;
                let ts = parse_ms(data["T"].as_i64().unwrap_or(0))?;
                Ok(vec![MarketEvent::Trade {
                    symbol: sym,
                    timestamp: ts,
                    price: parse_dec(data["p"].as_str().unwrap_or("0"))?,
                    quantity: parse_dec(data["q"].as_str().unwrap_or("0"))?,
                    is_buyer_maker: data["m"].as_bool().ok_or_else(|| {
                        AdapterError::Transient("missing Binance maker side".to_owned())
                    })?,
                }])
            }
            "kline" => {
                let k = &data["k"];
                let sym = self.from_native_symbol(k["s"].as_str().unwrap_or_default())?;
                let open_time = parse_ms(k["t"].as_i64().unwrap_or(0))?;
                let raw_end = parse_ms(k["T"].as_i64().unwrap_or(0))?;
                let interval = match k["i"].as_str().unwrap_or_default() {
                    "1m" => CandleInterval::M1,
                    "5m" => CandleInterval::M5,
                    "15m" => CandleInterval::M15,
                    "1h" => CandleInterval::H1,
                    "4h" => CandleInterval::H4,
                    "1d" => CandleInterval::D1,
                    _ => {
                        return Err(AdapterError::Unsupported(
                            "unknown Binance kline interval".to_owned(),
                        ))
                    }
                };
                let close_time = open_time
                    .checked_add_signed(chrono::Duration::seconds(interval.seconds()))
                    .ok_or_else(|| {
                        AdapterError::Transient("Binance kline timestamp overflow".to_owned())
                    })?;
                if raw_end != close_time
                    && close_time - raw_end != chrono::Duration::milliseconds(1)
                {
                    return Err(AdapterError::Transient(
                        "invalid Binance kline end".to_owned(),
                    ));
                }
                Ok(vec![MarketEvent::Candle {
                    symbol: sym,
                    interval,
                    open_time,
                    close_time,
                    open: parse_dec(k["o"].as_str().unwrap_or("0"))?,
                    high: parse_dec(k["h"].as_str().unwrap_or("0"))?,
                    low: parse_dec(k["l"].as_str().unwrap_or("0"))?,
                    close: parse_dec(k["c"].as_str().unwrap_or("0"))?,
                    volume: parse_dec(k["v"].as_str().unwrap_or("0"))?,
                    closed: k["x"].as_bool().unwrap_or(false),
                }])
            }
            "depthUpdate" => {
                let sym = self.from_native_symbol(data["s"].as_str().unwrap_or_default())?;
                let ts = parse_ms(data["E"].as_i64().unwrap_or(0))?;
                let bids = parse_binance_levels(data["b"].as_array())?;
                let asks = parse_binance_levels(data["a"].as_array())?;
                let first_u = data["U"].as_u64().unwrap_or(0);
                let final_u = data["u"].as_u64().unwrap_or(0);
                let mut map = self
                    .symbol_update_ids
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                let Some(&(prev, seq)) = map.get(sym.as_str()) else {
                    return Err(AdapterError::Desync(
                        "binance depthUpdate before REST snapshot".to_owned(),
                    ));
                };
                if first_u == 0 || first_u > final_u {
                    map.remove(sym.as_str());
                    return Err(AdapterError::Desync(
                        "invalid Binance depth range".to_owned(),
                    ));
                }
                if final_u <= prev {
                    return Ok(Vec::new());
                }
                if first_u > prev + 1 {
                    map.remove(sym.as_str());
                    return Err(AdapterError::Desync(format!(
                        "binance depth gap: prev={prev} first_u={first_u}"
                    )));
                }
                let sequence = seq + 1;
                map.insert(sym.as_str().to_owned(), (final_u, sequence));
                Ok(vec![MarketEvent::BookDelta {
                    symbol: sym,
                    timestamp: ts,
                    bids,
                    asks,
                    sequence,
                }])
            }
            _ => {
                let _ = msg.stream;
                Ok(Vec::new())
            }
        }
    }

    fn default_instrument_meta(&self, symbol: &Symbol) -> Result<InstrumentMeta, AdapterError> {
        // Mirror Binance PRICE_FILTER / LOT_SIZE / MIN_NOTIONAL shapes per base
        // asset when live exchangeInfo metadata is not available in paper mode.
        self.to_native_symbol(symbol)?;
        let (order_min, cost_min, tick_decimals, lot_decimals) = match symbol.base() {
            "BTC" => (Decimal::new(1, 5), Decimal::new(10, 0), 2, 5),
            "ETH" => (Decimal::new(1, 4), Decimal::new(10, 0), 2, 4),
            "SOL" => (Decimal::new(1, 3), Decimal::new(10, 0), 2, 3),
            _ => (Decimal::new(1, 4), Decimal::new(10, 0), 2, 4),
        };
        Ok(InstrumentMeta {
            symbol: symbol.clone(),
            order_min,
            cost_min,
            tick_decimals,
            lot_decimals,
        })
    }

    fn parse_instrument_meta(&self, raw_json: &str) -> Result<Vec<InstrumentMeta>, AdapterError> {
        let v: serde_json::Value = serde_json::from_str(raw_json)
            .map_err(|e| AdapterError::Transient(format!("invalid binance exchangeInfo: {e}")))?;
        let mut out = Vec::new();
        if let Some(symbols) = v["symbols"].as_array() {
            for s in symbols {
                let Some(sym_str) = s["symbol"].as_str() else {
                    continue;
                };
                let Ok(symbol) = self.from_native_symbol(sym_str) else {
                    continue;
                };
                let mut order_min = Decimal::new(1, 5);
                let mut cost_min = Decimal::new(10, 0);
                let mut tick_decimals = 2u32;
                let mut lot_decimals = 5u32;
                if let Some(filters) = s["filters"].as_array() {
                    for f in filters {
                        match f["filterType"].as_str() {
                            Some("PRICE_FILTER") => {
                                if let Some(ts) = f["tickSize"]
                                    .as_str()
                                    .and_then(|v| Decimal::from_str(v).ok())
                                {
                                    tick_decimals = ts.normalize().scale();
                                }
                            }
                            Some("LOT_SIZE") => {
                                if let Some(mq) =
                                    f["minQty"].as_str().and_then(|v| Decimal::from_str(v).ok())
                                {
                                    order_min = mq;
                                }
                                if let Some(ss) = f["stepSize"]
                                    .as_str()
                                    .and_then(|v| Decimal::from_str(v).ok())
                                {
                                    lot_decimals = ss.normalize().scale();
                                }
                            }
                            Some("MIN_NOTIONAL" | "NOTIONAL") => {
                                if let Some(mn) = f["minNotional"]
                                    .as_str()
                                    .and_then(|v| Decimal::from_str(v).ok())
                                {
                                    cost_min = mn;
                                }
                            }
                            _ => {}
                        }
                    }
                }
                out.push(InstrumentMeta {
                    symbol,
                    order_min,
                    cost_min,
                    tick_decimals,
                    lot_decimals,
                });
            }
        }
        Ok(out)
    }
}

fn parse_binance_levels(
    arr: Option<&Vec<serde_json::Value>>,
) -> Result<Vec<BookLevel>, AdapterError> {
    let Some(items) = arr else {
        return Ok(Vec::new());
    };
    let mut out = Vec::with_capacity(items.len());
    for pair in items {
        let p = pair[0].as_str().unwrap_or("0");
        let q = pair[1].as_str().unwrap_or("0");
        out.push(BookLevel {
            price: parse_dec(p)?,
            quantity: parse_dec(q)?,
        });
    }
    Ok(out)
}
