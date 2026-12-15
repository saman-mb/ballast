use super::*;
use rust_decimal::Decimal as D;
impl Desk {
    pub(super) fn activity(&mut self, ui: &mut Ui) {
        let k = self.k;
        let tabs = [
            ("Fills", "trades", "filled_at_utc"),
            ("Orders", "orders", "created_at_utc"),
            ("Decisions", "decisions", "timestamp_utc"),
            ("Audit", "audit", "occurred_at_utc"),
            ("Rejections", "rejections", "rejected_at_utc"),
            ("Signals", "signals", "received_at_utc"),
            ("Changes", "strategy_changes", "changed_at"),
        ];
        ui.horizontal_wrapped(|ui| {
            for (i, (n, _, _)) in tabs.iter().enumerate() {
                ui.selectable_value(&mut self.tab, i, *n);
            }
            ui.add(TextEdit::singleline(&mut self.filter).hint_text("Filter history"));
        });
        k.text(
            ui,
            "Recent control orders and fills, experimental decisions and engine events.",
        );
        k.line(ui);
        let (_, field, at) = tabs[self.tab];
        let mut count = 0;
        let mut edited = false;
        let mut pair = None;
        for r in rows(&self.snap[field])
            .iter()
            .filter(|r| self.tab >= 2 || control(r))
            .filter(|r| {
                self.filter.is_empty()
                    || r.to_string()
                        .to_lowercase()
                        .contains(&self.filter.to_lowercase())
            })
        {
            let time = self.clock(ts(&r[at]));
            let title = match self.tab {
                0 => format!(
                    "{}   {}     {} @ {}   /   Fee {} {}",
                    s(&r["symbol"]),
                    s(&r["side"]),
                    s(&r["quantity"]),
                    s(&r["price"]),
                    s(&r["fee_amount"]),
                    s(&r["fee_asset"])
                ),
                1 => format!(
                    "{}   {}     {}    {}",
                    s(&r["symbol"]),
                    s(&r["side"]),
                    s(&r["order_type"]),
                    s(&r["status"])
                ),
                2 => format!(
                    "{}    {}",
                    s(&r["local_model"]["action"]),
                    s(&r["action_taken"])
                ),
                4 => format!(
                    "{}     {}     {}",
                    s(&r["symbol"]),
                    s(&r["account_id"]),
                    s(&r["reason"])
                ),
                5 => format!(
                    "{}     {}     {}",
                    s(&r["symbol"]),
                    s(&r["side"]),
                    s(&r["intent"])
                ),
                6 => format!(
                    "{}     {} to {}",
                    s(&r["account_id"]),
                    s(&r["previous"]),
                    s(&r["active"])
                ),
                _ => format!("{}   {}", s(&r["kind"]), s(&r["reason"])),
            };
            count += 1;
            let id = format!("{}-{field}-{count}", s(&r[at]));
            CollapsingHeader::new(format!("{time}      {title}"))
                .id_salt(id)
                .show(ui, |ui| {
                    if let Some(fields) = r.as_object() {
                        for (key, val) in fields {
                            if val.is_null() {
                                continue;
                            }
                            if val.is_array() || val.is_object() {
                                ui.collapsing(key.replace('_', " "), |ui| {
                                    ui.monospace(
                                        serde_json::to_string_pretty(val).unwrap_or_default(),
                                    );
                                });
                            } else {
                                ui.horizontal_wrapped(|ui| {
                                    k.text(ui, key.replace('_', " "));
                                    ui.label(
                                        val.as_str()
                                            .map(String::from)
                                            .unwrap_or_else(|| val.to_string()),
                                    );
                                });
                            }
                        }
                    }
                    if let Some(symbol) = r["symbol"].as_str() {
                        if ui.link("Open market").clicked() {
                            pair = Some(symbol.to_string())
                        }
                    }
                    if let Some(fill) = r["fill_id"].as_str() {
                        k.text(ui, "Private note and tags");
                        edited |= ui
                            .add(
                                TextEdit::multiline(
                                    self.prefs
                                        .notes
                                        .entry(self.prefs.record_key(fill))
                                        .or_default(),
                                )
                                .char_limit(2000)
                                .desired_width(f32::INFINITY),
                            )
                            .changed();
                    }
                });
        }
        if let Some(sym) = pair {
            self.prefs.pair = sym;
            self.page = Page::Markets;
            self.request_chart()
        }
        if edited {
            self.save()
        }
        if count == 0 {
            k.text(ui, "No matching records in the current snapshot.")
        }
    }
    pub(super) fn analytics(&mut self, ui: &mut Ui) {
        let k = self.k;
        k.heading(ui, "Weekly performance");
        k.text(ui,"Matched Monday to Sunday UTC periods. Experimental portfolios have independent capital.");
        let w = &self.snap["weekly"]["cohorts"]["control"];
        if w["complete_weeks"].as_u64().unwrap_or_default() > 0 {
            ui.columns(3, |cols| {
                k.value(
                    &mut cols[0],
                    "After costs",
                    signed(num(&w["net_pnl_after_api_cost_gbp"])),
                    k.fg,
                );
                k.value(
                    &mut cols[1],
                    "Positive weeks",
                    format!("{} / {}", w["green_weeks"], w["complete_weeks"]),
                    k.up,
                );
                k.value(
                    &mut cols[2],
                    "Worst week",
                    signed(num(&w["worst_week_gbp"])),
                    k.fg,
                );
            });
            ui.horizontal_wrapped(|ui| {
                for (caption, key) in [
                    ("Fees", "fees_gbp"),
                    ("Slippage", "slippage_gbp"),
                    ("Max drawdown (bp)", "max_drawdown_bps"),
                    ("Longest losing streak", "longest_red_streak"),
                    ("Trades", "trade_count"),
                ] {
                    k.text(ui, caption);
                    ui.label(fixed(&w[key], if key.ends_with("gbp") { 2 } else { 0 }));
                }
            });
        } else {
            k.paper().show(ui,|ui|{ui.set_width(ui.available_width());k.heading(ui,"Building the first complete week");k.text(ui,"Incomplete weeks, legacy records and missing account days are excluded. No weekly conclusions yet.");});
        }
        ui.add_space(10.);
        k.heading(ui, "Daily net changes");
        let mut days = std::collections::BTreeMap::<&str, [Option<D>; 2]>::new();
        for r in controls(&self.snap["daily_stats"]) {
            days.entry(s(&r["utc_date"])).or_default()
                [usize::from(r["account_id"] == "strategy_b")] = num(&r["net_pnl_gbp"]);
        }
        ui.horizontal_wrapped(|ui| {
            for (day, n) in days {
                let val: Option<D> = n.into_iter().sum();
                let c = match val {
                    Some(v) if v > D::ZERO => k.up,
                    Some(v) if v < D::ZERO => k.down,
                    _ => k.sub,
                };
                let (rect, resp) = ui.allocate_exact_size(vec2(33., 32.), Sense::hover());
                ui.painter().rect_filled(rect, 5., c.gamma_multiply(0.18));
                ui.painter().text(
                    rect.center(),
                    Align2::CENTER_CENTER,
                    day.get(8..).unwrap_or(day),
                    FontId::monospace(13.),
                    c,
                );
                resp.on_hover_text(format!(
                    "{day} UTC     {}    Includes partial days",
                    signed(val)
                ));
            }
        });
        k.text(
            ui,
            "Hover for the full date and net change. Daily history includes partial periods.",
        );
        k.line(ui);
        k.heading(ui, "Incremental effect of each input");
        Grid::new("layers").spacing([23., 12.]).show(ui, |ui| {
            for h in [
                "Experiment",
                "Compared with",
                "Matched weeks",
                "After-cost difference",
            ] {
                k.text(ui, h)
            }
            ui.end_row();
            for layer in ["regime", "news", "macro", "local_model"] {
                let comp = &self.snap["weekly"]["layer_comparisons"][layer];
                let n = comp["matched_weeks"].as_u64().unwrap_or(0);
                ui.label(layer.replace('_', " "));
                ui.label(s(&comp["control"]));
                ui.label(n.to_string());
                ui.label(if n == 0 {
                    "Waiting for coverage".into()
                } else {
                    signed(num(&comp["delta_after_costs_gbp"]))
                });
                ui.end_row();
            }
        });
        k.line(ui);
        k.heading(ui, "Control weeks");
        for wk in rows(&w["weeks"]).iter().rev() {
            ui.horizontal(|ui| {
                ui.label(s(&wk["monday_utc"]));
                if wk["complete"] == true {
                    ui.label(signed(num(&wk["net_pnl_after_api_cost_gbp"])));
                } else {
                    k.text(ui, "Partial    /    Excluded")
                }
            });
        }
    }
    pub(super) fn risk(&mut self, ui: &mut Ui) {
        let k = self.k;
        let h = &self.snap["health"];
        k.heading(ui, "Engine health");
        ui.columns(3, |cols| {
            k.value(
                &mut cols[0],
                "Session",
                self.status(),
                if self.status() == "Running" {
                    k.up
                } else {
                    k.gold
                },
            );
            k.value(&mut cols[1], "Exposure", gbp(self.p.exposure()), k.fg);
            k.value(
                &mut cols[2],
                "Stuck orders",
                h["stuck_orders"].as_u64().unwrap_or(0).to_string(),
                k.fg,
            );
        });
        k.line(ui);
        for (name, text) in [
            (
                "Session identifier",
                s(&self.snap["session_id"]).to_string(),
            ),
            (
                "Last update",
                self.clock(ts(&self.snap["telemetry"]["updated_at_utc"])),
            ),
            ("Venue", s(&self.snap["telemetry"]["venue"]).to_owned()),
            (
                "Kill switch",
                match h["kill_switch_engaged"].as_bool() {
                    Some(true) => "Engaged",
                    Some(false) => "Clear",
                    None => "Unreported",
                }
                .to_owned(),
            ),
            ("Engine reason", s(&h["reason"]).to_owned()),
        ] {
            ui.horizontal_wrapped(|ui| {
                k.text(ui, name);
                ui.label(text);
            });
        }
        k.line(ui);
        k.heading(ui, "Experimental model coverage");
        let evidence = rows(&self.snap["decisions"]);
        let usable = evidence
            .iter()
            .filter(|r| r["local_model"]["mode"] == "local" && r["local_model"]["error"].is_null())
            .count();
        ui.label(format!(
            "{usable} usable responses in the last {} decisions",
            evidence.len()
        ));
        let model = &self.snap["telemetry"]["agent_brain"]["local_model"];
        k.text(
            ui,
            format!(
                "{}     {}     {} ms    Expires {}",
                s(&model["model"]),
                s(&model["mode"]),
                fixed(&model["latency_ms"], 0),
                self.clock(ts(&model["expires_at_utc"]))
            ),
        );
        if let Some(e) = model["error"].as_str() {
            ui.colored_label(k.down, e);
        }
        k.line(ui);
        k.heading(ui, "Account safeguards");
        for r in controls(&self.snap["risk"]) {
            let mut flags = vec![];
            for (field, name) in [
                ("daily_loss_halted", "daily loss halt"),
                ("profit_locked", "profit lock"),
                ("manual_or_error_halted", "manual or error halt"),
                ("stale_feed_halted", "stale feed halt"),
            ] {
                if r[field] == 1 || r[field] == true {
                    flags.push(name);
                }
            }
            ui.horizontal_wrapped(|ui| {
                ui.strong(s(&r["account_id"]).replace('_', " "));
                if flags.is_empty() {
                    k.text(ui, "No recorded flags")
                } else {
                    ui.colored_label(k.gold, flags.join(" · "));
                }
                k.text(ui, self.clock(ts(&r["updated_at_utc"])));
            });
            k.text(ui,format!("{} orders today   ·   {} consecutive errors   ·   Day peak {}   ·   Max drawdown {} bps",
             fixed(&r["orders_today"],0),fixed(&r["error_streak"],0),gbp(num(&r["day_peak_equity_gbp"])),fixed(&r["max_intraday_drawdown_bps"],1)));
        }
        if controls(&self.snap["risk"]).next().is_none() {
            k.text(ui, "No account risk records available.")
        }
        k.line(ui);
        k.heading(ui, "Residual inventory");
        for r in rows(&self.snap["positions"]) {
            ui.label(format!(
                "{}     {}     {} units",
                s(&r["account_id"]),
                s(&r["symbol"]),
                s(&r["quantity"])
            ));
            k.text(
                ui,
                format!(
                    "Exit owner {}   ·   Peak {}   ·   Trailing stop {}   ·   {} bars held",
                    s(&r["exit_owner"]).replace('_', " "),
                    fixed(&r["peak_since_entry"], 2),
                    fixed(&r["trailing_stop"], 2),
                    fixed(&r["bars_held"], 0)
                ),
            );
        }
        if rows(&self.snap["positions"]).is_empty() {
            k.text(ui, "No positions reported.")
        }
        k.line(ui);
        ui.label("The engine controls risk. Halting blocks entries and requests exits. Verify any remaining positions before stopping the engine.");
        if ui
            .add_enabled(self.writable(), Button::new("Halt trading…"))
            .clicked()
        {
            self.confirm(Change::Halt)
        }
        if ui.link("Session and restart settings").clicked() {
            self.page = Page::Settings
        }
    }
    pub(super) fn analyst_ui(&mut self, ui: &mut Ui) {
        let k = self.k;
        k.heading(ui, "Ask Ballast");
        k.text(ui,"Answers use this session’s records and the reviewed calendar. The analyst cannot perform actions.");
        ui.horizontal_wrapped(|ui| {
            for q in [
                "Why are we waiting?",
                "What did fees cost?",
                "When is the next announcement?",
                "How is the model doing?",
            ] {
                if ui.small_button(q).clicked() {
                    self.ask = q.into()
                }
            }
        });
        let mut submit = false;
        ui.horizontal(|ui| {
            let res = ui.add(
                TextEdit::singleline(&mut self.ask)
                    .char_limit(750)
                    .hint_text("Ask about your portfolio, a trade or the market…")
                    .desired_width((ui.available_width() - 100.).max(100.)),
            );
            submit =
                res.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) || k.action(ui, "Ask");
        });
        if submit && !self.waiting && !self.ask.trim().is_empty() {
            let q = std::mem::take(&mut self.ask);
            self.prefs
                .history
                .push(("You".into(), q.clone(), Page::Analyst));
            if let Some(change) = proposal(&q) {
                let message = if self.writable() {
                    self.confirm(change);
                    "Review the proposed change. No settings have changed."
                } else {
                    "Preview unavailable in monitoring or demo mode."
                };
                self.prefs
                    .history
                    .push(("Analyst".into(), message.into(), Page::Strategies));
            } else if !fresh(&self.snap) || !self.err.is_empty() {
                self.prefs.history.push((
                    "Analyst".into(),
                    "The snapshot is stale. Reconnect for an up-to-date answer.".into(),
                    Page::Risk,
                ))
            } else {
                self.waiting = true;
                let (port, model) = self
                    .local
                    .endpoint()
                    .unwrap_or_else(|| (self.prefs.model_port, self.prefs.model.clone()));
                self.send(Job::Ask(q, s(&self.snap["session_id"]).into(), port, model));
            }
            while self.prefs.history.len() > 39 {
                self.prefs.history.remove(0);
            }
            self.save();
        }
        if self.waiting {
            ui.spinner();
        }
        if !self.prefs.history.is_empty() {
            ScrollArea::vertical()
                .id_salt("discussion")
                .max_height(250.)
                .stick_to_bottom(true)
                .show(ui, |ui| {
                    for (who, text, page) in &self.prefs.history {
                        ui.horizontal_wrapped(|ui| {
                            ui.colored_label(k.gold, who);
                            if who == "Analyst" && ui.link(page.label()).clicked() {
                                self.page = *page
                            }
                        });
                        ui.label(text);
                        ui.add_space(4.);
                    }
                });
        }
        k.line(ui);
        let brain = &self.snap["telemetry"]["agent_brain"];
        let d = &brain["latest_decision"];
        k.heading(ui, "Latest assessment");
        ui.label(s(&d["summary"]));
        for reason in rows(&d["reasoning_steps"]) {
            k.text(ui, s(reason));
        }
        ui.horizontal_wrapped(|ui| {
            for key in ["regime", "news", "macro", "local_model"] {
                k.text(
                    ui,
                    format!(
                        "{} uses {}",
                        key.replace('_', " "),
                        s(&d["effective_sources"][key]).replace('_', " ")
                    ),
                )
            }
        });
        let enabled = self.snap["autonomy_enabled"] == true;
        if ui
            .add_enabled(
                self.writable(),
                Button::new(if enabled {
                    "Pause comparisons…"
                } else {
                    "Enable comparisons…"
                }),
            )
            .clicked()
        {
            self.confirm(Change::Shadows(!enabled))
        }
        k.line(ui);
        ui.columns(2, |cols| {
            k.heading(&mut cols[0], "Latest headlines");
            let headlines = rows(&self.snap["telemetry"]["agent_brain"]["headlines"]);
            if headlines.is_empty() {
                k.text(&mut cols[0], "No recent headlines in this snapshot.")
            }
            for r in headlines {
                k.text(
                    &mut cols[0],
                    format!(
                        "{}   {}",
                        s(&r["source"]),
                        self.clock(ts(&r["published_utc"]))
                    ),
                );
                cols[0].label(s(&r["title"]));
            }
            k.heading(&mut cols[1], "Upcoming releases");
            for (t, name) in analyst::calendar().iter().take(7) {
                cols[1].label(name);
                k.text(&mut cols[1], self.clock(*t));
            }
        });
    }
}
