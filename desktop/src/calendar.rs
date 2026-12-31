//! Daily control-account returns on the UTC calendar.
use super::*;
use chrono::{Datelike, NaiveDate};
use rust_decimal::Decimal;
use std::collections::BTreeMap;

fn returns(stats: &V) -> BTreeMap<NaiveDate, Option<Decimal>> {
    let mut slots = BTreeMap::new();
    for r in controls(stats) {
        let Ok(day) = s(&r["utc_date"]).parse::<NaiveDate>() else {
            continue;
        };
        slots.entry(day).or_insert([None; 2])[usize::from(r["account_id"] == "strategy_b")] =
            num(&r["net_pnl_gbp"]);
    }
    slots
        .into_iter()
        .map(|(day, [a, b])| (day, a.zip(b).and_then(|(a, b)| a.checked_add(b))))
        .collect()
}

impl Desk {
    pub fn calendar(&self, k: Ink, width: f32) -> El {
        let values = returns(&self.snap["daily_stats"]);
        let mut months = values
            .keys()
            .filter_map(|d| d.with_day(1))
            .collect::<Vec<_>>();
        months.dedup();
        let mut header = line()
            .child(k.heading("Daily net change"))
            .child(k.label("UTC"))
            .child(space());
        let Some(last) = months.last().copied() else {
            return col()
                .gap(10.)
                .child(header)
                .child(k.label("No daily results recorded."));
        };
        let current = self.month.filter(|v| months.contains(v)).unwrap_or(last);
        let older = months.iter().rev().find(|d| **d < current).copied();
        let newer = months.iter().find(|d| **d > current).copied();
        let arrow =
            |key: &'static str, label: &'static str, icon: &'static str, to: Option<NaiveDate>| {
                k.press(key, label)
                    .size(30., 30.)
                    .center()
                    .radius(7.)
                    .fill(k.card)
                    .help(label)
                    .disabled(to.is_none())
                    .opacity(if to.is_none() { 0.35 } else { 1. })
                    .child(k.icon(icon, 14., k.fg))
                    .on_press(move |d: &mut Desk| d.month = to.filter(|day| *day != last))
            };
        header = header
            .child(arrow("month-prev", "Previous month", "left", older))
            .child(
                el().center().w(132.).child(
                    k.body(current.format("%B %Y").to_string())
                        .font(font(14., 600.)),
                ),
            )
            .child(arrow("month-next", "Next month", "right", newer));
        let mut calendar =
            col()
                .gap(6.)
                .child(header)
                .child(el().equal_columns(7).gap(6.).children(
                    ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"].map(|day| {
                        col()
                            .key(format!("weekday-{day}"))
                            .grow(1.)
                            .items_center()
                            .py(3.)
                            .child(k.label(day))
                    }),
                ));
        let offset = current.weekday().num_days_from_monday();
        let count = (28..=31)
            .rev()
            .find(|n| current.with_day(*n).is_some())
            .unwrap_or(28);
        let largest = values
            .iter()
            .filter(|(d, _)| d.with_day(1) == Some(current))
            .filter_map(|(_, n)| n.map(|v| v.abs()))
            .max()
            .unwrap_or_default();
        let wide = width >= 860.;
        for week in 0..(offset + count).div_ceil(7) {
            let mut group = el().equal_columns(7).gap(6.);
            for col_ix in 0..7 {
                let index = week * 7 + col_ix;
                let cell = index
                    .checked_sub(offset)
                    .and_then(|d| current.with_day(d + 1));
                let Some(day) = cell else {
                    group = group.child(space());
                    continue;
                };
                let result = values.get(&day).copied();
                let change = result.flatten();
                let tint = k.sign(change);
                let strength = change
                    .and_then(|c| c.abs().checked_div(largest))
                    .and_then(|n| n.to_f32())
                    .unwrap_or(0.);
                let amount = match result {
                    None => String::new(),
                    Some(delta) => signed(delta),
                };
                let label = format!(
                    "{} UTC   {}",
                    day.format("%a, %d %B %Y"),
                    match result {
                        None => "No record",
                        Some(None) => "Missing account data",
                        Some(Some(_)) => amount.as_str(),
                    }
                );
                let mut tile = if wide {
                    line().px(11.).gap(5.).h(46.)
                } else {
                    col().items_center().justify_center().gap(3.).h(51.)
                };
                tile = tile
                    .key(format!("day-{day}"))
                    .label(label.clone())
                    .help(label)
                    .grow(1.)
                    .min_w(0.)
                    .radius(7.)
                    .fill(if change.is_some() {
                        tint.alpha(0.09 + 0.18 * strength)
                    } else {
                        k.card
                    })
                    .child(
                        k.label(format!("{:02}", day.day()))
                            .font(font(12., 540.))
                            .color(if result.is_some() { k.fg } else { k.sub }),
                    );
                if wide {
                    tile = tile.child(space());
                }
                group = group.child(
                    tile.child(figure(amount, if wide { 14. } else { 12. }, tint).truncate()),
                );
            }
            calendar = calendar.child(group);
        }
        calendar.child(k.label("Daily figures include partial days. Weekly totals use complete Monday to Sunday periods only.").wrap().pt(6.))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn calendar_needs_both_accounts_and_ignores_experiments() {
        let value = serde_json::json!([
            {"utc_date":"2024-02-29","account_id":"strategy_b","net_pnl_gbp":"-1.20"},
            {"utc_date":"2024-02-29","account_id":"strategy_a","net_pnl_gbp":"1.97"},
            {"utc_date":"2024-03-01","account_id":"strategy_a","net_pnl_gbp":"2"},
            {"utc_date":"2024-03-01","account_id":"news_b","net_pnl_gbp":"5"},
        ]);
        assert_eq!(
            returns(&value).into_values().collect::<Vec<_>>(),
            vec![Some(Decimal::new(77, 2)), None]
        );
    }
}
