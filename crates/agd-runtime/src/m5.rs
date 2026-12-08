//! M5 phase-2 runtime capabilities (`ARCHITECTURE.md` §10 M5):
//! - [`TOOL_PREVIEW_EDIT`] (`preview_edit`) — speculative `Future`-branch edit & verification
//!   inside an isolated dirty-aware worktree without mutating `workspace_root`.
//! - [`TOOL_SHARD_RECALL`] (`shard_recall`) — cross-epoch / unmounted shard similarity recall
//!   via [`ContinuumBackend::recall_similar`].
//! - [`M5ToolSuite`] — core tool wrapper registering `preview_edit` and `shard_recall` into
//!   [`ToolRegistry`].
//! - [`SleepConsolidator`] / [`consolidate_on_sleep`] — zero-LLM idle `Sleep` memory
//!   consolidation ("dreaming") that distills `Continuum` stream exchanges into a topic shard
//!   and ejects transient `scratch/` keys without ever mutating `ShardId::Continuum`.

use std::collections::BTreeSet;
use std::fmt;
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use agd_core::backend::{ContinuumBackend, RecallHit};
use agd_core::policy::{ActionCategory, SandboxProfile, is_credential_path};
use agd_core::schema::{
    ActionReceipt, ContentBlock, CoreError, Prop, ReceiptStatus, ShardId, StreamExchange,
    TaintLevel, ToolDef, TurnOutcome, keys,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;
use tokio::process::Command;
use walkdir::{DirEntry, WalkDir};

use crate::engine::{
    CoreToolSpec, DeferredToolSpec, EngineError, EngineFuture, RawToolOutput,
    Result as EngineResult, SharedBackend, ToolExecutionContext, ToolExecutor, ToolPolicyClassifier,
    ToolRegistry,
};
use crate::sandbox::{RunRequest, SandboxCapabilities, SandboxCommandSpec, SandboxedRunner};
use crate::worktree::{DirtyWorktree, WorktreeManager, is_excluded_untracked};

pub const TOOL_PREVIEW_EDIT: &str = "preview_edit";
pub const TOOL_SHARD_RECALL: &str = "shard_recall";

const DEFAULT_PREVIEW_TIMEOUT_MS: u64 = 60_000;
const MIN_PREVIEW_TIMEOUT_MS: u64 = 1_000;
const MAX_PREVIEW_TIMEOUT_MS: u64 = 300_000;
const MAX_DIFF_PREVIEW_BYTES: usize = 32 * 1024;

const DEFAULT_RECALL_LIMIT: usize = 8;
const MIN_RECALL_LIMIT: usize = 1;
const MAX_RECALL_LIMIT: usize = 32;

const DEFAULT_CONSOLIDATION_MAX_EXCHANGES: usize = 64;
const MAX_CONSOLIDATED_DIGEST_BYTES: usize = 8 * 1024;
const CONSOLIDATED_SUMMARY_KEY: &str = "summary/consolidated";
const CONSOLIDATION_CURSOR_KEY: &str = "meta/consolidation_cursor";
const SNIPPET_MAX_CHARS: usize = 120;

/// Policy classifier for `preview_edit`, categorizing speculative edit verification
/// under [`ActionCategory::WorktreeTest`].
#[derive(Debug, Clone, Copy, Default)]
pub struct PreviewEditClassifier;

impl ToolPolicyClassifier for PreviewEditClassifier {
    fn classify(&self, _tool_name: &str, args: &Value) -> (ActionCategory, String) {
        let target = args
            .get("edits")
            .and_then(Value::as_array)
            .and_then(|items| {
                items.iter().find_map(|item| {
                    item.get("path")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                })
            })
            .unwrap_or_else(|| TOOL_PREVIEW_EDIT.to_string());

        (ActionCategory::WorktreeTest, target)
    }
}

/// Policy classifier for `shard_recall`, routing cross-epoch recall under [`ActionCategory::Read`]
/// while flagging `external:*` shard targets explicitly.
#[derive(Debug, Clone, Copy, Default)]
pub struct ShardRecallClassifier;

impl ToolPolicyClassifier for ShardRecallClassifier {
    fn classify(&self, _tool_name: &str, args: &Value) -> (ActionCategory, String) {
        if let Some(shard) = args
            .get("shard")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            && shard.to_ascii_lowercase().starts_with("external:")
        {
            return (ActionCategory::Read, format!("shard:{shard}"));
        }

        (ActionCategory::Read, TOOL_SHARD_RECALL.to_string())
    }
}

/// Parses a canonical shard slug (`continuum`, `project:<id>`, `topic:<id>`,
/// `external:<id>`, `agent:<id>`, `swarm:<id>`) into a [`ShardId`].
pub fn parse_shard_slug(slug: &str) -> Option<ShardId> {
    let trimmed = slug.trim();
    if trimmed.eq_ignore_ascii_case("continuum") {
        return Some(ShardId::Continuum);
    }
    let (kind, id) = trimmed.split_once(':')?;
    let id_trimmed = id.trim();
    if id_trimmed.is_empty() {
        return None;
    }
    match kind.to_ascii_lowercase().as_str() {
        "project" => Some(ShardId::Project(id_trimmed.to_string())),
        "topic" => Some(ShardId::Topic(id_trimmed.to_string())),
        "external" => Some(ShardId::External(id_trimmed.to_string())),
        "agent" => Some(ShardId::Agent(id_trimmed.to_string())),
        "swarm" => Some(ShardId::Swarm(id_trimmed.to_string())),
        _ => None,
    }
}

/// M5 tool suite exposing speculative `preview_edit` and cross-epoch `shard_recall`
/// as frozen core Continuum tools.
pub struct M5ToolSuite<B: ContinuumBackend + Send + 'static> {
    workspace_root: PathBuf,
    backend: SharedBackend<B>,
    sandbox_runner: Arc<SandboxedRunner>,
    receipt_seq: Arc<AtomicU64>,
}

impl<B: ContinuumBackend + Send + 'static> Clone for M5ToolSuite<B> {
    fn clone(&self) -> Self {
        Self {
            workspace_root: self.workspace_root.clone(),
            backend: self.backend.clone(),
            sandbox_runner: Arc::clone(&self.sandbox_runner),
            receipt_seq: Arc::clone(&self.receipt_seq),
        }
    }
}

impl<B: ContinuumBackend + Send + 'static> fmt::Debug for M5ToolSuite<B> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("M5ToolSuite")
            .field("workspace_root", &self.workspace_root)
            .field("bwrap_available", &self.sandbox_runner.capabilities.bwrap_available)
            .finish_non_exhaustive()
    }
}

impl<B: ContinuumBackend + Send + 'static> M5ToolSuite<B> {
    /// Construct a new M5 tool suite rooted at `workspace_root` using `backend`.
    pub fn new(workspace_root: impl Into<PathBuf>, backend: SharedBackend<B>) -> Self {
        Self::new_with_runner(workspace_root, backend, Arc::new(SandboxedRunner::probe()))
    }

    /// Like [`Self::new`] with an existing `sandbox_runner`, probing nothing itself.
    pub fn new_with_runner(
        workspace_root: impl Into<PathBuf>,
        backend: SharedBackend<B>,
        sandbox_runner: Arc<SandboxedRunner>,
    ) -> Self {
        Self {
            workspace_root: workspace_root.into(),
            backend,
            sandbox_runner,
            receipt_seq: Arc::new(AtomicU64::new(1)),
        }
    }

    /// Override the [`SandboxedRunner`] used for `preview_edit` verification commands.
    pub fn with_sandbox_runner(mut self, sandbox_runner: Arc<SandboxedRunner>) -> Self {
        self.sandbox_runner = sandbox_runner;
        self
    }

    /// Construct a [`SandboxedRunner`] from explicit [`SandboxCapabilities`].
    pub fn with_sandbox_capabilities(mut self, caps: SandboxCapabilities) -> Self {
        self.sandbox_runner = Arc::new(SandboxedRunner::new(caps));
        self
    }

    /// Share or initialize the atomic `ActionReceipt` sequence counter.
    pub fn with_receipt_seq(mut self, receipt_seq: Arc<AtomicU64>) -> Self {
        self.receipt_seq = receipt_seq;
        self
    }

    pub fn workspace_root(&self) -> &Path {
        &self.workspace_root
    }

    pub fn backend(&self) -> &SharedBackend<B> {
        &self.backend
    }

    pub fn sandbox_runner(&self) -> &Arc<SandboxedRunner> {
        &self.sandbox_runner
    }

    pub fn receipt_seq(&self) -> &Arc<AtomicU64> {
        &self.receipt_seq
    }

    /// Build [`CoreToolSpec`] descriptors for `preview_edit` and `shard_recall`.
    pub fn core_tool_specs(self: &Arc<Self>) -> Vec<CoreToolSpec> {
        let executor: Arc<dyn ToolExecutor> = Arc::clone(self) as Arc<dyn ToolExecutor>;
        vec![
            CoreToolSpec::new(
                preview_edit_def(),
                ActionCategory::WorktreeTest,
                Arc::clone(&executor),
            )
            .with_classifier(Arc::new(PreviewEditClassifier)),
            CoreToolSpec::new(
                shard_recall_def(),
                ActionCategory::Read,
                executor,
            )
            .with_target_keys(["shard"])
            .with_classifier(Arc::new(ShardRecallClassifier)),
        ]
    }

    /// Register both `preview_edit` and `shard_recall` as core tools in `registry`.
    pub fn register_into(&self, registry: &mut ToolRegistry) {
        let shared = Arc::new(self.clone());
        for spec in shared.core_tool_specs() {
            registry.register_core_tool(spec);
        }
    }

    /// Register `shard_recall` as a Bank-0 core tool and `preview_edit` as a pre-pinned
    /// Bank-1 `"builtin"` deferred tool.
    pub fn register_banked_into(&self, registry: &mut ToolRegistry) {
        let shared = Arc::new(self.clone());
        let executor: Arc<dyn ToolExecutor> = shared as Arc<dyn ToolExecutor>;

        registry.register_core_tool(
            CoreToolSpec::new(
                shard_recall_def(),
                ActionCategory::Read,
                Arc::clone(&executor),
            )
            .with_target_keys(["shard"])
            .with_classifier(Arc::new(ShardRecallClassifier)),
        );

        registry.defer_core_tool(TOOL_SHARD_RECALL);
        registry.register_deferred_tool(
            DeferredToolSpec::new(
                "builtin",
                preview_edit_def(),
                ActionCategory::WorktreeTest,
                executor,
            )
            .with_default_taint(TaintLevel::TrustedUser)
            .with_classifier(Arc::new(PreviewEditClassifier)),
        );
        let _ = registry.pin_deferred_tool("builtin:preview_edit");
    }

    async fn exec_preview_edit(
        &self,
        args: Value,
        ctx: &ToolExecutionContext,
    ) -> EngineResult<RawToolOutput> {
        let parsed: PreviewEditArgs = match serde_json::from_value(args) {
            Ok(a) => a,
            Err(err) => {
                return Ok(RawToolOutput::err(format!(
                    "invalid preview_edit arguments: {err}"
                )));
            }
        };

        let patch_opt = parsed
            .patch
            .as_deref()
            .filter(|s| !s.trim().is_empty());

        if parsed.edits.is_empty() && patch_opt.is_none() {
            return Ok(RawToolOutput::err(
                "preview_edit requires at least one of non-empty 'edits' or 'patch'",
            ));
        }

        // Validate every edit path upfront before creating ephemeral worktrees.
        let mut validated_edits = Vec::with_capacity(parsed.edits.len());
        for edit in &parsed.edits {
            let rel = match validate_preview_relpath(&edit.path) {
                Ok(p) => p,
                Err(msg) => return Ok(RawToolOutput::err(msg)),
            };
            validated_edits.push((rel, edit));
        }

        // Validate every path touched by `patch` upfront as well.
        let mut patch_paths = Vec::new();
        if let Some(patch_str) = patch_opt {
            patch_paths = extract_patch_paths(patch_str);
            if patch_paths.is_empty() {
                return Ok(RawToolOutput::err(
                    "invalid unified diff in 'patch': no file headers found",
                ));
            }
            for raw_rel in &patch_paths {
                if let Err(msg) = validate_preview_relpath(raw_rel) {
                    return Ok(RawToolOutput::err(msg));
                }
            }
        }

        let timeout_ms = parsed
            .timeout_ms
            .unwrap_or(DEFAULT_PREVIEW_TIMEOUT_MS)
            .clamp(MIN_PREVIEW_TIMEOUT_MS, MAX_PREVIEW_TIMEOUT_MS);

        let tmp = match tempfile::tempdir() {
            Ok(dir) => dir,
            Err(err) => {
                return Ok(RawToolOutput::err(format!(
                    "failed to create ephemeral preview directory: {err}"
                )));
            }
        };

        let worktree_manager = WorktreeManager::new();
        let (preview_dir, dirty_wt): (PathBuf, Option<DirtyWorktree>) = match worktree_manager
            .spawn_dirty_worktree(&self.workspace_root, tmp.path(), "preview")
            .await
        {
            Ok(wt) => (wt.worktree_dir.clone(), Some(wt)),
            Err(_) => match prepare_non_git_preview(&self.workspace_root, tmp.path()).await {
                Ok(dir) => (dir, None),
                Err(err) => {
                    return Ok(RawToolOutput::err(format!(
                        "failed to initialize ephemeral preview workspace: {err}"
                    )));
                }
            },
        };

        let outcome = self
            .run_preview_in_dir(
                &preview_dir,
                &validated_edits,
                patch_opt,
                &patch_paths,
                parsed.verify_cmd.as_deref(),
                timeout_ms,
                ctx,
            )
            .await;

        if let Some(wt) = dirty_wt {
            let _ = worktree_manager.cleanup_worktree(&wt).await;
        }
        drop(tmp);

        outcome
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_preview_in_dir(
        &self,
        preview_dir: &Path,
        validated_edits: &[(PathBuf, &PreviewEditItem)],
        patch_opt: Option<&str>,
        patch_paths: &[String],
        verify_cmd_opt: Option<&str>,
        timeout_ms: u64,
        ctx: &ToolExecutionContext,
    ) -> EngineResult<RawToolOutput> {
        let canon_preview = tokio::fs::canonicalize(preview_dir)
            .await
            .unwrap_or_else(|_| preview_dir.to_path_buf());

        let mut applied_files: Vec<String> = Vec::new();

        for (rel, edit) in validated_edits {
            let target_path = preview_dir.join(rel);
            if let Err(msg) = ensure_within_preview_root(&target_path, &canon_preview).await {
                return Ok(RawToolOutput::err(msg));
            }

            if let Some(old_text) = &edit.old_text {
                if old_text.is_empty() {
                    return Ok(RawToolOutput::err(format!(
                        "old_text must not be empty when replacing in '{}'",
                        edit.path
                    )));
                }
                let content = match tokio::fs::read_to_string(&target_path).await {
                    Ok(s) => s,
                    Err(err) => {
                        return Ok(RawToolOutput::err(format!(
                            "failed to read '{}' in preview workspace: {err}",
                            rel.display()
                        )));
                    }
                };
                let Some(idx) = content.find(old_text.as_str()) else {
                    return Ok(RawToolOutput::err(format!(
                        "old_text not found in '{}'",
                        rel.display()
                    )));
                };
                let mut updated =
                    String::with_capacity(content.len() - old_text.len() + edit.new_text.len());
                updated.push_str(&content[..idx]);
                updated.push_str(&edit.new_text);
                updated.push_str(&content[idx + old_text.len()..]);

                if let Err(err) = tokio::fs::write(&target_path, updated.as_bytes()).await {
                    return Ok(RawToolOutput::err(format!(
                        "failed to write '{}' in preview workspace: {err}",
                        rel.display()
                    )));
                }
            } else {
                if let Some(parent) = target_path.parent()
                    && let Err(err) = tokio::fs::create_dir_all(parent).await
                {
                    return Ok(RawToolOutput::err(format!(
                        "failed to create parent directory for '{}': {err}",
                        rel.display()
                    )));
                }
                if let Err(err) = tokio::fs::write(&target_path, edit.new_text.as_bytes()).await {
                    return Ok(RawToolOutput::err(format!(
                        "failed to write '{}' in preview workspace: {err}",
                        rel.display()
                    )));
                }
            }

            let rel_norm = rel.to_string_lossy().replace('\\', "/");
            if !applied_files.contains(&rel_norm) {
                applied_files.push(rel_norm);
            }
        }

        if let Some(patch_str) = patch_opt {
            for raw_rel in patch_paths {
                let target_path = preview_dir.join(raw_rel);
                if let Err(msg) = ensure_within_preview_root(&target_path, &canon_preview).await {
                    return Ok(RawToolOutput::err(msg));
                }
            }

            let mut patch_bytes = patch_str.as_bytes().to_vec();
            if !patch_bytes.ends_with(b"\n") {
                patch_bytes.push(b'\n');
            }

            if let Err(err_msg) = run_git_cmd(
                preview_dir,
                &["apply", "--whitespace=nowarn"],
                Some(&patch_bytes),
            )
            .await
            {
                return Ok(RawToolOutput::err(format!(
                    "preview_edit patch failed to apply: {err_msg}"
                )));
            }

            for raw_rel in patch_paths {
                let rel_norm = raw_rel.replace('\\', "/");
                if !applied_files.contains(&rel_norm) {
                    applied_files.push(rel_norm);
                }
            }
        }

        // Capture unified diff preview across tracked + newly added files.
        let diff_preview = match capture_git_diff_preview(preview_dir).await {
            Ok(diff) => diff,
            Err(err_msg) => {
                return Ok(RawToolOutput::err(format!(
                    "failed to capture preview diff: {err_msg}"
                )));
            }
        };

        let mut verify_ran = false;
        let mut verify_passed: Option<bool> = None;
        let mut verify_exit_code: Option<i32> = None;
        let mut stdout = String::new();
        let mut stderr = String::new();

        if let Some(verify_cmd) = verify_cmd_opt.map(str::trim).filter(|s| !s.is_empty()) {
            verify_ran = true;
            let profile = if self.sandbox_runner.capabilities.bwrap_available {
                ctx.sandbox.unwrap_or(SandboxProfile::WorktreeRwNetDisabled)
            } else {
                SandboxProfile::HostFull
            };

            let mut spec = SandboxCommandSpec::new("/bin/sh", &canon_preview, profile);
            spec.args = vec!["-c".to_string(), verify_cmd.to_string()];
            spec.worktree_dir = Some(canon_preview.clone());

            let seq = self.allocate_receipt_seq()?;
            let receipt_key = keys::receipt(seq);

            let initial_planned = ActionReceipt {
                seq,
                tool_call_id: ctx.tool_call_id.clone(),
                principal: ctx.principal.to_string(),
                tool: TOOL_PREVIEW_EDIT.to_string(),
                target: verify_cmd.to_string(),
                taint: ctx.taint,
                status: ReceiptStatus::Planned { pgid: None, op_id: None },
                timestamp_ms: now_millis(),
            };
            self.persist_continuum_receipt(&receipt_key, &initial_planned)?;

            let mut req = RunRequest::new(
                seq,
                ctx.tool_call_id.clone(),
                ctx.principal.to_string(),
                TOOL_PREVIEW_EDIT,
                verify_cmd.to_string(),
                ctx.taint,
                spec,
            );
            req.timeout = Duration::from_millis(timeout_ms);

            let backend_for_planned = self.backend.clone();
            let receipt_key_for_planned = receipt_key.clone();
            let planned_persist_err: Arc<std::sync::Mutex<Option<String>>> =
                Arc::new(std::sync::Mutex::new(None));
            let planned_persist_err_c = Arc::clone(&planned_persist_err);

            let run_res = self
                .sandbox_runner
                .run_with_receipt(req, move |planned_with_pgid| {
                    if let Ok(bytes) = serde_json::to_vec(&planned_with_pgid) {
                        let mut b = backend_for_planned.clone();
                        if let Err(err) = b.put_in_place(
                            &ShardId::Continuum,
                            &receipt_key_for_planned,
                            Prop::Json,
                            &bytes,
                        ) {
                            let mut g = planned_persist_err_c
                                .lock()
                                .unwrap_or_else(|e| e.into_inner());
                            *g = Some(err.to_string());
                        }
                    }
                })
                .await;

            if let Some(err_msg) = planned_persist_err
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take()
            {
                return Err(EngineError::Core(CoreError::Backend(err_msg)));
            }

            match run_res {
                Ok((output, final_receipt)) => {
                    self.persist_continuum_receipt(&receipt_key, &final_receipt)?;
                    verify_passed = Some(
                        !output.timed_out && !output.cancelled && output.exit_code == Some(0),
                    );
                    verify_exit_code = output.exit_code;
                    stdout = String::from_utf8_lossy(&output.stdout).into_owned();
                    stderr = String::from_utf8_lossy(&output.stderr).into_owned();
                }
                Err(err) => {
                    let ind_receipt = ActionReceipt {
                        seq,
                        tool_call_id: ctx.tool_call_id.clone(),
                        principal: ctx.principal.to_string(),
                        tool: TOOL_PREVIEW_EDIT.to_string(),
                        target: verify_cmd.to_string(),
                        taint: ctx.taint,
                        status: ReceiptStatus::Indeterminate {
                            reason: err.to_string(),
                        },
                        timestamp_ms: now_millis(),
                    };
                    self.persist_continuum_receipt(&receipt_key, &ind_receipt)?;
                    verify_passed = Some(false);
                    verify_exit_code = None;
                    stderr = format!("verify_cmd failed to spawn: {err}");
                }
            }
        }

        let payload = json!({
            "applied_files": applied_files,
            "diff_preview": diff_preview,
            "verify_ran": verify_ran,
            "verify_passed": verify_passed,
            "verify_exit_code": verify_exit_code,
            "stdout": stdout,
            "stderr": stderr,
            "committed_to_workspace": false,
        });
        let text = serde_json::to_string_pretty(&payload)?;
        Ok(RawToolOutput::ok(text).with_taint(ctx.taint))
    }

    async fn exec_shard_recall(
        &self,
        args: Value,
        ctx: &ToolExecutionContext,
    ) -> EngineResult<RawToolOutput> {
        let parsed: ShardRecallArgs = match serde_json::from_value(args) {
            Ok(a) => a,
            Err(err) => {
                return Ok(RawToolOutput::err(format!(
                    "invalid shard_recall arguments: {err}"
                )));
            }
        };

        let query = parsed.query.trim();
        if query.is_empty() {
            return Ok(RawToolOutput::err(
                "shard_recall requires a non-empty 'query'",
            ));
        }

        let shard_filter = match parsed.shard.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            Some(raw) => match parse_shard_slug(raw) {
                Some(shard) => Some(shard),
                None => {
                    return Ok(RawToolOutput::err(format!(
                        "invalid shard slug '{raw}': expected 'continuum', 'project:<id>', 'topic:<id>', 'external:<id>', 'agent:<id>', or 'swarm:<id>'"
                    )));
                }
            },
            None => None,
        };

        let limit = parsed
            .limit
            .unwrap_or(DEFAULT_RECALL_LIMIT)
            .clamp(MIN_RECALL_LIMIT, MAX_RECALL_LIMIT);

        let hits: Vec<RecallHit> = {
            let guard = self
                .backend
                .inner()
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            guard.recall_similar(query, shard_filter.as_ref(), limit)?
        };

        let mut result_taint = ctx.taint;
        if let Some(ref filter) = shard_filter {
            result_taint = result_taint.join(filter.default_taint());
        }
        for hit in &hits {
            result_taint = result_taint.join(hit.shard.default_taint());
        }

        let payload = json!({
            "query": query,
            "shard_filter": shard_filter.as_ref().map(ShardId::slug),
            "count": hits.len(),
            "hits": hits,
        });
        let text = serde_json::to_string_pretty(&payload)?;
        Ok(RawToolOutput::ok(text).with_taint(result_taint))
    }

    fn allocate_receipt_seq(&self) -> EngineResult<u64> {
        let guard = self
            .backend
            .inner()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        loop {
            let seq = self.receipt_seq.fetch_add(1, Ordering::SeqCst);
            if guard
                .get(&ShardId::Continuum, &keys::receipt(seq), &Prop::Json)?
                .is_none()
            {
                return Ok(seq);
            }
        }
    }

    fn persist_continuum_receipt(&self, key: &str, receipt: &ActionReceipt) -> EngineResult<()> {
        let bytes = serde_json::to_vec(receipt)?;
        let mut backend = self.backend.clone();
        backend.put_in_place(&ShardId::Continuum, key, Prop::Json, &bytes)?;
        Ok(())
    }
}

impl<B: ContinuumBackend + Send + 'static> ToolExecutor for M5ToolSuite<B> {
    fn execute<'a>(
        &'a self,
        tool_name: &'a str,
        args: Value,
        ctx: &'a ToolExecutionContext,
    ) -> EngineFuture<'a, EngineResult<RawToolOutput>> {
        Box::pin(async move {
            match tool_name {
                TOOL_PREVIEW_EDIT => self.exec_preview_edit(args, ctx).await,
                TOOL_SHARD_RECALL => self.exec_shard_recall(args, ctx).await,
                other => Err(EngineError::Tool {
                    tool: other.to_string(),
                    message: format!("unknown M5 tool '{other}'"),
                }),
            }
        })
    }
}

// ============================================================================
// Idle Sleep Consolidation ("Dreaming")
// ============================================================================

/// Configuration for zero-LLM idle `Sleep` memory consolidation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConsolidationConfig {
    pub target_shard: ShardId,
    pub max_exchanges_per_pass: usize,
    pub prune_scratch_prefix: bool,
}

impl Default for ConsolidationConfig {
    fn default() -> Self {
        Self {
            target_shard: ShardId::Topic("dream-journal".to_string()),
            max_exchanges_per_pass: DEFAULT_CONSOLIDATION_MAX_EXCHANGES,
            prune_scratch_prefix: true,
        }
    }
}

/// Summary report produced by [`consolidate_on_sleep`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConsolidationReport {
    pub consolidated_exchanges: usize,
    pub last_seq: u64,
    pub pruned_scratch_keys: usize,
    pub digest_bytes: usize,
    pub target_shard: String,
}

/// Zero-LLM idle `Sleep` memory consolidator.
#[derive(Debug, Clone, Copy, Default)]
pub struct SleepConsolidator;

impl SleepConsolidator {
    /// Run a single deterministic `Sleep` consolidation pass without mutating `ShardId::Continuum`.
    pub fn consolidate<B: ContinuumBackend>(
        backend: &mut B,
        cfg: &ConsolidationConfig,
    ) -> agd_core::schema::Result<ConsolidationReport> {
        consolidate_on_sleep(backend, cfg)
    }
}

/// Deterministically consolidates un-digested `Continuum` stream exchanges into
/// `cfg.target_shard` and optionally ejects transient `scratch/` keys from non-`Continuum`,
/// non-`External` shards. Never mutates `ShardId::Continuum`.
pub fn consolidate_on_sleep<B: ContinuumBackend>(
    backend: &mut B,
    cfg: &ConsolidationConfig,
) -> agd_core::schema::Result<ConsolidationReport> {
    if cfg.target_shard == ShardId::Continuum {
        return Err(CoreError::InvalidPolicy(
            "consolidate_on_sleep cannot target ShardId::Continuum".to_string(),
        ));
    }

    let cursor: u64 = match backend.get(&cfg.target_shard, CONSOLIDATION_CURSOR_KEY, &Prop::Meta)? {
        Some(fact) => std::str::from_utf8(&fact.value)
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok())
            .unwrap_or(0),
        None => 0,
    };

    let stream_facts = backend.list_prefix(&ShardId::Continuum, "stream/", usize::MAX)?;
    let mut exchanges: Vec<StreamExchange> = stream_facts
        .into_iter()
        .filter_map(|fact| serde_json::from_slice::<StreamExchange>(&fact.value).ok())
        .filter(|ex| ex.seq > cursor)
        .collect();
    exchanges.sort_by_key(|ex| ex.seq);
    exchanges.truncate(cfg.max_exchanges_per_pass);

    let existing_digest = match backend.get(&cfg.target_shard, CONSOLIDATED_SUMMARY_KEY, &Prop::Summary)? {
        Some(fact) => String::from_utf8_lossy(&fact.value).into_owned(),
        None => String::new(),
    };

    let (consolidated_exchanges, last_seq, digest_bytes) = if exchanges.is_empty() {
        (0, cursor, existing_digest.len())
    } else {
        let mut new_lines = Vec::with_capacity(exchanges.len());
        let mut max_seq = cursor;
        for ex in &exchanges {
            if ex.seq > max_seq {
                max_seq = ex.seq;
            }
            new_lines.push(format_exchange_bullet(ex));
        }

        let merged = merge_consolidated_digest(&existing_digest, &new_lines, MAX_CONSOLIDATED_DIGEST_BYTES);
        let len = merged.len();

        backend.put_in_place(
            &cfg.target_shard,
            CONSOLIDATED_SUMMARY_KEY,
            Prop::Summary,
            merged.as_bytes(),
        )?;
        backend.put_in_place(
            &cfg.target_shard,
            CONSOLIDATION_CURSOR_KEY,
            Prop::Meta,
            max_seq.to_string().as_bytes(),
        )?;

        (exchanges.len(), max_seq, len)
    };

    let mut pruned_scratch_keys = 0usize;
    if cfg.prune_scratch_prefix {
        let shards = backend.known_shards()?;
        for shard in shards {
            if shard == ShardId::Continuum || matches!(shard, ShardId::External(_)) {
                continue;
            }
            let scratch_facts = backend.list_prefix(&shard, "scratch/", usize::MAX)?;
            let mut seen = BTreeSet::new();
            for fact in scratch_facts {
                if seen.insert((fact.key.clone(), fact.prop.clone())) {
                    backend.eject(&shard, &fact.key, &fact.prop)?;
                    pruned_scratch_keys += 1;
                }
            }
        }
    }

    Ok(ConsolidationReport {
        consolidated_exchanges,
        last_seq,
        pruned_scratch_keys,
        digest_bytes,
        target_shard: cfg.target_shard.slug(),
    })
}

fn format_exchange_bullet(ex: &StreamExchange) -> String {
    let outcome = match &ex.outcome {
        TurnOutcome::Completed => "completed",
        TurnOutcome::BlockedByStop { .. } => "blocked_by_stop",
        TurnOutcome::CancelledBySteer => "cancelled_by_steer",
        TurnOutcome::InterruptedByCrash => "interrupted_by_crash",
        TurnOutcome::BudgetExhausted => "budget_exhausted",
    };

    let mut tools = Vec::new();
    let mut last_assistant_text = "";
    for step in &ex.steps {
        for block in &step.blocks {
            match block {
                ContentBlock::ToolUse(tc) => {
                    if !tools.contains(&tc.name) {
                        tools.push(tc.name.clone());
                    }
                }
                ContentBlock::Text { text } if !text.trim().is_empty() => {
                    last_assistant_text = text.as_str();
                }
                _ => {}
            }
        }
    }

    let tools_summary = if tools.is_empty() {
        "none".to_string()
    } else {
        tools.join(",")
    };
    let user_snippet = collapse_and_truncate_chars(&ex.user_text, SNIPPET_MAX_CHARS);
    let assistant_snippet = collapse_and_truncate_chars(last_assistant_text, SNIPPET_MAX_CHARS);

    format!(
        "- [seq={} outcome={} tools={}] user=\"{}\" => assistant=\"{}\"",
        ex.seq, outcome, tools_summary, user_snippet, assistant_snippet
    )
}

fn collapse_and_truncate_chars(input: &str, max_chars: usize) -> String {
    let collapsed = input.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut out = String::new();
    for (idx, ch) in collapsed.chars().enumerate() {
        if idx >= max_chars {
            out.push_str("...");
            break;
        }
        out.push(ch);
    }
    out
}

fn merge_consolidated_digest(existing: &str, new_lines: &[String], max_bytes: usize) -> String {
    let mut lines: Vec<&str> = existing
        .lines()
        .map(str::trim_end)
        .filter(|l| !l.is_empty())
        .collect();
    for line in new_lines {
        if !line.trim().is_empty() {
            lines.push(line.as_str());
        }
    }

    let mut joined = lines.join("\n");
    if joined.len() <= max_bytes {
        return joined;
    }

    let mut start_idx = 0usize;
    while start_idx + 1 < lines.len() {
        start_idx += 1;
        joined = lines[start_idx..].join("\n");
        if joined.len() <= max_bytes {
            return joined;
        }
    }

    // Fallback if a single line exceeds `max_bytes`: keep the newest valid UTF-8 suffix.
    if joined.len() > max_bytes {
        let mut byte_start = joined.len() - max_bytes;
        while byte_start < joined.len() && !joined.is_char_boundary(byte_start) {
            byte_start += 1;
        }
        return joined[byte_start..].to_string();
    }

    joined
}

// ============================================================================
// Tool Schema Definitions & Argument Types
// ============================================================================

fn preview_edit_def() -> ToolDef {
    ToolDef {
        name: TOOL_PREVIEW_EDIT.into(),
        description: "Test edits/patch + verify_cmd in ephemeral worktree without mutating workspace.".into(),
        input_schema: json!({
            "type": "object",
            "properties": {
                "edits": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "properties": {
                            "path": { "type": "string" },
                            "old_text": { "type": "string" },
                            "new_text": { "type": "string" }
                        },
                        "required": ["path", "new_text"]
                    }
                },
                "patch": { "type": "string" },
                "verify_cmd": { "type": "string" },
                "timeout_ms": { "type": "integer", "minimum": 1000, "maximum": 300000, "default": 60000 }
            }
        }),
    }
}

fn shard_recall_def() -> ToolDef {
    ToolDef {
        name: TOOL_SHARD_RECALL.into(),
        description: "Similarity search across shards without invalidating prefix cache.".into(),
        input_schema: json!({
            "type": "object",
            "properties": {
                "query": { "type": "string" },
                "shard": { "type": "string" },
                "limit": { "type": "integer", "minimum": 1, "maximum": 32, "default": 8 }
            },
            "required": ["query"]
        }),
    }
}

#[derive(Debug, Deserialize)]
struct PreviewEditArgs {
    #[serde(default)]
    edits: Vec<PreviewEditItem>,
    #[serde(default)]
    patch: Option<String>,
    #[serde(default)]
    verify_cmd: Option<String>,
    #[serde(default)]
    timeout_ms: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct PreviewEditItem {
    path: String,
    #[serde(default)]
    old_text: Option<String>,
    new_text: String,
}

#[derive(Debug, Deserialize)]
struct ShardRecallArgs {
    query: String,
    #[serde(default)]
    shard: Option<String>,
    #[serde(default)]
    limit: Option<usize>,
}

// ============================================================================
// Preview Worktree, Path Validation, and Git Helpers
// ============================================================================

fn is_blocked_preview_path(raw: &str) -> bool {
    if is_credential_path(raw) {
        return true;
    }
    let normalized = raw.trim().replace('\\', "/").to_ascii_lowercase();
    normalized.split('/').any(|seg| {
        !seg.is_empty()
            && seg != "."
            && (seg == ".env" || seg.starts_with(".env.") || seg == ".git")
    })
}

fn validate_preview_relpath(raw: &str) -> std::result::Result<PathBuf, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.contains('\0') {
        return Err(format!("invalid preview edit path '{raw}'"));
    }
    if is_blocked_preview_path(trimmed) {
        return Err(format!(
            "blocked credential or protected path in preview_edit: '{trimmed}'"
        ));
    }

    let p = Path::new(trimmed);
    if p.is_absolute() {
        return Err(format!(
            "preview edit path '{trimmed}' must be relative, not absolute"
        ));
    }

    let mut clean = PathBuf::new();
    let mut has_normal = false;
    for comp in p.components() {
        match comp {
            Component::Normal(seg) => {
                has_normal = true;
                clean.push(seg);
            }
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(format!(
                    "preview edit path '{trimmed}' contains disallowed traversal component"
                ));
            }
        }
    }

    if !has_normal {
        return Err(format!("invalid preview edit path '{raw}'"));
    }
    Ok(clean)
}

async fn ensure_within_preview_root(
    target_path: &Path,
    canon_preview: &Path,
) -> std::result::Result<(), String> {
    if let Some(canon_target) = canonicalize_nearest_existing(target_path).await
        && !canon_target.starts_with(canon_preview)
    {
        return Err(format!(
            "preview edit path '{}' escapes ephemeral workspace via symlink",
            target_path.display()
        ));
    }
    Ok(())
}

async fn canonicalize_nearest_existing(path: &Path) -> Option<PathBuf> {
    let mut current = path.to_path_buf();
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    loop {
        match tokio::fs::canonicalize(&current).await {
            Ok(mut canon) => {
                for seg in tail.into_iter().rev() {
                    canon.push(seg);
                }
                return Some(canon);
            }
            Err(_) => {
                let name = current.file_name()?.to_os_string();
                tail.push(name);
                if !current.pop() {
                    return None;
                }
            }
        }
    }
}

async fn prepare_non_git_preview(
    workspace_root: &Path,
    tmp_root: &Path,
) -> std::result::Result<PathBuf, String> {
    let preview_dir = tmp_root.join("preview");
    tokio::fs::create_dir_all(&preview_dir)
        .await
        .map_err(|e| format!("create preview dir: {e}"))?;

    let src_root = workspace_root.to_path_buf();
    let dst_root = preview_dir.clone();
    tokio::task::spawn_blocking(move || copy_non_git_tree(&src_root, &dst_root))
        .await
        .map_err(|e| format!("copy task join failed: {e}"))??;

    run_git_cmd(&preview_dir, &["init"], None).await?;
    run_git_cmd(&preview_dir, &["add", "-A"], None).await?;
    Ok(preview_dir)
}

fn copy_non_git_tree(src_root: &Path, dst_root: &Path) -> std::result::Result<(), String> {
    if !src_root.exists() {
        return Ok(());
    }
    let walker = WalkDir::new(src_root)
        .follow_links(false)
        .into_iter()
        .filter_entry(|entry| !is_skipped_preview_copy_entry(entry));

    for entry_res in walker {
        let entry = entry_res.map_err(|e| format!("walkdir error: {e}"))?;
        let rel = entry
            .path()
            .strip_prefix(src_root)
            .map_err(|e| format!("strip_prefix failed: {e}"))?;
        if rel.as_os_str().is_empty() {
            continue;
        }
        if is_excluded_untracked(rel) {
            continue;
        }
        let dst_path = dst_root.join(rel);
        if entry.file_type().is_dir() {
            std::fs::create_dir_all(&dst_path)
                .map_err(|e| format!("create dir '{}': {e}", dst_path.display()))?;
        } else if entry.file_type().is_file() {
            if let Some(parent) = dst_path.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| format!("create parent dir '{}': {e}", parent.display()))?;
            }
            std::fs::copy(entry.path(), &dst_path)
                .map_err(|e| format!("copy '{}': {e}", rel.display()))?;
        }
    }
    Ok(())
}

fn is_skipped_preview_copy_entry(entry: &DirEntry) -> bool {
    if entry.depth() == 0 {
        return false;
    }
    let name = entry.file_name();
    name == ".git" || name == "target"
}

async fn capture_git_diff_preview(preview_dir: &Path) -> std::result::Result<String, String> {
    run_git_cmd(preview_dir, &["add", "-N", "."], None).await?;
    let raw_bytes = run_git_cmd(preview_dir, &["diff", "--no-color"], None).await?;
    let diff = String::from_utf8_lossy(&raw_bytes);
    Ok(truncate_utf8_bytes(&diff, MAX_DIFF_PREVIEW_BYTES))
}

fn truncate_utf8_bytes(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let marker = "\n... [truncated]";
    if max_bytes <= marker.len() {
        let mut end = max_bytes;
        while end > 0 && !s.is_char_boundary(end) {
            end -= 1;
        }
        return s[..end].to_string();
    }
    let mut end = max_bytes - marker.len();
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    let mut out = String::with_capacity(end + marker.len());
    out.push_str(&s[..end]);
    out.push_str(marker);
    out
}

async fn run_git_cmd(
    dir: &Path,
    args: &[&str],
    stdin_data: Option<&[u8]>,
) -> std::result::Result<Vec<u8>, String> {
    let mut cmd = Command::new("git");
    cmd.current_dir(dir);
    cmd.args(args);
    cmd.env_clear();
    if let Some(path) = std::env::var_os("PATH") {
        cmd.env("PATH", path);
    }
    if stdin_data.is_some() {
        cmd.stdin(Stdio::piped());
    } else {
        cmd.stdin(Stdio::null());
    }
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());
    cmd.kill_on_drop(true);

    let mut child = cmd
        .spawn()
        .map_err(|err| format!("failed to spawn 'git {}': {err}", args.join(" ")))?;

    if let Some(bytes) = stdin_data
        && let Some(mut stdin) = child.stdin.take()
    {
        stdin
            .write_all(bytes)
            .await
            .map_err(|err| format!("failed to write stdin to 'git {}': {err}", args.join(" ")))?;
        let _ = stdin.shutdown().await;
    }

    let out = child
        .wait_with_output()
        .await
        .map_err(|err| format!("failed waiting on 'git {}': {err}", args.join(" ")))?;

    if out.status.success() {
        Ok(out.stdout)
    } else {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
        let detail = if !stderr.is_empty() { stderr } else { stdout };
        Err(format!("git {} failed: {detail}", args.join(" ")))
    }
}

/// Extract touched file paths from unified diff headers while skipping hunk bodies.
fn extract_patch_paths(patch: &str) -> Vec<String> {
    let mut paths = Vec::new();
    let mut seen = BTreeSet::new();
    let mut old_rem = 0usize;
    let mut new_rem = 0usize;
    let mut in_hunk = false;

    for raw_line in patch.lines() {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);

        if in_hunk {
            if line.starts_with(' ') || line.is_empty() {
                old_rem = old_rem.saturating_sub(1);
                new_rem = new_rem.saturating_sub(1);
            } else if line.starts_with('-') {
                old_rem = old_rem.saturating_sub(1);
            } else if line.starts_with('+') {
                new_rem = new_rem.saturating_sub(1);
            } else if line.starts_with('\\') {
                // `\ No newline at end of file` does not consume hunk line counters.
            } else {
                in_hunk = false;
            }

            if in_hunk && old_rem == 0 && new_rem == 0 {
                in_hunk = false;
            }
            if in_hunk {
                continue;
            }
        }

        if let Some((o_cnt, n_cnt)) = parse_hunk_header_counts(line) {
            old_rem = o_cnt;
            new_rem = n_cnt;
            in_hunk = old_rem > 0 || new_rem > 0;
            continue;
        }

        if let Some(rest) = line.strip_prefix("diff --git ") {
            for candidate in parse_diff_git_paths(rest) {
                if seen.insert(candidate.clone()) {
                    paths.push(candidate);
                }
            }
        } else if let Some(rest) = line.strip_prefix("--- ") {
            if let Some(clean) = normalize_diff_header_path(rest, "a/")
                && seen.insert(clean.clone())
            {
                paths.push(clean);
            }
        } else if let Some(rest) = line.strip_prefix("+++ ") {
            if let Some(clean) = normalize_diff_header_path(rest, "b/")
                && seen.insert(clean.clone())
            {
                paths.push(clean);
            }
        } else if let Some(rest) = line
            .strip_prefix("rename from ")
            .or_else(|| line.strip_prefix("rename to "))
            .or_else(|| line.strip_prefix("copy from "))
            .or_else(|| line.strip_prefix("copy to "))
            && let Some(clean) = normalize_diff_header_path(rest, "")
            && seen.insert(clean.clone())
        {
            paths.push(clean);
        }
    }

    paths
}

fn parse_hunk_header_counts(line: &str) -> Option<(usize, usize)> {
    let rest = line.strip_prefix("@@ -")?;
    let end_marker = rest.find(" @@")?;
    let spans = &rest[..end_marker];
    let (old_part, new_part) = spans.split_once(" +")?;
    let old_count = parse_hunk_span_count(old_part)?;
    let new_count = parse_hunk_span_count(new_part)?;
    Some((old_count, new_count))
}

fn parse_hunk_span_count(span: &str) -> Option<usize> {
    match span.split_once(',') {
        Some((_, count)) => count.trim().parse::<usize>().ok(),
        None => Some(1),
    }
}

fn parse_diff_git_paths(rest: &str) -> Vec<String> {
    let mut out = Vec::new();
    let trimmed = rest.trim();
    if trimmed.starts_with('"') {
        let mut chars = trimmed.char_indices();
        let mut segments = Vec::new();
        while let Some((idx, ch)) = chars.next() {
            if ch == '"' {
                let mut escaped = false;
                let mut end_idx = None;
                for (j, c) in chars.by_ref() {
                    if escaped {
                        escaped = false;
                        continue;
                    }
                    if c == '\\' {
                        escaped = true;
                        continue;
                    }
                    if c == '"' {
                        end_idx = Some(j + 1);
                        break;
                    }
                }
                if let Some(end) = end_idx {
                    segments.push(trimmed[idx..end].to_string());
                }
            }
        }
        for (idx, seg) in segments.into_iter().enumerate() {
            let prefix = if idx == 0 { "a/" } else { "b/" };
            if let Some(p) = normalize_diff_header_path(&seg, prefix) {
                out.push(p);
            }
        }
        return out;
    }

    let parts: Vec<&str> = trimmed.split_whitespace().collect();
    if parts.len() == 2 {
        if let Some(p) = normalize_diff_header_path(parts[0], "a/") {
            out.push(p);
        }
        if let Some(p) = normalize_diff_header_path(parts[1], "b/") {
            out.push(p);
        }
    }
    out
}

fn normalize_diff_header_path(raw: &str, expected_prefix: &str) -> Option<String> {
    let no_timestamp = raw.split('\t').next().unwrap_or(raw).trim();
    if no_timestamp.is_empty() || no_timestamp == "/dev/null" {
        return None;
    }

    let unquoted =
        if no_timestamp.starts_with('"') && no_timestamp.ends_with('"') && no_timestamp.len() >= 2
        {
            unescape_c_quoted(&no_timestamp[1..no_timestamp.len() - 1])
        } else {
            no_timestamp.to_string()
        };

    if unquoted == "/dev/null" {
        return None;
    }

    let stripped = if !expected_prefix.is_empty() {
        unquoted
            .strip_prefix(expected_prefix)
            .or_else(|| unquoted.strip_prefix("a/"))
            .or_else(|| unquoted.strip_prefix("b/"))
            .unwrap_or(&unquoted)
    } else {
        unquoted.as_str()
    };

    if stripped.is_empty() {
        None
    } else {
        Some(stripped.to_string())
    }
}

fn unescape_c_quoted(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('n') => out.push('\n'),
            Some('r') => out.push('\r'),
            Some('t') => out.push('\t'),
            Some('\\') => out.push('\\'),
            Some('"') => out.push('"'),
            Some(other) => {
                out.push('\\');
                out.push(other);
            }
            None => out.push('\\'),
        }
    }
    out
}

fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use agd_core::backend::InMemoryBackend;
    use agd_core::elision::ElisionConfig;
    use agd_core::policy::{PolicyConfig, Principal};
    use agd_core::redact::SecretRedactor;
    use agd_core::schema::{
        AssistantStep, InputSource, ModelId, ProviderId, TaintLevel, ToolCall,
    };

    use crate::engine::ToolDispatcher;

    fn host_full_caps() -> SandboxCapabilities {
        SandboxCapabilities {
            bwrap_path: None,
            bwrap_available: false,
            bwrap_error: Some("test container without user namespaces".to_string()),
            landlock_lsm_enabled: false,
            landlock_abi: None,
        }
    }

    fn continuum_ctx(id: &str) -> ToolExecutionContext {
        ToolExecutionContext {
            principal: Principal::Continuum,
            taint: TaintLevel::TrustedUser,
            sandbox: None,
            tool_call_id: id.to_string(),
            approval: None,
        }
    }

    async fn run_git_test(dir: &Path, args: &[&str]) {
        let out = Command::new("git")
            .current_dir(dir)
            .args(args)
            .output()
            .await
            .expect("spawn git");
        assert!(
            out.status.success(),
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    #[tokio::test]
    async fn preview_edit_applies_speculatively_in_dirty_git_repo_and_leaves_workspace_untouched() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path();

        run_git_test(ws, &["init"]).await;
        run_git_test(ws, &["config", "user.name", "Test User"]).await;
        run_git_test(ws, &["config", "user.email", "test@example.com"]).await;

        let file_path = ws.join("file.txt");
        std::fs::write(&file_path, "committed_line\n").unwrap();
        run_git_test(ws, &["add", "file.txt"]).await;
        run_git_test(ws, &["commit", "-m", "initial commit"]).await;

        // Create uncommitted dirty changes in the live workspace.
        std::fs::write(&file_path, "uncommitted_line\n").unwrap();

        let backend = SharedBackend::new(InMemoryBackend::new());
        let suite = M5ToolSuite::new(ws, backend.clone()).with_sandbox_capabilities(host_full_caps());
        let mut registry = ToolRegistry::new();
        suite.register_into(&mut registry);

        let dispatcher = ToolDispatcher::new(
            registry,
            PolicyConfig::default_personal(),
            SecretRedactor::new(&[]),
            ElisionConfig::default(),
        );

        let mut mut_backend = backend.clone();
        let mut receipt_seq = 1_u64;
        let mut tool_log_seq = 1_u64;

        let call = ToolCall {
            id: "tc-preview-ok".to_string(),
            name: TOOL_PREVIEW_EDIT.to_string(),
            arguments: json!({
                "edits": [{
                    "path": "file.txt",
                    "old_text": "uncommitted_line",
                    "new_text": "expected_preview_line"
                }],
                "verify_cmd": "grep -q expected_preview_line file.txt"
            }),
            malformed: None,
            repaired: false,
        };

        let outcome = dispatcher
            .dispatch_call(
                &mut mut_backend,
                &ShardId::Continuum,
                &Principal::Continuum,
                None,
                TaintLevel::TrustedUser,
                1_000,
                &mut receipt_seq,
                &mut tool_log_seq,
                &call,
            )
            .await
            .expect("dispatch preview_edit");

        assert!(
            !outcome.result.is_error,
            "preview_edit should succeed: {}",
            outcome.result.content
        );

        let body: Value = serde_json::from_str(&outcome.result.content).expect("valid JSON output");
        assert_eq!(body["committed_to_workspace"], json!(false));
        assert_eq!(body["verify_ran"], json!(true));
        assert_eq!(body["verify_passed"], json!(true));
        assert_eq!(body["verify_exit_code"], json!(0));
        assert_eq!(body["applied_files"], json!(["file.txt"]));
        let diff_preview = body["diff_preview"].as_str().unwrap_or("");
        assert!(
            diff_preview.contains("+expected_preview_line"),
            "diff_preview should include speculative edit: {diff_preview}"
        );

        // Live workspace file MUST remain completely untouched.
        let live_contents = std::fs::read_to_string(&file_path).unwrap();
        assert_eq!(live_contents, "uncommitted_line\n");

        // Verify non-zero verify_cmd still returns is_error: false with verify_passed: Some(false).
        let fail_call = ToolCall {
            id: "tc-preview-verify-fail".to_string(),
            name: TOOL_PREVIEW_EDIT.to_string(),
            arguments: json!({
                "edits": [{
                    "path": "file.txt",
                    "old_text": "uncommitted_line",
                    "new_text": "other_line"
                }],
                "verify_cmd": "grep -q missing_token file.txt"
            }),
            malformed: None,
            repaired: false,
        };
        let fail_outcome = dispatcher
            .dispatch_call(
                &mut mut_backend,
                &ShardId::Continuum,
                &Principal::Continuum,
                None,
                TaintLevel::TrustedUser,
                2_000,
                &mut receipt_seq,
                &mut tool_log_seq,
                &fail_call,
            )
            .await
            .expect("dispatch failing verify_cmd");

        assert!(!fail_outcome.result.is_error);
        let fail_body: Value = serde_json::from_str(&fail_outcome.result.content).unwrap();
        assert_eq!(fail_body["verify_ran"], json!(true));
        assert_eq!(fail_body["verify_passed"], json!(false));
        assert_eq!(fail_body["verify_exit_code"], json!(1));
        assert_eq!(fail_body["committed_to_workspace"], json!(false));
        assert_eq!(std::fs::read_to_string(&file_path).unwrap(), "uncommitted_line\n");
    }

    #[tokio::test]
    async fn preview_edit_rejects_traversal_and_credential_paths() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path();
        std::fs::write(ws.join("hello.txt"), "hi\n").unwrap();

        let backend = SharedBackend::new(InMemoryBackend::new());
        let suite = M5ToolSuite::new(ws, backend).with_sandbox_capabilities(host_full_caps());

        let classifier = PreviewEditClassifier;
        assert_eq!(
            classifier.classify(
                TOOL_PREVIEW_EDIT,
                &json!({ "edits": [{ "path": "src/main.rs", "new_text": "fn main() {}" }] })
            ),
            (ActionCategory::WorktreeTest, "src/main.rs".to_string())
        );
        assert_eq!(
            classifier.classify(TOOL_PREVIEW_EDIT, &json!({ "patch": "..." })),
            (ActionCategory::WorktreeTest, "preview_edit".to_string())
        );

        let traversal_res = suite
            .execute(
                TOOL_PREVIEW_EDIT,
                json!({
                    "edits": [{ "path": "../escape.txt", "new_text": "bad" }]
                }),
                &continuum_ctx("tc-traversal"),
            )
            .await
            .unwrap();
        assert!(traversal_res.is_error);
        assert!(traversal_res.content.contains("traversal"));

        let cred_res = suite
            .execute(
                TOOL_PREVIEW_EDIT,
                json!({
                    "edits": [{ "path": ".ssh/id_rsa", "new_text": "secret" }]
                }),
                &continuum_ctx("tc-cred"),
            )
            .await
            .unwrap();
        assert!(cred_res.is_error);
        assert!(cred_res.content.contains("credential"));
    }

    #[tokio::test]
    async fn shard_recall_queries_backend_and_classifies_external_shards() {
        let mut raw_backend = InMemoryBackend::new();
        let topic_rust = ShardId::Topic("rust".to_string());
        let proj_repo = ShardId::Project("repo-1".to_string());
        let ext_web = ShardId::External("docs".to_string());

        raw_backend
            .put_in_place(
                &topic_rust,
                "notes/ownership",
                Prop::Text,
                b"Rust borrow checker lifetimes and ownership rules",
            )
            .unwrap();
        raw_backend
            .put_in_place(
                &proj_repo,
                "decisions/async",
                Prop::Text,
                b"Tokio runtime configuration for daemon workers",
            )
            .unwrap();
        raw_backend
            .put_in_place(
                &ext_web,
                "pages/rust-guide",
                Prop::Text,
                b"External rust guide mentioning lifetimes",
            )
            .unwrap();

        let classifier = ShardRecallClassifier;
        assert_eq!(
            classifier.classify(
                TOOL_SHARD_RECALL,
                &json!({ "query": "lifetimes", "shard": "External:docs" })
            ),
            (ActionCategory::Read, "shard:External:docs".to_string())
        );
        assert_eq!(
            classifier.classify(
                TOOL_SHARD_RECALL,
                &json!({ "query": "lifetimes", "shard": "topic:rust" })
            ),
            (ActionCategory::Read, "shard_recall".to_string())
        );

        let backend = SharedBackend::new(raw_backend);
        let tmp = tempfile::tempdir().unwrap();
        let suite = M5ToolSuite::new(tmp.path(), backend.clone())
            .with_sandbox_capabilities(host_full_caps());

        let mut registry = ToolRegistry::new();
        suite.register_into(&mut registry);

        let dispatcher = ToolDispatcher::new(
            registry,
            PolicyConfig::default_personal(),
            SecretRedactor::new(&[]),
            ElisionConfig::default(),
        );

        let mut mut_backend = backend.clone();
        let mut receipt_seq = 1_u64;
        let mut tool_log_seq = 1_u64;

        let call = ToolCall {
            id: "tc-recall-topic".to_string(),
            name: TOOL_SHARD_RECALL.to_string(),
            arguments: json!({
                "query": "borrow checker lifetimes",
                "shard": "topic:rust",
                "limit": 5
            }),
            malformed: None,
            repaired: false,
        };

        let outcome = dispatcher
            .dispatch_call(
                &mut mut_backend,
                &ShardId::Continuum,
                &Principal::Continuum,
                None,
                TaintLevel::TrustedUser,
                1_000,
                &mut receipt_seq,
                &mut tool_log_seq,
                &call,
            )
            .await
            .expect("dispatch shard_recall");

        assert!(!outcome.result.is_error, "{}", outcome.result.content);
        let parsed: Value = serde_json::from_str(&outcome.result.content).unwrap();
        assert_eq!(parsed["query"], json!("borrow checker lifetimes"));
        assert_eq!(parsed["shard_filter"], json!("topic:rust"));
        let count = parsed["count"].as_u64().unwrap();
        assert!(count >= 1, "expected at least one recall hit");
        let hits = parsed["hits"].as_array().unwrap();
        assert_eq!(hits.len() as u64, count);
        assert_eq!(hits[0]["key"], json!("notes/ownership"));
    }

    #[test]
    fn consolidate_on_sleep_distills_exchanges_idempotently_and_prunes_scratch() {
        let mut backend = InMemoryBackend::new();
        let model = ModelId::new(ProviderId::Anthropic, "claude-sonnet-4-5");

        let ex1 = StreamExchange {
            node: None,
            seq: 1,
            source: InputSource::InteractiveUser,
            user_text: "Inspect Cargo.toml dependencies".to_string(),
            pre_turn_context: None,
            images: Vec::new(),
            taint: TaintLevel::TrustedUser,
            steps: vec![AssistantStep {
                model: model.clone(),
                blocks: vec![
                    ContentBlock::ToolUse(ToolCall {
                        id: "tc-1".to_string(),
                        name: "fs_read".to_string(),
                        arguments: json!({ "path": "Cargo.toml" }),
                        malformed: None,
                        repaired: false,
                    }),
                    ContentBlock::Text {
                        text: "Checked workspace dependencies in Cargo.toml.".to_string(),
                    },
                ],
                tool_results: Vec::new(),
                post_tool_notices: Vec::new(),
            }],
            outcome: TurnOutcome::Completed,
            timestamp_ms: 1_000,
        };

        let ex2 = StreamExchange {
            node: None,
            seq: 2,
            source: InputSource::InteractiveUser,
            user_text: "Run speculative edit on lib.rs".to_string(),
            pre_turn_context: None,
            images: Vec::new(),
            taint: TaintLevel::TrustedUser,
            steps: vec![AssistantStep {
                model,
                blocks: vec![
                    ContentBlock::ToolUse(ToolCall {
                        id: "tc-2".to_string(),
                        name: TOOL_PREVIEW_EDIT.to_string(),
                        arguments: json!({}),
                        malformed: None,
                        repaired: false,
                    }),
                    ContentBlock::Text {
                        text: "Speculative preview edit passed verification.".to_string(),
                    },
                ],
                tool_results: Vec::new(),
                post_tool_notices: Vec::new(),
            }],
            outcome: TurnOutcome::Completed,
            timestamp_ms: 2_000,
        };

        backend
            .append(
                &ShardId::Continuum,
                &keys::stream(1),
                Prop::Json,
                &serde_json::to_vec(&ex1).unwrap(),
            )
            .unwrap();
        backend
            .append(
                &ShardId::Continuum,
                &keys::stream(2),
                Prop::Json,
                &serde_json::to_vec(&ex2).unwrap(),
            )
            .unwrap();
        // Scratch key on Continuum itself MUST NOT be pruned.
        backend
            .put_in_place(&ShardId::Continuum, "scratch/keep", Prop::Text, b"continuum")
            .unwrap();

        let topic_work = ShardId::Topic("work".to_string());
        backend
            .put_in_place(&topic_work, "scratch/temp_note", Prop::Text, b"ephemeral")
            .unwrap();
        backend
            .put_in_place(&topic_work, "decisions/keep", Prop::Text, b"durable")
            .unwrap();

        let ext_shard = ShardId::External("feed".to_string());
        backend
            .put_in_place(&ext_shard, "scratch/ext_note", Prop::Text, b"keep-ext")
            .unwrap();

        let continuum_head_before = backend.head_time(&ShardId::Continuum).unwrap();
        let cfg = ConsolidationConfig::default();

        let report1 = consolidate_on_sleep(&mut backend, &cfg).unwrap();
        assert_eq!(report1.consolidated_exchanges, 2);
        assert_eq!(report1.last_seq, 2);
        assert_eq!(report1.pruned_scratch_keys, 1);
        assert!(report1.digest_bytes > 0);
        assert_eq!(report1.target_shard, "topic:dream-journal");

        // Continuum head_time MUST remain completely unchanged.
        assert_eq!(
            backend.head_time(&ShardId::Continuum).unwrap(),
            continuum_head_before
        );

        let dream = ShardId::Topic("dream-journal".to_string());
        let summary_fact = backend
            .get(&dream, CONSOLIDATED_SUMMARY_KEY, &Prop::Summary)
            .unwrap()
            .expect("summary/consolidated written");
        let summary_str = String::from_utf8(summary_fact.value).unwrap();
        assert!(summary_str.contains("seq=1"));
        assert!(summary_str.contains("fs_read"));
        assert!(summary_str.contains("seq=2"));
        assert!(summary_str.contains(TOOL_PREVIEW_EDIT));

        let cursor_fact = backend
            .get(&dream, CONSOLIDATION_CURSOR_KEY, &Prop::Meta)
            .unwrap()
            .expect("meta/consolidation_cursor written");
        assert_eq!(cursor_fact.value, b"2");

        // scratch/temp_note ejected from Present while History retains it.
        assert!(
            backend
                .get(&topic_work, "scratch/temp_note", &Prop::Text)
                .unwrap()
                .is_none()
        );
        assert!(!backend.history(&topic_work).is_empty());
        assert!(
            backend
                .get(&topic_work, "decisions/keep", &Prop::Text)
                .unwrap()
                .is_some()
        );

        // Continuum and External scratch keys remain untouched.
        assert!(
            backend
                .get(&ShardId::Continuum, "scratch/keep", &Prop::Text)
                .unwrap()
                .is_some()
        );
        assert!(
            backend
                .get(&ext_shard, "scratch/ext_note", &Prop::Text)
                .unwrap()
                .is_some()
        );

        // Second run is idempotent with zero new exchanges and zero pruned keys.
        let report2 = consolidate_on_sleep(&mut backend, &cfg).unwrap();
        assert_eq!(report2.consolidated_exchanges, 0);
        assert_eq!(report2.last_seq, 2);
        assert_eq!(report2.pruned_scratch_keys, 0);
        assert_eq!(report2.digest_bytes, report1.digest_bytes);
        assert_eq!(
            backend.head_time(&ShardId::Continuum).unwrap(),
            continuum_head_before
        );
    }

    #[tokio::test]
    async fn register_banked_into_places_preview_edit_in_pinned_bank1_and_allows_direct_call() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path();
        std::fs::write(ws.join("note.txt"), "before\n").unwrap();

        let backend = SharedBackend::new(InMemoryBackend::new());
        let suite = M5ToolSuite::new(ws, backend.clone()).with_sandbox_capabilities(host_full_caps());

        let mut registry = ToolRegistry::new();
        suite.register_banked_into(&mut registry);

        let frozen_names: Vec<String> = registry.frozen_tools().into_iter().map(|t| t.name).collect();
        assert!(frozen_names.contains(&TOOL_SHARD_RECALL.to_string()));
        assert!(!frozen_names.contains(&TOOL_PREVIEW_EDIT.to_string()));

        let dispatcher = ToolDispatcher::new(
            registry,
            PolicyConfig::default_personal(),
            SecretRedactor::new(&[]),
            ElisionConfig::default(),
        );
        let search = dispatcher.dispatch_tool_search(
            &Principal::Continuum,
            None,
            TaintLevel::TrustedUser,
            &ToolCall {
                id: "tc-search-m5".into(),
                name: crate::engine::TOOL_SEARCH.into(),
                arguments: json!({ "query": "preview_edit" }),
                malformed: None,
                repaired: false,
            },
        );
        assert!(!search.is_error);
        assert!(search.content.contains("builtin:preview_edit"));

        let mut mut_backend = backend.clone();
        let mut receipt_seq = 1;
        let mut tool_log_seq = 1;
        let outcome = dispatcher
            .dispatch_call(
                &mut mut_backend,
                &ShardId::Continuum,
                &Principal::Continuum,
                None,
                TaintLevel::TrustedUser,
                1_000,
                &mut receipt_seq,
                &mut tool_log_seq,
                &ToolCall {
                    id: "tc-direct-preview".into(),
                    name: TOOL_PREVIEW_EDIT.into(),
                    arguments: json!({
                        "edits": [{ "path": "note.txt", "old_text": "before", "new_text": "after" }]
                    }),
                    malformed: None,
                    repaired: false,
                },
            )
            .await
            .unwrap();
        assert!(!outcome.result.is_error, "{}", outcome.result.content);
        assert_eq!(outcome.result.taint, TaintLevel::TrustedUser);
        assert_eq!(std::fs::read_to_string(ws.join("note.txt")).unwrap(), "before\n");
    }
}
