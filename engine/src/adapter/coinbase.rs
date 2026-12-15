//! Coinbase Advanced public market-data adapter.
//!
//! Public endpoints only (`wss://advanced-trade-ws.coinbase.com`).
//! Subscribe messages are sent immediately on connect (within 5s) and always
//! include the `heartbeats` channel. REST candle backfill is paged at <= 350
//! candles per call with a 1-second cache guard.

use crate::adapter::{AdapterError, Capabilities, MarketDataAdapter, QuotePolicy};
use crate::domain::{BookLevel, CandleInterval, InstrumentMeta, MarketEvent, Symbol};
use crate::signal::Venue;
use chrono::{DateTime, TimeZone, Utc};
use rust_decimal::Decimal;
use serde::Deserialize;
use std::collections::HashMap;
use std::str::FromStr;
use std::sync::Mutex;
use std::time::{Duration, Instant};

pub const COINBASE_WS_URL: &str = "wss://advanced-trade-ws.coinbase.com";
pub const COINBASE_REST_BASE: &str = "https://api.coinbase.com/api/v3/brokerage/market";
pub const COINBASE_MAX_CANDLES_PER_CALL: usize = 350;
pub const COINBASE_CACHE_WINDOW: Duration = Duration::from_secs(1);

#[derive(Debug, Clone)]
struct PendingCandle {
    open_time: DateTime<Utc>,
    close_time: DateTime<Utc>,
    open: Decimal,
    high: Decimal,
    low: Decimal,
    close: Decimal,
    volume: Decimal,
}

#[derive(Debug, Default)]
pub struct CoinbaseAdapter {
    last_candle_fetch: Option<Instant>,
    pending_candles: Mutex<HashMap<String, PendingCandle>>,
    book_sequence: Mutex<Option<u64>>,
}

impl Clone for CoinbaseAdapter {
    fn clone(&self) -> Self {
        Self {
            last_candle_fetch: self.last_candle_fetch,
            pending_candles: Mutex::new(HashMap::new()),
            book_sequence: Mutex::new(None),
        }
    }
}

impl CoinbaseAdapter {
    #[must_use]
    pub fn new() -> Self {
        Self {
            last_candle_fetch: None,
            pending_candles: Mutex::new(HashMap::new()),
            book_sequence: Mutex::new(None),
        }
    }

    /// Build paginated REST candle URLs, capped at 350 candles per call.
    pub fn paginate_candle_urls(
        &self,
        symbol: &Symbol,
        start_unix: i64,
        end_unix: i64,
        granularity_secs: i64,
    ) -> Result<Vec<String>, AdapterError> {
        let product_id = self.to_native_symbol(symbol)?;
        let gran = match granularity_secs {
            60 => "ONE_MINUTE",
            300 => "FIVE_MINUTE",
            900 => "FIFTEEN_MINUTE",
            1800 => "THIRTY_MINUTE",
            3600 => "ONE_HOUR",
            7200 => "TWO_HOUR",
            21_600 => "SIX_HOUR",
            86_400 => "ONE_DAY",
            other => {
                return Err(AdapterError::Unsupported(format!(
                    "unsupported coinbase candle granularity: {other}s"
                )));
            }
        };
        let step = granularity_secs * (COINBASE_MAX_CANDLES_PER_CALL as i64);
        let mut urls = Vec::new();
        let mut cursor = start_unix;
        while cursor < end_unix {
            let page_end = (cursor + step).min(end_unix);
            urls.push(format!(
                "{COINBASE_REST_BASE}/products/{product_id}/candles?start={cursor}&end={page_end}&granularity={gran}"
            ));
            cursor = page_end;
        }
        Ok(urls)
    }

    /// Enforce Coinbase's 1-second REST candle cache window.
    pub fn can_fetch_candles(&mut self, now: Instant) -> bool {
        if let Some(prev) = self.last_candle_fetch {
            if now.duration_since(prev) < COINBASE_CACHE_WINDOW {
                return false;
            }
        }
        self.last_candle_fetch = Some(now);
        true
    }
}

fn parse_ts(raw: &str) -> Result<DateTime<Utc>, AdapterError> {
    if let Ok(secs) = raw.parse::<i64>() {
        return Utc
            .timestamp_opt(secs, 0)
            .single()
            .ok_or_else(|| AdapterError::Transient(format!("invalid unix ts {raw}")));
    }
    DateTime::parse_from_rfc3339(raw)
        .map(|dt| dt.with_timezone(&Utc))
        .map_err(|e| AdapterError::Transient(format!("invalid coinbase ts {raw}: {e}")))
}

fn parse_dec(raw: &str) -> Result<Decimal, AdapterError> {
    Decimal::from_str(raw)
        .map_err(|e| AdapterError::Transient(format!("invalid coinbase decimal {raw}: {e}")))
}

#[derive(Debug, Deserialize)]
struct CoinbaseWsMsg {
    channel: Option<String>,
    sequence_num: Option<u64>,
    timestamp: Option<String>,
    events: Option<Vec<serde_json::Value>>,
}

impl MarketDataAdapter for CoinbaseAdapter {
    fn name(&self) -> &'static str {
        "coinbase_advanced"
    }

    fn venue(&self) -> Venue {
        Venue::CoinbaseAdvanced
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            has_gbp_pairs: true,
            quote_policy: QuotePolicy::GbpAndUsd,
            supports_l2_checksum: false,
            supports_rest_backfill: true,
            max_candles_per_request: COINBASE_MAX_CANDLES_PER_CALL,
            max_outbound_msgs_per_sec: 8,
        }
    }

    fn ws_url(&self) -> &'static str {
        COINBASE_WS_URL
    }

    fn to_native_symbol(&self, symbol: &Symbol) -> Result<String, AdapterError> {
        Ok(format!("{}-{}", symbol.base(), symbol.quote()))
    }

    fn from_native_symbol(&self, native: &str) -> Result<Symbol, AdapterError> {
        let Some((base, quote)) = native.split_once('-') else {
            return Err(AdapterError::Unsupported(format!(
                "invalid coinbase product_id: {native}"
            )));
        };
        Symbol::parse(&format!("{base}/{quote}"))
            .map_err(|_| AdapterError::Unsupported(format!("invalid canonical symbol: {native}")))
    }

    fn subscribe_messages(
        &self,
        symbols: &[Symbol],
        _intervals: &[CandleInterval],
    ) -> Result<Vec<String>, AdapterError> {
        let product_ids: Vec<String> = symbols
            .iter()
            .map(|s| self.to_native_symbol(s))
            .collect::<Result<_, _>>()?;
        let channels = ["heartbeats", "level2", "market_trades", "ticker", "candles"];
        Ok(channels
            .iter()
            .map(|ch| {
                serde_json::json!({
                    "type": "subscribe",
                    "product_ids": product_ids,
                    "channel": ch,
                })
                .to_string()
            })
            .collect())
    }

    fn reset_session(&self) {
        self.pending_candles
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        *self.book_sequence.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

    fn parse_ws_message(&self, raw: &str) -> Result<Vec<MarketEvent>, AdapterError> {
        let msg: CoinbaseWsMsg = serde_json::from_str(raw)
            .map_err(|e| AdapterError::Transient(format!("invalid coinbase json: {e}")))?;
        let Some(channel) = msg.channel.as_deref() else {
            return Ok(Vec::new());
        };
        let ts = msg
            .timestamp
            .as_deref()
            .map(parse_ts)
            .transpose()?
            .unwrap_or_else(Utc::now);

        if channel == "heartbeats" {
            return Ok(vec![MarketEvent::Heartbeat { timestamp: ts }]);
        }

        // Coinbase sequences the whole level2 channel, across all products.
        if matches!(channel, "l2_data" | "level2") {
            let mut previous = self.book_sequence.lock().unwrap_or_else(|e| e.into_inner());
            if previous
                .is_some_and(|n| n.checked_add(1) != msg.sequence_num || msg.sequence_num.is_none())
            {
                return Err(AdapterError::Desync(
                    "Coinbase level2 sequence gap".to_owned(),
                ));
            }
            *previous = msg.sequence_num;
        }

        let mut out = Vec::new();
        for ev in msg.events.unwrap_or_default() {
            match channel {
                "ticker" => {
                    if let Some(tickers) = ev["tickers"].as_array() {
                        for t in tickers {
                            let sym = self
                                .from_native_symbol(t["product_id"].as_str().unwrap_or_default())?;
                            let price = parse_dec(t["price"].as_str().unwrap_or("0"))?;
                            let bid = t["best_bid"]
                                .as_str()
                                .map(parse_dec)
                                .transpose()?
                                .unwrap_or(price);
                            let ask = t["best_ask"]
                                .as_str()
                                .map(parse_dec)
                                .transpose()?
                                .unwrap_or(price);
                            out.push(MarketEvent::Tick {
                                symbol: sym,
                                timestamp: ts,
                                bid,
                                ask,
                                last: price,
                            });
                        }
                    }
                }
                "market_trades" => {
                    if ev["type"].as_str() == Some("snapshot") {
                        continue;
                    }
                    if let Some(trades) = ev["trades"].as_array() {
                        for tr in trades {
                            let sym = self.from_native_symbol(
                                tr["product_id"].as_str().unwrap_or_default(),
                            )?;
                            let price = parse_dec(tr["price"].as_str().unwrap_or("0"))?;
                            let quantity = parse_dec(tr["size"].as_str().unwrap_or("0"))?;
                            let tr_ts =
                                tr["time"].as_str().map(parse_ts).transpose()?.unwrap_or(ts);
                            // Advanced Trade reports the resting order's side.
                            let is_buyer_maker = match tr["side"].as_str() {
                                Some("BUY") => true,
                                Some("SELL") => false,
                                _ => {
                                    return Err(AdapterError::Transient(
                                        "unknown Coinbase maker side".to_owned(),
                                    ))
                                }
                            };
                            out.push(MarketEvent::Trade {
                                symbol: sym,
                                timestamp: tr_ts,
                                price,
                                quantity,
                                is_buyer_maker,
                            });
                        }
                    }
                }
                "l2_data" | "level2" => {
                    let sym =
                        self.from_native_symbol(ev["product_id"].as_str().unwrap_or_default())?;
                    let mut bids = Vec::new();
                    let mut asks = Vec::new();
                    if let Some(updates) = ev["updates"].as_array() {
                        for u in updates {
                            let lvl = BookLevel {
                                price: parse_dec(u["price_level"].as_str().unwrap_or("0"))?,
                                quantity: parse_dec(u["new_quantity"].as_str().unwrap_or("0"))?,
                            };
                            match u["side"].as_str() {
                                Some("bid") => bids.push(lvl),
                                Some("offer" | "ask") => asks.push(lvl),
                                _ => {
                                    return Err(AdapterError::Desync(
                                        "unknown Coinbase level2 side".to_owned(),
                                    ))
                                }
                            }
                        }
                    }
                    if ev["type"].as_str() == Some("snapshot") {
                        out.push(MarketEvent::BookSnapshot {
                            symbol: sym,
                            timestamp: ts,
                            bids,
                            asks,
                            sequence: 0,
                        });
                    } else {
                        out.push(MarketEvent::BookDelta {
                            symbol: sym,
                            timestamp: ts,
                            bids,
                            asks,
                            sequence: 0,
                        });
                    }
                }
                "candles" => {
                    if let Some(candles) = ev["candles"].as_array() {
                        let mut pending = self
                            .pending_candles
                            .lock()
                            .unwrap_or_else(|e| e.into_inner());
                        for c in candles {
                            let sym = self
                                .from_native_symbol(c["product_id"].as_str().unwrap_or_default())?;
                            let open_time = parse_ts(c["start"].as_str().unwrap_or("0"))?;
                            let close_time = open_time + chrono::Duration::minutes(5);
                            let cur = PendingCandle {
                                open_time,
                                close_time,
                                open: parse_dec(c["open"].as_str().unwrap_or("0"))?,
                                high: parse_dec(c["high"].as_str().unwrap_or("0"))?,
                                low: parse_dec(c["low"].as_str().unwrap_or("0"))?,
                                close: parse_dec(c["close"].as_str().unwrap_or("0"))?,
                                volume: parse_dec(c["volume"].as_str().unwrap_or("0"))?,
                            };
                            if let Some(prev) = pending.get(sym.as_str()) {
                                if open_time < prev.open_time {
                                    continue;
                                }
                                if open_time > prev.open_time {
                                    out.push(MarketEvent::Candle {
                                        symbol: sym.clone(),
                                        interval: CandleInterval::M5,
                                        open_time: prev.open_time,
                                        close_time: prev.close_time,
                                        open: prev.open,
                                        high: prev.high,
                                        low: prev.low,
                                        close: prev.close,
                                        volume: prev.volume,
                                        closed: true,
                                    });
                                }
                            }
                            pending.insert(sym.as_str().to_owned(), cur.clone());
                            out.push(MarketEvent::Candle {
                                symbol: sym,
                                interval: CandleInterval::M5,
                                open_time: cur.open_time,
                                close_time: cur.close_time,
                                open: cur.open,
                                high: cur.high,
                                low: cur.low,
                                close: cur.close,
                                volume: cur.volume,
                                closed: false,
                            });
                        }
                    }
                }
                _ => {}
            }
        }
        Ok(out)
    }

    fn parse_instrument_meta(&self, raw_json: &str) -> Result<Vec<InstrumentMeta>, AdapterError> {
        let v: serde_json::Value = serde_json::from_str(raw_json)
            .map_err(|e| AdapterError::Transient(format!("invalid coinbase product json: {e}")))?;
        let products = v["products"].as_array().cloned().unwrap_or_else(|| vec![v]);
        let mut out = Vec::new();
        for p in products {
            let Some(pid) = p["product_id"].as_str() else {
                continue;
            };
            let Ok(symbol) = self.from_native_symbol(pid) else {
                continue;
            };
            let order_min = p["base_min_size"]
                .as_str()
                .map(parse_dec)
                .transpose()?
                .unwrap_or(Decimal::ZERO);
            let cost_min = p["quote_min_size"]
                .as_str()
                .map(parse_dec)
                .transpose()?
                .unwrap_or(Decimal::ZERO);
            out.push(InstrumentMeta {
                symbol,
                order_min,
                cost_min,
                tick_decimals: 2,
                lot_decimals: 8,
            });
        }
        Ok(out)
    }
}
