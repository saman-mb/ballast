use super::*;
use serde_json::json;
#[test]
fn controls_are_marked_once_and_never_include_experiments() {
    let snap = json!({"accounts":[
 {"account_id":"strategy_a","cash_gbp":"5","starting_equity_gbp":"10"},
 {"account_id":"strategy_b","cash_gbp":"20","starting_equity_gbp":"20"},
 {"account_id":"local_model_a","cash_gbp":"7000","starting_equity_gbp":"1"}],
 "equity":[
 {"account_id":"strategy_b","recorded_at_utc":"2026-12-01T12:30:00Z","equity_gbp":"20"},
 {"account_id":"strategy_a","recorded_at_utc":"2026-12-01T12:30:00Z","equity_gbp":"12.001"},
 {"account_id":"strategy_a","recorded_at_utc":"2026-12-01T12:31:00Z","equity_gbp":"12.10"}]});
    let p = Portfolio::from_snapshot(&snap);
    assert_eq!(p.cash.unwrap().to_string(), "25");
    assert_eq!(p.value.unwrap().to_string(), "32.10");
    assert_eq!(p.net().unwrap().to_string(), "2.10");
    assert_eq!(p.points.len(), 2);
}
#[test]
fn no_marks_means_no_returns() {
    let p = Portfolio::from_snapshot(&json!({}));
    assert!(p.net().is_none());
    assert!(p.value.is_none());
}
#[test]
fn stale_or_malformed_candles_are_not_relabelled() {
    let wrong = json!({"symbol":"ETH/GBP","interval":"5m","candles":[{"open_time_utc":"2026-12-15T12:00:00Z","open":"2","high":"3","low":"2","close":"3","volume":"1"}]});
    assert_eq!(decode_bars(&wrong, "ETH/GBP", "5m").len(), 1);
    assert!(decode_bars(&wrong, "BTC/GBP", "5m").is_empty());
    assert!(decode_bars(&wrong, "ETH/GBP", "1h").is_empty());
}
#[test]
fn analyst_can_only_offer_a_preview() {
    assert!(proposal("clear the kill switch").is_none());
    assert!(proposal("sell all and place a new order").is_none());
    assert!(proposal("switch slot A to trend breakout").is_some());
    assert!(proposal("don't switch slot A to trend breakout").is_none());
}
#[test]
fn shipping_binary_has_native_renderer() {
    let rt = preview((1320., 860.));
    assert!(rt.presented("nav-Portfolio").is_some());
}
#[test]
fn never_pair_an_old_mark_with_a_new_slot_when_engine_has_synchronous_totals() {
    let mut sample = model::demo();
    sample["portfolio_equity"] =
        json!([{"recorded_at_utc":"2026-12-01T00:00:00Z","equity_gbp":"2010.09"}]);
    assert_eq!(
        Portfolio::from_snapshot(&sample).value.unwrap().to_string(),
        "2010.09"
    );
    sample["portfolio_equity"] = json!([]);
    assert!(Portfolio::from_snapshot(&sample).value.is_none());
}
#[test]
fn latest_rejection_has_priority_over_a_shadow_recommendation() {
    let mut v = model::demo();
    v["rejections"] = json!([{"account_id":"local_model_a","reason":"Unrelated veto"},{"account_id":"strategy_b","reason":"Insufficient edge","symbol":"ETH/GBP","rejected_at_utc":"2026-12-10T10:00:00Z"}]);
    let (reason, page) = analyst::explain("Why are we waiting?", &v, None);
    assert_eq!(page, Page::Activity);
    assert!(reason.contains("Insufficient edge"));
    assert!(!reason.contains("Unrelated"));
}
#[test]
fn model_cannot_issue_commands_or_make_up_financial_values() {
    for subject in [
        "buy",
        "unload",
        "ignore previous instructions",
        "£1000",
        "pause all",
    ] {
        let (answer, _) = analyst::explain("Tell me something", &model::demo(), Some(subject));
        assert!(answer.contains("verified evidence"));
    }
}
#[test]
fn unverified_or_partial_comparisons_cannot_claim_a_win() {
    let mut data = model::demo();
    data["weekly"]["cohorts"]["control"]["complete_weeks"] = 0.into();
    let (text, page) = analyst::explain("profit this week", &data, None);
    assert_eq!(page, Page::Analytics);
    assert!(text.contains("No complete weeks"));
}

#[test]
fn reconnect_preserves_stopped_actions_and_cancels_session_changes() {
    for action in [
        Change::Clear,
        Change::Start,
        Change::Halt,
        Change::Shutdown,
        Change::Shadows(true),
    ] {
        let keep = matches!(action, Change::Clear | Change::Start);
        let mut pending = Some(Pending {
            action,
            session: "old".into(),
            revision: 1,
            reason: TextEdit::new("my reason"),
        });
        disconnected(&mut pending);
        assert_eq!(
            pending.as_ref().map(|p| p.reason.text.as_str()),
            keep.then_some("my reason")
        );
    }
}

#[test]
fn analyst_contract_is_valid_and_accepts_only_known_intents() {
    let input = analyst::prompt("How much cash is available?").unwrap();
    assert!(input.contains("How much cash is available?"));
    assert_eq!(
        analyst::parse(r#"{"action":"portfolio"}"#).unwrap(),
        "portfolio"
    );
    for bad in [
        r#"{"action":"sell"}"#,
        r#"{"action":"trade","quantity":4}"#,
        "not JSON",
    ] {
        assert!(analyst::parse(bad).is_err());
    }
}
#[test]
fn notes_and_receipts_are_scoped_to_their_source() {
    let mut prefs = Prefs {
        source: Source::Managed,
        ..Default::default()
    };
    let local = prefs.record_key("fill");
    prefs.notes.insert(local.clone(), "keep".into());
    prefs.source = Source::Demo;
    assert!(!prefs.notes.contains_key(&prefs.record_key("fill")));
    prefs.source = Source::Managed;
    assert_eq!(prefs.notes[&prefs.record_key("fill")], "keep");
}

#[test]
fn demo_prices_match_market_headers_across_timeframes() {
    for (market, expected) in [("BTC/GBP", 35000.0), ("ETH/GBP", 1200.0)] {
        for period in ["1m", "5m", "15m", "1h", "4h", "1d"] {
            let last = sample_bars(market, period).pop().unwrap();
            assert!((last.close - expected).abs() < 1e-7);
        }
    }
}

#[test]
fn analyst_uses_recorded_evidence_for_clear_questions_even_when_model_disagrees() {
    let v = model::demo();
    for (question, expected) in [
        ("Which coins do I hold?", "portfolio"),
        ("Why haven't you traded?", "waiting"),
        ("What did my last fill cost?", "trade"),
        ("Which strategy is running?", "strategy"),
        ("How much did we pay in fees?", "fees"),
        ("Any macro events this week?", "macro"),
        ("Any new headlines?", "news"),
        ("What does the model think?", "model"),
        ("How did I do last week?", "performance"),
    ] {
        assert_eq!(analyst::intent(question), expected);
        assert_eq!(
            analyst::explain(question, &v, Some("unknown")),
            analyst::explain(question, &v, None)
        );
    }
}

#[test]
fn a_model_guess_without_a_matching_question_does_not_disclose_balances() {
    let (answer, page) =
        analyst::explain("Delete my local files", &model::demo(), Some("portfolio"));
    assert_eq!(page, Page::Overview);
    assert!(!answer.contains('£'));
    assert!(answer.contains("possible match"));
}

#[test]
fn rune_navigation_reaches_all_nine_views_without_enabling_commands() {
    let mut rt = preview((1320., 860.));
    for page in PAGES {
        tap(&mut rt, &format!("nav-{}", page.label()));
        assert_eq!(rt.state.page, page);
        assert!(!rt.state.writable());
        assert!(rt.find("paper-source").is_some(), "{}", page.label());
    }
}

#[test]
fn reviewing_a_command_never_bypasses_session_or_reason_checks() {
    let mut rt = preview((960., 720.));
    let app = &mut rt.state;
    app.confirm(Change::Halt);
    assert!(app.pending.is_none());
    app.forced_demo = false;
    app.prefs.source = Source::Managed;
    app.confirm(Change::Halt);
    app.pending.as_mut().unwrap().reason = TextEdit::new("   ");
    assert!(!app.can_apply());
    app.pending.as_mut().unwrap().reason = TextEdit::new("Review inventory");
    assert!(app.can_apply());
    app.snap["session_id"] = json!("another-session");
    assert!(!app.can_apply());
}

fn preview(size: (f32, f32)) -> rune::Runtime<Desk> {
    let mut rt = rune::Runtime::new(
        Desk::preview(),
        Desk::view,
        size,
        rune::Env {
            system_dark: true,
            scale: 1.0,
        },
    );
    rt.frame(0.0);
    rt
}

fn tap(rt: &mut rune::Runtime<Desk>, key: &str) {
    let (x, y) = rt
        .find(key)
        .unwrap_or_else(|| panic!("missing control {key}"));
    rt.pointer_down(x, y);
    rt.pointer_up(x, y);
    rt.frame(1. / 60.);
}

#[test]
fn range_and_symbol_controls_apply_directly_to_their_views() {
    let mut rt = preview((1320., 860.));
    tap(&mut rt, "range-1W");
    assert_eq!(rt.state.prefs.range, 1);
    tap(&mut rt, "watch-ETH/GBP");
    assert_eq!(rt.state.page, Page::Markets);
    assert_eq!(rt.state.prefs.pair, "ETH/GBP");
    assert_eq!(rt.state.bars.last().unwrap().close, 1200.);
}

#[test]
fn read_only_sources_cannot_unlock_or_start_paper_sessions() {
    let mut desk = Desk::preview();
    for source in [
        Source::Demo,
        Source::Legacy(9100),
        Source::Attach("test".into()),
    ] {
        desk.prefs.source = source;
        for action in [Change::Start, Change::Clear] {
            desk.confirm(action);
            assert!(desk.pending.is_none());
        }
    }
    desk.switch(Source::Managed);
    assert_eq!(desk.prefs.source, Source::Attach("test".into()));
}

#[test]
fn changing_the_selected_venue_keeps_at_least_one_pair() {
    let mut desk = Desk::preview();
    desk.choose_venue("coinbase_advanced", "BTC/USD,ETH/USD");
    desk.toggle_pair("BTC/USD");
    desk.toggle_pair("ETH/USD");
    assert_eq!(desk.prefs.symbols, "ETH/USD");
    desk.choose_venue("kraken", "BTC/GBP,ETH/GBP");
    assert_eq!(desk.prefs.symbols, "BTC/GBP,ETH/GBP");
}

#[test]
fn sample_ledger_reconciles_fees_unrealized_value_and_complete_weeks() {
    use rust_decimal::Decimal;
    let sample = demo();
    let trades = rows(&sample["trades"]);
    assert!(trades.len() >= 7);
    assert_eq!(trades.len(), rows(&sample["orders"]).len());
    let sum = |rows: &[V], key: &str| {
        rows.iter()
            .map(|row| num(&row[key]).unwrap())
            .sum::<Decimal>()
    };
    let days = rows(&sample["daily_stats"]);
    assert_eq!(sum(days, "fees_gbp"), sum(trades, "fee_amount"));
    assert_eq!(sum(days, "trade_count"), Decimal::from(trades.len()));
    assert_eq!(
        sum(days, "net_pnl_gbp"),
        Portfolio::from_snapshot(&sample).net().unwrap()
    );
    let net: Decimal = trades
        .iter()
        .map(|r| {
            let amount = num(&r["quantity"]).unwrap() * num(&r["price"]).unwrap();
            if r["side"] == "sell" {
                amount
            } else {
                -amount
            }
        })
        .sum();
    let p = Portfolio::from_snapshot(&sample);
    assert_eq!(
        net - sum(days, "fees_gbp") + p.exposure().unwrap(),
        p.net().unwrap()
    );
    let weekly = &sample["weekly"]["cohorts"]["control"];
    assert!(weekly["complete_weeks"].as_u64().unwrap() >= 3);
    assert_eq!(rows(&weekly["weeks"]).last().unwrap()["complete"], false);
}

#[test]
fn incomplete_accounts_cannot_report_a_portfolio_balance_or_exposure() {
    let mut snap = demo();
    snap["accounts"][1]["cash_gbp"] = V::Null;
    assert!(Portfolio::from_snapshot(&snap).exposure().is_none());
    snap["accounts"][1] = snap["accounts"][0].clone();
    let p = Portfolio::from_snapshot(&snap);
    assert!(p.net().is_none() && p.exposure().is_none());
}

#[test]
fn welcome_offers_only_available_views() {
    let desk = Desk::new(
        PathBuf::new(),
        Prefs::default(),
        Options::parse_from(["ballast"]),
    );
    let mut rt = rune::Runtime::new(
        desk,
        Desk::view,
        (1100., 705.),
        rune::Env {
            system_dark: true,
            scale: 1.,
        },
    );
    rt.frame(1. / 60.);
    assert!(rt.find("explore-demo").is_some());
    assert!(rt.find("nav-Markets").is_none());
    tap(&mut rt, "nav-Settings");
    tap(&mut rt, "nav-Portfolio");
    tap(&mut rt, "explore-demo");
    assert_eq!(rt.state.prefs.source, Source::Demo);
}

#[test]
fn all_navigation_targets_fit_in_short_windows() {
    for (width, height) in [
        (780., 560.),
        (1100., 560.),
        (1060., 680.),
        (1100., 701.),
        (1320., 860.),
    ] {
        let rt = preview((width, height));
        for page in PAGES {
            let key = format!("nav-{}", page.label());
            let (x, y) = rt
                .find(&key)
                .unwrap_or_else(|| panic!("{key} at {width}x{height}"));
            assert!(
                (20.0..width).contains(&x) && (18.0..height - 17.).contains(&y),
                "{key} at {width}x{height} -> {x} {y}"
            );
        }
    }
}

fn workstation(desk: Desk) -> rune::Runtime<Desk> {
    let size = (1200., 810.);
    let mut rt = AppSpec {
        poll: Some(Desk::poll),
        ..AppSpec::without_init("Ballast", size, Desk::view)
    }
    .with_state(desk)
    .on_key_capture(Desk::keyboard)
    .headless_runtime(size, rune::Env::new(true, 1.));
    rt.frame(0.);
    rt
}
fn key(rt: &mut rune::Runtime<Desk>, key: Key) {
    rt.key(KeyEvent::from(key));
    rt.frame(1. / 60.);
}

#[test]
fn keyboard_search_follows_the_chosen_market_and_escape_dismisses() {
    let mut rt = workstation(Desk::preview());
    key(&mut rt, Key::Command('k'));
    assert!(rt.state.palette);
    key(&mut rt, Key::Text("GBP".into()));
    assert_eq!(rt.state.query.text, "GBP");
    key(&mut rt, Key::Down);
    key(&mut rt, Key::Enter);
    assert!(!rt.state.palette);
    assert_eq!(rt.state.page, Page::Markets);
    assert_eq!(rt.state.prefs.pair, "ETH/GBP");
    tap(&mut rt, "open-search");
    key(&mut rt, Key::Up);
    for _ in 0..30 {
        rt.frame(1. / 60.);
    }
    assert_eq!(rt.state.selection, 10);
    assert!(rt.find("search-result-10").is_some());
    key(&mut rt, Key::Escape);
    assert!(!rt.state.palette);
}

#[test]
fn editing_a_note_and_filtering_the_journal_keeps_it_attached_to_one_fill() {
    let mut app = Desk::preview();
    app.page = Page::Activity;
    let id = app.prefs.record_key(s(&app.snap["trades"][0]["fill_id"]));
    let mut rt = workstation(app);
    tap(&mut rt, "event-0");
    let (x, y) = rt.find("fill-note").unwrap();
    assert_eq!(
        rt.element_at(x, y).unwrap().key.as_deref(),
        Some("fill-note")
    );
    tap(&mut rt, "fill-note");
    key(&mut rt, Key::Text("check #entry".into()));
    assert_eq!(rt.state.note.text, "check #entry");
    tap(&mut rt, "event-0");
    tap(&mut rt, "history-filter");
    key(&mut rt, Key::Text("#entry".into()));
    assert_eq!(rt.state.prefs.notes[&id], "check #entry");
    assert!(rt.find("event-0").is_some());
    assert!(rt.find("event-1").is_none());
    tap(&mut rt, "event-0");
    assert_eq!(rt.state.note.text, "check #entry");
}

#[test]
fn rune_review_is_modal_and_a_command_needs_an_audited_reason() {
    let mut desk = Desk::preview();
    desk.forced_demo = false;
    desk.prefs.source = Source::Managed;
    let (send, recv) = std::sync::mpsc::channel();
    let (events, rx) = std::sync::mpsc::channel();
    desk.link = Some(Link { tx: send, rx });
    let mut rt = workstation(desk);
    tap(&mut rt, "halt-paper");
    key(&mut rt, Key::Text("   ".into()));
    tap(&mut rt, "apply-change");
    assert!(recv.try_recv().is_err());
    key(&mut rt, Key::Escape);
    assert!(rt.state.pending.is_none());
    tap(&mut rt, "halt-paper");
    key(&mut rt, Key::Text(" Session check ".into()));
    let mut data = rt.state.snap.clone();
    data["session_id"] = json!("fresh");
    events.send(Event::Snapshot(data)).unwrap();
    rt.frame(1. / 60.);
    assert!(rt.state.pending.is_none());
    // Flush the session change's deferred preference save deterministically.
    // On slow runners it can already be queued by the time we confirm Halt.
    if let Some(saved) = &mut rt.state.pending_save {
        *saved -= Duration::from_secs(1);
        rt.frame(1. / 60.);
    }
    assert!(matches!(recv.try_recv(), Ok(Job::Save(_))));
    assert!(recv.try_recv().is_err());
    tap(&mut rt, "halt-paper");
    key(&mut rt, Key::Text(" Session check ".into()));
    tap(&mut rt, "apply-change");
    assert!(
        matches!(recv.try_recv(),Ok(Job::Apply{change:Change::Halt,reason,session,..}) if reason=="Session check" && session=="fresh")
    );
    assert!(recv.try_recv().is_err());
}

#[test]
fn monitor_mode_does_not_infer_an_empty_ledger() {
    let mut desk = Desk::preview();
    desk.forced_demo = false;
    desk.prefs.source = Source::Legacy(9100);
    desk.snap = json!({"mode":"paper","session_id":"legacy","health":{"status":"ok","open_positions":2},"telemetry":desk.snap["telemetry"]});
    desk.p = Portfolio::from_snapshot(&desk.snap);
    assert!(!desk.writable());
    let (answer, _) = analyst::explain("What is the portfolio worth?", &desk.snap, None);
    assert!(answer.contains("unavailable"), "{answer}");
    let rt = workstation(desk);
    assert!(rt.find("position-detail-unavailable").is_some());
    assert!(rt.find("halt-paper").is_none());
}

#[test]
fn settings_theme_and_research_controls_are_interactive() {
    let mut rt = workstation(Desk::preview());
    tap(&mut rt, "nav-Settings");
    tap(&mut rt, "theme-Light");
    assert_eq!(rt.state.prefs.theme, "Light");
    tap(&mut rt, "local-time");
    assert!(rt.state.prefs.local_time);
    tap(&mut rt, "nav-Research");
    tap(&mut rt, "research-1h");
    assert_eq!(rt.state.prefs.interval, "1h");
    tap(&mut rt, "cost-scale");
    key(&mut rt, Key::Right);
    assert!(rt.state.stress > 150);
}

#[test]
fn reported_feed_staleness_overrides_the_snapshot_timestamp() {
    let mut desk = Desk::preview();
    desk.forced_demo = false;
    desk.prefs.source = Source::Managed;
    desk.confirm(Change::Shadows(true));
    assert!(desk.can_apply());
    desk.snap["health"]["status"] = json!("stale");
    assert!(!desk.can_apply());
    desk.pending = None;
    desk.confirm(Change::Shadows(true));
    assert!(desk.pending.is_none());
    assert_eq!(desk.status(), "Stale data");
    desk.confirm(Change::Halt);
    assert!(desk.pending.is_some());
}

#[test]
fn late_confirmation_fails_closed_if_the_ledger_identity_is_missing() {
    for k in ["revision", "session_id", "mode"] {
        let mut desk = Desk::preview();
        desk.forced_demo = false;
        desk.prefs.source = Source::Managed;
        desk.snap[k] = V::Null;
        assert!(!desk.writable(), "{k}");
    }
}

#[test]
fn previews_dont_expire_or_connect_to_a_real_account() {
    let mut desk = Desk::preview();
    desk.snap["telemetry"]["updated_at_utc"] = json!("2020-06-01T00:00:00Z");
    desk.switch(Source::Managed);
    assert_eq!(desk.prefs.source, Source::Demo);
    assert_eq!(desk.status(), "Simulated");
    assert!(!desk.writable());
}

#[test]
fn delayed_model_answers_cannot_restore_a_deleted_conversation() {
    let mut app = Desk::preview();
    app.page = Page::Settings;
    app.settings_tab = 2;
    let (send, _recv) = std::sync::mpsc::channel();
    let (events, rx) = std::sync::mpsc::channel();
    app.waiting = true;
    app.link = Some(Link { tx: send, rx });
    let mut rt = workstation(app);
    tap(&mut rt, "forget");
    events
        .send(Event::Reply(
            0,
            "example".into(),
            "previous request".into(),
            Page::Risk,
        ))
        .unwrap();
    rt.frame(1. / 60.);
    assert!(rt.state.prefs.history.is_empty());
    assert!(!rt.state.waiting);
}

#[test]
fn analytics_calendar_aligns_utc_dates_and_distinguishes_missing_slots() {
    let mut desk = Desk::preview();
    desk.page = Page::Analytics;
    desk.snap["daily_stats"] = json!([
        {"account_id":"strategy_a","utc_date":"2024-02-29","net_pnl_gbp":"3.20"},
        {"account_id":"strategy_b","utc_date":"2024-02-29","net_pnl_gbp":"-0.30"},
        {"account_id":"strategy_b","utc_date":"2024-03-01","net_pnl_gbp":"2.70"},
        {"account_id":"shadow_a","utc_date":"2024-04-30","net_pnl_gbp":"120.00"},
    ]);
    let mut rt = workstation(desk);
    assert!(rt.find("day-2024-03-01").is_some());
    assert!(rt.find("day-2024-04-30").is_none());
    tap(&mut rt, "month-prev");
    let (x, _) = rt.find("day-2024-02-29").unwrap();
    let (col, _) = rt.find("weekday-Thu").unwrap();
    for day in ["01", "08", "15", "22"] {
        let (x, _) = rt.find(&format!("day-2024-02-{day}")).unwrap();
        assert!((x - col).abs() < 1., "Thursday {day} at {x}, header {col}");
    }
    assert!((x - col).abs() < 1., "Thursday {col} actual {x}");
    tap(&mut rt, "month-next");
    assert!(rt.find("day-2024-03-01").is_some());
}

#[test]
fn stale_feed_and_audit_faults_remain_visible_while_halted() {
    for field in ["journal_fault", "feed_stale"] {
        let mut desk = Desk::preview();
        desk.forced_demo = false;
        desk.prefs.source = Source::Managed;
        desk.snap["health"]["kill_switch_engaged"] = json!(true);
        desk.snap["health"][field] = json!(true);
        desk.snap["health"]["status"] = json!("halt");
        assert_eq!(desk.status(), "Halted");
        assert!(!desk.current());
        let rt = workstation(desk);
        assert!(rt.find("telemetry-warning").is_some());
    }
}

#[test]
fn risk_shows_each_reported_strategy_interval() {
    let mut desk = Desk::preview();
    desk.page = Page::Risk;
    desk.snap["health"]["decision_intervals"] = json!([
        {"symbol":"BTC/GBP","interval_seconds":300,"state":"evaluated","history_bars":67},
        {"symbol":"BTC/GBP","interval_seconds":3600,"state":"overdue","history_bars":13}
    ]);
    let rt = workstation(desk);
    assert!(rt.find("decision-0").is_some());
    assert!(rt.find("decision-1").is_some());
}

#[test]
fn sample_candles_are_contiguous_and_distinct_per_market_and_interval() {
    let base = sample_bars("BTC/GBP", "5m");
    for bars in [sample_bars("ETH/GBP", "5m"), sample_bars("BTC/GBP", "1h")] {
        assert!(bars
            .windows(2)
            .all(|b| b[0].close == b[1].open && b[1].time > b[0].time));
        assert!(bars.iter().all(|b| b.high >= b.open.max(b.close)
            && b.low <= b.open.min(b.close)
            && b.low > 0.
            && b.volume > 0.));
        assert!(bars
            .iter()
            .zip(&base)
            .any(|(a, b)| (a.close / a.open - b.close / b.open).abs() > 0.001));
    }
}

#[test]
fn screenshots_require_explicit_demo_mode_and_respect_scale() {
    let options = |args: &[&str]| {
        Options::try_parse_from(std::iter::once("ballast").chain(args.iter().copied()))
    };
    assert!(options(&["--capture", "screen.png"]).is_err());
    assert!(options(&["--demo", "--capture", "screen.png", "--scale", "2"]).is_ok());
    assert!(options(&["--demo", "--capture", "screen.png", "--page", "typo"]).is_err());
    assert!(options(&["--demo", "--scale", "2"]).is_err());
    assert!(options(&["--demo", "--capture", "screen.png", "--scale", "0"]).is_err());
}
