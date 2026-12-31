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
        && snap["health"]["feed_stale"] != true
        && snap["health"]["journal_fault"] != true
        && matches!(s(&snap["health"]["status"]), "ok" | "halt" | "stuck")
}
#[derive(Default, Debug)]
pub struct Portfolio {
    pub points: Vec<(i64, D)>,
    pub cash: Option<D>,
    pub capital: Option<D>,
    pub value: Option<D>,
}
impl Portfolio {
    pub fn from_snapshot(v: &V) -> Self {
        let accounts = controls(&v["accounts"]).collect::<Vec<_>>();
        let combined = |field: &str| {
            let [a, b] = accounts.as_slice() else {
                return None;
            };
            if a["account_id"] == b["account_id"] {
                return None;
            }
            num(&a[field])?.checked_add(num(&b[field])?)
        };
        let capital = combined("starting_equity_gbp");
        let cash = combined("cash_gbp");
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
        self.value?.checked_sub(self.cash?)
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
mod sample;
pub use sample::{demo, sample_bars};
