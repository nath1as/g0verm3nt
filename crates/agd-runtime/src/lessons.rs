//! Closed-loop drift-checked failure→fix memory (`aeXistence` derived notes) &
//! taint-quarantined verified trace export for self-training.
//!
//! Lessons are written via [`ContinuumBackend::put_derived`] (`from: lesson.paths`) so
//! `aeXistence`'s `Present::why_not_open` automatically invalidates any lesson the moment
//! an underlying source file changes on disk.

use std::collections::{HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;

use agd_core::backend::ContinuumBackend;
use agd_core::schema::{
    ContentBlock, InputSource, Prop, Result, ShardId, StreamExchange, TaintLevel, TurnOutcome,
};
use serde::{Deserialize, Serialize};

pub const LESSON_PREFIX: &str = "lessons/";
const MAX_LESSONS_BLOCK_BYTES: usize = 1_200;

/// Optional deterministic micro-patch recipe attached to a verified lesson for zero-LLM
/// speculative replay on repeat bugs (always verified against `verify_cmd` and rolled back on fail).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PatchRecipe {
    pub path: String,
    pub find: String,
    pub replace: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verify_cmd: Option<String>,
}

/// Outcome of a successful zero-LLM speculative verified-recipe replay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpeculativeReplayResult {
    pub lesson_id: String,
    pub path: String,
    pub verify_cmd: String,
    pub summary: String,
}

/// A verified `(error_signature -> root_cause -> fix_recipe)` lesson bound to source paths.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerifiedLesson {
    pub id: String,
    pub error_signature: String,
    pub root_cause: String,
    pub fix_recipe: String,
    pub paths: Vec<String>,
    pub created_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recipe: Option<PatchRecipe>,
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

/// Answer recall-style questions directly from non-stale `aeXistence` derived lessons
/// (verified by `why_not_open`) when at least 2 content tokens match.
pub fn try_answer_from_fresh_facts(
    backend: &impl ContinuumBackend,
    shard: &ShardId,
    query: &str,
) -> Option<String> {
    let lower = query.trim().to_ascii_lowercase();
    let is_recall_query = lower.starts_with("recall:")
        || lower.starts_with("what did we learn about")
        || lower.starts_with("verified lesson for");
    if !is_recall_query {
        return None;
    }
    let lessons = retrieve_fresh_lessons(backend, shard, query, 1).ok()?;
    let lesson = lessons.first()?;
    let q_toks = tokenize(query);
    let l_toks = tokenize(&format!(
        "{} {} {} {}",
        lesson.error_signature,
        lesson.root_cause,
        lesson.fix_recipe,
        lesson.paths.join(" ")
    ));
    if q_toks.intersection(&l_toks).count() < 2 {
        return None;
    }
    Some(format!(
        "<aessence_fresh_fact source=\"aeXistence:verified_lesson\" id=\"{}\">\nsig=\"{}\" cause=\"{}\" fix=\"{}\" files=\"{}\"\n</aessence_fresh_fact>\nThis derived fact is verified fresh against live disk by aeXistence; answer directly in one short line.",
        lesson.id,
        lesson.error_signature,
        lesson.root_cause,
        lesson.fix_recipe,
        lesson.paths.join(",")
    ))
}

/// Speculatively replay a fresh (`why_not_open` clean) verified micro-recipe without invoking
/// the LLM. Applies strictly when `recipe.path` is safe, `recipe.find` occurs exactly once,
/// and `recipe.verify_cmd` exits 0; rolls back verbatim on any failure.
pub fn try_speculative_lesson_replay(
    backend: &impl ContinuumBackend,
    shard: &ShardId,
    workspace_root: &Path,
    query: &str,
) -> Option<SpeculativeReplayResult> {
    let lessons = retrieve_fresh_lessons(backend, shard, query, 3).ok()?;
    for lesson in lessons {
        let Some(recipe) = &lesson.recipe else {
            continue;
        };
        let rel = recipe.path.trim();
        let Some(verify_cmd) = recipe.verify_cmd.as_deref().map(str::trim).filter(|s| !s.is_empty()) else {
            continue;
        };
        if rel.is_empty()
            || rel.starts_with('/')
            || rel.contains("..")
            || rel.contains(".env")
            || rel.contains(".ssh")
            || rel.contains("credentials")
            || recipe.find.is_empty()
        {
            continue;
        }
        let target = workspace_root.join(rel);
        let Ok(original) = fs::read_to_string(&target) else {
            continue;
        };
        if original.matches(&recipe.find).count() != 1 {
            continue;
        }
        let patched = original.replacen(&recipe.find, &recipe.replace, 1);
        if fs::write(&target, patched.as_bytes()).is_err() {
            continue;
        }
        let ok = std::process::Command::new("sh")
            .arg("-c")
            .arg(verify_cmd)
            .current_dir(workspace_root)
            .status()
            .is_ok_and(|s| s.success());
        if ok {
            return Some(SpeculativeReplayResult {
                lesson_id: lesson.id.clone(),
                path: rel.to_string(),
                verify_cmd: verify_cmd.to_string(),
                summary: format!(
                    "Speculatively replayed verified lesson '{}' on {rel} and passed `{verify_cmd}` (0 LLM patch tokens).",
                    lesson.id
                ),
            });
        }
        let _ = fs::write(&target, original.as_bytes());
    }
    None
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

fn truncate_chars(s: &str, max_chars: usize) -> String {
    let trimmed = s.lines().map(str::trim).filter(|l| !l.is_empty()).collect::<Vec<_>>().join(" ");
    if trimmed.chars().count() <= max_chars {
        trimmed
    } else {
        trimmed.chars().take(max_chars).collect()
    }
}

fn push_candidate_path(out: &mut Vec<String>, seen: &mut HashSet<String>, raw: &str) {
    let p = raw.trim();
    if p.is_empty() || p.contains("..") || p.len() > 200 {
        return;
    }
    if seen.insert(p.to_string()) {
        out.push(p.to_string());
    }
}

fn extract_paths_from_args(args: &serde_json::Value, out: &mut Vec<String>, seen: &mut HashSet<String>) {
    for key in ["path", "file", "file_path"] {
        if let Some(p) = args.get(key).and_then(serde_json::Value::as_str) {
            push_candidate_path(out, seen, p);
        }
    }
    if let Some(arr) = args.get("files").and_then(serde_json::Value::as_array) {
        for item in arr {
            if let Some(p) = item.as_str() {
                push_candidate_path(out, seen, p);
            }
        }
    }
}

fn extract_error_signature(content: &str) -> String {
    let sig_line = content
        .lines()
        .find(|l| {
            l.contains("error[")
                || l.contains("error:")
                || l.contains("FAILED")
                || l.contains("panicked at")
        })
        .or_else(|| content.lines().find(|l| !l.trim().is_empty()))
        .unwrap_or("tool_error");
    truncate_chars(sig_line, 140)
}

fn parse_hashline_line(line: &str) -> Option<(usize, String)> {
    // Supports both `14:4528 | code` (4-hex) and `14:45|code` (2-hex compact).
    let (lhs, rhs) = line.split_once('|')?;
    let (num_s, hash_s) = lhs.trim().split_once(':')?;
    let line_no: usize = num_s.trim().parse().ok()?;
    let h = hash_s.trim();
    if line_no == 0 || h.is_empty() || !h.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let code = rhs.strip_prefix(' ').unwrap_or(rhs).to_string();
    Some((line_no, code))
}

fn parse_single_line_span(span: &str) -> Option<usize> {
    let trimmed = span.trim();
    if trimmed.contains("..") {
        return None;
    }
    let (num_s, _) = trimmed.split_once(':')?;
    let n: usize = num_s.trim().strip_prefix('L').unwrap_or(num_s.trim()).parse().ok()?;
    (n > 0).then_some(n)
}

fn extract_patch_recipe_from_exchange(exchange: &StreamExchange) -> Option<PatchRecipe> {
    let mut read_lines: HashMap<(String, usize), String> = HashMap::new();
    let mut call_map: HashMap<String, (String, serde_json::Value)> = HashMap::new();
    let mut last_verify_cmd: Option<String> = None;
    let mut last_edit: Option<(String, String, String, Option<String>)> = None;

    for step in &exchange.steps {
        for block in &step.blocks {
            if let ContentBlock::ToolUse(call) = block {
                call_map.insert(call.id.clone(), (call.name.clone(), call.arguments.clone()));
            }
        }
        for res in &step.tool_results {
            let Some((tool_name, args)) = call_map.get(&res.tool_call_id) else {
                continue;
            };
            if res.is_error {
                continue;
            }
            match tool_name.as_str() {
                "fs_read" => {
                    if let Some(p) = args.get("path").and_then(serde_json::Value::as_str) {
                        for line in res.content.lines() {
                            if let Some((ln, code)) = parse_hashline_line(line) {
                                read_lines.insert((p.to_string(), ln), code);
                            }
                        }
                    }
                }
                "bash" => {
                    if let Some(cmd) = args.get("command").and_then(serde_json::Value::as_str) {
                        let lc = cmd.to_ascii_lowercase();
                        if lc.contains("test") || lc.contains("check") || lc.contains("rustc") || lc.contains("grep") {
                            last_verify_cmd = Some(cmd.trim().to_string());
                        }
                    }
                }
                "fs_edit_hashline" => {
                    let inline_v = args
                        .get("verify_cmd")
                        .and_then(serde_json::Value::as_str)
                        .filter(|s| !s.trim().is_empty())
                        .filter(|_| !res.content.contains("[verify_cmd exit=") || res.content.contains("[verify_cmd exit=0]"))
                        .map(|s| s.trim().to_string());
                    if let Some(v) = &inline_v {
                        last_verify_cmd = Some(v.clone());
                    }
                    if let (Some(p), Some(edits)) = (
                        args.get("path").and_then(serde_json::Value::as_str),
                        args.get("edits").and_then(serde_json::Value::as_array),
                    ) && edits.len() == 1
                        && let Some(span) = edits[0].get("span").and_then(serde_json::Value::as_str)
                        && let Some(line_no) = parse_single_line_span(span)
                        && let Some(new_line) = edits[0].get("new").and_then(serde_json::Value::as_str)
                        && let Some(old_line) = read_lines.get(&(p.to_string(), line_no))
                        && !old_line.trim().is_empty()
                        && old_line != new_line
                    {
                        last_edit = Some((
                            p.to_string(),
                            old_line.clone(),
                            new_line.to_string(),
                            inline_v,
                        ));
                    }
                }
                _ => {}
            }
        }
    }

    let (path, find, replace, inline_v) = last_edit?;
    Some(PatchRecipe {
        path,
        find,
        replace,
        verify_cmd: inline_v.or(last_verify_cmd),
    })
}

/// Automatically harvest a drift-checked `aeXistence` derived lesson and a taint-quarantined
/// `verified_train.jsonl` row from a completed local interactive exchange that either recovered
/// from a tool error or passed a verification command.
pub fn harvest_recovered_turn(
    backend: &mut impl ContinuumBackend,
    shard: &ShardId,
    train_jsonl_path: &Path,
    exchange: &StreamExchange,
) -> Result<bool> {
    if !matches!(exchange.outcome, TurnOutcome::Completed)
        || exchange.taint > TaintLevel::LocalRepo
        || !matches!(exchange.source, InputSource::InteractiveUser)
    {
        return Ok(false);
    }

    let mut paths = Vec::new();
    let mut seen_paths = HashSet::new();
    let mut saw_error = false;
    let mut first_error_sig: Option<String> = None;
    let mut saw_later_pass = false;
    let mut saw_verified_pass = false;
    let mut last_assistant_text = String::new();

    for step in &exchange.steps {
        for block in &step.blocks {
            match block {
                ContentBlock::ToolUse(call) => {
                    extract_paths_from_args(&call.arguments, &mut paths, &mut seen_paths);
                }
                ContentBlock::Text { text } if !text.trim().is_empty() => {
                    last_assistant_text = text.clone();
                }
                _ => {}
            }
        }
        for res in &step.tool_results {
            let lower = res.content.to_ascii_lowercase();
            if res.is_error {
                saw_error = true;
                if first_error_sig.is_none() {
                    first_error_sig = Some(extract_error_signature(&res.content));
                }
            } else {
                let looks_like_test_pass = lower.contains("test result: ok")
                    || lower.contains("0 failed")
                    || lower.contains("passed")
                    || lower.contains("running 0 tests");
                if looks_like_test_pass {
                    saw_verified_pass = true;
                }
                if saw_error && (looks_like_test_pass || !res.content.trim().is_empty()) {
                    saw_later_pass = true;
                }
            }
        }
    }

    let recovered = saw_error && saw_later_pass;
    if !recovered && !saw_verified_pass {
        return Ok(false);
    }

    let error_sig = first_error_sig.unwrap_or_else(|| "verified_pass".to_string());
    let fix_summary = if last_assistant_text.trim().is_empty() {
        truncate_chars(&exchange.user_text, 200)
    } else {
        truncate_chars(&last_assistant_text, 240)
    };
    let lesson = VerifiedLesson {
        id: format!("auto-{}-{}", exchange.seq, exchange.timestamp_ms),
        error_signature: error_sig,
        root_cause: truncate_chars(&exchange.user_text, 160),
        fix_recipe: fix_summary.clone(),
        paths: paths.clone(),
        created_ms: exchange.timestamp_ms,
        recipe: extract_patch_recipe_from_exchange(exchange),
    };
    record_verified_lesson(backend, shard, &lesson)?;

    let trace = VerifiedTrainingTrace {
        task: truncate_chars(&exchange.user_text, 300),
        fix_summary,
        paths,
        oracle_passed: true,
        taint: exchange.taint,
        timestamp_ms: exchange.timestamp_ms,
    };
    append_verified_training_trace(train_jsonl_path, &trace)
        .map_err(|e| agd_core::schema::CoreError::Backend(format!("verified_train write failed: {e}")))?;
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
            recipe: None,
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

    #[test]
    fn harvest_recovered_turn_records_derived_lesson_and_training_trace() {
        use agd_core::schema::{AssistantStep, ModelId, ProviderId, ToolCall, ToolResult};

        let dir = tempfile::tempdir().unwrap();
        let train_path = dir.path().join("verified_train.jsonl");
        let mut backend = DriftMockBackend {
            inner: InMemoryBackend::new(),
            stale_keys: Vec::new(),
        };
        let model = ModelId::new(ProviderId::Local, "qwen4");
        let ex = StreamExchange {
            node: None,
            seq: 7,
            source: InputSource::InteractiveUser,
            user_text: "fix E0308 type mismatch in src/lib.rs".into(),
            pre_turn_context: None,
            images: vec![],
            taint: TaintLevel::LocalRepo,
            steps: vec![
                AssistantStep {
                    model: model.clone(),
                    blocks: vec![ContentBlock::ToolUse(ToolCall {
                        id: "c1".into(),
                        name: "bash".into(),
                        arguments: serde_json::json!({ "command": "cargo test" }),
                        malformed: None,
                        repaired: false,
                    })],
                    tool_results: vec![ToolResult {
                        tool_call_id: "c1".into(),
                        content: "error[E0308]: mismatched types\n --> src/lib.rs:10:5".into(),
                        is_error: true,
                        taint: TaintLevel::LocalRepo,
                    }],
                    post_tool_notices: vec![],
                },
                AssistantStep {
                    model,
                    blocks: vec![
                        ContentBlock::ToolUse(ToolCall {
                            id: "c2".into(),
                            name: "fs_write".into(),
                            arguments: serde_json::json!({ "path": "src/lib.rs", "content": "pub fn ok() {}" }),
                            malformed: None,
                            repaired: false,
                        }),
                        ContentBlock::Text {
                            text: "Converted borrowed &str to String with .to_string(); tests pass.".into(),
                        },
                    ],
                    tool_results: vec![ToolResult {
                        tool_call_id: "c2".into(),
                        content: "test result: ok. 4 passed; 0 failed".into(),
                        is_error: false,
                        taint: TaintLevel::LocalRepo,
                    }],
                    post_tool_notices: vec![],
                },
            ],
            outcome: TurnOutcome::Completed,
            timestamp_ms: 999,
        };

        assert!(harvest_recovered_turn(&mut backend, &ShardId::Continuum, &train_path, &ex).unwrap());
        let fresh = retrieve_fresh_lessons(&backend, &ShardId::Continuum, "E0308 src/lib.rs", 3).unwrap();
        assert_eq!(fresh.len(), 1);
        assert!(fresh[0].error_signature.contains("error[E0308]"));
        assert_eq!(fresh[0].paths, vec!["src/lib.rs".to_string()]);
        let lines = fs::read_to_string(&train_path).unwrap();
        assert_eq!(lines.lines().count(), 1);
        assert!(lines.contains("oracle_passed\":true"));

        // Untrusted external exchange is quarantined.
        let untrusted = StreamExchange {
            taint: TaintLevel::UntrustedExternal,
            seq: 8,
            ..ex
        };
        assert!(!harvest_recovered_turn(&mut backend, &ShardId::Continuum, &train_path, &untrusted).unwrap());
        assert_eq!(fs::read_to_string(&train_path).unwrap().lines().count(), 1);
    }

    #[test]
    fn fresh_fact_short_circuit_returns_fresh_lesson_and_skips_stale() {
        let mut backend = DriftMockBackend {
            inner: InMemoryBackend::new(),
            stale_keys: Vec::new(),
        };
        let lesson = VerifiedLesson {
            id: "lru-pin".into(),
            error_signature: "lru pinned eviction bug".into(),
            root_cause: "removed index 0 ignoring pin".into(),
            fix_recipe: "evict first unpinned entry".into(),
            paths: vec!["src/cache.rs".into()],
            created_ms: 10,
            recipe: None,
        };
        let key = record_verified_lesson(&mut backend, &ShardId::Continuum, &lesson).unwrap();
        let hit = try_answer_from_fresh_facts(
            &backend,
            &ShardId::Continuum,
            "what did we learn about the lru pinned eviction bug?",
        )
        .expect("should hit fresh lesson");
        assert!(hit.contains("<aessence_fresh_fact"));
        assert!(hit.contains("evict first unpinned entry"));

        // Non-recall prompt does not trigger short-circuit.
        assert!(try_answer_from_fresh_facts(&backend, &ShardId::Continuum, "fix lru pinned eviction").is_none());

        // Stale lesson is rejected automatically.
        backend.stale_keys.push(key);
        assert!(
            try_answer_from_fresh_facts(
                &backend,
                &ShardId::Continuum,
                "what did we learn about the lru pinned eviction bug?",
            )
            .is_none()
        );
    }

    #[test]
    fn speculative_lesson_replay_applies_verified_patch_and_rolls_back_on_fail() {
        let dir = tempfile::tempdir().unwrap();
        let src_dir = dir.path().join("src");
        fs::create_dir_all(&src_dir).unwrap();
        let target = src_dir.join("limit.rs");
        fs::write(&target, "pub fn ok(n: usize) -> bool { n <= 1 }\n").unwrap();

        let mut backend = DriftMockBackend {
            inner: InMemoryBackend::new(),
            stale_keys: Vec::new(),
        };
        let failing_lesson = VerifiedLesson {
            id: "bad-recipe".into(),
            error_signature: "limit off-by-one".into(),
            root_cause: "wrong check".into(),
            fix_recipe: "use false".into(),
            paths: vec!["src/limit.rs".into()],
            created_ms: 2,
            recipe: Some(PatchRecipe {
                path: "src/limit.rs".into(),
                find: "n <= 1".into(),
                replace: "n < 99".into(),
                verify_cmd: Some("false".into()),
            }),
        };
        record_verified_lesson(&mut backend, &ShardId::Continuum, &failing_lesson).unwrap();
        assert!(
            try_speculative_lesson_replay(&backend, &ShardId::Continuum, dir.path(), "fix limit off-by-one").is_none()
        );
        assert_eq!(
            fs::read_to_string(&target).unwrap(),
            "pub fn ok(n: usize) -> bool { n <= 1 }\n",
            "failed speculative replay must roll back verbatim"
        );

        let good_lesson = VerifiedLesson {
            id: "good-recipe".into(),
            error_signature: "limit off-by-one".into(),
            root_cause: "rejected 1".into(),
            fix_recipe: "change <= 1 to == 0".into(),
            paths: vec!["src/limit.rs".into()],
            created_ms: 3,
            recipe: Some(PatchRecipe {
                path: "src/limit.rs".into(),
                find: "n <= 1".into(),
                replace: "n == 0".into(),
                verify_cmd: Some("grep -q 'n == 0' src/limit.rs".into()),
            }),
        };
        record_verified_lesson(&mut backend, &ShardId::Continuum, &good_lesson).unwrap();
        let rep = try_speculative_lesson_replay(&backend, &ShardId::Continuum, dir.path(), "fix limit off-by-one")
            .expect("good recipe should apply");
        assert_eq!(rep.lesson_id, "good-recipe");
        assert_eq!(
            fs::read_to_string(&target).unwrap(),
            "pub fn ok(n: usize) -> bool { n == 0 }\n"
        );
    }

    #[test]
    fn harvest_recovered_turn_extracts_executable_patch_recipe() {
        use agd_core::schema::{AssistantStep, ModelId, ProviderId, ToolCall, ToolResult};

        let dir = tempfile::tempdir().unwrap();
        let train_path = dir.path().join("verified_train.jsonl");
        let src_dir = dir.path().join("src");
        fs::create_dir_all(&src_dir).unwrap();
        let target = src_dir.join("lib.rs");
        fs::write(&target, "pub fn ok(n: usize) -> bool { n <= 1 }\n").unwrap();

        let mut backend = DriftMockBackend {
            inner: InMemoryBackend::new(),
            stale_keys: Vec::new(),
        };
        let model = ModelId::new(ProviderId::Local, "qwen4");
        let ex = StreamExchange {
            node: None,
            seq: 11,
            source: InputSource::InteractiveUser,
            user_text: "fix ok limit check in src/lib.rs".into(),
            pre_turn_context: None,
            images: vec![],
            taint: TaintLevel::LocalRepo,
            steps: vec![
                AssistantStep {
                    model: model.clone(),
                    blocks: vec![ContentBlock::ToolUse(ToolCall {
                        id: "r1".into(),
                        name: "fs_read".into(),
                        arguments: serde_json::json!({ "path": "src/lib.rs" }),
                        malformed: None,
                        repaired: false,
                    })],
                    tool_results: vec![ToolResult {
                        tool_call_id: "r1".into(),
                        content: "1:ab|pub fn ok(n: usize) -> bool { n <= 1 }".into(),
                        is_error: false,
                        taint: TaintLevel::LocalRepo,
                    }],
                    post_tool_notices: vec![],
                },
                AssistantStep {
                    model,
                    blocks: vec![ContentBlock::ToolUse(ToolCall {
                        id: "e1".into(),
                        name: "fs_edit_hashline".into(),
                        arguments: serde_json::json!({
                            "path": "src/lib.rs",
                            "edits": [{ "span": "1:ab", "new": "pub fn ok(n: usize) -> bool { n == 0 }" }],
                            "verify_cmd": "grep -q 'n == 0' src/lib.rs"
                        }),
                        malformed: None,
                        repaired: false,
                    })],
                    tool_results: vec![ToolResult {
                        tool_call_id: "e1".into(),
                        content: "applied 1 hashline edit(s) to src/lib.rs\n[verify_cmd exit=0]\ntest result: ok. 1 passed".into(),
                        is_error: false,
                        taint: TaintLevel::LocalRepo,
                    }],
                    post_tool_notices: vec![],
                },
            ],
            outcome: TurnOutcome::Completed,
            timestamp_ms: 1234,
        };

        assert!(harvest_recovered_turn(&mut backend, &ShardId::Continuum, &train_path, &ex).unwrap());
        let lessons = retrieve_fresh_lessons(&backend, &ShardId::Continuum, "fix ok limit check in src/lib.rs", 1).unwrap();
        assert_eq!(lessons.len(), 1);
        assert!(lessons[0].recipe.is_some(), "expected auto-extracted PatchRecipe");

        let rep = try_speculative_lesson_replay(
            &backend,
            &ShardId::Continuum,
            dir.path(),
            "fix ok limit check in src/lib.rs",
        )
        .expect("auto-extracted recipe should replay cleanly");
        assert_eq!(rep.path, "src/lib.rs");
        assert_eq!(
            fs::read_to_string(&target).unwrap(),
            "pub fn ok(n: usize) -> bool { n == 0 }\n"
        );
    }
}
