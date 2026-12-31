use super::*;

impl Desk {
    pub fn stopped(&self) -> bool {
        self.prefs.source == Source::Managed && !self.forced_demo && !self.writable()
    }

    pub fn can_apply(&self) -> bool {
        let Some(p) = &self.pending else {
            return false;
        };
        if (self.busy && p.action != Change::Halt)
            || (matches!(p.action, Change::Halt | Change::Clear) && p.reason.text.trim().is_empty())
        {
            return false;
        }
        if matches!(p.action, Change::Clear | Change::Start) {
            return self.stopped();
        }
        self.writable()
            && s(&self.snap["session_id"]) == p.session
            && self.snap["revision"].as_u64().unwrap_or(0) == p.revision
            && (!matches!(p.action, Change::Strategy(..) | Change::Shadows(_)) || fresh(&self.snap))
    }

    fn apply(&mut self) {
        if !self.can_apply() {
            return;
        }
        let Some(p) = self.pending.take() else {
            return;
        };
        let reason = p.reason.text.trim().to_owned();
        self.busy = true;
        self.send(match p.action {
            Change::Start => Job::Launch(self.prefs.venue.clone(), self.prefs.symbols.clone()),
            Change::Clear => Job::ClearStopped(reason),
            change => Job::Apply {
                change,
                reason,
                session: p.session,
                revision: p.revision,
            },
        });
    }

    fn review(&self, k: Ink, pending: &Pending) -> El {
        let title = pending.action.describe();
        let message = match &pending.action {
            Change::Strategy(account, _) => {
                let old = controls(&self.snap["accounts"]).find(|a| a["account_id"] == *account)
                    .map_or("unavailable".into(),|a| s(&a["strategy_id"]).replace('_', " "));
                format!("Current strategy is {old}. Existing inventory keeps its original exit policy and can delay new entries.")
            }
            Change::Halt => "Block new entries. Existing positions can still exit under their strategy rules while the engine is running. Check Risk for remaining inventory.".into(),
            Change::Clear => "Allow paper orders on the next start. The managed paper engine must be stopped.".into(),
            Change::Start => format!("Start {} on {}. New portfolios start halted. Existing portfolios retain the recorded switch state.", self.prefs.venue.replace('_'," "), self.prefs.symbols.replace(',', ", ")),
            Change::Shutdown => "Stop monitoring prices and managing positions. Existing paper inventory may remain open.".into(),
            Change::Shadows(_) => "This changes the experimental portfolios only. Both primary strategies stay in place.".into(),
        };
        let mut panel = k
            .panel()
            .key("review")
            .w(464.)
            .padding(24.)
            .role("dialog")
            .label(title.clone())
            .modal(true, |s: &mut Desk| s.pending = None)
            .child(
                line()
                    .child(k.icon("shield", 19., k.gold))
                    .child(k.label("Paper trading").color(k.gold)),
            )
            .child(k.heading(title).wrap())
            .child(k.body(message).wrap());
        let reason = matches!(pending.action, Change::Halt | Change::Clear);
        if reason {
            panel = panel.child(
                k.field("audit-reason", "Reason for the audit log", &pending.reason)
                    .autofocus()
                    .input_budget(rune::InputBudget::chars(250))
                    .on_edit(|s: &mut Desk| {
                        &mut s.pending.as_mut().expect("mounted review").reason
                    }),
            );
        }
        let enabled = self.can_apply();
        if !enabled && !self.busy && (!reason || !pending.reason.text.trim().is_empty()) {
            panel = panel.child(
                k.label("Session data changed. Cancel and review the action again.")
                    .color(k.down)
                    .wrap(),
            );
        }
        panel.child(
            line()
                .child(space())
                .child(
                    k.button("cancel-change", "Cancel", false)
                        .h(36.)
                        .on_press(|s: &mut Desk| s.pending = None),
                )
                .child(
                    k.action("apply-change", "Confirm change")
                        .disabled(!enabled)
                        .opacity(if enabled { 1. } else { 0.42 })
                        .on_press(Desk::apply),
                ),
        )
    }

    pub fn open_palette(&mut self, tx: &mut Tx) {
        if self.pending.is_some() {
            return;
        }
        self.palette = !self.palette;
        self.selection = 0;
        self.query.clear();
        if self.palette {
            tx.focus("search-query", false)
        }
    }

    fn results(&self) -> Vec<(Page, String)> {
        let query = self.query.text.trim().to_lowercase();
        PAGES
            .into_iter()
            .filter_map(|p| self.page_name(p).map(|label| (p, label.to_owned())))
            .chain(
                rows(&self.snap["telemetry"]["markets"])
                    .iter()
                    .map(|r| (Page::Markets, s(&r["symbol"]).to_owned())),
            )
            .filter(|(_, label)| label.to_lowercase().contains(&query))
            .collect()
    }
    fn choose(&mut self, index: usize) {
        if let Some((page, name)) = self.results().get(index) {
            if Some(name.as_str()) == self.page_name(*page) {
                self.go(*page);
            } else {
                self.open_market(name);
            }
        }
    }
    fn find(&self, k: Ink) -> El {
        let matches = self.results();
        let mut entries = col().gap(3.).max_h(357.).scroll(ScrollSpec::default());
        if matches.is_empty() {
            entries = entries.child(k.empty("No results", "Try a page name or market symbol."));
        }
        for (i, (page, label)) in matches.into_iter().enumerate() {
            let selected = self.selection == i;
            let fg = if selected { k.gold } else { k.fg };
            let mut result = k
                .press(format!("search-result-{i}"), &label)
                .h(31.)
                .px(10.)
                .gap(10.)
                .radius(6.)
                .child(k.icon(page.glyph(), 16., fg))
                .child(k.body(label).color(fg))
                .on_press(move |s: &mut Desk| s.choose(i));
            if selected {
                result = result
                    .fill(fg.alpha(0.12))
                    .child(space())
                    .child(k.label("Enter"));
            }
            entries = entries.child(result);
        }
        k.panel()
            .key("palette")
            .w(480.)
            .role("dialog")
            .label("Search Ballast")
            .modal(true, |s: &mut Desk| s.palette = false)
            .child(
                k.field("search-query", "Find a page or market", &self.query)
                    .autofocus()
                    .on_edit(|s: &mut Desk| &mut s.query)
                    .on_input_change(|s: &mut Desk, _| s.selection = 0),
            )
            .child(entries)
    }
    pub fn dialogs(&self, k: Ink) -> El {
        let panel = if let Some(p) = &self.pending {
            self.review(k, p)
        } else {
            self.find(k)
        };
        el().absolute(0., 0.)
            .w_full()
            .h_full()
            .center()
            .fill(rune::Color::BLACK.alpha(0.52))
            .child(panel.shadow(8., 32., rune::Color::BLACK.alpha(0.28)))
    }

    pub fn keyboard(&mut self, key: &KeyEvent, tx: &mut Tx) -> bool {
        if self.pending.is_some() {
            return false;
        }
        if key.is_command('k') {
            self.open_palette(tx);
            return true;
        }
        if self.palette {
            let n = self.results().len();
            match key.key {
                Key::Up if n > 0 => self.selection = (self.selection + n - 1) % n,
                Key::Down if n > 0 => self.selection = (self.selection + 1) % n,
                Key::Enter => {
                    self.choose(self.selection);
                    return true;
                }
                _ => return false,
            }
            tx.scroll_into_view(format!("search-result-{}", self.selection));
            return true;
        }
        key.key == Key::Escape && self.page == Page::Markets && self.charts.escape()
    }
}
