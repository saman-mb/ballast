//! Kraken public market-data adapter (reference implementation).
//!
//! Public endpoints only (`wss://ws.kraken.com/v2` and `https://api.kraken.com/0/public`).
//! No private REST, no order WebSocket, and no API keys.

use crate::adapter::{AdapterError, Capabilities, MarketDataAdapter, QuotePolicy};
use crate::domain::{BookLevel, CandleInterval, InstrumentMeta, MarketEvent, Symbol};
use crate::signal::Venue;
use chrono::{DateTime, Utc};
use crc32fast::Hasher;
use rust_decimal::Decimal;
use serde::Deserialize;
use std::cmp::Reverse;
use std::collections::{BTreeMap, HashMap};
use std::str::FromStr;
use std::sync::Mutex;

pub const KRAKEN_WS_URL: &str = "wss://ws.kraken.com/v2";
pub const KRAKEN_REST_BASE: &str = "https://api.kraken.com/0/public";
pub const KRAKEN_MAX_OHLC_CANDLES: usize = 720;
pub const KRAKEN_PING_INTERVAL_SECS: u64 = 60;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KrakenBookDepth {
    D10 = 10,
    D25 = 25,
}

#[derive(Debug, Default)]
struct LocalKrakenBook {
    asks: BTreeMap<Decimal, (String, String)>,
    bids: BTreeMap<Reverse<Decimal>, (String, String)>,
}

#[derive(Debug)]
pub struct KrakenAdapter {
    pub book_depth: KrakenBookDepth,
    books: Mutex<HashMap<String, LocalKrakenBook>>,
}

impl Clone for KrakenAdapter {
    fn clone(&self) -> Self {
        Self {
            book_depth: self.book_depth,
            books: Mutex::new(HashMap::new()),
        }
    }
}

impl Default for KrakenAdapter {
    fn default() -> Self {
        Self::new(KrakenBookDepth::D10)
    }
}

impl KrakenAdapter {
    #[must_use]
    pub fn new(book_depth: KrakenBookDepth) -> Self {
        Self {
            book_depth,
            books: Mutex::new(HashMap::new()),
        }
    }

    #[must_use]
    pub fn ping_frame() -> &'static str {
        r#"{"method":"ping"}"#
    }

    /// Build public OHLC backfill URL, hard-capped at 720 candles.
    #[must_use]
    pub fn ohlc_url(&self, symbol: &Symbol, interval: CandleInterval, count: usize) -> String {
        let capped = count.min(KRAKEN_MAX_OHLC_CANDLES);
        let native = self
            .to_native_symbol(symbol)
            .unwrap_or_else(|_| symbol.as_str().to_owned());
        let mins = interval.seconds() / 60;
        format!("{KRAKEN_REST_BASE}/OHLC?pair={native}&interval={mins}&count={capped}")
    }

    /// Verify Kraken L2 book CRC32 checksum over top 10 asks ascending + top 10 bids descending.
    pub fn verify_book_checksum(
        asks_asc: &[(&str, &str)],
        bids_desc: &[(&str, &str)],
        expected_checksum: u32,
    ) -> Result<(), AdapterError> {
        let mut payload = String::new();
        for (p, q) in asks_asc.iter().take(10) {
            push_kraken_checksum_num(&mut payload, p);
            push_kraken_checksum_num(&mut payload, q);
        }
        for (p, q) in bids_desc.iter().take(10) {
            push_kraken_checksum_num(&mut payload, p);
            push_kraken_checksum_num(&mut payload, q);
        }
        let mut hasher = Hasher::new();
        hasher.update(payload.as_bytes());
        let actual = hasher.finalize();
        if actual == expected_checksum {
            Ok(())
        } else {
            Err(AdapterError::Desync(format!(
                "kraken book checksum mismatch: expected={expected_checksum} actual={actual}"
            )))
        }
    }
}

fn push_kraken_checksum_num(out: &mut String, raw: &str) {
    let stripped: String = raw.chars().filter(|&c| c != '.').collect();
    let trimmed = stripped.trim_start_matches('0');
    out.push_str(trimmed);
}

fn normalize_asset_from_kraken(asset: &str) -> &str {
    match asset {
        "XBT" | "XXBT" => "BTC",
        "XETH" => "ETH",
        "ZUSD" => "USD",
        "ZGBP" => "GBP",
        other => other,
    }
}

fn asset_to_kraken(asset: &str) -> &str {
    match asset {
        "BTC" => "XBT",
        other => other,
    }
}

fn parse_ts(raw: &str) -> Result<DateTime<Utc>, AdapterError> {
    DateTime::parse_from_rfc3339(raw)
        .map(|dt| dt.with_timezone(&Utc))
        .map_err(|e| AdapterError::Transient(format!("invalid kraken timestamp {raw}: {e}")))
}

fn parse_dec(raw: &str) -> Result<Decimal, AdapterError> {
    Decimal::from_str(raw)
        .map_err(|e| AdapterError::Transient(format!("invalid kraken decimal {raw}: {e}")))
}

#[derive(Debug, Deserialize)]
struct KrakenWsEnvelope {
    channel: Option<String>,
    #[serde(rename = "type")]
    msg_type: Option<String>,
    method: Option<String>,
    data: Option<Vec<serde_json::Value>>,
}

#[derive(Debug, Deserialize)]
struct KrakenAssetPairsResp {
    error: Vec<String>,
    result: BTreeMap<String, KrakenPairInfo>,
}

#[derive(Debug, Deserialize)]
struct KrakenPairInfo {
    wsname: Option<String>,
    ordermin: Option<String>,
    costmin: Option<String>,
    pair_decimals: Option<u32>,
    lot_decimals: Option<u32>,
}

impl MarketDataAdapter for KrakenAdapter {
    fn name(&self) -> &'static str {
        "kraken"
    }

    fn venue(&self) -> Venue {
        Venue::Kraken
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            has_gbp_pairs: true,
            quote_policy: QuotePolicy::GbpAndUsd,
            supports_l2_checksum: true,
            supports_rest_backfill: true,
            max_candles_per_request: KRAKEN_MAX_OHLC_CANDLES,
            max_outbound_msgs_per_sec: 10,
        }
    }

    fn ws_url(&self) -> &'static str {
        KRAKEN_WS_URL
    }

    fn to_native_symbol(&self, symbol: &Symbol) -> Result<String, AdapterError> {
        Ok(format!(
            "{}/{}",
            asset_to_kraken(symbol.base()),
            symbol.quote()
        ))
    }

    fn from_native_symbol(&self, native: &str) -> Result<Symbol, AdapterError> {
        let Some((base, quote)) = native.split_once('/') else {
            return Err(AdapterError::Unsupported(format!(
                "invalid kraken symbol: {native}"
            )));
        };
        let norm = format!(
            "{}/{}",
            normalize_asset_from_kraken(base),
            normalize_asset_from_kraken(quote)
        );
        Symbol::parse(&norm)
            .map_err(|_| AdapterError::Unsupported(format!("invalid canonical symbol: {norm}")))
    }

    fn subscribe_messages(
        &self,
        symbols: &[Symbol],
        intervals: &[CandleInterval],
    ) -> Result<Vec<String>, AdapterError> {
        let pairs: Vec<String> = symbols
            .iter()
            .map(|s| self.to_native_symbol(s))
            .collect::<Result<_, _>>()?;
        let mut msgs = vec![
            serde_json::json!({
                "method": "subscribe",
                "params": { "channel": "ticker", "symbol": pairs }
            })
            .to_string(),
            serde_json::json!({
                "method": "subscribe",
                "params": { "channel": "trade", "symbol": pairs }
            })
            .to_string(),
            serde_json::json!({
                "method": "subscribe",
                "params": { "channel": "book", "symbol": pairs, "depth": self.book_depth as u32 }
            })
            .to_string(),
        ];
        for iv in intervals {
            msgs.push(
                serde_json::json!({
                    "method": "subscribe",
                    "params": { "channel": "ohlc", "symbol": pairs, "interval": iv.seconds() / 60 }
                })
                .to_string(),
            );
        }
        Ok(msgs)
    }

    fn parse_ws_message(&self, raw: &str) -> Result<Vec<MarketEvent>, AdapterError> {
        let env: KrakenWsEnvelope = serde_json::from_str(raw)
            .map_err(|e| AdapterError::Transient(format!("invalid kraken json: {e}")))?;

        if env.method.as_deref() == Some("pong") || env.channel.as_deref() == Some("heartbeat") {
            return Ok(vec![MarketEvent::Heartbeat {
                timestamp: Utc::now(),
            }]);
        }

        let Some(channel) = env.channel.as_deref() else {
            return Ok(Vec::new());
        };
        let data = env.data.unwrap_or_default();
        let mut out = Vec::new();

        for item in data {
            match channel {
                "ticker" => {
                    let sym_str = item["symbol"].as_str().unwrap_or_default();
                    let symbol = self.from_native_symbol(sym_str)?;
                    let bid = parse_dec(item["bid"].to_string().trim_matches('"'))?;
                    let ask = parse_dec(item["ask"].to_string().trim_matches('"'))?;
                    let last = parse_dec(item["last"].to_string().trim_matches('"'))?;
                    let ts = item["timestamp"]
                        .as_str()
                        .map(parse_ts)
                        .transpose()?
                        .unwrap_or_else(Utc::now);
                    out.push(MarketEvent::Tick {
                        symbol,
                        timestamp: ts,
                        bid,
                        ask,
                        last,
                    });
                }
                "trade" => {
                    let sym_str = item["symbol"].as_str().unwrap_or_default();
                    let symbol = self.from_native_symbol(sym_str)?;
                    let price = parse_dec(item["price"].to_string().trim_matches('"'))?;
                    let quantity = parse_dec(item["qty"].to_string().trim_matches('"'))?;
                    let ts = parse_ts(item["timestamp"].as_str().unwrap_or_default())?;
                    let is_buyer_maker = item["side"].as_str() == Some("sell");
                    out.push(MarketEvent::Trade {
                        symbol,
                        timestamp: ts,
                        price,
                        quantity,
                        is_buyer_maker,
                    });
                }
                "book" => {
                    let sym_str = item["symbol"].as_str().unwrap_or_default();
                    let symbol = self.from_native_symbol(sym_str)?;
                    let ts = item["timestamp"]
                        .as_str()
                        .map(parse_ts)
                        .transpose()?
                        .unwrap_or_else(Utc::now);
                    let raw_bids = parse_raw_book_levels(item["bids"].as_array())?;
                    let raw_asks = parse_raw_book_levels(item["asks"].as_array())?;
                    let is_snap = env.msg_type.as_deref() == Some("snapshot");
                    let depth = self.book_depth as usize;

                    {
                        let mut books = self.books.lock().unwrap_or_else(|e| e.into_inner());
                        let book = books.entry(symbol.as_str().to_owned()).or_default();
                        if is_snap {
                            book.asks.clear();
                            book.bids.clear();
                        }
                        for (p, p_s, q, q_s) in &raw_asks {
                            if *q <= Decimal::ZERO {
                                book.asks.remove(p);
                            } else {
                                book.asks.insert(*p, (p_s.clone(), q_s.clone()));
                            }
                        }
                        for (p, p_s, q, q_s) in &raw_bids {
                            if *q <= Decimal::ZERO {
                                book.bids.remove(&Reverse(*p));
                            } else {
                                book.bids.insert(Reverse(*p), (p_s.clone(), q_s.clone()));
                            }
                        }
                        while book.asks.len() > depth {
                            if let Some(k) = book.asks.keys().next_back().copied() {
                                book.asks.remove(&k);
                            }
                        }
                        while book.bids.len() > depth {
                            if let Some(k) = book.bids.keys().next_back().copied() {
                                book.bids.remove(&k);
                            }
                        }
                        if let Some(cs) = item["checksum"].as_u64() {
                            let ask_refs: Vec<(&str, &str)> = book
                                .asks
                                .values()
                                .take(10)
                                .map(|(p, q)| (p.as_str(), q.as_str()))
                                .collect();
                            let bid_refs: Vec<(&str, &str)> = book
                                .bids
                                .values()
                                .take(10)
                                .map(|(p, q)| (p.as_str(), q.as_str()))
                                .collect();
                            Self::verify_book_checksum(&ask_refs, &bid_refs, cs as u32)?;
                        }
                    }

                    let bids: Vec<BookLevel> = raw_bids
                        .into_iter()
                        .map(|(price, _, quantity, _)| BookLevel { price, quantity })
                        .collect();
                    let asks: Vec<BookLevel> = raw_asks
                        .into_iter()
                        .map(|(price, _, quantity, _)| BookLevel { price, quantity })
                        .collect();
                    if is_snap {
                        out.push(MarketEvent::BookSnapshot {
                            symbol,
                            timestamp: ts,
                            bids,
                            asks,
                            sequence: 0,
                        });
                    } else {
                        out.push(MarketEvent::BookDelta {
                            symbol,
                            timestamp: ts,
                            bids,
                            asks,
                            sequence: 0,
                        });
                    }
                }
                "ohlc" => {
                    let sym_str = item["symbol"].as_str().unwrap_or_default();
                    let symbol = self.from_native_symbol(sym_str)?;
                    let open_time = parse_ts(item["interval_begin"].as_str().unwrap_or_default())?;
                    let close_time = parse_ts(item["timestamp"].as_str().unwrap_or_default())?;
                    let interval = match item["interval"].as_u64().unwrap_or(5) {
                        1 => CandleInterval::M1,
                        5 => CandleInterval::M5,
                        15 => CandleInterval::M15,
                        60 => CandleInterval::H1,
                        240 => CandleInterval::H4,
                        1440 => CandleInterval::D1,
                        _ => CandleInterval::M5,
                    };
                    out.push(MarketEvent::Candle {
                        symbol,
                        interval,
                        open_time,
                        close_time,
                        open: parse_dec(item["open"].to_string().trim_matches('"'))?,
                        high: parse_dec(item["high"].to_string().trim_matches('"'))?,
                        low: parse_dec(item["low"].to_string().trim_matches('"'))?,
                        close: parse_dec(item["close"].to_string().trim_matches('"'))?,
                        volume: parse_dec(item["volume"].to_string().trim_matches('"'))?,
                        closed: item["closed"].as_bool().unwrap_or(false),
                    });
                }
                _ => {}
            }
        }
        Ok(out)
    }

    fn default_instrument_meta(&self, symbol: &Symbol) -> Result<InstrumentMeta, AdapterError> {
        // Mirror Kraken AssetPairs ordermin/costmin/pair_decimals/lot_decimals
        // shapes when live pair metadata is not loaded in paper mode.
        let (order_min, cost_min, tick_decimals, lot_decimals) = match symbol.as_str() {
            "BTC/USD" | "BTC/GBP" => (Decimal::new(1, 4), Decimal::new(50, 2), 1, 8),
            "ETH/USD" | "ETH/GBP" => (Decimal::new(1, 3), Decimal::new(50, 2), 2, 8),
            "SOL/USD" => (Decimal::new(1, 2), Decimal::new(50, 2), 3, 8),
            _ => (Decimal::new(1, 4), Decimal::new(50, 2), 2, 8),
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
        let resp: KrakenAssetPairsResp = serde_json::from_str(raw_json)
            .map_err(|e| AdapterError::Transient(format!("invalid AssetPairs json: {e}")))?;
        if !resp.error.is_empty() {
            return Err(AdapterError::Transient(resp.error.join("; ")));
        }
        let mut out = Vec::new();
        for (pair_key, info) in resp.result {
            let Some(wsname) = info.wsname.as_deref() else {
                continue;
            };
            let Ok(symbol) = self.from_native_symbol(wsname) else {
                continue;
            };
            let order_min = info
                .ordermin
                .as_deref()
                .map(parse_dec)
                .transpose()?
                .unwrap_or(Decimal::ZERO);
            let cost_min = info
                .costmin
                .as_deref()
                .map(parse_dec)
                .transpose()?
                .unwrap_or(Decimal::ZERO);
            let tick_decimals = info.pair_decimals.unwrap_or(2);
            let lot_decimals = info.lot_decimals.unwrap_or(8);
            let _ = pair_key;
            out.push(InstrumentMeta {
                symbol,
                order_min,
                cost_min,
                tick_decimals,
                lot_decimals,
            });
        }
        Ok(out)
    }
}

fn parse_raw_book_levels(
    arr: Option<&Vec<serde_json::Value>>,
) -> Result<Vec<(Decimal, String, Decimal, String)>, AdapterError> {
    let Some(items) = arr else {
        return Ok(Vec::new());
    };
    let mut levels = Vec::with_capacity(items.len());
    for item in items {
        let p_s = item["price"].to_string().trim_matches('"').to_owned();
        let q_s = item["qty"].to_string().trim_matches('"').to_owned();
        let price = parse_dec(&p_s)?;
        let quantity = parse_dec(&q_s)?;
        levels.push((price, p_s, quantity, q_s));
    }
    Ok(levels)
}
