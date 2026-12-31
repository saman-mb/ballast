//! Calendar windows only. No announcement outcome is inferred from its date.
use super::Provenance;
use chrono::{DateTime, Duration, NaiveDate, Utc};
use chrono_tz::{America::New_York, Europe::London};
use serde::Deserialize;
use std::sync::LazyLock;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Calendar {
    observed_at_utc: DateTime<Utc>,
    expires_at_utc: DateTime<Utc>,
    fed: Vec<NaiveDate>,
    boe: Vec<NaiveDate>,
    jobs: Vec<NaiveDate>,
    cpi: Vec<NaiveDate>,
}

pub(super) fn window(now: DateTime<Utc>) -> Option<Provenance> {
    static CALENDAR: LazyLock<Option<Calendar>> = LazyLock::new(|| {
        serde_yaml::from_str(include_str!("../../../config/macro-calendar.yaml")).ok()
    });
    let c = CALENDAR.as_ref()?;
    if !(c.observed_at_utc..c.expires_at_utc).contains(&now) {
        return None;
    }
    let half = Duration::minutes(30);
    for (source, dates, zone, hour, min) in [
        ("Fed", &c.fed, New_York, 14, 0),
        ("BoE", &c.boe, London, 12, 0),
        ("BLS jobs", &c.jobs, New_York, 8, 30),
        ("BLS CPI", &c.cpi, New_York, 8, 30),
    ] {
        let date = now.with_timezone(&zone).date_naive();
        if !dates.contains(&date) {
            continue;
        }
        let event = date
            .and_hms_opt(hour, min, 0)?
            .and_local_timezone(zone)
            .single()?
            .to_utc();
        if (event - half..event + half).contains(&now) {
            return Some(Provenance {
                source: source.into(),
                observed_at_utc: c.observed_at_utc,
                published_at_utc: None,
                scheduled_at_utc: Some(event),
                expires_at_utc: (event + half).min(c.expires_at_utc),
            });
        }
    }
    None
}
