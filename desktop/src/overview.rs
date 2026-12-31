use super::*;
use rune::{Color, Cursor, Shape};
use rust_decimal::Decimal as D;

const RANGES: [(&str, i64); 6] = [
    ("1D", 1),
    ("1W", 7),
    ("1M", 30),
    ("3M", 90),
    ("1Y", 365),
    ("All", 0),
];

fn band(path: &[[f32; 2]], bottom: f32, color: Color) -> El {
    let mut area = path.to_vec();
    area.push([path[path.len() - 1][0], bottom]);
    area.push([path[0][0], bottom]);
    el().absolute(0., 0.)
        .w_full()
        .h_full()
        .shape(Shape::new().fill(area, color.alpha(0.27)))
        .mask_linear(std::f32::consts::PI, [(0., 1.), (0.9, 0.)])
}

fn nearest(points: &[(i64, D)], at: i64) -> usize {
    let next = points.partition_point(|p| p.0 < at).min(points.len() - 1);
    if next > 0 && points[next - 1].0.abs_diff(at) <= points[next].0.abs_diff(at) {
        next - 1
    } else {
        next
    }
}

impl Desk {
    fn curve(&self, k: Ink, points: &[(i64, D)], width: f32, height: f32) -> El {
        let mut frame = el().key("equity-chart").h(height).w_full();
        if matches!(self.prefs.source, Source::Legacy(_)) && points.is_empty() {
            return frame.center().child(k.empty(
                "Monitoring public telemetry",
                "Open Markets for prices. Attach a desktop session for balances and activity.",
            ));
        }
        if points.len() < 2 {
            return frame.center().child(k.empty(
                "Waiting for equity history",
                "The chart starts with the second portfolio valuation.",
            ));
        }
        let start = points[0].0;
        let (end, last) = points[points.len() - 1];
        let low = points.iter().map(|p| p.1).min().unwrap();
        let high = points.iter().map(|p| p.1).max().unwrap();
        let delta = (high - low).max(D::ONE);
        let bottom = low - (delta - (high - low)) / D::TWO;
        let span = (end - start).max(1);
        let w = (width - 89.).max(50.);
        let h = height - 48.;
        let x = |at: i64| 4. + (at - start) as f32 / span as f32 * w;
        let y = |n: D| 11. + (1. - ((n - bottom) / delta).to_f32().unwrap_or_default()) * h;
        let color = k.sign(Some(last - points[0].1));
        let fmt = if span <= 86400 { "%H:%M" } else { "%d %b" };
        let axis = |v: String| text(v).font(font(11.5, 480.).features("tnum")).color(k.sub);
        for i in 0..=4 {
            let v = bottom + delta * D::from(i) / D::from(4);
            frame = frame.child(el().w(w).h(1.).absolute(4., y(v)).fill(k.rule.alpha(0.64)));
            if (y(v) - y(last)).abs() > 19. {
                frame = frame.child(axis(gbp(Some(v))).absolute(w + 17., y(v) - 7.));
            }
            let t = start + span * i / 4;
            frame = frame.child(axis(date(t, fmt)).absolute((x(t) - 18.).max(0.), height - 18.));
        }
        let path: Vec<_> = points.iter().map(|(t, n)| [x(*t), y(*n)]).collect();
        frame = frame.child(band(&path, h + 12., color));
        let mut shape = Shape::new().stroke(path, 2., color);
        for dx in (0..w as usize).step_by(7) {
            let px = 4. + dx as f32;
            shape = shape.stroke(
                vec![[px, y(last)], [px + 3., y(last)]],
                1.,
                color.alpha(0.5),
            );
        }
        frame = frame
            .child(el().absolute(0., 0.).w_full().h_full().shape(shape))
            .child(
                el().size(15., 15.)
                    .radius(8.)
                    .fill(color.alpha(0.22))
                    .absolute(x(end) - 7.5, y(last) - 7.5)
                    .child(el().size(7., 7.).radius(4.).fill(color))
                    .center(),
            )
            .child(
                k.tag(gbp(Some(last)), color)
                    .absolute(w + 12., y(last) - 12.)
                    .px(6.),
            );
        let fills = || {
            controls(&self.snap["trades"]).take(60).filter_map(|r| {
                let at = ts(&r["filled_at_utc"]);
                (start..=end).contains(&at).then_some((at, r))
            })
        };
        for (at, _) in fills() {
            let mark = points[nearest(points, at)].1;
            frame = frame.child(
                el().size(9., 9.)
                    .radius(5.)
                    .border(2., k.gold)
                    .fill(k.bg)
                    .absolute(x(at) - 4.5, y(mark) - 4.5),
            );
        }
        if let Some((t, v)) = self.range_cursor.and_then(|i| points.get(i)).copied() {
            let msg = if let Some((_, r)) = fills().find(|(at, _)| (x(*at) - x(t)).abs() < 6.) {
                format!(
                    "{}  {}  @ {}",
                    s(&r["symbol"]),
                    s(&r["side"]),
                    s(&r["price"])
                )
            } else {
                format!("{} UTC    {}", date(t, "%d %b %H:%M"), gbp(Some(v)))
            };
            frame = frame
                .child(
                    el().w(1.)
                        .h(h + 12.)
                        .fill(k.sub.alpha(0.7))
                        .absolute(x(t), 4.),
                )
                .child(
                    el().size(10., 10.)
                        .radius(5.)
                        .fill(k.bg)
                        .border(2., color)
                        .absolute(x(t) - 5., y(v) - 5.),
                )
                .child(
                    el().absolute(
                        (x(t) - 112.).clamp(0., w - 224.),
                        if y(v) < 57. { h - 28. } else { 0. },
                    )
                    .h(31.)
                    .w(224.)
                    .px(6.)
                    .radius(7.)
                    .center()
                    .fill(k.raised)
                    .border(1., k.rule)
                    .child(k.label(msg).color(k.fg).truncate()),
                );
        }
        let range_start = self.p.points.len() - points.len();
        frame
            .role("button")
            .label("Equity history. Open fills")
            .focusable(true)
            .cursor(Cursor::Crosshair)
            .on_pointer_move_local(move |s: &mut Desk, p, _| {
                let time = start + (((p.x - 4.) / w).clamp(0., 1.) * span as f32) as i64;
                if let Some(pts) = s.p.points.get(range_start..).filter(|p| !p.is_empty()) {
                    s.range_cursor = Some(nearest(pts, time));
                }
            })
            .on_hover_change(|s: &mut Desk, on, _| {
                if !on {
                    s.range_cursor = None
                }
            })
            .on_press(|s: &mut Desk| {
                s.tab = 0;
                s.go(Page::Activity)
            })
    }

    pub fn overview(&self, k: Ink, width: f32, height: f32, cx: &mut Cx<Self>) -> El {
        let selected = self.prefs.range.min(RANGES.len() - 1);
        let days = RANGES[selected].1;
        let cutoff = if days == 0 {
            0
        } else {
            Utc::now().timestamp() - days * 86400
        };
        let points = &self.p.points[self.p.points.partition_point(|v| v.0 < cutoff)..];
        let mut picker = row()
            .gap(2.)
            .padding(3.)
            .radius(9.)
            .fill(k.card)
            .border(1., k.rule);
        for (i, (label, _)) in RANGES.iter().enumerate() {
            let active = selected == i;
            picker = picker.child(
                k.press(format!("range-{label}"), *label)
                    .size(40., 26.)
                    .radius(6.)
                    .center()
                    .fill(if active { k.raised } else { k.card })
                    .a11y_selected(active)
                    .child(text(*label).font(font(12.5, 570.)).color(if active {
                        k.gold
                    } else {
                        k.sub
                    }))
                    .on_press(move |s: &mut Desk| {
                        s.prefs.range = i;
                        s.range_cursor = None;
                        s.save()
                    }),
            );
        }
        let (start, period) = if days == 0 {
            (self.p.capital, "since inception")
        } else {
            (
                points.first().filter(|_| points.len() >= 2).map(|p| p.1),
                "in view",
            )
        };
        let gain = self.p.value.zip(start).and_then(|(v, s)| v.checked_sub(s));
        let week = Portfolio::week(&self.snap);
        let change = gain
            .and_then(|g| g.checked_div(start?))
            .map(|n| n * D::ONE_HUNDRED);
        let mut change_row = k
            .press("view-performance", "Open performance analytics")
            .gap(8.)
            .radius(6.)
            .on_press(|s: &mut Desk| s.go(Page::Analytics))
            .child(figure(signed(gain), 15., k.sign(gain)));
        if let Some(n) = change {
            change_row = change_row.child(k.tag(format!("{:+.2}%", n.round_dp(2)), k.sign(gain)));
        }
        let headline = row()
            .items_end()
            .gap(15.)
            .child(
                col()
                    .gap(6.)
                    .grow(1.)
                    .min_w(0.)
                    .child(
                        line()
                            .child(k.label("Portfolio value"))
                            .child(k.label("·  GBP")),
                    )
                    .child(
                        figure(
                            gbp(self.p.value),
                            if width > 850. { 46. } else { 36. },
                            k.fg,
                        )
                        .truncate(),
                    )
                    .child(change_row.child(k.label(period))),
            )
            .child(
                col()
                    .items_end()
                    .gap(6.)
                    .child(
                        line()
                            .gap(10.)
                            .child(k.label("This week · UTC"))
                            .child(figure(signed(week), 20., k.sign(week))),
                    )
                    .child(el().h(6.))
                    .child(picker),
            );
        let chart_height = (height - 626.).clamp(175., 365.);
        let actual = cx
            .layout_size("equity-chart")
            .map_or(width, |sz| sz[0])
            .max(340.);
        let mut page =
            col()
                .gap(19.)
                .child(headline)
                .child(self.curve(k, points, actual, chart_height));
        if days != 0 && points.first().is_some_and(|pt| pt.0 > cutoff + 3600) {
            page = page
                .child(k.label("Only part of this period has been recorded. Times are in UTC."));
        }
        let costs = self.history_fees();
        let draw = self.p.drawdown();
        let mut metrics = row()
            .items_center()
            .h(82.)
            .fill(k.card)
            .border(1., k.rule)
            .radius(12.);
        for (i, (label, value, tone, page)) in [
            ("Cash", gbp(self.p.cash), k.fg, Page::Activity),
            ("Exposure", gbp(self.p.exposure()), k.fg, Page::Risk),
            (
                "Drawdown",
                draw.map_or("—".into(), |v| format!("{v:.2}%")),
                k.sign(draw),
                Page::Analytics,
            ),
            ("Fees in history", gbp(costs), k.fg, Page::Analytics),
        ]
        .into_iter()
        .enumerate()
        {
            if i > 0 {
                metrics = metrics.child(el().w(1.).h(44.).fill(k.rule));
            }
            metrics = metrics.child(
                k.press(format!("metric-{i}"), format!("{label} {value}"))
                    .h_full()
                    .grow(1.)
                    .radius(11.)
                    .px(if width > 830. { 22. } else { 14. })
                    .child(k.metric(label, value, tone))
                    .on_press(move |s: &mut Desk| s.go(page)),
            );
        }
        let positions = col()
            .gap(18.)
            .child(self.holdings(k))
            .child(k.divider())
            .child(self.recent(k));
        let lower = if width > 905. {
            row()
                .gap(26.)
                .child(positions.grow(1.7).min_w(0.))
                .child(self.brief(k).grow(1.).min_w(0.).self_start())
        } else {
            col().gap(20.).child(positions).child(self.brief(k))
        };
        page.child(metrics).child(lower)
    }

    pub fn history_fees(&self) -> Option<D> {
        let mut fees = controls(&self.snap["daily_stats"]).peekable();
        fees.peek()?;
        fees.map(|r| num(&r["fees_gbp"])).sum()
    }

    fn holdings(&self, k: Ink) -> El {
        let mut list = col().gap(11.).child(
            line()
                .child(k.heading("Open positions"))
                .child(space())
                .child(
                    k.link("see-markets", "Markets")
                        .on_press(|s: &mut Desk| s.go(Page::Markets)),
                ),
        );
        if !self.snap["positions"].is_array() {
            return list.child(
                k.label(
                    "Position details unavailable. Attach a desktop session to inspect inventory.",
                )
                .key("position-detail-unavailable")
                .wrap(),
            );
        }
        if controls(&self.snap["positions"]).next().is_none() {
            return list.child(
                k.label("No open positions in the two primary portfolios.")
                    .wrap(),
            );
        }
        list = list.child(
            line().children(
                ["Market", "Units", "Avg. entry", "Last price"]
                    .into_iter()
                    .enumerate()
                    .map(|(i, label)| k.label(label).grow(if i == 0 { 1.3 } else { 1. })),
            ),
        );
        for r in controls(&self.snap["positions"]) {
            let sym = s(&r["symbol"]).to_owned();
            let last = &market(&self.snap, &sym)["last"];
            list = list.child(
                k.press(
                    format!("position-{}-{sym}", s(&r["account_id"])),
                    format!("View {sym}"),
                )
                .h(32.)
                .radius(6.)
                .gap(10.)
                .child(
                    line()
                        .grow(1.3)
                        .child(coin(k, &sym))
                        .child(k.body(&sym).font(font(14., 600.)).truncate()),
                )
                .child(k.body(s(&r["quantity"])).truncate().grow(1.))
                .child(k.body(fixed(&r["avg_entry_price"], 2)).truncate().grow(1.))
                .child(k.body(fixed(last, 2)).truncate().grow(1.))
                .on_press(move |s: &mut Desk| s.open_market(&sym)),
            );
        }
        list
    }

    fn recent(&self, k: Ink) -> El {
        let mut events: Vec<_> = controls(&self.snap["trades"])
            .map(|r| {
                (
                    ts(&r["filled_at_utc"]),
                    format!(
                        "{} {} at {}",
                        match s(&r["side"]) {
                            "buy" => "Bought",
                            "sell" => "Sold",
                            other => other,
                        },
                        s(&r["symbol"]),
                        s(&r["price"])
                    ),
                    0,
                )
            })
            .chain(rows(&self.snap["audit"]).iter().map(|r| {
                (
                    ts(&r["occurred_at_utc"]),
                    s(&r["kind"]).replace('_', " "),
                    3,
                )
            }))
            .collect();
        events.sort_by_key(|e| std::cmp::Reverse(e.0));
        let mut top = line().child(k.heading("Recent activity")).child(space());
        if !events.is_empty() && self.prefs.source != Source::Demo {
            let key = self.prefs.record_key("activity");
            let seen = self.prefs.reviewed.get(&key);
            let unread = seen.map(|last| events.iter().take_while(|e| e.0 > *last).count());
            if unread != Some(0) {
                let at = events[0].0;
                let label = unread.map_or("Mark reviewed".into(), |n| format!("Mark {n} reviewed"));
                top = top.child(k.button("review-activity", label, false).on_press(
                    move |s: &mut Desk| {
                        s.prefs.reviewed.insert(key.clone(), at);
                        s.save();
                    },
                ));
            }
        }
        let mut list = col().gap(8.).child(
            top.child(
                k.link("journal", "Journal")
                    .on_press(|s: &mut Desk| s.go(Page::Activity)),
            ),
        );
        if !self.snap["trades"].is_array() && !self.snap["audit"].is_array() {
            return list.child(
                k.label("Trade and audit history unavailable in this session.")
                    .wrap(),
            );
        }
        if events.is_empty() {
            return list.child(k.label("No recent fills or audit events."));
        }
        for (i, (t, detail, tab)) in events.into_iter().take(2).enumerate() {
            list = list.child(
                k.press(format!("recent-{i}"), &detail)
                    .radius(5.)
                    .h(24.)
                    .gap(10.)
                    .child(k.dot(if tab == 0 { k.up } else { k.sub }))
                    .child(k.body(detail).grow(1.).truncate())
                    .child(k.label(self.clock(t)))
                    .on_press(move |s: &mut Desk| {
                        s.tab = tab;
                        s.go(Page::Activity)
                    }),
            );
        }
        list
    }

    fn brief(&self, k: Ink) -> El {
        let brain = &self.snap["telemetry"]["agent_brain"];
        let status = match self.status() {
            "Halted" => "The kill switch is on. New entries are blocked.",
            "Running" | "Simulated" => brain["latest_decision"]["summary"]
                .as_str()
                .unwrap_or("Monitoring market prices. No decision recorded yet."),
            _ => "Waiting for fresh market data.",
        };
        let mut panel = k.panel().gap(12.).child(
            line()
                .child(k.icon("activity", 18., k.up))
                .child(k.heading("Market watch")),
        );
        for r in rows(&self.snap["telemetry"]["markets"]).iter().take(4) {
            let pair = s(&r["symbol"]).to_owned();
            panel = panel.child(
                k.press(format!("watch-{pair}"), format!("Chart {pair}"))
                    .h(27.)
                    .gap(9.)
                    .radius(6.)
                    .child(coin(k, &pair))
                    .child(k.body(&pair))
                    .child(space())
                    .child(k.label(s(&r["regime"])))
                    .child(figure(fixed(&r["last"], 2), 14., k.fg))
                    .on_press(move |s: &mut Desk| s.open_market(&pair)),
            );
        }
        panel.child(k.divider()).child(k.body(status).wrap()).child(
            k.link("ask-analyst", "Ask the analyst")
                .self_start()
                .on_press(|s: &mut Desk| s.go(Page::Analyst)),
        )
    }
}

pub fn coin(k: Ink, pair: &str) -> El {
    let (color, name) = if pair.starts_with("BTC") {
        (k.gold, "BTC")
    } else if pair.starts_with("ETH") {
        (k.blue, "ETH")
    } else {
        (k.sub, "")
    };
    let badge = el()
        .size(24., 24.)
        .radius(12.)
        .fill(color.alpha(0.16))
        .center();
    if name == "ETH" {
        return badge.child(
            el().size(12., 16.).shape(
                Shape::new()
                    .fill(vec![[6., 0.], [11., 8.], [6., 10.], [1., 8.]], color)
                    .fill(vec![[1., 9.5], [6., 12.], [11., 9.5], [6., 16.]], color),
            ),
        );
    }
    badge.child(
        text(if name == "BTC" { "₿" } else { "•" })
            .font(font(15., 620.))
            .color(color),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn edge_positions_and_irregular_samples_use_nearest_mark() {
        let points = [(12, D::ONE), (20, D::ONE), (30, D::ONE)];
        for (at, i) in [(2, 0), (16, 0), (17, 1), (25, 1), (26, 2), (400, 2)] {
            assert_eq!(nearest(&points, at), i);
        }
    }
}
