use crate::charts::{Bar, Marker};
use chrono::{DateTime, TimeZone, Utc};
use rust_decimal::{prelude::ToPrimitive, Decimal as D};
use serde_json::{json, Value as V};
use std::collections::BTreeMap;
pub fn rows(v: &V) -> &[V] {
    v.as_array().map_or(&[], Vec::as_slice)
}
pub fn s(v: &V) -> &str {
    v.as_str().unwrap_or("—")
}
pub fn ts(v: &V) -> i64 {
    s(v).parse::<DateTime<Utc>>().map_or(0, |d| d.timestamp())
}
pub fn date(t: i64, fmt: &str) -> String {
    Utc.timestamp_opt(t, 0)
        .single()
        .filter(|_| t > 0)
        .map_or_else(|| "—".into(), |v| v.format(fmt).to_string())
}
pub fn num(v: &V) -> Option<D> {
    if v.is_number() {
        v.to_string().parse().ok()
    } else {
        s(v).parse().ok()
    }
}
pub fn fixed(v: &V, n: usize) -> String {
    num(v).map_or("—".into(), |x| format!("{x:.n$}"))
}
pub fn gbp(n: Option<D>) -> String {
    let Some(x) = n else { return "—".into() };
    let mut t = format!("{:.2}", x.abs().round_dp(2));
    let mut i = t.len() - 3;
    while i > 3 {
        i -= 3;
        t.insert(i, ',')
    }
    format!("{}£{t}", if x < D::ZERO { "−" } else { "" })
}
pub fn signed(n: Option<D>) -> String {
    format!(
        "{}{}",
        if n.is_some_and(|x| x > D::ZERO) {
            "+"
        } else {
            ""
        },
        gbp(n)
    )
}
pub fn control(v: &V) -> bool {
    matches!(s(&v["account_id"]), "strategy_a" | "strategy_b")
}
pub fn controls(v: &V) -> impl Iterator<Item = &V> {
    rows(v).iter().filter(|r| control(r))
}
pub fn market<'a>(snap: &'a V, pair: &str) -> &'a V {
    rows(&snap["telemetry"]["markets"])
        .iter()
        .find(|r| s(&r["symbol"]) == pair)
        .unwrap_or(&V::Null)
}
pub fn fresh(snap: &V) -> bool {
    let age = Utc::now().timestamp() - ts(&snap["telemetry"]["updated_at_utc"]);
    (-2..=15).contains(&age)
}
#[derive(Default, Debug)]
pub struct Portfolio {
    pub points: Vec<(i64, D)>,
    pub cash: D,
    pub capital: Option<D>,
    pub value: Option<D>,
}
impl Portfolio {
    pub fn from_snapshot(v: &V) -> Self {
        let accounts = controls(&v["accounts"]).collect::<Vec<_>>();
        let capital = if accounts.len() == 2 {
            accounts
                .iter()
                .map(|a| num(&a["starting_equity_gbp"]))
                .sum()
        } else {
            None
        };
        let cash = accounts.iter().filter_map(|a| num(&a["cash_gbp"])).sum();
        let mut points = Vec::new();
        let mut slots = [None, None];
        for row in controls(&v["equity"]) {
            let t = ts(&row["recorded_at_utc"]);
            if t == 0 {
                continue;
            }
            slots[usize::from(row["account_id"] == "strategy_b")] = num(&row["equity_gbp"]);
            if let [Some(a), Some(b)] = slots {
                if points.last().is_some_and(|(time, _)| *time == t) {
                    points.pop();
                }
                points.push((t, a + b));
            }
        }
        if let Some(series) = v["portfolio_equity"].as_array() {
            points = series
                .iter()
                .filter_map(|r| {
                    let t = ts(&r["recorded_at_utc"]);
                    (t > 0).then_some((t, num(&r["equity_gbp"])?))
                })
                .collect();
        }
        let value = points.last().map(|p| p.1);
        Self {
            points,
            cash,
            capital,
            value,
        }
    }
    pub fn net(&self) -> Option<D> {
        Some(self.value? - self.capital?)
    }
    pub fn exposure(&self) -> Option<D> {
        Some(self.value? - self.cash)
    }
    pub fn drawdown(&self) -> Option<D> {
        let peak = self.points.iter().map(|p| p.1).chain(self.capital).max()?;
        (self.value? - peak)
            .checked_div(peak)
            .map(|v| v * D::ONE_HUNDRED)
    }
    pub fn week(v: &V) -> Option<D> {
        let monday = Utc::now().format("%G-%V").to_string();
        let mut days: BTreeMap<&str, [Option<D>; 2]> = BTreeMap::new();
        for r in controls(&v["daily_stats"]) {
            let day = s(&r["utc_date"]);
            if chrono::NaiveDate::parse_from_str(day, "%Y-%m-%d")
                .ok()?
                .format("%G-%V")
                .to_string()
                == monday
            {
                days.entry(day).or_default()[usize::from(r["account_id"] == "strategy_b")] =
                    num(&r["net_pnl_gbp"]);
            }
        }
        if days.is_empty() {
            return None;
        }
        days.values().flatten().copied().sum()
    }
}
pub fn decode_bars(v: &V, pair: &str, interval: &str) -> Vec<Bar> {
    if v["symbol"] != pair || v["interval"] != interval {
        return vec![];
    }
    let mut out = Vec::new();
    for c in rows(&v["candles"]) {
        let [Some(open), Some(high), Some(low), Some(close), Some(volume)] =
            ["open", "high", "low", "close", "volume"].map(|k| num(&c[k]).and_then(|d| d.to_f64()))
        else {
            continue;
        };
        let time = ts(&c["open_time_utc"]);
        if time > 0
            && low > 0.
            && high >= open.max(close)
            && low <= open.min(close)
            && volume >= 0.
            && out.last().is_none_or(|b: &Bar| b.time < time)
        {
            out.push(Bar {
                time,
                open,
                high,
                low,
                close,
                volume,
            })
        }
    }
    out
}
pub fn markers(v: &V, pair: &str) -> Vec<Marker> {
    let mut items: Vec<_> = controls(&v["trades"])
        .filter(|r| r["symbol"] == pair)
        .map(|r| Marker {
            time: ts(&r["filled_at_utc"]),
            label: s(&r["side"]).to_owned(),
            detail: format!(
                "{} × {}   {} {}",
                s(&r["quantity"]),
                s(&r["price"]),
                s(&r["fee_amount"]),
                s(&r["fee_asset"])
            ),
        })
        .collect();
    for (key, at, label, detail) in [
        ("rejections", "rejected_at_utc", "code", "reason"),
        ("strategy_changes", "changed_at", "active", "previous"),
        ("orders", "created_at_utc", "status", "order_type"),
        ("decisions", "timestamp_utc", "action_taken", "summary"),
        ("audit", "occurred_at_utc", "kind", "reason"),
    ] {
        for r in rows(&v[key]).iter().take(100) {
            if matches!(key, "orders" | "rejections") && (!control(r) || r["symbol"] != pair) {
                continue;
            }
            items.push(Marker {
                time: ts(&r[at]),
                label: s(&r[label]).into(),
                detail: s(&r[detail]).into(),
            });
        }
    }
    for r in rows(&v["telemetry"]["agent_brain"]["headlines"]) {
        items.push(Marker {
            time: ts(&r["published_utc"]),
            label: s(&r["source"]).into(),
            detail: s(&r["title"]).into(),
        })
    }
    items.retain(|m| m.time > 0);
    items.sort_by_key(|m| m.time);
    items
}
pub const PERIODS: [(&str, i64); 6] = [
    ("1m", 60),
    ("5m", 300),
    ("15m", 900),
    ("1h", 3600),
    ("4h", 14400),
    ("1d", 86400),
];
pub fn sample_bars(pair: &str, interval: &str) -> Vec<Bar> {
    let step = PERIODS.iter().find(|p| p.0 == interval).unwrap().1;
    let start = Utc::now().timestamp() / step * step - 480 * step;
    let base = if pair.starts_with("BTC") {
        35000.
    } else {
        1200.
    };
    let unscaled = |i: f64| {
        base * (1.
            + (i / 40.).sin() * 0.022
            + (i / 9.).cos() * 0.007
            + (i * 3.1).sin() * 0.002
            + i / 14000.)
    };
    let scale = base / unscaled(480.0);
    let price = |i| unscaled(i) * scale;
    (0..480)
        .map(|i| {
            let open = price(i as f64);
            let close = price(i as f64 + 1.);
            Bar {
                time: start + i * step,
                open,
                close,
                high: open.max(close) * 1.001,
                low: open.min(close) * 0.999,
                volume: 2. + (i as f64).cos(),
            }
        })
        .collect()
}
pub fn demo() -> V {
    let now = Utc::now();
    let stamp = |n: i64| (now - chrono::Duration::seconds(n)).to_rfc3339();
    let mut equity = Vec::new();
    let mut days = Vec::new();
    let mut seed = 1833u64;
    let mut walk = 0.;
    let mut prev = 2000.;
    let mut total = 2000.;
    for i in 0..=720 {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
        walk += ((seed >> 32) as f64 / u32::MAX as f64 - 0.5) * 3.4;
        let t = i as f64;
        total = 2000. + walk + t * 0.081 + (t / 21.).sin() * 4. + (t / 62.).sin() * 11.;
        let at = stamp((720 - i) * 3600);
        for (id, base) in [("strategy_a", total - 1000.), ("strategy_b", 1000.)] {
            equity.push(
                json!({"recorded_at_utc":at,"equity_gbp":format!("{base:.2}"),"account_id":id}),
            );
            if i % 24 == 0 {
                days.push(json!({"account_id":id,"utc_date":&at[..10],"net_pnl_gbp":if id=="strategy_a"{format!("{:.2}",total-prev)}else{"0".into()},"fees_gbp":"0.12","trade_count":1}));
            }
        }
        if i % 24 == 0 {
            prev = total
        }
    }
    days.reverse();
    let a = json!({"account_id":"strategy_a","strategy_id":"trend_breakout","starting_equity_gbp":"1000","cash_gbp":format!("{:.2}",total-1350.)});
    let b = json!({"account_id":"strategy_b","strategy_id":"range_mean_reversion","starting_equity_gbp":"1000","cash_gbp":"1000"});
    let mut markets = Vec::new();
    for (pair, px, regime) in [("BTC/GBP", "35000", "trend"), ("ETH/GBP", "1200", "range")] {
        markets.push(json!({"symbol":pair,"last":px,"regime":regime,"adx":"28.22","rsi":"54.78","spread_bps":"2.82","atr_bps":"104.54","m5_bars":120,"h1_bars":120}));
    }
    let d = json!({"timestamp_utc":stamp(7),"summary":"Mixed headlines. Waiting for the next closed bar.","action_taken":"Market regime retained","effective_sources":{"regime":"regime","news":"regime","macro":"regime","local_model":"paused"},"features":{"trend":1,"range":1,"disrupted":0,"macro_window":false}});
    json!({"mode":"paper","session_id":"example","accounts":[a,b],"equity":equity,"daily_stats":days,"health":{"status":"ok","feed_latency_ms":14,"kill_switch_engaged":false},
 "positions":[{"symbol":"BTC/GBP","account_id":"strategy_a","avg_entry_price":"34680.00","quantity":"0.01"}],
 "trades":[{"symbol":"BTC/GBP","account_id":"strategy_a","filled_at_utc":stamp(7882),"side":"buy","quantity":"0.01","price":"34680.00","fee_amount":"1.39","fee_asset":"GBP","fill_id":"example"}],
 "orders":[],"audit":[{"occurred_at_utc":stamp(23040),"kind":"Paper session started","reason":"Example portfolio"}],"decisions":[d],
 "telemetry":{"venue":"kraken","updated_at_utc":stamp(0),"markets":markets,"agent_brain":{"latest_decision":d,"news_bias":"Mixed","local_model":{"mode":"off"},"headlines":[]}}})
}
