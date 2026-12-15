use super::*;
use crate::ledger::LedgerLease;
use ballast_client::Client;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn isolated_desktop_session_controls_only_its_own_paper_engine() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("paper.sqlite");
    let _lease = LedgerLease::try_acquire(&db).unwrap();
    let ledger = PaperLedger::open(&db).unwrap();
    super::super::accounts::prepare(&ledger).unwrap();
    ledger.ensure_account("strategy_a", 100.into()).unwrap();
    ledger.ensure_account("strategy_b", 200.into()).unwrap();
    ledger.conn.execute_batch(
        "INSERT INTO equity_snapshots VALUES ('1','strategy_a','2026-01-01T10:00:00Z','101.02');
         INSERT INTO equity_snapshots VALUES ('2','strategy_b','2026-01-01T10:00:00Z','204.03');
         INSERT INTO paper_positions VALUES ('strategy_a','BTC/GBP','0.01','5','2026-01-01T10:00:00Z');
         INSERT INTO paper_positions VALUES ('strategy_a','ETH/GBP','0.00','5','2026-01-01T10:00:00Z');
         INSERT INTO strategy_state VALUES ('strategy_a','BTC/GBP','5','8',0,0,3,'2026-01-01T10:00:00Z');
         INSERT INTO execution_checkpoint VALUES ('strategy_a','owner_a',0,0,'{\"BTC/GBP\":\"6.50\"}');
         INSERT INTO risk_state VALUES ('strategy_a','2026-01-01',0,0,1,0,4,'100','108',2,3,4,'2026-01-01T10:00:00Z');
         INSERT INTO signals VALUES ('signal1','2026-01-01T10:01:00Z','strategy','paper','BTC/GBP','BTC','GBP','buy','enter','1.0','intraday','deterministic','{}');
         INSERT INTO risk_rejections VALUES ('r1','signal1','2026-01-01T10:01:00Z','stale','feed stale','strategy_a');
         INSERT INTO equity_snapshots VALUES ('3','strategy_a','2026-01-01T10:01:00Z','999');
         INSERT INTO equity_snapshots VALUES ('4','strategy_b','2026-01-01T10:01:01Z','123');
         INSERT INTO daily_stats SELECT '2025-12-30',account_id,'100','111.11','120','0','0','0','0','0','0','0',0,0,0,0,0,0,0,0,'{}',NULL FROM paper_accounts;
         INSERT INTO daily_stats SELECT '2025-12-31',account_id,'100','112.01','120','0','0','0','0','0','0','0',0,0,0,0,0,0,0,0,'{}',NULL FROM paper_accounts WHERE account_id='strategy_b';
         INSERT INTO equity_snapshots VALUES ('5','strategy_a_shadow','2026-01-01T10:00:00Z','987');"
    ).unwrap();
    let (tx, rx) = watch::channel(false);
    let bridge = start(dir.path(), &db, HealthState::new(), tx.clone())
        .await
        .unwrap();
    assert!(start(dir.path(), &db, HealthState::new(), tx.clone())
        .await
        .is_err());
    let descriptor = dir.path().join(SESSION_FILE);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            descriptor.metadata().unwrap().permissions().mode() & 0o077,
            0
        );
    }
    let saved = fs::read(&descriptor).unwrap();
    let mut stale: Session = serde_json::from_slice(&saved).unwrap();
    stale.session_id = Uuid::new_v4().to_string();
    fs::write(&descriptor, serde_json::to_vec(&stale).unwrap()).unwrap();
    assert!(Client::attach(dir.path()).is_err());
    fs::write(&descriptor, saved).unwrap();
    let mut client = Client::attach(dir.path()).unwrap();
    let mut other = Client::attach(dir.path()).unwrap();
    let snapshot = client.snapshot().unwrap();
    assert_eq!(snapshot["mode"], "paper");
    assert_eq!(snapshot["accounts"][0]["account_id"], "strategy_a");
    assert_eq!(snapshot["equity"][0]["equity_gbp"], "101.02");
    assert_eq!(snapshot["equity"][1]["account_id"], "strategy_b");
    assert_eq!(snapshot["positions"][0]["quantity"], "0.01");
    assert_eq!(snapshot["positions"].as_array().unwrap().len(), 1);
    assert_eq!(snapshot["risk"][0]["day_peak_equity_gbp"], "108");
    assert_eq!(snapshot["accounts"][0]["exit_owner"], "owner_a");
    assert_eq!(snapshot["positions"][0]["peak_since_entry"], "8");
    assert_eq!(snapshot["positions"][0]["trailing_stop"], "6.50");
    assert_eq!(snapshot["rejections"][0]["reason"], "feed stale");
    assert_eq!(snapshot["rejections"][0]["symbol"], "BTC/GBP");
    assert_eq!(snapshot["signals"][0]["account_id"], "strategy_a");
    assert_eq!(snapshot["portfolio_equity"].as_array().unwrap().len(), 2);
    assert_eq!(snapshot["portfolio_equity"][0]["source"], "day_end");
    assert_eq!(snapshot["portfolio_equity"][0]["equity_gbp"], "222.22");
    assert_eq!(snapshot["portfolio_equity"][1]["equity_gbp"], "305.05");
    assert!(snapshot["weekly"].is_object());
    assert!(snapshot.get("secret").is_none());
    assert!(client
        .command(Command::Halt {
            reason: "  ".into()
        })
        .is_err());
    client.snapshot().unwrap();
    client
        .command(Command::Halt {
            reason: "desktop operator".into(),
        })
        .unwrap();
    assert_eq!(
        ledger.latest_kill_switch().unwrap().reason(),
        "desktop operator"
    );
    assert!(other
        .command(Command::Shutdown)
        .unwrap_err()
        .contains("stale"));
    assert!(!*rx.borrow());
    assert!(client
        .command(Command::Clear {
            reason: "attempt during run".into()
        })
        .is_err());
    assert!(ledger.latest_kill_switch().unwrap().is_engaged());
    assert_eq!(
        client.snapshot().unwrap()["audit"][0]["reason"],
        "desktop operator"
    );
    client
        .command(Command::SetAutonomy { enabled: false })
        .unwrap();
    assert_eq!(client.snapshot().unwrap()["autonomy_enabled"], false);
    assert!(client
        .command(Command::SetStrategy {
            account: "arbitrary".into(),
            strategy: "paused".into()
        })
        .is_err());
    client.snapshot().unwrap();
    client
        .command(Command::SetStrategy {
            account: "strategy_a".into(),
            strategy: "paused".into(),
        })
        .unwrap();
    assert_eq!(
        client.snapshot().unwrap()["accounts"][0]["strategy_id"],
        "paused"
    );
    cli_halt(&db, "external operator").unwrap();
    assert!(client
        .command(Command::SetAutonomy { enabled: true })
        .unwrap_err()
        .contains("stale"));
    assert_eq!(client.snapshot().unwrap()["autonomy_enabled"], false);
    client.command(Command::Shutdown).unwrap();
    let mut rx = rx;
    timeout(Duration::from_secs(2), rx.wait_for(|stopping| *stopping))
        .await
        .unwrap()
        .unwrap();
    drop(bridge);
    assert!(!dir.path().join(SESSION_FILE).exists());
    assert!(Client::attach(dir.path()).is_err());
}

#[test]
fn rejects_wrong_version_identity_and_replay_before_mutation() {
    let session = Session {
        version: VERSION,
        session_id: "abc".into(),
        secret: "a".repeat(64),
        port: 1234,
    };
    let mut request = Request {
        version: VERSION + 1,
        session_id: "abc".into(),
        nonce: Uuid::new_v4().to_string(),
        operation: Operation::Snapshot,
    };
    assert!(validate(&session, &request).is_err());
    request.version = VERSION;
    request.session_id = "other".into();
    assert!(validate(&session, &request).is_err());
    request.session_id = "abc".into();
    assert!(validate(&session, &request).is_ok());
    let mut epoch = Revision::default();
    epoch.accept(0).unwrap();
    assert!(epoch.accept(0).is_err());
}
