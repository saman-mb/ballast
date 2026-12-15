#![forbid(unsafe_code)]

use ballast_client::{Client, Command};
use ballast_engine::runtime::{cli_clear, run_desktop_daemon, DaemonConfig};
use ballast_engine::PaperLedger;
use futures_util::StreamExt;
use std::time::Duration;
use tokio::sync::watch;

#[test]
fn desktop_flag_cannot_be_combined_with_live_preflight() {
    let tmp = tempfile::tempdir().unwrap();
    let result = std::process::Command::new(env!("CARGO_BIN_EXE_ballast-engine"))
        .current_dir(tmp.path())
        .args([
            "run",
            "--live",
            "--desktop-dir",
            "session",
            "--db",
            "paper.sqlite",
        ])
        .output()
        .unwrap();
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("--desktop-dir"));
    assert!(!tmp.path().join("session").exists());
    assert!(!tmp.path().join("paper.sqlite").exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn desktop_can_detach_and_attach_to_the_same_isolated_paper_daemon() {
    let tmp = tempfile::tempdir().unwrap();
    // Re-exec in an isolated profile so relative paths cannot resolve against
    // the checkout and parallel tests retain their own working directory.
    if std::env::var_os("BALLAST_TEST_PACKAGED_PROFILE").is_none() {
        let config = tmp.path().join("config");
        std::fs::create_dir(&config).unwrap();
        for (name, content) in [
            ("agent", include_str!("../../config/agent.example.yaml")),
            ("fees", include_str!("../../config/fees.example.yaml")),
            ("fx", include_str!("../../config/fx.example.yaml")),
            ("risk", include_str!("../../config/risk.example.yaml")),
            (
                "allowlist",
                include_str!("../../config/allowlist.example.yaml"),
            ),
        ] {
            std::fs::write(config.join(format!("{name}.example.yaml")), content).unwrap();
        }
        let result = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "desktop_can_detach_and_attach_to_the_same_isolated_paper_daemon",
            ])
            .env("BALLAST_TEST_PACKAGED_PROFILE", "1")
            .env("BALLAST_MODE", "paper")
            .current_dir(tmp.path())
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{} {}",
            String::from_utf8_lossy(&result.stdout),
            String::from_utf8_lossy(&result.stderr)
        );
        assert!(String::from_utf8_lossy(&result.stdout).contains("1 passed"));
        return;
    }
    let dir = tmp.path().join("session");
    let db = tmp.path().join("paper.sqlite");
    let feed = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = feed.local_addr().unwrap();
    let mock = tokio::spawn(async move {
        let (stream, _) = feed.accept().await.unwrap();
        let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
        while socket.next().await.is_some() {}
    });
    let cfg = DaemonConfig {
        db_path: db.clone(),
        venue: "mock".into(),
        ws_url_override: Some(format!("ws://{addr}")),
        health_bind: "127.0.0.1:0".parse().unwrap(),
        report_dir: Some(tmp.path().join("reports")),
        ..DaemonConfig::default()
    };
    let (tx, _) = watch::channel(false);
    let session = dir.clone();
    let daemon = tokio::spawn(async move { run_desktop_daemon(cfg, &session, tx).await });
    tokio::time::timeout(Duration::from_secs(5), async {
        while !dir.join("session.json").is_file() {
            assert!(!daemon.is_finished(), "early daemon exit");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    let client = Client::attach(&dir).unwrap();
    let id = client.session_id().to_owned();
    drop(client);
    assert!(!daemon.is_finished());
    let mut client = Client::attach(&dir).unwrap();
    assert_eq!(id, client.session_id());
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let s = client.snapshot().unwrap();
            if s["telemetry"]["venue"] == "mock" {
                assert_eq!(s["portfolio_equity"][0]["source"], "mark");
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        client.candles("BTC/GBP", "15m").unwrap()["candles"],
        serde_json::json!([])
    );
    assert!(client.candles("BTC/GBP&symbol=ETH/GBP", "5m").is_err());
    client
        .command(Command::Halt {
            reason: "test operator".into(),
        })
        .unwrap();
    assert!(cli_clear(&db, "during run").is_err());
    client.command(Command::Shutdown).unwrap();
    tokio::time::timeout(Duration::from_secs(5), daemon)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(!dir.join("session.json").exists());
    assert!(client.snapshot().is_err());
    assert_eq!(
        PaperLedger::open_read_only(&db)
            .unwrap()
            .latest_kill_switch()
            .unwrap()
            .reason(),
        "test operator"
    );
    assert!(tmp.path().join("reports").exists());
    assert!(cli_clear(&db, "  ").is_err());
    cli_clear(&db, "after stop").unwrap();
    assert!(!PaperLedger::open_read_only(&db)
        .unwrap()
        .latest_kill_switch()
        .unwrap()
        .is_engaged());
    mock.abort();
}
