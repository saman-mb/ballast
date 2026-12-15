//! Explicit sterling conversions shared by sizing, risk and paper execution.

use crate::domain::Symbol;
use rust_decimal::prelude::ToPrimitive;
use rust_decimal::Decimal;
use std::collections::BTreeMap;

/// GBP per unit of each symbol's quote currency.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GbpFxRates {
    rates: BTreeMap<Symbol, Decimal>,
}

impl GbpFxRates {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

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

    /// Only GBP has an implicit exchange rate.
    #[must_use]
    pub fn rate(&self, symbol: &Symbol) -> Option<Decimal> {
        if symbol.quote() == "GBP" {
            Some(Decimal::ONE)
        } else {
            self.configured_rate(symbol)
        }
    }

    /// For callers that have already validated coverage at startup.
    #[must_use]
    pub fn gbp_per_quote_unit(&self, symbol: &Symbol) -> Decimal {
        self.rate(symbol).expect("missing GBP conversion rate")
    }

    #[must_use]
    pub fn to_gbp(&self, symbol: &Symbol, quote_notional: Decimal) -> Option<Decimal> {
        quote_notional.checked_mul(self.rate(symbol)?)
    }

    /// Round positive exposure up to whole pence. Missing FX or overflow
    /// returns `None` so the risk check can refuse the order.
    #[must_use]
    pub fn gbp_pence(&self, symbol: &Symbol, qty: Decimal, quote_price: Decimal) -> Option<i64> {
        self.to_gbp(symbol, qty.checked_mul(quote_price)?)?
            .checked_mul(Decimal::new(100, 0))?
            .ceil()
            .to_i64()
    }
}
