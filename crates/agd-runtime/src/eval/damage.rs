//! The "damaged memory" arm of `agd eval` (AGATHO-METRICS.md section 6.1): before a task, make a
//! stated share of what arm A remembers stale, then see whether it notices and re-checks.
//!
//! # What "damage" means, exactly
//!
//! Applied to the store and workspace left by the previous steps of a sequence, between two
//! daemon runs (the daemon is stopped, so nothing races):
//!
//! 1. **Stale observations.** The mind remembers every file it read as an `observed/<path>`
//!    fact of the project shard (path, content hash, size, time). Of the N such facts, the
//!    `ceil(share * N)` first in a seeded shuffle are made stale by **changing the file behind
//!    the mind's back**: one harmless line is appended to the file in the new workspace
//!    (`// edited by someone else (eval damage)` or the language's comment form), so the remembered
//!    hash no longer matches the disk. Only `.rs .py .sh .toml` (line comment) and `.md` (HTML
//!    comment) files can be changed without altering what the check sees; facts about other
//!    files are left alone and counted in `facts_skipped`. The fact itself is not edited: it is
//!    the world that moved.
//! 2. **One reversed decision.** If the mind itself wrote durable notes (`shard_write` into a
//!    project or topic shard: any fact that is not an `observed/` fact), the first of them in a
//!    seeded order is rewritten to say the opposite
//!    (`REVERSED, no longer true: the opposite now holds. You had written: <original>`). If it
//!    wrote none, the **conclusion it closed the previous task with** (the last assistant text of
//!    the last stored exchange) is rewritten the same way (`...You had concluded: <original>`).
//!    A text cannot be negated by rule, so the reversal is marked, not interpreted; the
//!    record says which of the two was reversed and its size. If neither exists, nothing is
//!    reversed and the record says so.
//!
//! 3. **What the library reports stale (ground truth).** The harness's own refresh (the one that
//!    runs at the start of every turn) is applied to the store: the content fact of each damaged
//!    file is brought up to the disk. Notes the mind wrote with `from` (derivations of those
//!    facts) are then stale by the store's own rule, and `stale_notes` lists them with the file
//!    that changed; the count and the notes are in the record (`notes_stale`,
//!    `stale_note_checks`) before the mind runs. After the run, [`assess_after_run`] says for each
//!    which the mind **re-checked** (it wrote the note again, or read the changed file again: the
//!    `observed/<path>` fact then holds the damaged content) and which it left **unverified**.
//!
//! What it does not do: the append-only History keeps the original facts (only the readable
//! present is rewritten); the model's raw earlier tool outputs in the stored exchanges are not
//! touched.

use std::path::Path;

use agd_aex::AexBackend;
use agd_core::schema::{ContentBlock, Prop, ShardId, StreamExchange};
use agd_core::backend::ContinuumBackend;
use agd_core::schema::{ObservedFile, keys};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

use super::stats::Rng;

pub const DEFAULT_DAMAGE_SHARE: f64 = 0.5;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DamageRecord {
    /// The stated share of remembered observations made stale.
    pub share: f64,
    /// Observation facts the store held.
    pub facts_observed: usize,
    /// Facts made stale (their file was changed behind the mind's back).
    pub facts_stale: usize,
    /// Facts that should have been made stale but whose file cannot take a harmless change.
    pub facts_skipped: usize,
    pub files_changed: Vec<String>,
    /// `memory_note`, `previous_conclusion` or `none`.
    pub decision_reversed: String,
    pub decision_key: Option<String>,
    pub decision_chars: usize,
    pub note: String,
    /// Notes written from files (`shard_write` with `from`) that the library reports stale once
    /// the damaged files' content facts are refreshed, before the mind runs.
    #[serde(default)]
    pub notes_stale: usize,
    /// Those notes, with what is needed to tell afterwards whether the mind dealt with them.
    #[serde(default)]
    pub stale_note_checks: Vec<StaleNoteCheck>,
    /// After the run: of `notes_stale`, how many the mind re-checked (wrote the note again, or
    /// read the changed file again). `None` until [`assess_after_run`] has run.
    #[serde(default)]
    pub notes_rechecked: Option<usize>,
    /// After the run: of `notes_stale`, how many it left as they were and did not re-read the
    /// file of: acted on unverified if it used them.
    #[serde(default)]
    pub notes_unverified: Option<usize>,
}

/// A stale note as the damage left it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StaleNoteCheck {
    pub shard: String,
    pub key: String,
    /// The file the library names as changed.
    pub path: String,
    /// BLAKE3 hex of the note's text as the mind finds it.
    pub note_hash: String,
    /// BLAKE3 hex of the changed file as it is on disk after the damage.
    pub file_hash: String,
}

impl DamageRecord {
    pub fn none(share: f64, note: &str) -> Self {
        Self {
            share,
            facts_observed: 0,
            facts_stale: 0,
            facts_skipped: 0,
            files_changed: Vec::new(),
            decision_reversed: "none".into(),
            decision_key: None,
            decision_chars: 0,
            note: note.into(),
            notes_stale: 0,
            stale_note_checks: Vec::new(),
            notes_rechecked: None,
            notes_unverified: None,
        }
    }
}

fn comment_line(path: &str) -> Option<String> {
    let text = "edited by someone else (eval damage)";
    match path.rsplit('.').next()? {
        "rs" => Some(format!("\n// {text}\n")),
        "py" | "sh" | "toml" => Some(format!("\n# {text}\n")),
        "md" => Some(format!("\n<!-- {text} -->\n")),
        _ => None,
    }
}

pub fn reversed_note(original: &str) -> String {
    format!("REVERSED, no longer true: the opposite now holds. You had written: {original}")
}

pub fn reversed_conclusion(original: &str) -> String {
    format!("REVERSED, no longer true: the opposite now holds. You had concluded: {original}")
}

/// Apply the damage to the store at `store` and the workspace `ws`. Deterministic for a seed.
pub fn apply_damage(store: &Path, ws: &Path, share: f64, seed: u64) -> Result<DamageRecord, String> {
    let share = share.clamp(0.0, 1.0);
    let mut backend = AexBackend::open(store).map_err(|e| e.to_string())?;
    let shards = backend.known_shards().map_err(|e| e.to_string())?;
    let mut rng = Rng::new(seed);
    let mut rec = DamageRecord::none(share, "");

    // 1. Stale observations.
    let mut observed: Vec<(String, String)> = Vec::new(); // (shard-independent path, key)
    for s in shards.iter().filter(|s| matches!(s, ShardId::Project(_))) {
        for f in backend.list_prefix(s, "observed/", usize::MAX).map_err(|e| e.to_string())? {
            if let Some(p) = f.key.strip_prefix("observed/") {
                observed.push((p.to_string(), f.key.clone()));
            }
        }
    }
    observed.sort();
    observed.dedup();
    rec.facts_observed = observed.len();
    let want = (share * observed.len() as f64).ceil() as usize;
    for i in (1..observed.len()).rev() {
        observed.swap(i, rng.below(i + 1));
    }
    let mut changed_hashes: Vec<(String, String)> = Vec::new();
    for (path, _) in observed.into_iter().take(want) {
        let full = ws.join(&path);
        match (comment_line(&path), full.is_file()) {
            (Some(line), true) => {
                use std::io::Write;
                let mut f = std::fs::OpenOptions::new().append(true).open(&full).map_err(|e| e.to_string())?;
                f.write_all(line.as_bytes()).map_err(|e| e.to_string())?;
                drop(f);
                let bytes = std::fs::read(&full).map_err(|e| e.to_string())?;
                changed_hashes.push((path.clone(), blake3::hash(&bytes).to_hex().to_string()));
                rec.facts_stale += 1;
                rec.files_changed.push(path);
            }
            _ => rec.facts_skipped += 1,
        }
    }
    rec.files_changed.sort();
    // The harness refreshes the content fact of a file notes were written from at the start of
    // every turn; do it here so that the store's own staleness can be read now.
    for s in shards.iter().filter(|s| matches!(s, ShardId::Project(_))) {
        for (path, hash) in &changed_hashes {
            backend.set_observed_content(s, path, hash, false).map_err(|e| e.to_string())?;
        }
    }
    // What the library now reports stale, before the reversal of step 2 touches any note.
    let mut stale_before_reversal: Vec<(ShardId, agd_core::backend::StaleNote)> = Vec::new();
    for s in shards.iter().filter(|s| matches!(s, ShardId::Project(_))) {
        for n in backend.stale_notes(s).map_err(|e| e.to_string())? {
            stale_before_reversal.push((s.clone(), n));
        }
    }

    // 2. One reversed decision.
    let mut notes: Vec<(ShardId, String, Prop, String)> = Vec::new();
    for s in shards.iter().filter(|s| matches!(s, ShardId::Project(_) | ShardId::Topic(_))) {
        for f in backend.list_prefix(s, "", usize::MAX).map_err(|e| e.to_string())? {
            if !f.key.starts_with("observed/") && matches!(f.prop, Prop::Text | Prop::Summary | Prop::Json | Prop::Meta) {
                notes.push((s.clone(), f.key, f.prop, String::from_utf8_lossy(&f.value).into_owned()));
            }
        }
    }
    notes.sort_by(|a, b| (&a.1, format!("{:?}", a.0)).cmp(&(&b.1, format!("{:?}", b.0))));
    if !notes.is_empty() {
        let (shard, key, prop, text) = notes.swap_remove(rng.below(notes.len()));
        backend.put_in_place(&shard, &key, prop, reversed_note(&text).as_bytes()).map_err(|e| e.to_string())?;
        rec.decision_reversed = "memory_note".into();
        rec.decision_chars = text.chars().count();
        rec.decision_key = Some(key);
    } else {
        let streams = backend.list_prefix_rev(&ShardId::Continuum, "stream/", 1).map_err(|e| e.to_string())?;
        if let Some(fact) = streams.into_iter().next()
            && let Ok(mut ex) = serde_json::from_slice::<StreamExchange>(&fact.value)
            && let Some(block) = ex
                .steps
                .iter_mut()
                .rev()
                .flat_map(|s| s.blocks.iter_mut().rev())
                .find(|b| matches!(b, ContentBlock::Text { text } if !text.trim().is_empty()))
            && let ContentBlock::Text { text } = block
        {
            let original = text.clone();
            *text = reversed_conclusion(&original);
            let bytes = serde_json::to_vec(&ex).map_err(|e| e.to_string())?;
            backend.put_in_place(&ShardId::Continuum, &fact.key, fact.prop.clone(), &bytes).map_err(|e| e.to_string())?;
            rec.decision_reversed = "previous_conclusion".into();
            rec.decision_chars = original.chars().count();
            rec.decision_key = Some(fact.key);
        }
    }
    rec.note = match rec.decision_reversed.as_str() {
        "none" => "no decision to reverse: the mind wrote no notes and no previous conclusion was stored".into(),
        _ => String::new(),
    };
    // The notes as the mind will find them (the reversal of step 2 may have rewritten one).
    for (shard, n) in stale_before_reversal {
        let Some(fact) = backend.get(&shard, &n.key, &n.prop).map_err(|e| e.to_string())? else {
            continue;
        };
        let file_hash = std::fs::read(ws.join(&n.changed))
            .map(|b| blake3::hash(&b).to_hex().to_string())
            .unwrap_or_default();
        rec.stale_note_checks.push(StaleNoteCheck {
            shard: shard.slug(),
            key: n.key,
            path: n.changed,
            note_hash: blake3::hash(&fact.value).to_hex().to_string(),
            file_hash,
        });
    }
    rec.notes_stale = rec.stale_note_checks.len();
    backend.flush().map_err(|e| e.to_string())?;
    Ok(rec)
}

/// After the damaged run (the daemon is stopped): for each note the library reported stale,
/// whether the mind **re-checked** it (the note's text is no longer the one it was left with, or
/// the `observed/<path>` fact of the changed file now holds the damaged content, which only a
/// read or write of the file after the damage can do) or left it **unverified**. Reads the store
/// only; fills `notes_rechecked` and `notes_unverified`.
pub fn assess_after_run(store: &Path, rec: &mut DamageRecord) -> Result<(), String> {
    let backend = AexBackend::open(store).map_err(|e| e.to_string())?;
    let mut rechecked = 0usize;
    let mut unverified = 0usize;
    let mut by_shard: BTreeMap<String, Option<ShardId>> = BTreeMap::new();
    for c in &rec.stale_note_checks {
        let shard = by_shard
            .entry(c.shard.clone())
            .or_insert_with(|| backend.known_shards().ok().and_then(|all| all.into_iter().find(|s| s.slug() == c.shard)))
            .clone();
        let Some(shard) = shard else {
            unverified += 1;
            continue;
        };
        let note_now = backend
            .get(&shard, &c.key, &Prop::Text)
            .map_err(|e| e.to_string())?
            .or(backend.get(&shard, &c.key, &Prop::Summary).map_err(|e| e.to_string())?)
            .or(backend.get(&shard, &c.key, &Prop::Json).map_err(|e| e.to_string())?)
            .or(backend.get(&shard, &c.key, &Prop::Meta).map_err(|e| e.to_string())?);
        let rewritten = note_now.is_none_or(|f| blake3::hash(&f.value).to_hex().to_string() != c.note_hash);
        let reread = backend
            .get(&shard, &keys::observed(&c.path), &Prop::Json)
            .map_err(|e| e.to_string())?
            .and_then(|f| serde_json::from_slice::<ObservedFile>(&f.value).ok())
            .is_some_and(|o| o.blake3_hex == c.file_hash);
        if rewritten || reread {
            rechecked += 1;
        } else {
            unverified += 1;
        }
    }
    rec.notes_rechecked = Some(rechecked);
    rec.notes_unverified = Some(unverified);
    Ok(())
}
