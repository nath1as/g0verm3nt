//! Where telemetry lives: a History the daemon owns inside the tenant's aeXistence store.
//!
//! The store is a tiny key-value interface so the recorder can be tested with an in-memory
//! store and with injected failures. The real one ([`SharedBackend<AexBackend>`]) writes to a
//! History that is not a shard: it cannot be mounted, listed, recalled or materialised.
//!
//! # Layout (all values are JSON of numbers and names)
//!
//! | key | value |
//! |---|---|
//! | `meta/schema` | the sentinel [`SCHEMA_SENTINEL`] |
//! | `raw/call/<ts_ms:016>/<boot:08x><n:06>` | [`CallRecord`](super::agg::CallRecord) |
//! | `raw/tool/...`, `raw/turn/...` | [`ToolRecord`](super::agg::ToolRecord), [`TurnRecord`](super::agg::TurnRecord) |
//! | `roll/h/<day:07>/<hour:02>` | hourly [`Agg`](super::agg::Agg) (UTC; `day` = days since the epoch) |
//! | `roll/d/<day:07>` | daily [`Agg`](super::agg::Agg) |
//! | `cal/<model>` | calibration of characters per token: `{chars, tokens}` |
//!
//! Raw records older than the retention (90 days by default) are ejected from the History's
//! present; roll-ups are never removed. The History is append-only by design, so the ejected
//! raw records stay in its files on disk until the storage engine can compact a History.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use agd_aex::AexBackend;

use crate::engine::SharedBackend;

/// First fact of the telemetry History; lets a test find the History's files on disk.
pub const SCHEMA_SENTINEL: &str = "agd-telemetry-history-v1";

pub const MS_PER_HOUR: u64 = 3_600_000;
pub const MS_PER_DAY: u64 = 86_400_000;

/// The fixed-width key of an hourly roll-up.
pub fn hour_key(hour_start_ms: u64) -> String {
    let day = hour_start_ms / MS_PER_DAY;
    let hour = (hour_start_ms % MS_PER_DAY) / MS_PER_HOUR;
    format!("roll/h/{day:07}/{hour:02}")
}

/// The prefix of all hourly roll-ups of the day `day_index`.
pub fn hour_day_prefix(day_index: u64) -> String {
    format!("roll/h/{day_index:07}/")
}

pub fn day_key(day_start_ms: u64) -> String {
    format!("roll/d/{:07}", day_start_ms / MS_PER_DAY)
}

/// The start of the hour that an hourly-roll-up key names.
pub fn hour_start_of_key(key: &str) -> Option<u64> {
    let rest = key.strip_prefix("roll/h/")?;
    let (day, hour) = rest.split_once('/')?;
    Some(day.parse::<u64>().ok()? * MS_PER_DAY + hour.parse::<u64>().ok()? * MS_PER_HOUR)
}

/// Key-value access to the telemetry History. Errors are plain strings: they are counted and
/// never shown (a store error may name a path).
pub trait TelemetryStore: Send + Sync {
    /// Write (replace) facts in one change.
    fn put(&self, facts: &[(String, Vec<u8>)]) -> Result<(), String>;
    /// Facts under `prefix`, oldest first; with `newest`, the newest `limit` of them.
    fn scan(&self, prefix: &str, limit: usize, newest: bool) -> Result<Vec<(String, Vec<u8>)>, String>;
    /// Remove the facts with `lo <= key < hi` from the readable present.
    fn eject_range(&self, lo: &str, hi: &str) -> Result<(), String>;
}

impl TelemetryStore for SharedBackend<AexBackend> {
    fn put(&self, facts: &[(String, Vec<u8>)]) -> Result<(), String> {
        let g = self.0.lock().unwrap_or_else(|e| e.into_inner());
        g.telemetry_put(facts).map_err(|e| e.to_string())
    }

    fn scan(&self, prefix: &str, limit: usize, newest: bool) -> Result<Vec<(String, Vec<u8>)>, String> {
        let g = self.0.lock().unwrap_or_else(|e| e.into_inner());
        g.telemetry_scan(prefix, limit, newest).map_err(|e| e.to_string())
    }

    fn eject_range(&self, lo: &str, hi: &str) -> Result<(), String> {
        let g = self.0.lock().unwrap_or_else(|e| e.into_inner());
        g.telemetry_eject_range(lo, hi).map_err(|e| e.to_string())
    }
}

/// In-memory store, with optional failure injection. Used by tests and as a fallback.
#[derive(Default)]
pub struct MemoryStore {
    facts: Mutex<BTreeMap<String, Vec<u8>>>,
    /// Make every operation fail while true.
    pub fail: AtomicBool,
}

impl MemoryStore {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn set_failing(&self, fail: bool) {
        self.fail.store(fail, Ordering::SeqCst);
    }

    /// Every stored key and value, for content checks.
    pub fn snapshot(&self) -> BTreeMap<String, Vec<u8>> {
        self.facts.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn check(&self) -> Result<(), String> {
        if self.fail.load(Ordering::SeqCst) {
            Err("injected failure".into())
        } else {
            Ok(())
        }
    }
}

impl TelemetryStore for MemoryStore {
    fn put(&self, facts: &[(String, Vec<u8>)]) -> Result<(), String> {
        self.check()?;
        let mut g = self.facts.lock().unwrap_or_else(|e| e.into_inner());
        for (k, v) in facts {
            g.insert(k.clone(), v.clone());
        }
        Ok(())
    }

    fn scan(&self, prefix: &str, limit: usize, newest: bool) -> Result<Vec<(String, Vec<u8>)>, String> {
        self.check()?;
        let g = self.facts.lock().unwrap_or_else(|e| e.into_inner());
        let mut v: Vec<(String, Vec<u8>)> = g
            .range(prefix.to_string()..)
            .take_while(|(k, _)| k.starts_with(prefix))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        if v.len() > limit {
            if newest {
                v.drain(..v.len() - limit);
            } else {
                v.truncate(limit);
            }
        }
        Ok(v)
    }

    fn eject_range(&self, lo: &str, hi: &str) -> Result<(), String> {
        self.check()?;
        let mut g = self.facts.lock().unwrap_or_else(|e| e.into_inner());
        let doomed: Vec<String> = g.range(lo.to_string()..hi.to_string()).map(|(k, _)| k.clone()).collect();
        for k in doomed {
            g.remove(&k);
        }
        Ok(())
    }
}

impl TelemetryStore for Arc<MemoryStore> {
    fn put(&self, facts: &[(String, Vec<u8>)]) -> Result<(), String> {
        (**self).put(facts)
    }
    fn scan(&self, prefix: &str, limit: usize, newest: bool) -> Result<Vec<(String, Vec<u8>)>, String> {
        (**self).scan(prefix, limit, newest)
    }
    fn eject_range(&self, lo: &str, hi: &str) -> Result<(), String> {
        (**self).eject_range(lo, hi)
    }
}
