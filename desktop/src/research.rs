//! Candle scenarios are independent of the running daemon and its ledger.
use crate::{
    charts::Bar,
    model::{date, gbp, signed},
};
use ballast_engine::{
    backtest::{
        run_deterministic_replay, run_locked_walk_forward, scaled_fee_schedule, BacktestKpis,
        SplitWindow, WalkForwardPlan,
    },
    strategy::library::{build_strategy, resolve_strategy_spec},
    Allowlist, BookLevel, CandleInterval, GbpFxRates, MarketEvent as E, Symbol, VenueFeeSchedule,
};
use chrono::{DateTime, Duration, Utc};
use rust_decimal::Decimal as D;

pub struct Request {
    pub bars: Vec<Bar>,
    pub interval: String,
    pub pair: String,
    pub strategy: String,
    pub stress: u32,
    pub demo: bool,
}

fn dec(n: f64) -> Result<D, String> {
    D::try_from(n).map_err(|_| "The candle contains an invalid number.".into())
}

fn timestamp(seconds: i64) -> Result<DateTime<Utc>, String> {
    DateTime::<Utc>::from_timestamp(seconds, 0).ok_or_else(|| "Invalid candle timestamp.".into())
}

/// Build each window independently. A maker order can only fill against the
/// following open, never its own signal bar or an open in the next window.
fn events(
    bars: &[Bar],
    symbol: &Symbol,
    interval: CandleInterval,
    step: i64,
) -> Result<Vec<E>, String> {
    let mut items = Vec::with_capacity(bars.len() * 3);
    let mut prior_size = D::ZERO;
    for (i, b) in bars.iter().enumerate() {
        let open_time = timestamp(b.time)?;
        let close_time = open_time
            .checked_add_signed(Duration::seconds(step))
            .ok_or("Invalid candle close.")?;
        let (open, high, low, close, volume) = (
            dec(b.open)?,
            dec(b.high)?,
            dec(b.low)?,
            dec(b.close)?,
            dec(b.volume)?,
        );
        if low <= D::ZERO || low > open.min(close) || high < open.max(close) || volume < D::ZERO {
            return Err(format!("Invalid OHLC or volume at {open_time}."));
        }
        // Reject inputs whose squared prices cannot fit the engine's Decimal
        // variance accumulator, or whose prices underflow the quote model.
        let half_spread = close * D::new(5, 5);
        if half_spread.is_zero()
            || high
                .checked_mul(high)
                .and_then(|n| n.checked_mul(D::from(100)))
                .is_none()
            || high.checked_mul(volume).is_none()
        {
            return Err("Candle values exceed the replay's decimal precision.".into());
        }
        if prior_size > D::ZERO && volume > D::ZERO {
            items.push(E::Trade {
                symbol: symbol.clone(),
                timestamp: open_time + Duration::seconds(1),
                price: open,
                quantity: prior_size,
                is_buyer_maker: true,
            });
        }
        prior_size = volume * D::new(1, 2);
        if prior_size > D::ZERO {
            items.push(E::BookSnapshot {
                symbol: symbol.clone(),
                timestamp: close_time,
                bids: vec![BookLevel {
                    price: close - half_spread,
                    quantity: prior_size,
                }],
                asks: vec![BookLevel {
                    price: close + half_spread,
                    quantity: prior_size,
                }],
                sequence: i as u64 + 1,
            });
        }
        items.push(E::Candle {
            symbol: symbol.clone(),
            interval,
            open_time,
            close_time,
            open,
            high,
            low,
            close,
            volume,
            closed: true,
        });
    }
    Ok(items)
}

fn window_header(title: &str, bars: &[Bar], step: i64, capital: D) -> Result<String, String> {
    let first = &bars[0];
    let last = bars.last().unwrap();
    let hold = dec(last.close)?
        .checked_div(dec(first.open)?)
        .and_then(|q| q.checked_sub(D::ONE))
        .and_then(|r| r.checked_mul(capital))
        .ok_or("Unable to calculate the hold benchmark.")?;
    Ok(format!(
        "\n\n{title}  ·  {} bars  ·  {} – {} UTC\nGross buy and hold {}    Cash £0.00",
        bars.len(),
        date(first.time, "%d %b %Y %H:%M"),
        date(last.time + step, "%d %b %Y %H:%M"),
        signed(Some(hold))
    ))
}

fn metrics(scale: D, k: &BacktestKpis) -> String {
    let closed = if k.trades.round_trips == 1 {
        "closed trade"
    } else {
        "closed trades"
    };
    let mut line = format!(
        "\n{scale:.2}× costs    {} net    {} fees    {} fills    {} {closed}    {} bps maximum drawdown",
        signed(Some(k.net_pnl_gbp)), gbp(Some(k.total_fees_gbp)), k.total_fills,
        k.trades.round_trips, k.returns.max_drawdown_bps
    );
    if k.total_fills == 0 {
        line.push_str("  ·  No fills to evaluate");
    } else if k.ending_equity_gbp != k.ending_cash_gbp {
        line += &format!(
            "    {} open at end",
            gbp(Some(k.ending_equity_gbp - k.ending_cash_gbp))
        );
    }
    line
}

pub fn run(r: Request) -> Result<String, String> {
    if !r.pair.ends_with("/GBP") {
        return Err("Select a sterling pair for this GBP simulation.".into());
    }
    let symbol = Symbol::parse(&r.pair).map_err(|e| e.to_string())?;
    if !Allowlist::example_liquid_crypto().contains(symbol.as_str()) {
        return Err("This market is outside the replay engine’s allowlist.".into());
    }
    let strategy = resolve_strategy_spec(&r.strategy)
        .filter(|s| s.id != "paused")
        .ok_or("Select an active built-in strategy.")?;
    let trend = strategy.id == "trend_breakout";
    let interval = match (trend, r.interval.as_str()) {
        (false, "5m") => CandleInterval::M5,
        (false, "15m") => CandleInterval::M15,
        (true, "1h") => CandleInterval::H1,
        (true, "4h") => CandleInterval::H4,
        _ => {
            return Err(format!(
                "Select {} bars in Markets for {}.",
                strategy.timeframe, strategy.name
            ))
        }
    };
    if !(110..=300).contains(&r.stress) {
        return Err("Select a cost multiplier between 1.10× and 3.00×.".into());
    }
    let step = interval.seconds();
    if r.bars
        .windows(2)
        .any(|w| w[1].time.checked_sub(w[0].time) != Some(step))
    {
        return Err(
            "Use consecutive candles in chronological order. Gaps cannot be filled.".into(),
        );
    }
    let latest = Utc::now().timestamp() - step;
    let count = r.bars.partition_point(|b| b.time <= latest);
    if count < 90 {
        return Err("Need at least 90 consecutive closed candles.".into());
    }
    let bars = &r.bars[..count];
    let fx = GbpFxRates::new();
    let capital = D::from(1000);
    let schedule = VenueFeeSchedule::default();
    let stress = D::new(i64::from(r.stress), 2);
    let mut report = format!(
        "{}   {}   {}   ·   {} closed bars\n{}   ·   £1,000 starting cash per window\n",
        r.pair,
        r.interval,
        strategy.name,
        count,
        if r.demo {
            "Demo candles"
        } else {
            "Market candles"
        }
    );
    if count < r.bars.len() {
        report += &format!(
            "{} unfinished or future bars excluded.\n",
            r.bars.len() - count
        );
    }
    report += concat!(
        "All fills are modelled. Quotes use a spread of one basis point at the close. ",
        "Book size and the sell print at the next open each use 1% of the previous bar’s volume. ",
        "Zero-volume candles have no prints.\n",
        "Costs scale maker and taker fees plus slippage. Net results include open positions ",
        "at the last close. Drawdown uses UTC day-end equity."
    );

    let replay = |ev: &[E], multiple: D| -> Result<BacktestKpis, String> {
        let mut strat = build_strategy(&strategy.id, fx.clone())?;
        let fees = scaled_fee_schedule(&schedule, multiple);
        Ok(run_deterministic_replay(ev, strat.as_mut(), capital, fees, &fx).0)
    };

    // Leave room for each fresh strategy to warm up before scoring a window.
    let third = count / 3;
    if trend && third < 60 {
        let data = events(bars, &symbol, interval, step)?;
        report += "\nShort history. A three-window breakout test needs 180 closed bars.";
        report += &window_header("Single window", bars, step, capital)?;
        for scale in [D::ONE, stress] {
            report += &metrics(scale, &replay(&data, scale)?);
        }
        return Ok(report);
    }
    let train = &bars[..third];
    let validation = &bars[third..third * 2];
    let test = &bars[third * 2..];
    let mut data = events(train, &symbol, interval, step)?;
    data.extend(events(validation, &symbol, interval, step)?);
    let test_data = events(test, &symbol, interval, step)?;
    data.extend_from_slice(&test_data);

    // The engine slices by event timestamp, including candle CLOSE times.
    let start = timestamp(train[0].time + step)?;
    let split1 = timestamp(validation[0].time + step)?;
    let split2 = timestamp(test[0].time + step)?;
    let end = timestamp(bars[count - 1].time + step + 1)?;
    let plan = WalkForwardPlan {
        train: SplitWindow { start, end: split1 },
        validation: SplitWindow {
            start: split1,
            end: split2,
        },
        locked_out_of_sample: SplitWindow { start: split2, end },
    };
    let outcome = run_locked_walk_forward(
        &data,
        plan,
        &[strategy.id.as_str()],
        capital,
        schedule.clone(),
        &fx,
        |id| build_strategy(id, fx.clone()).expect("validated built-in strategy"),
    )
    .ok_or("No data in one or more walk-forward windows.")?;
    report += concat!(
        "\nWalk-forward replay uses your fixed strategy. Each third starts with a fresh broker ",
        "and empty indicator history. The last third is held out within this run."
    );
    for (name, slice, k) in [
        ("Training", train, &outcome.train_kpis),
        ("Validation", validation, &outcome.validation_kpis),
        (
            "Locked out-of-sample",
            test,
            &outcome.locked_out_of_sample_kpis,
        ),
    ] {
        report += &window_header(name, slice, step, capital)?;
        report += &metrics(D::ONE, k);
    }
    if let Some(tier) = outcome
        .fee_sensitivity
        .iter()
        .find(|t| t.fee_multiple == stress)
    {
        report += &metrics(stress, &tier.kpis);
    } else {
        report += &metrics(stress, &replay(&test_data, stress)?);
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request() -> Request {
        let bars = (0..180)
            .map(|i| {
                let open = 100. + i as f64;
                Bar {
                    time: 1_700_006_400 + i * 3600,
                    open,
                    close: open + 1.,
                    high: open + 1.1,
                    low: open - 0.1,
                    volume: 1000.,
                }
            })
            .collect();
        Request {
            bars,
            interval: "1h".into(),
            pair: "BTC/GBP".into(),
            strategy: "trend_breakout".into(),
            stress: 175,
            demo: true,
        }
    }

    #[test]
    fn invalid_inputs_cannot_be_silently_replayed() {
        let bad: [fn(&mut Request); 7] = [
            |r| r.stress = 0,
            |r| r.strategy = "paused".into(),
            |r| r.pair = "BTC/USD".into(),
            |r| r.interval = "5m".into(),
            |r| r.bars[8].time += 1,
            |r| r.bars[20].low = r.bars[20].high + 1.,
            |r| r.bars[45].volume = f64::NAN,
        ];
        for (i, change) in bad.into_iter().enumerate() {
            let mut r = request();
            change(&mut r);
            assert!(run(r).is_err(), "invalid case {i}");
        }
    }

    #[test]
    fn fee_sensitivity_replays_the_fixed_strategy_on_a_fresh_broker() {
        let result = run(request()).unwrap();
        assert!(result.contains("Locked out-of-sample"));
        assert!(result.contains("1.75×"));
        assert!(result.contains("modelled"));
        let lines: Vec<_> = result.lines().filter(|l| l.contains("× costs")).collect();
        assert_eq!(lines.len(), 4);
        assert!(
            lines
                .iter()
                .any(|line| !line.contains("    0 fills") && !line.contains("£0.00 fees")),
            "{result}"
        );
        assert_eq!(result, run(request()).unwrap());
    }

    #[test]
    fn last_bar_does_not_generate_a_fictitious_fill() {
        let r = request();
        let symbol = Symbol::parse(&r.pair).unwrap();
        let data = events(&r.bars[..2], &symbol, CandleInterval::H1, 3600).unwrap();
        let prints: Vec<_> = data
            .iter()
            .filter_map(|e| match e {
                E::Trade { price, .. } => Some(*price),
                _ => None,
            })
            .collect();
        assert_eq!(prints, vec![dec(r.bars[1].open).unwrap()]);
        assert!(matches!(data.last(), Some(E::Candle { .. })));
    }

    #[test]
    fn holdout_cannot_influence_training_or_validation() {
        let a = run(request()).unwrap();
        let mut r = request();
        for bar in &mut r.bars[120..] {
            bar.volume = 0.;
        }
        let b = run(r).unwrap();
        let (prefix_a, last_a) = a.split_once("Locked out-of-sample").unwrap();
        let (prefix_b, last_b) = b.split_once("Locked out-of-sample").unwrap();
        assert_eq!(prefix_a, prefix_b);
        assert_ne!(last_a, last_b);
        assert!(last_b.contains("No fills to evaluate"));
    }

    #[test]
    fn incomplete_bars_never_affect_benchmarks() {
        let mut r = request();
        r.bars.truncate(121);
        let now = Utc::now().timestamp();
        for (i, b) in r.bars.iter_mut().enumerate() {
            b.time = now + (i as i64 - 120) * 3600;
        }
        r.bars[120].close = f64::NAN;
        let result = run(r).unwrap();
        assert!(result.contains("120 closed bars"));
        assert!(result.contains("Single window"));
        assert!(!result.contains("Locked out-of-sample"));
    }
}
