use ballast_engine::agent_client::{meta_filter_request_payload, FeatureSnapshotV1 as Legacy};
use ballast_engine::config::AgentConfig;
use ballast_engine::dataset::PersistedFeatureSnapshotV1;
use ballast_engine::feature::FeatureSnapshotV1;
use ballast_engine::regime::Regime;
use std::collections::BTreeMap;

const WIRE: &str = concat!(
    r#"{"feature_schema_version":1,"symbol":"TEST/GBP","regime":"range","#,
    r#""strategy_id":"synthetic","candle_close_utc":"2026-01-01T00:00:00Z","#,
    r#""spread_bps":"1.20","expected_move_bps":27,"round_trip_cost_bps":8,"#,
    r#""day_pnl_bps":-13,"open_positions":2,"indicators":{"a":"0.50","z":"3.00"}}"#
);

fn sample() -> FeatureSnapshotV1 {
    FeatureSnapshotV1 {
        feature_schema_version: 1,
        symbol: "TEST/GBP".into(),
        regime: Regime::Range,
        strategy_id: "synthetic".into(),
        candle_close_utc: "2026-01-01T00:00:00Z".into(),
        spread_bps: "1.20".into(),
        expected_move_bps: 27,
        round_trip_cost_bps: 8,
        day_pnl_bps: -13,
        open_positions: 2,
        indicators: BTreeMap::from([("z".into(), "3.00".into()), ("a".into(), "0.50".into())]),
    }
}

#[test]
fn both_paths_name_the_same_type_and_preserve_wire_bytes() {
    let legacy: Legacy = sample();
    let current: FeatureSnapshotV1 = legacy.clone();
    assert_eq!(serde_json::to_string(&legacy).unwrap(), WIRE);
    assert_eq!(serde_json::to_string(&current).unwrap(), WIRE);
    assert_eq!(serde_json::from_str::<Legacy>(WIRE).unwrap(), current);
    let decoded: FeatureSnapshotV1 = serde_json::from_str(WIRE).unwrap();
    assert_eq!(decoded, legacy);
}

#[test]
fn persisted_snapshot_stays_flat_and_preserves_decimal_text() {
    let prefix = WIRE.strip_suffix('}').unwrap();
    let expected = format!(r#"{prefix},"fee_tier":"0.0020"}}"#);
    let persisted = PersistedFeatureSnapshotV1::new(sample(), "0.0020");
    assert_eq!(persisted.to_json_string().unwrap(), expected);
    let decoded: PersistedFeatureSnapshotV1 = serde_json::from_str(&expected).unwrap();
    assert_eq!(decoded, persisted);
    let legacy: Legacy = decoded.snapshot;
    assert_eq!(serde_json::to_string(&legacy).unwrap(), WIRE);
}

#[test]
fn both_paths_reject_unknown_snapshot_fields() {
    let extra = WIRE.replacen('{', r#"{"unexpected":true,"#, 1);
    assert!(serde_json::from_str::<Legacy>(&extra).is_err());
    assert!(serde_json::from_str::<FeatureSnapshotV1>(&extra).is_err());
}

#[test]
fn payload_builder_checks_the_configured_version() {
    let config = AgentConfig::default();
    let mut snapshot = sample();
    let payload = meta_filter_request_payload(&config, &snapshot).unwrap();
    assert_eq!(payload["messages"][1]["content"], WIRE);
    snapshot.feature_schema_version = 2;
    assert_eq!(
        meta_filter_request_payload(&config, &snapshot).unwrap_err(),
        "feature_schema_version mismatch"
    );
}
