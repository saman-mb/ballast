use std::path::Path;
use std::process::Command;

mod common;

const HEALTH_HALT: &str = include_str!("fixtures/health_halt.json");
const HEALTH_STALE: &str = include_str!("fixtures/health_stale.json");

fn binary() -> &'static str {
    env!("CARGO_BIN_EXE_ballast-tui")
}

fn snapshot_bytes(path: &Path) -> Vec<u8> {
    std::fs::read(path).unwrap()
}

#[test]
fn plain_flag_renders_fixture_health_and_read_only_ledger() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("fixture.sqlite");
    common::create_fixture_db(&db, false, "operator cleared for paper validation", 2);
    let before = snapshot_bytes(&db);

    let (addr, server) = common::serve_once(HEALTH_STALE);
    let output = Command::new(binary())
        .args([
            "--plain",
            "--db",
            db.to_str().unwrap(),
            "--health-url",
            &format!("http://{addr}/health"),
        ])
        .output()
        .unwrap();
    server.join().unwrap();

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("mode=paper"), "{stdout}");
    assert!(stdout.contains("kill_switch_engaged=false"), "{stdout}");
    assert!(stdout.contains("feed=stale"), "{stdout}");
    assert!(stdout.contains("feed_detail=\"feed stale\""), "{stdout}");
    assert!(stdout.contains("open_paper_orders=2"), "{stdout}");
    assert!(stdout.contains("account=strategy_a"), "{stdout}");
    assert!(
        stdout.contains("cash_gbp=1012.3456789012345678"),
        "decimal cash must stay exact text: {stdout}"
    );
    assert_eq!(
        before,
        snapshot_bytes(&db),
        "TUI must not modify the ledger"
    );
}

#[test]
fn ballast_env_vars_configure_db_and_health_url() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("fixture.sqlite");
    common::create_fixture_db(&db, false, "operator cleared for paper validation", 2);

    let (addr, server) = common::serve_once(HEALTH_STALE);
    let output = Command::new(binary())
        .arg("--plain")
        .env("BALLAST_AUDIT_DB", &db)
        .env("BALLAST_HEALTH_URL", format!("http://{addr}/health"))
        .output()
        .unwrap();
    server.join().unwrap();

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("mode=paper"), "{stdout}");
    assert!(stdout.contains("open_paper_orders=2"), "{stdout}");
}

#[test]
fn non_tty_stdout_falls_back_to_plain_dump_without_the_flag() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("fixture.sqlite");
    common::create_fixture_db(&db, true, "kill switch engaged by operator", 1);

    let (addr, server) = common::serve_once(HEALTH_HALT);
    let output = Command::new(binary())
        .env("TERM", "xterm-256color")
        .args([
            "--db",
            db.to_str().unwrap(),
            "--health-url",
            &format!("http://{addr}/health"),
        ])
        .output()
        .unwrap();
    server.join().unwrap();

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("mode=paper"), "{stdout}");
    assert!(stdout.contains("kill_switch_engaged=true"), "{stdout}");
    assert!(stdout.contains("open_paper_orders=1"), "{stdout}");
    assert!(stdout.contains("health_status=halt"), "{stdout}");
}

#[test]
fn non_loopback_health_url_is_rejected_before_any_poll() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("fixture.sqlite");
    common::create_fixture_db(&db, false, "operator cleared for paper validation", 0);

    for url in [
        "http://192.0.2.10:9100/health",
        "http://0.0.0.0:9100/health",
        "http://example.com:9100/health",
        "https://127.0.0.1:9100/health",
    ] {
        let output = Command::new(binary())
            .args(["--plain", "--db", db.to_str().unwrap(), "--health-url", url])
            .output()
            .unwrap();
        assert!(!output.status.success(), "{url} should be refused");
        assert_eq!(output.status.code(), Some(2), "{url}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("loopback") || stderr.contains("scheme"),
            "{url}: {stderr}"
        );
        assert!(output.stdout.is_empty(), "no status dump on refused URL");
    }
}

#[test]
fn missing_ledger_still_prints_health_and_exits_nonzero() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("missing.sqlite");

    let (addr, server) = common::serve_once(HEALTH_STALE);
    let output = Command::new(binary())
        .args([
            "--plain",
            "--db",
            db.to_str().unwrap(),
            "--health-url",
            &format!("http://{addr}/health"),
        ])
        .output()
        .unwrap();
    server.join().unwrap();

    assert_eq!(output.status.code(), Some(1));
    assert!(!db.exists(), "missing ledger must not be created");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("feed=stale"), "{stdout}");
    assert!(stdout.contains("ledger_error="), "{stdout}");
}
