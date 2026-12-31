use super::*;

fn port(value: &TextEdit) -> Option<u16> {
    value.text.trim().parse().ok().filter(|p| *p != 0)
}

impl Desk {
    fn connections(&self, k: Ink) -> El {
        let monitor = port(&self.monitor);
        k.panel().child(k.heading("Connect to an engine"))
            .child(k.label("Use the session directory supplied to the engine with --desktop-dir.").wrap())
            .child(line().child(k.field("session-dir","Session directory",&self.path).grow(1.)
                .on_edit(|s:&mut Desk| &mut s.path))
                .child(k.button("attach","Connect",false).h(34.).disabled(self.path.text.trim().is_empty())
                    .on_press(|s:&mut Desk| {
                        let folder=s.path.text.trim().to_owned();
                        if !folder.is_empty(){s.switch(Source::Attach(folder))}
                    })))
            .child(k.divider())
            .child(k.body("Monitor without controls"))
            .child(k.label("Read public telemetry from a local health port. Ledger details may be unavailable.").wrap())
            .child(flow().child(k.label("127.0.0.1"))
                .child(k.field("monitor-port","Port",&self.monitor).w(92.)
                    .input_budget(rune::InputBudget::chars(5))
                    .on_edit(|s:&mut Desk| &mut s.monitor))
                .child(k.button("monitor","Monitor only",false).h(34.).disabled(monitor.is_none())
                    .on_press(move|s:&mut Desk|if let Some(p)=monitor{s.switch(Source::Legacy(p))})))
    }

    fn start_button(&self, k: Ink) -> El {
        k.action("start-paper", "Start local portfolio…")
            .disabled(self.busy)
            .on_press(|s: &mut Desk| {
                if s.prefs.source != Source::Managed {
                    s.switch(Source::Managed)
                }
                s.confirm(Change::Start);
            })
    }

    pub fn welcome(&self, k: Ink, width: f32) -> El {
        let mut hero = col().grow(1.).gap(12.)
            .child(text("Your paper portfolio").color(k.fg).font(font(34.,630.)).wrap())
            .child(k.body("Follow real market prices with simulated money. Compare strategies and inspect each decision, all on this computer.").wrap());
        if !self.forced_demo {
            hero = hero.child(
                k.link("explore-demo", "Explore a sample portfolio")
                    .self_start()
                    .on_press(|s: &mut Desk| s.switch(Source::Demo)),
            );
        }
        let top = line().gap(24.).child(hero).child(harbor(k));
        let mut page = col().gap(24.).child(top);
        if self.prefs.source == Source::Managed {
            page = page.child(
                line()
                    .child(
                        k.label("Review the kill switch before restarting the engine.")
                            .wrap()
                            .grow(1.),
                    )
                    .child(
                        k.link("stopped-settings", "Session settings")
                            .on_press(|s: &mut Desk| s.session_settings()),
                    ),
            );
        }
        let local=k.panel().child(k.heading("On this computer"))
            .child(k.label("New portfolios start halted. Existing portfolios keep their recorded switch state.").wrap())
            .child(self.setup_venue(k)).child(self.start_button(k).self_start());
        if width > 835. {
            page.child(
                row()
                    .gap(18.)
                    .child(local.grow(1.))
                    .child(self.connections(k).grow(1.)),
            )
        } else {
            page.child(local).child(self.connections(k))
        }
    }

    pub fn settings(&self, k: Ink, width: f32) -> El {
        let tabs = flow().children(
            ["Workspace", "Paper session", "Local analyst"]
                .into_iter()
                .enumerate()
                .map(|(idx, label)| {
                    k.button(format!("settings-{idx}"), label, self.settings_tab == idx)
                        .h(33.)
                        .on_press(move |s: &mut Desk| s.settings_tab = idx)
                }),
        );
        let body = match self.settings_tab {
            1 => self.session(k),
            2 => self.models(k),
            _ => self.workspace(k, width),
        };
        col()
            .gap(21.)
            .child(tabs)
            .child(body)
            .child(k.divider())
            .child(
                line()
                    .child(
                        k.label("Quitting the desktop leaves the paper engine running.")
                            .wrap()
                            .grow(1.),
                    )
                    .child(
                        k.button("quit-desktop", "Quit desktop", false)
                            .h(32.)
                            .on_press(|_: &mut Desk, tx: &mut Tx| tx.quit()),
                    ),
            )
    }

    fn workspace(&self, k: Ink, width: f32) -> El {
        let p = &self.prefs;
        let appearance = k
            .panel()
            .child(
                line()
                    .child(k.icon("portfolio", 18., k.gold))
                    .child(k.heading("Appearance")),
            )
            .child(k.label("Theme"))
            .child(
                flow().children(["System", "Dark", "Light"].into_iter().map(|mode| {
                    k.button(format!("theme-{mode}"), mode, p.theme == mode)
                        .h(32.)
                        .on_press(move |s: &mut Desk| {
                            s.prefs.theme = mode.into();
                            s.save()
                        })
                })),
            )
            .child(k.divider())
            .child(
                k.toggle("local-time", "Show local event times", p.local_time)
                    .on_press(|s: &mut Desk| {
                        s.prefs.local_time = !s.prefs.local_time;
                        s.save()
                    }),
            )
            .child(
                k.label("Accounts use GBP. Candles and weekly reports follow UTC.")
                    .wrap(),
            );
        let mut alerts = k
            .panel()
            .child(
                line()
                    .child(k.icon("bell", 18., k.gold))
                    .child(k.heading("Privacy and notifications")),
            )
            .child(
                k.toggle(
                    "privacy",
                    "Hide amounts in the tray and notifications",
                    p.privacy,
                )
                .on_press(Desk::privacy),
            )
            .child(k.divider())
            .child(
                k.toggle(
                    "notify",
                    "Notify on fills, price alerts and health changes",
                    p.notifications,
                )
                .on_press(|s: &mut Desk| {
                    s.prefs.notifications = !s.prefs.notifications;
                    s.save()
                }),
            );
        if p.source == Source::Demo {
            alerts = alerts.child(k.label("The demo sends no notifications.").wrap());
        }
        if p.notifications {
            alerts = alerts.child(k.toggle("quiet", "Quiet hours", p.quiet).on_press(
                |s: &mut Desk| {
                    s.prefs.quiet = !s.prefs.quiet;
                    s.save()
                },
            ));
            if p.quiet {
                let mut hours = col().gap(9.);
                for (start, h, label) in [(true, p.from, "From"), (false, p.to, "Until")] {
                    let mut schedule = line().child(k.label(label).w(49.));
                    for inc in [false, true] {
                        if inc {
                            schedule = schedule.child(figure(format!("{h:02}:00"), 15., k.fg));
                        }
                        schedule = schedule.child(
                            k.button(format!("{label}-{inc}"), if inc { "+" } else { "−" }, false)
                                .label(format!(
                                    "{label} {}",
                                    if inc {
                                        "one hour later"
                                    } else {
                                        "one hour earlier"
                                    }
                                ))
                                .on_press(move |s: &mut Desk| {
                                    let v = if start {
                                        &mut s.prefs.from
                                    } else {
                                        &mut s.prefs.to
                                    };
                                    *v = (*v % 24 + if inc { 1 } else { 23 }) % 24;
                                    s.save();
                                }),
                        );
                    }
                    hours = hours.child(schedule.child(k.label("local time")));
                }
                alerts = alerts.child(hours);
            }
        }
        let mut startup = k.panel().child(k.heading("Background operation"));
        if !self.forced_demo {
            startup = startup.child(k.toggle("launch", "Launch at login", p.launch).on_press(
                |s: &mut Desk| {
                    let launch = !s.prefs.launch;
                    s.send(Job::Login(launch, launch && s.prefs.resume))
                },
            ));
            if p.launch && p.source == Source::Managed {
                startup = startup.child(
                    k.toggle("resume", "Resume this paper engine at login", p.resume)
                        .on_press(|s: &mut Desk| s.send(Job::Login(true, !s.prefs.resume))),
                );
            }
        }
        let info = if self
            .tray
            .as_ref()
            .is_some_and(resident::Resident::available)
        {
            "Closing the window leaves the desktop in the system tray or menu bar."
        } else if self.root.as_os_str().is_empty() {
            "The desktop can stay in the menu bar or system tray when you close the window."
        } else {
            "No tray available. Closing the window quits the desktop."
        };
        startup = startup.child(k.label(info).wrap());
        let top = if width > 840. {
            row()
                .gap(18.)
                .child(appearance.grow(1.))
                .child(alerts.grow(1.))
        } else {
            col().gap(16.).child(appearance).child(alerts)
        };
        col().gap(18.).child(top).child(startup)
    }

    fn session(&self, k: Ink) -> El {
        let mut current = k.panel().child(k.heading("Current source"));
        let source = match &self.prefs.source {
            Source::Managed => "Local paper portfolio".to_string(),
            Source::Attach(dir) => format!("Attached to {dir}"),
            Source::Legacy(p) => format!("Monitor only · 127.0.0.1 port {p}"),
            Source::Demo => "Sample portfolio".to_string(),
            Source::Welcome => "No session selected".to_string(),
        };
        current = current.child(k.body(source).wrap());
        if !self.root.as_os_str().is_empty() {
            current = current.child(
                k.label(format!("Profile   {}", self.root.display()))
                    .wrap()
                    .selectable(true),
            );
        }
        if self.forced_demo {
            return current.child(
                k.label("Standalone demo. Restart without --demo to connect a paper engine.")
                    .wrap(),
            );
        }
        if self.stopped() {
            current=current.child(self.setup_venue(k))
                .child(k.label("Keep all markets with open positions subscribed. The engine checks this during recovery.").wrap())
                .child(flow().child(self.start_button(k))
                    .child(k.button("clear-stopped","Clear stopped switch…",false).h(36.)
                        .disabled(self.busy).on_press(|s:&mut Desk|s.confirm(Change::Clear))));
        } else if self.prefs.source == Source::Managed {
            current = current.child(
                k.button("stop-engine", "Stop engine…", false)
                    .h(34.)
                    .self_start()
                    .on_press(|s: &mut Desk| s.confirm(Change::Shutdown)),
            );
        } else {
            current = current.child(
                k.button("connect-managed", "Connect to local portfolio", false)
                    .h(34.)
                    .self_start()
                    .on_press(|s: &mut Desk| s.switch(Source::Managed)),
            );
        }
        let mut out = col().gap(18.).child(current).child(self.connections(k));
        if self.prefs.source != Source::Demo {
            out = out.child(
                k.link("demo", "Explore sample portfolio")
                    .self_start()
                    .on_press(|s: &mut Desk| s.switch(Source::Demo)),
            );
        }
        out
    }

    fn models(&self, k: Ink) -> El {
        let mut options = flow().child(
            k.button("builtin", "Built-in", self.prefs.model.is_empty())
                .on_press(|s: &mut Desk| {
                    s.prefs.model.clear();
                    s.save()
                }),
        );
        for (index, id) in self.models.iter().enumerate() {
            let name = id.clone();
            options = options.child(
                k.button(format!("model-{index}"), id, *id == self.prefs.model)
                    .max_w_full()
                    .on_press(move |s: &mut Desk| {
                        s.prefs.model = name.clone();
                        s.save()
                    }),
            );
        }
        let mut panel=k.panel().child(k.heading("Question routing"))
            .child(k.body("A local chat model can classify questions. Only the question goes to the model. Ballast computes the answer from recorded data. The engine uses a separate classifier.").wrap())
            .child(line().child(k.label("127.0.0.1"))
                .child(k.field("model-port","Port",&self.model_port).w(90.).input_budget(rune::InputBudget::chars(5))
                    .on_edit(|s:&mut Desk| &mut s.model_port)
                    .on_input_change(|s:&mut Desk,_|{
                        s.models.clear();s.prefs.model.clear();
                        if let Some(p)=port(&s.model_port) {s.prefs.model_port=p;}
                        s.save()
                    }))
                .child(k.button("discover","Find local models",false).h(32.)
                    .disabled(port(&self.model_port).is_none())
                    .on_press(|s:&mut Desk|if let Some(p)=port(&s.model_port){s.send(Job::Discover(p))})))
            .child(options);
        if !self.prefs.model.is_empty() {
            panel = panel.child(
                k.label(format!("Selected model   {}", self.prefs.model))
                    .wrap(),
            )
        }
        if !self.forced_demo {
            panel = panel.child(
                k.button("setup-local", "Set up a local model", self.setup_model)
                    .self_start()
                    .on_press(|s: &mut Desk| {
                        s.setup_model = !s.setup_model;
                        if s.setup_model {
                            s.local.prepare();
                        }
                    }),
            );
            if self.setup_model {
                panel = panel.child(self.local.show(k));
            }
        }
        col().gap(18.).child(panel).child(
            k.panel()
                .child(k.heading("Conversation history"))
                .child(
                    k.toggle(
                        "remember",
                        "Remember my last 20 questions on this device",
                        self.prefs.remember,
                    )
                    .on_press(|s: &mut Desk| {
                        s.prefs.remember = !s.prefs.remember;
                        s.save()
                    }),
                )
                .child(
                    k.button("forget", "Delete conversation", false)
                        .self_start()
                        .on_press(Desk::forget_conversation),
                ),
        )
    }
}

fn harbor(k: Ink) -> El {
    use rune::Shape;
    let mut sea = Shape::new();
    for n in 0..8 {
        let points = (0..=96)
            .map(|i| {
                let x = i as f32 * 2.5;
                let y = 78. + n as f32 * 6. + (x / 22. + n as f32 * 0.34).sin() * 6.;
                [x, y]
            })
            .collect::<Vec<_>>();
        sea = sea.stroke(points, 1.4, k.up.alpha(0.72 - n as f32 * 0.08));
    }
    el().size(240., 132.)
        .shape(sea)
        .child(k.icon("keel", 67., k.gold).absolute(94., 12.))
        .a11y_hidden()
}
