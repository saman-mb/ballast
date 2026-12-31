//! Paper strategy assignments, research and the venue selector shared with onboarding.
use super::*;
use ballast_engine::strategy::library::strategy_catalog;

const VENUES: [(&str, &str, &str); 3] = [
    ("kraken", "Kraken", "BTC/GBP,ETH/GBP"),
    ("coinbase_advanced", "Coinbase", "BTC/USD,ETH/USD"),
    ("binance", "Binance", "BTC/USDT,ETH/USDT"),
];

impl Desk {
    pub fn choose_venue(&mut self, id: &str, pairs: &str) {
        if self.prefs.venue != id {
            self.prefs.venue = id.into();
            self.prefs.symbols = pairs.into();
            self.save();
        }
    }
    pub fn toggle_pair(&mut self, pair: &str) {
        let mut pairs = self.prefs.symbols.split(',').collect::<Vec<_>>();
        if pairs.contains(&pair) {
            if pairs.len() == 1 {
                return;
            }
            pairs.retain(|p| *p != pair);
        } else {
            pairs.push(pair);
        }
        self.prefs.symbols = pairs.join(",");
        self.save();
    }

    pub fn setup_venue(&self, k: Ink) -> El {
        let mut venues = flow();
        let mut symbols = flow();
        for (id, label, markets) in VENUES {
            let active = self.prefs.venue == id;
            venues = venues.child(
                k.button(id, label, active)
                    .h(34.)
                    .on_press(move |s: &mut Desk| s.choose_venue(id, markets)),
            );
            if active {
                for pair in markets.split(',') {
                    let selected = self.prefs.symbols.split(',').any(|p| p == pair);
                    let mut button = k
                        .button(format!("toggle-{pair}"), pair, selected)
                        .h(34.)
                        .role("checkbox")
                        .checked(selected)
                        .on_press(move |s: &mut Desk| s.toggle_pair(pair));
                    if selected {
                        button = button.child(k.icon("check", 14., k.gold));
                    }
                    symbols = symbols.child(button);
                }
            }
        }
        let mut content = col()
            .gap(10.)
            .child(k.label("Exchange"))
            .child(venues)
            .child(k.label("Markets"))
            .child(symbols);
        if self.prefs.venue != "kraken" {
            content = content.child(
                k.label("This market uses fixed exchange rates for paper trading.")
                    .wrap(),
            );
        }
        content
    }

    fn choose_policy(&self, k: Ink, research: bool) -> El {
        flow().children(
            strategy_catalog()
                .iter()
                .enumerate()
                .filter(|(_, spec)| !research || spec.id != "paused")
                .map(|(i, spec)| {
                    let selected = if research { self.research } else { self.slot };
                    k.button(format!("policy-{i}"), &spec.name, i == selected)
                        .h(32.)
                        .a11y_selected(i == selected)
                        .on_press(
                            move |s: &mut Desk| if research { s.research = i } else { s.slot = i },
                        )
                }),
        )
    }

    pub fn strategies(&self, k: Ink, width: f32) -> El {
        let library = strategy_catalog();
        let mut slots = row().gap(16.);
        let can_change = self.writable() && fresh(&self.snap) && !self.busy;
        for (i, account) in ["strategy_a", "strategy_b"].into_iter().enumerate() {
            let active = controls(&self.snap["accounts"]).find(|r| r["account_id"] == account);
            let spec = active.and_then(|a| library.iter().find(|v| a["strategy_id"] == v.id));
            let name = spec.map_or("Unavailable", |v| v.name.as_str());
            let label = if i == 0 { "Slot A" } else { "Slot B" };
            let mut slot = k
                .panel()
                .grow(1.)
                .min_w(0.)
                .gap(9.)
                .child(
                    line()
                        .child(k.tag(label, if i == 0 { k.up } else { k.blue }))
                        .child(space())
                        .child(k.label(spec.map_or("—", |v| v.timeframe.as_str()))),
                )
                .child(k.heading(name).wrap());
            if let Some(owner) =
                active.and_then(|a| a["exit_owner"].as_str().filter(|o| a["strategy_id"] != *o))
            {
                slot = slot.child(
                    k.label(format!(
                        "Existing exits managed by {}",
                        owner.replace('_', " ")
                    ))
                    .color(k.gold)
                    .wrap(),
                );
            }
            if let Some(spec) = spec {
                slot = slot.child(k.label(&spec.tagline).wrap());
            }
            if can_change && spec.is_some_and(|v| v.id != "paused") {
                slot = slot.child(
                    k.button(format!("pause-{i}"), "Pause new entries…", false)
                        .self_start()
                        .on_press(move |s: &mut Desk| {
                            s.confirm(Change::Strategy(account.into(), "paused".into()))
                        }),
                );
            }
            slots = slots.child(slot);
        }
        let selected = &library[self.slot];
        let mut rules = col().gap(12.);
        for (title, value) in [
            ("Entry", &selected.entry_rules),
            ("Exit", &selected.exit_rules),
            ("Warm-up", &selected.warmup_bars),
            ("Parameters", &selected.parameters_summary),
        ] {
            rules = rules.child(
                row()
                    .gap(14.)
                    .child(k.label(title).w(100.))
                    .child(k.body(value).wrap().grow(1.)),
            );
        }
        let mut actions = flow();
        if selected.id != "paused" {
            actions = actions.child(k.action("test-strategy", "Test in Research").on_press(
                |s: &mut Desk| {
                    s.research = s.slot;
                    s.go(Page::Research)
                },
            ));
        }
        if can_change {
            for (account, label) in [
                ("strategy_a", "Assign to A…"),
                ("strategy_b", "Assign to B…"),
            ] {
                let id = selected.id.clone();
                actions = actions.child(
                    k.button(format!("set-{account}"), label, false)
                        .h(34.)
                        .on_press(move |s: &mut Desk| {
                            s.confirm(Change::Strategy(account.into(), id.clone()))
                        }),
                );
            }
        } else {
            actions = actions.child(
                k.label("Assignments need a connected paper session with fresh data.")
                    .wrap()
                    .shrink(),
            );
        }
        let mut conditions = col().gap(9.).child(k.heading("Market conditions"));
        for m in rows(&self.snap["telemetry"]["markets"]) {
            let symbol = s(&m["symbol"]).to_owned();
            conditions=conditions.child(line().child(k.link(format!("open-{symbol}"),&symbol)
                .on_press(move|s:&mut Desk|s.open_market(&symbol)))
                .child(k.tag(s(&m["regime"]),k.blue))
                .child(k.label(format!("ADX {}    ·    RSI {}    ·    {} five-minute bars    ·    {} hourly bars",
                    fixed(&m["adx"],1),fixed(&m["rsi"],1),fixed(&m["m5_bars"],0),fixed(&m["h1_bars"],0))).wrap().grow(1.)));
        }
        col()
            .gap(if width > 800. { 18. } else { 14. })
            .child(slots)
            .child(k.heading("Strategy library"))
            .child(self.choose_policy(k, false))
            .child(
                k.panel()
                    .child(
                        line()
                            .child(k.heading(&selected.name))
                            .child(space())
                            .child(k.tag(&selected.timeframe, k.blue)),
                    )
                    .child(k.body(&selected.how_it_works).wrap())
                    .child(k.divider())
                    .child(rules)
                    .child(actions),
            )
            .child(conditions)
    }

    fn run_research(&mut self) {
        if self.testing || self.bars.is_empty() {
            return;
        }
        let spec = &strategy_catalog()[self.research];
        self.testing = true;
        self.send(Job::Study(research::Request {
            bars: self.bars.clone(),
            interval: self.prefs.interval.clone(),
            pair: self.prefs.pair.clone(),
            strategy: spec.id.clone(),
            stress: self.stress,
            demo: self.prefs.source == Source::Demo,
        }));
    }
    fn stress_at(&mut self, x: f32, w: f32) {
        self.stress = 110 + ((x / w.max(1.)).clamp(0., 1.) * 190.).round() as u32;
    }

    pub fn research_ui(&self, k: Ink, _width: f32) -> El {
        let spec = &strategy_catalog()[self.research];
        let intervals = if spec.id == "trend_breakout" {
            ["1h", "4h"]
        } else {
            ["5m", "15m"]
        };
        let compatible = intervals.contains(&self.prefs.interval.as_str());
        let sterling = self.prefs.pair.ends_with("/GBP");
        let ready = compatible && sterling && !self.testing && !self.bars.is_empty();
        let mut switches = flow().child(k.label("Candle interval"));
        for iv in intervals {
            switches = switches.child(
                k.button(format!("research-{iv}"), iv, self.prefs.interval == iv)
                    .on_press(move |s: &mut Desk| {
                        s.prefs.interval = iv.into();
                        s.request_chart();
                        s.save()
                    }),
            );
        }
        if !compatible {
            switches = switches.child(
                k.label("Select a compatible interval for this strategy.")
                    .color(k.gold),
            );
        }
        let ratio = (self.stress - 110) as f32 / 190.;
        let slider = el()
            .h(28.)
            .grow(1.)
            .key("cost-scale")
            .role("slider")
            .focusable(true)
            .label("Stressed costs relative to base")
            .a11y_value(format!("{}%", self.stress))
            .cursor(rune::Cursor::Pointer)
            .focus_ring(2., 2., k.gold)
            .center_y()
            .child(
                el().w_full()
                    .h(5.)
                    .radius(3.)
                    .fill(k.rule)
                    .child(el().w_frac(ratio).h_full().radius(3.).fill(k.gold))
                    .child(
                        el().size(14., 14.)
                            .fill(k.gold)
                            .radius(7.)
                            .absolute_frac(ratio, 0.)
                            .offset(-7., -4.5),
                    ),
            )
            .on_drag(|s: &mut Desk, d, _| s.stress_at(d.x, d.w))
            .on_key(|s: &mut Desk, key, _| {
                match key.key {
                    Key::Left | Key::Down => s.stress = (s.stress - 1).max(110),
                    Key::Right | Key::Up => s.stress = (s.stress + 1).min(300),
                    Key::Home => s.stress = 110,
                    Key::End => s.stress = 300,
                    _ => return false,
                }
                true
            });
        let mut lab=k.panel().gap(16.)
            .child(line().child(k.icon("research",21.,k.gold)).child(k.heading("Strategy replay"))
                .child(space()).child(k.tag(if self.prefs.source==Source::Demo {"Sample data"} else {"Paper data"},k.gold)))
            .child(k.body("Replay closed candles twice, with normal and stressed costs. Each run starts with independent paper capital. Spreads, market depth and trades are simulated.").wrap())
            .child(self.choose_policy(k,true))
            .child(k.divider())
            .child(line().child(k.metric("Market",&self.prefs.pair,k.fg))
                .child(k.metric("Interval",&self.prefs.interval,k.fg))
                .child(k.metric("Closed candles",self.bars.len().to_string(),k.fg))
                .child(k.link("choose-chart","Choose market").on_press(|s:&mut Desk|s.go(Page::Markets))))
            .child(switches);
        if !sterling {
            lab = lab.child(
                k.label("Select a GBP pair in Markets for this simulation.")
                    .color(k.gold),
            );
        }
        if self.bars.is_empty() {
            lab = lab.child(
                k.label(if self.chart_err.is_empty() {
                    "Waiting for closed candles."
                } else {
                    &self.chart_err
                })
                .color(k.gold),
            );
        }
        lab = lab
            .child(
                line()
                    .gap(19.)
                    .child(k.label("Stressed costs"))
                    .child(slider)
                    .child(figure(format!("{}%", self.stress), 16., k.gold).w(54.)),
            )
            .child(
                line()
                    .child(
                        k.action(
                            "run-replay",
                            if self.testing {
                                "Comparing…"
                            } else {
                                "Run comparison"
                            },
                        )
                        .disabled(!ready)
                        .opacity(if ready { 1. } else { 0.48 })
                        .on_press(Desk::run_research),
                    )
                    .child(
                        k.label("This experiment cannot change your running strategies.")
                            .wrap()
                            .grow(1.),
                    ),
            );
        let mut results = col().gap(12.).child(k.heading("Saved results"));
        if self.prefs.studies.is_empty() {
            results=results.child(k.label("Your last 30 comparisons will appear here. Repeated experiments on the same history are exploratory.").wrap());
        }
        for report in &self.prefs.studies {
            results = results.child(k.panel().child(k.body(report).wrap().selectable(true)));
        }
        col().gap(22.).child(lab).child(results)
    }
}
