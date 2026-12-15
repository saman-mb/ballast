//! Autonomous Agent Brain: keyless public market news/sentiment ingestion,
//! step-by-step plain-English market reasoning, and strategy steering across
//! built-in slots. Every order still passes `validate_signal` and `RiskManager`.

pub mod local_model;

use crate::observability::MarketTelemetry;
use crate::regime::Regime;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::{Duration, Instant};

const MAX_HEADLINES: usize = 16;
const MAX_DECISIONS: usize = 20;
const DEFAULT_STEER_COOLDOWN: Duration = Duration::from_secs(600);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NewsHeadline {
    pub published_utc: String,
    pub source: String,
    pub title: String,
    pub symbols: Vec<String>,
    pub sentiment: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FearGreedReading {
    pub value: u8,
    pub classification: String,
    pub updated_utc: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentBrainSnapshot {
    pub auto_steer_enabled: bool,
    pub analyst_mode: String,
    pub updated_at_utc: String,
    pub fear_greed: Option<FearGreedReading>,
    pub news_bias: String,
    pub headlines: Vec<NewsHeadline>,
    pub latest_decision: Option<AgentDecisionRecord>,
    pub recent_decisions: Vec<AgentDecisionRecord>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct AutonomyStateFile {
    auto_steer_enabled: bool,
}

/// Sidecar path next to the SQLite ledger storing the operator's autonomy
/// preference without modifying the v7 database schema.
#[must_use]
pub fn autonomy_state_path(db_path: &Path) -> PathBuf {
    let mut os = db_path.as_os_str().to_os_string();
    os.push(".autonomy.json");
    PathBuf::from(os)
}

#[must_use]
pub fn load_autonomy_enabled(db_path: &Path) -> bool {
    let path = autonomy_state_path(db_path);
    let Ok(raw) = std::fs::read_to_string(&path) else {
        return true;
    };
    serde_json::from_str::<AutonomyStateFile>(&raw)
        .map(|f| f.auto_steer_enabled)
        .unwrap_or(true)
}

pub fn save_autonomy_enabled(db_path: &Path, enabled: bool) -> Result<(), String> {
    let path = autonomy_state_path(db_path);
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
    }
    let body = serde_json::to_string_pretty(&AutonomyStateFile {
        auto_steer_enabled: enabled,
    })
    .map_err(|e| e.to_string())?;
    std::fs::write(&path, body).map_err(|e| e.to_string())
}

fn extract_xml_tag(block: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}");
    let close = format!("</{tag}>");
    let start_idx = block.find(&open)?;
    let after_open = &block[start_idx + open.len()..];
    let gt_offset = after_open.find('>')?;
    let content_start = &after_open[gt_offset + 1..];
    let end_idx = content_start.find(&close)?;
    let raw = content_start[..end_idx].trim();
    let stripped = if let Some(inner) = raw.strip_prefix("<![CDATA[") {
        inner.strip_suffix("]]>").unwrap_or(inner).trim()
    } else {
        raw
    };
    Some(decode_basic_entities(stripped))
}

fn decode_basic_entities(raw: &str) -> String {
    raw.replace("&amp;", "&")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&apos;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&#8217;", "'")
        .replace("&#8216;", "'")
        .replace("&#8220;", "\"")
        .replace("&#8221;", "\"")
}

fn classify_headline(title: &str) -> (Vec<String>, &'static str) {
    let lower = title.to_ascii_lowercase();
    let mut symbols = Vec::new();
    if lower.contains("bitcoin") || lower.contains("btc") {
        symbols.push("BTC".to_owned());
    }
    if lower.contains("ethereum") || lower.contains("eth") {
        symbols.push("ETH".to_owned());
    }
    if lower.contains("solana") || lower.contains("sol ") || lower.ends_with(" sol") {
        symbols.push("SOL".to_owned());
    }
    if symbols.is_empty() {
        symbols.push("MACRO".to_owned());
    }

    const BULLISH: [&str; 12] = [
        "surge", "rally", "breakout", "inflow", "etf", "approval", "adoption", "record", "bullish",
        "gains", "rebound", "soar",
    ];
    const BEARISH: [&str; 12] = [
        "crash",
        "plunge",
        "hack",
        "exploit",
        "sec",
        "lawsuit",
        "liquidation",
        "outflow",
        "dump",
        "bearish",
        "selloff",
        "collapse",
    ];

    let bull_hits = BULLISH.iter().filter(|w| lower.contains(*w)).count();
    let bear_hits = BEARISH.iter().filter(|w| lower.contains(*w)).count();
    let sentiment = if bull_hits > bear_hits {
        "bullish"
    } else if bear_hits > bull_hits {
        "bearish"
    } else {
        "neutral"
    };
    (symbols, sentiment)
}

/// Extract up to `max_items` headlines from an RSS 2.0 XML payload.
#[must_use]
pub fn parse_rss_headlines(xml: &str, source: &str, max_items: usize) -> Vec<NewsHeadline> {
    let mut out = Vec::new();
    let mut rest = xml;
    while out.len() < max_items {
        let Some(start) = rest.find("<item") else {
            break;
        };
        let after_start = &rest[start..];
        let Some(end) = after_start.find("</item>") else {
            break;
        };
        let block = &after_start[..end];
        rest = &after_start[end + 7..];

        let Some(title) = extract_xml_tag(block, "title") else {
            continue;
        };
        if title.is_empty() {
            continue;
        }
        let published_utc = extract_xml_tag(block, "pubDate").unwrap_or_default();
        let (symbols, sentiment) = classify_headline(&title);
        out.push(NewsHeadline {
            published_utc,
            source: source.to_owned(),
            title,
            symbols,
            sentiment: sentiment.to_owned(),
        });
    }
    out
}

/// Parse Alternative.me Fear & Greed JSON (`data[0].value`, `value_classification`).
#[must_use]
pub fn parse_fear_greed_json(body: &str) -> Option<FearGreedReading> {
    let val: serde_json::Value = serde_json::from_str(body).ok()?;
    let item = val.get("data")?.as_array()?.first()?;
    let value_str = item.get("value")?.as_str()?;
    let value: u8 = value_str.trim().parse().ok()?;
    let classification = item
        .get("value_classification")
        .and_then(|v| v.as_str())
        .unwrap_or("Unknown")
        .to_owned();
    let updated_utc = item
        .get("timestamp")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_owned();
    Some(FearGreedReading {
        value,
        classification,
        updated_utc,
    })
}

/// Fetch keyless public Fear & Greed + CoinDesk & Cointelegraph RSS headlines.
/// Fails open cleanly if any endpoint is unreachable.
pub async fn fetch_public_market_intel() -> (Option<FearGreedReading>, Vec<NewsHeadline>) {
    let Ok(client) = reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .user_agent("ballast/0.1")
        .build()
    else {
        return (None, Vec::new());
    };

    let (fng_res, cd_res, ct_res) = tokio::join!(
        client.get("https://api.alternative.me/fng/?limit=1").send(),
        client
            .get("https://www.coindesk.com/arc/outboundfeeds/rss/")
            .send(),
        client.get("https://cointelegraph.com/rss").send(),
    );

    let fear_greed = match fng_res {
        Ok(resp) if resp.status().is_success() => resp
            .text()
            .await
            .ok()
            .and_then(|b| parse_fear_greed_json(&b)),
        _ => None,
    };

    let mut headlines = Vec::new();
    if let Ok(resp) = cd_res {
        if resp.status().is_success() {
            if let Ok(xml) = resp.text().await {
                headlines.extend(parse_rss_headlines(&xml, "CoinDesk", 8));
            }
        }
    }
    if let Ok(resp) = ct_res {
        if resp.status().is_success() {
            if let Ok(xml) = resp.text().await {
                headlines.extend(parse_rss_headlines(&xml, "Cointelegraph", 8));
            }
        }
    }
    headlines.truncate(MAX_HEADLINES);
    (fear_greed, headlines)
}

/// Stateful autonomous analyst that synthesizes live market regimes, technical
/// indicators, and public news/sentiment into auditable strategy recommendations.
#[derive(Debug, Clone)]
pub struct AgentBrain {
    pub auto_steer_enabled: bool,
    pub analyst_mode: String,
    pub updated_at_utc: String,
    pub fear_greed: Option<FearGreedReading>,
    pub headlines: Vec<NewsHeadline>,
    pub recent_decisions: Vec<AgentDecisionRecord>,
    last_steer_at: Option<Instant>,
    manual_pause_until: Option<Instant>,
    pub min_steer_cooldown: Duration,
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
            last_steer_at: None,
            manual_pause_until: None,
            min_steer_cooldown: DEFAULT_STEER_COOLDOWN,
        }
    }

    pub fn update_intel(
        &mut self,
        fear_greed: Option<FearGreedReading>,
        headlines: Vec<NewsHeadline>,
        now_utc: String,
    ) {
        if fear_greed.is_some() {
            self.fear_greed = fear_greed;
        }
        if !headlines.is_empty() {
            self.headlines = headlines;
            self.headlines.truncate(MAX_HEADLINES);
        }
        self.updated_at_utc = now_utc;
    }

    /// Record an external manual strategy change so auto-steer steps back for
    /// 30 minutes instead of immediately overwriting the operator's choice.
    pub fn note_manual_override(&mut self, account: &str, strategy_id: &str, now_utc: String) {
        self.manual_pause_until = Some(Instant::now() + Duration::from_secs(1800));
        self.recent_decisions.insert(
            0,
            AgentDecisionRecord {
                timestamp_utc: now_utc,
                source: "Operator Override".to_owned(),
                market_bias: self.news_bias(),
                summary: format!(
                    "Operator manually assigned {strategy_id} to {account}; pausing auto-steer for 30m."
                ),
                news_takeaway: "Manual override respected.".to_owned(),
                regime_diagnosis: "Holding operator-selected posture.".to_owned(),
                reasoning_steps: vec![
                    format!("Operator switched {account} to {strategy_id}."),
                    "Auto-steer pauses for 30 minutes so manual selection is preserved.".to_owned(),
                ],
                recommended_slot_a: strategy_id.to_owned(),
                recommended_slot_b: strategy_id.to_owned(),
                action_taken: format!("Manual override on {account} -> {strategy_id}"),
            },
        );
        self.recent_decisions.truncate(MAX_DECISIONS);
    }

    #[must_use]
    pub fn news_bias(&self) -> String {
        let bull = self
            .headlines
            .iter()
            .filter(|h| h.sentiment == "bullish")
            .count();
        let bear = self
            .headlines
            .iter()
            .filter(|h| h.sentiment == "bearish")
            .count();
        let net = bull as isize - bear as isize;
        if net >= 2 {
            "Bullish".to_owned()
        } else if net <= -2 {
            "Bearish".to_owned()
        } else {
            "Mixed / Neutral".to_owned()
        }
    }

    /// Evaluate current market regimes, indicators, and news/sentiment, returning
    /// the decision trace plus `Some((slot_a, slot_b))` when autonomous steering
    /// should update the active strategies.
    pub fn evaluate(
        &mut self,
        markets: &[MarketTelemetry],
        active_a: &str,
        active_b: &str,
        now_utc: String,
        allow_steer_now: bool,
    ) -> (AgentDecisionRecord, Option<(String, String)>) {
        let total = markets.len();
        let mut trend_count = 0usize;
        let mut range_count = 0usize;
        let mut chaos_illiquid = 0usize;
        let mut adx_vals = Vec::new();
        let mut rsi_vals = Vec::new();

        for m in markets {
            match m.regime {
                Some(Regime::Trend) => trend_count += 1,
                Some(Regime::Range) => range_count += 1,
                Some(Regime::Chaos | Regime::Illiquid | Regime::Stale) => chaos_illiquid += 1,
                None => {}
            }
            if let Some(a) = m.adx.as_deref().and_then(|s| Decimal::from_str(s).ok()) {
                adx_vals.push(a);
            }
            if let Some(r) = m.rsi.as_deref().and_then(|s| Decimal::from_str(s).ok()) {
                rsi_vals.push(r);
            }
        }

        let avg_adx = avg_decimal_text(&adx_vals);
        let avg_rsi = avg_decimal_text(&rsi_vals);

        let bull = self
            .headlines
            .iter()
            .filter(|h| h.sentiment == "bullish")
            .count();
        let bear = self
            .headlines
            .iter()
            .filter(|h| h.sentiment == "bearish")
            .count();
        let net_news = bull as isize - bear as isize;
        let fng_val = self.fear_greed.as_ref().map(|f| f.value);
        let fng_text = self.fear_greed.as_ref().map_or_else(
            || "Fear & Greed unavailable".to_owned(),
            |f| format!("Fear & Greed {}/100 ({})", f.value, f.classification),
        );
        let news_takeaway = if self.headlines.is_empty() {
            format!("{fng_text}; awaiting live RSS headlines.")
        } else {
            format!(
                "{fng_text}; {} headlines ({bull} bullish, {bear} bearish).",
                self.headlines.len()
            )
        };

        let regime_diagnosis = format!(
            "{trend_count}/{total} Trend, {range_count}/{total} Range, {chaos_illiquid}/{total} Chaos/Illiquid | avg ADX {avg_adx}, avg RSI {avg_rsi}"
        );

        let bearish_shock = net_news <= -4 && fng_val.is_some_and(|v| v <= 15);
        let (rec_a, rec_b, posture_reason) = if total > 0 && chaos_illiquid * 2 >= total {
            (
                "paused".to_owned(),
                "paused".to_owned(),
                "Majority of pairs are Chaos/Illiquid -> pausing new entries while protective stops stay active.".to_owned(),
            )
        } else if bearish_shock {
            (
                "trend_breakout".to_owned(),
                "paused".to_owned(),
                "Severe bearish headline cluster + extreme fear -> pausing Slot B dips and keeping Slot A selective.".to_owned(),
            )
        } else if trend_count > range_count && trend_count >= 1 {
            (
                "trend_breakout".to_owned(),
                "ema_momentum".to_owned(),
                "Trend regime dominates -> pairing 1h/4h Trend Breakout (Slot A) with active 5m EMA Momentum (Slot B).".to_owned(),
            )
        } else if range_count > trend_count && range_count >= 1 {
            (
                "volatility_squeeze".to_owned(),
                "range_mean_reversion".to_owned(),
                "Range regime dominates -> pairing Volatility Squeeze breakouts (Slot A) with Range Mean Reversion dips (Slot B).".to_owned(),
            )
        } else {
            (
                "trend_breakout".to_owned(),
                "range_mean_reversion".to_owned(),
                "Mixed/balanced tape -> keeping dual-regime coverage with Trend Breakout (Slot A) and Range Mean Reversion (Slot B).".to_owned(),
            )
        };

        let cooldown_active = self
            .last_steer_at
            .is_some_and(|t| t.elapsed() < self.min_steer_cooldown);
        let manual_paused = self
            .manual_pause_until
            .is_some_and(|until| Instant::now() < until);
        let needs_change = rec_a != active_a || rec_b != active_b;

        let (action_taken, steer_target) = if !needs_change {
            (
                "Keeping current slots (already aligned with thesis)".to_owned(),
                None,
            )
        } else if !self.auto_steer_enabled {
            ("Advisory only (Auto-Steer OFF)".to_owned(), None)
        } else if manual_paused {
            (
                "Holding (30m manual override pause active)".to_owned(),
                None,
            )
        } else if !allow_steer_now || cooldown_active {
            ("Holding (10m steering cooldown active)".to_owned(), None)
        } else {
            self.last_steer_at = Some(Instant::now());
            (
                format!("Auto-steered -> Slot A: {rec_a}, Slot B: {rec_b}"),
                Some((rec_a.clone(), rec_b.clone())),
            )
        };

        let reasoning_steps = vec![
            format!("1. Macro & News: {news_takeaway}"),
            format!("2. Tape & Indicators: {regime_diagnosis}"),
            format!("3. Strategy Allocation: {posture_reason}"),
            format!(
                "4. Risk & Execution: Engine limits (£500/pos, £1,000 gross cap, cost gate, kill switch) enforced. {action_taken}."
            ),
        ];

        let record = AgentDecisionRecord {
            timestamp_utc: now_utc.clone(),
            source: self.analyst_mode.clone(),
            market_bias: self.news_bias(),
            summary: posture_reason,
            news_takeaway,
            regime_diagnosis,
            reasoning_steps,
            recommended_slot_a: rec_a,
            recommended_slot_b: rec_b,
            action_taken,
        };
        self.updated_at_utc = now_utc;
        self.recent_decisions.insert(0, record.clone());
        self.recent_decisions.truncate(MAX_DECISIONS);
        (record, steer_target)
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
        }
    }
}

fn avg_decimal_text(values: &[Decimal]) -> String {
    if values.is_empty() {
        return "-".to_owned();
    }
    let sum: Decimal = values.iter().copied().sum();
    let avg = sum / Decimal::from(values.len() as u64);
    avg.round_dp(1).normalize().to_string()
}
