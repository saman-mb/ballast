use ballast_tui::health::{parse_health_json, HealthStatus};
use ballast_tui::ledger::ReadOnlyLedger;
use ballast_tui::render::{render_plain, render_ui};
use ballast_tui::state::{FeedState, PollOutcome, ViewState};
use ballast_tui::theme::{ColorDepth, Theme, Tone};
use ratatui::backend::TestBackend;
use ratatui::Terminal;

mod common;

const HEALTH_STALE: &str = include_str!("fixtures/health_stale.json");
const HEALTH_HALT: &str = include_str!("fixtures/health_halt.json");
const HEALTH_OK: &str = include_str!("fixtures/health_ok.json");
const HEALTH_STUCK: &str = include_str!("fixtures/health_stuck.json");
const HEALTH_DECISIONS: &str = include_str!("fixtures/health_decisions.json");

fn fixture_state(health_body: &str, open_orders: usize, kill_engaged: bool) -> ViewState {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("fixture.sqlite");
    common::create_fixture_db(
        &db,
        kill_engaged,
        if kill_engaged {
            "kill switch engaged by operator"
        } else {
            "operator cleared for paper validation"
        },
        open_orders,
    );
    let ledger = ReadOnlyLedger::open(&db).unwrap().load_snapshot();
    let health = parse_health_json(health_body);
    let outcome = PollOutcome { ledger, health };
    let mut state = ViewState::new();
    state.apply_poll(&outcome);
    state
}

fn buffer_text(terminal: &Terminal<TestBackend>) -> String {
    let buffer = terminal.backend().buffer();
    let area = buffer.area;
    let mut lines = Vec::new();
    for y in 0..area.height {
        let mut line = String::new();
        for x in 0..area.width {
            if let Some(cell) = buffer.cell((x, y)) {
                line.push_str(cell.symbol());
            }
        }
        lines.push(line);
    }
    lines.join("\n")
}

fn dashboard(state: &ViewState, width: u16, height: u16) -> String {
    let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
    let theme = Theme::from_depth(ColorDepth::Mono);
    terminal
        .draw(|frame| render_ui(frame, state, &theme))
        .unwrap();
    buffer_text(&terminal)
}

#[test]
fn decision_status_distinguishes_overdue_history_from_fresh_quotes_and_refused_entry() {
    let state = fixture_state(HEALTH_DECISIONS, 0, false);
    let screen = dashboard(&state, 40, 12);
    for label in [
        "Kill switch: CLEAR",
        "Health: ok",
        "Feed: fresh",
        "1/2 evaluated",
        "BTC/GBP 1h overdue",
        "BTC/GBP 5m entry refused cost gate",
    ] {
        assert!(screen.contains(label), "missing {label:?}\n{screen}");
    }
    assert!(
        !screen.contains("2026-") && !screen.contains("Session:"),
        "{screen}"
    );
    let wide = dashboard(&state, 112, 24);
    assert!(wide.contains("session-1"), "{wide}");
    assert!(wide.contains("2026-12-31T06:00:00Z"), "{wide}");
    let plain = render_plain(&state);
    for label in [
        "feed=fresh",
        "session_id=session-1",
        "journal_fault=false",
        "decision_coverage=1/2",
        "history_bars=12",
        "evaluated_close_utc=unknown",
        "evaluated_close_utc=2026-12-31T09:55:00Z",
        "regime=range",
        "last_outcome=entry_refused_cost_gate",
    ] {
        assert!(plain.contains(label), "missing {label:?}\n{plain}");
    }
    assert!(plain
        .lines()
        .any(|line| line.contains("interval_seconds=3600")
            && line.contains("state=overdue")
            && line.contains("history_close_utc=2026-12-31T06:00:00Z")));
}

#[test]
fn decision_status_clears_on_legacy_or_failed_poll() {
    for poll in [parse_health_json(HEALTH_OK), Err("offline".to_owned())] {
        let mut state = fixture_state(HEALTH_DECISIONS, 0, false);
        state.apply_health(&poll);
        let plain = render_plain(&state);
        assert!(plain.contains("decision_coverage=unknown"), "{plain}");
        assert!(plain.contains("journal_fault=unknown"), "{plain}");
        assert!(!plain.contains("session-1") && !plain.contains("entry_refused"));
        let screen = dashboard(&state, 80, 24);
        assert!(screen.contains("Strategy: unknown"), "{screen}");
        assert!(!screen.contains("1/2 evaluated"));
    }
}

#[test]
fn decision_journal_fault_and_halt_remain_visible_on_a_small_screen() {
    let state = fixture_state(
        r#"{"mode":"paper","status":"halt","kill_switch_engaged":true,"reason":"operator engaged the kill switch pending review of a fault in the decision journal","journal_fault":true}"#,
        0,
        true,
    );
    let screen = dashboard(&state, 40, 12);
    for label in ["Health: halt", "Kill switch: ENGAGED", "JOURNAL FAULT"] {
        assert!(screen.contains(label), "missing {label:?}\n{screen}");
    }
    assert!(render_plain(&state).contains("journal_fault=true"));
}

#[test]
fn decision_fields_cannot_mask_a_halt_when_interval_data_is_incomplete() {
    let state = fixture_state(
        r#"{"mode":"paper","status":"halt","journal_fault":true,"decision_intervals":[{"state":"evaluated"}]}"#,
        0,
        true,
    );
    let plain = render_plain(&state);
    for label in [
        "health_status=halt",
        "journal_fault=true",
        "decision_coverage=unknown",
    ] {
        assert!(plain.contains(label), "missing {label:?}\n{plain}");
    }
}

#[test]
fn decision_header_flags_disagreement_instead_of_suggesting_a_clear_switch() {
    let state = fixture_state(HEALTH_HALT, 0, false);
    let screen = dashboard(&state, 40, 12);
    assert!(screen.contains("Kill switch: MISMATCH"), "{screen}");
    assert!(screen.contains("Health: halt"), "{screen}");
}

#[test]
fn decision_status_never_counts_history_or_an_old_outcome_as_a_current_evaluation() {
    let mut body: serde_json::Value = serde_json::from_str(HEALTH_DECISIONS).unwrap();
    body["decision_intervals"]
        .as_array_mut()
        .unwrap()
        .truncate(1);
    for status in [
        "history_only",
        "stale_quote",
        "awaiting_history",
        "journal_fault",
    ] {
        body["decision_intervals"][0]["state"] = status.into();
        let state = fixture_state(&body.to_string(), 0, false);
        let screen = dashboard(&state, 80, 24);
        let label = status.replace('_', " ");
        assert!(screen.to_lowercase().contains(&label), "{screen}");
        assert!(!screen.contains("entry refused"), "{screen}");
        assert!(render_plain(&state).contains("decision_coverage=0/1"));
    }
}

#[test]
fn decision_text_cannot_inject_terminal_commands_or_forge_plain_status() {
    let mut body: serde_json::Value = serde_json::from_str(HEALTH_DECISIONS).unwrap();
    body["session_id"] = "session\nkill_switch_engaged=true".into();
    body["decision_intervals"][0]["last_outcome"] = "test\u{1b}[2J".into();
    body["decision_intervals"][1]["symbol"] = "sym\u{202e}test".into();
    let state = fixture_state(&body.to_string(), 0, false);
    for output in [render_plain(&state), dashboard(&state, 112, 24)] {
        assert!(output.contains("overdue"), "{output}");
        assert!(!output.contains(['\u{1b}', '\u{202e}']));
        assert!(!output.contains("kill_switch_engaged=true"));
    }
}

#[test]
fn state_transitions_track_feed_kill_switch_and_poll_errors() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("fixture.sqlite");
    common::create_fixture_db(&db, false, "operator cleared for paper validation", 2);
    let ledger = ReadOnlyLedger::open(&db).unwrap().load_snapshot().unwrap();

    let mut state = ViewState::new();
    assert_eq!(state.mode, "paper");
    assert!(state.kill_switch_engaged, "initial state is fail-safe");
    assert!(matches!(state.feed, FeedState::Unknown(_)));

    // Successful stale poll from fixture health document.
    state.apply_poll(&PollOutcome {
        ledger: Ok(ledger.clone()),
        health: parse_health_json(HEALTH_STALE),
    });
    assert_eq!(state.mode, "paper");
    assert!(!state.kill_switch_engaged);
    assert_eq!(state.open_orders, 2);
    assert_eq!(state.fills, 1);
    assert_eq!(state.accounts.len(), 2);
    assert_eq!(state.feed.label(), "stale");
    assert_eq!(state.feed.detail(), Some("feed stale"));
    assert_eq!(state.health_status, "stale");
    assert!(state.health_reachable);
    assert!(state.health_ledger_mismatch.is_none());

    // Ok status clears staleness.
    state.apply_health(&parse_health_json(HEALTH_OK));
    assert_eq!(state.feed, FeedState::Fresh);
    assert_eq!(state.health_status, "ok");

    // Stuck status keeps feed fresh but exposes stuck count.
    state.apply_health(&parse_health_json(HEALTH_STUCK));
    assert_eq!(state.feed, FeedState::Fresh);
    assert_eq!(state.health_status, "stuck");
    assert_eq!(state.stuck_orders, 2);

    // Halt from health exposes engagement when ledger agrees.
    state.apply_health(&parse_health_json(HEALTH_HALT));
    assert_eq!(state.health_status, "halt");
    assert_eq!(
        state.feed,
        FeedState::Unknown("not reported while halted".to_owned())
    );

    // Unreachable health keeps ledger facts and marks feed unknown.
    state.apply_health(&Err("connection refused".to_owned()));
    assert!(!state.health_reachable);
    assert_eq!(state.health_status, "unreachable");
    assert!(matches!(state.feed, FeedState::Unknown(_)));
    assert_eq!(state.open_orders, 2);
    assert!(!state.kill_switch_engaged);

    // Ledger error leaves health facts visible.
    state.apply_health(&parse_health_json(HEALTH_STALE));
    state.apply_ledger(&Err("open ledger failed".to_owned()));
    assert!(!state.ledger_loaded);
    assert_eq!(state.ledger_error.as_deref(), Some("open ledger failed"));
    assert_eq!(state.feed.label(), "stale");
}

#[test]
fn health_and_ledger_kill_switch_disagreement_is_flagged() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("fixture.sqlite");
    common::create_fixture_db(&db, false, "operator cleared for paper validation", 0);
    let ledger = ReadOnlyLedger::open(&db).unwrap().load_snapshot();
    let mut state = ViewState::new();
    state.apply_poll(&PollOutcome {
        ledger,
        health: parse_health_json(HEALTH_HALT),
    });
    assert!(!state.kill_switch_engaged);
    assert!(
        state
            .health_ledger_mismatch
            .as_deref()
            .unwrap_or("")
            .contains("kill_switch_engaged=true"),
        "{:?}",
        state.health_ledger_mismatch
    );
}

#[test]
fn plain_and_tty_render_show_mode_kill_switch_feed_and_open_orders() {
    let state = fixture_state(HEALTH_STALE, 2, false);

    let plain = render_plain(&state);
    assert!(plain.contains("mode=paper"), "{plain}");
    assert!(plain.contains("kill_switch_engaged=false"), "{plain}");
    assert!(plain.contains("feed=stale"), "{plain}");
    assert!(plain.contains("feed_detail=\"feed stale\""), "{plain}");
    assert!(plain.contains("open_paper_orders=2"), "{plain}");
    assert!(plain.contains("account=strategy_a"), "{plain}");
    assert!(
        plain.contains("cash_gbp=1012.3456789012345678"),
        "decimal cash must stay exact text: {plain}"
    );

    let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
    let theme = Theme::from_depth(ColorDepth::Mono);
    terminal
        .draw(|frame| render_ui(frame, &state, &theme))
        .unwrap();
    let screen = buffer_text(&terminal);
    assert!(screen.contains("Mode: paper"), "{screen}");
    assert!(screen.contains("Kill switch: CLEAR"), "{screen}");
    assert!(screen.contains("Feed: stale (feed stale)"), "{screen}");
    assert!(screen.contains("Open paper orders: 2"), "{screen}");
    assert!(screen.contains("Account: strategy_a"), "{screen}");
    assert!(
        screen.contains("cash_gbp=1012.3456789012345678"),
        "decimal cash must stay exact text in TUI: {screen}"
    );
    assert!(screen.contains("Fills: 1"), "{screen}");
}

#[test]
fn tty_render_shows_engaged_kill_switch_and_handles_tiny_terminals() {
    let state = fixture_state(HEALTH_HALT, 3, true);
    let theme = Theme::from_depth(ColorDepth::Mono);
    let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
    terminal
        .draw(|frame| render_ui(frame, &state, &theme))
        .unwrap();
    let screen = buffer_text(&terminal);
    assert!(screen.contains("Mode: paper"), "{screen}");
    assert!(screen.contains("Kill switch: ENGAGED"), "{screen}");
    assert!(
        screen.contains("kill switch engaged by operator"),
        "{screen}"
    );
    assert!(screen.contains("Open paper orders: 3"), "{screen}");
    assert!(screen.contains("Health: halt"), "{screen}");
    assert!(
        screen.contains("Feed: unknown (not reported while halted)"),
        "{screen}"
    );

    for (width, height) in [(1u16, 1u16), (10, 3), (20, 8), (40, 12)] {
        let mut tiny = Terminal::new(TestBackend::new(width, height)).unwrap();
        tiny.draw(|frame| render_ui(frame, &state, &theme)).unwrap();
        let _ = buffer_text(&tiny);
    }
}

#[test]
fn decimal_money_round_trips_without_binary_floats() {
    let state = fixture_state(HEALTH_OK, 1, false);
    let account = &state.accounts[0];
    assert_eq!(account.starting_equity_gbp, "1000.00");
    assert_eq!(account.cash_gbp, "1012.3456789012345678");
    // The exact decimal text appears verbatim in both renderings.
    assert!(render_plain(&state).contains("starting_equity_gbp=1000.00"));
    assert!(render_plain(&state).contains("cash_gbp=1012.3456789012345678"));

    // Guard against binary floats sneaking into the display crate.
    let sources = [
        include_str!("../src/app.rs"),
        include_str!("../src/dashboard.rs"),
        include_str!("../src/health.rs"),
        include_str!("../src/ledger.rs"),
        include_str!("../src/lib.rs"),
        include_str!("../src/operator.rs"),
        include_str!("../src/regime.rs"),
        include_str!("../src/render.rs"),
        include_str!("../src/state.rs"),
        include_str!("../src/theme.rs"),
        include_str!("../src/main.rs"),
    ];
    for source in sources {
        let code = source
            .lines()
            .filter(|line| !line.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(!code.contains("f32"), "source mentions f32");
        assert!(!code.contains("f64"), "source mentions f64");
    }
}

#[test]
fn health_status_and_theme_resolve_without_panicking() {
    assert_eq!(HealthStatus::parse("ok").unwrap().as_str(), "ok");
    assert_eq!(HealthStatus::parse("halt").unwrap().as_str(), "halt");
    assert_eq!(HealthStatus::parse("stale").unwrap().as_str(), "stale");
    assert_eq!(HealthStatus::parse("stuck").unwrap().as_str(), "stuck");
    assert!(HealthStatus::parse("bogus").is_err());

    let mono = Theme::from_depth(ColorDepth::Mono);
    assert_eq!(mono.color(Tone::Danger), ratatui::style::Color::Reset);
    let truecolor = Theme::from_depth(ColorDepth::TrueColor);
    assert_eq!(
        truecolor.color(Tone::Accent),
        ratatui::style::Color::Rgb(201, 164, 92)
    );
    let ansi = Theme::from_depth(ColorDepth::Ansi256);
    assert_eq!(ansi.color(Tone::Ok), ratatui::style::Color::Indexed(72));
}

#[test]
fn poll_losing_both_switch_sources_clears_the_previous_label_and_reason() {
    let mut state = fixture_state(HEALTH_DECISIONS, 0, false);
    for health in [Err("offline".into()), parse_health_json(HEALTH_OK)] {
        state.apply_poll(&PollOutcome {
            ledger: Err("offline".into()),
            health,
        });
        for screen in [dashboard(&state, 40, 12), dashboard(&state, 112, 36)] {
            assert!(screen.contains("Kill switch: UNKNOWN"), "{screen}");
            assert!(!screen.contains("Kill switch: CLEAR"));
        }
        let plain = render_plain(&state);
        assert!(plain.contains("kill_switch_engaged=unknown"), "{plain}");
        assert!(
            plain.contains("kill_switch_reason=\"unavailable\""),
            "{plain}"
        );
    }
    state.apply_health(&parse_health_json(HEALTH_HALT));
    assert!(dashboard(&state, 40, 12).contains("Kill switch: ENGAGED"));
    state.apply_health(&parse_health_json(HEALTH_STALE));
    assert!(dashboard(&state, 40, 12).contains("Kill switch: CLEAR"));
}

#[test]
fn switch_mismatch_is_visible_in_the_panel_as_well_as_the_header() {
    let screen = dashboard(&fixture_state(HEALTH_HALT, 0, false), 112, 36);
    assert!(screen.contains("Kill switch: MISMATCH"));
    assert!(!screen.contains("Kill switch: CLEAR"), "{screen}");
}

#[test]
fn journal_fault_uses_feed_evidence_independently() {
    for (stale, expected) in [
        (None, "unknown"),
        (Some(false), "fresh"),
        (Some(true), "stale"),
    ] {
        let body = serde_json::json!({
            "status":"stale", "mode":"paper", "journal_fault":true,
            "reason":"decision journal unavailable, entries suspended", "feed_stale":stale
        });
        let state = fixture_state(&body.to_string(), 0, false);
        assert_eq!(state.feed.label(), expected);
        assert_ne!(state.feed.detail(), state.health_reason.as_deref());
        let screen = dashboard(&state, 40, 12);
        assert!(screen.contains("JOURNAL FAULT"), "{screen}");
    }
}

#[test]
fn malformed_optional_fields_never_hide_a_halt() {
    let mut state = ViewState::new();
    state.apply_health(&parse_health_json(
        r#"{"mode":"paper","status":"halt","session_id":5,"journal_fault":"fault","feed_stale":1}"#,
    ));
    assert_eq!(state.health_status, "halt");
    assert!(dashboard(&state, 40, 12).contains("Kill switch: ENGAGED"));
    assert!(render_plain(&state).contains("journal_fault=unknown"));
}

#[test]
fn multiple_control_outcomes_survive_terminal_sanitisation() {
    let mut body: serde_json::Value = serde_json::from_str(HEALTH_DECISIONS).unwrap();
    body["decision_intervals"][0]["last_outcome"] = "entry_refused_cost_gate, no_setup".into();
    let state = fixture_state(&body.to_string(), 0, false);
    assert!(render_plain(&state).contains("last_outcome=entry_refused_cost_gate,no_setup"));
    assert!(dashboard(&state, 112, 24).contains("entry refused cost gate, no setup"));
}

#[test]
fn impossible_coverage_cannot_report_all_intervals_evaluated() {
    let mut body: serde_json::Value = serde_json::from_str(HEALTH_DECISIONS).unwrap();
    let row = body["decision_intervals"][0].clone();
    for rows in [
        serde_json::json!([row, row]),
        serde_json::json!([{ "symbol":"BTC/GBP", "interval_seconds":300, "history_bars":1,
            "history_close_utc":"2026-12-31T09:55:00Z", "evaluated_close_utc":"2026-12-31T09:50:00Z", "state":"evaluated" }]),
    ] {
        body["decision_intervals"] = rows;
        let state = fixture_state(&body.to_string(), 0, false);
        assert!(render_plain(&state).contains("decision_coverage=unknown"));
        assert!(dashboard(&state, 40, 12).contains("Strategy: unknown"));
    }
}

#[test]
fn startup_cannot_infer_connected_feed_from_ok_status() {
    let body = r#"{"mode":"paper","status":"ok","session_id":"boot","feed_stale":null}"#;
    assert_eq!(fixture_state(body, 0, false).feed.label(), "unknown");
}

#[test]
fn journal_fault_supersedes_rows_pending_the_next_engine_refresh() {
    let mut body: serde_json::Value = serde_json::from_str(HEALTH_DECISIONS).unwrap();
    body["journal_fault"] = true.into();
    let plain = render_plain(&fixture_state(&body.to_string(), 0, false));
    assert!(plain.contains("decision_coverage=unknown"));
    assert!(!plain.contains("state=evaluated"));
}
