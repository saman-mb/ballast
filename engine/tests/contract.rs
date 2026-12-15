use std::path::Path;

use ballast_engine::{
    assess, load_from_env_file, run_scaffold, Allowlist, AuditEvent, Broker, BrokerError,
    ConfigError, EngineConfig, ExposureSnapshot, FillEconomics, KillSwitch, KillSwitchError,
    MemoryAuditLog, OrderRequest, PaperBroker, RiskLimits, RiskReject, Side, Signal, SignalReject,
    TradingMode, Venue,
};

fn btc_buy(venue: Venue) -> Signal {
    Signal {
        signal_id: "3f1a6c2e-7b14-4d0a-9c2e-6a1b8d4e0f77".to_owned(),
        symbol: "BTC/USD".to_owned(),
        side: Side::Buy,
        venue,
    }
}

fn btc_sell(venue: Venue, symbol: &str) -> Signal {
    Signal {
        signal_id: "5d2b7e3f-9c41-5e1b-8f3a-7c4d9e6f1a88".to_owned(),
        symbol: symbol.to_owned(),
        side: Side::Sell,
        venue,
    }
}

fn inside_caps() -> ExposureSnapshot {
    ExposureSnapshot {
        order_notional_gbp_pence: 10_000,
        open_gross_exposure_gbp_pence: 20_000,
        day_drawdown_bps: 50,
    }
}

#[test]
fn scaffold_defaults_to_paper_with_the_kill_switch_engaged() {
    let report = run_scaffold();

    assert_eq!(report.mode, TradingMode::Paper);
    assert!(report.kill_switch_engaged);
    assert_eq!(report.broker_name, "paper");
    assert!(report.submission_implemented);
    assert_eq!(TradingMode::scaffold_default(), TradingMode::Paper);
    assert!(TradingMode::Paper.is_paper());
    assert!(!TradingMode::Live.is_paper());
    assert_eq!(EngineConfig::scaffold_default().mode, TradingMode::Paper);
}

#[test]
fn live_mode_is_disabled_in_the_scaffold() {
    assert_eq!(
        ballast_engine::enforce_scaffold_mode(TradingMode::Paper),
        Ok(())
    );
    assert_eq!(
        ballast_engine::enforce_scaffold_mode(TradingMode::Live),
        Err(ConfigError::LiveModeDisabled)
    );
}

#[test]
fn config_loader_does_not_read_the_filesystem() {
    let missing = Path::new("/this/does/not/exist/ballast.env");
    assert_eq!(
        load_from_env_file(missing),
        Err(ConfigError::NotImplemented)
    );
}

#[test]
fn kill_switch_starts_engaged_and_requires_a_reason_to_change() {
    let kill_switch = KillSwitch::engaged_by_default();
    assert!(kill_switch.is_engaged());
    assert!(!kill_switch.reason().trim().is_empty());

    assert_eq!(KillSwitch::clear("  "), Err(KillSwitchError::EmptyReason));
    assert_eq!(KillSwitch::engage(""), Err(KillSwitchError::EmptyReason));

    let cleared = KillSwitch::clear("operator cleared for paper validation").unwrap();
    assert!(!cleared.is_engaged());
    assert_eq!(cleared.reason(), "operator cleared for paper validation");

    let reengaged = KillSwitch::engage("manual halt").unwrap();
    assert!(reengaged.is_engaged());
    assert_eq!(reengaged.reason(), "manual halt");
}

#[test]
fn paper_broker_requires_configured_fx_and_a_nonempty_client_id() {
    let broker = PaperBroker::default();
    let unpriced = OrderRequest::market("ord-usd", "BTC/USD", Side::Buy, "0.001");
    assert!(matches!(
        broker.submit(&unpriced),
        Err(BrokerError::Rejected(_))
    ));
    let order = OrderRequest::market("ord-1", "BTC/GBP", Side::Buy, "0.001");

    assert_eq!(broker.name(), "paper");
    let ack = broker.submit(&order).unwrap();
    assert_eq!(ack.client_order_id, "ord-1");

    let bad = OrderRequest::market("", "BTC/GBP", Side::Buy, "0.001");
    assert!(matches!(broker.submit(&bad), Err(BrokerError::Rejected(_))));
}

#[test]
fn engaged_kill_switch_rejects_an_allowlisted_paper_signal() {
    let allowlist = Allowlist::example_liquid_crypto();
    let kill_switch = KillSwitch::engaged_by_default();
    let signal = btc_buy(Venue::Paper);

    assert_eq!(
        ballast_engine::validate_signal(&signal, &allowlist, &kill_switch),
        Err(SignalReject::KillSwitchEngaged)
    );
}

#[test]
fn engaged_kill_switch_exempts_risk_reducing_exits_but_keeps_venue_and_allowlist() {
    let allowlist = Allowlist::example_liquid_crypto();
    let kill_switch = KillSwitch::engaged_by_default();

    // New entries stay blocked while the switch is engaged.
    assert_eq!(
        ballast_engine::validate_signal(&btc_buy(Venue::Paper), &allowlist, &kill_switch),
        Err(SignalReject::KillSwitchEngaged)
    );

    // Risk-reducing sells pass the engaged switch...
    assert_eq!(
        ballast_engine::validate_exit_signal(&btc_sell(Venue::Paper, "BTC/USD"), &allowlist),
        Ok(())
    );

    // ...but the paper-venue and allowlist checks still apply to exits.
    assert_eq!(
        ballast_engine::validate_exit_signal(&btc_sell(Venue::Kraken, "BTC/USD"), &allowlist),
        Err(SignalReject::VenueNotPaper)
    );
    assert_eq!(
        ballast_engine::validate_exit_signal(&btc_sell(Venue::Paper, "DOGE/USD"), &allowlist),
        Err(SignalReject::SymbolNotAllowlisted)
    );
    assert_eq!(
        ballast_engine::validate_exit_signal(&btc_sell(Venue::Paper, "   "), &allowlist),
        Err(SignalReject::InvalidSymbol)
    );
}

#[test]
fn cleared_kill_switch_rejects_non_paper_venues() {
    let allowlist = Allowlist::example_liquid_crypto();
    let kill_switch = KillSwitch::clear("paper validation").unwrap();

    assert_eq!(
        ballast_engine::validate_signal(&btc_buy(Venue::Kraken), &allowlist, &kill_switch),
        Err(SignalReject::VenueNotPaper)
    );
    assert_eq!(
        ballast_engine::validate_signal(
            &btc_buy(Venue::CoinbaseAdvanced),
            &allowlist,
            &kill_switch
        ),
        Err(SignalReject::VenueNotPaper)
    );
}

#[test]
fn cleared_kill_switch_rejects_symbols_outside_the_allowlist() {
    let allowlist = Allowlist::example_liquid_crypto();
    let kill_switch = KillSwitch::clear("paper validation").unwrap();
    let mut signal = btc_buy(Venue::Paper);
    signal.symbol = "DOGE/USD".to_owned();

    assert_eq!(
        ballast_engine::validate_signal(&signal, &allowlist, &kill_switch),
        Err(SignalReject::SymbolNotAllowlisted)
    );

    signal.symbol = "btc/usd".to_owned();
    assert_eq!(
        ballast_engine::validate_signal(&signal, &allowlist, &kill_switch),
        Err(SignalReject::InvalidSymbol)
    );
}

#[test]
fn cleared_kill_switch_rejects_blank_or_spaced_symbols() {
    let allowlist = Allowlist::example_liquid_crypto();
    let kill_switch = KillSwitch::clear("paper validation").unwrap();

    for symbol in ["", " ", "BTC /USD", "BTC/USD "] {
        let mut signal = btc_buy(Venue::Paper);
        signal.symbol = symbol.to_owned();
        assert_eq!(
            ballast_engine::validate_signal(&signal, &allowlist, &kill_switch),
            Err(SignalReject::InvalidSymbol),
            "{symbol:?}"
        );
    }
}

#[test]
fn cleared_kill_switch_accepts_allowlisted_paper_symbols() {
    let allowlist = Allowlist::example_liquid_crypto();
    let kill_switch = KillSwitch::clear("paper validation").unwrap();

    for symbol in ["BTC/USD", "ETH/USD", "BTC/GBP", "ETH/GBP", "SOL/USD"] {
        let mut signal = btc_buy(Venue::Paper);
        signal.symbol = symbol.to_owned();
        assert_eq!(
            ballast_engine::validate_signal(&signal, &allowlist, &kill_switch),
            Ok(()),
            "{symbol}"
        );
    }

    assert!(!allowlist.contains("DOGE/USD"));
}

#[test]
fn scaffold_risk_caps_match_the_documented_defaults() {
    let limits = RiskLimits::scaffold_defaults();
    assert_eq!(limits.max_position_notional_gbp_pence, 50_000);
    assert_eq!(limits.max_gross_exposure_gbp_pence, 100_000);
    assert_eq!(limits.max_daily_drawdown_bps, 200);
}

#[test]
fn risk_check_allows_an_order_inside_the_caps() {
    assert_eq!(
        assess(&RiskLimits::scaffold_defaults(), inside_caps()),
        Ok(())
    );
}

#[test]
fn risk_check_allows_notional_and_exposure_exactly_at_the_cap() {
    let limits = RiskLimits::scaffold_defaults();
    let at_cap = ExposureSnapshot {
        order_notional_gbp_pence: limits.max_position_notional_gbp_pence,
        open_gross_exposure_gbp_pence: limits.max_gross_exposure_gbp_pence
            - limits.max_position_notional_gbp_pence,
        day_drawdown_bps: limits.max_daily_drawdown_bps - 1,
    };

    assert_eq!(assess(&limits, at_cap), Ok(()));
}

#[test]
fn risk_check_rejects_non_positive_notional_and_invalid_snapshots() {
    let limits = RiskLimits::scaffold_defaults();

    assert_eq!(
        assess(
            &limits,
            ExposureSnapshot {
                order_notional_gbp_pence: 0,
                open_gross_exposure_gbp_pence: 0,
                day_drawdown_bps: 0,
            }
        ),
        Err(RiskReject::NonPositiveNotional)
    );
    assert_eq!(
        assess(
            &limits,
            ExposureSnapshot {
                order_notional_gbp_pence: -1,
                open_gross_exposure_gbp_pence: 0,
                day_drawdown_bps: 0,
            }
        ),
        Err(RiskReject::NonPositiveNotional)
    );
    assert_eq!(
        assess(
            &limits,
            ExposureSnapshot {
                order_notional_gbp_pence: 100,
                open_gross_exposure_gbp_pence: -1,
                day_drawdown_bps: 0,
            }
        ),
        Err(RiskReject::InvalidSnapshot)
    );
    assert_eq!(
        assess(
            &limits,
            ExposureSnapshot {
                order_notional_gbp_pence: 100,
                open_gross_exposure_gbp_pence: 0,
                day_drawdown_bps: -1,
            }
        ),
        Err(RiskReject::InvalidSnapshot)
    );
}

#[test]
fn risk_check_rejects_position_exposure_and_drawdown_breaches() {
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
}

#[test]
fn risk_check_rejects_exposure_addition_overflow() {
    let limits = RiskLimits {
        max_position_notional_gbp_pence: i64::MAX,
        max_gross_exposure_gbp_pence: i64::MAX,
        max_daily_drawdown_bps: 10_000,
    };
    let snapshot = ExposureSnapshot {
        order_notional_gbp_pence: i64::MAX,
        open_gross_exposure_gbp_pence: 1,
        day_drawdown_bps: 0,
    };

    assert_eq!(
        assess(&limits, snapshot),
        Err(RiskReject::ArithmeticOverflow)
    );
}

#[test]
fn memory_audit_log_stores_events_including_gbp_fill_fields() {
    let mut log = MemoryAuditLog::new();
    assert!(log.events().is_empty());

    log.append(AuditEvent::SignalReceived {
        signal_id: "sig-1".to_owned(),
        received_at_utc: "2026-12-12T18:00:00Z".to_owned(),
    });
    log.append(AuditEvent::RiskRejection {
        signal_id: "sig-1".to_owned(),
        rejected_at_utc: "2026-12-12T18:00:01Z".to_owned(),
        code: "kill_switch_engaged".to_owned(),
    });
    log.append(AuditEvent::OrderSubmitted {
        order_id: "ord-1".to_owned(),
        submitted_at_utc: "2026-12-12T18:00:02Z".to_owned(),
    });
    log.append(AuditEvent::Fill {
        fill_id: "fill-1".to_owned(),
        economics: FillEconomics {
            filled_at_utc: "2026-12-12T18:00:03Z".to_owned(),
            base_asset: "BTC".to_owned(),
            quote_asset: "USD".to_owned(),
            quantity: "0.001".to_owned(),
            fee_amount: "0.10".to_owned(),
            fee_asset: "USD".to_owned(),
            gbp_value: "75.00".to_owned(),
            gbp_fx_rate: "0.79".to_owned(),
            gbp_fx_source: Some("paper_fx".to_owned()),
        },
    });
    log.append(AuditEvent::KillSwitch {
        occurred_at_utc: "2026-12-12T18:00:04Z".to_owned(),
        engaged: true,
        reason: "daily drawdown".to_owned(),
    });
    log.append(AuditEvent::StrategyConfigured {
        occurred_at_utc: "2026-12-12T18:00:05Z".to_owned(),
        strategy_id: "strategy_a_trend_breakout".to_owned(),
        parameters: "fast=20 slow=40".to_owned(),
    });

    assert_eq!(log.events().len(), 6);
    match &log.events()[3] {
        AuditEvent::Fill { fill_id, economics } => {
            assert_eq!(fill_id, "fill-1");
            assert_eq!(economics.base_asset, "BTC");
            assert_eq!(economics.quote_asset, "USD");
            assert_eq!(economics.quantity, "0.001");
            assert_eq!(economics.fee_amount, "0.10");
            assert_eq!(economics.fee_asset, "USD");
            assert_eq!(economics.gbp_value, "75.00");
            assert_eq!(economics.gbp_fx_rate, "0.79");
        }
        other => panic!("expected fill, got {other:?}"),
    }
    match &log.events()[5] {
        AuditEvent::StrategyConfigured {
            occurred_at_utc,
            strategy_id,
            parameters,
        } => {
            assert_eq!(occurred_at_utc, "2026-12-12T18:00:05Z");
            assert_eq!(strategy_id, "strategy_a_trend_breakout");
            assert_eq!(parameters, "fast=20 slow=40");
        }
        other => panic!("expected strategy configured, got {other:?}"),
    }
}

#[test]
fn phase1_direct_dependencies_match_allowlist() {
    let cargo_toml = include_str!("../Cargo.toml");
    let approved = [
        "base64",
        "chrono",
        "chrono-tz",
        "clap",
        "crc32fast",
        "futures-util",
        "hmac",
        "neap",
        "p256",
        "reqwest",
        "rusqlite",
        "rust_decimal",
        "serde",
        "serde_json",
        "serde_yaml",
        "sha2",
        "thiserror",
        "tokio",
        "tokio-tungstenite",
        "tracing",
        "tracing-subscriber",
        "uuid",
    ];
    let mut in_deps = false;
    for line in cargo_toml.lines() {
        let trimmed = line.trim();
        if trimmed == "[dependencies]" {
            in_deps = true;
            continue;
        }
        if trimmed.starts_with('[') {
            in_deps = false;
            continue;
        }
        if in_deps && !trimmed.is_empty() && !trimmed.starts_with('#') {
            let crate_name = trimmed.split('=').next().unwrap_or("").trim();
            assert!(
                approved.contains(&crate_name)
                    || trimmed
                        == r#"ballast-protocol = { version = "=0.1.0", path = "../ballast-protocol" }"#,
                "unapproved direct dependency in Cargo.toml: {crate_name}"
            );
        }
    }
}
