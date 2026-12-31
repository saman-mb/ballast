//! Exact-decimal dashboard summaries computed from the queried ledger state.

use crate::state::ViewState;
use rust_decimal::prelude::ToPrimitive;
use rust_decimal::Decimal;
use std::collections::{BTreeMap, BTreeSet};
use std::str::FromStr;

const MAX_CURVE_POINTS: usize = 120;
const SCALE_MULTIPLIER: i64 = 1_000_000;
const SPARKLINE_LEVELS: i128 = 8;

/// Decimal account summary in GBP for the selected scope.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountSummary {
    pub daily_net_pnl_gbp: String,
    pub cumulative_net_pnl_gbp: String,
    pub equity_gbp: Option<String>,
    pub cash_gbp: String,
    pub exposure_gbp: Option<String>,
}

/// Equity curve rendered from a scaled integer series.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EquityCurve {
    pub points_gbp: Vec<String>,
    /// Integer levels in `0..=8`, scaled from exact decimal equity points.
    pub scaled: Vec<u64>,
    pub glyphs: String,
    pub min_gbp: Option<String>,
    pub max_gbp: Option<String>,
}

fn parse_decimal(field: &str, raw: &str) -> Result<Decimal, String> {
    Decimal::from_str(raw).map_err(|e| format!("invalid decimal in {field} {raw:?}: {e}"))
}

/// Sum daily/cumulative net PnL, cash, latest equity, and exposure across the
/// selected account scope using exact decimal arithmetic.
pub fn summarize(state: &ViewState) -> Result<AccountSummary, String> {
    let accounts = state.accounts_in_scope();
    let ids: BTreeSet<String> = accounts.iter().map(|a| a.account_id.clone()).collect();

    let mut cash = Decimal::ZERO;
    for account in &accounts {
        cash += parse_decimal("paper_accounts.cash_gbp", &account.cash_gbp)?;
    }

    let mut latest_daily: BTreeMap<String, (String, Decimal)> = BTreeMap::new();
    let mut cumulative = Decimal::ZERO;
    for row in &state.daily_stats {
        if !ids.contains(&row.account_id) {
            continue;
        }
        let net = parse_decimal("daily_stats.net_pnl_gbp", &row.net_pnl_gbp)?;
        cumulative += net;
        match latest_daily.get(&row.account_id) {
            Some((date, _)) if *date >= row.utc_date => {}
            _ => {
                latest_daily.insert(row.account_id.clone(), (row.utc_date.clone(), net));
            }
        }
    }
    let daily: Decimal = latest_daily.values().map(|(_, net)| *net).sum();

    let mut latest_equity: BTreeMap<String, (String, Decimal)> = BTreeMap::new();
    for snapshot in &state.equity_snapshots {
        if !ids.contains(&snapshot.account_id) {
            continue;
        }
        let equity = parse_decimal("equity_snapshots.equity_gbp", &snapshot.equity_gbp)?;
        match latest_equity.get(&snapshot.account_id) {
            Some((recorded_at, _)) if *recorded_at >= snapshot.recorded_at_utc => {}
            _ => {
                latest_equity.insert(
                    snapshot.account_id.clone(),
                    (snapshot.recorded_at_utc.clone(), equity),
                );
            }
        }
    }
    let equity: Option<Decimal> =
        if latest_equity.is_empty() || latest_equity.len() != accounts.len() {
            None
        } else {
            Some(latest_equity.values().map(|(_, equity)| *equity).sum())
        };
    let snapshotted_cash: Decimal = accounts
        .iter()
        .filter(|a| latest_equity.contains_key(&a.account_id))
        .try_fold(Decimal::ZERO, |acc, a| {
            parse_decimal("paper_accounts.cash_gbp", &a.cash_gbp).map(|c| acc + c)
        })?;
    let exposure = equity.map(|equity| equity - snapshotted_cash);

    Ok(AccountSummary {
        daily_net_pnl_gbp: daily.to_string(),
        cumulative_net_pnl_gbp: cumulative.to_string(),
        equity_gbp: equity.map(|value| value.to_string()),
        cash_gbp: cash.to_string(),
        exposure_gbp: exposure.map(|value| value.to_string()),
    })
}

/// Build the equity curve for the selected scope and scale it to an integer
/// bar-level series (`0..=8`).
pub fn equity_curve(state: &ViewState) -> Result<EquityCurve, String> {
    let mut points: Vec<String> = Vec::new();
    match &state.selected_account {
        Some(account_id) => {
            for snapshot in &state.equity_snapshots {
                if &snapshot.account_id == account_id {
                    // Validate the decimal even when echoing the original text.
                    parse_decimal("equity_snapshots.equity_gbp", &snapshot.equity_gbp)?;
                    points.push(snapshot.equity_gbp.clone());
                }
            }
        }
        None => {
            // Each account is written separately. Emit only after every control
            // has supplied a fresh mark so the curve never shows a partial portfolio.
            let accounts = state.accounts_in_scope();
            let mut batch = BTreeMap::new();
            for row in &state.equity_snapshots {
                if !accounts.iter().any(|a| a.account_id == row.account_id) {
                    continue;
                }
                let equity = parse_decimal("equity_snapshots.equity_gbp", &row.equity_gbp)?;
                batch.insert(&row.account_id, equity);
                if batch.len() == accounts.len() {
                    points.push(batch.values().copied().sum::<Decimal>().to_string());
                    batch.clear();
                }
            }
        }
    }
    if points.len() > MAX_CURVE_POINTS {
        points = points.split_off(points.len() - MAX_CURVE_POINTS);
    }
    if points.is_empty() {
        return Ok(EquityCurve {
            points_gbp: points,
            scaled: Vec::new(),
            glyphs: String::new(),
            min_gbp: None,
            max_gbp: None,
        });
    }

    let scale = Decimal::from(SCALE_MULTIPLIER);
    let mut ticks: Vec<i128> = Vec::with_capacity(points.len());
    for point in &points {
        let value = parse_decimal("equity_snapshots.equity_gbp", point)? * scale;
        let tick = value
            .to_i128()
            .ok_or_else(|| format!("equity value out of range: {point}"))?;
        ticks.push(tick);
    }
    let min_tick = *ticks.iter().min().unwrap_or(&0);
    let max_tick = *ticks.iter().max().unwrap_or(&0);
    let range = max_tick - min_tick;
    let scaled: Vec<u64> = ticks
        .iter()
        .map(|tick| {
            if range == 0 {
                4
            } else {
                let delta = *tick - min_tick;
                ((delta * SPARKLINE_LEVELS) / range) as u64
            }
        })
        .collect();
    let min_index = ticks.iter().position(|t| *t == min_tick).unwrap_or(0);
    let max_index = ticks.iter().position(|t| *t == max_tick).unwrap_or(0);
    let glyphs = sparkline_glyphs(&scaled);
    let min_gbp = Some(points[min_index].clone());
    let max_gbp = Some(points[max_index].clone());
    Ok(EquityCurve {
        points_gbp: points,
        scaled,
        glyphs,
        min_gbp,
        max_gbp,
    })
}

/// Map integer bar levels (`0..=8`) to block-glyph sparkline characters.
#[must_use]
pub fn sparkline_glyphs(scaled: &[u64]) -> String {
    const GLYPHS: [char; 8] = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];
    scaled
        .iter()
        .map(|level| {
            let index = usize::try_from(*level).unwrap_or(0).min(GLYPHS.len() - 1);
            GLYPHS[index]
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ledger::{AccountView, DailyStatView, EquitySnapshotView};
    use crate::state::ViewState;

    fn state_with_decimal_fixture() -> ViewState {
        let mut state = ViewState::new();
        state.accounts = vec![
            AccountView {
                account_id: "strategy_a".to_owned(),
                strategy_id: "trend".to_owned(),
                starting_equity_gbp: "1000.00".to_owned(),
                cash_gbp: "1012.104321".to_owned(),
            },
            AccountView {
                account_id: "strategy_b".to_owned(),
                strategy_id: "range".to_owned(),
                starting_equity_gbp: "1000.00".to_owned(),
                cash_gbp: "994.79".to_owned(),
            },
        ];
        state.daily_stats = vec![
            DailyStatView {
                account_id: "strategy_a".to_owned(),
                utc_date: "2026-12-13".to_owned(),
                net_pnl_gbp: "5.25".to_owned(),
                fees_gbp: "0.50".to_owned(),
            },
            DailyStatView {
                account_id: "strategy_a".to_owned(),
                utc_date: "2026-12-14".to_owned(),
                net_pnl_gbp: "6.854321".to_owned(),
                fees_gbp: "0.15".to_owned(),
            },
            DailyStatView {
                account_id: "strategy_b".to_owned(),
                utc_date: "2026-12-13".to_owned(),
                net_pnl_gbp: "-2.00".to_owned(),
                fees_gbp: "0.10".to_owned(),
            },
            DailyStatView {
                account_id: "strategy_b".to_owned(),
                utc_date: "2026-12-14".to_owned(),
                net_pnl_gbp: "-3.21".to_owned(),
                fees_gbp: "0.10".to_owned(),
            },
        ];
        state.equity_snapshots = vec![
            EquitySnapshotView {
                account_id: "strategy_a".to_owned(),
                recorded_at_utc: "2026-12-12T00:00:00Z".to_owned(),
                equity_gbp: "1000.00".to_owned(),
            },
            EquitySnapshotView {
                account_id: "strategy_b".to_owned(),
                recorded_at_utc: "2026-12-12T00:00:00Z".to_owned(),
                equity_gbp: "1000.00".to_owned(),
            },
            EquitySnapshotView {
                account_id: "strategy_a".to_owned(),
                recorded_at_utc: "2026-12-13T00:00:00Z".to_owned(),
                equity_gbp: "1010.00".to_owned(),
            },
            EquitySnapshotView {
                account_id: "strategy_b".to_owned(),
                recorded_at_utc: "2026-12-13T00:00:00Z".to_owned(),
                equity_gbp: "990.00".to_owned(),
            },
            EquitySnapshotView {
                account_id: "strategy_a".to_owned(),
                recorded_at_utc: "2026-12-14T00:00:00Z".to_owned(),
                equity_gbp: "1020.00".to_owned(),
            },
            EquitySnapshotView {
                account_id: "strategy_b".to_owned(),
                recorded_at_utc: "2026-12-14T00:00:00Z".to_owned(),
                equity_gbp: "980.00".to_owned(),
            },
        ];
        state
    }

    #[test]
    fn summary_sums_exact_decimal_pnl_cash_equity_and_exposure() {
        let state = state_with_decimal_fixture();
        let all = summarize(&state).unwrap();
        assert_eq!(all.daily_net_pnl_gbp, "3.644321");
        assert_eq!(all.cumulative_net_pnl_gbp, "6.894321");
        assert_eq!(all.cash_gbp, "2006.894321");
        assert_eq!(all.equity_gbp.as_deref(), Some("2000.00"));
        assert_eq!(all.exposure_gbp.as_deref(), Some("-6.894321"));

        let mut selected = state.clone();
        selected.select_account(Some("strategy_a".to_owned()));
        let a = summarize(&selected).unwrap();
        assert_eq!(a.daily_net_pnl_gbp, "6.854321");
        assert_eq!(a.cumulative_net_pnl_gbp, "12.104321");
        assert_eq!(a.cash_gbp, "1012.104321");
        assert_eq!(a.equity_gbp.as_deref(), Some("1020.00"));
        assert_eq!(a.exposure_gbp.as_deref(), Some("7.895679"));

        selected.select_account(Some("strategy_b".to_owned()));
        let b = summarize(&selected).unwrap();
        assert_eq!(b.daily_net_pnl_gbp, "-3.21");
        assert_eq!(b.cumulative_net_pnl_gbp, "-5.21");
        assert_eq!(b.cash_gbp, "994.79");
    }

    #[test]
    fn equity_curve_scales_decimal_points_to_integer_levels() {
        let mut state = state_with_decimal_fixture();
        state.select_account(Some("strategy_a".to_owned()));
        let curve = equity_curve(&state).unwrap();
        assert_eq!(curve.points_gbp, vec!["1000.00", "1010.00", "1020.00"]);
        assert_eq!(curve.scaled, vec![0, 4, 8]);
        assert_eq!(curve.glyphs, "▁▅█");
        assert_eq!(curve.min_gbp.as_deref(), Some("1000.00"));
        assert_eq!(curve.max_gbp.as_deref(), Some("1020.00"));

        // Unselected (all accounts) sums snapshots sharing a timestamp.
        state.select_account(None);
        let all = equity_curve(&state).unwrap();
        assert_eq!(all.points_gbp, vec!["2000.00", "2000.00", "2000.00"]);
        assert_eq!(all.scaled, vec![4, 4, 4]);

        assert_eq!(sparkline_glyphs(&[0, 4, 8]), "▁▅█");
    }

    #[test]
    fn equity_curve_handles_empty_and_malformed_decimal_inputs() {
        let state = ViewState::new();
        let curve = equity_curve(&state).unwrap();
        assert!(curve.points_gbp.is_empty());
        assert!(curve.scaled.is_empty());

        let mut bad = ViewState::new();
        bad.daily_stats.push(DailyStatView {
            account_id: "strategy_a".to_owned(),
            utc_date: "2026-12-14".to_owned(),
            net_pnl_gbp: "not-a-decimal".to_owned(),
            fees_gbp: "0".to_owned(),
        });
        bad.accounts.push(AccountView {
            account_id: "strategy_a".to_owned(),
            strategy_id: "trend".to_owned(),
            starting_equity_gbp: "1000".to_owned(),
            cash_gbp: "1000".to_owned(),
        });
        assert!(summarize(&bad).is_err());
    }

    #[test]
    fn summarize_ignores_unsnapshotted_shadow_accounts_in_exposure() {
        let mut state = state_with_decimal_fixture();
        state.accounts.push(AccountView {
            account_id: "strategy_a_shadow".to_owned(),
            strategy_id: "trend_breakout".to_owned(),
            starting_equity_gbp: "1000.00".to_owned(),
            cash_gbp: "1000.00".to_owned(),
        });
        state.accounts.push(AccountView {
            account_id: "strategy_b_shadow".to_owned(),
            strategy_id: "range_mean_reversion".to_owned(),
            starting_equity_gbp: "1000.00".to_owned(),
            cash_gbp: "1000.00".to_owned(),
        });
        let all = summarize(&state).unwrap();
        assert_eq!(all.equity_gbp.as_deref(), Some("2000.00"));
        assert_eq!(all.exposure_gbp.as_deref(), Some("-6.894321"));
    }

    #[test]
    fn controls_exclude_shadow_cash_and_pair_asynchronous_marks() {
        let mut state = state_with_decimal_fixture();
        let mut shadow = state.accounts[0].clone();
        shadow.account_id = "news_a".to_string();
        state.accounts.push(shadow);
        for row in &mut state.equity_snapshots {
            if row.account_id == "strategy_b" {
                row.recorded_at_utc.push('1');
            }
        }
        assert_eq!(summarize(&state).unwrap().cash_gbp, "2006.894321");
        assert_eq!(equity_curve(&state).unwrap().points_gbp, vec!["2000.00"; 3]);
    }
}
