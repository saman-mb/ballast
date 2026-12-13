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
use std::str::FromStr;
use std::time::Duration;

pub const BINANCE_WS_URL: &str = "wss://data-stream.binance.vision/stream";
pub const BINANCE_REST_BASE: &str = "https://data-api.binance.vision/api/v3";
pub const BINANCE_PING_INTERVAL_SECS: u64 = 20;
pub const BINANCE_MAX_SESSION_HOURS: u64 = 24;
pub const BINANCE_MAX_OUTBOUND_MSGS_PER_SEC: u32 = 5;

#[derive(Debug, Default, Clone)]
pub struct BinanceAdapter {
    pub last_update_id: Option<u64>,
}

impl BinanceAdapter {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            last_update_id: None,
        }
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
    pub fn check_depth_sequence(&mut self, first_u: u64, final_u: u64) -> Result<(), AdapterError> {
        if let Some(prev) = self.last_update_id {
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
        if symbol.quote() == "GBP" {
            return Err(AdapterError::Unsupported(
                "binance public data has no GBP pairs".to_owned(),
            ));
        }
        Ok(format!("{}{}", symbol.base(), symbol.quote()).to_lowercase())
    }

    fn from_native_symbol(&self, native: &str) -> Result<Symbol, AdapterError> {
        let up = native.to_ascii_uppercase();
        if let Some(base) = up.strip_suffix("USDT") {
            return Symbol::parse(&format!("{base}/USDT"))
                .map_err(|_| AdapterError::Unsupported(format!("invalid symbol: {native}")));
        }
        if let Some(base) = up.strip_suffix("USD") {
            return Symbol::parse(&format!("{base}/USD"))
                .map_err(|_| AdapterError::Unsupported(format!("invalid symbol: {native}")));
        }
        Err(AdapterError::Unsupported(format!(
            "unsupported binance quote in {native}"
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

    fn parse_ws_message(&self, raw: &str) -> Result<Vec<MarketEvent>, AdapterError> {
        let msg: BinanceCombined = serde_json::from_str(raw)
            .map_err(|e| AdapterError::Transient(format!("invalid binance json: {e}")))?;

        if msg.event.as_deref() == Some("serverShutdown") {
            return Err(AdapterError::Transient("binance serverShutdown".to_owned()));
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
                    is_buyer_maker: data["m"].as_bool().unwrap_or(false),
                }])
            }
            "kline" => {
                let k = &data["k"];
                let sym = self.from_native_symbol(k["s"].as_str().unwrap_or_default())?;
                let open_time = parse_ms(k["t"].as_i64().unwrap_or(0))?;
                let close_time = parse_ms(k["T"].as_i64().unwrap_or(0))?;
                let interval = match k["i"].as_str().unwrap_or("5m") {
                    "1m" => CandleInterval::M1,
                    "5m" => CandleInterval::M5,
                    "15m" => CandleInterval::M15,
                    "1h" => CandleInterval::H1,
                    "4h" => CandleInterval::H4,
                    "1d" => CandleInterval::D1,
                    _ => CandleInterval::M5,
                };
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
                let seq = data["u"].as_u64().unwrap_or(0);
                Ok(vec![MarketEvent::BookDelta {
                    symbol: sym,
                    timestamp: ts,
                    bids,
                    asks,
                    sequence: seq,
                }])
            }
            _ => {
                let _ = msg.stream;
                Ok(Vec::new())
            }
        }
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
                out.push(InstrumentMeta {
                    symbol,
                    order_min: Decimal::new(1, 5),
                    cost_min: Decimal::new(10, 0),
                    tick_decimals: 2,
                    lot_decimals: 5,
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
