#![forbid(unsafe_code)]

use ballast_engine::canary::{evaluate_canary_go_no_go, CanaryInput, CanarySubmitReject};
use ballast_engine::config::load_canary_config_yaml;
use ballast_engine::drift::{
    compute_drift, summarize_drift_samples, DriftError, DriftFill, DriftMonitor, DriftSampleRecord,
    DriftThresholds, FillPair,
};
use ballast_engine::live::{
    CredentialLabels, KeyScope, LiveVenue, PreflightInput, ScopeProbeError, SecretReadError,
    SecretRef, SecretSource, SecretString, TradeOnlyScopeProbe,
};
use ballast_engine::risk::{assess, ExposureSnapshot, RiskLimits, RiskReject};
use ballast_engine::{
    enforce_scaffold_mode, AuditEvent, ConfigError, KillSwitch, MemoryAuditLog, PaperLedger, Side,
    TradingMode,
};
use rusqlite::Connection;
use std::path::{Path, PathBuf};
use std::process::Command;
use tempfile::tempdir;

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

const KEY_PLACEHOLDER: &str = "placeholder-api-key-not-a-real-secret";
const SECRET_PLACEHOLDER: &str = "placeholder-api-secret-not-a-real-secret";

const DECIDED: &str = "2026-12-15T10:00:00Z";
const PAPER_FILLED: &str = "2026-12-15T10:00:05Z";
const LIVE_FILLED_250MS: &str = "2026-12-15T10:00:05.250Z";

#[allow(clippy::too_many_arguments)]
fn drift_fill(
    order_id: &str,
    signal_id: &str,
    symbol: &str,
    side: Side,
    quantity: &str,
    price: &str,
    fee_amount: &str,
    fee_asset: &str,
    filled_at_utc: &str,
) -> DriftFill {
    DriftFill {
        order_id: order_id.to_owned(),
        signal_id: signal_id.to_owned(),
        symbol: symbol.to_owned(),
        side,
        quantity: quantity.to_owned(),
        price: price.to_owned(),
        fee_amount: fee_amount.to_owned(),
        fee_asset: fee_asset.to_owned(),
        filled_at_utc: filled_at_utc.to_owned(),
    }
}

#[allow(clippy::too_many_arguments)]
fn make_pair(
    venue: LiveVenue,
    order_id: &str,
    side: Side,
    decided: &str,
    paper_filled: &str,
    live_filled: &str,
    paper_price: &str,
    live_price: &str,
    paper_fee: &str,
    live_fee: &str,
) -> FillPair {
    let signal_id = format!("sig-{order_id}");
    FillPair {
        venue,
        decided_at_utc: decided.to_owned(),
        paper: drift_fill(
            order_id,
            &signal_id,
            "BTC/GBP",
            side,
            "10",
            paper_price,
            paper_fee,
            "GBP",
            paper_filled,
        ),
        live: drift_fill(
            order_id,
            &signal_id,
            "BTC/GBP",
            side,
            "10",
            live_price,
            live_fee,
            "GBP",
            live_filled,
        ),
    }
}

fn buy_pair(
    order_id: &str,
    paper_price: &str,
    live_price: &str,
    paper_fee: &str,
    live_fee: &str,
) -> FillPair {
    make_pair(
        LiveVenue::Kraken,
        order_id,
        Side::Buy,
        DECIDED,
        PAPER_FILLED,
        LIVE_FILLED_250MS,
        paper_price,
        live_price,
        paper_fee,
        live_fee,
    )
}

fn buy_pair_clean(order_id: &str) -> FillPair {
    buy_pair(order_id, "100", "100", "0.4", "0.4")
}

fn buy_pair_breach(order_id: &str) -> FillPair {
    buy_pair(order_id, "100", "100.15", "0.4", "0.4")
}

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

    fn withdrawal_enabled() -> Self {
        Self(Ok(KeyScope {
            can_trade: true,
            can_withdraw: true,
            can_transfer: false,
        }))
    }

    fn unqueryable() -> Self {
        Self(Err(ScopeProbeError::Unqueryable))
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

fn clean_ledger(venue: LiveVenue, count: usize) -> PaperLedger {
    let ledger = PaperLedger::open_in_memory().unwrap();
    let mut audit = MemoryAuditLog::new();
    let mut ks = KillSwitch::engaged_by_default();
    let mut monitor = DriftMonitor::new(DriftThresholds::reviewed_defaults());
    for i in 0..count {
        let pair = make_pair(
            venue,
            &format!("clean-{i}"),
            Side::Buy,
            DECIDED,
            PAPER_FILLED,
            LIVE_FILLED_250MS,
            "100",
            "100",
            "0.4",
            "0.4",
        );
        let obs = monitor
            .observe(&pair, &ledger, &mut audit, &mut ks)
            .unwrap();
        assert!(!obs.metrics.breached);
    }
    ledger
}

#[test]
fn drift_computation_is_adverse_decimal_text_and_never_floats() {
    let thresholds = DriftThresholds::reviewed_defaults();
    let pair = buy_pair("comp-1", "100.00", "100.15", "0.40", "0.6009");

    let metrics = compute_drift(&pair, &thresholds).unwrap();
    assert_eq!(metrics.utc_date, "2026-12-15");
    assert_eq!(metrics.price_divergence_bps, "15");
    assert_eq!(metrics.fee_divergence_bps, "2");
    assert_eq!(metrics.latency_divergence_ms, 250);
    assert!(metrics.price_breach);
    assert!(!metrics.fee_breach);
    assert!(!metrics.latency_breach);
    assert!(metrics.breached);

    // Exactly at the reviewed threshold is a breach (fail closed, like the
    // drawdown ceiling); just below it is not.
    let below = buy_pair("comp-2", "100.00", "100.1499", "0.40", "0.40");
    let metrics = compute_drift(&below, &thresholds).unwrap();
    assert_eq!(metrics.price_divergence_bps, "14.99");
    assert!(!metrics.price_breach);
    assert!(!metrics.breached);
}

#[test]
fn drift_sell_side_signs_adverse_movement_and_favorable_movement() {
    let thresholds = DriftThresholds::reviewed_defaults();

    let adverse_sell = make_pair(
        LiveVenue::Kraken,
        "sell-1",
        Side::Sell,
        DECIDED,
        PAPER_FILLED,
        PAPER_FILLED,
        "100",
        "99.85",
        "0.4",
        "0.4",
    );
    let metrics = compute_drift(&adverse_sell, &thresholds).unwrap();
    assert_eq!(metrics.price_divergence_bps, "15");
    assert!(metrics.price_breach);

    let favorable_sell = make_pair(
        LiveVenue::Kraken,
        "sell-2",
        Side::Sell,
        DECIDED,
        PAPER_FILLED,
        PAPER_FILLED,
        "100",
        "100.10",
        "0.4",
        "0.4",
    );
    let metrics = compute_drift(&favorable_sell, &thresholds).unwrap();
    assert_eq!(metrics.price_divergence_bps, "-10");
    assert!(!metrics.price_breach);
    assert!(!metrics.breached);
}

#[test]
fn drift_fee_and_latency_thresholds_breach_fail_closed() {
    let thresholds = DriftThresholds::reviewed_defaults();

    // 10 @ 100 = 1000 notional. Paper fee 0.4 = 4 bps, live fee 0.9 = 9 bps.
    let fee_breach = buy_pair("fee-1", "100", "100", "0.4", "0.9");
    let metrics = compute_drift(&fee_breach, &thresholds).unwrap();
    assert_eq!(metrics.fee_divergence_bps, "5");
    assert!(metrics.fee_breach);
    assert!(!metrics.price_breach);
    assert!(metrics.breached);

    // Live fill 1000 ms after decision vs paper 500 ms: 500 ms divergence.
    let latency_breach = make_pair(
        LiveVenue::Kraken,
        "lat-1",
        Side::Buy,
        "2026-12-15T10:00:00Z",
        "2026-12-15T10:00:00.500Z",
        "2026-12-15T10:00:01Z",
        "100",
        "100",
        "0.4",
        "0.4",
    );
    let metrics = compute_drift(&latency_breach, &thresholds).unwrap();
    assert_eq!(metrics.latency_divergence_ms, 500);
    assert!(metrics.latency_breach);
    assert!(metrics.breached);
}

#[test]
fn drift_rejects_identity_mismatch_bad_decimals_fees_and_timestamps() {
    let thresholds = DriftThresholds::reviewed_defaults();

    for field in ["order_id", "signal_id", "symbol", "side", "fee_asset"] {
        let mut pair = buy_pair("bad-id", "100", "100", "0.4", "0.4");
        match field {
            "order_id" => pair.live.order_id = "other".to_owned(),
            "signal_id" => pair.live.signal_id = "other".to_owned(),
            "symbol" => pair.live.symbol = "ETH/GBP".to_owned(),
            "side" => pair.live.side = Side::Sell,
            "fee_asset" => pair.live.fee_asset = "BTC".to_owned(),
            _ => unreachable!(),
        }
        assert!(
            matches!(
                compute_drift(&pair, &thresholds),
                Err(DriftError::IdentityMismatch(_))
            ),
            "{field}"
        );
    }

    let mut bad_decimal = buy_pair("bad-dec", "100", "100", "0.4", "0.4");
    bad_decimal.paper.price = "NaN".to_owned();
    assert!(matches!(
        compute_drift(&bad_decimal, &thresholds),
        Err(DriftError::InvalidDecimal(_))
    ));

    let mut zero_price = buy_pair("zero-px", "100", "100", "0.4", "0.4");
    zero_price.live.price = "0".to_owned();
    assert!(matches!(
        compute_drift(&zero_price, &thresholds),
        Err(DriftError::NonPositive("live_price"))
    ));

    let mut zero_qty = buy_pair("zero-qty", "100", "100", "0.4", "0.4");
    zero_qty.paper.quantity = "0".to_owned();
    assert!(matches!(
        compute_drift(&zero_qty, &thresholds),
        Err(DriftError::NonPositive("paper_quantity"))
    ));

    let mut negative_fee = buy_pair("neg-fee", "100", "100", "-0.4", "0.4");
    negative_fee.paper.fee_amount = "-0.4".to_owned();
    assert_eq!(
        compute_drift(&negative_fee, &thresholds),
        Err(DriftError::NegativeFee)
    );

    let mut bad_timestamp = buy_pair("bad-ts", "100", "100", "0.4", "0.4");
    bad_timestamp.live.filled_at_utc = "yesterday".to_owned();
    assert!(matches!(
        compute_drift(&bad_timestamp, &thresholds),
        Err(DriftError::InvalidTimestamp(_))
    ));

    let mut early_live = buy_pair("early-live", "100", "100", "0.4", "0.4");
    early_live.live.filled_at_utc = "2026-12-15T09:59:59Z".to_owned();
    assert!(matches!(
        compute_drift(&early_live, &thresholds),
        Err(DriftError::InvalidTimestamp(_))
    ));
}

#[test]
fn sustained_window_trips_only_after_consecutive_threshold_breaches() {
    let ledger = PaperLedger::open_in_memory().unwrap();
    let mut audit = MemoryAuditLog::new();
    let mut ks = KillSwitch::clear("test start").unwrap();
    let mut monitor = DriftMonitor::new(DriftThresholds::reviewed_defaults());

    let below = buy_pair("win-0", "100", "100.1499", "0.4", "0.4");
    let obs = monitor
        .observe(&below, &ledger, &mut audit, &mut ks)
        .unwrap();
    assert!(!obs.metrics.breached);
    assert_eq!(obs.breach_streak, 0);
    assert!(!obs.tripped_now);

    // A breach followed by a clean pair resets the streak.
    let obs = monitor
        .observe(&buy_pair_breach("win-1"), &ledger, &mut audit, &mut ks)
        .unwrap();
    assert_eq!(obs.breach_streak, 1);
    assert!(!obs.tripped_now);
    let obs = monitor
        .observe(&buy_pair_clean("win-2"), &ledger, &mut audit, &mut ks)
        .unwrap();
    assert_eq!(obs.breach_streak, 0);
    assert!(!monitor.is_tripped());
    assert!(!ks.is_engaged());

    // Three consecutive breaching pairs trip the monitor.
    for (i, expect_trip) in [(3, false), (4, false), (5, true)] {
        let obs = monitor
            .observe(
                &buy_pair_breach(&format!("win-{i}")),
                &ledger,
                &mut audit,
                &mut ks,
            )
            .unwrap();
        assert_eq!(obs.tripped_now, expect_trip);
        assert_eq!(obs.breach_streak, i - 2);
    }
    assert!(monitor.is_tripped());
    assert!(ks.is_engaged());
    assert!(ks.reason().contains("drift"));
}

#[test]
fn drift_trip_persists_decimal_text_sample_audit_event_and_kill_switch_row() {
    let dir = tempdir().unwrap();
    let db = dir.path().join("drift.sqlite");
    let ledger = PaperLedger::open(&db).unwrap();
    let mut audit = MemoryAuditLog::new();
    let mut ks = KillSwitch::clear("operator test").unwrap();
    let mut monitor = DriftMonitor::new(DriftThresholds::reviewed_defaults());

    for i in 0..3 {
        let obs = monitor
            .observe(
                &buy_pair_breach(&format!("trip-{i}")),
                &ledger,
                &mut audit,
                &mut ks,
            )
            .unwrap();
        if i < 2 {
            assert!(!obs.tripped_now);
            assert!(!ks.is_engaged());
        } else {
            assert!(obs.tripped_now);
            assert!(obs.tripped);
        }
    }

    assert!(ks.is_engaged());
    assert!(matches!(
        audit.events().last(),
        Some(AuditEvent::KillSwitch { engaged: true, reason, .. }) if reason.contains("drift")
    ));

    let recovered = ledger.recover().unwrap();
    assert!(recovered.kill_switch.is_engaged());
    assert!(recovered.kill_switch.reason().contains("drift"));

    let conn = Connection::open(&db).unwrap();
    let (actor, engaged, reason): (String, i32, String) = conn
        .query_row(
            "SELECT actor, engaged, reason FROM kill_switch_events ORDER BY rowid DESC LIMIT 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(actor, "drift_monitor");
    assert_eq!(engaged, 1);
    assert!(reason.contains("drift"));

    let (paper_type, paper_price, divergence_type, divergence): (String, String, String, String) =
        conn.query_row(
            "SELECT typeof(paper_price), paper_price, typeof(price_divergence_bps), price_divergence_bps
             FROM drift_samples ORDER BY rowid ASC LIMIT 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .unwrap();
    assert_eq!(paper_type, "text");
    assert_eq!(paper_price, "100");
    assert_eq!(divergence_type, "text");
    assert_eq!(divergence, "15");

    let rows = ledger
        .load_drift_samples("kraken", Some("2026-12-15"))
        .unwrap();
    assert_eq!(rows.len(), 3);
    assert!(rows[2].breached);
    assert_eq!(rows[0].price_divergence_bps, "15");

    // Once tripped, further breaching pairs do not duplicate the kill-switch event.
    let obs = monitor
        .observe(&buy_pair_breach("trip-3"), &ledger, &mut audit, &mut ks)
        .unwrap();
    assert!(!obs.tripped_now);
    assert!(obs.tripped);
    let trips: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM kill_switch_events WHERE actor = 'drift_monitor'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(trips, 1);
}

#[test]
fn drift_samples_persist_decimal_text_and_summarize_by_venue_and_utc_date() {
    let ledger = PaperLedger::open_in_memory().unwrap();
    let mut audit = MemoryAuditLog::new();
    let mut ks = KillSwitch::engaged_by_default();
    let mut monitor = DriftMonitor::new(DriftThresholds::reviewed_defaults());

    // 2026-12-15: pair one is zero divergence; pair two is +10 bps price,
    // +4 bps fee, +100 ms latency.
    let p1 = make_pair(
        LiveVenue::Kraken,
        "sum-1",
        Side::Buy,
        DECIDED,
        PAPER_FILLED,
        PAPER_FILLED,
        "100",
        "100",
        "0.4",
        "0.4",
    );
    let p2 = make_pair(
        LiveVenue::Kraken,
        "sum-2",
        Side::Buy,
        DECIDED,
        PAPER_FILLED,
        "2026-12-15T10:00:05.100Z",
        "100",
        "100.10",
        "0.4",
        "0.8008",
    );
    // 2026-12-16: fee divergence exactly at the 5 bps threshold.
    let p3 = make_pair(
        LiveVenue::Kraken,
        "sum-3",
        Side::Buy,
        "2026-12-16T09:00:00Z",
        "2026-12-16T09:00:01Z",
        "2026-12-16T09:00:01Z",
        "100",
        "100",
        "0.4",
        "0.9",
    );
    for pair in [&p1, &p2, &p3] {
        monitor.observe(pair, &ledger, &mut audit, &mut ks).unwrap();
    }

    let day1 = ledger
        .load_drift_samples("kraken", Some("2026-12-15"))
        .unwrap();
    assert_eq!(day1.len(), 2);
    let summary1 = summarize_drift_samples(LiveVenue::Kraken, Some("2026-12-15"), &day1).unwrap();
    assert_eq!(summary1.venue, "kraken");
    assert_eq!(summary1.utc_date.as_deref(), Some("2026-12-15"));
    assert_eq!(summary1.pair_count, 2);
    assert_eq!(summary1.breach_count, 0);
    assert_eq!(summary1.avg_price_divergence_bps, "5");
    assert_eq!(summary1.avg_fee_divergence_bps, "2");
    assert_eq!(summary1.avg_latency_divergence_ms, 50);
    assert_eq!(summary1.max_price_divergence_bps, "10");
    assert_eq!(summary1.max_fee_divergence_bps, "4");
    assert_eq!(summary1.max_latency_divergence_ms, 100);

    let day2 = ledger
        .load_drift_samples("kraken", Some("2026-12-16"))
        .unwrap();
    assert_eq!(day2.len(), 1);
    let summary2 = summarize_drift_samples(LiveVenue::Kraken, Some("2026-12-16"), &day2).unwrap();
    assert_eq!(summary2.pair_count, 1);
    assert_eq!(summary2.breach_count, 1);
    assert_eq!(summary2.max_fee_divergence_bps, "5");

    let all = ledger.load_drift_samples("kraken", None).unwrap();
    let summary_all = summarize_drift_samples(LiveVenue::Kraken, None, &all).unwrap();
    assert_eq!(summary_all.pair_count, 3);
    assert_eq!(summary_all.breach_count, 1);

    assert!(ledger
        .load_drift_samples("coinbase_advanced", None)
        .unwrap()
        .is_empty());
    assert!(ledger
        .load_drift_samples("kraken", Some("not-a-date"))
        .is_err());

    let mut malformed = day1[0].clone();
    malformed.paper_price = "not-a-decimal".to_owned();
    assert!(ledger.record_drift_sample(&malformed).is_err());
}

#[test]
fn v5_database_migrates_to_current_and_future_version_is_refused() {
    let dir = tempdir().unwrap();
    let v5 = dir.path().join("v5.sqlite");
    {
        let conn = Connection::open(&v5).unwrap();
        conn.execute_batch(
            "PRAGMA user_version = 5;
             CREATE TABLE kill_switch_events (
               event_id TEXT PRIMARY KEY,
               occurred_at_utc TEXT NOT NULL,
               engaged INTEGER NOT NULL,
               reason TEXT NOT NULL,
               actor TEXT NOT NULL
             );",
        )
        .unwrap();
    }
    let ledger = PaperLedger::open(&v5).unwrap();
    assert_eq!(ledger.schema_version().unwrap(), 8);
    assert!(ledger
        .load_drift_samples("kraken", None)
        .unwrap()
        .is_empty());

    let future = dir.path().join("future.sqlite");
    {
        let conn = Connection::open(&future).unwrap();
        conn.execute_batch("PRAGMA user_version = 99;").unwrap();
    }
    assert!(PaperLedger::open(&future).is_err());
}

#[test]
fn canary_profile_and_drift_thresholds_are_reviewed_tighter_and_config_cannot_loosen() {
    let scaffold = RiskLimits::scaffold_defaults();
    let canary = RiskLimits::canary_defaults();
    assert_eq!(canary.max_position_notional_gbp_pence, 5_000);
    assert_eq!(canary.max_gross_exposure_gbp_pence, 10_000);
    assert_eq!(canary.max_daily_drawdown_bps, 100);
    assert!(canary.max_position_notional_gbp_pence < scaffold.max_position_notional_gbp_pence);
    assert!(canary.max_gross_exposure_gbp_pence < scaffold.max_gross_exposure_gbp_pence);
    assert!(canary.max_daily_drawdown_bps < scaffold.max_daily_drawdown_bps);
    assert_eq!(scaffold.max_position_notional_gbp_pence, 50_000);
    assert_eq!(scaffold.max_gross_exposure_gbp_pence, 100_000);
    assert_eq!(scaffold.max_daily_drawdown_bps, 200);

    let loaded = load_canary_config_yaml(Path::new("../config/canary.example.yaml")).unwrap();
    assert_eq!(loaded.limits, canary);
    assert_eq!(loaded.drift, DriftThresholds::reviewed_defaults());

    let dir = tempdir().unwrap();
    let base = std::fs::read_to_string("../config/canary.example.yaml").unwrap();
    let loosening_cases = [
        (
            "max_position_notional_gbp: \"50.00\"",
            "max_position_notional_gbp: \"50.01\"",
        ),
        (
            "max_gross_exposure_gbp: \"100.00\"",
            "max_gross_exposure_gbp: \"100.01\"",
        ),
        ("max_daily_drawdown_bps: 100", "max_daily_drawdown_bps: 101"),
        (
            "drift_max_price_divergence_bps: \"15\"",
            "drift_max_price_divergence_bps: \"15.01\"",
        ),
        (
            "drift_max_fee_divergence_bps: \"5\"",
            "drift_max_fee_divergence_bps: \"5.01\"",
        ),
        (
            "drift_max_latency_divergence_ms: 500",
            "drift_max_latency_divergence_ms: 501",
        ),
        ("drift_sustained_window: 3", "drift_sustained_window: 4"),
        ("drift_min_pairs_for_go: 5", "drift_min_pairs_for_go: 4"),
    ];
    for (from, to) in loosening_cases {
        assert!(base.contains(from), "example config missing {from}");
        let tampered = dir.path().join("tampered.yaml");
        std::fs::write(&tampered, base.replace(from, to)).unwrap();
        assert!(
            matches!(
                load_canary_config_yaml(&tampered),
                Err(ConfigError::LoosenedLimits(_))
            ),
            "loosened config accepted: {to}"
        );
    }

    let tighter = dir.path().join("tighter.yaml");
    std::fs::write(
        &tighter,
        base.replace(
            "max_position_notional_gbp: \"50.00\"",
            "max_position_notional_gbp: \"40.00\"",
        ),
    )
    .unwrap();
    let loaded = load_canary_config_yaml(&tighter).unwrap();
    assert_eq!(loaded.limits.max_position_notional_gbp_pence, 4_000);

    let unknown = dir.path().join("unknown.yaml");
    std::fs::write(&unknown, format!("{base}\nunknown_key: 1\n")).unwrap();
    assert!(matches!(
        load_canary_config_yaml(&unknown),
        Err(ConfigError::InvalidFile(_))
    ));
}

#[test]
fn canary_go_no_go_refuses_without_preflight_soak_and_drift_then_authorizes() {
    let dir = tempdir().unwrap();
    let soak = write_soak(dir.path(), "soak.yaml", PASSING_SOAK_YAML);
    let missing = dir.path().join("missing-soak.yaml");
    let labels = CredentialLabels::default();
    let source = StubSecretSource::valid();
    let trade_only = StubScopeProbe::trade_only();
    let withdrawal = StubScopeProbe::withdrawal_enabled();
    let unqueryable = StubScopeProbe::unqueryable();
    let ks = KillSwitch::engaged_by_default();
    let cleared = KillSwitch::clear("operator cleared").unwrap();
    let thresholds = DriftThresholds::reviewed_defaults();
    let clean = clean_ledger(LiveVenue::Kraken, 5);

    let evaluate = |soak_path: &Path,
                    live_requested: bool,
                    probe: &StubScopeProbe,
                    startup_ks: Option<&KillSwitch>,
                    ledger: Option<&PaperLedger>| {
        evaluate_canary_go_no_go(&CanaryInput {
            preflight: PreflightInput {
                live_requested,
                venue: LiveVenue::Kraken,
                labels: &labels,
                secret_source: &source,
                scope_probe: probe,
                soak_review_path: soak_path,
                kill_switch: startup_ks,
            },
            ledger,
            drift_thresholds: &thresholds,
        })
    };

    // Missing recorded soak review refuses via the #29 preflight gate.
    let out = evaluate(&missing, true, &trade_only, Some(&ks), Some(&clean));
    assert!(!out.is_go());
    assert!(out.report().failure_codes().contains(&"preflight_failed"));
    assert!(out
        .report()
        .preflight
        .failure_codes()
        .contains(&"soak_review_missing"));

    // Explicit --live is mandatory.
    let out = evaluate(&soak, false, &trade_only, Some(&ks), Some(&clean));
    assert!(!out.is_go());
    assert!(out
        .report()
        .preflight
        .failure_codes()
        .contains(&"live_flag_missing"));

    // Trade-only scope is mandatory.
    let out = evaluate(&soak, true, &withdrawal, Some(&ks), Some(&clean));
    assert!(!out.is_go());
    assert!(out
        .report()
        .preflight
        .failure_codes()
        .contains(&"withdrawal_scope_enabled"));
    let out = evaluate(&soak, true, &unqueryable, Some(&ks), Some(&clean));
    assert!(!out.is_go());
    assert!(out
        .report()
        .preflight
        .failure_codes()
        .contains(&"scope_unqueryable"));

    // Kill switch must be engaged at process start.
    let out = evaluate(&soak, true, &trade_only, Some(&cleared), Some(&clean));
    assert!(!out.is_go());
    assert!(out
        .report()
        .preflight
        .failure_codes()
        .contains(&"kill_switch_not_engaged_at_startup"));

    // Drift gate needs recorded clean samples; zero or missing ledger fails closed.
    let empty = PaperLedger::open_in_memory().unwrap();
    let out = evaluate(&soak, true, &trade_only, Some(&ks), Some(&empty));
    assert!(!out.is_go());
    assert!(out
        .report()
        .failure_codes()
        .contains(&"drift_insufficient_samples"));
    let out = evaluate(&soak, true, &trade_only, Some(&ks), None);
    assert!(!out.is_go());
    assert!(out
        .report()
        .failure_codes()
        .contains(&"drift_insufficient_samples"));

    // A recorded breach refuses even with a passing preflight.
    let breached = clean_ledger(LiveVenue::Kraken, 4);
    {
        let mut audit = MemoryAuditLog::new();
        let mut monitor = DriftMonitor::new(thresholds);
        let mut ks_mut = KillSwitch::engaged_by_default();
        monitor
            .observe(
                &buy_pair_breach("canary-breach"),
                &breached,
                &mut audit,
                &mut ks_mut,
            )
            .unwrap();
    }
    let out = evaluate(&soak, true, &trade_only, Some(&ks), Some(&breached));
    assert!(!out.is_go());
    assert!(out
        .report()
        .failure_codes()
        .contains(&"drift_threshold_breached"));

    // All gates pass: GO, micro-capital authorization, but live routing is
    // still disabled in this build.
    let out = evaluate(&soak, true, &trade_only, Some(&ks), Some(&clean));
    assert!(out.is_go());
    assert!(out.report().failure_codes().is_empty());
    assert!(!out.report().live_routing_enabled);
    let auth = out.authorize().unwrap();
    assert_eq!(auth.venue(), LiveVenue::Kraken);
    assert_eq!(auth.limits(), RiskLimits::canary_defaults());
}

#[test]
fn canary_authorization_keeps_live_routing_refused_and_enforces_tighter_caps() {
    let dir = tempdir().unwrap();
    let soak = write_soak(dir.path(), "soak.yaml", PASSING_SOAK_YAML);
    let labels = CredentialLabels::default();
    let source = StubSecretSource::valid();
    let probe = StubScopeProbe::trade_only();
    let ks = KillSwitch::engaged_by_default();
    let thresholds = DriftThresholds::reviewed_defaults();
    let ledger = clean_ledger(LiveVenue::Kraken, 5);

    let out = evaluate_canary_go_no_go(&CanaryInput {
        preflight: PreflightInput {
            live_requested: true,
            venue: LiveVenue::Kraken,
            labels: &labels,
            secret_source: &source,
            scope_probe: &probe,
            soak_review_path: &soak,
            kill_switch: Some(&ks),
        },
        ledger: Some(&ledger),
        drift_thresholds: &thresholds,
    });
    assert!(out.is_go());
    let auth = out.authorize().unwrap();

    let cleared = KillSwitch::clear("audited operator clear").unwrap();
    let within_canary_caps = ExposureSnapshot {
        order_notional_gbp_pence: 5_000,
        open_gross_exposure_gbp_pence: 5_000,
        day_drawdown_bps: 99,
    };
    // Exact canary caps pass `assess`, then the scaffold gate still refuses
    // live routing end-to-end in this build.
    assert_eq!(
        auth.authorize_submit(&cleared, within_canary_caps),
        Err(CanarySubmitReject::LiveRoutingDisabled)
    );
    assert_eq!(
        enforce_scaffold_mode(TradingMode::Live),
        Err(ConfigError::LiveModeDisabled)
    );

    // Engaged switch refuses before any ceiling or routing check.
    let engaged = KillSwitch::engaged_by_default();
    assert_eq!(
        auth.authorize_submit(&engaged, within_canary_caps),
        Err(CanarySubmitReject::KillSwitchEngaged)
    );

    // An order inside the scaffold cap but above the canary cap is refused.
    let over_canary_under_scaffold = ExposureSnapshot {
        order_notional_gbp_pence: 5_001,
        open_gross_exposure_gbp_pence: 0,
        day_drawdown_bps: 0,
    };
    assert_eq!(
        assess(&RiskLimits::scaffold_defaults(), over_canary_under_scaffold),
        Ok(())
    );
    assert_eq!(
        auth.authorize_submit(&cleared, over_canary_under_scaffold),
        Err(CanarySubmitReject::Risk(RiskReject::PositionTooLarge))
    );

    let over_canary_gross = ExposureSnapshot {
        order_notional_gbp_pence: 1_000,
        open_gross_exposure_gbp_pence: 9_500,
        day_drawdown_bps: 0,
    };
    assert_eq!(
        auth.authorize_submit(&cleared, over_canary_gross),
        Err(CanarySubmitReject::Risk(RiskReject::ExposureTooLarge))
    );

    let at_canary_drawdown = ExposureSnapshot {
        order_notional_gbp_pence: 1_000,
        open_gross_exposure_gbp_pence: 0,
        day_drawdown_bps: 100,
    };
    assert_eq!(
        auth.authorize_submit(&cleared, at_canary_drawdown),
        Err(CanarySubmitReject::Risk(RiskReject::DailyDrawdown))
    );
}

#[test]
fn canary_gate_fails_closed_when_drift_ledger_is_unreadable() {
    let dir = tempdir().unwrap();
    let db = dir.path().join("broken-drift.sqlite");
    let ledger = PaperLedger::open(&db).unwrap();
    {
        let conn = Connection::open(&db).unwrap();
        conn.execute_batch("DROP TABLE drift_samples;").unwrap();
    }
    let soak = write_soak(dir.path(), "soak.yaml", PASSING_SOAK_YAML);
    let labels = CredentialLabels::default();
    let source = StubSecretSource::valid();
    let probe = StubScopeProbe::trade_only();
    let ks = KillSwitch::engaged_by_default();
    let thresholds = DriftThresholds::reviewed_defaults();

    let out = evaluate_canary_go_no_go(&CanaryInput {
        preflight: PreflightInput {
            live_requested: true,
            venue: LiveVenue::Kraken,
            labels: &labels,
            secret_source: &source,
            scope_probe: &probe,
            soak_review_path: &soak,
            kill_switch: Some(&ks),
        },
        ledger: Some(&ledger),
        drift_thresholds: &thresholds,
    });
    assert!(!out.is_go());
    assert!(out
        .report()
        .failure_codes()
        .contains(&"drift_ledger_unreadable"));
}

#[test]
fn canary_config_docs_and_runbook_pin_reviewed_values_and_key_hygiene() {
    let risk_doc = std::fs::read_to_string("../docs/risk-and-security.md").unwrap();
    for needle in [
        "canary_defaults",
        "£50.00",
        "5000 pence",
        "£100.00",
        "10000 pence",
        "100 bps",
        "15 bps",
        "5 bps",
        "500 ms",
        "drift_samples",
        "config/canary.example.yaml",
    ] {
        assert!(risk_doc.contains(needle), "risk doc missing {needle}");
    }

    let runbook = std::fs::read_to_string("../docs/live-canary-runbook.md").unwrap();
    for needle in [
        "IP allowlist",
        "withdrawals disabled",
        "kraken-trade-only",
        "coinbase-advanced-trade-only",
        "`ballast`",
        "Binance",
        "not a live venue",
        "#22",
        "--live",
        "#29",
        "soak",
        "clear --reason",
        "preflight",
        "canary-check",
        "drift",
    ] {
        assert!(runbook.contains(needle), "runbook missing {needle}");
    }
}

#[test]
fn cli_drift_reports_persisted_decimal_text_and_exits_nonzero_on_breach() {
    let bin = env!("CARGO_BIN_EXE_ballast-engine");
    let dir = tempdir().unwrap();
    let db = dir.path().join("cli-drift.sqlite");
    {
        let ledger = PaperLedger::open(&db).unwrap();
        let mut audit = MemoryAuditLog::new();
        let mut ks = KillSwitch::engaged_by_default();
        let mut monitor = DriftMonitor::new(DriftThresholds::reviewed_defaults());
        monitor
            .observe(
                &buy_pair("cli-1", "100", "100", "0.4", "0.4"),
                &ledger,
                &mut audit,
                &mut ks,
            )
            .unwrap();
        let breach = make_pair(
            LiveVenue::Kraken,
            "cli-2",
            Side::Buy,
            "2026-12-16T09:00:00Z",
            "2026-12-16T09:00:01Z",
            "2026-12-16T09:00:01Z",
            "100",
            "100",
            "0.4",
            "0.9",
        );
        monitor
            .observe(&breach, &ledger, &mut audit, &mut ks)
            .unwrap();
    }

    let output = Command::new(bin)
        .args([
            "drift",
            "--db",
            db.to_str().unwrap(),
            "--venue",
            "kraken",
            "--date",
            "2026-12-15",
        ])
        .env("BALLAST_MODE", "paper")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("\"pair_count\": 1"));
    assert!(stdout.contains("\"breach_count\": 0"));
    assert!(stdout.contains("\"avg_price_divergence_bps\": \"0\""));
    assert!(stdout.contains("\"utc_date\": \"2026-12-15\""));

    let output = Command::new(bin)
        .args([
            "drift",
            "--db",
            db.to_str().unwrap(),
            "--venue",
            "kraken",
            "--date",
            "2026-12-16",
        ])
        .env("BALLAST_MODE", "paper")
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("\"pair_count\": 1"));
    assert!(stdout.contains("\"breach_count\": 1"));
    assert!(stdout.contains("\"max_fee_divergence_bps\": \"5\""));
}

#[test]
fn cli_canary_check_reports_no_go_fail_closed_and_live_routing_disabled() {
    let bin = env!("CARGO_BIN_EXE_ballast-engine");
    let dir = tempdir().unwrap();
    let db = dir.path().join("absent.sqlite");
    let missing_soak = dir.path().join("missing-soak.yaml");
    let first_marker = "unit-marker-canary-one";
    let second_marker = "unit-marker-canary-two";

    let output = Command::new(bin)
        .args([
            "canary-check",
            "--live",
            "--venue",
            "kraken",
            "--soak-review",
            missing_soak.to_str().unwrap(),
            "--canary-config",
            "../config/canary.example.yaml",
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
    assert!(stdout.contains("canary venue=kraken live_requested=true: NO-GO"));
    assert!(stdout.contains("preflight_failed"));
    assert!(stdout.contains("soak_review_missing"));
    assert!(stdout.contains("drift_insufficient_samples"));
    assert!(stdout.contains("live_routing=disabled"));
    for text in [&stdout, &stderr] {
        assert!(!text.contains(first_marker));
        assert!(!text.contains(second_marker));
    }
    assert!(!db.exists(), "canary-check must not create the ledger");
}

#[test]
fn drift_sample_record_roundtrips_decimal_text_through_ledger() {
    let ledger = PaperLedger::open_in_memory().unwrap();
    let mut audit = MemoryAuditLog::new();
    let mut ks = KillSwitch::engaged_by_default();
    let mut monitor = DriftMonitor::new(DriftThresholds::reviewed_defaults());
    monitor
        .observe(
            &buy_pair("rt-1", "100.5", "100.5", "0.4", "0.4"),
            &ledger,
            &mut audit,
            &mut ks,
        )
        .unwrap();
    let rows: Vec<DriftSampleRecord> = ledger.load_drift_samples("kraken", None).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].paper_price, "100.5");
    assert_eq!(rows[0].live_price, "100.5");
    assert_eq!(rows[0].paper_quantity, "10");
    assert_eq!(rows[0].side, "buy");
    assert_eq!(rows[0].venue, "kraken");
}

#[test]
fn canary_rechecks_saved_divergences_against_current_price_fee_and_latency_thresholds() {
    let dir = tempdir().unwrap();
    let soak = write_soak(dir.path(), "soak.yaml", PASSING_SOAK_YAML);
    let defaults = DriftThresholds::reviewed_defaults();
    let ledger = clean_ledger(LiveVenue::Kraken, defaults.min_pairs_for_go - 2);
    let mut audit = MemoryAuditLog::new();
    let mut ks = KillSwitch::engaged_by_default();
    let mut monitor = DriftMonitor::new(defaults);
    for pair in [
        buy_pair("price", "100", "100.1", "0.4", "0.4"),
        buy_pair("fee", "100", "100", "0.4", "0.8"),
    ] {
        let result = monitor
            .observe(&pair, &ledger, &mut audit, &mut ks)
            .unwrap();
        assert!(!result.metrics.breached);
    }
    for (thresholds, expected) in [
        (
            DriftThresholds {
                max_price_divergence_bps: 10.into(),
                ..defaults
            },
            1,
        ),
        (
            DriftThresholds {
                max_fee_divergence_bps: 4.into(),
                ..defaults
            },
            1,
        ),
        (
            DriftThresholds {
                max_latency_divergence_ms: 250,
                ..defaults
            },
            defaults.min_pairs_for_go,
        ),
    ] {
        let out = evaluate_canary_go_no_go(&CanaryInput {
            preflight: PreflightInput {
                live_requested: true,
                venue: LiveVenue::Kraken,
                labels: &CredentialLabels::default(),
                secret_source: &StubSecretSource::valid(),
                scope_probe: &StubScopeProbe::trade_only(),
                soak_review_path: &soak,
                kill_switch: Some(&ks),
            },
            ledger: Some(&ledger),
            drift_thresholds: &thresholds,
        });
        assert_eq!(out.report().drift.as_ref().unwrap().breach_count, expected);
        assert!(out
            .report()
            .failure_codes()
            .contains(&"drift_threshold_breached"));
        assert!(!out.report().live_routing_enabled);
        assert!(out.authorize().is_err());
    }
    // Historical observations are an immutable record of the original check.
    assert!(ledger
        .load_drift_samples("kraken", None)
        .unwrap()
        .iter()
        .all(|row| !row.breached));
}
