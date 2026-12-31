//! UTC-daily consistency performance report (JSON + Markdown) and 30-day rollup.
//!
//! Pure `Decimal` KPI math; zero binary floats.

use chrono::{NaiveDate, TimeZone, Utc};
use chrono_tz::Europe::London;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

mod decisions;
mod score;
pub use decisions::{decision_report, DecisionReport};
mod weekly;
pub use score::{weekly_score, WeeklyScore};
pub use weekly::{weekly_report, WeeklyReport};

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Attribution {
    pub fills: usize,
    pub closes: usize,
    pub wins: usize,
    pub fees_gbp: Decimal,
    pub slippage_gbp: Decimal,
    pub realized_pnl_gbp: Decimal,
    pub closed_pnl_gbp: Decimal,
    pub winning_pnl_gbp: Decimal,
    pub losing_pnl_gbp: Decimal,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelCoverage {
    pub total: u64,
    pub usable: u64,
}

impl ModelCoverage {
    pub fn sufficient(&self) -> bool {
        // A continuously running minute sampler should cover most intervals.
        self.total >= 1200
            && self.usable <= self.total
            && self.usable.saturating_mul(5) >= self.total.saturating_mul(4)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct MarkCoverage {
    pub opening_fresh: bool,
    pub closing_fresh: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DayAccounting {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub marks: Option<MarkCoverage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<ModelCoverage>,
    pub legacy: bool,
    pub totals: Attribution,
    pub maker_fills: usize,
    pub by_symbol: BTreeMap<String, Attribution>,
    pub by_strategy: BTreeMap<String, Attribution>,
    pub by_regime: BTreeMap<String, Attribution>,
    pub rejections: BTreeMap<String, usize>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DailyRecord {
    pub day: DailyDayInput,
    pub starting_equity_gbp: Decimal,
    pub ending_equity_gbp: Decimal,
    pub peak_equity_gbp: Decimal,
    pub accounting: Option<DayAccounting>,
}

impl DailyRecord {
    pub fn partial(&self, today: NaiveDate) -> bool {
        self.day.utc_date >= today
            || self.day.uptime_seconds != 86_400
            || self
                .accounting
                .as_ref()
                .and_then(|a| a.model.as_ref())
                .is_some_and(|c| !c.sufficient())
    }

    pub fn legacy(&self) -> bool {
        self.accounting.as_ref().is_none_or(|a| a.legacy)
    }

    pub fn active(&self) -> bool {
        self.day.trade_count > 0 || self.accounting.as_ref().is_some_and(|a| a.totals.fills > 0)
    }
}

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
        // Both components already reflect execution prices and fees.
        self.realized_pnl_gbp + self.unrealized_pnl_gbp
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
    pub partial: bool,
    pub legacy: bool,
    pub complete_days: usize,
    pub active_days: usize,
    pub partial_days: usize,
    pub legacy_days: usize,
    pub starting_equity_gbp: Option<Decimal>,
    pub ending_equity_gbp: Option<Decimal>,
    pub realized_pnl_gbp: Option<Decimal>,
    pub unrealized_pnl_gbp: Option<Decimal>,
    pub gross_edge_gbp: Decimal,
    pub fees_gbp: Decimal,
    pub slippage_gbp: Decimal,
    pub trade_count: usize,
    pub win_count: usize,
    pub attribution: Option<DayAccounting>,
    pub net_pnl_gbp: Decimal,
    pub net_pnl_after_fees_gbp: Decimal,
    pub estimated_api_cost_gbp: Decimal,
    pub net_pnl_after_api_cost_gbp: Decimal,
    pub fee_drag_pct: Decimal,
    pub trade_win_rate_pct: Decimal,
    pub green_days_all_pct: Decimal,
    pub green_days_active_pct: Decimal,
    pub flat_days: usize,
    pub green_days: usize,
    pub red_days: usize,
    pub profit_factor: Option<Decimal>,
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
    let mut worst_day = history
        .first()
        .map_or(Decimal::ZERO, DailyDayInput::net_pnl_after_api_cost_gbp);
    let mut previous: Option<NaiveDate> = None;
    let mut cur_streak = 0usize;
    let mut longest_red_streak = 0usize;

    for h in history {
        if previous.and_then(|d| d.succ_opt()) != Some(h.utc_date) {
            cur_streak = 0;
        }
        previous = Some(h.utc_date);
        let n = h.net_pnl_after_api_cost_gbp();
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

    let total_days = history.len().max(1);
    let green_days_all_pct =
        (Decimal::from(green as u64) * hundred / Decimal::from(total_days as u64)).round_dp(2);
    let green_days_active_pct = if active > 0 {
        (Decimal::from(green_active as u64) * hundred / Decimal::from(active as u64)).round_dp(2)
    } else {
        Decimal::ZERO
    };

    let profit_factor = gross_wins.checked_div(gross_losses).map(|v| v.round_dp(2));

    let net_expectancy_gbp = if day.trade_count > 0 {
        (net_pnl / Decimal::from(day.trade_count as u64)).round_dp(4)
    } else {
        Decimal::ZERO
    };

    let rolling_7d_net_gbp: Decimal = history
        .iter()
        .filter(|h| (0..7).contains(&(day.utc_date - h.utc_date).num_days()))
        .map(DailyDayInput::net_pnl_after_api_cost_gbp)
        .sum();

    let stale_feed_minutes =
        (Decimal::from(day.stale_feed_seconds) / Decimal::new(60, 0)).round_dp(2);
    let uptime_pct = (Decimal::from(day.uptime_seconds.min(86_400)) * hundred
        / Decimal::new(86_400, 0))
    .round_dp(2);

    DailyConsistencyReport {
        utc_date: day.utc_date.to_string(),
        london_date,
        partial: day.uptime_seconds != 86_400,
        legacy: false,
        complete_days: history.len(),
        active_days: active,
        partial_days: 0,
        legacy_days: 0,
        starting_equity_gbp: None,
        ending_equity_gbp: None,
        realized_pnl_gbp: Some(day.realized_pnl_gbp),
        unrealized_pnl_gbp: Some(day.unrealized_pnl_gbp),
        gross_edge_gbp: day.gross_edge_gbp,
        fees_gbp: day.fees_gbp,
        slippage_gbp: day.slippage_gbp,
        trade_count: day.trade_count,
        win_count: day.win_count,
        attribution: None,
        net_pnl_gbp: net_pnl,
        net_pnl_after_fees_gbp: day.net_pnl_after_fees_gbp(),
        estimated_api_cost_gbp: day.estimated_api_cost_gbp,
        net_pnl_after_api_cost_gbp: day.net_pnl_after_api_cost_gbp(),
        fee_drag_pct,
        trade_win_rate_pct,
        green_days_all_pct,
        green_days_active_pct,
        flat_days: flat,
        green_days: green,
        red_days: red,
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

/// The current mark is visible immediately. Only full, non-legacy UTC days
/// participate in the historical percentages and streaks.
pub fn daily_report(history: &[DailyRecord], today: NaiveDate) -> Option<DailyConsistencyReport> {
    let latest = history.last()?;
    let complete: Vec<_> = history
        .iter()
        .filter(|r| !r.partial(today) && !r.legacy())
        .map(|r| r.day.clone())
        .collect();
    let mut report = compute_report(&latest.day, &complete);
    let mut active = 0;
    let mut green_active = 0;
    let mut winning = Decimal::ZERO;
    let mut losing = Decimal::ZERO;
    for row in history.iter().filter(|r| !r.partial(today) && !r.legacy()) {
        if row.active() {
            active += 1;
            green_active += usize::from(row.day.net_pnl_after_api_cost_gbp() > Decimal::ZERO);
        }
        if let Some(a) = &row.accounting {
            winning += a.totals.winning_pnl_gbp;
            losing -= a.totals.losing_pnl_gbp;
        }
    }
    report.active_days = active;
    report.green_days_active_pct = weekly::percentage(green_active, active).unwrap_or_default();
    report.profit_factor = winning.checked_div(losing).map(|v| v.round_dp(2));
    report.partial = latest.partial(today);
    report.legacy = latest.legacy();
    report.legacy_days = history.iter().filter(|r| r.legacy()).count();
    report.partial_days = history.len() - report.legacy_days - complete.len();
    report.starting_equity_gbp = Some(latest.starting_equity_gbp);
    report.ending_equity_gbp = Some(latest.ending_equity_gbp);
    report.attribution = latest.accounting.clone();
    if latest.legacy() {
        report.realized_pnl_gbp = None;
        report.unrealized_pnl_gbp = None;
    } else if let Some(a) = &latest.accounting {
        if a.totals.closes > 0 {
            report.net_expectancy_gbp =
                (a.totals.closed_pnl_gbp / Decimal::from(a.totals.closes as u64)).round_dp(4);
        }
    }
    Some(report)
}

#[must_use]
pub fn render_markdown(r: &DailyConsistencyReport) -> String {
    let status = if r.legacy {
        "Legacy data with incomplete attribution"
    } else if r.partial {
        "Partial UTC day"
    } else {
        "Complete UTC day"
    };
    let breakdown = match (r.realized_pnl_gbp, r.unrealized_pnl_gbp) {
        (Some(realized), Some(unrealized)) => format!(
            "- **Realized PnL** £{realized}\n- **Change in unrealized PnL** £{unrealized}\n\
             - **Closed trades** {} with {} wins\n",
            r.trade_count, r.win_count
        ),
        _ => String::new(),
    };
    format!(
        "# Ballast Daily Consistency Report ({} UTC / {} London)\n\n\
         {status}. History includes {} complete days and excludes {} partial and {} legacy days.\n\n\
         {breakdown}\
         - **Net PnL (after fees)** £{}\n\
         - **Fees and slippage already included** £{} and £{}\n\
         - **Estimated API Cost** £{}\n\
         - **Net PnL (after API cost)** £{}\n\
         - **Fee drag** {}%\n\
         - **Green days, all and active** {}% and {}% with {} flat days\n\
         - **Profit factor** {}\n\
         - **Worst day** £{}\n\
         - **Longest red streak** {}\n\
         - **Seven-day rolling net** £{}\n\
         - **Uptime** {}% with {} stale minutes\n\
         - **Cost gate rejections, halts and profit locks** {} / {} / {}\n",
        r.utc_date, r.london_date, r.complete_days, r.partial_days, r.legacy_days,
        r.net_pnl_after_fees_gbp, r.fees_gbp, r.slippage_gbp,
        r.estimated_api_cost_gbp, r.net_pnl_after_api_cost_gbp, r.fee_drag_pct,
        r.green_days_all_pct, r.green_days_active_pct, r.flat_days,
        r.profit_factor.map_or_else(|| "unavailable".into(), |v| v.to_string()),
        r.worst_day_gbp, r.longest_red_streak, r.rolling_7d_net_gbp,
        r.uptime_pct, r.stale_feed_minutes, r.cost_gate_rejections,
        r.halt_events, r.profit_lock_events,
    )
}
