//! Versioned, atomic, shadow-only operator state. The CLI and daemon share the same lock.
use super::ShadowRecommendation;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    time::Duration,
};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Change {
    at: DateTime<Utc>,
    a: String,
    b: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct State {
    version: u8,
    pub enabled: bool,
    pub manual_pause_until_utc: DateTime<Utc>,
    changes: BTreeMap<String, Change>,
}

impl Default for State {
    fn default() -> Self {
        Self {
            version: 2,
            enabled: false,
            manual_pause_until_utc: DateTime::UNIX_EPOCH,
            changes: BTreeMap::new(),
        }
    }
}

impl State {
    pub fn gate(&mut self, rec: &mut ShadowRecommendation, cooldown: Duration) {
        let now = rec.decided_at_utc;
        if !self.enabled || now < self.manual_pause_until_utc {
            rec.enabled = false;
        }
        if !rec.enabled {
            return;
        }
        if let Some(last) = self.changes.get(&rec.cohort) {
            if last.at > now {
                rec.enabled = false;
                rec.reason = "Clock moved backwards".into();
                return;
            }
            if last.a == rec.slot_a && last.b == rec.slot_b {
                return;
            }
            if (now - last.at).to_std().unwrap_or_default() < cooldown {
                rec.enabled = false;
                rec.reason = "Shadow change on cooldown".into();
                return;
            }
        }
        self.changes.insert(
            rec.cohort.clone(),
            Change {
                at: now,
                a: rec.slot_a.clone(),
                b: rec.slot_b.clone(),
            },
        );
    }
}

#[must_use]
pub fn autonomy_state_path(db: &Path) -> PathBuf {
    let mut os = db.as_os_str().to_owned();
    os.push(".autonomy.json");
    PathBuf::from(os)
}

pub(super) fn read(db: &Path) -> State {
    let mut bytes = Vec::new();
    File::open(autonomy_state_path(db))
        .and_then(|file| file.take(16385).read_to_end(&mut bytes))
        .ok()
        .filter(|len| *len <= 16384)
        .and_then(|_| serde_json::from_slice::<State>(&bytes).ok())
        .filter(|s| s.version == 2)
        .unwrap_or_default()
}

#[must_use]
pub fn load_autonomy_enabled(db: &Path) -> bool {
    read(db).enabled
}

/// Serialize read-modify-write across processes without blocking the market loop on a busy writer.
pub(super) fn edit(db: &Path, change: impl FnOnce(&mut State)) -> io::Result<State> {
    let path = autonomy_state_path(db);
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent)?;
    }
    let lock = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path.with_extension("lock"))?;
    lock.try_lock()?;
    let original = read(db);
    let mut next = original.clone();
    change(&mut next);
    if original != next || !path.exists() {
        let temp = path.with_extension(uuid::Uuid::new_v4().to_string());
        let mut file = File::create_new(&temp)?;
        let result = (|| {
            file.write_all(&serde_json::to_vec_pretty(&next)?)?;
            file.sync_all()?;
            fs::rename(&temp, &path)
        })();
        if result.is_err() {
            let _ = fs::remove_file(temp);
        }
        result?;
    }
    Ok(next)
}

pub fn save_autonomy_enabled(db: &Path, enabled: bool) -> Result<(), String> {
    edit(db, |state| state.enabled = enabled)
        .map(|_| ())
        .map_err(|e| e.to_string())
}
