//! Kraken public market-data adapter (reference implementation).
//!
//! Public endpoints only (`wss://ws.kraken.com/v2` and `https://api.kraken.com/0/public`).
//! No private REST, no order WebSocket, and no API keys.

use crate::adapter::{AdapterError, Capabilities, MarketDataAdapter, QuotePolicy};
use crate::domain::{BookLevel, CandleInterval, InstrumentMeta, MarketEvent, Symbol};
use crate::signal::Venue;
use crate::strategy::ClosedCandle;
use chrono::{DateTime, TimeZone, Utc};
use crc32fast::Hasher;
use rust_decimal::Decimal;
use serde::Deserialize;
use std::cmp::Reverse;
use std::collections::{BTreeMap, HashMap};
use std::str::FromStr;
use std::sync::Mutex;

pub mod clocks;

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

pub(crate) fn candle_event(bar: &ClosedCandle, closed: bool) -> MarketEvent {
    MarketEvent::Candle {
        symbol: bar.symbol.clone(),
        interval: bar.interval,
        open_time: bar.open_time,
        close_time: bar.close_time,
        open: bar.open,
        high: bar.high,
        low: bar.low,
        close: bar.close,
        volume: bar.volume,
        closed,
    }
}

#[derive(Debug, PartialEq)]
struct PendingCandle {
    bar: ClosedCandle,
    trades: Option<u64>,
}

impl PendingCandle {
    /// A cumulative update can extend the range but cannot erase a trade.
    fn precedes(&self, later: &Self) -> bool {
        self.bar.open == later.bar.open
            && self.bar.low >= later.bar.low
            && self.bar.high <= later.bar.high
            && self.bar.volume < later.bar.volume
            && self
                .trades
                .is_none_or(|n| later.trades.is_some_and(|m| n < m))
    }
}

#[derive(Debug)]
pub struct KrakenAdapter {
    pub book_depth: KrakenBookDepth,
    books: Mutex<HashMap<String, LocalKrakenBook>>,
    pending_candles: Mutex<HashMap<(String, CandleInterval), PendingCandle>>,
    last_retired_open_time: Mutex<HashMap<(String, CandleInterval), DateTime<Utc>>>,
}

impl Clone for KrakenAdapter {
    fn clone(&self) -> Self {
        Self {
            book_depth: self.book_depth,
            books: Mutex::new(HashMap::new()),
            pending_candles: Mutex::new(HashMap::new()),
            last_retired_open_time: Mutex::new(HashMap::new()),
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
            pending_candles: Mutex::new(HashMap::new()),
            last_retired_open_time: Mutex::new(HashMap::new()),
        }
    }

    /// Canonical symbol format required by Kraken WebSocket v2 (`BTC/GBP`, `BTC/USD`).
    fn ws_v2_symbol(symbol: &Symbol) -> String {
        symbol.as_str().to_owned()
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

    /// Parse Kraken public REST `/0/public/OHLC` JSON into closed candles
    /// (dropping any still-open bar to preserve zero look-ahead).
    pub fn parse_ohlc_rest_json(
        &self,
        symbol: &Symbol,
        interval: CandleInterval,
        raw_json: &str,
        max_closed: usize,
    ) -> Result<Vec<crate::strategy::ClosedCandle>, AdapterError> {
        let rows = Self::ohlc_rows(symbol, raw_json)?;
        let now = Utc::now();
        let mut closed = Vec::new();
        let mut integrity = crate::adapter::MarketIntegrity::default();
        // Kraken always appends the uncommitted bar, even in cached responses.
        for row in rows.iter().take(rows.len().saturating_sub(1)) {
            let bar = Self::ohlc_row(symbol, interval, row, now, |field| {
                parse_dec(field.to_string().trim_matches('"'))
            })?;
            integrity.seed_candle(&bar)?;
            closed.push(bar);
        }
        if closed.len() > max_closed {
            closed.drain(..closed.len() - max_closed);
        }
        Ok(closed)
    }

    fn ohlc_rows(symbol: &Symbol, raw_json: &str) -> Result<Vec<serde_json::Value>, AdapterError> {
        #[derive(Debug, Deserialize)]
        struct KrakenOhlcRestResp {
            error: Vec<String>,
            result: Option<OhlcSeries>,
        }

        let resp: KrakenOhlcRestResp = serde_json::from_str(raw_json)
            .map_err(|e| AdapterError::Transient(format!("invalid kraken ohlc json: {e}")))?;
        if !resp.error.is_empty() {
            return Err(AdapterError::Transient(resp.error.join("; ")));
        }
        let OhlcSeries { pair, rows } = resp
            .result
            .ok_or_else(|| AdapterError::Transient("missing result in kraken ohlc".to_owned()))?;
        if !matches_ohlc_pair(&pair, symbol) {
            return Err(AdapterError::Transient(format!(
                "unexpected Kraken OHLC pair for {symbol}"
            )));
        }

        Ok(rows)
    }

    fn ohlc_row(
        symbol: &Symbol,
        interval: CandleInterval,
        row: &serde_json::Value,
        now: DateTime<Utc>,
        decimal: impl Fn(&serde_json::Value) -> Result<Decimal, AdapterError>,
    ) -> Result<crate::strategy::ClosedCandle, AdapterError> {
        let dur = chrono::Duration::seconds(interval.seconds());
        let arr = row
            .as_array()
            .filter(|r| r.len() >= 7)
            .ok_or_else(|| AdapterError::Transient("malformed Kraken OHLC row".to_owned()))?;
        let open_time = arr[0]
            .as_i64()
            .and_then(|t| Utc.timestamp_opt(t, 0).single())
            .ok_or_else(|| AdapterError::Transient("invalid Kraken OHLC timestamp".to_owned()))?;
        let close_time = open_time
            .checked_add_signed(dur)
            .ok_or_else(|| AdapterError::Transient("Kraken OHLC timestamp overflow".to_owned()))?;
        if close_time > now {
            return Err(AdapterError::Transient(
                "future Kraken OHLC close".to_owned(),
            ));
        }
        let open = decimal(&arr[1])?;
        let high = decimal(&arr[2])?;
        let low = decimal(&arr[3])?;
        let close = decimal(&arr[4])?;
        let volume = decimal(&arr[6])?;
        let bar = crate::strategy::ClosedCandle {
            symbol: symbol.clone(),
            interval,
            open_time,
            close_time,
            open,
            high,
            low,
            close,
            volume,
        };
        Ok(bar)
    }

    fn parse_ws_ohlc(
        &self,
        items: Vec<serde_json::Value>,
        received: DateTime<Utc>,
    ) -> Result<Vec<MarketEvent>, AdapterError> {
        // The caller discards a failed frame, so validate all rows before moving either cursor.
        let mut rows = Vec::with_capacity(items.len());
        for item in items {
            let sym_str = item["symbol"].as_str().unwrap_or_default();
            let symbol = self.from_native_symbol(sym_str)?;
            let open_time = parse_ts(item["interval_begin"].as_str().unwrap_or_default())?;
            let interval = match item["interval"].as_u64().unwrap_or_default() {
                1 => CandleInterval::M1,
                5 => CandleInterval::M5,
                15 => CandleInterval::M15,
                60 => CandleInterval::H1,
                240 => CandleInterval::H4,
                1440 => CandleInterval::D1,
                _ => {
                    return Err(AdapterError::Unsupported(
                        "invalid Kraken interval".to_owned(),
                    ))
                }
            };
            // The deprecated timestamp also denotes the interval start.
            let close_time = open_time
                .checked_add_signed(chrono::Duration::seconds(interval.seconds()))
                .ok_or_else(|| {
                    AdapterError::Transient("Kraken OHLC timestamp overflow".to_owned())
                })?;
            let open = parse_dec(item["open"].to_string().trim_matches('"'))?;
            let high = parse_dec(item["high"].to_string().trim_matches('"'))?;
            let low = parse_dec(item["low"].to_string().trim_matches('"'))?;
            let close = parse_dec(item["close"].to_string().trim_matches('"'))?;
            let volume = parse_dec(item["volume"].to_string().trim_matches('"'))?;
            let explicit_closed = match item.get("closed") {
                None => false,
                Some(v) => v.as_bool().ok_or_else(|| {
                    AdapterError::Transient("invalid Kraken OHLC closed flag".to_owned())
                })?,
            };
            let earliest = if explicit_closed {
                close_time
            } else {
                open_time
            };
            if earliest > received
                || open_time.timestamp_subsec_nanos() != 0
                || open_time.timestamp().rem_euclid(interval.seconds()) != 0
            {
                return Err(AdapterError::Transient(
                    "future or unaligned Kraken OHLC update".to_owned(),
                ));
            }
            let bar = ClosedCandle {
                symbol,
                interval,
                open_time,
                close_time,
                open,
                high,
                low,
                close,
                volume,
            };
            crate::adapter::MarketIntegrity::validate_candle(&bar)?;
            let trades = item
                .get("trades")
                .map(|value| {
                    value.as_u64().ok_or_else(|| {
                        AdapterError::Transient("invalid Kraken OHLC trade count".into())
                    })
                })
                .transpose()?;
            if trades.is_some_and(|n| (n == 0) != volume.is_zero()) {
                return Err(AdapterError::Transient(
                    "inconsistent Kraken OHLC count and volume".into(),
                ));
            }
            // Empty intervals may warm REST history, never the WS decision path.
            if !volume.is_zero() {
                rows.push((PendingCandle { bar, trades }, explicit_closed));
            }
        }
        let mut out = Vec::with_capacity(rows.len());
        let mut pending = self
            .pending_candles
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut retired = self
            .last_retired_open_time
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        for (row, closed) in rows {
            let bar = &row.bar;
            let key = (bar.symbol.to_string(), bar.interval);
            if retired.get(&key).is_some_and(|lc| bar.open_time <= *lc) {
                continue;
            }
            if let Some(prev) = pending.get(&key) {
                if bar.open_time < prev.bar.open_time {
                    continue;
                }
                if bar.open_time == prev.bar.open_time {
                    if row.precedes(prev) {
                        continue;
                    }
                    if prev != &row && !prev.precedes(&row) {
                        tracing::warn!(symbol = %bar.symbol, interval = ?bar.interval, open = %bar.open_time,
                            "conflicting cumulative Kraken OHLC updates, skipping bucket");
                        pending.remove(&key);
                        retired.insert(key, bar.open_time);
                        continue;
                    }
                } else if !closed {
                    retired.insert(key.clone(), prev.bar.open_time);
                    out.push(candle_event(&prev.bar, true));
                }
            }
            out.push(candle_event(bar, closed));
            if closed {
                pending.remove(&key);
                retired.insert(key, bar.open_time);
            } else {
                pending.insert(key, row);
            }
        }
        Ok(out)
    }

    /// Fetch recent closed candles from Kraken's public REST `/0/public/OHLC`.
    pub async fn fetch_ohlc_backfill(
        &self,
        http: &crate::transport::PublicHttpClient,
        symbol: &Symbol,
        interval: CandleInterval,
        max_closed: usize,
    ) -> Result<Vec<crate::strategy::ClosedCandle>, AdapterError> {
        let url = self.backfill_url(symbol, interval, max_closed)?;
        let body = http.get_text(&url).await?;
        self.parse_ohlc_rest_json(symbol, interval, &body, max_closed)
    }

    fn backfill_url(
        &self,
        symbol: &Symbol,
        interval: CandleInterval,
        max_closed: usize,
    ) -> Result<String, AdapterError> {
        let capped = max_closed.saturating_add(2).min(KRAKEN_MAX_OHLC_CANDLES);
        let native = self.to_native_symbol(symbol)?.replace('/', "");
        let mins = interval.seconds() / 60;
        Ok(format!(
            "{KRAKEN_REST_BASE}/OHLC?pair={native}&interval={mins}&count={capped}"
        ))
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

fn matches_ohlc_pair(pair: &str, symbol: &Symbol) -> bool {
    // Construct exact identifiers from the request. X and Z can be part of
    // an asset name, so never trim prefixes from an arbitrary response key.
    fn legacy(asset: &str) -> &str {
        match asset {
            "BTC" => "XXBT",
            "ETH" => "XETH",
            "XRP" => "XXRP",
            "LTC" => "XLTC",
            "GBP" => "ZGBP",
            "USD" => "ZUSD",
            "EUR" => "ZEUR",
            "CAD" => "ZCAD",
            "JPY" => "ZJPY",
            other => other,
        }
    }
    let (base, quote) = (symbol.base(), symbol.quote());
    let native = asset_to_kraken(base);
    pair == symbol.as_str()
        || pair == format!("{native}/{quote}")
        || pair == format!("{base}{quote}")
        || pair == format!("{native}{quote}")
        || pair == format!("{}{}", legacy(base), legacy(quote))
}

#[derive(Debug)]
struct OhlcSeries {
    pair: String,
    rows: Vec<serde_json::Value>,
}

// Read entries directly so duplicate keys cannot collapse into one series.
impl<'de> Deserialize<'de> for OhlcSeries {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct SeriesVisitor;
        impl<'de> serde::de::Visitor<'de> for SeriesVisitor {
            type Value = OhlcSeries;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("one Kraken OHLC series and optional last cursor")
            }

            fn visit_map<M: serde::de::MapAccess<'de>>(
                self,
                mut map: M,
            ) -> Result<Self::Value, M::Error> {
                use serde::de::Error;
                let mut series = None;
                let mut seen_last = false;
                while let Some(pair) = map.next_key::<String>()? {
                    if pair == "last" {
                        if seen_last {
                            return Err(M::Error::duplicate_field("last"));
                        }
                        map.next_value::<u64>()?;
                        seen_last = true;
                    } else if series.is_some() {
                        return Err(M::Error::custom("multiple Kraken OHLC series"));
                    } else {
                        series = Some(OhlcSeries {
                            pair,
                            rows: map.next_value()?,
                        });
                    }
                }
                series.ok_or_else(|| M::Error::custom("missing Kraken OHLC series"))
            }
        }
        deserializer.deserialize_map(SeriesVisitor)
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
        .or_else(|_| Decimal::from_scientific(raw))
        .map_err(|e| AdapterError::Transient(format!("invalid kraken decimal {raw}: {e}")))
}

#[derive(Debug, Deserialize)]
struct KrakenWsEnvelope {
    channel: Option<String>,
    #[serde(rename = "type")]
    msg_type: Option<String>,
    method: Option<String>,
    success: Option<bool>,
    error: Option<String>,
    data: Option<Vec<serde_json::Value>>,
}

#[derive(Debug, Deserialize)]
struct KrakenRawBookEnvelope {
    data: Option<Vec<KrakenRawBookItem>>,
}

#[derive(Debug, Deserialize)]
struct KrakenRawBookItem {
    symbol: Option<String>,
    timestamp: Option<String>,
    bids: Option<Vec<KrakenRawBookLevel>>,
    asks: Option<Vec<KrakenRawBookLevel>>,
    checksum: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct KrakenRawBookLevel {
    price: Box<serde_json::value::RawValue>,
    qty: Box<serde_json::value::RawValue>,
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
        let pairs: Vec<String> = symbols.iter().map(Self::ws_v2_symbol).collect();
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
        if let Some(iv) = intervals.iter().min_by_key(|iv| iv.seconds()) {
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

    fn reset_session(&self) {
        self.books.lock().unwrap_or_else(|e| e.into_inner()).clear();
        self.pending_candles
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }

    fn parse_ws_message(&self, raw: &str) -> Result<Vec<MarketEvent>, AdapterError> {
        // Untimed offline replay has no external receipt cutoff.
        self.parse_ws_message_at(raw, DateTime::<Utc>::MAX_UTC)
    }

    fn parse_ws_message_at(
        &self,
        raw: &str,
        received: DateTime<Utc>,
    ) -> Result<Vec<MarketEvent>, AdapterError> {
        let env: KrakenWsEnvelope = serde_json::from_str(raw)
            .map_err(|e| AdapterError::Transient(format!("invalid kraken json: {e}")))?;

        if env.success == Some(false) || env.error.is_some() {
            return Err(AdapterError::Transient(format!(
                "kraken ws error: {}",
                env.error.unwrap_or_else(|| "request rejected".to_owned())
            )));
        }

        if env.method.as_deref() == Some("pong") || env.channel.as_deref() == Some("heartbeat") {
            return Ok(vec![MarketEvent::Heartbeat {
                timestamp: Utc::now(),
            }]);
        }

        let Some(channel) = env.channel.as_deref() else {
            return Ok(Vec::new());
        };
        if channel == "trade" && env.msg_type.as_deref() == Some("snapshot") {
            return Ok(Vec::new());
        }
        if channel == "book" {
            let book_env: KrakenRawBookEnvelope = serde_json::from_str(raw)
                .map_err(|e| AdapterError::Desync(format!("invalid kraken book json: {e}")))?;
            let mut out = Vec::new();
            let is_snap = env.msg_type.as_deref() == Some("snapshot");
            let depth = self.book_depth as usize;
            for item in book_env.data.unwrap_or_default() {
                let sym_str = item.symbol.as_deref().unwrap_or_default();
                let symbol = self.from_native_symbol(sym_str)?;
                // A timed book is evidence of executable depth. An incomplete
                // update invalidates continuity until a new snapshot arrives.
                if received != DateTime::<Utc>::MAX_UTC
                    && (item.timestamp.is_none() || item.checksum.is_none())
                {
                    return Err(AdapterError::Desync(
                        "Kraken book missing timestamp or checksum".into(),
                    ));
                }
                let ts = item
                    .timestamp
                    .as_deref()
                    .map(parse_ts)
                    .transpose()
                    .map_err(|_| AdapterError::Desync("invalid Kraken book timestamp".into()))?
                    .unwrap_or_else(Utc::now);
                let mut raw_bids = parse_raw_book_levels(item.bids.as_deref())?;
                let mut raw_asks = parse_raw_book_levels(item.asks.as_deref())?;

                {
                    let mut books = self.books.lock().unwrap_or_else(|e| e.into_inner());
                    if !is_snap && !books.contains_key(symbol.as_str()) {
                        continue;
                    }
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
                            raw_asks.push((k, String::new(), Decimal::ZERO, String::new()));
                        }
                    }
                    while book.bids.len() > depth {
                        if let Some(k) = book.bids.keys().next_back().copied() {
                            book.bids.remove(&k);
                            raw_bids.push((k.0, String::new(), Decimal::ZERO, String::new()));
                        }
                    }
                    if let Some(cs) = item.checksum {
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
                        let expected = u32::try_from(cs).map_err(|_| {
                            AdapterError::Desync("invalid Kraken checksum".to_owned())
                        })?;
                        if let Err(err) = Self::verify_book_checksum(&ask_refs, &bid_refs, expected)
                        {
                            books.remove(symbol.as_str());
                            return Err(err);
                        }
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
            return Ok(out);
        }

        let data = env.data.unwrap_or_default();
        if channel == "ohlc" {
            return self.parse_ws_ohlc(data, received);
        }
        let mut out = Vec::new();

        for item in data {
            match channel {
                "ticker" => {
                    let sym_str = item["symbol"].as_str().unwrap_or_default();
                    let symbol = self.from_native_symbol(sym_str)?;
                    let bid = parse_dec(item["bid"].to_string().trim_matches('"'))?;
                    let ask = parse_dec(item["ask"].to_string().trim_matches('"'))?;
                    let last = parse_dec(item["last"].to_string().trim_matches('"'))?;
                    let ts = match item["timestamp"].as_str() {
                        Some(raw) => parse_ts(raw)?,
                        None if received == DateTime::<Utc>::MAX_UTC => Utc::now(),
                        None => {
                            return Err(AdapterError::Transient(
                                "Kraken ticker missing timestamp".into(),
                            ))
                        }
                    };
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
                    let is_buyer_maker = match item["side"].as_str() {
                        Some("sell") => true,
                        Some("buy") => false,
                        _ => {
                            return Err(AdapterError::Transient(
                                "unknown Kraken trade side".to_owned(),
                            ))
                        }
                    };
                    out.push(MarketEvent::Trade {
                        symbol,
                        timestamp: ts,
                        price,
                        quantity,
                        is_buyer_maker,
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

fn parse_raw_book_token(
    raw: &serde_json::value::RawValue,
) -> Result<(Decimal, String), AdapterError> {
    let token = raw.get().trim().trim_matches('"');
    let dec = parse_dec(token)?;
    let text = if token.contains('e') || token.contains('E') {
        dec.to_string()
    } else {
        token.to_owned()
    };
    Ok((dec, text))
}

fn parse_raw_book_levels(
    arr: Option<&[KrakenRawBookLevel]>,
) -> Result<Vec<(Decimal, String, Decimal, String)>, AdapterError> {
    let Some(items) = arr else {
        return Ok(Vec::new());
    };
    let mut levels = Vec::with_capacity(items.len());
    for item in items {
        let (price, p_s) = parse_raw_book_token(&item.price)?;
        let (quantity, q_s) = parse_raw_book_token(&item.qty)?;
        if price <= Decimal::ZERO || quantity < Decimal::ZERO {
            return Err(AdapterError::Desync("invalid Kraken book level".to_owned()));
        }
        levels.push((price, p_s, quantity, q_s));
    }
    Ok(levels)
}

#[cfg(test)]
mod ohlc_tests {
    use super::*;

    const ROWS: &str =
        r#"[[0,"10","12","9","11","10","2",1],[3600,"11","14","10","13","12","3",2]]"#;

    fn parse(
        symbol: &str,
        fields: &str,
    ) -> Result<Vec<crate::strategy::ClosedCandle>, AdapterError> {
        KrakenAdapter::default().parse_ohlc_rest_json(
            &Symbol::parse(symbol).unwrap(),
            CandleInterval::H1,
            &format!(r#"{{"error":[],"result":{{{fields}}}}}"#),
            60,
        )
    }

    #[test]
    fn rejects_wrong_asset_or_quote() {
        for pair in ["XETHZGBP", "XXBTZUSD", "ETHGBP", "XBTUSD"] {
            assert!(
                parse("BTC/GBP", &format!(r#""{pair}":{ROWS}"#)).is_err(),
                "{pair}"
            );
        }
        assert!(parse("RP/USD", &format!(r#""XRPUSD":{ROWS}"#)).is_err());
    }

    #[test]
    fn rejects_ambiguous_or_invalid_results() {
        for extra in ["ETHGBP", "XXBTZGBP", "XBTGBP", "last"] {
            let fields = format!(r#""XBTGBP":{ROWS},"{extra}":{ROWS}"#);
            assert!(parse("BTC/GBP", &fields).is_err(), "{extra}");
        }
        for fields in [
            r#""last":3600"#,
            r#""XBTGBP":null"#,
            r#""XBTGBP":[],"extra":1"#,
        ] {
            assert!(parse("BTC/GBP", fields).is_err());
        }
    }

    #[test]
    fn trusted_pairs_exclude_uncommitted_tail() {
        for (symbol, key) in [
            ("BTC/GBP", "BTCGBP"),
            ("BTC/GBP", "XBTGBP"),
            ("BTC/GBP", "XXBTZGBP"),
            ("ETH/GBP", "XETHZGBP"),
            ("BTC/USD", "XXBTZUSD"),
            ("ETH/USD", "XETHZUSD"),
            ("SOL/USD", "SOLUSD"),
            ("XRP/USD", "XRPUSD"),
            ("XRP/USD", "XXRPZUSD"),
        ] {
            for last in ["", r#","last":3600"#] {
                let bars = parse(symbol, &format!(r#""{key}":{ROWS}{last}"#)).unwrap();
                assert_eq!(bars.len(), 1);
                assert_eq!(bars[0].symbol.as_str(), symbol);
                assert_eq!(bars[0].close, Decimal::from(11));
            }
        }
    }
}
