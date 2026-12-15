use super::*;
use rust_decimal::Decimal as D;
fn curve(ui: &mut Ui, k: Ink, points: &[(i64, D)], height: f32, events: &[V]) -> bool {
    let (r, resp) = ui.allocate_exact_size(vec2(ui.available_width(), height), Sense::click());
    let p = ui.painter_at(r);
    let plot = r.shrink2(vec2(2., 22.));
    let plot = Rect::from_min_max(plot.min, plot.max - vec2(73., 4.));
    if points.len() < 2 {
        p.text(
            r.center(),
            Align2::CENTER_CENTER,
            "Waiting for two portfolio marks",
            FontId::proportional(14.),
            k.sub,
        );
        return false;
    }
    let lo = points.iter().map(|v| v.1).min().unwrap();
    let hi = points.iter().map(|v| v.1).max().unwrap();
    let start = points[0].0;
    let (end, last) = points[points.len() - 1];
    let range = (hi - lo).max(D::ONE);
    let bottom = lo - (range - (hi - lo)) / D::TWO;
    let x = |t: i64| plot.left() + (t - start) as f32 / (end - start).max(1) as f32 * plot.width();
    let y =
        |v: D| plot.bottom() - ((v - bottom) / range).to_f32().unwrap_or_default() * plot.height();
    let c = if last > points[0].1 {
        k.up
    } else if last == points[0].1 {
        k.sub
    } else {
        k.down
    };
    let fmt = if end - start <= 86400 {
        "%H:%M"
    } else {
        "%d %b"
    };
    for i in 0..=4 {
        let v = bottom + range * D::from(i) / D::from(4);
        p.hline(plot.x_range(), y(v), Stroke::new(0.75_f32, k.rule));
        p.text(
            pos2(r.right(), y(v)),
            Align2::RIGHT_CENTER,
            format!("£{v:.2}"),
            FontId::monospace(11.),
            k.sub,
        );
        let t = start + (end - start) * i / 4;
        p.text(
            pos2(x(t), r.bottom() - 2.),
            if i == 0 {
                Align2::LEFT_BOTTOM
            } else {
                Align2::CENTER_BOTTOM
            },
            date(t, fmt),
            FontId::proportional(12.),
            k.sub,
        );
    }
    let mut mesh = Mesh::default();
    let mut path = Vec::new();
    for (i, (t, val)) in points.iter().enumerate() {
        let v = pos2(x(*t), y(*val));
        path.push(v);
        mesh.colored_vertex(v, c.gamma_multiply(0.25));
        mesh.colored_vertex(pos2(v.x, plot.bottom()), c.gamma_multiply(0.01));
        if i > 0 {
            let j = i as u32 * 2;
            mesh.add_triangle(j - 2, j - 1, j);
            mesh.add_triangle(j - 1, j + 1, j)
        }
    }
    p.add(Shape::mesh(mesh));
    p.add(Shape::line(path, Stroke::new(2.0_f32, c)));
    for e in events.iter().filter(|v| control(v)).take(60) {
        let at = ts(&e["filled_at_utc"]);
        if at < start || at > end {
            continue;
        }
        let pt = points[points.partition_point(|q| q.0 < at).min(points.len() - 1)];
        p.circle(
            pos2(x(at), y(pt.1)),
            4.,
            k.card,
            Stroke::new(1.8_f32, k.gold),
        );
    }
    p.circle_filled(pos2(plot.right(), y(last)), 4., c);
    if let Some(pos) = resp.hover_pos() {
        let &(t, v) = points
            .iter()
            .min_by_key(|q| ((x(q.0) - pos.x).abs() * 100.) as i32)
            .unwrap();
        let pt = pos2(x(t), y(v));
        p.vline(pt.x, plot.y_range(), Stroke::new(1.0_f32, k.sub));
        p.circle(pt, 4., k.bg, Stroke::new(2.0_f32, c));
        let label = if let Some(fill) = events
            .iter()
            .filter(|e| control(e))
            .find(|e| (x(ts(&e["filled_at_utc"])) - pos.x).abs() < 6.)
        {
            format!(
                "{}   {}   {}",
                s(&fill["symbol"]),
                s(&fill["side"]),
                s(&fill["price"])
            )
        } else {
            format!("{} UTC    {}", date(t, "%d %b %H:%M"), gbp(Some(v)))
        };
        let anchor = pos2(pt.x.clamp(r.left() + 113., r.right() - 113.), r.top() + 11.);
        p.rect_filled(Rect::from_center_size(anchor, vec2(226., 23.)), 5., k.rule);
        p.text(
            anchor,
            Align2::CENTER_CENTER,
            label,
            FontId::proportional(13.),
            k.fg,
        );
    }
    resp.on_hover_cursor(CursorIcon::Crosshair).clicked()
}
impl Desk {
    pub(super) fn overview(&mut self, ui: &mut Ui) {
        let k = self.k;
        let wide = ui.available_width() > 925.;
        let ranges = [
            ("1D", 1),
            ("1W", 7),
            ("1M", 30),
            ("3M", 90),
            ("1Y", 365),
            ("All", 0),
        ];
        let index = self.prefs.range.min(5);
        let gain = self.p.net();
        let gain_c = if gain.is_some_and(|n| n < D::ZERO) {
            k.down
        } else {
            k.up
        };
        ui.horizontal(|ui| {
            ui.vertical(|ui| {
                k.text(ui, "Total equity   /   Control accounts");
                ui.label(
                    RichText::new(gbp(self.p.value))
                        .font(title(44.))
                        .color(k.fg),
                );
            });
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.with_layout(Layout::top_down(Align::Max), |ui| {
                    k.text(ui, "This week  ·  UTC");
                    let w = Portfolio::week(&self.snap);
                    ui.label(RichText::new(signed(w)).font(title(23.)).color(
                        if w.is_some_and(|n| n < D::ZERO) {
                            k.down
                        } else {
                            k.up
                        },
                    ));
                });
            });
        });
        ui.horizontal(|ui| {
            if k.tag(ui, signed(gain), gain_c).clicked() {
                self.page = Page::Analytics
            }
            k.text(ui, "since inception");
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                for (i, (label, _)) in ranges.iter().enumerate().rev() {
                    if ui.selectable_label(i == index, *label).clicked() {
                        self.prefs.range = i;
                        self.save()
                    }
                }
            });
        });
        let cutoff = if ranges[index].1 == 0 {
            0
        } else {
            Utc::now().timestamp() - ranges[index].1 * 86400
        };
        let points = &self.p.points[self.p.points.partition_point(|v| v.0 < cutoff)..];
        if curve(
            ui,
            k,
            points,
            (ui.ctx().screen_rect().height() * 0.315).clamp(177., 370.),
            rows(&self.snap["trades"]),
        ) {
            self.page = Page::Activity;
            self.tab = 0
        }
        if ranges[index].1 != 0 && points.first().is_some_and(|pt| pt.0 > cutoff + 3600) {
            k.text(ui, "Partial history for this period. Times in UTC.")
        }
        let fees: Option<D> =
            if self.p.capital.is_some() && !rows(&self.snap["daily_stats"]).is_empty() {
                controls(&self.snap["daily_stats"])
                    .map(|r| num(&r["fees_gbp"]))
                    .sum()
            } else {
                None
            };
        k.line(ui);
        ui.columns(4, |cols| {
            let dd = self.p.drawdown();
            for (ui, (key, text, tone, page)) in cols.iter_mut().zip([
                (
                    "Cash",
                    gbp(self.p.capital.map(|_| self.p.cash)),
                    k.fg,
                    Page::Activity,
                ),
                ("Exposure", gbp(self.p.exposure()), k.fg, Page::Risk),
                (
                    "Drawdown",
                    dd.map_or("—".into(), |n| format!("{n:.2}%")),
                    if dd.is_some_and(|n| n < D::ZERO) {
                        k.down
                    } else {
                        k.fg
                    },
                    Page::Analytics,
                ),
                ("Fees in history", gbp(fees), k.fg, Page::Analytics),
            ]) {
                let r = ui
                    .vertical(|ui| {
                        k.value(ui, key, text, tone);
                    })
                    .response;
                if r.interact(Sense::click())
                    .on_hover_cursor(CursorIcon::PointingHand)
                    .clicked()
                {
                    self.page = page
                }
            }
        });
        ui.add_space(6.);
        k.line(ui);
        ui.add_space(6.);
        if wide {
            let w = ui.available_width();
            ui.horizontal_top(|ui| {
                ui.allocate_ui_with_layout(
                    vec2(w * 0.575, 0.),
                    Layout::top_down(Align::Min),
                    |ui| self.holdings(ui),
                );
                ui.add_space(10.);
                ui.allocate_ui_with_layout(
                    vec2(w * 0.425 - 24., 0.),
                    Layout::top_down(Align::Min),
                    |ui| self.brief(ui),
                );
            });
        } else {
            self.holdings(ui);
            self.brief(ui)
        }
    }
    fn holdings(&mut self, ui: &mut Ui) {
        let k = self.k;
        k.heading(ui, "Open positions");
        let mut selected = None;
        if controls(&self.snap["positions"]).next().is_none() {
            k.text(
                ui,
                "No control positions. Cash is available for eligible entries.",
            )
        } else {
            Grid::new("positions")
                .num_columns(4)
                .min_col_width(ui.available_width() / 5.)
                .spacing([12., 9.])
                .show(ui, |ui| {
                    for h in ["Market", "Units", "Avg. entry", "Last"] {
                        k.text(ui, h)
                    }
                    ui.end_row();
                    for r in controls(&self.snap["positions"]) {
                        let sym = s(&r["symbol"]);
                        if ui.link(sym).clicked() {
                            selected = Some(sym.to_string())
                        }
                        ui.monospace(s(&r["quantity"]));
                        ui.monospace(fixed(&r["avg_entry_price"], 2));
                        ui.monospace(fixed(&market(&self.snap, sym)["last"], 2));
                        ui.end_row();
                    }
                });
        }
        ui.add_space(12.);
        k.line(ui);
        ui.horizontal(|ui| {
            k.heading(ui, "Recent activity");
            if ui.link("Journal").clicked() {
                self.page = Page::Activity;
            }
        });
        let mut events = controls(&self.snap["trades"])
            .map(|r| {
                (
                    ts(&r["filled_at_utc"]),
                    format!(
                        "{}   {}   at {}",
                        s(&r["side"]),
                        s(&r["symbol"]),
                        s(&r["price"])
                    ),
                )
            })
            .chain(
                rows(&self.snap["audit"])
                    .iter()
                    .map(|r| (ts(&r["occurred_at_utc"]), s(&r["kind"]).replace('_', " "))),
            )
            .collect::<Vec<_>>();
        events.sort_by_key(|e| std::cmp::Reverse(e.0));
        if !events.is_empty() && self.prefs.source != Source::Demo {
            let key = self.prefs.record_key("activity");
            let since = self.prefs.reviewed.get(&key);
            let count = since.map(|last| events.iter().take_while(|event| event.0 > *last).count());
            if count != Some(0) {
                ui.horizontal_wrapped(|ui| {
                    if let Some(n) = count {
                        k.text(ui, format!("{n} new in recent history"));
                    }
                    if ui.link("Mark reviewed").clicked() {
                        self.prefs.reviewed.insert(key, events[0].0);
                        self.save();
                    }
                });
            }
        }
        if events.is_empty() {
            k.text(ui, "No recent control fills or audit events.")
        }
        for (t, msg) in events.iter().take(4) {
            ui.horizontal(|ui| {
                k.text(ui, self.clock(*t));
                ui.label(msg);
            });
        }
        if let Some(symbol) = selected {
            self.prefs.pair = symbol;
            self.request_chart();
            self.page = Page::Markets
        }
    }
    fn brief(&mut self, ui: &mut Ui) {
        let k = self.k;
        k.paper().show(ui, |ui| {
            ui.set_width(ui.available_width());
            let brain = &self.snap["telemetry"]["agent_brain"];
            k.heading(ui, "What Ballast is doing");
            let halted = self.status() == "Halted";
            ui.label(if halted {
                "The kill switch is engaged. New entries are blocked.".into()
            } else if self.status() != "Running" {
                "Waiting for fresh market data.".into()
            } else {
                format!(
                    "Markets monitored     {}      Open positions     {}",
                    rows(&self.snap["telemetry"]["markets"]).len(),
                    controls(&self.snap["positions"]).count()
                )
            });
            k.line(ui);
            ui.horizontal(|ui| {
                k.text(ui, "Classifier");
                let m = &brain["local_model"];
                ui.colored_label(
                    k.gold,
                    if m["mode"] == "local" {
                        s(&m["action"])
                    } else {
                        s(&m["mode"])
                    },
                );
            });
            k.text(ui, s(&brain["latest_decision"]["summary"]));
            if ui.link("Ask the analyst").clicked() {
                self.page = Page::Analyst
            }
        });
    }
}
