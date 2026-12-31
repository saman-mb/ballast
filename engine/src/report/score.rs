//! An explicit UTC calendar, independent of the frozen weekly report.
use super::DailyRecord;
use crate::PaperLedger;
use chrono::{Datelike, Duration, NaiveDate, Utc};
use rust_decimal::{Decimal, MathematicalOps};
use serde::Serialize;
use std::{cmp::Ordering, collections::BTreeMap, error::Error};

struct Calendar {
    days: BTreeMap<NaiveDate, DailyRecord>,
    prior: Option<(NaiveDate, Decimal)>,
    requires_model: bool,
}

impl Calendar {
    fn close(&self, date: NaiveDate) -> Option<Decimal> {
        if let Some(row) = self.days.get(&date) {
            return Some(row.ending_equity_gbp);
        }
        self.prior
            .filter(|(day, _)| *day == date)
            .map(|(_, amount)| amount)
    }
}

fn fraction(net: Decimal, open: Decimal) -> Option<Decimal> {
    if open <= Decimal::ZERO {
        return None;
    }
    net.checked_div(open).map(|r| r.normalize())
}

#[derive(Default, Serialize)]
pub struct WeeklyScore {
    accounts: Vec<String>,
    start_utc: NaiveDate,
    end_exclusive_utc: NaiveDate,
    basis: &'static str,
    execution_coverage: &'static str,
    liquidation_return_fraction: Option<Decimal>,
    scheduled_full_weeks: usize,
    complete_weeks: usize,
    partial_weeks: usize,
    missing_weeks: usize,
    invalid_weeks: usize,
    active_weeks: usize,
    positive_weeks: usize,
    negative_weeks: usize,
    flat_weeks: usize,
    known_positive_scheduled_pct: Option<Decimal>,
    downside_rms_fraction: Option<Decimal>,
    worst_week_return_fraction: Option<Decimal>,
    worst_5pct_mean_return_fraction: Option<Decimal>,
    worst_four_week_return_fraction: Option<Decimal>,
    longest_nonpositive_run: usize,
    window: Option<Window>,
    weeks: Vec<Week>,
}

#[derive(Default, Serialize)]
struct Week {
    monday_utc: NaiveDate,
    status: &'static str,
    expected_days: i64,
    missing_days: Vec<NaiveDate>,
    stale_days: Vec<NaiveDate>,
    stale_feed_account_seconds: u64,
    legacy_days: Vec<NaiveDate>,
    partial_days: Vec<NaiveDate>,
    discontinuous_days: Vec<NaiveDate>,
    invalid_capital_days: Vec<NaiveDate>,
    invalid_cost_days: Vec<NaiveDate>,
    invalid_mark_days: Vec<NaiveDate>,
    unchecked_mark_days: Vec<NaiveDate>,
    active_days: usize,
    observed_days: usize,
    observed_opening_after_api_gbp: Option<Decimal>,
    observed_api_cost_gbp: Option<Decimal>,
    observed_net_after_api_gbp: Option<Decimal>,
    observed_return_fraction: Option<Decimal>,
    outcome: Option<&'static str>,
}

impl Week {
    fn observe(
        &mut self,
        date: NaiveDate,
        calendars: &[Calendar],
        today: NaiveDate,
        path: &mut Option<Window>,
    ) {
        let Some(rows) = calendars
            .iter()
            .map(|calendar| calendar.days.get(&date))
            .collect::<Option<Vec<_>>>()
        else {
            self.missing_days.push(date);
            *path = None;
            return;
        };
        // Start a new series at the changed opening, retaining spend on that day.
        if calendars.iter().zip(&rows).any(|(calendar, row)| {
            date.pred_opt()
                .and_then(|d| calendar.close(d))
                .is_some_and(|prev| prev != row.starting_equity_gbp)
        }) {
            self.discontinuous_days.push(date);
            *path = None;
        }
        let open: Decimal = rows.iter().map(|r| r.starting_equity_gbp).sum();
        let close: Decimal = rows.iter().map(|r| r.ending_equity_gbp).sum();
        let cost: Decimal = rows.iter().map(|r| r.day.estimated_api_cost_gbp).sum();
        let wealth = path.get_or_insert_with(|| Window::new(open));
        let adjusted_open = open - wealth.estimated_api_cost_gbp;
        if self.observed_days == 0 && self.missing_days.is_empty() {
            self.observed_opening_after_api_gbp = Some(adjusted_open);
        }
        self.observed_days += 1;
        self.active_days += usize::from(rows.iter().any(|r| r.active()));
        *self.observed_api_cost_gbp.get_or_insert(Decimal::ZERO) += cost;
        *self.observed_net_after_api_gbp.get_or_insert(Decimal::ZERO) += close - open - cost;
        let stale: u64 = rows.iter().map(|r| r.day.stale_feed_seconds).sum();
        if stale != 0 {
            self.stale_days.push(date);
            self.stale_feed_account_seconds += stale;
        }
        if rows.iter().any(|r| r.legacy()) {
            self.legacy_days.push(date);
        }
        if calendars.iter().zip(&rows).any(|(calendar, row)| {
            row.partial(today)
                || (calendar.requires_model
                    && row.accounting.as_ref().is_none_or(|a| a.model.is_none()))
        }) {
            self.partial_days.push(date);
        }
        if adjusted_open <= Decimal::ZERO
            || rows.iter().any(|r| {
                r.starting_equity_gbp <= Decimal::ZERO || r.ending_equity_gbp < Decimal::ZERO
            })
        {
            self.invalid_capital_days.push(date);
        }
        if rows
            .iter()
            .any(|r| r.day.estimated_api_cost_gbp < Decimal::ZERO)
        {
            self.invalid_cost_days.push(date);
            *path = None;
        } else {
            wealth.close_day(close, cost);
        }
        if rows
            .iter()
            .any(|r| r.accounting.as_ref().is_none_or(|a| a.marks.is_none()))
        {
            self.unchecked_mark_days.push(date);
        }
        if rows.iter().any(|r| {
            r.peak_equity_gbp < r.starting_equity_gbp.max(r.ending_equity_gbp)
                || r.accounting
                    .as_ref()
                    .and_then(|a| a.marks)
                    .is_some_and(|m| !m.opening_fresh || !m.closing_fresh)
        }) {
            self.invalid_mark_days.push(date);
        }
    }

    fn continuous(&self) -> bool {
        self.missing_days.is_empty()
            && self.discontinuous_days.is_empty()
            && self.invalid_cost_days.is_empty()
    }

    fn covered(&self) -> bool {
        self.observed_return_fraction.is_some()
            && self.stale_days.is_empty()
            && self.legacy_days.is_empty()
            && self.partial_days.is_empty()
    }
}

#[derive(Default, Serialize)]
struct Window {
    opening_gbp: Decimal,
    closing_after_api_gbp: Decimal,
    net_after_api_gbp: Decimal,
    estimated_api_cost_gbp: Decimal,
    return_fraction: Option<Decimal>,
    max_daily_drawdown_fraction: Decimal,
    #[serde(skip)]
    peak: Decimal,
}

impl Window {
    fn new(open: Decimal) -> Self {
        Self {
            opening_gbp: open,
            peak: open,
            ..Default::default()
        }
    }

    fn close_day(&mut self, close: Decimal, cost: Decimal) {
        self.estimated_api_cost_gbp += cost;
        self.closing_after_api_gbp = close - self.estimated_api_cost_gbp;
        self.net_after_api_gbp = close - self.opening_gbp - self.estimated_api_cost_gbp;
        self.return_fraction = fraction(self.net_after_api_gbp, self.opening_gbp);
        self.peak = self.peak.max(self.closing_after_api_gbp);
        if self.peak > Decimal::ZERO {
            let drawdown = (self.peak - self.closing_after_api_gbp) / self.peak;
            self.max_daily_drawdown_fraction =
                self.max_daily_drawdown_fraction.max(drawdown.normalize());
        }
    }
}

impl WeeklyScore {
    fn summarize(&mut self) {
        let mut returns = Vec::new();
        let mut run = 0;
        for week in &mut self.weeks {
            if week.expected_days != 7 {
                week.status = "partial";
                self.partial_weeks += 1;
                continue;
            }
            self.scheduled_full_weeks += 1;
            if !week.missing_days.is_empty() {
                self.missing_weeks += 1;
                week.status = "missing";
            } else if !week.covered() {
                self.invalid_weeks += 1;
                week.status = "invalid";
            } else if let Some((net, rate)) = week
                .observed_net_after_api_gbp
                .zip(week.observed_return_fraction)
            {
                week.status = "complete";
                self.complete_weeks += 1;
                self.active_weeks += usize::from(week.active_days != 0);
                returns.push(rate);
                week.outcome = Some(match net.cmp(&Decimal::ZERO) {
                    Ordering::Greater => {
                        self.positive_weeks += 1;
                        "positive"
                    }
                    Ordering::Equal => {
                        self.flat_weeks += 1;
                        "flat"
                    }
                    Ordering::Less => {
                        self.negative_weeks += 1;
                        "negative"
                    }
                });
            }
            if matches!(week.outcome, Some("negative" | "flat")) {
                run += 1;
                self.longest_nonpositive_run = self.longest_nonpositive_run.max(run);
            } else {
                run = 0;
            }
        }
        self.known_positive_scheduled_pct =
            super::weekly::percentage(self.positive_weeks, self.scheduled_full_weeks);
        if returns.is_empty() {
            return;
        }
        returns.sort_unstable();
        self.worst_week_return_fraction = returns.first().copied();
        // Scale before squaring so small losses stay within Decimal's precision.
        let scale = if returns[0] < Decimal::ZERO {
            -returns[0]
        } else {
            Decimal::ONE
        };
        let squares: Decimal = returns
            .iter()
            .copied()
            .filter(|r| *r < Decimal::ZERO)
            .map(|r| r / scale)
            .map(|r| r * r)
            .sum();
        self.downside_rms_fraction = (squares / Decimal::from(returns.len()))
            .sqrt()
            .map(|d| (scale * d).normalize());
        let tail = returns.len().div_ceil(20);
        self.worst_5pct_mean_return_fraction =
            fraction(returns[..tail].iter().sum(), Decimal::from(tail));
        self.worst_four_week_return_fraction = self
            .weeks
            .windows(4)
            .filter(|weeks| weeks.iter().all(|week| week.outcome.is_some()))
            .filter_map(|weeks| {
                let net = weeks
                    .iter()
                    .map(|w| w.observed_net_after_api_gbp)
                    .sum::<Option<Decimal>>()?;
                fraction(net, weeks[0].observed_opening_after_api_gbp?)
            })
            .min();
    }
}

pub fn weekly_score(
    ledger: &PaperLedger,
    account: Option<&str>,
    start: NaiveDate,
    end_exclusive: NaiveDate,
) -> Result<WeeklyScore, Box<dyn Error>> {
    if start >= end_exclusive {
        return Err("--start must precede --end-exclusive".into());
    }
    let mut score = WeeklyScore {
        accounts: match account {
            Some(name) => vec![name.to_owned()],
            None => vec!["strategy_a".into(), "strategy_b".into()],
        },
        start_utc: start,
        end_exclusive_utc: end_exclusive,
        basis: "daily_ledger_marks_after_estimated_api_costs",
        execution_coverage: "unverified",
        ..Default::default()
    };
    let today = Utc::now().date_naive();
    let snapshot = ledger.transaction()?;
    let mut calendars = Vec::new();
    for name in &score.accounts {
        let days: BTreeMap<_, _> = ledger
            .query_daily_records(name, usize::MAX, Some(start..end_exclusive))?
            .into_iter()
            .map(|record| (record.day.utc_date, record))
            .collect();
        // Only the preceding close can affect the score, never that day's attribution.
        let prior = match start.pred_opt() {
            Some(day) if days.contains_key(&start) => {
                ledger.daily_close(name, day)?.map(|value| (day, value))
            }
            _ => None,
        };
        calendars.push(Calendar {
            days,
            prior,
            requires_model: matches!(name.as_str(), "local_model_a" | "local_model_b"),
        });
    }
    snapshot.commit()?;

    let mut path = None;
    let mut first = start;
    while first < end_exclusive {
        let monday = first
            .checked_sub_signed(Duration::days(
                first.weekday().num_days_from_monday().into(),
            ))
            .ok_or("week outside supported date range")?;
        let until = monday
            .checked_add_signed(Duration::weeks(1))
            .ok_or("week outside supported date range")?
            .min(end_exclusive);
        let mut week = Week {
            monday_utc: monday,
            expected_days: (until - first).num_days(),
            ..Default::default()
        };
        for date in first.iter_days().take_while(|d| *d < until) {
            week.observe(date, &calendars, today, &mut path);
        }
        if week.continuous()
            && week.invalid_capital_days.is_empty()
            && week.invalid_mark_days.is_empty()
        {
            week.observed_return_fraction = week
                .observed_net_after_api_gbp
                .zip(week.observed_opening_after_api_gbp)
                .and_then(|(net, open)| fraction(net, open));
        }
        score.weeks.push(week);
        first = until;
    }
    score.summarize();
    if score.weeks.iter().all(Week::covered) {
        score.window = path;
    }
    Ok(score)
}
