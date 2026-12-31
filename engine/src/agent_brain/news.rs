use super::{AgentBrain, Provenance};
use crate::agent_client::bounded_text;
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

const MAX_HEADLINES: usize = 16;
const MAX_FEED_BYTES: usize = 512 * 1024;

fn safe(text: &str, max: usize) -> bool {
    !text.trim().is_empty()
        && text.len() <= max
        && !text.chars().any(|c| {
            c.is_control() || matches!(c,'<'|'>'|'\u{202a}'..='\u{202e}'|'\u{2066}'..='\u{2069}')
        })
}

fn timestamp(raw: &str) -> Option<DateTime<Utc>> {
    raw.parse()
        .ok()
        .or_else(|| DateTime::parse_from_rfc2822(raw).ok().map(|t| t.to_utc()))
}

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
    let words: Vec<_> = lower.split(|c: char| !c.is_ascii_alphanumeric()).collect();
    let mut symbols = Vec::new();
    if lower.contains("bitcoin") || words.contains(&"btc") {
        symbols.push("BTC".to_owned());
    }
    if lower.contains("ethereum") || words.contains(&"eth") {
        symbols.push("ETH".to_owned());
    }
    if lower.contains("solana") || words.contains(&"sol") {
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

    let bull_hits = BULLISH.iter().filter(|w| words.contains(w)).count();
    let bear_hits = BEARISH.iter().filter(|w| words.contains(w)).count();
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
    if xml.len() > MAX_FEED_BYTES || !safe(source, 40) {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut rest = xml;
    while out.len() < max_items.min(MAX_HEADLINES) {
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
        if !safe(&title, 240) {
            continue;
        }
        let Some(published_utc) = extract_xml_tag(block, "pubDate")
            .and_then(|raw| timestamp(&raw))
            .map(|t| t.to_rfc3339())
        else {
            continue;
        };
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
    if body.len() > 8192 {
        return None;
    }
    let val: serde_json::Value = serde_json::from_str(body).ok()?;
    let item = val.get("data")?.as_array()?.first()?;
    let value_str = item.get("value")?.as_str()?;
    let value: u8 = value_str.trim().parse().ok()?;
    let classification = item
        .get("value_classification")
        .and_then(|v| v.as_str())
        .unwrap_or("Unknown")
        .to_owned();
    if value > 100 || !safe(&classification, 32) {
        return None;
    }
    let updated_utc =
        DateTime::from_timestamp(item.get("timestamp")?.as_str()?.parse().ok()?, 0)?.to_rfc3339();
    Some(FearGreedReading {
        value,
        classification,
        updated_utc,
    })
}

/// Bounded, independent keyless feeds. An unavailable feed contributes no evidence.
pub async fn fetch_public_market_intel() -> (Option<FearGreedReading>, Vec<NewsHeadline>) {
    let Ok(client) = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(5))
        .redirect(reqwest::redirect::Policy::none())
        .user_agent("ballast/0.1")
        .build()
    else {
        return (None, Vec::new());
    };
    let get = |url: &'static str, limit| {
        let request = client.get(url);
        async move { bounded_text(request.send().await.ok()?, limit).await }
    };
    let (fear, desk, telegraph) = tokio::join!(
        get("https://api.alternative.me/fng/?limit=1", 8192),
        get(
            "https://www.coindesk.com/arc/outboundfeeds/rss/",
            MAX_FEED_BYTES
        ),
        get("https://cointelegraph.com/rss", MAX_FEED_BYTES)
    );
    let mut news = parse_rss_headlines(&desk.unwrap_or_default(), "CoinDesk", 8);
    news.extend(parse_rss_headlines(
        &telegraph.unwrap_or_default(),
        "Cointelegraph",
        8,
    ));
    (fear.as_deref().and_then(parse_fear_greed_json), news)
}

impl AgentBrain {
    pub fn update_intel(
        &mut self,
        fear: Option<FearGreedReading>,
        headlines: Vec<NewsHeadline>,
        now_utc: String,
    ) {
        let Some(now) = timestamp(&now_utc) else {
            return;
        };
        if self.intel_at.is_some_and(|t| t >= now) {
            return;
        }
        let mut seen = HashSet::new();
        self.headlines = headlines
            .into_iter()
            .take(MAX_HEADLINES)
            .filter_map(|mut h| {
                if !safe(&h.title, 240) || !safe(&h.source, 40) {
                    return None;
                }
                let published = timestamp(&h.published_utc)?;
                if !(published..published.checked_add_signed(Duration::hours(6))?).contains(&now) {
                    return None;
                }
                h.title = h.title.split_whitespace().collect::<Vec<_>>().join(" ");
                if !seen.insert(h.title.to_lowercase()) {
                    return None;
                }
                let (symbols, sentiment) = classify_headline(&h.title);
                h.published_utc = published.to_rfc3339();
                h.symbols = symbols;
                h.sentiment = sentiment.into();
                Some(h)
            })
            .collect();
        self.fear_greed = fear.filter(|f| {
            f.value <= 100
                && safe(&f.classification, 32)
                && timestamp(&f.updated_utc)
                    .is_some_and(|t| t <= now && now - t < Duration::hours(30))
        });
        self.intel_at = Some(now);
        self.updated_at_utc = now_utc;
    }

    pub(super) fn news_inputs(&mut self, now: DateTime<Utc>) -> Vec<Provenance> {
        let observed = self.intel_at.unwrap_or(DateTime::UNIX_EPOCH);
        let evidence = |source: &str, raw: &str, ttl| {
            let published = timestamp(raw)?;
            let expires = (published.checked_add_signed(ttl)?)
                .min(observed.checked_add_signed(Duration::minutes(15))?);
            (published <= observed && (observed..expires).contains(&now)).then(|| Provenance {
                source: source.to_owned(),
                published_at_utc: Some(published),
                observed_at_utc: observed,
                scheduled_at_utc: None,
                expires_at_utc: expires,
            })
        };
        let mut inputs = Vec::new();
        self.headlines.retain(|h| {
            if let Some(item) = evidence(&h.source, &h.published_utc, Duration::hours(6)) {
                inputs.push(item);
                true
            } else {
                false
            }
        });
        if let Some(reading) = self.fear_greed.as_ref() {
            if let Some(item) =
                evidence("Alternative.me", &reading.updated_utc, Duration::hours(30))
            {
                inputs.push(item)
            } else {
                self.fear_greed = None;
            }
        }
        inputs
    }
}
