use crate::regime::Regime;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FeatureSnapshotV1 {
    pub feature_schema_version: u32,
    pub symbol: String,
    pub regime: Regime,
    pub strategy_id: String,
    pub candle_close_utc: String,
    pub spread_bps: String,
    pub expected_move_bps: i64,
    pub round_trip_cost_bps: i64,
    pub day_pnl_bps: i64,
    pub open_positions: usize,
    pub indicators: BTreeMap<String, String>,
}
