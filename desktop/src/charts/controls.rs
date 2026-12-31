//! Rune views for the linked market windows. Popovers live outside the scroller.
use super::*;
use rune::{Align, Cursor, Key, ScrollSpec, Side};

impl Desk {
    pub(crate) fn markets(&self, cx: &mut Cx<Self>) -> El {
        self.chart_page(cx, 0)
    }

    pub(super) fn comparison(&self, cx: &mut Cx<Self>) -> El {
        self.chart_page(cx, 1)
    }

    fn chart_page(&self, cx: &mut Cx<Self>, pane: usize) -> El {
        let k = self.ink(cx);
        let page = ["chart-page", "comparison-page"][pane];
        let head = ["chart-head", "comparison-head"][pane];
        let [w, h] = cx
            .layout_size(page)
            .unwrap_or([cx.window_width(), cx.window_height()]);
        let pad = if w < 650. {
            12.
        } else if pane == 0 && cx.window_width() > 1100. {
            28.
        } else {
            17.
        };
        let pad_y = if h < 520. { 12. } else { 22. };
        let zoom_by_metrics = (600. ..940.).contains(&w);
        let header = if pane == 0 {
            self.market_header(k, w, zoom_by_metrics)
        } else {
            self.comparison_header(k)
        };
        let mut header = col()
            .key(head)
            .w_full()
            .gap(12.)
            .child(header.key("market-info"));
        if !self.chart_err.is_empty() && !self.charts.replaying() {
            header = header.child(
                k.label(&self.chart_err)
                    .key("chart-error")
                    .color(k.gold)
                    .wrap(),
            );
        }
        if pane == 0 {
            header = header.child(self.chart_tools(k, zoom_by_metrics).key("chart-tools"));
            if let Some(replay) = &self.charts.replay {
                header = header.child(replay.controls(k, cx).key("replay-controls"));
            }
        }
        if self.charts.tool != Tool::Cursor {
            let hint = match self.charts.tool {
                Tool::Level => "Click a price to mark it",
                _ if self.charts.anchor.is_some() => "Click the end point",
                _ => "Click the start point",
            };
            header = header.child(k.label(format!("{hint}    Esc to cancel")).color(k.gold));
        }
        // Let the header wrap naturally and keep a usable plot even in very short
        // windows. Rune resolves both layout reads in the current commit.
        let minimum = if pane == 1 { 168. } else { 236. };
        let height =
            (h - 2. * pad_y - cx.layout_size(head).map_or(120., |s| s[1]) - 12.).max(minimum);
        let viewport = col()
            .key(format!("{page}-scroll"))
            .w_full()
            .grow(1.)
            .min_h(0.)
            .scroll(ScrollSpec::default())
            .child(
                col()
                    .w_full()
                    .px(pad)
                    .py(pad_y)
                    .gap(12.)
                    .child(header)
                    .child(self.chart_canvas(cx, k, pane, height)),
            );
        let mut view = col()
            .key(page)
            .w_full()
            .grow(1.)
            .min_h(0.)
            .fill(k.bg)
            .child(viewport);
        if let Some(menu) = self.charts.menus[pane] {
            view = view.child(self.chart_menu(k, pane, menu, w, h));
        }
        view
    }

    fn market_header(&self, k: Ink, w: f32, zoom_by_metrics: bool) -> El {
        let pair = self.prefs.pair.clone();
        let selector = k
            .press("chart-instrument", format!("Market {pair}"))
            .gap(6.)
            .h(36.)
            .radius(6.)
            .child(k.heading(pair).font(font(21., 650.)))
            .child(text("⌄").font(font(16., 600.)).color(k.sub))
            .on_press(|s: &mut Desk| s.charts.menus[0] = Some(Menu::Instrument));
        let mut periods = line().gap(2.).padding(3.).fill(k.card).radius(8.);
        for (iv, _) in PERIODS {
            let selected = self.prefs.interval == iv;
            let color = if selected { k.gold } else { k.sub };
            periods = periods.child(
                k.press(format!("chart-period-{iv}"), iv)
                    .a11y_selected(selected)
                    .w(39.)
                    .h(26.)
                    .center()
                    .radius(6.)
                    .fill(if selected { k.gold.alpha(0.13) } else { k.card })
                    .child(text(iv).font(font(13., 600.)).color(color))
                    .on_press(move |s: &mut Desk| {
                        if s.prefs.interval != iv {
                            s.prefs.interval = iv.into();
                            s.request_chart();
                        }
                    }),
            );
        }
        let mut title = flow().w_full().gap(12.).child(selector);
        let metrics = if self.charts.replaying() {
            title = title.child(k.tag("Historical replay", k.gold));
            k.label("Latest quotes hidden").color(k.gold)
        } else {
            let market = market(&self.snap, &self.prefs.pair);
            title = title.child(figure(fixed(&market["last"], 2), 26., k.fg).key("chart-quote"));
            let mut stats = flow().gap(12.).child(k.tag(s(&market["regime"]), k.blue));
            for (label, field, decimals, unit) in [
                ("Spread", "spread_bps", 2, " bp"),
                ("ADX", "adx", 1, ""),
                ("RSI", "rsi", 1, ""),
                ("ATR", "atr_bps", 1, " bp"),
            ] {
                stats = stats.child(line().gap(4.).child(k.label(label)).child(figure(
                    format!("{}{unit}", fixed(&market[field], decimals)),
                    13.,
                    k.fg,
                )));
            }
            stats
        };
        if w > 1060. {
            title.child(metrics).child(space()).child(periods)
        } else {
            col()
                .w_full()
                .gap(9.)
                .child(title.child(space()).child(periods))
                .child(if zoom_by_metrics {
                    flow()
                        .w_full()
                        .child(metrics)
                        .child(space())
                        .child(Self::chart_zoom(k))
                } else {
                    metrics
                })
        }
    }

    fn comparison_header(&self, k: Ink) -> El {
        let mut tools = flow()
            .w_full()
            .child(k.heading(format!("{}   {}", self.prefs.pair, self.prefs.interval)))
            .child(self.style_picker(k, 1))
            .child(self.indicator_picker(k, 1));
        let previous = self.charts.plots[1].previous;
        tools = tools.child(
            k.button("comparison-prior", "Previous period", previous)
                .on_press(move |s: &mut Desk| {
                    s.charts.plots[1].previous = !previous;
                    s.save_chart_layout();
                }),
        );
        let len = self.charts.visible(&self.bars).len();
        let mut view = self.charts.view;
        let range = view.range(len);
        if previous && len > 1 && range.start < range.len() {
            tools = tools.child(
                k.button("comparison-fit", "Fit two periods", false)
                    .on_press(|s: &mut Desk| {
                        let len = s.charts.visible(&s.bars).len();
                        s.charts.view = View {
                            count: (len / 2).max(1),
                            offset: 0.,
                        };
                        s.save_chart_layout();
                    }),
            );
        }
        let hint = if let Some(r) = &self.charts.replay {
            format!(
                "Replay   {} UTC   ·   Controlled from Markets",
                timestamp(r.visible()[r.end - 1].time, "%d %b %Y %H:%M")
            )
        } else {
            "Zoom, cursor and drawings follow Markets".into()
        };
        col()
            .w_full()
            .gap(6.)
            .child(
                tools.child(space()).child(
                    k.button("comparison-close", "Close comparison", false)
                        .on_press(Desk::toggle_comparison),
                ),
            )
            .child(k.label(hint).wrap())
    }

    fn style_picker(&self, k: Ink, pane: usize) -> El {
        command(
            k,
            Menu::Style.key(pane),
            "chart",
            self.charts.plots[pane].style.title(),
            self.charts.menus[pane] == Some(Menu::Style),
        )
        .on_press(move |s: &mut Desk| s.charts.menus[pane] = Some(Menu::Style))
    }

    fn indicator_picker(&self, k: Ink, pane: usize) -> El {
        command(
            k,
            Menu::Indicators.key(pane),
            "indicator",
            "Indicators",
            self.charts.menus[pane] == Some(Menu::Indicators),
        )
        .on_press(move |s: &mut Desk| s.charts.menus[pane] = Some(Menu::Indicators))
    }

    fn chart_tools(&self, k: Ink, zoom_by_metrics: bool) -> El {
        let charts = &self.charts;
        let replay = charts.replaying();
        let alerts = if charts.alerts.is_empty() || replay {
            "Alerts".into()
        } else {
            format!("Alerts ({})", charts.alerts.len())
        };
        let tools = flow()
            .w_full()
            .gap(3.)
            .child(self.style_picker(k, 0))
            .child(self.indicator_picker(k, 0))
            .child(
                command(
                    k,
                    "chart-draw",
                    "draw",
                    charts.tool.title(),
                    charts.tool != Tool::Cursor,
                )
                .on_press(|s: &mut Desk| s.charts.menus[0] = Some(Menu::Draw)),
            )
            .child(
                command(k, "chart-compare", "compare", "Compare", charts.detached)
                    .help("Open a linked chart with separate indicators")
                    .on_press(Desk::toggle_comparison),
            )
            .child(
                command(
                    k,
                    "chart-alerts",
                    "bell",
                    &alerts,
                    charts.menus[0] == Some(Menu::Alerts),
                )
                .disabled(replay)
                .opacity(if replay { 0.5 } else { 1. })
                .on_press(|s: &mut Desk| {
                    if !s.charts.replaying() {
                        s.charts.menus[0] = Some(Menu::Alerts);
                    }
                }),
            )
            .child(
                command(
                    k,
                    "chart-replay",
                    "replay",
                    if replay { "Exit replay" } else { "Replay" },
                    replay,
                )
                .disabled(!replay && self.bars.len() < 2)
                .on_press(|s: &mut Desk, tx: &mut Tx| {
                    tx.instant();
                    s.charts.toggle_replay(&s.bars);
                }),
            )
            .child(
                command(k, "chart-snapshot", "camera", "Snapshot", false)
                    .help("Save a PNG of Markets")
                    .on_press(Desk::capture),
            );
        if zoom_by_metrics {
            tools
        } else {
            tools.child(space()).child(Self::chart_zoom(k))
        }
    }
    fn chart_zoom(k: Ink) -> El {
        let mut zoom = line().gap(3.);
        for (key, label, name, factor) in [
            ("out", "−", "Zoom out", 1.35),
            ("in", "+", "Zoom in", 0.75),
            ("fit", "Fit", "Fit all bars", 0.),
            ("latest", "Latest", "Show latest bars", 1.),
        ] {
            zoom = zoom.child(
                k.button(format!("chart-{key}"), label, false)
                    .label(name)
                    .on_press(move |s: &mut Desk| {
                        let len = s.charts.visible(&s.bars).len();
                        s.charts.view = match key {
                            "fit" => View {
                                count: usize::MAX,
                                offset: 0.,
                            },
                            "latest" => View::default(),
                            _ => {
                                let mut view = s.charts.view;
                                view.zoom(len, factor, 1.);
                                view.range(len);
                                view
                            }
                        };
                        s.save_chart_layout();
                    }),
            );
        }
        zoom
    }

    fn chart_menu(&self, k: Ink, pane: usize, menu: Menu, w: f32, h: f32) -> El {
        let plot = self.charts.plots[pane];
        let entries = match menu {
            Menu::Instrument => {
                let markets = rows(&self.snap["telemetry"]["markets"]);
                let mut list = menu_list();
                for entry in markets {
                    let pair = s(&entry["symbol"]).to_owned();
                    list = list.child(
                        menu_item(k, format!("market-{pair}"), &pair, pair == self.prefs.pair)
                            .on_press(move |s: &mut Desk| {
                                s.charts.menus[0] = None;
                                if s.prefs.pair != pair {
                                    s.prefs.pair.clone_from(&pair);
                                    s.request_chart();
                                }
                            }),
                    );
                }
                if markets.is_empty() {
                    list = list.child(k.label("Waiting for market data"));
                }
                list
            }
            Menu::Style => menu_list().children(STYLES.into_iter().map(|style| {
                menu_item(
                    k,
                    format!("style-{}", style.title()),
                    style.title(),
                    plot.style == style,
                )
                .on_press(move |s: &mut Desk| {
                    s.charts.plots[pane].style = style;
                    s.charts.menus[pane] = None;
                    s.save_chart_layout();
                })
            })),
            Menu::Indicators => {
                let mut list = menu_list();
                for study in STUDIES {
                    let index = study as usize;
                    if study == Study::Volume {
                        list = list.child(k.divider());
                    }
                    list = list.child(
                        menu_item(
                            k,
                            format!("study-{index}"),
                            study.title(),
                            plot.enabled[index],
                        )
                        .on_press(move |s: &mut Desk| {
                            let active = &mut s.charts.plots[pane].enabled[index];
                            *active = !*active;
                            s.save_chart_layout();
                        }),
                    );
                }
                list = list.child(k.divider());
                for (key, label, active) in [
                    ("events", "Event markers", plot.events),
                    ("overview", "Overview strip", plot.overview),
                    ("previous", "Previous period", plot.previous),
                ] {
                    list = list.child(
                        menu_item(k, format!("study-{key}"), label, active).on_press(
                            move |s: &mut Desk| {
                                let view = &mut s.charts.plots[pane];
                                let flag = match key {
                                    "events" => &mut view.events,
                                    "overview" => &mut view.overview,
                                    _ => &mut view.previous,
                                };
                                *flag = !*flag;
                                s.save_chart_layout();
                            },
                        ),
                    );
                }
                list.child(
                    k.label("Previous prices are rebased to this period’s opening price.")
                        .wrap()
                        .padding(6.),
                )
            }
            Menu::Draw => self.drawing_menu(k),
            Menu::Alerts => self.alert_menu(k),
        };
        let width = match menu {
            Menu::Alerts => 310_f32,
            Menu::Indicators => 229.,
            _ => 202.,
        }
        .min(w - 20.);
        let max_h = (h - 22.).max(122.);
        k.panel()
            .key("chart-menu")
            .role("dialog")
            .label(menu.title())
            .w(width)
            .max_h(max_h)
            .shrink()
            .min_h(0.)
            .padding(6.)
            .gap(0.)
            .child(
                col()
                    .w_full()
                    .max_h(max_h - 12.)
                    .shrink()
                    .min_h(0.)
                    .scroll(ScrollSpec::default())
                    .child(entries),
            )
            .anchored_fit(menu.key(pane), Side::Bottom, Align::Start, 6.)
            .anchored_in(["chart-page", "comparison-page"][pane])
            .modal(true, move |s: &mut Desk| s.charts.menus[pane] = None)
    }

    fn drawing_menu(&self, k: Ink) -> El {
        let mut list = menu_list();
        for (key, tool) in [
            ("cursor", Tool::Cursor),
            ("level", Tool::Level),
            ("trend", Tool::Trend),
            ("measure", Tool::Measure),
            ("fib", Tool::Fib),
        ] {
            let label = if tool == Tool::Cursor {
                "Crosshair"
            } else {
                tool.title()
            };
            list = list.child(
                menu_item(k, format!("draw-{key}"), label, self.charts.tool == tool).on_press(
                    move |s: &mut Desk| {
                        s.charts.anchor = None;
                        s.charts.tool = tool;
                        s.charts.menus[0] = None;
                    },
                ),
            );
        }
        list.child(k.divider())
            .child(
                menu_item(k, "draw-undo", "Undo last", false)
                    .disabled(self.charts.drawings.is_empty())
                    .on_press(|s: &mut Desk| {
                        s.charts.drawings.pop();
                    }),
            )
            .child(
                menu_item(k, "draw-clear", "Clear drawings", false).on_press(|s: &mut Desk| {
                    s.charts.drawings.clear();
                    s.charts.anchor = None;
                }),
            )
            .child(
                k.label("Switching charts clears drawings.")
                    .wrap()
                    .padding(6.),
            )
    }

    fn alert_price(&self) -> Option<f64> {
        self.charts
            .quotes
            .get(&self.prefs.pair)
            .copied()
            .or_else(|| self.bars.last().map(|b| b.close))
            .filter(|price| price.is_finite() && *price > 0. && !self.charts.replaying())
    }

    fn target_price(&self, last: f64) -> Option<f64> {
        self.charts
            .target
            .text
            .trim()
            .parse::<f64>()
            .ok()
            .filter(|price| price.is_finite() && *price > 0. && *price != last)
    }

    fn submit_alert(&mut self, tx: &mut Tx) {
        tx.instant();
        if let Some(last) = self.alert_price() {
            if let Some(at) = self.target_price(last) {
                self.charts.arm(&self.prefs.pair, at, last);
                self.charts.target.clear();
            }
        }
    }

    fn alert_menu(&self, k: Ink) -> El {
        let mut list = menu_list()
            .padding(8.)
            .gap(10.)
            .child(k.heading("One-time price alert"))
            .child(
                k.label("Active this session. Alerts for this market pause during replay.")
                    .wrap(),
            );
        if let Some(last) = self.alert_price() {
            let target = self.target_price(last);
            let label = if target.is_some_and(|p| p < last) {
                "At or below"
            } else {
                "At or above"
            };
            list = list
                .child(k.body(format!("{}    {last}", self.prefs.pair)))
                .child(
                    flow()
                        .child(
                            k.field("alert-target", "Target price", &self.charts.target)
                                .w(125.)
                                .on_edit(|s: &mut Desk| &mut s.charts.target)
                                .on_submit(Desk::submit_alert),
                        )
                        .child(
                            k.button("alert-arm", label, false)
                                .disabled(target.is_none())
                                .on_press(Desk::submit_alert),
                        ),
                );
        } else {
            list = list.child(k.label("Waiting for the first quote"));
        }
        for alert in &self.charts.alerts {
            // A price update may remove a row between pointer-down and release.
            let id = alert.id;
            let sign = if alert.above { "≥" } else { "≤" };
            list = list.child(
                line()
                    .key(format!("alert-{id}"))
                    .w_full()
                    .child(
                        k.body(format!("{} {sign} {}", alert.symbol, alert.at))
                            .grow(1.)
                            .truncate(),
                    )
                    .child(
                        k.button(format!("alert-remove-{id}"), "Remove", false)
                            .on_press(move |s: &mut Desk, tx: &mut Tx| {
                                tx.instant();
                                s.charts.alerts.retain(|entry| entry.id != id);
                            }),
                    ),
            );
        }
        list
    }
}

fn menu_list() -> El {
    col().w_full().gap(2.)
}

fn menu_item(k: Ink, key: impl Into<String>, label: &str, selected: bool) -> El {
    let fg = if selected { k.gold } else { k.fg };
    let item = k
        .press(key, label)
        .a11y_selected(selected)
        .w_full()
        .h(30.)
        .px(8.)
        .radius(6.)
        .child(k.body(label).color(fg).grow(1.));
    if selected {
        item.child(k.icon("check", 15., fg))
    } else {
        item
    }
}

fn command(k: Ink, key: &str, icon: &str, label: &str, selected: bool) -> El {
    let fg = if selected { k.gold } else { k.fg };
    let button = k
        .press(key, label)
        .gap(6.)
        .h(30.)
        .px(8.)
        .radius(7.)
        .child(k.icon(icon, 16., if selected { fg } else { k.sub }))
        .child(text(label).font(font(13., 530.)).color(fg));
    if selected {
        button.fill(k.gold.alpha(0.13))
    } else {
        button
    }
}

impl Menu {
    fn key(self, pane: usize) -> &'static str {
        match self {
            Self::Instrument => "chart-instrument",
            Self::Style => ["chart-style", "comparison-style"][pane],
            Self::Indicators => ["chart-indicators", "comparison-indicators"][pane],
            Self::Draw => "chart-draw",
            Self::Alerts => "chart-alerts",
        }
    }
    fn title(self) -> &'static str {
        match self {
            Self::Instrument => "Markets",
            Self::Style => "Chart style",
            Self::Indicators => "Indicators",
            Self::Draw => "Drawing tools",
            Self::Alerts => "Alerts",
        }
    }
}

impl Replay {
    fn controls(&self, k: Ink, cx: &Cx<Desk>) -> El {
        let playing = self.next_step.is_some();
        let len = self.bars.len();
        let mut row = flow().w_full().child(
            k.button(
                "chart-play",
                if playing { "Pause" } else { "Play" },
                playing,
            )
            .on_press(|s: &mut Desk, tx: &mut Tx| {
                if let Some(session) = &mut s.charts.replay {
                    let end = session.end;
                    session.play_pause(tx.clock());
                    if let Some(due) = session.next_step {
                        tx.wake_at(due);
                    }
                    if session.end != end {
                        s.charts.cursor_changed();
                    }
                }
            }),
        );
        for (forward, key, label) in [(false, "chart-back", "−1"), (true, "chart-next", "+1")] {
            row = row.child(
                k.button(key, label, false)
                    .disabled(if forward {
                        self.end == len
                    } else {
                        self.end == 1
                    })
                    .on_press(move |s: &mut Desk| {
                        if let Some(r) = &s.charts.replay {
                            s.charts.seek(if forward { r.end + 1 } else { r.end - 1 });
                        }
                    }),
            );
        }
        let mut speeds = line().gap(2.);
        for speed in [1, 2, 5, 10] {
            speeds = speeds.child(
                k.button(
                    format!("speed-{speed}"),
                    format!("{speed}×"),
                    self.speed == speed,
                )
                .px(6.)
                .on_press(move |s: &mut Desk, tx: &mut Tx| {
                    if let Some(r) = &mut s.charts.replay {
                        r.speed = speed;
                        if r.next_step.is_some() {
                            let due = tx.clock() + 1. / speed as f64;
                            r.next_step = Some(due);
                            tx.wake_at(due);
                        }
                    }
                }),
            );
        }
        let width = cx
            .layout_size("chart-timeline")
            .map_or(1., |s| s[0])
            .max(1.);
        let x = width * (self.end - 1) as f32 / (len - 1) as f32;
        let slider = el()
            .key("chart-timeline")
            .h(26.)
            .min_w(92.)
            .grow(1.)
            .role("slider")
            .range_value(self.end as f64, 1., len as f64)
            .range_step(1.)
            .on_set_value(|s: &mut Desk, n, _| s.charts.seek(n.round() as usize))
            .on_step(|s: &mut Desk, step, _| {
                if let Some(r) = &s.charts.replay {
                    s.charts.seek(r.end.saturating_add_signed(step as isize));
                }
            })
            .focusable(true)
            .focus_ring(2., 1., k.blue)
            .cursor(Cursor::Pointer)
            .label(format!("Replay bar {} of {len}", self.end))
            .child(
                el().absolute(0., 11.)
                    .w_full()
                    .h(4.)
                    .fill(k.raised)
                    .radius(2.),
            )
            .child(el().absolute(0., 11.).w(x).h(4.).fill(k.gold).radius(2.))
            .child(
                el().absolute(x - 5., 8.)
                    .size(10., 10.)
                    .fill(k.gold)
                    .radius(5.),
            )
            .on_drag(|s: &mut Desk, d, _| {
                if let Some(r) = &s.charts.replay {
                    let t = (d.x / d.w.max(1.)).clamp(0., 1.);
                    s.charts
                        .seek(1 + ((r.bars.len() - 1) as f32 * t).round() as usize);
                }
            })
            .on_key(|s: &mut Desk, ev, _| {
                let Some(r) = &s.charts.replay else {
                    return false;
                };
                let end = match ev.key {
                    Key::Left => r.end - 1,
                    Key::Right => r.end + 1,
                    Key::Home => 1,
                    Key::End => r.bars.len(),
                    _ => return false,
                };
                s.charts.seek(end);
                true
            });
        row.child(speeds).child(slider).child(
            k.label(format!(
                "{} / {len}    {} UTC",
                self.end,
                timestamp(self.visible()[self.end - 1].time, "%d %b %H:%M")
            ))
            .color(k.gold),
        )
    }
}
