//! Session evidence and local annotations. All amounts and controls come from the engine.
use super::*;

const TABS: [(&str, &str, &str); 7] = [
    ("Fills", "trades", "filled_at_utc"),
    ("Orders", "orders", "created_at_utc"),
    ("Decisions", "decisions", "timestamp_utc"),
    ("Audit", "audit", "occurred_at_utc"),
    ("Rejections", "rejections", "rejected_at_utc"),
    ("Signals", "signals", "received_at_utc"),
    ("Changes", "strategy_changes", "changed_at"),
];

fn event_title(field: &str, r: &V) -> String {
    match field {
        "trades" => format!(
            "{} {}    {} at {}    ·    Fee {} {}",
            s(&r["side"]),
            s(&r["symbol"]),
            s(&r["quantity"]),
            s(&r["price"]),
            s(&r["fee_amount"]),
            s(&r["fee_asset"])
        ),
        "orders" => format!(
            "{} {}    {}    {}",
            s(&r["side"]),
            s(&r["symbol"]),
            s(&r["order_type"]),
            s(&r["status"])
        ),
        "decisions" => r["summary"]
            .as_str()
            .unwrap_or_else(|| s(&r["action_taken"]))
            .into(),
        "rejections" => format!(
            "{}    {}    {}",
            s(&r["symbol"]),
            s(&r["account_id"]),
            s(&r["reason"])
        ),
        "signals" => format!(
            "{}   {}   {}",
            s(&r["symbol"]),
            s(&r["side"]),
            s(&r["intent"])
        ),
        "strategy_changes" => format!(
            "{}    {} to {}",
            s(&r["account_id"]),
            s(&r["previous"]),
            s(&r["active"])
        ),
        _ => format!("{}    {}", s(&r["kind"]), s(&r["reason"])),
    }
}

impl Desk {
    fn record_detail(&self, k: Ink, r: &V) -> El {
        let mut details = col().gap(9.).px(12.).pb(14.);
        if let Some(fields) = r.as_object() {
            for (key, v) in fields.iter().filter(|(_, v)| !v.is_null()) {
                let value = v
                    .as_str()
                    .map(str::to_owned)
                    .unwrap_or_else(|| serde_json::to_string_pretty(v).unwrap_or_default());
                details = details.child(
                    row()
                        .gap(12.)
                        .child(k.label(key.replace('_', " ")).wrap().w(172.))
                        .child(k.body(value).grow(1.).wrap().selectable(true)),
                );
            }
        }
        if let Some(sym) = r["symbol"].as_str() {
            let name = sym.to_owned();
            details = details.child(
                k.link("activity-market", "Open market")
                    .self_start()
                    .on_press(move |s: &mut Desk| s.open_market(&name)),
            );
        }
        if let Some(fill) = r["fill_id"].as_str() {
            let key = self.prefs.record_key(fill);
            details = details.child(k.label("Private note and tags")).child(
                rune::text_input(&self.note, font(14., 450.))
                    .key("fill-note")
                    .label("Private note and tags")
                    .placeholder("Add a note on this device", k.sub)
                    .min_h(74.)
                    .max_h(180.)
                    .padding(11.)
                    .radius(8.)
                    .fill(k.bg)
                    .color(k.fg)
                    .input_budget(rune::InputBudget::chars(2000))
                    .return_inserts_newline(true)
                    .on_edit(|s: &mut Desk| &mut s.note)
                    .on_input_change(move |s: &mut Desk, _| {
                        if s.note.text.is_empty() {
                            s.prefs.notes.remove(&key);
                        } else {
                            s.prefs.notes.insert(key.clone(), s.note.text.clone());
                        }
                        s.save();
                    }),
            );
        }
        details
    }

    fn fill_columns(&self, k: Ink, width: f32, trade: Option<&V>) -> El {
        let wide = width >= 885.;
        let mut cells = line().grow(1.).min_w(0.).gap(8.);
        let (market, action, amount, price, fee, slot) = if let Some(r) = trade {
            let symbol = s(&r["symbol"]);
            let mut market = line().gap(8.);
            if wide {
                market = market.child(overview::coin(k, symbol));
            }
            let market = market.child(k.body(symbol).font(font(13., 600.)).truncate());
            let side = match s(&r["side"]) {
                "buy" => k.tag("Buy", k.up),
                "sell" => k.tag("Sell", k.down),
                other => k.tag(other, k.sub),
            };
            let amount = |value: String| figure(&value, 13., k.fg).truncate().help(value);
            let slot = if r["account_id"] == "strategy_a" {
                "A"
            } else {
                "B"
            };
            (
                market,
                side,
                amount(s(&r["quantity"]).to_owned()),
                amount(s(&r["price"]).to_owned()),
                amount(format!("{} {}", s(&r["fee_amount"]), s(&r["fee_asset"]))),
                k.label(slot),
            )
        } else {
            (
                k.label("Market"),
                k.label("Side"),
                k.label("Units"),
                k.label("Price"),
                k.label("Fee"),
                k.label("Slot"),
            )
        };
        cells = cells
            .child(market.grow(1.3).min_w(0.))
            .child(line().w(58.).child(action))
            .child(amount.grow(0.9).min_w(0.))
            .child(price.grow(1.).min_w(0.))
            .child(fee.grow(1.1).min_w(0.));
        if wide {
            cells = cells.child(slot.w(42.));
        }
        cells
    }

    pub fn activity(&self, k: Ink, width: f32) -> El {
        let tabs = flow().children(TABS.iter().enumerate().map(|(i, (title, _, _))| {
            k.button(format!("events-{i}"), *title, self.tab == i)
                .h(32.)
                .on_press(move |s: &mut Desk| {
                    s.tab = i;
                    s.selected_record = None;
                    s.note.clear()
                })
        }));
        let (name, field, at) = TABS[self.tab];
        let query = self.filter.text.trim().to_lowercase();
        // Shifting rows must never intercept a click on a newly opened note editor.
        let mut list = k.panel().gap(4.).instant_changes();
        let mut count = 0;
        for (i, r) in rows(&self.snap[field]).iter().enumerate() {
            if self.tab < 2 && !control(r) {
                continue;
            }
            let fill = r["fill_id"].as_str().map(|id| self.prefs.record_key(id));
            let note = fill.as_ref().and_then(|id| self.prefs.notes.get(id));
            if !query.is_empty()
                && !r.to_string().to_lowercase().contains(&query)
                && !note.is_some_and(|v| v.to_lowercase().contains(&query))
            {
                continue;
            }
            let id = fill
                .clone()
                .unwrap_or_else(|| format!("{field}-{}-{i}", s(&r[at])));
            let selected = self.selected_record.as_ref() == Some(&id);
            if count == 0 && self.tab == 0 {
                list = list.child(
                    line()
                        .key("fill-headings")
                        .px(10.)
                        .py(4.)
                        .gap(12.)
                        .child(el().w(15.))
                        .child(k.label("Filled at").w(168.))
                        .child(self.fill_columns(k, width, None))
                        .child(el().w(16.)),
                );
            }
            if count != 0 || self.tab == 0 {
                list = list.child(k.divider().key(format!("rule-{i}")));
            }
            let title = event_title(field, r);
            let mut event = k
                .press(format!("event-{i}"), &title)
                .gap(12.)
                .px(10.)
                .py(14.)
                .radius(7.)
                .child(k.icon(
                    if selected { "down" } else { "right" },
                    15.,
                    if selected { k.gold } else { k.sub },
                ))
                .expanded(selected)
                .child(k.label(self.clock(ts(&r[at]))).w(168.).truncate())
                .child(if self.tab == 0 {
                    self.fill_columns(k, width, Some(r))
                } else {
                    k.body(title).wrap().grow(1.)
                })
                .on_press(move |s: &mut Desk| {
                    s.selected_record = (!selected).then(|| id.clone());
                    s.note.replace_text(
                        fill.as_ref()
                            .and_then(|k| s.prefs.notes.get(k))
                            .cloned()
                            .unwrap_or_default(),
                    );
                });
            if self.tab == 0 {
                event = event.child(if note.is_some() {
                    k.icon("draw", 16., k.gold).help("Private note")
                } else {
                    el().w(16.)
                });
            }
            list = list.child(event);
            if selected {
                list = list.child(self.record_detail(k, r).key(format!("details-{i}")));
            }
            count += 1;
        }
        if !self.snap[field].is_array() {
            list = list.child(k.empty(
                "Records unavailable",
                "Attach a desktop session to read the paper ledger.",
            ));
        } else if count == 0 {
            list = list.child(k.empty(
                "No matching records",
                if query.is_empty() {
                    "New events will appear as the engine records them."
                } else {
                    "Try a different symbol, date or keyword."
                },
            ));
        }
        col().gap(18.).child(tabs)
            .child(line().child(k.heading(format!("{name}  ·  {count}"))).child(space())
                .child(k.field("history-filter","Search records and notes",&self.filter).w(276.)
                    .on_edit(|s:&mut Desk|&mut s.filter)))
            .child(list)
            .child(k.label("Fills and orders show the two primary portfolios. Other tabs also include experiments.").wrap())
    }

    pub fn analytics(&self, k: Ink, width: f32) -> El {
        let w = &self.snap["weekly"]["cohorts"]["control"];
        let mut summary = k.panel().child(k.heading("Weekly performance"));
        if w["complete_weeks"].as_u64().unwrap_or_default() > 0 {
            let net = num(&w["net_pnl_after_api_cost_gbp"]);
            let worst = num(&w["worst_week_gbp"]);
            summary = summary
                .child(
                    line()
                        .child(k.metric("After costs", signed(net), k.sign(net)))
                        .child(k.metric(
                            "Positive weeks",
                            format!("{} / {}", w["green_weeks"], w["complete_weeks"]),
                            k.fg,
                        ))
                        .child(k.metric("Worst week", signed(worst), k.sign(worst))),
                )
                .child(k.divider())
                .child(
                    flow().gap(15.).children(
                        [
                            ("Fees", "fees_gbp"),
                            ("Slippage", "slippage_gbp"),
                            ("Max drawdown (bp)", "max_drawdown_bps"),
                            ("Longest losing streak", "longest_red_streak"),
                            ("Trades", "trade_count"),
                        ]
                        .into_iter()
                        .map(|(label, key)| {
                            let value = if key.ends_with("_gbp") {
                                gbp(num(&w[key]))
                            } else {
                                fixed(&w[key], 0)
                            };
                            k.label(format!("{label}   {value}"))
                        }),
                    ),
                );
        } else {
            summary=summary.child(k.body("Waiting for a complete week").color(k.gold))
                .child(k.label("A full Monday through Sunday in UTC is required. Missing days, partial weeks and legacy data are excluded.").wrap());
        }
        let history = self.calendar(k, width);
        let mut layers=k.panel().gap(12.).child(k.heading("Effect of each input"))
            .child(k.label("Experimental portfolios have separate balances. Only shared, complete weeks are compared.").wrap())
            .child(line().children(["Experiment","Compared with","Matched weeks","After costs"].map(|v|k.label(v).grow(1.))));
        for layer in ["regime", "news", "macro", "local_model"] {
            let comp = &self.snap["weekly"]["layer_comparisons"][layer];
            let n = comp["matched_weeks"].as_u64();
            let delta = n
                .filter(|v| *v > 0)
                .and_then(|_| num(&comp["delta_after_costs_gbp"]));
            layers = layers.child(k.divider()).child(
                line()
                    .child(k.body(layer.replace('_', " ")).grow(1.))
                    .child(
                        k.body(s(&comp["control"]).replace('_', " "))
                            .wrap()
                            .grow(1.),
                    )
                    .child(k.body(n.map_or("—".into(), |v| v.to_string())).grow(1.))
                    .child(
                        k.body(if delta.is_some() {
                            signed(delta)
                        } else {
                            "Awaiting data".into()
                        })
                        .color(k.sign(delta))
                        .grow(1.),
                    ),
            );
        }
        let mut out = col().gap(20.).child(summary).child(history).child(layers);
        if !rows(&w["weeks"]).is_empty() {
            out = out.child(k.heading("Primary portfolios by week"));
            for wk in rows(&w["weeks"]).iter().rev() {
                out = out.child(k.pair(
                    s(&wk["monday_utc"]),
                    if wk["complete"] == true {
                        signed(num(&wk["net_pnl_after_api_cost_gbp"]))
                    } else {
                        "Partial · Excluded".into()
                    },
                ));
            }
        }
        out
    }

    fn decision_intervals(&self, k: Ink) -> El {
        let health = &self.snap["health"];
        let entries = rows(&health["decision_intervals"]);
        let mut section = k
            .panel()
            .gap(11.)
            .child(k.heading("Strategy evaluations"))
            .child(
                k.label(
                    "Candle history and strategy decisions update separately from market prices.",
                )
                .wrap(),
            );
        if health["journal_fault"] == true {
            section = section.child(
                k.body("The decision journal is unavailable. Entries are suspended.")
                    .color(k.down)
                    .wrap(),
            );
        }
        if entries.is_empty() {
            return section.child(
                k.label("No interval records reported by this engine.")
                    .wrap(),
            );
        }
        for (i, r) in entries.iter().enumerate() {
            let interval = match r["interval_seconds"].as_u64() {
                Some(v) if v > 0 && v % 3600 == 0 => format!("{}h", v / 3600),
                Some(v) if v > 0 && v % 60 == 0 => format!("{}m", v / 60),
                Some(v) => format!("{v}s"),
                _ => "—".into(),
            };
            let state = s(&r["state"]);
            let color = match state {
                "evaluated" => k.up,
                "overdue" => k.down,
                _ => k.gold,
            };
            let mut row = line()
                .key(format!("decision-{i}"))
                .gap(12.)
                .child(k.body(s(&r["symbol"])).w(96.))
                .child(k.label(interval).w(32.))
                .child(k.tag(state.replace('_', " "), color))
                .child(k.label(format!("{} bars", fixed(&r["history_bars"], 0))));
            if let Some(outcome) = r["last_outcome"].as_str() {
                row = row.child(k.body(outcome.replace('_', " ")).wrap().grow(1.));
            }
            section = section.child(k.divider()).child(row).child(
                k.label(format!(
                    "Latest close   {}       ·       Evaluated   {}",
                    self.clock(ts(&r["history_close_utc"])),
                    self.clock(ts(&r["evaluated_close_utc"]))
                ))
                .wrap(),
            );
        }
        section
    }
    pub fn risk(&self, k: Ink, width: f32) -> El {
        let h = &self.snap["health"];
        let switch = match h["kill_switch_engaged"].as_bool() {
            Some(true) => "Engaged",
            Some(false) => "Clear",
            None => "Unreported",
        };
        let mut engine = k
            .panel()
            .child(
                line()
                    .child(k.metric(
                        "Session",
                        self.status(),
                        if self.status() == "Running" {
                            k.up
                        } else {
                            k.gold
                        },
                    ))
                    .child(k.metric("Exposure", gbp(self.p.exposure()), k.fg))
                    .child(k.metric("Stuck orders", fixed(&h["stuck_orders"], 0), k.fg))
                    .child(k.metric("Kill switch", switch, k.fg)),
            )
            .child(k.divider())
            .child(k.pair("Venue", s(&self.snap["telemetry"]["venue"])))
            .child(k.pair(
                "Price feed",
                match h["feed_stale"].as_bool() {
                    Some(true) => "Stale",
                    Some(false) => "Connected",
                    None => "Unreported",
                },
            ))
            .child(k.pair(
                "Last update",
                self.clock(ts(&self.snap["telemetry"]["updated_at_utc"])),
            ))
            .child(k.pair("Session identifier", s(&self.snap["session_id"])));
        if let Some(reason) = h["reason"].as_str().filter(|s| !s.is_empty()) {
            engine = engine.child(k.body(reason).wrap().color(k.gold));
        }
        let mut actions = flow();
        if self.writable() {
            actions = actions.child(
                k.button("halt-risk", "Halt trading…", false)
                    .h(33.)
                    .on_press(|s: &mut Desk| s.confirm(Change::Halt)),
            );
        }
        actions = actions.child(
            k.link("restart-settings", "Session and restart settings")
                .on_press(|s: &mut Desk| s.session_settings()),
        );
        engine=engine.child(k.label("Halting blocks new entries. Exit rules can still run while the engine is on. Check remaining inventory before stopping it.").wrap()).child(actions);
        let mut accounts = if width > 830. { row() } else { col() }.gap(14.);
        let mut n = 0;
        for r in controls(&self.snap["risk"]) {
            let mut flags = Vec::new();
            for (field, flag) in [
                ("daily_loss_halted", "Daily loss halt"),
                ("profit_locked", "Profit lock"),
                ("manual_or_error_halted", "Manual or error halt"),
                ("stale_feed_halted", "Stale feed halt"),
            ] {
                if r[field] == 1 || r[field] == true {
                    flags.push(flag);
                }
            }
            let mut item = k
                .panel()
                .gap(10.)
                .child(k.heading(s(&r["account_id"]).replace('_', " ")))
                .child(k.label(self.clock(ts(&r["updated_at_utc"]))))
                .child(if flags.is_empty() {
                    k.label("No recorded flags")
                } else {
                    k.body(flags.join(" · ")).wrap().color(k.gold)
                })
                .child(k.divider())
                .child(k.pair("Orders today", fixed(&r["orders_today"], 0)))
                .child(k.pair("Consecutive errors", fixed(&r["error_streak"], 0)))
                .child(k.pair("Day peak", gbp(num(&r["day_peak_equity_gbp"]))))
                .child(k.pair(
                    "Max drawdown (bp)",
                    fixed(&r["max_intraday_drawdown_bps"], 1),
                ));
            if width > 830. {
                item = item.grow(1.);
            }
            accounts = accounts.child(item);
            n += 1;
        }
        if n == 0 {
            accounts = accounts.child(k.label("No account risk records available."));
        }
        let mut inventory = k.panel().child(k.heading("Remaining inventory"));
        for r in rows(&self.snap["positions"]) {
            inventory=inventory.child(line().child(k.body(s(&r["symbol"]))).child(k.label(s(&r["account_id"])))
                .child(space()).child(k.body(format!("{} units",s(&r["quantity"])))))
                .child(k.label(format!("Exit owner   {}     ·     Peak   {}     ·     Trailing stop   {}     ·     Bars held   {}",
                    s(&r["exit_owner"]).replace('_'," "),fixed(&r["peak_since_entry"],2),fixed(&r["trailing_stop"],2),fixed(&r["bars_held"],0))).wrap());
        }
        if !self.snap["positions"].is_array() {
            inventory = inventory.child(
                k.label("Position details are unavailable from this source.")
                    .wrap(),
            );
        } else if rows(&self.snap["positions"]).is_empty() {
            inventory = inventory.child(k.label("No positions reported."));
        }
        let evidence = rows(&self.snap["decisions"]);
        let usable = evidence
            .iter()
            .filter(|d| d["local_model"]["mode"] == "local" && d["local_model"]["error"].is_null())
            .count();
        let model = &self.snap["telemetry"]["agent_brain"]["local_model"];
        let mut coverage=k.panel().child(k.heading("Experimental model coverage"))
            .child(k.body(format!("{usable} usable responses in the last {} decisions",evidence.len())))
            .child(k.label(format!("Model   {}     ·     Mode   {}     ·     Latency   {} ms     ·     Expires   {}",
                s(&model["model"]),s(&model["mode"]),fixed(&model["latency_ms"],0),self.clock(ts(&model["expires_at_utc"])))).wrap());
        if let Some(e) = model["error"].as_str() {
            coverage = coverage.child(k.body(e).color(k.down).wrap());
        }
        col()
            .gap(18.)
            .child(engine)
            .child(self.decision_intervals(k))
            .child(k.heading("Account safeguards"))
            .child(accounts)
            .child(inventory)
            .child(coverage)
    }
}
impl Desk {
    fn ask(&mut self) {
        let question = self.ask.text.trim().to_owned();
        if self.waiting || question.is_empty() {
            return;
        }
        self.ask.clear();
        self.prefs
            .history
            .push(("You".into(), question.clone(), Page::Analyst));
        if let Some(change) = proposal(&question) {
            self.confirm(change);
            let reply = if self.pending.is_some() {
                "Review the proposed change. No settings have changed."
            } else {
                "A preview requires a current, writable paper session."
            };
            self.prefs
                .history
                .push(("Analyst".into(), reply.into(), Page::Strategies));
        } else if !self.current() {
            self.prefs.history.push((
                "Analyst".into(),
                "The snapshot is stale. Reconnect for an up-to-date answer.".into(),
                Page::Risk,
            ));
        } else {
            self.waiting = true;
            self.ask_id = self.ask_id.wrapping_add(1);
            let (port, model) = self
                .local
                .endpoint()
                .unwrap_or_else(|| (self.prefs.model_port, self.prefs.model.clone()));
            self.send(Job::Ask(
                self.ask_id,
                question,
                s(&self.snap["session_id"]).into(),
                port,
                model,
            ));
        }
        self.trim_history();
        self.save();
    }

    pub fn trim_history(&mut self) {
        if self.prefs.history.len() > 40 {
            self.prefs.history.drain(..2);
        }
    }

    pub fn analyst_ui(&self, k: Ink, width: f32) -> El {
        let mut chat=k.panel().child(line().child(k.icon("analyst",22.,k.gold)).child(k.heading("Ask Ballast"))
            .child(space()).child(k.tag(if self.local.endpoint().is_some()||!self.prefs.model.is_empty(){"Local routing"}else{"Built-in"},k.gold)))
            .child(k.label("Answers come from this session and the reviewed calendar. The analyst can suggest changes, but only you can confirm them.").wrap());
        if !self.prefs.history.is_empty() {
            let mut discussion = col()
                .key("conversation")
                .max_h(270.)
                .scroll(ScrollSpec::stick_bottom())
                .gap(14.);
            for (i, (who, answer, page)) in self.prefs.history.iter().enumerate() {
                let target = *page;
                let mut by =
                    line().child(k.body(who).font(font(14., 600.)).color(if who == "You" {
                        k.sub
                    } else {
                        k.gold
                    }));
                if who == "Analyst" {
                    by = by.child(space()).child(
                        k.link(format!("evidence-{i}"), page.label())
                            .on_press(move |s: &mut Desk| s.go(target)),
                    );
                }
                discussion = discussion.child(
                    col()
                        .gap(4.)
                        .child(by)
                        .child(k.body(answer).wrap().selectable(true)),
                );
            }
            chat = chat.child(discussion);
        }
        let questions = flow().children(
            [
                "Why are we waiting?",
                "What did fees cost?",
                "When is the next announcement?",
                "How is the model doing?",
            ]
            .into_iter()
            .enumerate()
            .map(|(i, q)| {
                k.button(format!("prompt-{i}"), q, false).on_press(
                    move |s: &mut Desk, tx: &mut Tx| {
                        s.ask.replace_text(q);
                        tx.focus("question", false);
                    },
                )
            }),
        );
        let ready = !self.waiting && !self.ask.text.trim().is_empty();
        chat = chat.child(questions).child(
            line()
                .child(
                    k.field(
                        "question",
                        "Ask about your portfolio, a trade or the market",
                        &self.ask,
                    )
                    .grow(1.)
                    .h(42.)
                    .input_budget(rune::InputBudget::chars(750))
                    .on_edit(|s: &mut Desk| &mut s.ask)
                    .on_submit(|s: &mut Desk, _| s.ask()),
                )
                .child(
                    k.action("ask", if self.waiting { "Checking…" } else { "Ask" })
                        .h(42.)
                        .opacity(if ready { 1. } else { 0.48 })
                        .disabled(!ready)
                        .on_press(Desk::ask),
                ),
        );
        let brain = &self.snap["telemetry"]["agent_brain"];
        let d = &brain["latest_decision"];
        let enabled = self.snap["autonomy_enabled"] == true;
        let mut title = line()
            .child(k.heading("Latest assessment"))
            .child(space())
            .child(k.tag(
                if enabled {
                    "Comparisons on"
                } else {
                    "Comparisons off"
                },
                if enabled { k.up } else { k.sub },
            ));
        if self.writable() {
            title = title.child(
                k.button(
                    "toggle-experiments",
                    if enabled { "Pause…" } else { "Enable…" },
                    false,
                )
                .disabled(!fresh(&self.snap))
                .on_press(move |s: &mut Desk| s.confirm(Change::Shadows(!enabled))),
            );
        }
        let mut latest = k.panel().child(title).child(
            k.body(
                d["summary"]
                    .as_str()
                    .unwrap_or("No assessment recorded yet."),
            )
            .wrap(),
        );
        for r in rows(&d["reasoning_steps"]) {
            latest = latest.child(k.label(s(r)).wrap());
        }
        latest = latest.child(flow().gap(12.).children(
            ["regime", "news", "macro", "local_model"].map(|key| {
                k.label(format!(
                    "{} uses {}",
                    key.replace('_', " "),
                    s(&d["effective_sources"][key]).replace('_', " ")
                ))
            }),
        ));
        let mut news = col().gap(10.).child(k.heading("Latest headlines"));
        let headlines = rows(&brain["headlines"]);
        if headlines.is_empty() {
            news = news.child(k.label("No recent headlines in this snapshot.").wrap());
        }
        for item in headlines {
            news = news
                .child(
                    k.label(format!(
                        "{}    {}",
                        s(&item["source"]),
                        self.clock(ts(&item["published_utc"]))
                    ))
                    .wrap(),
                )
                .child(k.body(s(&item["title"])).wrap());
        }
        let mut upcoming = col().gap(10.).child(k.heading("Upcoming releases"));
        let calendar = analyst::calendar();
        if calendar.is_empty() {
            upcoming = upcoming.child(
                k.label("No upcoming releases in the reviewed calendar.")
                    .wrap(),
            );
        }
        for (t, name) in calendar.into_iter().take(7) {
            upcoming = upcoming.child(
                col()
                    .gap(4.)
                    .child(k.body(name))
                    .child(k.label(self.clock(t))),
            );
        }
        let context = if width > 850. {
            row()
                .gap(30.)
                .child(news.grow(1.).min_w(0.))
                .child(upcoming.grow(1.).min_w(0.))
        } else {
            col().gap(18.).child(news).child(upcoming)
        };
        col().gap(20.).child(chat).child(latest).child(context)
    }
}
