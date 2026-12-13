//! Fixture-replay mock adapter for contract and integration tests.

use crate::adapter::{AdapterError, Capabilities, MarketDataAdapter, QuotePolicy};
use crate::domain::{CandleInterval, InstrumentMeta, MarketEvent, Symbol};
use crate::signal::Venue;

/// Deterministic mock adapter that parses JSON-serialized [`MarketEvent`] frames.
#[derive(Debug, Default, Clone)]
pub struct FixtureMockAdapter {
    pub name_override: &'static str,
}

impl FixtureMockAdapter {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            name_override: "mock",
        }
    }

    #[must_use]
    pub const fn with_name(name: &'static str) -> Self {
        Self {
            name_override: name,
        }
    }
}

impl MarketDataAdapter for FixtureMockAdapter {
    fn name(&self) -> &'static str {
        self.name_override
    }

    fn venue(&self) -> Venue {
        Venue::Paper
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            has_gbp_pairs: true,
            quote_policy: QuotePolicy::GbpAndUsd,
            supports_l2_checksum: false,
            supports_rest_backfill: true,
            max_candles_per_request: 500,
            max_outbound_msgs_per_sec: 10,
        }
    }

    fn ws_url(&self) -> &'static str {
        "ws://127.0.0.1:0/mock"
    }

    fn to_native_symbol(&self, symbol: &Symbol) -> Result<String, AdapterError> {
        Ok(symbol.as_str().to_owned())
    }

    fn from_native_symbol(&self, native: &str) -> Result<Symbol, AdapterError> {
        Symbol::parse(native)
            .map_err(|_| AdapterError::Unsupported(format!("invalid symbol: {native}")))
    }

    fn subscribe_messages(
        &self,
        symbols: &[Symbol],
        intervals: &[CandleInterval],
    ) -> Result<Vec<String>, AdapterError> {
        let syms: Vec<&str> = symbols.iter().map(Symbol::as_str).collect();
        let ivs: Vec<String> = intervals
            .iter()
            .map(|i| format!("{}s", i.seconds()))
            .collect();
        Ok(vec![serde_json::json!({
            "op": "subscribe",
            "symbols": syms,
            "intervals": ivs,
        })
        .to_string()])
    }

    fn parse_ws_message(&self, raw: &str) -> Result<Vec<MarketEvent>, AdapterError> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Ok(Vec::new());
        }
        if trimmed.starts_with('[') {
            serde_json::from_str::<Vec<MarketEvent>>(trimmed)
                .map_err(|e| AdapterError::Transient(format!("malformed mock array: {e}")))
        } else {
            let ev = serde_json::from_str::<MarketEvent>(trimmed)
                .map_err(|e| AdapterError::Transient(format!("malformed mock event: {e}")))?;
            Ok(vec![ev])
        }
    }

    fn parse_instrument_meta(&self, raw_json: &str) -> Result<Vec<InstrumentMeta>, AdapterError> {
        serde_json::from_str::<Vec<InstrumentMeta>>(raw_json)
            .map_err(|e| AdapterError::Transient(format!("malformed instrument meta: {e}")))
    }
}
