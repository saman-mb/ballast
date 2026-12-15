//! Offline event study. Calls the real strategies with a flat position and never simulates fills.
#![forbid(unsafe_code)]

use ballast_engine::{
    config::load_fees_yaml,
    indicators::{adx, atr_bps, push_capped},
    regime::{Regime, RegimeRouter},
    risk::{DailyControlsConfig, RiskManager},
    strategy::{library::build_strategy, ClosedCandle, IntentKind},
    CandleInterval, GbpFxRates, MemoryAuditLog, RiskLimits, Symbol,
};
use chrono::{DateTime, Datelike, Duration, TimeZone, Utc};
use rust_decimal::Decimal;
use serde::Serialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, fs, path::Path};

const SOURCES: &[(&str, &str, i64)] = &[
    ("XBTGBP_5.csv", "BTC/GBP", 5),
    ("XBTGBP_60.csv", "BTC/GBP", 60),
    ("ETHGBP_5.csv", "ETH/GBP", 5),
    ("ETHGBP_60.csv", "ETH/GBP", 60),
];
const PERIODS: [(&str, i32); 3] = [("train", 2023), ("validation", 2024), ("held_out", 2025)];

fn start(year: i32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(year, 10, 1, 0, 0, 0).single().unwrap()
}

fn parse_rows(
    text: &str,
    symbol: &Symbol,
    minutes: i64,
    from: i64,
    until: i64,
) -> Result<Vec<ClosedCandle>, String> {
    let interval = match minutes {
        5 => CandleInterval::M5,
        60 => CandleInterval::H1,
        _ => return Err("unsupported interval".into()),
    };
    let mut previous = None;
    let mut bars = Vec::new();
    for (index, line) in text.lines().enumerate() {
        let bad = || format!("invalid {symbol} M{minutes} row {}", index + 1);
        let mut fields = line.split(',');
        let t = fields
            .next()
            .and_then(|s| s.parse::<i64>().ok())
            .ok_or_else(bad)?;
        if t % (60 * minutes) != 0 || previous.is_some_and(|p| t <= p) {
            return Err(bad());
        }
        previous = Some(t);
        if !(from..until).contains(&t) {
            continue;
        }
        let mut price = || {
            fields
                .next()
                .and_then(|s| s.parse::<Decimal>().ok())
                .ok_or_else(bad)
        };
        let (open, high, low, close, volume) = (price()?, price()?, price()?, price()?, price()?);
        let trades = fields
            .next()
            .and_then(|s| s.parse::<u64>().ok())
            .ok_or_else(bad)?;
        if fields.next().is_some()
            || trades == 0
            || volume < Decimal::ZERO
            || low <= Decimal::ZERO
            || low > open.min(close)
            || high < open.max(close)
        {
            return Err(bad());
        }
        let open_time = DateTime::from_timestamp(t, 0).ok_or_else(bad)?;
        bars.push(ClosedCandle {
            symbol: symbol.clone(),
            interval,
            open_time,
            close_time: open_time + Duration::minutes(minutes),
            open,
            high,
            low,
            close,
            volume,
        });
    }
    Ok(bars)
}

#[derive(Clone, Copy)]
struct Forward {
    close_bps: Decimal,
    high_bps: Decimal,
}

fn forward(bars: &[ClosedCandle], index: usize, horizon: usize) -> Option<Forward> {
    let candle = &bars[index];
    let after = bars.get(index + 1..=index + horizon)?;
    let last = after.last()?;
    // Validated timestamps are unique, increasing and on-grid, so any gap makes this longer.
    if last.close_time - candle.close_time
        != (candle.close_time - candle.open_time) * horizon as i32
    {
        return None;
    }
    let bps = |price| (price - candle.close) * Decimal::from(10_000) / candle.close;
    Some(Forward {
        close_bps: bps(last.close),
        high_bps: bps(after.iter().map(|b| b.high).max()?),
    })
}

#[derive(Serialize)]
struct Summary {
    labels: usize,
    positive_net: usize,
    high_exceeded_cost: usize,
    mean_net_bps: Option<Decimal>,
    median_net_bps: Option<Decimal>,
}

fn summarize(outcomes: &[Forward], cost: i64) -> Summary {
    let cost = Decimal::from(cost);
    let mut net = outcomes
        .iter()
        .map(|o| o.close_bps - cost)
        .collect::<Vec<_>>();
    net.sort_unstable();
    let n = net.len();
    Summary {
        labels: n,
        positive_net: net.iter().filter(|r| **r > Decimal::ZERO).count(),
        high_exceeded_cost: outcomes.iter().filter(|r| r.high_bps > cost).count(),
        mean_net_bps: (n > 0)
            .then(|| (net.iter().copied().sum::<Decimal>() / Decimal::from(n)).round_dp(2)),
        median_net_bps: (n > 0)
            .then(|| ((net[(n - 1) / 2] + net[n / 2]) / Decimal::TWO).round_dp(2)),
    }
}

fn monday(time: DateTime<Utc>) -> DateTime<Utc> {
    (time.date_naive() - Duration::days(time.weekday().num_days_from_monday().into()))
        .and_hms_opt(0, 0, 0)
        .unwrap()
        .and_utc()
}

/// Lock out overlapping opportunities even when a later gap prevents measuring the first one.
fn disjoint(
    events: &[(DateTime<Utc>, Option<Forward>)],
    duration: Duration,
    year: i32,
    cost: i64,
) -> Value {
    let mut next = start(year);
    let mut selected = 0;
    let mut complete = Vec::new();
    let mut weeks = BTreeMap::<_, Vec<Forward>>::new();
    for &(time, outcome) in events {
        if time < next {
            continue;
        }
        next = time + duration;
        selected += 1;
        let Some(label) = outcome else { continue };
        complete.push(label);
        let from = monday(time);
        let until = from + Duration::weeks(1);
        if from >= start(year) && until <= start(year + 1) && next <= until {
            weeks.entry(from.date_naive()).or_default().push(label);
        }
    }
    let weekly = weeks
        .iter()
        .map(|(date, labels)| (date, summarize(labels, cost)))
        .collect::<BTreeMap<_, _>>();
    json!({"selected":selected,"stats":summarize(&complete,cost),"weekly":weekly})
}

struct Signal {
    index: usize,
    expected: i64,
}

fn study(bars: &[ClosedCandle], minutes: i64, label: &str, year: i32, base_cost: i64) -> Value {
    let ids: &[&str] = if minutes == 60 {
        &["trend_breakout"]
    } else {
        &["ema_momentum", "range_mean_reversion", "volatility_squeeze"]
    };
    let horizon = if minutes == 60 { 24 } else { 12 };
    let mut signals: Vec<Vec<Signal>> = (0..ids.len()).map(|_| vec![]).collect();
    let mut gaps = 0;
    let mut longest_gap = 0;
    let mut runs = 0;
    let mut first = 0;
    // Reset every price buffer at each gap. No carried closes or manufactured zero-volume candles.
    while first < bars.len() {
        let mut end = first + 1;
        while end < bars.len() && bars[end].open_time == bars[end - 1].close_time {
            end += 1;
        }
        if end < bars.len() {
            gaps += 1;
            longest_gap = longest_gap
                .max((bars[end].open_time - bars[end - 1].close_time).num_minutes() / minutes);
        }
        runs += 1;
        let mut strategies = ids
            .iter()
            .map(|id| build_strategy(id, GbpFxRates::new()).unwrap())
            .collect::<Vec<_>>();
        let mut history = Vec::new();
        let mut router = RegimeRouter::default();
        for (offset, bar) in bars[first..end].iter().enumerate() {
            push_capped(&mut history, bar.as_bar());
            let regime = match (adx(&history, 14), atr_bps(&history, 14)) {
                (Some(d), Some(v)) => router.update(d, v, Decimal::ZERO, false),
                _ => Regime::Stale,
            };
            for (j, strategy) in strategies.iter_mut().enumerate() {
                if let Some(intent) =
                    strategy.on_closed_candle(bar, regime, Decimal::ZERO, Decimal::from(10_000))
                {
                    assert_eq!(intent.kind, IntentKind::EnterLong);
                    assert_eq!(intent.candle_close_utc, bar.close_time);
                    signals[j].push(Signal {
                        index: first + offset,
                        expected: intent.expected_move_bps,
                    });
                    strategy.on_reject(&bar.symbol, intent.kind);
                }
            }
        }
        first = end;
    }
    // Look forward only after every strategy has completed its walk through the split.
    let risk = RiskManager::new(
        RiskLimits::scaffold_defaults(),
        DailyControlsConfig::default(),
        start(year).date_naive(),
    );
    let mut results = Vec::new();
    for (id, events) in ids.iter().zip(signals) {
        let outcomes: Vec<_> = events
            .iter()
            .map(|s| forward(bars, s.index, horizon))
            .collect();
        let all: Vec<_> = outcomes.iter().flatten().copied().collect();
        let mut scenarios = Vec::new();
        for (scenario, cost) in [("base", base_cost), ("stress", (base_cost * 3 + 1) / 2)] {
            let mut passed = Vec::new();
            let mut accepted = Vec::new();
            for (event, result) in events.iter().zip(&outcomes) {
                if risk
                    .check_cost_gate(
                        event.expected,
                        cost,
                        "study",
                        &mut MemoryAuditLog::new(),
                        &bars[event.index].close_time.to_rfc3339(),
                    )
                    .is_ok()
                {
                    passed.push((bars[event.index].close_time, *result));
                    if let Some(outcome) = result {
                        accepted.push(*outcome)
                    }
                }
            }
            let duration = Duration::minutes(minutes * horizon as i64);
            scenarios.push(json!({
                "scenario":scenario, "cost_bps":cost, "gate_pass":passed.len(),
                "all":summarize(&all,cost), "passed":summarize(&accepted,cost),
                "non_overlapping":disjoint(&passed,duration,year,cost)
            }));
        }
        results.push(json!({"strategy":id,"signals":events.len(),"unlabelled":events.len()-all.len(),"scenarios":scenarios}));
    }
    let expected = (start(year + 1) - start(year)).num_minutes() / minutes;
    let first_week = monday(start(year) + Duration::days(6));
    let week_count = (monday(start(year + 1)) - first_week).num_weeks();
    json!({"pair":bars[0].symbol,"bar_minutes":minutes,"split":label,"start":start(year),"until":start(year+1),
       "full_utc_weeks":week_count,"first_full_week":first_week,
       "bars":bars.len(),"missing":expected-bars.len() as i64,"internal_gaps":gaps,"longest_internal_gap_bars":longest_gap,"runs":runs,
       "horizon_bars":horizon,"strategies":results})
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let fees_path = root.join("../config/fees.example.yaml");
    let fees = load_fees_yaml(&fees_path)?;
    let fee = fees.get("kraken").ok_or("missing Kraken fees")?;
    let cost = fee.round_trip_cost_bps();
    if cost <= 0 {
        return Err("invalid fees".into());
    }
    let manifest: Value =
        serde_json::from_str(include_str!("../../research/history/manifest.json"))?;
    let mut inputs = Vec::new();
    for &(name, pair, minutes) in SOURCES {
        let text = fs::read_to_string(root.join("target/market-history").join(name))?;
        let digest = format!("{:x}", Sha256::digest(text.as_bytes()));
        if manifest["sha256"][name] != digest {
            return Err(format!("hash mismatch for {name}").into());
        }
        let bars = parse_rows(
            &text,
            &Symbol::parse(pair)?,
            minutes,
            start(2023).timestamp(),
            start(2026).timestamp(),
        )?;
        inputs.push((minutes, bars));
    }
    let results = std::thread::scope(|scope| {
        let mut tasks = Vec::new();
        for (minutes, bars) in &inputs {
            for (label, year) in PERIODS {
                let first = bars.partition_point(|bar| bar.open_time < start(year));
                let end = bars.partition_point(|bar| bar.open_time < start(year + 1));
                assert!(end > first, "no coverage for {label}");
                tasks.push(
                    scope.spawn(move || study(&bars[first..end], *minutes, label, year, cost)),
                );
            }
        }
        tasks
            .into_iter()
            .map(|task| task.join().unwrap())
            .collect::<Vec<_>>()
    });
    let report = json!({"study":"closed_bar_opportunity_v1","fee_schedule":fee,"fees_sha256":format!("{:x}",Sha256::digest(fs::read(fees_path)?)),"member_sha256":manifest["sha256"],"results":results});
    println!("{}", serde_json::to_string_pretty(&report)?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn parse(raw: &str) -> Result<Vec<ClosedCandle>, String> {
        parse_rows(raw, &Symbol::parse("ETH/GBP").unwrap(), 5, 0, 1800)
    }

    #[test]
    fn malformed_off_grid_and_duplicate_rows_fail() {
        for row in [
            "0,10,10,11,10,2,1",
            "0,10,10,9,10,2,0",
            "301,10,10,9,10,2,1",
            "0,10,10,9,10,2,1\n0,10,10,9,10,2,1",
            "300,10,10,9,10,2,1\n0,10,10,9,10,2,1",
        ] {
            assert!(parse(row).is_err(), "{row}");
        }
    }

    #[test]
    fn labels_exclude_decision_high_gaps_and_split_boundaries() {
        let bars =
            parse("0,100,500,95,100,1,1\n300,100,103,99,101,1,1\n900,101,102,98,99,1,1").unwrap();
        let outcome = forward(&bars, 0, 1).unwrap();
        assert_eq!(outcome.close_bps, Decimal::from(100));
        assert_eq!(outcome.high_bps, Decimal::from(300));
        assert!(forward(&bars, 0, 2).is_none());
        assert!(forward(&bars[..1], 0, 1).is_none());
        assert!(forward(&bars, 1, 1).is_none());
    }

    #[test]
    fn empty_label_set_is_not_treated_as_flat_performance() {
        let stats = summarize(&[], 20);
        assert_eq!(stats.labels, 0);
        assert!(stats.mean_net_bps.is_none());
        let stats = summarize(
            &[Forward {
                close_bps: Decimal::from(100),
                high_bps: Decimal::from(140),
            }],
            120,
        );
        assert_eq!(stats.mean_net_bps, Some(Decimal::from(-20)));
        assert_eq!(stats.positive_net, 0);
        assert_eq!(stats.high_exceeded_cost, 1);
    }

    #[test]
    fn overlap_is_reserved_before_labels_and_only_full_utc_weeks_are_reported() {
        let monday = Utc.with_ymd_and_hms(2025, 10, 6, 0, 0, 0).single().unwrap();
        let hour = Duration::hours(1);
        let good = Some(Forward {
            close_bps: Decimal::from(65),
            high_bps: Decimal::from(80),
        });
        let rows = [
            (monday - hour * 3, good),
            (monday, None),
            (monday + hour, good),
            (monday + hour * 2, good),
            (monday + hour * 167, good),
            (monday + hour * 180, good),
        ];
        let check = disjoint(&rows, hour * 2, 2025, 40);
        assert_eq!(check["selected"], 5);
        assert_eq!(check["stats"]["labels"], 4);
        assert_eq!(check["weekly"]["2025-10-13"]["labels"], 1);
        assert!(check["weekly"].get("2025-09-29").is_none());
        assert!(check["weekly"].get("2025-10-06").is_some());
        assert_eq!(check["weekly"]["2025-10-06"]["labels"], 1);
    }
}
