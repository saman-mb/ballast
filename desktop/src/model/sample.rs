//! Deterministic practice data. No persistent state or external data is used.
use super::*;
use ballast_engine::{
    report::{weekly_report, DailyDayInput},
    PaperLedger,
};
use chrono::{Duration, NaiveDate};
pub fn sample_bars(pair: &str, interval: &str) -> Vec<Bar> {
    let step = PERIODS.iter().find(|p| p.0 == interval).unwrap().1;
    let start = Utc::now().timestamp() / step * step - 480 * step;
    let btc = pair.starts_with("BTC");
    let mut close = if btc { 35000.0_f64 } else { 1200.0 };
    let mut seed = (if btc { 14307 } else { 36231 }) ^ step as u64;
    let mut random = || {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
        (seed >> 32) as f64 / u32::MAX as f64
    };
    // Work backwards from the quoted mark. Each close is the next open.
    let mut bars = Vec::with_capacity(480);
    for i in (0..480).rev() {
        let t = i as f64;
        let movement =
            (random() - 0.5) * 0.0045 + (t / 8.).sin() * 0.00058 + (t / 24.).cos() * 0.00036;
        let open = close / (1. + movement);
        bars.push(Bar {
            time: start + i * step,
            open,
            close,
            high: open.max(close) * (1. + random() * 0.0012),
            low: open.min(close) * (1. - random() * 0.0012),
            volume: (0.2 + random().powi(3) * 3.6) * (1. + movement.abs() * 520.),
        });
        close = open;
    }
    bars.reverse();
    bars
}

// Each interval holds a single position. Prices and fees are fictional.
// The open lot ends at the same mark used in the quotation and candle views.
const SLOTS: [&str; 2] = ["strategy_a", "strategy_b"];
const MARKET: [&str; 2] = ["BTC/GBP", "ETH/GBP"];
const STRATEGY: [&str; 2] = ["trend_breakout", "range_mean_reversion"];

#[derive(Default)]
struct Day {
    start: D,
    end: D,
    peak: D,
    fees: D,
    trades: usize,
    wins: usize,
    drawdown: i64,
}
impl Day {
    fn mark(&mut self, value: D) {
        self.end = value;
        self.peak = self.peak.max(value);
        let drop = ((self.peak - value) * D::from(10_000) / self.peak).round();
        self.drawdown = self.drawdown.max(drop.to_i64().unwrap_or_default());
    }
}

type Calendar = BTreeMap<(NaiveDate, usize), Day>;

// Run the same complete-week accounting as a connected engine without touching its files.
fn weekly(days: &Calendar, today: NaiveDate) -> Option<V> {
    let ledger = PaperLedger::open_in_memory().ok()?;
    for (&(utc_date, slot), d) in days {
        let input = DailyDayInput {
            utc_date,
            realized_pnl_gbp: d.end - d.start,
            unrealized_pnl_gbp: D::ZERO,
            gross_edge_gbp: d.end - d.start + d.fees,
            fees_gbp: d.fees,
            slippage_gbp: D::ZERO,
            trade_count: d.trades,
            win_count: d.wins,
            max_intraday_drawdown_bps: d.drawdown,
            cost_gate_rejections: 0,
            stale_feed_seconds: 0,
            uptime_seconds: if utc_date == today
                || Some(utc_date) == days.keys().next().map(|k| k.0)
            {
                0
            } else {
                86_400
            },
            halt_events: 0,
            profit_lock_events: 0,
            regime_seconds: Default::default(),
            estimated_api_cost_gbp: D::ZERO,
        };
        ledger
            .upsert_daily_stats(SLOTS[slot], &input, d.start, d.end, d.peak)
            .ok()?;
    }
    serde_json::to_value(weekly_report(&ledger, None, today).ok()?).ok()
}

pub fn demo() -> V {
    let now = Utc::now();
    let stamp = |secs| (now - Duration::seconds(secs)).to_rfc3339();
    let mut equity = Vec::new();
    let mut days = Calendar::new();
    let mut trades = Vec::new();
    let mut orders = Vec::new();
    let mut signals = Vec::new();
    let mut cash = [D::from(1000); 2];
    let mut marks = cash;
    let mut seed = 1833_u64;
    let mut walk = 0.;
    // Hourly marks with a reproducible variation between the entry and exit.
    let mut noise = Vec::new();
    for i in 0..=720 {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
        walk += ((seed >> 32) as f64 / u32::MAX as f64 - 0.5) * 3.4;
        noise.push(walk + (i as f64 / 21.).sin() * 4. + (i as f64 / 62.).sin() * 11.);
    }
    // Slot, opening and closing hour, hundredths of a unit, start and end quotes, fees in pence.
    let lots = [
        (0, 3, 166, 2, 31510, 32560, 126, 130),
        (1, 176, 270, 50, 1156, 1132, 116, 113),
        (0, 279, 490, 2, 32300, 34780, 129, 139),
        (1, 500, 704, 40, 1152, 1164, 92, 93),
        (0, 718, 720, 1, 34680, 35000, 139, 0),
    ];
    for hour in 0..=720 {
        let at = now - Duration::hours(720 - hour as i64);
        for slot in 0..2 {
            let day = days.entry((at.date_naive(), slot)).or_insert_with(|| Day {
                start: marks[slot],
                peak: marks[slot],
                ..Day::default()
            });
            for &(account, open, close, units, entry, exit, buy_fee, sell_fee) in &lots {
                if slot != account || !(open..=close).contains(&hour) {
                    continue;
                }
                let quantity = D::new(units, 2);
                let buying = hour == open;
                let selling = hour == close && sell_fee > 0;
                if buying || selling {
                    let side = if buying { "buy" } else { "sell" };
                    let price = D::from(if buying { entry } else { exit });
                    let fee = D::new(if buying { buy_fee } else { sell_fee }, 2);
                    let amount = quantity * price;
                    cash[slot] += if buying { -amount - fee } else { amount - fee };
                    day.fees += fee;
                    day.trades += 1;
                    day.wins += usize::from(selling && exit > entry);
                    let id = format!("sample-{hour}");
                    let symbol = MARKET[slot];
                    let account_id = SLOTS[slot];
                    let amount = format!("{}", quantity.normalize());
                    trades.push(json!({"fill_id":id,"account_id":account_id,"symbol":symbol,"filled_at_utc":at,"side":side,
                        "quantity":amount,"price":format!("{price:.2}"),"fee_amount":format!("{fee:.2}"),"fee_asset":"GBP"}));
                    orders.push(json!({"order_id":id,"account_id":account_id,"symbol":symbol,"created_at_utc":at-Duration::seconds(1),
                        "side":side,"quantity":amount,"order_type":"market","status":"filled"}));
                    signals.push(json!({"account_id":account_id,"symbol":symbol,"received_at_utc":at-Duration::seconds(2),"side":side,
                        "intent":if buying{"entry"}else{"exit"},"strategy_id":STRATEGY[slot]}));
                }
                let progress = (hour - open) as f64 / (close - open) as f64;
                let value = entry as f64 + (exit - entry) as f64 * progress;
                let drift = noise[hour] - noise[open] - (noise[close] - noise[open]) * progress;
                let marked = (value * units as f64 + 100. * drift).round() as i64;
                marks[slot] = cash[slot] + if selling { D::ZERO } else { D::new(marked, 2) };
            }
            day.mark(marks[slot]);
            equity.push(
                json!({"recorded_at_utc":at,"equity_gbp":marks[slot],"account_id":SLOTS[slot]}),
            );
        }
    }
    trades.reverse();
    orders.reverse();
    signals.reverse();
    let stats=days.iter().rev().map(|(&(date,slot),d)|
        json!({"account_id":SLOTS[slot],"utc_date":date,"net_pnl_gbp":d.end-d.start,"fees_gbp":d.fees,"trade_count":d.trades})
    ).collect::<Vec<_>>();
    let accounts=[0,1].map(|i|json!({"account_id":SLOTS[i],"strategy_id":STRATEGY[i],"starting_equity_gbp":"1000","cash_gbp":cash[i]}));
    let risk=[0,1].map(|i|{
        let day=&days[&(now.date_naive(),i)];
        json!({"account_id":SLOTS[i],"updated_at_utc":now,"orders_today":day.trades,"error_streak":0,"day_peak_equity_gbp":day.peak,
            "max_intraday_drawdown_bps":day.drawdown,"daily_loss_halted":false,"profit_locked":false,"manual_or_error_halted":false,"stale_feed_halted":false})
    });
    let markets=[("BTC/GBP","35000","trend","28.22","54.78"),("ETH/GBP","1200","range","16.25","47.43")].map(|(symbol,last,regime,adx,rsi)|
        json!({"symbol":symbol,"last":last,"regime":regime,"adx":adx,"rsi":rsi,"spread_bps":"2.82","atr_bps":"104.54","m5_bars":120,"h1_bars":120}));
    let intervals = MARKET
        .into_iter()
        .flat_map(|symbol| {
            [300,3600].map(move |interval|{
        let close=DateTime::from_timestamp(now.timestamp()/interval*interval,0);
        json!({"symbol":symbol,"interval_seconds":interval,"state":"evaluated","history_bars":120,
            "history_close_utc":close,"evaluated_close_utc":close,"last_outcome":"no_entry"})
    })
        })
        .collect::<Vec<_>>();
    let decision = json!({"timestamp_utc":stamp(7),"summary":"Mixed headlines. Waiting for the next closed bar.","action_taken":"Market regime retained",
        "effective_sources":{"regime":"regime","news":"regime","macro":"regime","local_model":"paused"},"features":{"trend":1,"range":1,"disrupted":0,"macro_window":false}});
    json!({
        "mode":"paper","session_id":"example","revision":1,"accounts":accounts,"equity":equity,"daily_stats":stats,
        "weekly":weekly(&days,now.date_naive()),"risk":risk,
        "health":{"status":"ok","feed_latency_ms":14,"kill_switch_engaged":false,"stuck_orders":0,"feed_stale":false,"journal_fault":false,"decision_intervals":intervals},
        "positions":[{"symbol":"BTC/GBP","account_id":"strategy_a","avg_entry_price":"34680.00","quantity":"0.01",
            "exit_owner":"trend_breakout","peak_since_entry":"35020","bars_held":2}],
        "trades":trades,"orders":orders,"signals":signals,
        "rejections":[{"symbol":"ETH/GBP","account_id":"strategy_b","rejected_at_utc":stamp(4300),"code":"cost_gate","reason":"Expected move did not cover estimated costs."}],
        "strategy_changes":[{"account_id":"strategy_b","changed_at":stamp(560*3600),"previous":"paused","active":"range_mean_reversion"}],
        "audit":[{"occurred_at_utc":stamp(23040),"kind":"Paper session resumed","reason":"Sample portfolio"}],
        "decisions":[decision],
        "telemetry":{"venue":"kraken","updated_at_utc":now,"markets":markets,"agent_brain":{"latest_decision":decision,"news_bias":"Mixed",
            "local_model":{"mode":"off","action":"paused"},
            "headlines":[{"title":"Bitcoin strengthens as trading volume rises","source":"Sample bulletin","published_utc":stamp(5200)},
                {"title":"Ether trades in a narrow range ahead of economic data","source":"Sample bulletin","published_utc":stamp(33100)}]}}
    })
}
