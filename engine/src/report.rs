//! UTC-daily consistency performance report (JSON + Markdown) and 30-day rollup.
//!
//! Pure `Decimal` KPI math; zero binary floats.

use chrono::{NaiveDate, TimeZone, Utc};
use chrono_tz::Europe::London;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DailyDayInput {
    pub utc_date: NaiveDate,
    pub realized_pnl_gbp: Decimal,
    pub unrealized_pnl_gbp: Decimal,
    pub gross_edge_gbp: Decimal,
    pub fees_gbp: Decimal,
    pub slippage_gbp: Decimal,
    pub trade_count: usize,
    pub win_count: usize,
    pub max_intraday_drawdown_bps: i64,
    pub cost_gate_rejections: usize,
    pub stale_feed_seconds: u64,
    pub uptime_seconds: u64,
    pub halt_events: usize,
    pub profit_lock_events: usize,
    pub regime_seconds: BTreeMap<String, u64>,
    /// Reporting-only estimated model API spend attributed to this account.
    pub estimated_api_cost_gbp: Decimal,
}

impl DailyDayInput {
    #[must_use]
    pub fn net_pnl_gbp(&self) -> Decimal {
        self.realized_pnl_gbp + self.unrealized_pnl_gbp - self.fees_gbp - self.slippage_gbp
    }

    #[must_use]
    pub fn net_pnl_after_fees_gbp(&self) -> Decimal {
        self.net_pnl_gbp()
    }

    #[must_use]
    pub fn net_pnl_after_api_cost_gbp(&self) -> Decimal {
        self.net_pnl_gbp() - self.estimated_api_cost_gbp
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DailyConsistencyReport {
    pub utc_date: String,
    pub london_date: String,
    pub net_pnl_gbp: Decimal,
    pub net_pnl_after_fees_gbp: Decimal,
    pub estimated_api_cost_gbp: Decimal,
    pub net_pnl_after_api_cost_gbp: Decimal,
    pub fee_drag_pct: Decimal,
    pub trade_win_rate_pct: Decimal,
    pub green_days_all_pct: Decimal,
    pub green_days_active_pct: Decimal,
    pub flat_days: usize,
    pub profit_factor: Decimal,
    pub net_expectancy_gbp: Decimal,
    pub max_intraday_drawdown_bps: i64,
    pub worst_day_gbp: Decimal,
    pub longest_red_streak: usize,
    pub rolling_7d_net_gbp: Decimal,
    pub cost_gate_rejections: usize,
    pub stale_feed_minutes: Decimal,
    pub uptime_pct: Decimal,
    pub halt_events: usize,
    pub profit_lock_events: usize,
}

#[must_use]
pub fn compute_report(day: &DailyDayInput, history: &[DailyDayInput]) -> DailyConsistencyReport {
    let dt_utc = Utc.from_utc_datetime(&day.utc_date.and_hms_opt(12, 0, 0).unwrap());
    let london_date = dt_utc.with_timezone(&London).date_naive().to_string();

    let net_pnl = day.net_pnl_gbp();
    let hundred = Decimal::new(100, 0);

    let fee_drag_pct = if day.gross_edge_gbp > Decimal::ZERO {
        ((day.fees_gbp + day.slippage_gbp) * hundred / day.gross_edge_gbp).round_dp(2)
    } else {
        Decimal::ZERO
    };

    let trade_win_rate_pct = if day.trade_count > 0 {
        (Decimal::from(day.win_count as u64) * hundred / Decimal::from(day.trade_count as u64))
            .round_dp(2)
    } else {
        Decimal::ZERO
    };

    let mut green = 0usize;
    let mut green_active = 0usize;
    let mut red = 0usize;
    let mut flat = 0usize;
    let mut active = 0usize;
    let mut gross_wins = Decimal::ZERO;
    let mut gross_losses = Decimal::ZERO;
    let mut worst_day = Decimal::ZERO;
    let mut cur_streak = 0usize;
    let mut longest_red_streak = 0usize;

    for h in history {
        let n = h.net_pnl_gbp();
        if h.trade_count > 0 {
            active += 1;
        }
        if n > Decimal::ZERO {
            green += 1;
            if h.trade_count > 0 {
                green_active += 1;
            }
            gross_wins += n;
            cur_streak = 0;
        } else if n < Decimal::ZERO {
            red += 1;
            gross_losses += -n;
            cur_streak += 1;
            longest_red_streak = longest_red_streak.max(cur_streak);
        } else {
            flat += 1;
            cur_streak = 0;
        }
        if n < worst_day {
            worst_day = n;
        }
    }
    let _ = red;

    let total_days = history.len().max(1);
    let green_days_all_pct =
        (Decimal::from(green as u64) * hundred / Decimal::from(total_days as u64)).round_dp(2);
    let green_days_active_pct = if active > 0 {
        (Decimal::from(green_active as u64) * hundred / Decimal::from(active as u64)).round_dp(2)
    } else {
        Decimal::ZERO
    };

    let profit_factor = if gross_losses > Decimal::ZERO {
        (gross_wins / gross_losses).round_dp(2)
    } else if gross_wins > Decimal::ZERO {
        Decimal::new(999, 0)
    } else {
        Decimal::ZERO
    };

    let net_expectancy_gbp = if day.trade_count > 0 {
        (net_pnl / Decimal::from(day.trade_count as u64)).round_dp(4)
    } else {
        Decimal::ZERO
    };

    let rolling_7d_net_gbp: Decimal = history
        .iter()
        .rev()
        .take(7)
        .map(DailyDayInput::net_pnl_gbp)
        .sum();

    let stale_feed_minutes =
        (Decimal::from(day.stale_feed_seconds) / Decimal::new(60, 0)).round_dp(2);
    let uptime_pct = (Decimal::from(day.uptime_seconds.min(86_400)) * hundred
        / Decimal::new(86_400, 0))
    .round_dp(2);

    DailyConsistencyReport {
        utc_date: day.utc_date.to_string(),
        london_date,
        net_pnl_gbp: net_pnl,
        net_pnl_after_fees_gbp: day.net_pnl_after_fees_gbp(),
        estimated_api_cost_gbp: day.estimated_api_cost_gbp,
        net_pnl_after_api_cost_gbp: day.net_pnl_after_api_cost_gbp(),
        fee_drag_pct,
        trade_win_rate_pct,
        green_days_all_pct,
        green_days_active_pct,
        flat_days: flat,
        profit_factor,
        net_expectancy_gbp,
        max_intraday_drawdown_bps: day.max_intraday_drawdown_bps,
        worst_day_gbp: worst_day,
        longest_red_streak,
        rolling_7d_net_gbp,
        cost_gate_rejections: day.cost_gate_rejections,
        stale_feed_minutes,
        uptime_pct,
        halt_events: day.halt_events,
        profit_lock_events: day.profit_lock_events,
    }
}

#[must_use]
pub fn render_markdown(r: &DailyConsistencyReport) -> String {
    format!(
        "# Ballast Daily Consistency Report ({} UTC / {} London)\n\n\
         - **Net PnL (after fees):** £{}\n\
         - **Estimated API Cost:** £{}\n\
         - **Net PnL (after API cost):** £{}\n\
         - **Fee Drag:** {}%\n\
         - **Green Days (All / Active):** {}% / {}% (Flat days: {})\n\
         - **Profit Factor:** {}\n\
         - **Worst Day:** £{}\n\
         - **Longest Red Streak:** {}\n\
         - **7d Rolling Net:** £{}\n\
         - **Uptime:** {}% (Stale: {} min)\n\
         - **Cost Gate Rejections / Halts / Profit Locks:** {} / {} / {}\n",
        r.utc_date,
        r.london_date,
        r.net_pnl_after_fees_gbp,
        r.estimated_api_cost_gbp,
        r.net_pnl_after_api_cost_gbp,
        r.fee_drag_pct,
        r.green_days_all_pct,
        r.green_days_active_pct,
        r.flat_days,
        r.profit_factor,
        r.worst_day_gbp,
        r.longest_red_streak,
        r.rolling_7d_net_gbp,
        r.uptime_pct,
        r.stale_feed_minutes,
        r.cost_gate_rejections,
        r.halt_events,
        r.profit_lock_events,
    )
}
