use ballast_engine::config::{
    load_agent_config_yaml, load_allowlist_yaml, load_fees_yaml, load_risk_limits_yaml, AgentMode,
    ConfigError,
};
use ballast_engine::risk::{DailyControlsConfig, ProfitLockMode, RiskManager};
use ballast_engine::{
    assess, Allowlist, ExposureSnapshot, KillSwitch, MemoryAuditLog, RiskLimits, RiskReject,
};
use chrono::NaiveDate;
use std::path::Path;
use tempfile::tempdir;

#[test]
fn fail_closed_yaml_loaders_accept_reviewed_examples_and_reject_loosening() {
    let (limits, allowlist_path) =
        load_risk_limits_yaml(Path::new("../config/risk.example.yaml")).unwrap();
    assert_eq!(limits, RiskLimits::scaffold_defaults());
    assert_eq!(allowlist_path, "config/allowlist.example.yaml");

    let allowlist = load_allowlist_yaml(Path::new("../config/allowlist.example.yaml")).unwrap();
    assert!(allowlist.contains("BTC/GBP"));

    let fees = load_fees_yaml(Path::new("../config/fees.example.yaml")).unwrap();
    assert!(fees.contains_key("kraken"));

    let agent = load_agent_config_yaml(Path::new("../config/agent.example.yaml")).unwrap();
    assert_eq!(agent.mode, AgentMode::Off);
    assert_eq!(agent.feature_schema_version, 1);

    assert!(matches!(
        load_risk_limits_yaml(Path::new("/nonexistent/risk.yaml")),
        Err(ConfigError::InvalidFile(_))
    ));

    let dir = tempdir().unwrap();
    let loose = dir.path().join("loose.yaml");
    std::fs::write(
        &loose,
        "mode: paper\nmax_position_notional_gbp: \"600.00\"\nmax_gross_exposure_gbp: \"1000.00\"\nmax_daily_drawdown_bps: 200\nkill_switch_engaged_on_start: true\nallowlist_path: config/allowlist.example.yaml\n",
    )
    .unwrap();
    assert!(matches!(
        load_risk_limits_yaml(&loose),
        Err(ConfigError::LoosenedLimits(_))
    ));
}

#[test]
fn loosen_ceiling_regression_guard() {
    let defaults = RiskLimits::scaffold_defaults();
    assert_eq!(defaults.max_position_notional_gbp_pence, 50_000);
    assert_eq!(defaults.max_gross_exposure_gbp_pence, 100_000);
    assert_eq!(defaults.max_daily_drawdown_bps, 200);
    assert!(KillSwitch::engaged_by_default().is_engaged());
    assert!(!Allowlist::example_liquid_crypto().contains("DOGE/USD"));

    // Exact cap allowed, 200 bps drawdown is breach.
    assert_eq!(
        assess(
            &defaults,
            ExposureSnapshot {
                order_notional_gbp_pence: 50_000,
                open_gross_exposure_gbp_pence: 50_000,
                day_drawdown_bps: 199,
            }
        ),
        Ok(())
    );
    assert_eq!(
        assess(
            &defaults,
            ExposureSnapshot {
                order_notional_gbp_pence: 100,
                open_gross_exposure_gbp_pence: 0,
                day_drawdown_bps: 200,
            }
        ),
        Err(RiskReject::DailyDrawdown)
    );
}

#[test]
fn daily_loss_halt_utc_rollover_profit_lock_cost_gate_and_breakers() {
    let d1 = NaiveDate::from_ymd_opt(2026, 12, 12).unwrap();
    let d2 = NaiveDate::from_ymd_opt(2026, 12, 13).unwrap();
    let mut rm = RiskManager::new(
        RiskLimits::scaffold_defaults(),
        DailyControlsConfig::default(),
        d1,
    );
    let mut audit = MemoryAuditLog::new();
    let snap = ExposureSnapshot {
        order_notional_gbp_pence: 10_000,
        open_gross_exposure_gbp_pence: 0,
        day_drawdown_bps: 0,
    };

    // Cost gate: 100 bps move vs 60 bps round-trip * 2.5 = 150 bps -> rejected.
    assert!(rm
        .check_cost_gate(100, 60, "sig-1", &mut audit, "2026-12-12T10:00:00Z")
        .is_err());
    assert!(rm
        .check_cost_gate(160, 60, "sig-2", &mut audit, "2026-12-12T10:00:00Z")
        .is_ok());

    // -200 bps daily loss halt -> blocks new entries, resets on UTC rollover.
    rm.update_day_pnl_bps(-200, &mut audit, "2026-12-12T11:00:00Z");
    assert!(rm.daily_loss_halted);
    assert!(rm.check_new_entry(snap, 100).is_err());
    rm.on_utc_date(d2);
    assert!(!rm.daily_loss_halted);
    assert!(rm.check_new_entry(snap, 101).is_ok());

    // Profit-lock Mode 1 (+75 bps).
    rm.update_day_pnl_bps(75, &mut audit, "2026-12-13T12:00:00Z");
    assert!(rm.profit_locked);
    assert!(rm.check_new_entry(snap, 102).is_err());

    // Profit-lock Mode 2 (40% giveback from 100 bps peak -> <= 60 bps).
    let mut rm2 = RiskManager::new(
        RiskLimits::scaffold_defaults(),
        DailyControlsConfig {
            profit_lock: ProfitLockMode::PeakGiveback {
                min_peak_bps: 50,
                giveback_pct: 40,
            },
            ..DailyControlsConfig::default()
        },
        d2,
    );
    rm2.update_day_pnl_bps(100, &mut audit, "2026-12-13T12:00:00Z");
    assert!(!rm2.profit_locked);
    rm2.update_day_pnl_bps(60, &mut audit, "2026-12-13T12:05:00Z");
    assert!(rm2.profit_locked);

    // Stale feed & error streak halts (record_success resets streak).
    rm2.set_feed_stale(120, &mut audit, "2026-12-13T12:10:00Z");
    assert!(rm2.stale_feed_halted);
    let mut ks = ballast_engine::KillSwitch::clear("test").unwrap();
    for _ in 0..4 {
        rm2.record_error(&mut ks, &mut audit, "2026-12-13T12:11:00Z");
    }
    assert!(!rm2.manual_or_error_halted);
    assert!(!ks.is_engaged());
    rm2.record_success();
    assert_eq!(rm2.error_streak, 0);
    for _ in 0..5 {
        rm2.record_error(&mut ks, &mut audit, "2026-12-13T12:12:00Z");
    }
    assert!(rm2.manual_or_error_halted);
    assert!(ks.is_engaged());

    // Intraday drawdown guard engages KillSwitch.
    let mut rm3 = RiskManager::new(
        RiskLimits::scaffold_defaults(),
        DailyControlsConfig::default(),
        d2,
    );
    let mut ks = KillSwitch::clear("active").unwrap();
    rm3.update_equity(
        rust_decimal::Decimal::new(1000, 0),
        rust_decimal::Decimal::new(1000, 0),
        &mut ks,
        &mut audit,
        "2026-12-13T12:00:00Z",
    );
    rm3.update_equity(
        rust_decimal::Decimal::new(979, 0),
        rust_decimal::Decimal::new(1000, 0),
        &mut ks,
        &mut audit,
        "2026-12-13T12:05:00Z",
    );
    assert!(rm3.daily_loss_halted);
    assert!(ks.is_engaged());
}

#[test]
fn order_rate_caps_and_risk_state_restart_survival() {
    use ballast_engine::ledger::PaperLedger;
    use rust_decimal::Decimal;
    use tempfile::tempdir;

    let d1 = NaiveDate::from_ymd_opt(2026, 12, 13).unwrap();
    let controls = DailyControlsConfig {
        max_orders_per_minute: 2,
        max_orders_per_day: 3,
        ..DailyControlsConfig::default()
    };
    let mut rm = RiskManager::new(RiskLimits::scaffold_defaults(), controls, d1);
    let snap = ExposureSnapshot {
        open_gross_exposure_gbp_pence: 0,
        order_notional_gbp_pence: 10_000,
        day_drawdown_bps: 0,
    };
    assert!(rm.check_new_entry(snap, 100).is_ok());
    assert!(rm.check_new_entry(snap, 100).is_ok());
    // 3rd order in same minute rejected.
    assert!(rm.check_new_entry(snap, 100).is_err());
    // Next minute allows 3rd order of the day, then 4th hits daily cap.
    assert!(rm.check_new_entry(snap, 101).is_ok());
    assert!(rm.check_new_entry(snap, 102).is_err());

    // Restart survival of daily_loss_halted, profit_locked, manual_or_error_halted.
    let dir = tempdir().unwrap();
    let db = dir.path().join("risk_state.sqlite");
    {
        let ledger = PaperLedger::open(&db).unwrap();
        let mut audit = MemoryAuditLog::new();
        let mut ks = ballast_engine::KillSwitch::clear("test").unwrap();
        let mut rm_save = RiskManager::new(RiskLimits::scaffold_defaults(), controls, d1);
        rm_save.update_day_pnl_bps(-250, &mut audit, "2026-12-13T12:00:00Z");
        rm_save.update_day_pnl_bps(80, &mut audit, "2026-12-13T12:01:00Z");
        for _ in 0..5 {
            rm_save.record_error(&mut ks, &mut audit, "2026-12-13T12:02:00Z");
        }
        assert!(rm_save.daily_loss_halted);
        assert!(rm_save.profit_locked);
        assert!(rm_save.manual_or_error_halted);
        ledger
            .ensure_account("strategy_a", Decimal::new(1000, 0))
            .unwrap();
        ledger.save_risk_state("strategy_a", &rm_save).unwrap();
    }
    {
        let ledger = PaperLedger::open(&db).unwrap();
        let mut rm_load = RiskManager::new(RiskLimits::scaffold_defaults(), controls, d1);
        ledger.load_risk_state("strategy_a", &mut rm_load).unwrap();
        assert!(rm_load.daily_loss_halted);
        assert!(rm_load.profit_locked);
        assert!(rm_load.manual_or_error_halted);
    }
}
