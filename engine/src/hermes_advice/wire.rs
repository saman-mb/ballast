use super::*;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Source {
    Hermes,
}
#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Symbol {
    Synthetic,
}
#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Bar {
    Minute,
}
#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Regime {
    Trend,
    Range,
    Unknown,
}
#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Rationale {
    Context,
    Calendar,
}
#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Action {
    Trend,
    Range,
    Hold,
    Neutral,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Hash32(Hash);
impl Serialize for Hash32 {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        use std::fmt::Write;
        let mut hex = String::with_capacity(64);
        for byte in self.0 {
            write!(hex, "{byte:02x}").unwrap();
        }
        s.serialize_str(&hex)
    }
}
impl<'de> Deserialize<'de> for Hash32 {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let hex = String::deserialize(d)?;
        if hex.len() != 64
            || !hex
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        {
            return Err(serde::de::Error::custom("hash"));
        }
        let mut bytes = [0; 32];
        for (i, byte) in bytes.iter_mut().enumerate() {
            *byte = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).unwrap();
        }
        Ok(Self(bytes))
    }
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Stamp {
    observed_at: Time,
    published_at: Time,
    expires_at: Time,
    version: u64,
    source_hash: Hash32,
}
impl Stamp {
    fn timely(&self, received: Time, now: Time) -> bool {
        self.observed_at <= received && self.published_at <= received && now < self.expires_at
    }
}
#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Calendar {
    stamp: Stamp,
    origin: u64,
    event: u64,
    scheduled_at: Time,
}
#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Market {
    stamp: Stamp,
    symbol: Symbol,
    bar: Bar,
    feed: u64,
    regime: Regime,
    stale: bool,
    gap: bool,
}
#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Document {
    stamp: Stamp,
    origin: u64,
    feed: u64,
    updated_at: Time,
    document_id: u64,
    document_hash: Hash32,
    title_hash: Hash32,
}
#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Sentiment {
    document: Document,
    classifier_version: u64,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Message {
    schema: u8,
    #[serde(skip_serializing)]
    pub advice_id: u64,
    source: Source,
    model_version: u64,
    journal_id: u64,
    journal_hash: Hash32,
    pub observed_at: Time,
    published_at: Time,
    expires_at: Time,
    action: Action,
    rationale: Rationale,
    calendar: Calendar,
    market: Market,
    news: Vec<Document>,
    sentiment: Sentiment,
}

// Serde structs also accept positional arrays and enums can accept object forms.
// Check the original shape in addition to decoding directly into closed structs.
fn shape(v: &Value) -> bool {
    v.as_object().is_some_and(|o| {
        o.iter().all(|(key, v)| match key.as_str() {
            "news" => v.as_array().is_some_and(|a| a.iter().all(shape)),
            "calendar" | "market" | "sentiment" | "document" | "stamp" => shape(v),
            k if k.ends_with("_at") => v.as_str().is_some_and(|s| {
                DateTime::parse_from_rfc3339(s).is_ok()
                    && s.split_once('.')
                        .is_none_or(|(_, f)| f.bytes().take_while(u8::is_ascii_digit).count() <= 9)
            }),
            _ => !v.is_array() && !v.is_object(),
        })
    })
}

impl Message {
    pub fn decode(raw: &[u8]) -> Option<(Self, Hash)> {
        if raw.len() > MAX_BYTES {
            return None;
        }
        let m: Self = serde_json::from_slice(raw).ok()?;
        if m.schema != 1 || !shape(&serde_json::from_slice(raw).ok()?) {
            return None;
        }
        let mut canonical = serde_json::to_value(&m).ok()?;
        canonical.sort_all_objects();
        let digest = Sha256::digest(serde_json::to_vec(&canonical).ok()?).into();
        Some((m, digest))
    }

    pub fn assess(&self, received: Time, now: Time, journal: Journal) -> Class {
        if self.observed_at > received
            || self.published_at > received
            || now >= self.expires_at
            || self.market.stale
            || !self.market.stamp.timely(received, now)
            || !self.calendar.stamp.timely(received, now)
            || self.news.iter().chain([&self.sentiment.document]).any(|d| {
                !d.stamp.timely(received, now)
                    || d.updated_at > received
                    || d.updated_at < d.stamp.published_at
            })
        {
            Class::S
        } else if self.market.gap || journal != (self.journal_id, self.journal_hash.0) {
            Class::P
        } else {
            Class::V
        }
    }

    pub fn target(&self) -> Option<Target> {
        match self.action {
            Action::Trend => Some(Target::Trend),
            Action::Range => Some(Target::Range),
            Action::Hold => Some(Target::Paused),
            Action::Neutral => None,
        }
    }

    pub fn origins(&self) -> usize {
        let mut titles = BTreeSet::new();
        self.news
            .iter()
            .chain([&self.sentiment.document])
            .filter(|d| titles.insert((d.origin, d.title_hash)))
            .map(|d| d.origin)
            .collect::<BTreeSet<_>>()
            .len()
    }
}

// A unique numeric identifier can veto a replay even on an invalid body.
// Never use this path for canonicalization, selection or consumption.
pub(super) fn identity(raw: &[u8]) -> Option<u64> {
    #[derive(Deserialize)]
    struct Identity {
        advice_id: u64,
    }
    if raw.len() > MAX_BYTES || raw.iter().find(|b| !b.is_ascii_whitespace()) != Some(&b'{') {
        return None;
    }
    serde_json::from_slice::<Identity>(raw)
        .ok()
        .map(|v| v.advice_id)
}
