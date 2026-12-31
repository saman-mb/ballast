//! Regime router with hysteresis and minimum dwell time.

use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Regime {
    Trend,
    Range,
    Chaos,
    Illiquid,
    Stale,
}

impl Regime {
    #[must_use]
    pub const fn allows_new_entries(self) -> bool {
        matches!(self, Self::Trend | Self::Range)
    }
}

#[derive(Debug, Clone)]
pub struct RegimeRouter {
    current: Regime,
    bars_in_state: usize,
    pub min_dwell_bars: usize,
    pub trend_adx_enter: Decimal,
    pub trend_adx_exit: Decimal,
    pub chaos_atr_pct_enter: Decimal,
    pub illiquid_spread_bps: Decimal,
}

impl Default for RegimeRouter {
    fn default() -> Self {
        Self {
            current: Regime::Range,
            bars_in_state: 0,
            min_dwell_bars: 3,
            trend_adx_enter: Decimal::new(25, 0),
            trend_adx_exit: Decimal::new(20, 0),
            chaos_atr_pct_enter: Decimal::new(500, 0), // 5%
            illiquid_spread_bps: Decimal::new(100, 0), // 100 bps
        }
    }
}

impl RegimeRouter {
    #[must_use]
    pub const fn current(&self) -> Regime {
        self.current
    }

    pub fn update(
        &mut self,
        adx: Decimal,
        atr_bps: Decimal,
        spread_bps: Decimal,
        feed_stale: bool,
    ) -> Regime {
        self.update_with_optional_spread(adx, atr_bps, Some(spread_bps), feed_stale)
    }

    pub(crate) fn update_with_optional_spread(
        &mut self,
        adx: Decimal,
        atr_bps: Decimal,
        spread_bps: Option<Decimal>,
        feed_stale: bool,
    ) -> Regime {
        if feed_stale {
            self.current = Regime::Stale;
            self.bars_in_state = 0;
            return self.current;
        }
        // Missing pricing cannot establish illiquidity or count as recovery
        // from it. Only fresh observations advance an existing liquidity dwell.
        if self.current == Regime::Illiquid && spread_bps.is_none() {
            return self.current;
        }
        if spread_bps.is_some_and(|spread| spread >= self.illiquid_spread_bps) {
            self.current = Regime::Illiquid;
            self.bars_in_state = 0;
            return self.current;
        }
        if atr_bps >= self.chaos_atr_pct_enter {
            self.current = Regime::Chaos;
            self.bars_in_state = 0;
            return self.current;
        }

        self.bars_in_state += 1;
        if self.bars_in_state < self.min_dwell_bars {
            return self.current;
        }

        let next = match self.current {
            Regime::Trend => {
                if adx < self.trend_adx_exit {
                    Regime::Range
                } else {
                    Regime::Trend
                }
            }
            Regime::Range | Regime::Chaos | Regime::Illiquid | Regime::Stale => {
                if adx >= self.trend_adx_enter {
                    Regime::Trend
                } else {
                    Regime::Range
                }
            }
        };

        if next != self.current {
            self.current = next;
            self.bars_in_state = 0;
        }
        self.current
    }
}
