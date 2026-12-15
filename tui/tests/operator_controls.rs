use ballast_tui::app::{poll_once, App};
use ballast_tui::health::HealthUrl;
use ballast_tui::operator::{CliOperator, OperatorAction, OperatorPrompt};
use ballast_tui::state::ViewState;
use ratatui::crossterm::event::{KeyCode, KeyModifiers};
use std::path::{Path, PathBuf};
use std::time::Duration;

mod common;

const HEALTH_OK: &str = include_str!("fixtures/health_ok.json");

fn fixture_state(db: &Path) -> ViewState {
    common::create_dashboard_fixture_db(db);
    let (addr, server) = common::serve_once(HEALTH_OK);
    let url = HealthUrl::parse(&format!("http://{addr}/health")).unwrap();
    let outcome = poll_once(db, &url);
    server.join().unwrap();
    let mut state = ViewState::new();
    state.apply_poll(&outcome);
    assert!(state.ledger_loaded);
    state
}

#[cfg(unix)]
fn write_script(dir: &Path, name: &str, body: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let path = dir.join(name);
    std::fs::write(&path, body).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}

#[cfg(unix)]
fn recording_script(dir: &Path, record: &Path, exit_code: i32) -> PathBuf {
    let body = if exit_code == 0 {
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\nexit 0\n",
            record.display()
        )
    } else {
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\necho 'database is locked' >&2\nexit {}\n",
            record.display(),
            exit_code
        )
    };
    write_script(dir, &format!("fake-engine-{exit_code}.sh"), &body)
}

fn press(app: &mut App, code: KeyCode) {
    app.handle_key(code, KeyModifiers::NONE);
}

fn type_text(app: &mut App, text: &str) {
    for ch in text.chars() {
        press(app, KeyCode::Char(ch));
    }
}

fn recorded_lines(path: &Path) -> Vec<String> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect()
}

#[cfg(unix)]
#[test]
fn unconfirmed_halt_keystroke_does_not_spawn_or_change_kill_switch_state() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("audit.sqlite");
    let state = fixture_state(&db);
    assert!(!state.kill_switch_engaged);
    let before = std::fs::read(&db).unwrap();
    let record = dir.path().join("args.txt");
    let script = recording_script(dir.path(), &record, 0);
    let mut app = App::new(state, Duration::from_millis(1000))
        .with_operator(Box::new(CliOperator::new(&script, &db)));

    press(&mut app, KeyCode::Char('h'));
    assert!(matches!(
        app.state.operator.prompt,
        OperatorPrompt::ConfirmHalt { .. }
    ));
    assert!(!record.exists(), "arming must not spawn the engine CLI");
    assert!(!app.state.kill_switch_engaged);
    assert_eq!(before, std::fs::read(&db).unwrap());

    // The arming key is not the confirm key, and unrelated keys are ignored.
    press(&mut app, KeyCode::Char('h'));
    press(&mut app, KeyCode::Char('c'));
    press(&mut app, KeyCode::Char('x'));
    assert!(
        !record.exists(),
        "unconfirmed keys must not spawn the engine CLI"
    );
    assert!(matches!(
        app.state.operator.prompt,
        OperatorPrompt::ConfirmHalt { .. }
    ));
    assert!(!app.state.kill_switch_engaged);

    press(&mut app, KeyCode::Esc);
    assert_eq!(app.state.operator.prompt, OperatorPrompt::Idle);
    assert!(
        !app.should_quit,
        "Esc cancels the prompt instead of quitting"
    );
    assert!(!record.exists());
}

#[cfg(unix)]
#[test]
fn confirmed_halt_spawns_engine_cli_with_default_reason_and_ledger_is_untouched() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("audit.sqlite");
    let state = fixture_state(&db);
    let before = std::fs::read(&db).unwrap();
    let record = dir.path().join("args.txt");
    let script = recording_script(dir.path(), &record, 0);
    let mut app = App::new(state, Duration::from_millis(1000))
        .with_operator(Box::new(CliOperator::new(&script, &db)));

    press(&mut app, KeyCode::Char('h'));
    press(&mut app, KeyCode::Char('y'));

    let args = recorded_lines(&record);
    assert_eq!(args.len(), 3, "{args:?}");
    assert_eq!(args[0], "halt");
    assert_eq!(
        args[1],
        format!("--db={}", db.display()),
        "engine CLI must receive the TUI ledger path"
    );
    assert_eq!(args[2], "--reason=operator halt from ballast-tui");
    assert_eq!(app.state.operator.prompt, OperatorPrompt::Idle);
    assert!(app.state.operator.error.is_none());
    assert!(
        app.state
            .operator
            .status
            .as_deref()
            .unwrap_or("")
            .contains("HALT sent"),
        "{:?}",
        app.state.operator.status
    );
    assert_eq!(
        before,
        std::fs::read(&db).unwrap(),
        "the TUI process itself must not write the ledger"
    );
    assert!(!app.state.kill_switch_engaged);
}

#[cfg(unix)]
#[test]
fn clear_requires_typed_non_empty_reason_and_second_confirm_key() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("audit.sqlite");
    let state = fixture_state(&db);
    let record = dir.path().join("args.txt");
    let script = recording_script(dir.path(), &record, 0);
    let mut app = App::new(state, Duration::from_millis(1000))
        .with_operator(Box::new(CliOperator::new(&script, &db)));

    press(&mut app, KeyCode::Char('c'));
    assert!(matches!(
        app.state.operator.prompt,
        OperatorPrompt::ClearReason { .. }
    ));

    // Empty and whitespace-only reasons are rejected and shown as errors.
    press(&mut app, KeyCode::Enter);
    let err = app.state.operator.error.clone().unwrap_or_default();
    assert!(err.contains("empty"), "{err}");
    assert!(!record.exists());
    assert!(matches!(
        app.state.operator.prompt,
        OperatorPrompt::ClearReason { .. }
    ));

    type_text(&mut app, "   ");
    press(&mut app, KeyCode::Enter);
    let err = app.state.operator.error.clone().unwrap_or_default();
    assert!(err.contains("empty"), "{err}");
    assert!(!record.exists());

    // Backspace and trim are applied before the confirm step.
    type_text(&mut app, "manual clearz");
    press(&mut app, KeyCode::Backspace);
    press(&mut app, KeyCode::Enter);
    assert_eq!(
        app.state.operator.prompt,
        OperatorPrompt::ConfirmClear {
            reason: "manual clear".to_owned()
        }
    );
    assert!(app.state.operator.error.is_none());
    assert!(!record.exists(), "confirm step must not spawn yet");

    // Cancelling at the confirm step sends nothing.
    press(&mut app, KeyCode::Char('n'));
    assert_eq!(app.state.operator.prompt, OperatorPrompt::Idle);
    assert!(!record.exists());

    // Re-enter and confirm with the distinct confirm key.
    press(&mut app, KeyCode::Char('c'));
    type_text(&mut app, "  paper soak  ");
    press(&mut app, KeyCode::Enter);
    press(&mut app, KeyCode::Char('y'));

    let args = recorded_lines(&record);
    assert_eq!(args.len(), 3, "{args:?}");
    assert_eq!(args[0], "clear");
    assert_eq!(args[1], format!("--db={}", db.display()));
    assert_eq!(args[2], "--reason=paper soak");
    assert!(app.state.operator.error.is_none());
    assert!(
        app.state
            .operator
            .status
            .as_deref()
            .unwrap_or("")
            .contains("CLEAR sent: paper soak"),
        "{:?}",
        app.state.operator.status
    );
}

#[cfg(unix)]
#[test]
fn failed_engine_cli_reports_error_and_ctrl_c_still_quits_prompt() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("audit.sqlite");
    let state = fixture_state(&db);
    let record = dir.path().join("args.txt");
    let script = recording_script(dir.path(), &record, 3);
    let mut app = App::new(state, Duration::from_millis(1000))
        .with_operator(Box::new(CliOperator::new(&script, &db)));

    press(&mut app, KeyCode::Char('h'));
    press(&mut app, KeyCode::Char('y'));
    let err = app.state.operator.error.clone().unwrap_or_default();
    assert!(err.contains("failed"), "{err}");
    assert!(err.contains("database is locked"), "{err}");
    assert!(app.state.operator.status.is_none());
    assert_eq!(app.state.operator.prompt, OperatorPrompt::Idle);
    assert!(!app.state.kill_switch_engaged);

    press(&mut app, KeyCode::Char('c'));
    type_text(&mut app, "manual clear");
    app.handle_key(KeyCode::Char('c'), KeyModifiers::CONTROL);
    assert!(app.should_quit);
}

/// Runs the real engine operator CLI when `BALLAST_ENGINE_BIN` is set, proving
/// that TUI-constructed arguments append a `kill_switch_events` row through
/// the #19 operator path.
#[test]
fn real_engine_cli_round_trip_when_engine_binary_configured() {
    let Ok(bin) = std::env::var("BALLAST_ENGINE_BIN") else {
        return;
    };
    if bin.trim().is_empty() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("audit.sqlite");
    let _state = fixture_state(&db);
    let op = CliOperator::new(&bin, &db);

    let count_events = || -> i64 {
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.query_row("SELECT COUNT(*) FROM kill_switch_events", [], |r| r.get(0))
            .unwrap()
    };
    let latest = || -> (i64, String, String) {
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.query_row(
            "SELECT engaged, reason, actor FROM kill_switch_events ORDER BY rowid DESC LIMIT 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap()
    };

    let before = count_events();
    op.run_cli(OperatorAction::Clear, "  operator clear from tui  ")
        .expect("real engine clear");
    assert_eq!(count_events(), before + 1);
    let (engaged, reason, actor) = latest();
    assert_eq!(engaged, 0);
    assert_eq!(reason, "operator clear from tui");
    assert_eq!(actor, "operator_cli");

    op.run_cli(OperatorAction::Halt, "operator halt from ballast-tui")
        .expect("real engine halt");
    assert_eq!(count_events(), before + 2);
    let (engaged, reason, actor) = latest();
    assert_eq!(engaged, 1);
    assert_eq!(reason, "operator halt from ballast-tui");
    assert_eq!(actor, "operator_cli");

    let err = op.run_cli(OperatorAction::Clear, "   ").unwrap_err();
    assert!(err.contains("empty"), "{err}");
    assert_eq!(count_events(), before + 2);
}

#[cfg(unix)]
#[test]
fn strategy_library_assignment_requires_confirmation_and_spawns_set_strategy_cli() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("audit.sqlite");
    let state = fixture_state(&db);
    let before = std::fs::read(&db).unwrap();
    let record = dir.path().join("args.txt");
    let script = recording_script(dir.path(), &record, 0);
    let mut app = App::new(state, Duration::from_millis(1000))
        .with_operator(Box::new(CliOperator::new(&script, &db)));

    // Open Strategy Library (`s`), browse to Range Mean Reversion (`Down`), arm Slot A (`a`).
    press(&mut app, KeyCode::Char('s'));
    press(&mut app, KeyCode::Down);
    press(&mut app, KeyCode::Char('a'));
    assert!(matches!(
        app.state.operator.prompt,
        OperatorPrompt::ConfirmSetStrategy { .. }
    ));
    assert!(!record.exists(), "arming must not spawn set-strategy");

    // Cancel with Esc.
    press(&mut app, KeyCode::Esc);
    assert_eq!(app.state.operator.prompt, OperatorPrompt::Idle);
    assert!(!record.exists());

    // Re-arm Slot A and confirm with `y`.
    press(&mut app, KeyCode::Char('a'));
    press(&mut app, KeyCode::Char('y'));
    let args = recorded_lines(&record);
    assert_eq!(
        args,
        vec![
            "set-strategy".to_owned(),
            format!("--db={}", db.display()),
            "--account=strategy_a".to_owned(),
            "--strategy=range_mean_reversion".to_owned(),
        ]
    );
    assert_eq!(
        before,
        std::fs::read(&db).unwrap(),
        "the TUI process itself must not write the ledger"
    );
    assert!(
        app.state
            .operator
            .status
            .as_deref()
            .unwrap_or("")
            .contains("strategy_a -> Range Mean Reversion"),
        "{:?}",
        app.state.operator.status
    );
}

#[cfg(unix)]
#[test]
fn agent_brain_autonomy_toggle_requires_confirmation_and_spawns_set_autonomy_cli() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("audit.sqlite");
    let state = fixture_state(&db);
    let record = dir.path().join("args.txt");
    let script = recording_script(dir.path(), &record, 0);
    let mut app = App::new(state, Duration::from_millis(1000))
        .with_operator(Box::new(CliOperator::new(&script, &db)));

    press(&mut app, KeyCode::Char('g'));
    press(&mut app, KeyCode::Char('e'));
    assert!(matches!(
        app.state.operator.prompt,
        OperatorPrompt::ConfirmSetAutonomy { enabled: true }
    ));
    assert!(!record.exists());

    press(&mut app, KeyCode::Char('y'));
    let args = recorded_lines(&record);
    assert_eq!(
        args,
        vec![
            "set-autonomy".to_owned(),
            format!("--db={}", db.display()),
            "--enabled=true".to_owned(),
        ]
    );
}
