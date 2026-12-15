#![forbid(unsafe_code)]

use ballast_engine::agent_client::{
    FeatureSnapshotV1, MetaFilterAction, MetaFilterResponseV1, OpenAiMetaFilterClient,
};
use ballast_engine::config::{AgentConfig, AgentMode};
use ballast_engine::live::{
    engine_preflight, live_routing_disabled_message, load_venue_credentials, run_live_preflight,
    startup_kill_switch, CredentialField, CredentialLabels, EngineSecretSource, EnvSecretSource,
    KeyScope, LiveSubmitReject, LiveVenue, PreflightCheck, PreflightFailure, PreflightInput,
    PreflightReport, ScopeProbeError, SecretLoadError, SecretReadError, SecretRef, SecretSource,
    SecretString, SoakReview, SoakReviewLoadError, TradeOnlyScopeProbe, UnqueryableScopeProbe,
};
use ballast_engine::regime::Regime;
use ballast_engine::runtime::{cli_clear, run_daemon_until_shutdown, DaemonConfig};
use ballast_engine::{
    assess, enforce_scaffold_mode, run_scaffold, Broker, BrokerError, CancelAck, ConfigError,
    ExposureSnapshot, KillSwitch, KillSwitchError, MemoryAuditLog, OpenOrder, OrderAck,
    OrderRequest, PaperLedger, RiskLimits, RiskReject, TradingMode,
};
use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use tempfile::tempdir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;

const KEY_PLACEHOLDER: &str = "placeholder-api-key-not-a-real-secret";
const SECRET_PLACEHOLDER: &str = "placeholder-api-secret-not-a-real-secret";

const PASSING_SOAK_YAML: &str = "review_version: 1
decision: pass
gates:
  net_pnl_positive: true
  green_active_days: true
  non_red_days: true
  worst_day: true
  profit_factor: true
  fee_drag: true
  uptime: true
  zero_panics: true
";

#[derive(Clone, Copy)]
struct StubSecretSource {
    api_key: Result<&'static str, SecretReadError>,
    api_secret: Result<&'static str, SecretReadError>,
}

impl StubSecretSource {
    fn valid() -> Self {
        Self {
            api_key: Ok(KEY_PLACEHOLDER),
            api_secret: Ok(SECRET_PLACEHOLDER),
        }
    }
}

impl SecretSource for StubSecretSource {
    fn load(&self, reference: &SecretRef) -> Result<SecretString, SecretReadError> {
        let result = if reference.account.ends_with("-key") {
            self.api_key
        } else {
            self.api_secret
        };
        match result {
            Ok(value) => SecretString::new(value),
            Err(err) => Err(err),
        }
    }
}

#[derive(Clone, Copy)]
struct StubScopeProbe(Result<KeyScope, ScopeProbeError>);

impl StubScopeProbe {
    fn trade_only() -> Self {
        Self(Ok(KeyScope::trade_only()))
    }
}

impl TradeOnlyScopeProbe for StubScopeProbe {
    fn query_key_scope(&self, _venue: LiveVenue) -> Result<KeyScope, ScopeProbeError> {
        self.0
    }
}

fn write_soak(dir: &Path, name: &str, content: &str) -> PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, content).unwrap();
    path
}

fn check_result(
    report: &PreflightReport,
    check: PreflightCheck,
) -> &ballast_engine::live::PreflightCheckResult {
    report
        .checks
        .iter()
        .find(|item| item.check == check)
        .expect("checklist item present")
}

fn run_passing_preflight(
    soak_path: &Path,
    kill_switch: &KillSwitch,
) -> ballast_engine::live::PreflightOutcome {
    let labels = CredentialLabels::default();
    let source = StubSecretSource::valid();
    let probe = StubScopeProbe::trade_only();
    run_live_preflight(&PreflightInput {
        live_requested: true,
        venue: LiveVenue::Kraken,
        labels: &labels,
        secret_source: &source,
        scope_probe: &probe,
        soak_review_path: soak_path,
        kill_switch: Some(kill_switch),
    })
}

fn run_preflight_with(
    live_requested: bool,
    soak_path: &Path,
    source: &dyn SecretSource,
    probe: &dyn TradeOnlyScopeProbe,
    kill_switch: Option<&KillSwitch>,
) -> ballast_engine::live::PreflightOutcome {
    let labels = CredentialLabels::default();
    run_live_preflight(&PreflightInput {
        live_requested,
        venue: LiveVenue::Kraken,
        labels: &labels,
        secret_source: source,
        scope_probe: probe,
        soak_review_path: soak_path,
        kill_switch,
    })
}

#[test]
fn enforce_scaffold_mode_still_refuses_live_and_defaults_stay_safe() {
    assert_eq!(
        enforce_scaffold_mode(TradingMode::Live),
        Err(ConfigError::LiveModeDisabled)
    );
    assert_eq!(enforce_scaffold_mode(TradingMode::Paper), Ok(()));
    assert_eq!(TradingMode::scaffold_default(), TradingMode::Paper);
    assert!(KillSwitch::engaged_by_default().is_engaged());

    let report = run_scaffold();
    assert_eq!(report.mode, TradingMode::Paper);
    assert!(report.kill_switch_engaged);
    assert!(!DaemonConfig::default().live);
    assert!(DaemonConfig::default()
        .soak_review_path
        .ends_with("config/soak-review.yaml"));
}

#[test]
fn credential_labels_keep_reviewed_defaults_and_derive_pair_refs() {
    let defaults = CredentialLabels::default();
    assert_eq!(defaults.service, "ballast");
    assert_eq!(defaults.kraken_account, "kraken-trade-only");
    assert_eq!(defaults.coinbase_account, "coinbase-advanced-trade-only");
    assert_eq!(defaults.account_for(LiveVenue::Kraken), "kraken-trade-only");

    let kraken = defaults.venue_refs(LiveVenue::Kraken);
    assert_eq!(kraken.api_key.service, "ballast");
    assert_eq!(kraken.api_key.account, "kraken-trade-only-key");
    assert_eq!(kraken.api_key.env_var, "BALLAST_KRAKEN_API_KEY");
    assert_eq!(kraken.api_secret.account, "kraken-trade-only-secret");
    assert_eq!(kraken.api_secret.env_var, "BALLAST_KRAKEN_API_SECRET");

    let coinbase = defaults.venue_refs(LiveVenue::CoinbaseAdvanced);
    assert_eq!(coinbase.api_key.account, "coinbase-advanced-trade-only-key");
    assert_eq!(
        coinbase.api_secret.account,
        "coinbase-advanced-trade-only-secret"
    );
    assert_eq!(coinbase.api_key.env_var, "BALLAST_COINBASE_API_KEY");
    assert_eq!(coinbase.api_secret.env_var, "BALLAST_COINBASE_API_SECRET");

    let overridden = CredentialLabels::from_lookup(|name| match name {
        "BALLAST_KEYCHAIN_SERVICE" => Some("svc-test".to_owned()),
        "BALLAST_KRAKEN_KEYCHAIN_ACCOUNT" => Some("kraken-test".to_owned()),
        "BALLAST_COINBASE_KEYCHAIN_ACCOUNT" => Some("  ".to_owned()),
        _ => None,
    });
    assert_eq!(overridden.service, "svc-test");
    assert_eq!(overridden.kraken_account, "kraken-test");
    assert_eq!(overridden.coinbase_account, "coinbase-advanced-trade-only");
    assert_eq!(
        overridden.venue_refs(LiveVenue::Kraken).api_key.account,
        "kraken-test-key"
    );

    assert_eq!(LiveVenue::parse("kraken").unwrap(), LiveVenue::Kraken);
    assert_eq!(
        LiveVenue::parse("coinbase-advanced").unwrap(),
        LiveVenue::CoinbaseAdvanced
    );
    assert!(LiveVenue::parse("binance").is_err());
}

#[test]
fn secret_loader_loads_pair_and_redacts_debug_and_report_output() {
    let labels = CredentialLabels::default();
    let source = StubSecretSource::valid();
    let creds = load_venue_credentials(LiveVenue::Kraken, &labels, &source).unwrap();
    assert_eq!(creds.api_key().expose(), KEY_PLACEHOLDER);
    assert_eq!(creds.api_secret().expose(), SECRET_PLACEHOLDER);
    assert_eq!(format!("{:?}", creds.api_key()), "SecretString([REDACTED])");
    let creds_debug = format!("{creds:?}");
    assert!(creds_debug.contains("[REDACTED]"));
    assert!(!creds_debug.contains(KEY_PLACEHOLDER));
    assert!(!creds_debug.contains(SECRET_PLACEHOLDER));

    let dir = tempdir().unwrap();
    let soak = write_soak(dir.path(), "soak.yaml", PASSING_SOAK_YAML);
    let ks = KillSwitch::engaged_by_default();
    let outcome = run_passing_preflight(&soak, &ks);
    assert!(outcome.is_live_ready());
    assert!(!format!("{outcome:?}").contains(SECRET_PLACEHOLDER));
    assert!(!outcome.report().render().contains(KEY_PLACEHOLDER));
    assert!(!outcome.report().render().contains(SECRET_PLACEHOLDER));
    let auth = outcome.authorize().unwrap();
    let auth_debug = format!("{auth:?}");
    assert!(auth_debug.contains("[REDACTED]"));
    assert!(!auth_debug.contains(KEY_PLACEHOLDER));
    assert!(!auth_debug.contains(SECRET_PLACEHOLDER));
    assert_eq!(auth.venue(), LiveVenue::Kraken);
}

#[test]
fn secret_loader_fails_closed_on_missing_empty_and_unreadable_secrets() {
    let labels = CredentialLabels::default();

    let missing_key = StubSecretSource {
        api_key: Err(SecretReadError::Missing),
        api_secret: Ok(SECRET_PLACEHOLDER),
    };
    assert_eq!(
        load_venue_credentials(LiveVenue::Kraken, &labels, &missing_key).unwrap_err(),
        SecretLoadError::Missing {
            venue: LiveVenue::Kraken,
            field: CredentialField::ApiKey
        }
    );

    let missing_secret = StubSecretSource {
        api_key: Ok(KEY_PLACEHOLDER),
        api_secret: Err(SecretReadError::Missing),
    };
    let err = load_venue_credentials(LiveVenue::Kraken, &labels, &missing_secret).unwrap_err();
    assert_eq!(
        err,
        SecretLoadError::Missing {
            venue: LiveVenue::Kraken,
            field: CredentialField::ApiSecret
        }
    );
    assert!(!format!("{err} {err:?}").contains(KEY_PLACEHOLDER));

    let empty_secret = StubSecretSource {
        api_key: Ok("   "),
        api_secret: Ok(SECRET_PLACEHOLDER),
    };
    assert_eq!(
        load_venue_credentials(LiveVenue::CoinbaseAdvanced, &labels, &empty_secret).unwrap_err(),
        SecretLoadError::Empty {
            venue: LiveVenue::CoinbaseAdvanced,
            field: CredentialField::ApiKey
        }
    );

    let unreadable_secret = StubSecretSource {
        api_key: Ok(KEY_PLACEHOLDER),
        api_secret: Err(SecretReadError::Unreadable),
    };
    assert_eq!(
        load_venue_credentials(LiveVenue::Kraken, &labels, &unreadable_secret).unwrap_err(),
        SecretLoadError::Unreadable {
            venue: LiveVenue::Kraken,
            field: CredentialField::ApiSecret
        }
    );

    assert_eq!(SecretString::new("").unwrap_err(), SecretReadError::Empty);
    assert_eq!(
        SecretString::new(" \n\t").unwrap_err(),
        SecretReadError::Empty
    );
}

#[test]
fn secret_sources_fail_closed_when_absent() {
    let reference = SecretRef {
        service: "ballast-test-nonexistent-service".to_owned(),
        account: "ballast-test-nonexistent-account".to_owned(),
        env_var: "BALLAST_TEST_ABSENT_SECRET_9F4C2A".to_owned(),
    };
    assert_eq!(
        EnvSecretSource.load(&reference).unwrap_err(),
        SecretReadError::Missing
    );
    assert!(EngineSecretSource.load(&reference).is_err());
}

#[test]
fn recorded_soak_review_missing_invalid_failing_pending_and_passing() {
    let dir = tempdir().unwrap();
    assert_eq!(
        SoakReview::load(&dir.path().join("absent.yaml")).unwrap_err(),
        SoakReviewLoadError::Missing
    );
    let invalid = write_soak(dir.path(), "invalid.yaml", "review_version: [bad");
    assert_eq!(
        SoakReview::load(&invalid).unwrap_err(),
        SoakReviewLoadError::Invalid
    );
    let wrong_version = write_soak(dir.path(), "v2.yaml", "review_version: 2\ndecision: pass\ngates:\n  net_pnl_positive: true\n  green_active_days: true\n  non_red_days: true\n  worst_day: true\n  profit_factor: true\n  fee_drag: true\n  uptime: true\n  zero_panics: true\n");
    assert_eq!(
        SoakReview::load(&wrong_version).unwrap_err(),
        SoakReviewLoadError::Invalid
    );

    let pending =
        SoakReview::parse_yaml(&PASSING_SOAK_YAML.replace("decision: pass", "decision: pending"))
            .unwrap();
    assert!(!pending.is_passing());

    let failed_decision =
        SoakReview::parse_yaml(&PASSING_SOAK_YAML.replace("decision: pass", "decision: fail"))
            .unwrap();
    assert!(!failed_decision.is_passing());

    let failed_gate = SoakReview::parse_yaml(
        &PASSING_SOAK_YAML.replace("net_pnl_positive: true", "net_pnl_positive: false"),
    )
    .unwrap();
    assert!(!failed_gate.is_passing());

    let passing = SoakReview::parse_yaml(PASSING_SOAK_YAML).unwrap();
    assert!(passing.is_passing());

    let template =
        SoakReview::parse_yaml(include_str!("../../config/soak-review.example.yaml")).unwrap();
    assert!(
        !template.is_passing(),
        "the checked-in template must never be a recorded pass"
    );
}

#[test]
fn preflight_requires_explicit_live_flag() {
    let dir = tempdir().unwrap();
    let soak = write_soak(dir.path(), "soak.yaml", PASSING_SOAK_YAML);
    let ks = KillSwitch::engaged_by_default();
    let source = StubSecretSource::valid();
    let probe = StubScopeProbe::trade_only();

    let outcome = run_preflight_with(false, &soak, &source, &probe, Some(&ks));
    assert!(!outcome.is_live_ready());
    let report = outcome.report().clone();
    assert_eq!(
        check_result(&report, PreflightCheck::ExplicitLiveFlag).failures,
        vec![PreflightFailure::LiveFlagMissing]
    );
    assert!(report.failure_codes().contains(&"live_flag_missing"));
    assert!(outcome.authorize().is_err());
    assert!(!report.render().contains("PASSED"));

    let outcome = run_preflight_with(true, &soak, &source, &probe, Some(&ks));
    assert!(outcome.is_live_ready());
    assert!(outcome.authorize().is_ok());
}

#[test]
fn preflight_refuses_missing_unreadable_invalid_and_failing_soak_records() {
    let dir = tempdir().unwrap();
    let ks = KillSwitch::engaged_by_default();
    let source = StubSecretSource::valid();
    let probe = StubScopeProbe::trade_only();

    let missing_path = dir.path().join("missing-soak.yaml");
    let outcome = run_preflight_with(true, &missing_path, &source, &probe, Some(&ks));
    assert!(!outcome.is_live_ready());
    assert_eq!(
        check_result(outcome.report(), PreflightCheck::SoakReviewPassed).failures,
        vec![PreflightFailure::SoakReviewMissing {
            path: missing_path.display().to_string()
        }]
    );
    assert!(outcome.authorize().is_err());

    let unreadable_path = dir.path().join("directory-soak");
    std::fs::create_dir(&unreadable_path).unwrap();
    let outcome = run_preflight_with(true, &unreadable_path, &source, &probe, Some(&ks));
    assert_eq!(
        check_result(outcome.report(), PreflightCheck::SoakReviewPassed).failures,
        vec![PreflightFailure::SoakReviewUnreadable]
    );

    let invalid_path = write_soak(dir.path(), "invalid.yaml", "decision: [");
    let outcome = run_preflight_with(true, &invalid_path, &source, &probe, Some(&ks));
    assert_eq!(
        check_result(outcome.report(), PreflightCheck::SoakReviewPassed).failures,
        vec![PreflightFailure::SoakReviewInvalid]
    );

    let failed_path = write_soak(
        dir.path(),
        "failed.yaml",
        &PASSING_SOAK_YAML.replace("decision: pass", "decision: fail"),
    );
    let outcome = run_preflight_with(true, &failed_path, &source, &probe, Some(&ks));
    assert_eq!(
        check_result(outcome.report(), PreflightCheck::SoakReviewPassed).failures,
        vec![PreflightFailure::SoakReviewFailed]
    );
    assert!(outcome
        .report()
        .failure_codes()
        .contains(&"soak_review_failed"));

    let pending_path = write_soak(
        dir.path(),
        "pending.yaml",
        &PASSING_SOAK_YAML.replace("decision: pass", "decision: pending"),
    );
    let outcome = run_preflight_with(true, &pending_path, &source, &probe, Some(&ks));
    assert_eq!(
        check_result(outcome.report(), PreflightCheck::SoakReviewPassed).failures,
        vec![PreflightFailure::SoakReviewFailed]
    );

    let gate_failed_path = write_soak(
        dir.path(),
        "gate-failed.yaml",
        &PASSING_SOAK_YAML.replace("uptime: true", "uptime: false"),
    );
    let outcome = run_preflight_with(true, &gate_failed_path, &source, &probe, Some(&ks));
    assert_eq!(
        check_result(outcome.report(), PreflightCheck::SoakReviewPassed).failures,
        vec![PreflightFailure::SoakReviewFailed]
    );
}

#[test]
fn preflight_refuses_missing_empty_and_unreadable_credentials() {
    let dir = tempdir().unwrap();
    let soak = write_soak(dir.path(), "soak.yaml", PASSING_SOAK_YAML);
    let ks = KillSwitch::engaged_by_default();
    let probe = StubScopeProbe::trade_only();

    let cases = [
        (
            StubSecretSource {
                api_key: Err(SecretReadError::Missing),
                api_secret: Ok(SECRET_PLACEHOLDER),
            },
            PreflightFailure::CredentialsMissing {
                venue: LiveVenue::Kraken,
                field: CredentialField::ApiKey,
            },
            "secret_missing",
        ),
        (
            StubSecretSource {
                api_key: Ok(KEY_PLACEHOLDER),
                api_secret: Err(SecretReadError::Missing),
            },
            PreflightFailure::CredentialsMissing {
                venue: LiveVenue::Kraken,
                field: CredentialField::ApiSecret,
            },
            "secret_missing",
        ),
        (
            StubSecretSource {
                api_key: Ok(KEY_PLACEHOLDER),
                api_secret: Ok("  "),
            },
            PreflightFailure::CredentialsEmpty {
                venue: LiveVenue::Kraken,
                field: CredentialField::ApiSecret,
            },
            "secret_empty",
        ),
        (
            StubSecretSource {
                api_key: Ok(KEY_PLACEHOLDER),
                api_secret: Err(SecretReadError::Unreadable),
            },
            PreflightFailure::CredentialsUnreadable {
                venue: LiveVenue::Kraken,
                field: CredentialField::ApiSecret,
            },
            "secret_unreadable",
        ),
    ];

    for (source, expected_failure, expected_code) in cases {
        let outcome = run_preflight_with(true, &soak, &source, &probe, Some(&ks));
        assert!(!outcome.is_live_ready());
        assert_eq!(
            check_result(outcome.report(), PreflightCheck::CredentialsLoaded).failures,
            vec![expected_failure]
        );
        assert!(outcome.report().failure_codes().contains(&expected_code));
        let rendered = outcome.report().render();
        assert!(!rendered.contains(KEY_PLACEHOLDER));
        assert!(!rendered.contains(SECRET_PLACEHOLDER));
        assert!(outcome.authorize().is_err());
    }
}

#[test]
fn preflight_refuses_unqueryable_and_permissioned_keys() {
    let dir = tempdir().unwrap();
    let soak = write_soak(dir.path(), "soak.yaml", PASSING_SOAK_YAML);
    let ks = KillSwitch::engaged_by_default();
    let source = StubSecretSource::valid();

    let outcome = run_preflight_with(true, &soak, &source, &UnqueryableScopeProbe, Some(&ks));
    assert_eq!(
        check_result(outcome.report(), PreflightCheck::TradeOnlyScope).failures,
        vec![PreflightFailure::ScopeUnqueryable]
    );
    assert!(outcome
        .report()
        .failure_codes()
        .contains(&"scope_unqueryable"));
    assert!(outcome.authorize().is_err());

    let withdraw_probe = StubScopeProbe(Ok(KeyScope {
        can_trade: true,
        can_withdraw: true,
        can_transfer: false,
    }));
    let outcome = run_preflight_with(true, &soak, &source, &withdraw_probe, Some(&ks));
    assert_eq!(
        check_result(outcome.report(), PreflightCheck::TradeOnlyScope).failures,
        vec![PreflightFailure::ScopeWithdrawalEnabled]
    );
    assert!(outcome
        .report()
        .failure_codes()
        .contains(&"withdrawal_scope_enabled"));

    let transfer_probe = StubScopeProbe(Ok(KeyScope {
        can_trade: true,
        can_withdraw: false,
        can_transfer: true,
    }));
    let outcome = run_preflight_with(true, &soak, &source, &transfer_probe, Some(&ks));
    assert_eq!(
        check_result(outcome.report(), PreflightCheck::TradeOnlyScope).failures,
        vec![PreflightFailure::ScopeTransferEnabled]
    );
    assert!(outcome
        .report()
        .failure_codes()
        .contains(&"transfer_scope_enabled"));

    let both_probe = StubScopeProbe(Ok(KeyScope {
        can_trade: true,
        can_withdraw: true,
        can_transfer: true,
    }));
    let outcome = run_preflight_with(true, &soak, &source, &both_probe, Some(&ks));
    let failures = &check_result(outcome.report(), PreflightCheck::TradeOnlyScope).failures;
    assert!(failures.contains(&PreflightFailure::ScopeWithdrawalEnabled));
    assert!(failures.contains(&PreflightFailure::ScopeTransferEnabled));

    let no_trade_probe = StubScopeProbe(Ok(KeyScope {
        can_trade: false,
        can_withdraw: false,
        can_transfer: false,
    }));
    let outcome = run_preflight_with(true, &soak, &source, &no_trade_probe, Some(&ks));
    assert_eq!(
        check_result(outcome.report(), PreflightCheck::TradeOnlyScope).failures,
        vec![PreflightFailure::KeyTradeDisabled]
    );
}

#[test]
fn preflight_refuses_non_engaged_or_unreadable_kill_switch_at_startup() {
    let dir = tempdir().unwrap();
    let soak = write_soak(dir.path(), "soak.yaml", PASSING_SOAK_YAML);
    let source = StubSecretSource::valid();
    let probe = StubScopeProbe::trade_only();

    let cleared = KillSwitch::clear("operator cleared earlier").unwrap();
    let outcome = run_preflight_with(true, &soak, &source, &probe, Some(&cleared));
    assert_eq!(
        check_result(outcome.report(), PreflightCheck::KillSwitchEngagedAtStartup).failures,
        vec![PreflightFailure::KillSwitchNotEngagedAtStartup]
    );
    assert!(outcome
        .report()
        .failure_codes()
        .contains(&"kill_switch_not_engaged_at_startup"));
    assert!(outcome.authorize().is_err());

    let outcome = run_preflight_with(true, &soak, &source, &probe, None);
    assert_eq!(
        check_result(outcome.report(), PreflightCheck::KillSwitchEngagedAtStartup).failures,
        vec![PreflightFailure::KillSwitchStateUnreadable]
    );

    let missing_db = dir.path().join("fresh.sqlite");
    assert!(startup_kill_switch(&missing_db).unwrap().is_engaged());

    let cleared_db = dir.path().join("cleared.sqlite");
    cli_clear(&cleared_db, "paper soak").unwrap();
    let recovered = startup_kill_switch(&cleared_db).unwrap();
    assert!(!recovered.is_engaged());

    let outcome = run_preflight_with(true, &soak, &source, &probe, Some(&recovered));
    assert!(!outcome.is_live_ready());
    assert!(outcome
        .report()
        .failure_codes()
        .contains(&"kill_switch_not_engaged_at_startup"));

    let bad_db = dir.path().join("bad.sqlite");
    std::fs::write(&bad_db, b"not a sqlite database").unwrap();
    assert!(startup_kill_switch(&bad_db).is_none());
}

#[test]
fn passing_preflight_keeps_kill_switch_engaged_and_live_submit_needs_clear_reason() {
    let dir = tempdir().unwrap();
    let soak = write_soak(dir.path(), "soak.yaml", PASSING_SOAK_YAML);
    let ks = KillSwitch::engaged_by_default();
    let outcome = run_passing_preflight(&soak, &ks);
    assert!(outcome.is_live_ready());
    let auth = outcome.authorize().unwrap();

    // Preflight never clears the switch; submit stays refused.
    assert!(ks.is_engaged());
    assert_eq!(
        auth.guard_submit(&ks),
        Err(LiveSubmitReject::KillSwitchEngaged)
    );
    assert_eq!(KillSwitch::clear("   "), Err(KillSwitchError::EmptyReason));
    assert_eq!(KillSwitch::clear(""), Err(KillSwitchError::EmptyReason));

    let cleared = KillSwitch::clear("operator clear after preflight").unwrap();
    assert_eq!(auth.guard_submit(&cleared), Ok(()));

    // The CLI clear path requires a non-empty trimmed reason and records the
    // audited kill-switch event before the guard allows a live submit.
    let db = dir.path().join("audited-clear.sqlite");
    assert!(cli_clear(&db, "   ").is_err());
    cli_clear(&db, "operator clear after preflight").unwrap();
    let recovered = startup_kill_switch(&db).unwrap();
    assert!(!recovered.is_engaged());
    assert_eq!(auth.guard_submit(&recovered), Ok(()));
    let conn = rusqlite::Connection::open(&db).unwrap();
    let (engaged, reason): (i32, String) = conn
        .query_row(
            "SELECT engaged, reason FROM kill_switch_events ORDER BY rowid DESC LIMIT 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(engaged, 0);
    assert_eq!(reason, "operator clear after preflight");

    // Even with a passing preflight and cleared switch, scaffold mode still
    // refuses live routing in this build.
    assert_eq!(
        enforce_scaffold_mode(TradingMode::Live),
        Err(ConfigError::LiveModeDisabled)
    );
    assert!(live_routing_disabled_message().contains("live mode is disabled"));
}

#[test]
fn over_cap_order_still_fails_assess() {
    let limits = RiskLimits::scaffold_defaults();
    assert_eq!(
        assess(
            &limits,
            ExposureSnapshot {
                order_notional_gbp_pence: limits.max_position_notional_gbp_pence + 1,
                open_gross_exposure_gbp_pence: 0,
                day_drawdown_bps: 0,
            }
        ),
        Err(RiskReject::PositionTooLarge)
    );
    assert_eq!(
        assess(
            &limits,
            ExposureSnapshot {
                order_notional_gbp_pence: 100,
                open_gross_exposure_gbp_pence: limits.max_gross_exposure_gbp_pence,
                day_drawdown_bps: 0,
            }
        ),
        Err(RiskReject::ExposureTooLarge)
    );
    assert_eq!(
        assess(
            &limits,
            ExposureSnapshot {
                order_notional_gbp_pence: 100,
                open_gross_exposure_gbp_pence: 0,
                day_drawdown_bps: limits.max_daily_drawdown_bps,
            }
        ),
        Err(RiskReject::DailyDrawdown)
    );
    assert_eq!(
        assess(
            &limits,
            ExposureSnapshot {
                order_notional_gbp_pence: 10_000,
                open_gross_exposure_gbp_pence: 20_000,
                day_drawdown_bps: 50,
            }
        ),
        Ok(())
    );
}

#[derive(Clone)]
struct SharedLogBuffer(Arc<Mutex<Vec<u8>>>);

impl Default for SharedLogBuffer {
    fn default() -> Self {
        Self(Arc::new(Mutex::new(Vec::new())))
    }
}

struct SharedLogWriter(Arc<Mutex<Vec<u8>>>);

impl io::Write for SharedLogWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for SharedLogBuffer {
    type Writer = SharedLogWriter;

    fn make_writer(&'a self) -> Self::Writer {
        SharedLogWriter(Arc::clone(&self.0))
    }
}

fn global_log_buffer() -> SharedLogBuffer {
    static BUFFER: std::sync::OnceLock<SharedLogBuffer> = std::sync::OnceLock::new();
    BUFFER
        .get_or_init(|| {
            let buffer = SharedLogBuffer::default();
            let subscriber = tracing_subscriber::fmt()
                .json()
                .with_ansi(false)
                .with_max_level(tracing::Level::INFO)
                .with_writer(buffer.clone())
                .finish();
            let _ = tracing::subscriber::set_global_default(subscriber);
            buffer
        })
        .clone()
}

#[test]
fn secrets_never_reach_logs_audit_events_error_messages_or_sqlite() {
    let first_marker = "unit-marker-one";
    let second_marker = "unit-marker-two";
    let source = StubSecretSource {
        api_key: Ok(first_marker),
        api_secret: Ok(second_marker),
    };
    let dir = tempdir().unwrap();
    let soak = write_soak(dir.path(), "soak.yaml", PASSING_SOAK_YAML);
    let ks = KillSwitch::engaged_by_default();
    let labels = CredentialLabels::default();
    let probe = StubScopeProbe::trade_only();

    let buffer = global_log_buffer();
    buffer.0.lock().unwrap().clear();
    let outcome = run_live_preflight(&PreflightInput {
        live_requested: true,
        venue: LiveVenue::Kraken,
        labels: &labels,
        secret_source: &source,
        scope_probe: &probe,
        soak_review_path: &soak,
        kill_switch: Some(&ks),
    });
    let logs = String::from_utf8_lossy(&buffer.0.lock().unwrap()).to_string();
    assert!(
        !logs.is_empty(),
        "preflight should emit structured log lines"
    );
    assert!(logs.contains("live preflight check passed"));
    assert!(!logs.contains(first_marker));
    assert!(!logs.contains(second_marker));

    let report = outcome.report().clone();
    let auth = outcome.authorize().unwrap();
    let rendered = format!("{report} {:?} {auth:?} {:?}", report, auth);
    assert!(!rendered.contains(first_marker));
    assert!(!rendered.contains(second_marker));

    // A failing load after the key was read must not leak the key in errors.
    let partial_failure = StubSecretSource {
        api_key: Ok(first_marker),
        api_secret: Err(SecretReadError::Unreadable),
    };
    let err = load_venue_credentials(LiveVenue::Kraken, &labels, &partial_failure).unwrap_err();
    assert!(!format!("{err} {err:?}").contains(first_marker));
    assert!(!format!("{err} {err:?}").contains(second_marker));

    // Audit events and SQLite rows never carry credentials.
    let db = dir.path().join("secrets.sqlite");
    let ledger = PaperLedger::open(&db).unwrap();
    let mut audit = MemoryAuditLog::new();
    ledger
        .record_kill_switch(&ks, "preflight_test", &mut audit)
        .unwrap();
    let audit_json = serde_json::to_string(audit.events()).unwrap();
    assert!(!audit_json.contains(first_marker));
    assert!(!audit_json.contains(second_marker));
    drop(ledger);
    for entry in std::fs::read_dir(dir.path()).unwrap() {
        let path = entry.unwrap().path();
        if path.is_file() {
            let bytes = std::fs::read(&path).unwrap();
            let text = String::from_utf8_lossy(&bytes);
            assert!(
                !text.contains(first_marker),
                "sentinel leaked into {}",
                path.display()
            );
            assert!(
                !text.contains(second_marker),
                "sentinel leaked into {}",
                path.display()
            );
        }
    }
}

async fn read_http_request(sock: &mut TcpStream) -> Vec<u8> {
    let mut data = Vec::new();
    loop {
        let mut chunk = [0u8; 1024];
        let n = tokio::time::timeout(std::time::Duration::from_millis(500), sock.read(&mut chunk))
            .await
            .ok()
            .and_then(Result::ok)
            .unwrap_or(0);
        if n == 0 {
            break;
        }
        data.extend_from_slice(&chunk[..n]);
        let text = String::from_utf8_lossy(&data).to_string();
        if let Some(header_end) = text.find("\r\n\r\n") {
            let content_len = text[..header_end]
                .lines()
                .find_map(|line| {
                    line.to_ascii_lowercase()
                        .strip_prefix("content-length:")
                        .and_then(|value| value.trim().parse::<usize>().ok())
                })
                .unwrap_or(0);
            if data.len() >= header_end + 4 + content_len {
                break;
            }
        }
    }
    data
}

#[tokio::test]
async fn broker_secrets_are_not_passed_to_the_agent_endpoint() {
    let first_marker = "unit-marker-three";
    let second_marker = "unit-marker-four";
    let dir = tempdir().unwrap();
    let soak = write_soak(dir.path(), "soak.yaml", PASSING_SOAK_YAML);
    let ks = KillSwitch::engaged_by_default();
    let labels = CredentialLabels::default();
    let source = StubSecretSource {
        api_key: Ok(first_marker),
        api_secret: Ok(second_marker),
    };
    let probe = StubScopeProbe::trade_only();
    let outcome = run_live_preflight(&PreflightInput {
        live_requested: true,
        venue: LiveVenue::Kraken,
        labels: &labels,
        secret_source: &source,
        scope_probe: &probe,
        soak_review_path: &soak,
        kill_switch: Some(&ks),
    });
    let auth = outcome.authorize().unwrap();
    assert_eq!(auth.credentials().api_secret().expose(), second_marker);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let captured = Arc::new(Mutex::new(Vec::<u8>::new()));
    let captured_srv = Arc::clone(&captured);
    let server = tokio::spawn(async move {
        if let Ok((mut sock, _)) = listener.accept().await {
            let request = read_http_request(&mut sock).await;
            *captured_srv.lock().unwrap() = request;
            let content = serde_json::to_string(&MetaFilterResponseV1 {
                feature_schema_version: 1,
                action: MetaFilterAction::Approve,
                size_multiplier: "1".to_owned(),
                confidence: "0.5".to_owned(),
                rationale: "placeholder response".to_owned(),
            })
            .unwrap();
            let body = serde_json::json!({
                "choices": [{"message": {"content": content}}]
            })
            .to_string();
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = sock.write_all(resp.as_bytes()).await;
        }
    });

    let agent_cfg = AgentConfig {
        mode: AgentMode::MetaFilter,
        base_url: format!("http://{addr}/v1"),
        model: "test-model".to_owned(),
        api_key_env: String::new(),
        spool_dir: "agent/spool".to_owned(),
        feature_schema_version: 1,
        timeout_ms: 1000,
        ..AgentConfig::default()
    };
    let cfg_json = serde_json::to_string(&agent_cfg).unwrap();
    assert!(!cfg_json.contains(first_marker));
    assert!(!cfg_json.contains(second_marker));

    let snapshot = FeatureSnapshotV1 {
        feature_schema_version: 1,
        symbol: "BTC/GBP".to_owned(),
        regime: Regime::Trend,
        strategy_id: "strategy_a_trend_breakout".to_owned(),
        candle_close_utc: "2026-12-15T00:00:00Z".to_owned(),
        spread_bps: "5".to_owned(),
        expected_move_bps: 150,
        round_trip_cost_bps: 50,
        day_pnl_bps: 0,
        open_positions: 0,
        indicators: BTreeMap::new(),
    };
    let snapshot_json = serde_json::to_string(&snapshot).unwrap();
    assert!(!snapshot_json.contains(first_marker));
    assert!(!snapshot_json.contains(second_marker));

    let client = OpenAiMetaFilterClient::new(agent_cfg).unwrap();
    let response = client.evaluate(&snapshot).await.unwrap();
    assert_eq!(response.action, MetaFilterAction::Approve);
    server.await.unwrap();

    let request_text = String::from_utf8_lossy(&captured.lock().unwrap()).to_string();
    assert!(request_text.contains("BTC/GBP"));
    assert!(!request_text.contains(first_marker));
    assert!(!request_text.contains(second_marker));
}

#[test]
fn broker_trait_has_no_withdraw_transfer_or_key_export_method() {
    struct DummyBroker;

    impl Broker for DummyBroker {
        fn name(&self) -> &'static str {
            "dummy"
        }

        fn submit(&self, _order: &OrderRequest) -> Result<OrderAck, BrokerError> {
            Err(BrokerError::NotImplemented)
        }

        fn cancel(&self, _broker_order_id: &str) -> Result<CancelAck, BrokerError> {
            Err(BrokerError::NotImplemented)
        }

        fn open_orders(&self) -> Result<Vec<OpenOrder>, BrokerError> {
            Ok(Vec::new())
        }
    }

    let broker = DummyBroker;
    assert_eq!(broker.name(), "dummy");
    assert_eq!(
        broker
            .submit(&OrderRequest::market(
                "ord-1",
                "BTC/USD",
                ballast_engine::Side::Buy,
                "0.001"
            ))
            .unwrap_err(),
        BrokerError::NotImplemented
    );
    assert_eq!(
        broker.cancel("ord-1").unwrap_err(),
        BrokerError::NotImplemented
    );
    assert!(broker.open_orders().unwrap().is_empty());

    let source = include_str!("../src/broker.rs");
    let start = source.find("pub trait Broker {").expect("Broker trait");
    let rest = &source[start..];
    let end = rest.find("\n}").expect("trait end");
    let block = &rest[..end];
    let methods: Vec<&str> = block
        .lines()
        .filter_map(|line| {
            line.trim()
                .strip_prefix("fn ")
                .map(|method| method.split(['(', '<']).next().unwrap_or("").trim())
        })
        .collect();
    assert_eq!(methods, vec!["name", "submit", "cancel", "open_orders"]);
    let lower = block.to_ascii_lowercase();
    for forbidden in [
        "withdraw",
        "transfer",
        "key_export",
        "export_key",
        "exportkey",
    ] {
        assert!(
            !lower.contains(forbidden),
            "Broker trait must not expose {forbidden}"
        );
    }
}

#[test]
fn config_env_example_and_ops_templates_stay_labels_only_and_paper() {
    let env = include_str!("../../config/.env.example");
    assert!(env.contains("BALLAST_MODE=paper"));
    assert!(env.contains("BALLAST_KEYCHAIN_SERVICE=ballast"));
    assert!(env.contains("BALLAST_KRAKEN_KEYCHAIN_ACCOUNT=kraken-trade-only"));
    assert!(env.contains("BALLAST_COINBASE_KEYCHAIN_ACCOUNT=coinbase-advanced-trade-only"));
    for line in env.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let (key, value) = trimmed.split_once('=').expect("KEY=VALUE line");
        assert!(
            !key.contains("SECRET") && !key.contains("API_KEY"),
            "config/.env.example must not define secret env vars: {key}"
        );
        assert!(!value.contains(KEY_PLACEHOLDER));
        assert!(!value.contains(SECRET_PLACEHOLDER));
    }

    let plist = include_str!("../../ops/launchd/dev.ballast.engine.plist");
    assert!(plist.contains("<key>BALLAST_MODE</key>"));
    assert!(plist.contains("<string>paper</string>"));
    let plist_lower = plist.to_ascii_lowercase();
    for forbidden in [
        "kraken",
        "coinbase",
        "api_key",
        "api_secret",
        "--live",
        "keychain",
    ] {
        assert!(
            !plist_lower.contains(forbidden),
            "launchd plist must stay paper and secret-free: {forbidden}"
        );
    }

    let service = include_str!("../../ops/systemd/ballast-engine.service");
    assert!(service.contains("Environment=BALLAST_MODE=paper"));
    let service_lower = service.to_ascii_lowercase();
    for forbidden in [
        "kraken",
        "coinbase",
        "api_key",
        "api_secret",
        "--live",
        "keychain",
    ] {
        assert!(
            !service_lower.contains(forbidden),
            "systemd unit must stay paper and secret-free: {forbidden}"
        );
    }
}

#[test]
fn cli_preflight_reports_not_live_ready_in_paper_state() {
    let bin = env!("CARGO_BIN_EXE_ballast-engine");
    let dir = tempdir().unwrap();
    let missing_soak = dir.path().join("missing-soak.yaml");
    let db = dir.path().join("absent.sqlite");

    let output = Command::new(bin)
        .args([
            "preflight",
            "--live",
            "--venue",
            "kraken",
            "--soak-review",
            missing_soak.to_str().unwrap(),
            "--db",
            db.to_str().unwrap(),
        ])
        .env("BALLAST_MODE", "paper")
        .env("BALLAST_KEYCHAIN_SERVICE", "ballast-test-nonexistent")
        .env(
            "BALLAST_KRAKEN_KEYCHAIN_ACCOUNT",
            "kraken-trade-only-test-nonexistent",
        )
        .env(
            "BALLAST_COINBASE_KEYCHAIN_ACCOUNT",
            "coinbase-advanced-trade-only-test-nonexistent",
        )
        .env_remove("BALLAST_KRAKEN_API_KEY")
        .env_remove("BALLAST_KRAKEN_API_SECRET")
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stdout.contains("preflight venue=kraken live_requested=true: NOT LIVE READY"));
    assert!(stdout.contains("[PASS] explicit_live_flag"));
    assert!(stdout.contains("[FAIL] soak_review_passed:"));
    assert!(stdout.contains("soak_review_missing"));
    assert!(stdout.contains("[FAIL] credentials_loaded:"));
    assert!(stdout.contains("secret_missing"));
    assert!(stdout.contains("[FAIL] trade_only_scope:"));
    assert!(stdout.contains("scope_unqueryable"));
    assert!(stdout.contains("[PASS] kill_switch_engaged_at_startup"));
    assert!(!db.exists(), "preflight must not create the ledger");
    assert!(stderr.is_empty());

    let output = Command::new(bin)
        .args([
            "preflight",
            "--soak-review",
            missing_soak.to_str().unwrap(),
            "--db",
            db.to_str().unwrap(),
        ])
        .env("BALLAST_MODE", "paper")
        .env("BALLAST_KEYCHAIN_SERVICE", "ballast-test-nonexistent")
        .env(
            "BALLAST_KRAKEN_KEYCHAIN_ACCOUNT",
            "kraken-trade-only-test-nonexistent",
        )
        .env_remove("BALLAST_KRAKEN_API_KEY")
        .env_remove("BALLAST_KRAKEN_API_SECRET")
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("live_requested=false: NOT LIVE READY"));
    assert!(stdout.contains("[FAIL] explicit_live_flag:"));
    assert!(stdout.contains("live_flag_missing"));
}

#[test]
fn cli_preflight_never_prints_env_secret_values() {
    let bin = env!("CARGO_BIN_EXE_ballast-engine");
    let dir = tempdir().unwrap();
    let missing_soak = dir.path().join("missing-soak.yaml");
    let db = dir.path().join("absent.sqlite");
    let first_marker = "unit-marker-five";
    let second_marker = "unit-marker-six";

    let output = Command::new(bin)
        .args([
            "preflight",
            "--live",
            "--venue",
            "kraken",
            "--soak-review",
            missing_soak.to_str().unwrap(),
            "--db",
            db.to_str().unwrap(),
        ])
        .env("BALLAST_MODE", "paper")
        .env("BALLAST_KEYCHAIN_SERVICE", "ballast-test-nonexistent")
        .env("BALLAST_KRAKEN_API_KEY", first_marker)
        .env("BALLAST_KRAKEN_API_SECRET", second_marker)
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stdout.contains("[PASS] credentials_loaded"));
    assert!(stdout.contains("soak_review_missing"));
    assert!(stdout.contains("scope_unqueryable"));
    for text in [&stdout, &stderr] {
        assert!(!text.contains(first_marker));
        assert!(!text.contains(second_marker));
    }
}

#[test]
fn cli_run_live_refuses_without_starting_the_daemon() {
    let bin = env!("CARGO_BIN_EXE_ballast-engine");
    let dir = tempdir().unwrap();
    let missing_soak = dir.path().join("missing-soak.yaml");
    let db = dir.path().join("live.sqlite");

    let output = Command::new(bin)
        .args([
            "run",
            "--live",
            "--venue",
            "kraken",
            "--soak-review",
            missing_soak.to_str().unwrap(),
            "--db",
            db.to_str().unwrap(),
            "--risk-config",
            "../config/risk.example.yaml",
            "--fees-config",
            "../config/fees.example.yaml",
            "--agent-config",
            "../config/agent.example.yaml",
        ])
        .env("BALLAST_MODE", "paper")
        .env("BALLAST_KEYCHAIN_SERVICE", "ballast-test-nonexistent")
        .env(
            "BALLAST_KRAKEN_KEYCHAIN_ACCOUNT",
            "kraken-trade-only-test-nonexistent",
        )
        .env_remove("BALLAST_KRAKEN_API_KEY")
        .env_remove("BALLAST_KRAKEN_API_SECRET")
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("live mode refused:"));
    assert!(stderr.contains("soak_review_missing"));
    assert!(stderr.contains("secret_missing"));
    assert!(stderr.contains("scope_unqueryable"));
    assert!(
        !db.exists(),
        "refused live startup must not open the ledger"
    );

    // Even with a recorded soak pass and credentials present, the unqueryable
    // key scope keeps live startup refused.
    let soak = write_soak(dir.path(), "soak.yaml", PASSING_SOAK_YAML);
    let first_marker = "unit-marker-seven";
    let second_marker = "unit-marker-eight";
    let output = Command::new(bin)
        .args([
            "run",
            "--live",
            "--venue",
            "kraken",
            "--soak-review",
            soak.to_str().unwrap(),
            "--db",
            db.to_str().unwrap(),
            "--risk-config",
            "../config/risk.example.yaml",
            "--fees-config",
            "../config/fees.example.yaml",
            "--agent-config",
            "../config/agent.example.yaml",
        ])
        .env("BALLAST_MODE", "paper")
        .env("BALLAST_KEYCHAIN_SERVICE", "ballast-test-nonexistent")
        .env("BALLAST_KRAKEN_API_KEY", first_marker)
        .env("BALLAST_KRAKEN_API_SECRET", second_marker)
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("scope_unqueryable"));
    assert!(!stderr.contains("soak_review_missing"));
    assert!(!stderr.contains("secret_missing"));
    assert!(!stderr.contains(first_marker));
    assert!(!stderr.contains(second_marker));
    assert!(
        !db.exists(),
        "refused live startup must not open the ledger"
    );
}

#[tokio::test]
async fn daemon_live_flag_refuses_before_health_or_ledger_startup() {
    let dir = tempdir().unwrap();
    let db = dir.path().join("live-daemon.sqlite");
    let missing_soak = dir.path().join("missing-soak.yaml");
    let cfg = DaemonConfig {
        db_path: db.clone(),
        risk_config_path: PathBuf::from("../config/risk.example.yaml"),
        fees_config_path: PathBuf::from("../config/fees.example.yaml"),
        agent_config_path: PathBuf::from("../config/agent.example.yaml"),
        venue: "kraken".to_owned(),
        live: true,
        soak_review_path: missing_soak,
        health_bind: "127.0.0.1:0".parse().unwrap(),
        ..DaemonConfig::default()
    };
    let (_tx, rx) = watch::channel(false);
    let err = run_daemon_until_shutdown(cfg, rx).await.unwrap_err();
    assert!(err.contains("live mode refused:"));
    assert!(err.contains("soak_review_missing"));
    assert!(!db.exists());

    // A passing soak record still leaves the unqueryable scope refusal in place.
    let dir = tempdir().unwrap();
    let db = dir.path().join("live-daemon2.sqlite");
    let soak = write_soak(dir.path(), "soak.yaml", PASSING_SOAK_YAML);
    let cfg = DaemonConfig {
        db_path: db.clone(),
        risk_config_path: PathBuf::from("../config/risk.example.yaml"),
        fees_config_path: PathBuf::from("../config/fees.example.yaml"),
        agent_config_path: PathBuf::from("../config/agent.example.yaml"),
        venue: "kraken".to_owned(),
        live: true,
        soak_review_path: soak,
        health_bind: "127.0.0.1:0".parse().unwrap(),
        ..DaemonConfig::default()
    };
    let (_tx, rx) = watch::channel(false);
    let err = run_daemon_until_shutdown(cfg, rx).await.unwrap_err();
    assert!(err.contains("scope_unqueryable"));
    assert!(!db.exists());
}

#[test]
fn engine_preflight_defaults_to_fail_closed_in_repo_state() {
    let dir = tempdir().unwrap();
    let db = dir.path().join("absent.sqlite");
    let ks = startup_kill_switch(&db).unwrap();
    let soak = Path::new("../config/soak-review.yaml");
    assert!(
        !soak.exists(),
        "no recorded soak review is checked into this repo state"
    );
    let outcome = engine_preflight(true, LiveVenue::Kraken, soak, Some(&ks));
    assert!(!outcome.is_live_ready());
    let report = outcome.report();
    assert!(report.failure_codes().contains(&"soak_review_missing"));
    assert!(report.failure_codes().contains(&"scope_unqueryable"));
    assert!(outcome.authorize().is_err());
}
