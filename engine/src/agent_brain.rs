//! Expiring, independent paper shadow recommendations. No path to primary strategy slots.

mod calendar;
pub mod legacy_evidence;
pub mod local_model;
mod news;
mod state;
pub use news::{
    fetch_public_market_intel, parse_fear_greed_json, parse_rss_headlines, FearGreedReading,
    NewsHeadline,
};
pub use state::{autonomy_state_path, load_autonomy_enabled, save_autonomy_enabled};

use crate::observability::MarketTelemetry;
use crate::regime::Regime;
use chrono::{DateTime, Duration, Utc};
use legacy_evidence::{Action, ContextFeatures, ModelStatus};
use local_model::Worker;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::{Path, PathBuf};

const MAX_DECISIONS: usize = 20;
const DECISION_TTL: Duration = Duration::minutes(2);
const TREND: (&str, &str) = ("trend_breakout", "ema_momentum");
const RANGE: (&str, &str) = ("volatility_squeeze", "range_mean_reversion");
const HOLD: (&str, &str) = ("paused", "paused");

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Provenance {
    pub source: String,
    pub observed_at_utc: DateTime<Utc>,
    pub published_at_utc: Option<DateTime<Utc>>,
    pub scheduled_at_utc: Option<DateTime<Utc>>,
    pub expires_at_utc: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShadowRecommendation {
    pub cohort: String,
    pub slot_a: String,
    pub slot_b: String,
    pub reason: String,
    pub decided_at_utc: DateTime<Utc>,
    pub expires_at_utc: DateTime<Utc>,
    pub enabled: bool,
    pub provenance: Vec<Provenance>,
}

impl ShadowRecommendation {
    #[must_use]
    pub fn is_active(&self, now: DateTime<Utc>) -> bool {
        self.enabled && (self.decided_at_utc..self.expires_at_utc).contains(&now)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AgentDecisionRecord {
    pub timestamp_utc: String,
    pub source: String,
    pub market_bias: String,
    pub summary: String,
    pub news_takeaway: String,
    pub regime_diagnosis: String,
    pub reasoning_steps: Vec<String>,
    pub recommended_slot_a: String,
    pub recommended_slot_b: String,
    pub action_taken: String,
    pub expires_at_utc: DateTime<Utc>,
    pub recommendations: Vec<ShadowRecommendation>,
    pub effective_sources: std::collections::BTreeMap<String, String>,
    pub features: ContextFeatures,
    pub local_model: ModelStatus,
}

impl AgentDecisionRecord {
    /// Comparisons add one input at a time. An uncalibrated or unavailable
    /// classifier cannot inherit a strategy and appear to have acted.
    pub(crate) fn effective(
        &self,
        name: &str,
        now: DateTime<Utc>,
    ) -> Option<&ShadowRecommendation> {
        let mut previous = None;
        if name == "local_model" {
            let status = &self.local_model;
            if status.mode != "local"
                || status.error.is_some()
                || status.expires_at_utc.is_none_or(|t| now >= t)
                || status.completed_at_utc.is_none_or(|t| t > now)
            {
                return None;
            }
        }
        for r in &self.recommendations {
            if r.is_active(now) {
                previous = Some(r);
            }
            if r.cohort == name {
                if name == "local_model"
                    && !r.is_active(now)
                    && self.local_model.action != Action::Neutral
                {
                    return None;
                }
                return previous;
            }
        }
        None
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AgentBrainSnapshot {
    pub auto_steer_enabled: bool,
    pub analyst_mode: String,
    pub updated_at_utc: String,
    pub fear_greed: Option<FearGreedReading>,
    pub news_bias: String,
    pub headlines: Vec<NewsHeadline>,
    pub latest_decision: Option<AgentDecisionRecord>,
    pub recent_decisions: Vec<AgentDecisionRecord>,
    pub manual_pause_until_utc: Option<DateTime<Utc>>,
    pub local_model: ModelStatus,
}

#[derive(Debug, Clone)]
pub struct AgentBrain {
    pub auto_steer_enabled: bool,
    pub analyst_mode: String,
    pub updated_at_utc: String,
    pub fear_greed: Option<FearGreedReading>,
    pub headlines: Vec<NewsHeadline>,
    pub recent_decisions: Vec<AgentDecisionRecord>,
    pub min_steer_cooldown: std::time::Duration,
    state: state::State,
    db: Option<PathBuf>,
    intel_at: Option<DateTime<Utc>>,
    worker: Option<Worker>,
    model_status: ModelStatus,
}

impl AgentBrain {
    #[must_use]
    pub fn new(auto_steer_enabled: bool, analyst_mode: impl Into<String>) -> Self {
        Self {
            auto_steer_enabled,
            analyst_mode: analyst_mode.into(),
            updated_at_utc: String::new(),
            fear_greed: None,
            headlines: Vec::new(),
            recent_decisions: Vec::new(),
            min_steer_cooldown: std::time::Duration::from_secs(600),
            state: state::State::default(),
            db: None,
            intel_at: None,
            worker: None,
            model_status: ModelStatus {
                mode: "off".into(),
                ..Default::default()
            },
        }
    }

    #[must_use]
    pub fn for_db(db: &Path, analyst_mode: impl Into<String>) -> Self {
        let state = state::read(db);
        let enabled = state.enabled;
        Self {
            db: Some(db.to_owned()),
            state,
            ..Self::new(enabled, analyst_mode)
        }
    }

    fn record(&mut self, record: AgentDecisionRecord) {
        self.updated_at_utc = record.timestamp_utc.clone();
        self.recent_decisions.insert(0, record);
        self.recent_decisions.truncate(MAX_DECISIONS);
    }

    pub fn note_manual_override(&mut self, account: &str, strategy_id: &str, now_utc: String) {
        let until = now_utc
            .parse::<DateTime<Utc>>()
            .ok()
            .and_then(|t| t.checked_add_signed(Duration::minutes(30)))
            .unwrap_or(DateTime::<Utc>::MAX_UTC);
        self.state.manual_pause_until_utc = self.state.manual_pause_until_utc.max(until);
        if let Some(db) = &self.db {
            if let Err(err) = state::edit(db, |s| {
                s.manual_pause_until_utc = s.manual_pause_until_utc.max(until)
            }) {
                tracing::warn!(error=%err,"shadow manual hold could not be persisted");
                self.auto_steer_enabled = false;
            }
        }
        let action = format!("Operator assigned {strategy_id} to {account}");
        self.record(AgentDecisionRecord {
            timestamp_utc: now_utc,
            source: "Operator".into(),
            market_bias: self.news_bias(),
            summary: action,
            action_taken: "Manual override pauses shadow changes for 30 minutes".into(),
            expires_at_utc: until,
            ..Default::default()
        });
    }

    #[must_use]
    pub fn news_bias(&self) -> String {
        match self.news_score() {
            2.. => "Bullish",
            ..=-2 => "Bearish",
            _ => "Mixed / Neutral",
        }
        .into()
    }

    fn news_score(&self) -> i32 {
        self.headlines
            .iter()
            .map(|h| match h.sentiment.as_str() {
                "bullish" => 1,
                "bearish" => -1,
                _ => 0,
            })
            .sum()
    }

    /// The legacy primary target is always absent. Only shadow recommendations may be consumed.
    pub fn evaluate(
        &mut self,
        markets: &[MarketTelemetry],
        active_a: &str,
        active_b: &str,
        now_utc: String,
        allow_steer_now: bool,
    ) -> (AgentDecisionRecord, Option<(String, String)>) {
        let now = now_utc
            .parse::<DateTime<Utc>>()
            .unwrap_or(DateTime::UNIX_EPOCH);
        let monotonic = now > DateTime::UNIX_EPOCH
            && self
                .recent_decisions
                .first()
                .and_then(|r| r.timestamp_utc.parse::<DateTime<Utc>>().ok())
                .is_none_or(|t| t <= now);
        let news = self.news_inputs(now);
        let event = calendar::window(now);
        let mut features = ContextFeatures {
            bullish: self
                .headlines
                .iter()
                .filter(|h| h.sentiment == "bullish")
                .count(),
            bearish: self
                .headlines
                .iter()
                .filter(|h| h.sentiment == "bearish")
                .count(),
            fear_greed: self.fear_greed.as_ref().map(|f| f.value),
            macro_window: event.is_some(),
            ..Default::default()
        };
        let mut symbols = HashSet::new();
        let mut tape = Vec::new();
        for market in markets {
            if !symbols.insert(&market.symbol) {
                continue;
            }
            let close = market
                .candles_m5
                .last()
                .and_then(|c| c.open_time_utc.parse::<DateTime<Utc>>().ok())
                .and_then(|open| open.checked_add_signed(Duration::minutes(5)));
            let Some(close) =
                close.filter(|close| *close <= now && now - *close < Duration::minutes(10))
            else {
                continue;
            };
            match market.regime {
                Some(Regime::Trend) => features.trend += 1,
                Some(Regime::Range) => features.range += 1,
                Some(Regime::Chaos | Regime::Illiquid) => features.disrupted += 1,
                Some(Regime::Stale) | None => continue,
            }
            tape.push(Provenance {
                source: market.symbol.clone(),
                published_at_utc: Some(close),
                observed_at_utc: now,
                scheduled_at_utc: None,
                expires_at_utc: close
                    .checked_add_signed(Duration::minutes(10))
                    .unwrap_or(now),
            });
        }
        let market_ready = !tape.is_empty();
        let regime = if !market_ready {
            None
        } else if features.disrupted * 2 >= tape.len() {
            Some(HOLD)
        } else if features.trend > features.range {
            Some(TREND)
        } else if features.range > features.trend {
            Some(RANGE)
        } else {
            None
        };
        let news_target = match self.news_score() {
            2.. => Some(TREND),
            ..=-2 => Some(HOLD),
            _ => None,
        };
        let macro_target = event.as_ref().map(|_| HOLD);
        let macro_reason = event.as_ref().map_or_else(
            || "Outside known release windows".into(),
            |e| format!("{} scheduled release window", e.source),
        );
        let diagnosis = format!(
            "{} trending, {} ranging, {} disrupted",
            features.trend, features.range, features.disrupted
        );
        let takeaway = format!(
            "{} positive and {} negative headlines",
            features.bullish, features.bearish
        );
        let mut combined = tape.clone();
        combined.extend(news.iter().cloned());
        combined.extend(event.iter().cloned());
        let expires = |inputs: &[Provenance]| {
            inputs.iter().fold(
                now.checked_add_signed(DECISION_TTL).unwrap_or(now),
                |deadline, p| deadline.min(p.expires_at_utc),
            )
        };
        let deadline = expires(&combined);
        if let Some(worker) = self.worker.as_mut() {
            self.model_status = worker.poll(
                features,
                now,
                deadline,
                monotonic && market_ready,
                &mut combined,
            );
        }
        let model_target = match self.model_status.action {
            Action::Constructive => Some(TREND),
            Action::Defensive => Some(HOLD),
            Action::Neutral => None,
        };
        if let (Some(model), Some(observed), Some(expiry)) = (
            &self.model_status.model,
            self.model_status.completed_at_utc,
            self.model_status.expires_at_utc,
        ) {
            combined.push(Provenance {
                source: model.clone(),
                published_at_utc: None,
                observed_at_utc: observed,
                scheduled_at_utc: None,
                expires_at_utc: expiry,
            });
        }
        let model_reason = format!(
            "Model {} · {:?}",
            self.model_status.mode, self.model_status.action
        );
        let mut recommendations = Vec::new();
        for (cohort, target, reason, inputs) in [
            ("regime", regime, diagnosis.clone(), tape),
            ("news", news_target, takeaway.clone(), news),
            (
                "macro",
                macro_target,
                macro_reason.clone(),
                event.into_iter().collect(),
            ),
            ("local_model", model_target, model_reason, combined),
        ] {
            let (a, b) = target.unwrap_or((active_a, active_b));
            let expiry = expires(&inputs);
            recommendations.push(ShadowRecommendation {
                cohort: cohort.into(),
                slot_a: a.into(),
                slot_b: b.into(),
                reason,
                decided_at_utc: now,
                expires_at_utc: expiry,
                enabled: allow_steer_now && monotonic && target.is_some() && expiry > now,
                provenance: inputs,
            });
        }
        let action = self.gate(&mut recommendations, now);
        let (rec_a, rec_b) = regime.unwrap_or((active_a, active_b));
        let mut record = AgentDecisionRecord {
            timestamp_utc: now_utc,
            source: self.analyst_mode.clone(),
            market_bias: self.news_bias(),
            summary: format!("Paper shadows only. {macro_reason}"),
            reasoning_steps: vec![
                takeaway.clone(),
                diagnosis.clone(),
                macro_reason,
                action.clone(),
            ],
            news_takeaway: takeaway,
            regime_diagnosis: diagnosis,
            recommended_slot_a: rec_a.into(),
            recommended_slot_b: rec_b.into(),
            action_taken: action,
            expires_at_utc: recommendations
                .iter()
                .filter(|r| r.enabled)
                .map(|r| r.expires_at_utc)
                .min()
                .unwrap_or(deadline),
            recommendations,
            effective_sources: Default::default(),
            features,
            local_model: self.model_status.clone(),
        };
        for name in ["regime", "news", "macro", "local_model"] {
            let effective = record
                .effective(name, now)
                .map_or("paused", |r| r.cohort.as_str())
                .to_owned();
            record.effective_sources.insert(name.into(), effective);
        }
        if monotonic {
            self.record(record.clone());
        }
        (record, None)
    }

    fn gate(&mut self, recs: &mut [ShadowRecommendation], now: DateTime<Utc>) -> String {
        if !self.auto_steer_enabled {
            for rec in recs {
                rec.enabled = false
            }
            return "Advisory only. Shadow steering disabled".into();
        }
        let hold = self.state.manual_pause_until_utc;
        let mut apply = |state: &mut state::State| {
            state.manual_pause_until_utc = state.manual_pause_until_utc.max(hold);
            for rec in recs.iter_mut() {
                state.gate(rec, self.min_steer_cooldown)
            }
        };
        if let Some(db) = &self.db {
            match state::edit(db, apply) {
                Ok(state) => self.state = state,
                Err(err) => {
                    tracing::warn!(error=%err,"shadow state unavailable");
                    self.state.enabled = false;
                }
            }
        } else {
            self.state.enabled = true;
            apply(&mut self.state);
        }
        if !self.state.enabled {
            self.auto_steer_enabled = false;
            for rec in recs {
                rec.enabled = false
            }
            return "Advisory only. Shadow state unavailable".into();
        }
        if now < self.state.manual_pause_until_utc {
            return "Manual override active".into();
        }
        format!(
            "{} eligible shadow cohorts",
            recs.iter().filter(|r| r.enabled).count()
        )
    }

    #[must_use]
    pub fn snapshot(&self) -> AgentBrainSnapshot {
        AgentBrainSnapshot {
            auto_steer_enabled: self.auto_steer_enabled,
            analyst_mode: self.analyst_mode.clone(),
            updated_at_utc: self.updated_at_utc.clone(),
            fear_greed: self.fear_greed.clone(),
            news_bias: self.news_bias(),
            headlines: self.headlines.clone(),
            latest_decision: self.recent_decisions.first().cloned(),
            recent_decisions: self.recent_decisions.clone(),
            manual_pause_until_utc: (self.state.manual_pause_until_utc > DateTime::UNIX_EPOCH)
                .then_some(self.state.manual_pause_until_utc),
            local_model: self.model_status.clone(),
        }
    }
}
