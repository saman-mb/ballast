//! GBP quote-currency conversion for non-GBP symbols.
//!
//! Exposure and signal sizing are always expressed in GBP. Symbols quoted in
//! another currency (e.g. `SOL/USD`) convert through a GBP-per-quote-unit rate
//! so a $150 position never counts as £150. GBP-quoted symbols, unknown
//! symbols, and missing or invalid entries all convert 1:1 (identity), never
//! to zero.

use crate::domain::Symbol;
use rust_decimal::prelude::ToPrimitive;
use rust_decimal::Decimal;
use std::collections::BTreeMap;

/// Per-symbol GBP-per-quote-unit rates with identity fallback.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GbpFxRates {
    rates: BTreeMap<Symbol, Decimal>,
}

impl GbpFxRates {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Set the GBP-per-quote-unit rate for `symbol`.
    pub fn set(&mut self, symbol: Symbol, gbp_per_quote_unit: Decimal) {
        self.rates.insert(symbol, gbp_per_quote_unit);
    }

    /// Explicit strictly-positive rate configured for `symbol`, if any.
    #[must_use]
    pub fn configured_rate(&self, symbol: &Symbol) -> Option<Decimal> {
        self.rates
            .get(symbol)
            .copied()
            .filter(|r| *r > Decimal::ZERO)
    }

    /// GBP per one quote-currency unit of `symbol` (`Decimal::ONE` unless a
    /// strictly positive rate is configured).
    #[must_use]
    pub fn gbp_per_quote_unit(&self, symbol: &Symbol) -> Decimal {
        self.configured_rate(symbol).unwrap_or(Decimal::ONE)
    }

    /// Convert a quote-currency notional to GBP.
    #[must_use]
    pub fn to_gbp(&self, symbol: &Symbol, quote_notional: Decimal) -> Decimal {
        quote_notional * self.gbp_per_quote_unit(symbol)
    }

    /// GBP notional of `qty * quote_price` in integer pence for the risk
    /// exposure snapshot. `None` on overflow; callers must refuse the order.
    #[must_use]
    pub fn gbp_pence(&self, symbol: &Symbol, qty: Decimal, quote_price: Decimal) -> Option<i64> {
        qty.checked_mul(quote_price)?
            .checked_mul(self.gbp_per_quote_unit(symbol))?
            .checked_mul(Decimal::new(100, 0))
            .and_then(|d| d.to_i64())
    }
}
