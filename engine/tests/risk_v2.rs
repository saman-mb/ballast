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
    rm.on_utc_date(d2, rust_decimal::Decimal::new(1000, 0));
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
        &mut ks,
        &mut audit,
        "2026-12-13T12:00:00Z",
    );
    rm3.update_equity(
        rust_decimal::Decimal::new(979, 0),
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
        rm_save.update_equity(
            Decimal::new(1050, 0),
            &mut ks,
            &mut audit,
            "2026-12-13T11:59:00Z",
        );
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
        // The day-open equity baseline survives the restart.
        assert_eq!(rm_load.day_open_equity_gbp, Decimal::new(1050, 0));
    }
}

#[test]
fn utc_rollover_baselines_day_pnl_on_day_open_equity() {
    use rust_decimal::Decimal;

    let d1 = NaiveDate::from_ymd_opt(2026, 12, 12).unwrap();
    let d2 = NaiveDate::from_ymd_opt(2026, 12, 13).unwrap();
    let mut rm = RiskManager::new(
        RiskLimits::scaffold_defaults(),
        DailyControlsConfig::default(),
        d1,
    );
    let mut audit = MemoryAuditLog::new();
    let mut ks = KillSwitch::clear("active").unwrap();

    // The new day opens at the £1,100 rollover mark, not the original £1,000.
    rm.on_utc_date(d2, Decimal::new(1100, 0));
    assert_eq!(rm.day_open_equity_gbp, Decimal::new(1100, 0));
    // The day's peak starts at that open, not at zero.
    assert_eq!(rm.day_peak_equity_gbp, Decimal::new(1100, 0));

    // £1,050 at a £1,100 open is a -454 bps day, not a gain versus the old stake.
    rm.update_equity(
        Decimal::new(1050, 0),
        &mut ks,
        &mut audit,
        "2026-12-13T09:00:00Z",
    );
    assert!(rm.daily_loss_halted);
    assert!(ks.is_engaged());
    // Versus the original £1,000 stake this would read +5,000 bps and trip the
    // +75 bps profit lock; measured from the open it is a plain loss.
    assert!(!rm.profit_locked);
    assert_eq!(rm.max_intraday_drawdown_bps, 454);
}

#[test]
fn fresh_account_day_opens_at_first_equity_mark() {
    use rust_decimal::Decimal;

    let d1 = NaiveDate::from_ymd_opt(2026, 12, 12).unwrap();
    let mut rm = RiskManager::new(
        RiskLimits::scaffold_defaults(),
        DailyControlsConfig::default(),
        d1,
    );
    let mut audit = MemoryAuditLog::new();
    let mut ks = KillSwitch::clear("active").unwrap();

    // A fresh account: the first equity mark becomes the day open.
    rm.update_equity(
        Decimal::new(1100, 0),
        &mut ks,
        &mut audit,
        "2026-12-12T09:00:00Z",
    );
    assert_eq!(rm.day_open_equity_gbp, Decimal::new(1100, 0));
    assert_eq!(rm.day_peak_equity_gbp, Decimal::new(1100, 0));

    // A drop to £1,080 is -181 bps from the open: no halt, no profit lock.
    rm.update_equity(
        Decimal::new(1080, 0),
        &mut ks,
        &mut audit,
        "2026-12-12T09:05:00Z",
    );
    assert!(!rm.daily_loss_halted);
    assert!(!rm.profit_locked);
    assert!(!ks.is_engaged());

    // +75 bps from a £1,000 open trips the fixed profit lock.
    let mut rm2 = RiskManager::new(
        RiskLimits::scaffold_defaults(),
        DailyControlsConfig::default(),
        d1,
    );
    rm2.update_equity(
        Decimal::new(1000, 0),
        &mut ks,
        &mut audit,
        "2026-12-12T10:00:00Z",
    );
    rm2.update_equity(
        Decimal::new(100_750, 2), // 1,007.50 = +75 bps from a 1,000 open
        &mut ks,
        &mut audit,
        "2026-12-12T10:05:00Z",
    );
    assert!(rm2.profit_locked);
}

#[test]
fn shared_order_budget_enforces_combined_rate_cap_across_accounts() {
    use ballast_engine::risk::SharedOrderBudget;
    use rust_decimal::Decimal;
    use std::sync::Arc;

    let d1 = NaiveDate::from_ymd_opt(2026, 12, 13).unwrap();
    let d2 = NaiveDate::from_ymd_opt(2026, 12, 14).unwrap();
    let controls = DailyControlsConfig {
        max_orders_per_minute: 3,
        max_orders_per_day: 4,
        ..DailyControlsConfig::default()
    };
    let budget = Arc::new(SharedOrderBudget::new());
    let mut rm_a = RiskManager::new(RiskLimits::scaffold_defaults(), controls, d1);
    let mut rm_b = RiskManager::new(RiskLimits::scaffold_defaults(), controls, d1);
    rm_a.attach_shared_order_budget(Arc::clone(&budget));
    rm_b.attach_shared_order_budget(Arc::clone(&budget));
    let snap = ExposureSnapshot {
        open_gross_exposure_gbp_pence: 0,
        order_notional_gbp_pence: 10_000,
        day_drawdown_bps: 0,
    };

    // Three entries across the two accounts fill the shared per-minute cap.
    assert!(rm_a.check_new_entry(snap, 100).is_ok());
    assert!(rm_b.check_new_entry(snap, 100).is_ok());
    assert!(rm_a.check_new_entry(snap, 100).is_ok());
    assert!(rm_b.check_new_entry(snap, 100).is_err());

    // Next minute allows the fourth combined order, then the shared day cap holds.
    assert!(rm_a.check_new_entry(snap, 101).is_ok());
    assert!(rm_b.check_new_entry(snap, 101).is_err());
    assert_eq!(rm_a.effective_orders_today(), 4);
    assert_eq!(rm_b.effective_orders_today(), 4);

    // UTC rollover resets the shared daily counter once.
    rm_a.on_utc_date(d2, Decimal::new(1000, 0));
    rm_b.on_utc_date(d2, Decimal::new(1000, 0));
    assert_eq!(rm_a.effective_orders_today(), 0);
    assert!(rm_b.check_new_entry(snap, 200).is_ok());
}

/// The reviewed fee file must carry published retail spot tiers, not a
/// cheaper-book placeholder: Kraken Pro starter pays 40 bps maker / 80 bps
/// taker, Coinbase Advanced UK entry tier pays 25 / 50, and Binance standard
/// spot stays 10 / 10 with no BNB discount.
#[test]
fn fee_schedule_examples_match_published_retail_tiers() {
    use ballast_engine::paper_broker::VenueFeeSchedule;
    use rust_decimal::Decimal;

    let fees = load_fees_yaml(Path::new("../config/fees.example.yaml")).unwrap();
    let kraken = fees.get("kraken").expect("kraken tier is reviewed config");
    assert_eq!(kraken.maker_bps, Decimal::new(40, 0));
    assert_eq!(kraken.taker_bps, Decimal::new(80, 0));

    let coinbase = fees
        .get("coinbase_advanced")
        .expect("coinbase advanced tier is reviewed config");
    assert_eq!(coinbase.maker_bps, Decimal::new(25, 0));
    assert_eq!(coinbase.taker_bps, Decimal::new(50, 0));

    let binance = fees
        .get("binance")
        .expect("binance tier is reviewed config");
    assert_eq!(binance.maker_bps, Decimal::new(10, 0));
    assert_eq!(binance.taker_bps, Decimal::new(10, 0));

    // Paper mirrors the primary venue (Kraken) so soak accounting and the
    // backtest harness price the same book.
    assert_eq!(fees.get("paper"), Some(kraken));
    let _ = VenueFeeSchedule::default();
}

/// The cost gate must price a marketable round trip: taker on both legs plus
/// the venue slippage allowance and an adverse-selection buffer. Maker-only
/// accounting describes a book no retail account gets.
#[test]
fn round_trip_cost_includes_taker_slippage_and_adverse_selection() {
    use ballast_engine::paper_broker::{VenueFeeSchedule, ADVERSE_SELECTION_BPS_PER_LEG};
    use rust_decimal::Decimal;

    let schedule = VenueFeeSchedule {
        maker_bps: Decimal::new(25, 0),
        taker_bps: Decimal::new(40, 0),
        default_slippage_bps: Decimal::new(5, 0),
    };
    // 2 * (40 taker + 5 slippage + 5 adverse selection) = 100 bps.
    assert_eq!(ADVERSE_SELECTION_BPS_PER_LEG, 5);
    assert_eq!(schedule.round_trip_cost_bps(), 100);
    // Strictly worse than the old maker * 2 = 50 bps placeholder.
    assert!(schedule.round_trip_cost_bps() > 50);
    // A zero-slippage fixture still pays taker + adverse selection on both legs.
    let zero_slip = VenueFeeSchedule {
        maker_bps: Decimal::ZERO,
        taker_bps: Decimal::ZERO,
        default_slippage_bps: Decimal::ZERO,
    };
    assert_eq!(zero_slip.round_trip_cost_bps(), 10);
}

#[test]
fn agent_cost_table_defaults_to_explicit_local_zero_and_rejects_unknown_label() {
    use rust_decimal::Decimal;

    let agent = load_agent_config_yaml(Path::new("../config/agent.example.yaml")).unwrap();
    assert_eq!(agent.api_cost_label, "local");
    assert_eq!(agent.api_cost_price_gbp().unwrap(), Decimal::ZERO);

    let dir = tempdir().unwrap();
    let paid = dir.path().join("paid.yaml");
    std::fs::write(
        &paid,
        "mode: meta_filter\nbase_url: \"http://127.0.0.1:1/v1\"\nmodel: \"m\"\napi_key_env: \"\"\nspool_dir: \"agent/spool\"\nfeature_schema_version: 1\ntimeout_ms: 500\napi_cost_label: hosted_example\napi_cost_table:\n  local: \"0\"\n  hosted_example: \"0.00002\"\n",
    )
    .unwrap();
    let paid_cfg = load_agent_config_yaml(&paid).unwrap();
    assert_eq!(paid_cfg.api_cost_price_gbp().unwrap(), Decimal::new(2, 5));

    let missing = dir.path().join("missing.yaml");
    std::fs::write(
        &missing,
        "mode: meta_filter\nbase_url: \"http://127.0.0.1:1/v1\"\nmodel: \"m\"\napi_key_env: \"\"\nspool_dir: \"agent/spool\"\nfeature_schema_version: 1\ntimeout_ms: 500\napi_cost_label: unknown\napi_cost_table:\n  local: \"0\"\n",
    )
    .unwrap();
    assert!(matches!(
        load_agent_config_yaml(&missing),
        Err(ConfigError::InvalidFile(_))
    ));

    let negative = dir.path().join("negative.yaml");
    std::fs::write(
        &negative,
        "mode: meta_filter\nbase_url: \"http://127.0.0.1:1/v1\"\nmodel: \"m\"\napi_key_env: \"\"\nspool_dir: \"agent/spool\"\nfeature_schema_version: 1\ntimeout_ms: 500\napi_cost_label: bad\napi_cost_table:\n  bad: \"-0.1\"\n",
    )
    .unwrap();
    assert!(matches!(
        load_agent_config_yaml(&negative),
        Err(ConfigError::InvalidFile(_))
    ));
}
