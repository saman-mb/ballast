use super::*;

impl Page {
    pub fn glyph(self) -> &'static str {
        match self {
            Self::Overview => "portfolio",
            Self::Markets => "chart",
            Self::Strategies => "strategy",
            Self::Activity => "activity",
            Self::Analytics => "analytics",
            Self::Analyst => "analyst",
            Self::Research => "research",
            Self::Risk => "shield",
            Self::Settings => "settings",
        }
    }
}

impl Desk {
    pub fn page_name(&self, page: Page) -> Option<&'static str> {
        if !self.snap.is_null() || page == Page::Settings {
            return Some(page.label());
        }
        (page == Page::Overview).then_some("Start here")
    }

    pub fn go(&mut self, page: Page) {
        self.page = page;
        self.palette = false;
        self.range_cursor = None;
        self.query.clear();
    }

    pub fn open_market(&mut self, symbol: &str) {
        self.prefs.pair = symbol.to_owned();
        self.go(Page::Markets);
        self.request_chart();
        self.save();
    }

    pub fn session_settings(&mut self) {
        self.settings_tab = 1;
        self.go(Page::Settings)
    }

    fn nav(&self, k: Ink, page: Page, wide: bool, tight: bool) -> El {
        let label = self.page_name(page).unwrap_or(page.label());
        let active = page == self.page
            || (self.snap.is_null() && self.page != Page::Settings && page == Page::Overview);
        let color = if active { k.gold } else { k.sub };
        let mut item = k
            .press(format!("nav-{}", page.label()), label)
            .a11y_selected(active)
            .h(if tight { 36. } else { 42. })
            .radius(9.)
            .gap(12.)
            .fill(if active {
                k.gold.alpha(0.12)
            } else {
                k.card.alpha(0.)
            })
            .child(k.icon(page.glyph(), 19., color))
            .on_press(move |s: &mut Desk| s.go(page));
        if wide {
            item = item.px(14.).child(
                text(label)
                    .font(font(14., if active { 600. } else { 500. }))
                    .color(if active { color } else { k.fg.alpha(0.85) }),
            );
        } else {
            item = item.center().help(label);
        }
        item
    }

    fn rail(&self, k: Ink, width: f32, height: f32) -> El {
        let wide = width > 100.;
        let tight = height < 680.;
        let mut brand = line()
            .h(if tight { 44. } else { 62. })
            .child(k.icon("keel", 29., k.gold));
        let mut search = k
            .press("open-search", "Search pages and markets")
            .gap(9.)
            .h(34.)
            .radius(8.)
            .border(1., k.rule)
            .child(k.icon("search", 16., k.sub))
            .on_press(|s: &mut Desk, tx: &mut Tx| s.open_palette(tx));
        if wide {
            brand = brand
                .px(10.)
                .child(text("Ballast").font(font(24., 650.)).color(k.fg));
            let shortcut = if cfg!(target_os = "macos") {
                "⌘ K"
            } else {
                "Ctrl K"
            };
            search = search
                .px(10.)
                .child(k.label("Search"))
                .child(space())
                .child(k.label(shortcut).font(font(11., 520.)));
        } else {
            brand = brand.center();
            search = search.center().help("Search pages and markets");
        }
        let mut items = col().gap(4.);
        for page in PAGES[..8].iter().copied() {
            if self.page_name(page).is_none() {
                continue;
            }
            if page == Page::Analyst {
                items = items.child(col().py(if tight { 3. } else { 10. }).child(k.divider()))
            }
            items = items.child(self.nav(k, page, wide, tight))
        }
        let mut rail = col()
            .key("navigation")
            .role("navigation")
            .w(width)
            .h_full()
            .fill(k.card)
            .px(if wide { 14. } else { 10. })
            .pt(10.)
            .pb(14.)
            .gap(if tight { 8. } else { 17. })
            .child(brand)
            .child(search)
            .child(items)
            .child(space());
        if wide && height > 700. {
            let (label, caption) = match self.prefs.source {
                Source::Demo => ("Demo portfolio", "Simulated data"),
                Source::Attach(_) => ("Paper engine", "Attached locally"),
                Source::Managed => ("Paper portfolio", "On this device"),
                Source::Legacy(_) => ("Monitor only", "Read-only session"),
                Source::Welcome => ("Paper trading", "No exchange keys"),
            };
            rail = rail.child(
                k.press("workspace", "Session settings")
                    .gap(10.)
                    .radius(8.)
                    .padding(10.)
                    .child(k.icon("shield", 19., k.gold))
                    .child(
                        col()
                            .gap(3.)
                            .grow(1.)
                            .child(k.body(label).font(font(13., 600.)))
                            .child(k.label(caption).font(font(12., 450.))),
                    )
                    .child(k.icon("right", 14., k.sub))
                    .on_press(|s: &mut Desk| s.session_settings()),
            );
        }
        rail.child(k.divider())
            .child(self.nav(k, Page::Settings, wide, tight))
    }

    fn header(&self, k: Ink, width: f32, pad: f32) -> El {
        let source = match &self.prefs.source {
            Source::Demo => "Demo",
            Source::Managed => "Paper",
            Source::Legacy(_) => "Monitor only",
            Source::Attach(_) => "Paper · Attached",
            Source::Welcome => "Paper only",
        };
        let title = if self.snap.is_null() && self.page != Page::Settings {
            "Start here"
        } else {
            self.page.label()
        };
        let mut header = line()
            .px(pad)
            .gap(14.)
            .h(62.)
            .child(text(title).color(k.fg).font(font(22., 620.)))
            .child(
                k.press("paper-source", "Open session settings")
                    .radius(6.)
                    .child(k.tag(source, k.gold))
                    .on_press(|s: &mut Desk| s.session_settings()),
            );
        if width > 785. && !self.snap.is_null() {
            let venue = match s(&self.snap["telemetry"]["venue"]) {
                "kraken" => "Kraken",
                "coinbase_advanced" => "Coinbase",
                "binance" => "Binance",
                other => other,
            };
            header = header.child(k.label(venue).truncate());
        }
        header = header.child(space());
        if self.prefs.source == Source::Demo && !self.forced_demo {
            header = header.child(
                k.button("connect-paper", "Connect engine", false)
                    .on_press(|s: &mut Desk| s.session_settings()),
            );
        }
        if !self.snap.is_null() {
            let status = self.status();
            let c = match status {
                "Running" | "Simulated" => k.up,
                "Disconnected" | "Halted" => k.down,
                _ => k.gold,
            };
            header = header.child(
                k.press("show-health", "Review engine health")
                    .h(30.)
                    .radius(7.)
                    .px(6.)
                    .gap(8.)
                    .child(k.dot(c))
                    .child(k.body(status).color(c).font(font(13., 550.)))
                    .on_press(|s: &mut Desk| s.go(Page::Risk)),
            );
            if self.writable() && status != "Halted" {
                header = header.child(
                    k.press("halt-paper", "Halt paper trading")
                        .radius(6.)
                        .child(k.tag("Halt trading", k.down))
                        .on_press(|s: &mut Desk| s.confirm(Change::Halt)),
                );
            }
        }
        header
    }

    fn status_bar(&self, k: Ink, pad: f32) -> El {
        let bar = line()
            .key("status-bar")
            .role("status")
            .h(34.)
            .px(pad)
            .gap(14.);
        if !self.notice.is_empty() {
            return bar
                .child(
                    k.label(&self.notice)
                        .color(k.gold)
                        .truncate()
                        .grow(1.)
                        .help(&self.notice),
                )
                .child(
                    k.press("dismiss", "Dismiss")
                        .size(24., 24.)
                        .center()
                        .child(k.icon("close", 15., k.sub))
                        .on_press(|s: &mut Desk| s.notice.clear()),
                );
        }
        if !self.err.is_empty() {
            return bar
                .child(
                    k.label(&self.err)
                        .color(k.down)
                        .truncate()
                        .grow(1.)
                        .help(&self.err),
                )
                .child(
                    k.link("resolve-session", "Session settings")
                        .on_press(|s: &mut Desk| s.session_settings()),
                );
        }
        if self.snap.is_null() {
            return bar.child(k.label("Local workspace  ·  Paper trading only"));
        }
        let feed = &self.snap["health"]["feed_latency_ms"];
        let latency = feed.as_u64().map_or("—".into(), |n| format!("{n} ms"));
        let classifier = s(&self.snap["telemetry"]["agent_brain"]["local_model"]["mode"]);
        let small = |v: String| k.label(v).font(font(12., 480.)).truncate();
        bar.child(k.icon(
            "feed",
            16.,
            if matches!(self.status(), "Running" | "Simulated") {
                k.up
            } else {
                k.gold
            },
        ))
        .child(small(format!("Feed  {latency}")))
        .child(small(format!("Classifier  {classifier}")))
        .child(small(if self.snap["positions"].is_array() {
            format!(
                "Open positions  {}",
                controls(&self.snap["positions"]).count()
            )
        } else {
            format!(
                "Positions across accounts  {}",
                fixed(&self.snap["health"]["open_positions"], 0)
            )
        }))
        .child(space())
        .child(small(
            self.clock(ts(&self.snap["telemetry"]["updated_at_utc"])),
        ))
    }

    pub fn rail_width(width: f32) -> f32 {
        if width >= 1060. {
            204.
        } else {
            66.
        }
    }

    pub fn view(&self, cx: &mut Cx<Self>) -> El {
        let k = self.ink(cx);
        let (width, height) = cx.window_size();
        let rail = Self::rail_width(width);
        let pad = if width > 1100. { 28. } else { 17. };
        let inner = width - rail - 2. * pad;
        let mut desk = col()
            .grow(1.)
            .min_w(0.)
            .h_full()
            .child(self.header(k, inner, pad))
            .child(k.divider());
        if !self.current() && !self.snap.is_null() {
            desk = desk.child(
                line()
                    .key("telemetry-warning")
                    .px(pad)
                    .h(35.)
                    .fill(k.down.alpha(0.1))
                    .child(
                        k.label(if !self.err.is_empty() {
                            "Disconnected. Showing the last known data."
                        } else if self.snap["health"]["journal_fault"] == true {
                            "Decision journal unavailable. New entries are suspended."
                        } else if self.snap["health"]["feed_stale"] == true {
                            "Market feed is stale. Check Risk for the last update."
                        } else {
                            "Telemetry unavailable. Showing the last known data."
                        })
                        .color(k.down),
                    ),
            );
        }
        let welcome = self.snap.is_null() && self.page != Page::Settings;
        if self.page == Page::Markets && !welcome {
            desk = desk.child(self.markets(cx));
        } else {
            let content = if welcome {
                self.welcome(k, inner)
            } else {
                match self.page {
                    Page::Overview => self.overview(k, inner, height, cx),
                    Page::Activity => self.activity(k, inner),
                    Page::Analytics => self.analytics(k, inner),
                    Page::Strategies => self.strategies(k, inner),
                    Page::Analyst => self.analyst_ui(k, inner),
                    Page::Research => self.research_ui(k, inner),
                    Page::Risk => self.risk(k, inner),
                    Page::Settings => self.settings(k, inner),
                    Page::Markets => unreachable!(),
                }
            };
            let key = if welcome {
                "welcome"
            } else {
                self.page.label()
            };
            desk = desk.child(
                col()
                    .grow(1.)
                    .min_h(0.)
                    .key(format!("page-{key}"))
                    .scroll(ScrollSpec::default())
                    .child(col().px(pad).pt(22.).pb(28.).child(content)),
            );
        }
        desk = desk.child(k.divider()).child(self.status_bar(k, pad));
        let mut root = row()
            .key("desk")
            .w_full()
            .h_full()
            .fill(k.bg)
            .child(self.rail(k, rail, height))
            .child(desk);
        if self.palette || self.pending.is_some() {
            root = root.child(self.dialogs(k));
        }
        root
    }
}
