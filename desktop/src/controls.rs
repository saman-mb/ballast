use super::*;
use ballast_engine::strategy::library::strategy_catalog;
impl Desk {
    pub(super) fn welcome(&mut self, ui: &mut Ui) {
        let k = self.k;
        ScrollArea::vertical().show(ui,|ui|{
 ui.add_space(30.);
 ui.horizontal(|ui|{ui.add_space(((ui.available_width()-625.)*0.5).max(0.));ui.vertical(|ui|{
 ui.set_max_width(605.);ui.label(RichText::new("Your paper portfolio").font(title(34.)));
 ui.label("Run a new portfolio on this computer or connect to a paper engine. The engine works independently of the desktop.");
 ui.add_space(14.);
 k.paper().show(ui,|ui|{
 ui.set_width(ui.available_width());k.heading(ui,"On this computer");
 k.text(ui,"New ledgers start halted. Existing portfolios retain the recorded switch state.");
 self.setup(ui);
 ui.horizontal(|ui|{
 if k.action(ui,"Start local portfolio"){
 if self.prefs.source!=Source::Managed{self.switch(Source::Managed)}
 self.confirm(Change::Start);
 }
 if !self.forced_demo&&ui.button("Explore demo").clicked(){self.switch(Source::Demo)}
 });
 });
 self.connection(ui);
 if self.prefs.source==Source::Managed{ui.label("Use Settings to review the kill switch before restarting.");}
 });});
 });
    }
    fn setup(&mut self, ui: &mut Ui) {
        let mut edited = false;
        ui.horizontal_wrapped(|ui| {
            for (id, label, pairs) in [
                ("kraken", "Kraken", "BTC/GBP,ETH/GBP"),
                ("coinbase_advanced", "Coinbase", "BTC/USD,ETH/USD"),
                ("binance", "Binance", "BTC/USDT,ETH/USDT"),
            ] {
                if ui
                    .selectable_value(&mut self.prefs.venue, id.into(), label)
                    .changed()
                {
                    self.prefs.symbols = pairs.into();
                    edited = true
                }
            }
        });
        let quote = match self.prefs.venue.as_str() {
            "kraken" => "GBP",
            "binance" => "USDT",
            _ => "USD",
        };
        ui.horizontal(|ui| {
            for base in ["BTC", "ETH"] {
                let pair = format!("{base}/{quote}");
                let mut items = self
                    .prefs
                    .symbols
                    .split(',')
                    .map(str::to_string)
                    .collect::<Vec<_>>();
                let mut on = items.contains(&pair);
                if ui.checkbox(&mut on, &pair).changed() {
                    if on {
                        items.push(pair)
                    } else if items.len() > 1 {
                        items.retain(|p| *p != pair)
                    }
                    self.prefs.symbols = items.join(",");
                    edited = true;
                }
            }
        });
        if quote != "GBP" {
            self.k
                .text(ui, "This venue uses fixed paper FX assumptions.")
        }
        if edited {
            self.save()
        }
    }
    fn connection(&mut self, ui: &mut Ui) {
        if self.forced_demo {
            self.k.text(
                ui,
                "Standalone demo. Restart without --demo to connect a paper engine.",
            );
            return;
        }
        let k = self.k;
        ui.add_space(8.);
        k.heading(ui, "Attach to an existing engine");
        k.text(
            ui,
            "Choose the directory passed to the engine’s --desktop-dir option.",
        );
        ui.horizontal(|ui| {
            ui.add(
                TextEdit::singleline(&mut self.path)
                    .hint_text("Session directory")
                    .desired_width(360.),
            );
            if ui
                .add_enabled(!self.path.trim().is_empty(), Button::new("Connect"))
                .clicked()
            {
                self.switch(Source::Attach(self.path.trim().into()))
            }
        });
        ui.horizontal(|ui| {
            k.text(ui, "Legacy engine on localhost");
            ui.add(DragValue::new(&mut self.monitor).range(1..=65535));
            if ui.button("Monitor only").clicked() {
                self.switch(Source::Legacy(self.monitor))
            }
        });
    }
    pub(super) fn settings(&mut self, ui: &mut Ui) {
        let k = self.k;
        k.heading(ui, "Workspace");
        let mut changed = false;
        ui.horizontal_wrapped(|ui| {
            for n in ["System", "Dark", "Light"] {
                if ui
                    .selectable_value(&mut self.prefs.theme, n.into(), n)
                    .changed()
                {
                    let dark = if n == "System" {
                        ui.ctx().system_theme() != Some(Theme::Light)
                    } else {
                        n == "Dark"
                    };
                    self.k = Ink::new(dark);
                    self.k.apply(ui.ctx(), dark);
                    changed = true;
                }
            }
            changed |= ui
                .checkbox(&mut self.prefs.local_time, "Local event times")
                .changed();
        });
        k.text(
            ui,
            "Accounts use GBP. Candle timestamps and weekly boundaries use UTC.",
        );
        if ui
            .checkbox(
                &mut self.prefs.privacy,
                "Hide money in the tray and notifications",
            )
            .changed()
        {
            if let Some(tray) = &self.tray {
                tray.set_private(self.prefs.privacy)
            }
            changed = true
        }
        changed |= ui
            .checkbox(
                &mut self.prefs.notifications,
                "Notify on fills, price alerts and health changes",
            )
            .changed();
        if self.prefs.notifications {
            ui.horizontal(|ui| {
                changed |= ui.checkbox(&mut self.prefs.quiet, "Quiet hours").changed();
                if self.prefs.quiet {
                    changed |= ui
                        .add(DragValue::new(&mut self.prefs.from).range(0..=23))
                        .changed();
                    ui.label("to");
                    changed |= ui
                        .add(DragValue::new(&mut self.prefs.to).range(0..=23))
                        .changed();
                    k.text(ui, "Local time");
                }
            });
        }
        if !self.forced_demo {
            ui.horizontal(|ui| {
                let mut launch = self.prefs.launch;
                let mut resume = self.prefs.resume;
                if ui.checkbox(&mut launch, "Launch at login").changed() {
                    self.send(Job::Login(launch, launch && resume))
                }
                if launch
                    && self.prefs.source == Source::Managed
                    && ui
                        .checkbox(&mut resume, "Resume this paper engine at login")
                        .changed()
                {
                    self.send(Job::Login(true, resume))
                }
            });
        }
        if self.tray.is_some() {
            k.text(ui,"Closing the window keeps the tray running. Quitting the desktop leaves the engine running.")
        } else {
            k.text(
                ui,
                "No tray available. Closing this window exits the desktop only.",
            )
        }
        k.line(ui);
        k.heading(ui, "Local analyst");
        k.text(ui,"Optionally use a local chat model to classify questions. Only your question goes to the model. The trading classifier is separate.");
        ui.horizontal_wrapped(|ui| {
            k.text(ui, "127.0.0.1");
            if ui
                .add(DragValue::new(&mut self.prefs.model_port).range(1..=65535))
                .changed()
            {
                self.models.clear();
                self.prefs.model.clear();
                changed = true
            }
            if ui.button("Find local models").clicked() {
                self.send(Job::Discover(self.prefs.model_port))
            }
            changed |= ui
                .selectable_value(&mut self.prefs.model, String::new(), "Built-in")
                .changed();
            for id in &self.models {
                changed |= ui
                    .selectable_value(&mut self.prefs.model, id.clone(), id)
                    .changed()
            }
        });
        if !self.forced_demo {
            ui.collapsing("Set up a local model", |ui| {
                let _ = self.local.show(ui);
            });
        }
        if !self.prefs.model.is_empty() {
            k.text(ui, format!("Selected model    {}", self.prefs.model))
        }
        changed |= ui
            .checkbox(
                &mut self.prefs.remember,
                "Remember the last 20 questions on this device",
            )
            .changed();
        if ui.button("Delete conversation").clicked() {
            self.prefs.history.clear();
            changed = true
        }
        if changed {
            self.save()
        }
        k.line(ui);
        k.heading(ui, "Paper session");
        ui.label(format!("Current source    {:?}", self.prefs.source));
        k.text(ui, format!("Profile    {}", self.root.display()));
        if !self.forced_demo {
            if self.prefs.source != Source::Managed {
                if ui.button("Connect to local portfolio").clicked() {
                    self.switch(Source::Managed)
                }
            } else if !self.writable() {
                self.setup(ui);
                ui.horizontal(|ui| {
                    if ui.button("Start engine").clicked() {
                        self.confirm(Change::Start)
                    }
                    if ui.button("Clear stopped switch…").clicked() {
                        self.confirm(Change::Clear)
                    }
                });
                k.text(ui,"Keep markets with open positions subscribed. The engine checks this during recovery.");
            } else if ui.button("Stop engine…").clicked() {
                self.confirm(Change::Shutdown)
            }
            self.connection(ui);
            if ui.button("Explore example data").clicked() {
                self.switch(Source::Demo)
            }
        }
        if ui.button("Quit desktop").clicked() {
            self.quit = true;
            ui.ctx().send_viewport_cmd(ViewportCommand::Close)
        }
    }
    pub(super) fn markets(&mut self, ui: &mut Ui) {
        let mut changed = false;
        ui.horizontal_wrapped(|ui| {
            for m in rows(&self.snap["telemetry"]["markets"]) {
                let sym = s(&m["symbol"]);
                changed |= ui
                    .selectable_value(&mut self.prefs.pair, sym.into(), sym)
                    .changed();
            }
            ui.separator();
            for (i, _) in PERIODS {
                changed |= ui
                    .selectable_value(&mut self.prefs.interval, i.into(), i)
                    .changed()
            }
        });
        if changed {
            self.request_chart()
        }
        if self.charts.replaying() {
            ui.colored_label(
                self.k.gold,
                "Historical replay    /    Latest quotes hidden",
            );
        } else {
            let m = market(&self.snap, &self.prefs.pair);
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new(fixed(&m["last"], 2)).font(title(24.)));
                self.k.text(
                    ui,
                    format!(
                        "{}   /   spread {} bp     ADX {}     RSI {}     ATR {} bp",
                        s(&m["regime"]),
                        fixed(&m["spread_bps"], 2),
                        fixed(&m["adx"], 1),
                        fixed(&m["rsi"], 1),
                        fixed(&m["atr_bps"], 1)
                    ),
                );
            });
        }
        if !self.chart_err.is_empty() {
            ui.colored_label(self.k.gold, &self.chart_err);
        }
        let markers = markers(&self.snap, &self.prefs.pair);
        self.charts.show(
            ui,
            &self.prefs.pair,
            &self.prefs.interval,
            &self.bars,
            &markers,
        )
    }
    pub(super) fn strategies(&mut self, ui: &mut Ui) {
        let k = self.k;
        let library = strategy_catalog();
        k.heading(ui, "Control assignments");
        ui.columns(2, |cols| {
            for (i, col) in cols.iter_mut().enumerate() {
                let name = ["strategy_a", "strategy_b"][i];
                let active = controls(&self.snap["accounts"]).find(|a| a["account_id"] == name);
                let current = active
                    .and_then(|a| library.iter().find(|spec| spec.id == a["strategy_id"]))
                    .map(|a| a.name.clone())
                    .unwrap_or_else(|| "Unavailable".into());
                let other_owner = active
                    .and_then(|a| {
                        a["exit_owner"]
                            .as_str()
                            .filter(|id| a["strategy_id"] != *id)
                    })
                    .map(|owner| owner.replace('_', " "));
                k.paper().show(col, |ui| {
                    ui.set_width(ui.available_width());
                    k.text(ui, format!("Slot {}", ["A", "B"][i]));
                    k.heading(ui, current);
                    if let Some(owner) = other_owner {
                        k.text(ui, format!("Existing exits managed by {owner}"));
                    }
                    if ui
                        .add_enabled(self.writable(), Button::new("Pause new entries…"))
                        .clicked()
                    {
                        self.confirm(Change::Strategy(name.into(), "paused".into()))
                    }
                });
            }
        });
        ui.add_space(12.);
        k.heading(ui, "Strategy library");
        ui.horizontal_wrapped(|ui| {
            for (i, spec) in library.iter().enumerate() {
                ui.selectable_value(&mut self.slot, i, &spec.name);
            }
        });
        let spec = &library[self.slot];
        k.line(ui);
        ui.heading(&spec.name);
        ui.label(&spec.how_it_works);
        for (t, v) in [
            ("Entry", &spec.entry_rules),
            ("Exit", &spec.exit_rules),
            ("Warm-up", &spec.warmup_bars),
            ("Parameters", &spec.parameters_summary),
        ] {
            ui.add_space(3.);
            k.text(ui, t);
            ui.label(v);
        }
        ui.horizontal_wrapped(|ui| {
            for (i, a) in ["strategy_a", "strategy_b"].iter().enumerate() {
                if ui
                    .add_enabled(
                        self.writable(),
                        Button::new(format!("Assign to {}…", ["A", "B"][i])),
                    )
                    .clicked()
                {
                    self.confirm(Change::Strategy(a.to_string(), spec.id.clone()))
                }
            }
            if spec.id != "paused" && ui.button("Test in research").clicked() {
                self.research = self.slot;
                self.page = Page::Research
            }
        });
        ui.add_space(10.);
        k.line(ui);
        k.heading(ui, "Current conditions");
        for m in rows(&self.snap["telemetry"]["markets"]) {
            ui.horizontal_wrapped(|ui| {
                ui.label(s(&m["symbol"]));
                k.text(
                    ui,
                    format!(
                        "{}  /  ADX {}    RSI {}    {} five-minute bars    {} hourly bars",
                        s(&m["regime"]),
                        fixed(&m["adx"], 1),
                        fixed(&m["rsi"], 1),
                        m["m5_bars"],
                        m["h1_bars"]
                    ),
                );
            });
        }
        k.text(ui,"The engine evaluates each closed bar. Market conditions alone cannot confirm an entry.");
    }
    pub(super) fn research_ui(&mut self, ui: &mut Ui) {
        let k = self.k;
        k.heading(ui, "Strategy laboratory");
        k.text(ui,"Isolated replay using the chart’s closed candles. Each comparison starts with independent paper capital. Book depth, spread and prints are hypothetical.");
        let lib = strategy_catalog();
        ui.horizontal_wrapped(|ui| {
            for (i, spec) in lib.iter().enumerate().filter(|(_, r)| r.id != "paused") {
                ui.selectable_value(&mut self.research, i, &spec.name);
            }
        });
        ui.horizontal_wrapped(|ui| {
            ui.label(format!(
                "{}   {}   {} bars",
                self.prefs.pair,
                self.prefs.interval,
                self.bars.len()
            ));
            if ui.link("Choose chart").clicked() {
                self.page = Page::Markets
            }
            let iv = if lib[self.research].id == "trend_breakout" {
                "1h"
            } else {
                "5m"
            };
            if self.prefs.interval != iv && ui.button(format!("Use {iv} candles")).clicked() {
                self.prefs.interval = iv.into();
                self.request_chart()
            }
        });
        ui.add(
            Slider::new(&mut self.stress, 110..=300)
                .suffix("%")
                .text("Stressed costs relative to base"),
        );
        if ui
            .add_enabled(
                !self.testing && !self.bars.is_empty(),
                Button::new("Run comparison"),
            )
            .clicked()
        {
            self.testing = true;
            self.send(Job::Study(research::Request {
                bars: self.bars.clone(),
                interval: self.prefs.interval.clone(),
                pair: self.prefs.pair.clone(),
                strategy: lib[self.research].id.clone(),
                stress: self.stress,
                demo: self.prefs.source == Source::Demo,
            }));
        }
        if self.testing {
            ui.spinner();
        }
        k.line(ui);
        k.heading(ui, "Saved results");
        if self.prefs.studies.is_empty() {
            k.text(ui,"Run a comparison to save its results locally. Repeated experiments on the same history are exploratory.")
        }
        for t in &self.prefs.studies {
            k.paper().show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(t);
            });
        }
    }
}
