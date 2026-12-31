//! Calendar-aligned UTC analytics. A cohort needs both slots on every day.
//! Partial weeks remain visible, but never enter summaries or comparisons.
use super::DailyRecord;
use crate::{LedgerError, PaperLedger};
use chrono::{Datelike, Duration, NaiveDate};
use rust_decimal::{prelude::ToPrimitive, Decimal};
use serde::Serialize;
use std::collections::BTreeMap;

#[derive(Default, Serialize)]
pub struct WeeklyReport {
    pub accounts: BTreeMap<String, Summary>,
    pub cohorts: BTreeMap<String, Summary>,
    pub comparisons: BTreeMap<String, Comparison>,
    pub layer_comparisons: BTreeMap<String, Comparison>,
}

#[derive(Default, Serialize)]
pub struct Summary {
    pub weeks: Vec<Week>,
    pub complete_weeks: usize,
    pub incomplete_weeks: usize,
    pub active_weeks: usize,
    pub green_weeks: usize,
    pub flat_weeks: usize,
    pub red_weeks: usize,
    pub green_active_weeks: usize,
    pub green_weeks_pct: Option<Decimal>,
    pub green_active_weeks_pct: Option<Decimal>,
    pub current_green_streak: usize,
    pub current_red_streak: usize,
    pub longest_green_streak: usize,
    pub longest_red_streak: usize,
    pub worst_week_gbp: Option<Decimal>,
    pub max_drawdown_bps: i64,
    #[serde(flatten)]
    pub totals: Totals,
}

#[derive(Default, Serialize)]
pub struct Week {
    pub monday_utc: NaiveDate,
    pub sunday_utc: NaiveDate,
    pub complete: bool,
    pub active: bool,
    pub missing_days: Vec<NaiveDate>,
    pub legacy_days: Vec<NaiveDate>,
    pub partial_days: Vec<NaiveDate>,
    pub model_observations: u64,
    pub usable_model_observations: u64,
    pub discontinuous_days: Vec<NaiveDate>,
    pub max_drawdown_bps: i64,
    pub max_intraday_drawdown_bps: Option<i64>,
    pub outcome: Option<&'static str>,
    #[serde(flatten)]
    pub totals: Totals,
}

#[derive(Default, Serialize)]
pub struct Totals {
    pub net_pnl_after_fees_gbp: Decimal,
    pub estimated_api_cost_gbp: Decimal,
    pub net_pnl_after_api_cost_gbp: Decimal,
    pub fees_gbp: Decimal,
    pub slippage_gbp: Decimal,
    pub trade_count: usize,
    pub win_count: usize,
    pub cost_gate_rejections: usize,
    pub stale_feed_seconds: u64,
    pub uptime_seconds: u64,
}

impl Totals {
    fn add(&mut self, other: &Self) {
        self.net_pnl_after_fees_gbp += other.net_pnl_after_fees_gbp;
        self.estimated_api_cost_gbp += other.estimated_api_cost_gbp;
        self.net_pnl_after_api_cost_gbp += other.net_pnl_after_api_cost_gbp;
        self.fees_gbp += other.fees_gbp;
        self.slippage_gbp += other.slippage_gbp;
        self.trade_count += other.trade_count;
        self.win_count += other.win_count;
        self.cost_gate_rejections += other.cost_gate_rejections;
        self.stale_feed_seconds += other.stale_feed_seconds;
        self.uptime_seconds += other.uptime_seconds;
    }
}

#[derive(Default, Serialize)]
pub struct Comparison {
    pub control: String,
    pub matched_weeks: usize,
    pub matched_mondays: Vec<NaiveDate>,
    pub outperforming_weeks: usize,
    pub control_after_costs_gbp: Decimal,
    pub candidate_after_costs_gbp: Decimal,
    pub delta_after_costs_gbp: Decimal,
}

fn compare(control: &str, baseline: &Summary, candidate: &Summary) -> Comparison {
    let mut result = Comparison {
        control: control.into(),
        ..Default::default()
    };
    let controls: BTreeMap<_, _> = baseline
        .weeks
        .iter()
        .filter(|w| w.complete)
        .map(|w| (w.monday_utc, w.totals.net_pnl_after_api_cost_gbp))
        .collect();
    for week in candidate.weeks.iter().filter(|w| w.complete) {
        let Some(&base) = controls.get(&week.monday_utc) else {
            continue;
        };
        let net = week.totals.net_pnl_after_api_cost_gbp;
        result.matched_mondays.push(week.monday_utc);
        result.control_after_costs_gbp += base;
        result.candidate_after_costs_gbp += net;
        result.outperforming_weeks += usize::from(net > base);
    }
    result.matched_weeks = result.matched_mondays.len();
    result.delta_after_costs_gbp =
        result.candidate_after_costs_gbp - result.control_after_costs_gbp;
    result
}

type Calendar = BTreeMap<NaiveDate, DailyRecord>;

/// Read all inputs within one snapshot, including when the daemon is writing.
pub fn weekly_report(
    ledger: &PaperLedger,
    account: Option<&str>,
    today: NaiveDate,
) -> Result<WeeklyReport, LedgerError> {
    let snapshot = ledger.transaction()?;
    let mut report = WeeklyReport::default();
    let mut calendars = BTreeMap::new();
    for name in ledger.daily_accounts()? {
        let days: Calendar = ledger
            .load_daily_records(&name, usize::MAX)?
            .into_iter()
            .map(|r| (r.day.utc_date, r))
            .collect();
        report
            .accounts
            .insert(name.clone(), summarize(&[&days], today)?);
        calendars.insert(name, days);
    }
    snapshot.commit()?;
    for (cohort, a, b) in [
        ("control", "strategy_a", "strategy_b"),
        ("regime", "regime_a", "regime_b"),
        ("news", "news_a", "news_b"),
        ("macro", "macro_a", "macro_b"),
        ("local_model", "local_model_a", "local_model_b"),
        ("shadow", "strategy_a_shadow", "strategy_b_shadow"),
    ] {
        if let (Some(left), Some(right)) = (calendars.get(a), calendars.get(b)) {
            let combined = summarize(&[left, right], today)?;
            if let Some(base) = report.cohorts.get("control") {
                report
                    .comparisons
                    .insert(cohort.into(), compare("control", base, &combined));
            }
            report.cohorts.insert(cohort.into(), combined);
        }
        if cohort != "control" {
            for (name, control) in [(a, "strategy_a"), (b, "strategy_b")] {
                if let (Some(base), Some(candidate)) =
                    (report.accounts.get(control), report.accounts.get(name))
                {
                    report
                        .comparisons
                        .insert(name.into(), compare(control, base, candidate));
                }
            }
        }
    }
    if account.is_none() {
        for (layer, prior) in [
            ("regime", "control"),
            ("news", "regime"),
            ("macro", "news"),
            ("local_model", "macro"),
        ] {
            if let (Some(base), Some(next)) = (report.cohorts.get(prior), report.cohorts.get(layer))
            {
                report
                    .layer_comparisons
                    .insert(layer.into(), compare(prior, base, next));
            }
        }
    }
    if let Some(name) = account {
        report.accounts.retain(|k, _| k == name);
        report.cohorts.clear();
        report.comparisons.retain(|k, _| k == name);
    }
    Ok(report)
}

fn summarize(calendars: &[&Calendar], today: NaiveDate) -> Result<Summary, LedgerError> {
    let mut summary = Summary::default();
    let dates = calendars.iter().flat_map(|c| c.keys()).copied();
    let Some(first) = dates.clone().min() else {
        return Ok(summary);
    };
    let last = dates.max().unwrap_or(first);
    let mut monday = first
        .checked_sub_signed(Duration::days(
            first.weekday().num_days_from_monday().into(),
        ))
        .ok_or_else(|| LedgerError::InvalidSnapshot(first.to_string()))?;
    while monday <= last {
        let sunday = monday
            .checked_add_signed(Duration::days(6))
            .ok_or_else(|| LedgerError::InvalidSnapshot(monday.to_string()))?;
        let week = week_between(calendars, monday, sunday, today);
        summary.include(week);
        let Some(next) = sunday.succ_opt() else { break };
        monday = next;
    }
    summary.green_weeks_pct = percentage(summary.green_weeks, summary.complete_weeks);
    summary.green_active_weeks_pct = percentage(summary.green_active_weeks, summary.active_weeks);
    Ok(summary)
}

pub(super) fn percentage(count: usize, total: usize) -> Option<Decimal> {
    (total > 0).then(|| {
        (Decimal::from(count as u64) * Decimal::ONE_HUNDRED / Decimal::from(total as u64))
            .round_dp(2)
    })
}

fn week_between(
    calendars: &[&Calendar],
    monday: NaiveDate,
    sunday: NaiveDate,
    today: NaiveDate,
) -> Week {
    let mut week = Week {
        monday_utc: monday,
        sunday_utc: sunday,
        ..Default::default()
    };
    let mut peak = Decimal::ZERO;
    for date in monday.iter_days().take(7) {
        let Some(rows) = calendars
            .iter()
            .map(|c| c.get(&date))
            .collect::<Option<Vec<_>>>()
        else {
            week.missing_days.push(date);
            continue;
        };
        if rows.iter().any(|r| r.legacy()) {
            week.legacy_days.push(date);
        }
        // Both model slots share the same classifier. Count it once.
        if let Some(model) = rows
            .iter()
            .find_map(|r| r.accounting.as_ref()?.model.as_ref())
        {
            week.model_observations += model.total;
            week.usable_model_observations += model.usable;
        }
        if rows.iter().any(|r| r.partial(today)) {
            week.partial_days.push(date);
        }
        if date != monday
            && calendars.iter().zip(&rows).any(|(calendar, row)| {
                date.pred_opt()
                    .and_then(|d| calendar.get(&d))
                    .is_some_and(|prev| prev.ending_equity_gbp != row.starting_equity_gbp)
            })
        {
            week.discontinuous_days.push(date);
        }

        // Cohort peaks cannot be reconstructed by summing non-simultaneous
        // intraday highs. Use synchronized opening and closing marks instead.
        let open: Decimal = rows.iter().map(|r| r.starting_equity_gbp).sum();
        let close: Decimal = rows.iter().map(|r| r.ending_equity_gbp).sum();
        peak = peak.max(open - week.totals.estimated_api_cost_gbp);
        if let [row] = rows.as_slice() {
            peak = peak.max(row.peak_equity_gbp - week.totals.estimated_api_cost_gbp);
            week.max_intraday_drawdown_bps = Some(
                week.max_intraday_drawdown_bps
                    .unwrap_or_default()
                    .max(row.day.max_intraday_drawdown_bps),
            );
        }
        for row in &rows {
            week.active |= row.active();
            let day = &row.day;
            week.totals.add(&Totals {
                net_pnl_after_fees_gbp: row.ending_equity_gbp - row.starting_equity_gbp,
                estimated_api_cost_gbp: day.estimated_api_cost_gbp,
                net_pnl_after_api_cost_gbp: day.net_pnl_after_api_cost_gbp(),
                fees_gbp: day.fees_gbp,
                slippage_gbp: day.slippage_gbp,
                trade_count: day.trade_count,
                win_count: day.win_count,
                cost_gate_rejections: day.cost_gate_rejections,
                stale_feed_seconds: day.stale_feed_seconds,
                uptime_seconds: day.uptime_seconds,
            });
        }
        let after_costs = close - week.totals.estimated_api_cost_gbp;
        peak = peak.max(after_costs);
        if peak > Decimal::ZERO {
            let drawdown = ((peak - after_costs) * Decimal::from(10_000) / peak)
                .round()
                .to_i64()
                .unwrap_or(i64::MAX);
            week.max_drawdown_bps = week
                .max_drawdown_bps
                .max(drawdown)
                .max(week.max_intraday_drawdown_bps.unwrap_or_default());
        }
    }
    week.complete = week.missing_days.is_empty()
        && week.partial_days.is_empty()
        && week.legacy_days.is_empty()
        && week.discontinuous_days.is_empty();
    let net = week.totals.net_pnl_after_api_cost_gbp;
    if week.complete {
        week.outcome = Some(if net > Decimal::ZERO {
            "green"
        } else if net < Decimal::ZERO {
            "red"
        } else {
            "flat"
        });
    }
    week
}

impl Summary {
    fn include(&mut self, week: Week) {
        if !week.complete {
            self.incomplete_weeks += 1;
            self.weeks.push(week);
            return;
        }
        // An unfinished week cannot end a streak. A calendar gap between
        // two completed weeks does break their consecutive run.
        if self.weeks.last().is_some_and(|w| !w.complete) {
            self.current_green_streak = 0;
            self.current_red_streak = 0;
        }
        let net = week.totals.net_pnl_after_api_cost_gbp;
        self.complete_weeks += 1;
        self.totals.add(&week.totals);
        self.active_weeks += usize::from(week.active);
        self.worst_week_gbp = Some(self.worst_week_gbp.map_or(net, |w| w.min(net)));
        self.max_drawdown_bps = self.max_drawdown_bps.max(week.max_drawdown_bps);
        self.green_weeks += usize::from(net > Decimal::ZERO);
        self.green_active_weeks += usize::from(week.active && net > Decimal::ZERO);
        self.red_weeks += usize::from(net < Decimal::ZERO);
        self.flat_weeks += usize::from(net.is_zero());
        self.current_green_streak = if week.outcome == Some("green") {
            self.current_green_streak + 1
        } else {
            0
        };
        self.current_red_streak = if week.outcome == Some("red") {
            self.current_red_streak + 1
        } else {
            0
        };
        self.longest_green_streak = self.longest_green_streak.max(self.current_green_streak);
        self.longest_red_streak = self.longest_red_streak.max(self.current_red_streak);
        self.weeks.push(week);
    }
}
