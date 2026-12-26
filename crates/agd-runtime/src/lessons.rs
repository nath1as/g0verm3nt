//! Closed-loop drift-checked failure→fix memory (`aeXistence` derived notes) &
//! taint-quarantined verified trace export for self-training.
//!
//! Lessons are written via [`ContinuumBackend::put_derived`] (`from: lesson.paths`) so
//! `aeXistence`'s `Present::why_not_open` automatically invalidates any lesson the moment
//! an underlying source file changes on disk.

use std::collections::HashSet;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;

use agd_core::backend::ContinuumBackend;
use agd_core::schema::{Prop, Result, ShardId, TaintLevel};
use serde::{Deserialize, Serialize};

pub const LESSON_PREFIX: &str = "lessons/";
const MAX_LESSONS_BLOCK_BYTES: usize = 1_200;

/// A verified `(error_signature -> root_cause -> fix_recipe)` lesson bound to source paths.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerifiedLesson {
    pub id: String,
    pub error_signature: String,
    pub root_cause: String,
    pub fix_recipe: String,
    pub paths: Vec<String>,
    pub created_ms: u64,
}

/// Verified trace record appended strictly for trusted/local passed recoveries.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerifiedTrainingTrace {
    pub task: String,
    pub fix_summary: String,
    pub paths: Vec<String>,
    pub oracle_passed: bool,
    pub taint: TaintLevel,
    pub timestamp_ms: u64,
}

/// Persist a verified lesson derived from `lesson.paths` so drift automatically invalidates it.
pub fn record_verified_lesson(
    backend: &mut impl ContinuumBackend,
    shard: &ShardId,
    lesson: &VerifiedLesson,
) -> Result<String> {
    let key = format!("{LESSON_PREFIX}{}", lesson.id);
    let bytes = serde_json::to_vec(lesson)?;
    if lesson.paths.is_empty() {
        backend.put_in_place(shard, &key, Prop::Json, &bytes)?;
    } else {
        backend.put_derived(shard, &key, Prop::Json, &bytes, &lesson.paths)?;
    }
    Ok(key)
}

fn tokenize(text: &str) -> HashSet<String> {
    text.to_ascii_lowercase()
        .split(|c: char| !c.is_alphanumeric() && c != '_')
        .filter(|w| w.len() >= 3)
        .map(ToOwned::to_owned)
        .collect()
}

/// Retrieve up to `limit` non-stale verified lessons matching `query`.
///
/// Any lesson flagged by `backend.stale_notes(shard)` (`aeXistence` `why_not_open`) is
/// excluded immediately so outdated lessons never mislead the model.
pub fn retrieve_fresh_lessons(
    backend: &impl ContinuumBackend,
    shard: &ShardId,
    query: &str,
    limit: usize,
) -> Result<Vec<VerifiedLesson>> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    let stale_keys: HashSet<String> = backend
        .stale_notes(shard)?
        .into_iter()
        .map(|n| n.key)
        .collect();
    let facts = backend.list_prefix(shard, LESSON_PREFIX, 128)?;
    let q_toks = tokenize(query);
    if q_toks.is_empty() {
        return Ok(Vec::new());
    }
    let mut scored: Vec<(usize, u64, VerifiedLesson)> = Vec::new();
    for fact in facts {
        if stale_keys.contains(&fact.key) || fact.prop != Prop::Json {
            continue;
        }
        let Ok(lesson) = serde_json::from_slice::<VerifiedLesson>(&fact.value) else {
            continue;
        };
        let l_toks = tokenize(&format!(
            "{} {} {} {}",
            lesson.error_signature,
            lesson.root_cause,
            lesson.fix_recipe,
            lesson.paths.join(" ")
        ));
        let overlap = q_toks.intersection(&l_toks).count();
        if overlap > 0 {
            scored.push((overlap, lesson.created_ms, lesson));
        }
    }
    scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
    Ok(scored.into_iter().take(limit).map(|(_, _, l)| l).collect())
}

/// Format fresh verified lessons into a compact pre-turn XML block (`<= 1,200` bytes).
pub fn format_lessons_block(lessons: &[VerifiedLesson]) -> Option<String> {
    if lessons.is_empty() {
        return None;
    }
    let mut out = String::from("<aessence_verified_lessons>\n");
    for l in lessons {
        let entry = format!(
            "- sig=\"{}\" cause=\"{}\" fix=\"{}\" files=\"{}\"\n",
            l.error_signature,
            l.root_cause,
            l.fix_recipe,
            l.paths.join(",")
        );
        if out.len() + entry.len() + 30 > MAX_LESSONS_BLOCK_BYTES {
            break;
        }
        out.push_str(&entry);
    }
    out.push_str("</aessence_verified_lessons>");
    Some(out)
}

/// Append a verified self-training trace strictly when trusted/local and oracle-passed.
pub fn append_verified_training_trace(
    path: &Path,
    trace: &VerifiedTrainingTrace,
) -> std::io::Result<bool> {
    if trace.taint > TaintLevel::LocalRepo || !trace.oracle_passed {
        return Ok(false);
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut file = OpenOptions::new().create(true).append(true).open(path)?;
    let line = serde_json::to_string(trace)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    writeln!(file, "{line}")?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use agd_core::backend::StaleNote;
    use agd_core::InMemoryBackend;

    struct DriftMockBackend {
        inner: InMemoryBackend,
        stale_keys: Vec<String>,
    }

    impl ContinuumBackend for DriftMockBackend {
        fn put_in_place(&mut self, s: &ShardId, k: &str, p: Prop, v: &[u8]) -> Result<u64> {
            self.inner.put_in_place(s, k, p, v)
        }
        fn append(&mut self, s: &ShardId, k: &str, p: Prop, v: &[u8]) -> Result<u64> {
            self.inner.append(s, k, p, v)
        }
        fn put_derived(
            &mut self,
            s: &ShardId,
            k: &str,
            p: Prop,
            v: &[u8],
            from: &[String],
        ) -> Result<u64> {
            self.inner.put_derived(s, k, p, v, from)
        }
        fn stale_notes(&self, _s: &ShardId) -> Result<Vec<StaleNote>> {
            Ok(self
                .stale_keys
                .iter()
                .map(|k| StaleNote {
                    key: k.clone(),
                    prop: Prop::Json,
                    changed: "src/lib.rs".into(),
                })
                .collect())
        }
        fn get(&self, s: &ShardId, k: &str, p: &Prop) -> Result<Option<agd_core::backend::StoredFact>> {
            self.inner.get(s, k, p)
        }
        fn eject(&mut self, s: &ShardId, k: &str, p: &Prop) -> Result<u64> {
            self.inner.eject(s, k, p)
        }
        fn list_prefix(&self, s: &ShardId, pref: &str, lim: usize) -> Result<Vec<agd_core::backend::StoredFact>> {
            self.inner.list_prefix(s, pref, lim)
        }
        fn list_prefix_rev(&self, s: &ShardId, pref: &str, lim: usize) -> Result<Vec<agd_core::backend::StoredFact>> {
            self.inner.list_prefix_rev(s, pref, lim)
        }
        fn head_time(&self, s: &ShardId) -> Result<u64> {
            self.inner.head_time(s)
        }
        fn mount(
            &mut self,
            p: &ShardId,
            n: &str,
            t: &ShardId,
            at: u64,
            pinned: bool,
        ) -> Result<u64> {
            self.inner.mount(p, n, t, at, pinned)
        }
        fn unmount(&mut self, p: &ShardId, n: &str) -> Result<u64> {
            self.inner.unmount(p, n)
        }
        fn refresh_mount(&mut self, p: &ShardId, n: &str) -> Result<u64> {
            self.inner.refresh_mount(p, n)
        }
        fn mounts(&self, p: &ShardId) -> Result<Vec<agd_core::backend::MountRecord>> {
            self.inner.mounts(p)
        }
        fn known_shards(&self) -> Result<Vec<ShardId>> {
            self.inner.known_shards()
        }
        fn recall_similar(
            &self,
            q: &str,
            scope: Option<&ShardId>,
            lim: usize,
        ) -> Result<Vec<agd_core::backend::RecallHit>> {
            self.inner.recall_similar(q, scope, lim)
        }
    }

    #[test]
    fn lessons_retrieve_when_fresh_and_drop_when_source_drifts() {
        let mut backend = DriftMockBackend {
            inner: InMemoryBackend::new(),
            stale_keys: Vec::new(),
        };
        let lesson = VerifiedLesson {
            id: "e0308-lib".into(),
            error_signature: "error[E0308] mismatched types".into(),
            root_cause: "expected owned String".into(),
            fix_recipe: "call .to_string() on borrowed slice".into(),
            paths: vec!["src/lib.rs".into()],
            created_ms: 42,
        };
        let key = record_verified_lesson(&mut backend, &ShardId::Continuum, &lesson).unwrap();
        let fresh = retrieve_fresh_lessons(&backend, &ShardId::Continuum, "fix E0308 in src/lib.rs", 3).unwrap();
        assert_eq!(fresh.len(), 1);
        let block = format_lessons_block(&fresh).unwrap();
        assert!(block.contains("<aessence_verified_lessons>"));
        assert!(block.contains("error[E0308]"));

        // Mark derived note stale (simulating aeXistence why_not_open after src/lib.rs changes).
        backend.stale_keys.push(key);
        let after_drift = retrieve_fresh_lessons(&backend, &ShardId::Continuum, "fix E0308 in src/lib.rs", 3).unwrap();
        assert!(after_drift.is_empty(), "stale lessons must be excluded automatically");
    }

    #[test]
    fn training_trace_export_quarantines_untrusted_and_failed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("verified_train.jsonl");
        let bad_taint = VerifiedTrainingTrace {
            task: "x".into(),
            fix_summary: "y".into(),
            paths: vec![],
            oracle_passed: true,
            taint: TaintLevel::UntrustedExternal,
            timestamp_ms: 1,
        };
        let bad_oracle = VerifiedTrainingTrace {
            oracle_passed: false,
            taint: TaintLevel::LocalRepo,
            ..bad_taint.clone()
        };
        let good = VerifiedTrainingTrace {
            oracle_passed: true,
            taint: TaintLevel::LocalRepo,
            ..bad_taint.clone()
        };
        assert!(!append_verified_training_trace(&path, &bad_taint).unwrap());
        assert!(!append_verified_training_trace(&path, &bad_oracle).unwrap());
        assert!(append_verified_training_trace(&path, &good).unwrap());
        let contents = fs::read_to_string(&path).unwrap();
        assert_eq!(contents.lines().count(), 1);
    }
}
