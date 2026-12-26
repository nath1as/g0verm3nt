//! Built-in computer-wide tool suite for the `agathodaemon` Continuum harness.
//!
//! Registers six frozen core tools into [`ToolRegistry`]:
//! - [`TOOL_FS_READ`] (`fs_read`) — UTF-8 file reading with deterministic hashlines,
//!   [`ObservedFile`] provenance tracking in `project:<repo_id>`, and [`TurnDiffTracker`] baseline recording.
//! - [`TOOL_FS_WRITE`] (`fs_write`) — file creation/overwrite with external-drift guards and notices.
//! - [`TOOL_FS_EDIT_HASHLINE`] (`fs_edit_hashline`) — atomic hash-verified line edits with fresh
//!   surrounding hashlines on mismatch for 1-turn self-correction.
//! - [`TOOL_APPLY_PATCH`] (`apply_patch`) — unified diff path validation + `git apply --check` /
//!   `git apply` under a clean `env_clear()` environment.
//! - [`TOOL_SEARCH_CODE`] (`search_code`) — live `rg`/`walkdir` code search via the effector's
//!   `Search` operation.
//! - [`TOOL_BASH`] (`bash`) — `/bin/sh -c` execution through the [`Effector`] with durable
//!   `Planned` -> `Observed` / `Indeterminate` [`ActionReceipt`] tracking in `ShardId::Continuum`.
//!
//! Every file, search and process effect goes through [`Effector`]; this module performs no
//! direct host access (see `docs/specs/EFFECTOR.md`, section 4). Workspace root and home come
//! from [`Effector::host`].

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use agd_core::backend::ContinuumBackend;
use agd_core::edit::{
    DriftKind, FileFingerprint, HashlineEdit, TurnDiffTracker, apply_hashline_edits,
    format_hashlines, line_hash,
};
use agd_core::elision::{ElisionConfig, elide_tool_output};
use agd_core::policy::{
    ActionCategory, PolicyConfig, PolicyRequest, PolicyVerdict, Principal, SandboxProfile,
    is_credential_path,
};
use agd_core::schema::{
    ActionReceipt, CoreError, ObservedFile, Prop, ReceiptStatus, ShardId, TaintLevel, ToolDef,
    keys,
};
use serde::Deserialize;
use serde_json::{Value, json};

use agd_proto::effect::{
    EffectErrorCode, EffectRequest, EffectResponse, HostInfo, WriteExpectation,
};

use crate::effector::{
    EffectError, Effector, EffectorExt, ExecSpec, LocalEffector, NO_HOST_MESSAGE, mtime_to_u64,
};
use crate::engine::{
    CoreToolSpec, EngineError, EngineFuture, RawToolOutput, Result as EngineResult, SharedBackend,
    ToolExecutionContext, ToolExecutor, ToolPolicyClassifier, ToolRegistry,
};
use crate::sandbox::{
    CommandOutput, RunRequest, SandboxCapabilities, SandboxCommandSpec, SandboxedRunner,
    run_with_receipt_on,
};
use crate::worktree::git_common_dir_id_via;

pub const TOOL_FS_READ: &str = "fs_read";
pub const TOOL_FS_WRITE: &str = "fs_write";
pub const TOOL_FS_EDIT_HASHLINE: &str = "fs_edit_hashline";
pub const TOOL_APPLY_PATCH: &str = "apply_patch";
pub const TOOL_SEARCH_CODE: &str = "search_code";
pub const TOOL_BASH: &str = "bash";
pub const TOOL_FOLDER_OPEN: &str = "folder_open";

/// Appended to the result of a confined command whose text names a path the sandbox hides.
pub const HIDDEN_PATHS_NOTE: &str = "paths outside the opened folders are hidden from this command; open a folder with folder_open, or ask for needs: unconfined";
/// What a file tool says about a path it cannot find outside the opened folders.
const HIDDEN_OR_MISSING: &str = "hidden or missing (outside the opened folders); use folder_open";

const DEFAULT_BASH_TIMEOUT_MS: u64 = 30_000;
const DEFAULT_SEARCH_MAX_MATCHES: usize = 100;
const HASHLINE_CONTEXT_RADIUS: usize = 4;
const POST_EDIT_CONTEXT_RADIUS: usize = 2;
const POST_EDIT_MAX_WINDOW_LINES: usize = 24;
const AUTO_FOLD_LINE_THRESHOLD: usize = 160;
const AUTO_FOLD_HEAD_LINES: usize = 60;
const AUTO_FOLD_MAX_SYMBOLS: usize = 80;
const AUTO_FOLD_SYMBOL_MAX_CHARS: usize = 80;

/// Policy classifier for path-addressed filesystem tools (`fs_read`, `fs_write`,
/// `fs_edit_hashline`, `search_code`).
#[derive(Debug, Clone)]
pub struct PathToolClassifier {
    workspace_root: PathBuf,
    category: ActionCategory,
    arg_keys: Vec<&'static str>,
    default_to_workspace: bool,
    root_from: Option<Arc<dyn Effector>>,
}

impl fmt::Debug for dyn Effector {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("dyn Effector")
    }
}

/// The root a classifier resolves relative paths against: the attached host's workspace root
/// when `from` is set and a host is attached, else the configured root.
fn classifier_root(configured: &Path, from: Option<&Arc<dyn Effector>>) -> PathBuf {
    from.and_then(|e| e.host())
        .map(|h| PathBuf::from(h.workspace_root))
        .unwrap_or_else(|| configured.to_path_buf())
}

impl PathToolClassifier {
    /// Create a new classifier resolving target path arguments against `workspace_root`.
    pub fn new(
        workspace_root: impl Into<PathBuf>,
        category: ActionCategory,
        arg_keys: Vec<&'static str>,
        default_to_workspace: bool,
    ) -> Self {
        Self {
            workspace_root: workspace_root.into(),
            category,
            arg_keys,
            default_to_workspace,
            root_from: None,
        }
    }

    /// Resolve relative paths against the attached host's workspace root (client-effector
    /// mode: the daemon's own directory is meaningless there).
    pub fn with_host_root(mut self, effector: Arc<dyn Effector>) -> Self {
        self.root_from = Some(effector);
        self
    }
}

impl ToolPolicyClassifier for PathToolClassifier {
    fn classify(&self, _tool_name: &str, args: &Value) -> (ActionCategory, String) {
        let root = classifier_root(&self.workspace_root, self.root_from.as_ref());
        for key in &self.arg_keys {
            if let Some(raw) = args.get(*key).and_then(Value::as_str) {
                let trimmed = raw.trim();
                if !trimmed.is_empty() {
                    if is_sensitive_path_str(trimmed) {
                        return (ActionCategory::CredentialPath, trimmed.to_string());
                    }
                    let resolved = resolve_lexical_path(&root, trimmed);
                    let resolved_str = resolved.to_string_lossy().into_owned();
                    let cat = if is_sensitive_path_str(&resolved_str) {
                        ActionCategory::CredentialPath
                    } else {
                        self.category
                    };
                    return (cat, resolved_str);
                }
            }
        }
        if self.default_to_workspace {
            (
                self.category,
                normalize_lexical(&root).to_string_lossy().into_owned(),
            )
        } else {
            (self.category, "*".to_string())
        }
    }
}

/// Policy classifier for `apply_patch`, inspecting unified diff headers for credential or
/// `core/*` targets before falling back to the first touched path or `cwd`.
#[derive(Debug, Clone)]
pub struct PatchToolClassifier {
    workspace_root: PathBuf,
    root_from: Option<Arc<dyn Effector>>,
}

impl PatchToolClassifier {
    /// Create a classifier resolving patch paths relative to `workspace_root`.
    pub fn new(workspace_root: impl Into<PathBuf>) -> Self {
        Self {
            workspace_root: workspace_root.into(),
            root_from: None,
        }
    }

    /// Resolve against the attached host's workspace root (see
    /// [`PathToolClassifier::with_host_root`]).
    pub fn with_host_root(mut self, effector: Arc<dyn Effector>) -> Self {
        self.root_from = Some(effector);
        self
    }
}

impl ToolPolicyClassifier for PatchToolClassifier {
    fn classify(&self, _tool_name: &str, args: &Value) -> (ActionCategory, String) {
        let root = classifier_root(&self.workspace_root, self.root_from.as_ref());
        let base_dir = args
            .get("cwd")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|raw| resolve_lexical_path(&root, raw))
            .unwrap_or_else(|| normalize_lexical(&root));

        if let Some(patch) = args.get("patch").and_then(Value::as_str) {
            let touched = extract_patch_paths(patch);
            let mut first_resolved: Option<String> = None;
            let mut core_target: Option<String> = None;

            for raw_path in touched {
                if is_sensitive_path_str(&raw_path) {
                    return (ActionCategory::CredentialPath, raw_path);
                }
                let candidate = resolve_lexical_path(&base_dir, &raw_path);
                let candidate_str = candidate.to_string_lossy().into_owned();
                if is_sensitive_path_str(&candidate_str) {
                    return (ActionCategory::CredentialPath, candidate_str);
                }
                if core_target.is_none() && is_core_protected_path(&raw_path, &candidate_str) {
                    core_target = Some(candidate_str.clone());
                }
                if first_resolved.is_none() {
                    first_resolved = Some(candidate_str);
                }
            }

            if let Some(core) = core_target {
                return (ActionCategory::CoreProtected, core);
            }
            if let Some(first) = first_resolved {
                return (ActionCategory::WorktreeEdit, first);
            }
        }

        (
            ActionCategory::WorktreeEdit,
            base_dir.to_string_lossy().into_owned(),
        )
    }
}

/// Policy classifier wrapper for edit tools (`fs_write`, `fs_edit_hashline`, `apply_patch`)
/// that upgrades [`ActionCategory::WorktreeEdit`] to [`ActionCategory::WorktreeTest`] when a
/// non-empty `verify_cmd` is provided, while preserving `CredentialPath` / `CoreProtected`.
#[derive(Clone)]
pub struct EditWithOptionalVerifyClassifier {
    inner: Arc<dyn ToolPolicyClassifier>,
}

impl EditWithOptionalVerifyClassifier {
    /// Wrap an edit tool classifier so optional `verify_cmd` is gated as `WorktreeTest`.
    pub fn new(inner: Arc<dyn ToolPolicyClassifier>) -> Self {
        Self { inner }
    }
}

impl ToolPolicyClassifier for EditWithOptionalVerifyClassifier {
    fn classify(&self, tool_name: &str, args: &Value) -> (ActionCategory, String) {
        let (category, target) = self.inner.classify(tool_name, args);
        if category == ActionCategory::WorktreeEdit
            && args
                .get("verify_cmd")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.trim().is_empty())
        {
            (ActionCategory::WorktreeTest, target)
        } else {
            (category, target)
        }
    }
}

/// Policy classifier for `bash`, classifying commands under [`ActionCategory::HostShell`].
#[derive(Debug, Clone, Copy, Default)]
pub struct BashToolClassifier;

impl ToolPolicyClassifier for BashToolClassifier {
    fn classify(&self, _tool_name: &str, args: &Value) -> (ActionCategory, String) {
        let target = args
            .get("command")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("*")
            .to_string();
        (ActionCategory::HostShell, target)
    }
}

/// Host facts a tool call resolves paths against.
struct HostCtx {
    root: PathBuf,
    home: String,
    dangerzone: bool,
    /// The folders open besides the workspace (canonical).
    opened: Vec<PathBuf>,
}

impl HostCtx {
    fn from_info(info: &HostInfo, opened: Vec<PathBuf>, dangerzone: bool) -> Self {
        Self {
            root: normalize_lexical(Path::new(&info.workspace_root)),
            home: info.home.clone(),
            dangerzone,
            opened,
        }
    }

    /// Whether `path` is inside the workspace or an opened folder.
    fn inside_folders(&self, path: &Path) -> bool {
        path.starts_with(&self.root) || self.opened.iter().any(|o| path.starts_with(o))
    }

    /// Whether a confined command cannot see `path`: outside every opened folder, in the part of
    /// the machine the sandbox empties.
    fn hidden_from_commands(&self, path: &Path) -> bool {
        !self.inside_folders(path)
            && agd_effector::confined_hides(path, Path::new(&self.home))
            && !self.visible_tool_dir(path)
    }

    /// The tool directories a confined command may still read (the default `sandbox_read` list).
    fn visible_tool_dir(&self, path: &Path) -> bool {
        if self.home.is_empty() {
            return false;
        }
        agd_permissions::DEFAULT_SANDBOX_READ.iter().any(|raw| {
            raw.strip_prefix("~/")
                .is_some_and(|rel| path.starts_with(Path::new(&self.home).join(rel)))
        })
    }

    /// The message for a path that was not found: "hidden or missing" outside the opened
    /// folders (where the sandbox hides things), the plain `plain` text elsewhere.
    fn missing(&self, path: &Path, plain: String) -> String {
        if !self.dangerzone && self.hidden_from_commands(path) {
            format!("'{}': {HIDDEN_OR_MISSING}", path.display())
        } else {
            plain
        }
    }
}

/// Whether a confined command's text names a path outside every opened folder that the sandbox
/// hides (an absolute or `~` path, or a `..` that leaves the folder it runs in), or lists or
/// enters a folder above the workspace.
fn names_hidden_path(command: &str, cwd: &Path, host: &HostCtx) -> bool {
    let separators = |c: char| {
        c.is_whitespace()
            || matches!(c, '"' | '\'' | '`' | ';' | '|' | '&' | '(' | ')' | '<' | '>' | '=' | ':' | ',' | '{' | '}')
    };
    for word in command.split(separators) {
        let word = if word.ends_with("..") {
            word
        } else {
            word.trim_end_matches(['.', '*'])
        };
        let cand = if word == "~" || word.starts_with("~/") {
            expand_tilde_in(word, &host.home)
        } else if word.starts_with('/') {
            PathBuf::from(word)
        } else if word == ".." || word.starts_with("../") || word.contains("/../") || word.ends_with("/..") {
            cwd.join(word)
        } else {
            continue;
        };
        if !cand.is_absolute() {
            continue;
        }
        let cand = normalize_lexical(&cand);
        if host.hidden_from_commands(&cand) {
            return true;
        }
        // A folder above the workspace shows only what was bound back into it.
        if cand.parent().is_some() && host.root.starts_with(&cand) && cand != host.root {
            return true;
        }
    }
    false
}

type EpochReadKey = (String, Option<usize>, Option<usize>, bool);

/// What the model has been shown of the files it read, so that a re-read of an unchanged file
/// can be answered with a short stub. A stub is only true while the earlier answer is still in
/// the model's context, so the entries are tied to the context epoch they were made in and
/// forgotten when it changes (a rebase, overflow recovery or a wake rebuild drops or compacts
/// earlier tool results; see [`TurnDiffTracker::epoch`]). Nothing here is ever promoted into
/// the rebuilt context: observed-file facts keep a hash, never the text.
#[derive(Debug, Default)]
struct ReadMemory {
    epoch: u64,
    entries: BTreeMap<EpochReadKey, String>,
}

impl ReadMemory {
    /// Forget everything when the context epoch is not the one the entries were made in.
    fn sync_epoch(&mut self, epoch: u64) {
        if self.epoch != epoch {
            self.epoch = epoch;
            self.entries.clear();
        }
    }
}

type EpochReadCache = Arc<Mutex<ReadMemory>>;

/// Only the main mind's own reads are remembered. Subagents, hooks and intentions have contexts
/// of their own (and a swarm's workers share one suite), so what one of them was shown says
/// nothing about what the main context holds, and the other way round.
fn reads_are_remembered_for(principal: &Principal) -> bool {
    *principal == Principal::Continuum
}

/// Complete built-in computer-wide tool suite bound to a workspace and shared Continuum backend.
pub struct BuiltInToolSuite<B: ContinuumBackend + Send + 'static> {
    configured_root: PathBuf,
    backend: SharedBackend<B>,
    diff_tracker: Arc<Mutex<TurnDiffTracker>>,
    pending_reread: Arc<Mutex<BTreeSet<String>>>,
    epoch_read_cache: EpochReadCache,
    code_index: Arc<Mutex<aessence::code_scope::IncrementalCodeIndex>>,
    effector: Arc<dyn Effector>,
    host_key: Arc<Mutex<Option<(String, String)>>>,
    default_sandbox: SandboxProfile,
    receipt_seq: Arc<AtomicU64>,
    default_timeout: Duration,
    project_id_cache: Arc<Mutex<Option<String>>>,
    /// Classify tool targets against the attached host's workspace root (client-effector mode).
    policy_root_from_host: bool,
    /// What the user typed to the mind (see [`Self::note_user_text`]).
    user_named: Arc<Mutex<agd_permissions::UserNamed>>,
    /// Where the one-line notice goes when a folder is opened implicitly (the daemon puts it in
    /// the transcript; the mind never sees it).
    notice_sink: Option<NoticeSink>,
    /// Typed paths an implicit opening was refused for, until the user types again.
    implicit_failed: Arc<Mutex<BTreeSet<String>>>,
    /// The commands that already ran confined in place of `needs: unconfined` (when the model
    /// asks for the same command again the normal question is raised).
    downgraded: Arc<Mutex<std::collections::VecDeque<(String, String)>>>,
    /// The last run of each command whose answer is still in the model's context (see
    /// [`repeat`]); cleared with the residual read cache.
    command_memory: Arc<Mutex<repeat::CommandMemory>>,
    /// Ordinary-harness behaviour (`agd eval` arm B): a file read is always answered with the
    /// requested lines in full (no auto-fold, no "unchanged" stub). Everything else is the same
    /// code; callers that want raw outputs also send `RawToolOutput::content`, never
    /// `model_text`. Off by default.
    plain_outputs: bool,
    /// Default value for `fs_read`'s optional `hashlines` parameter when omitted (`true` by
    /// default so edits work out of the box; set `false` for read-only suites to save tokens).
    default_hashlines: bool,
    /// Ablation switch (`agd eval --a-disable fold`): `false` answers a long file read in full
    /// instead of folding it. `true` by default.
    fold_long_reads: bool,
    /// Ablation switch (`--a-disable residual`): `false` answers a repeated read with the content
    /// instead of an `[unchanged_residual]` stub. `true` by default.
    residual_stubs: bool,
    /// How `verify_cmd` output is shortened (the daemon's mode; `--a-disable elision` is
    /// [`ElisionConfig::off`]). The legacy rules by default.
    elision: ElisionConfig,
    /// Last failed `bash` output in the current epoch for cross-command diagnostic diffing.
    last_failed_diag: Arc<Mutex<Option<(u64, String)>>>,
}

/// Tool-output shaping to switch off, for ablation runs. All `false` (the default): nothing
/// changes. `plain` is [`BuiltInToolSuite::with_plain_outputs`] (no fold, no stub); `fold` and
/// `residual` switch off one of the two; `hashline` makes `fs_read` omit line hashes unless the
/// caller asks for them (`hashlines: true`), as [`BuiltInToolSuite::with_default_hashlines`] does.
/// Two more switches change the prompt surface instead: `extras` offers the model only the
/// built-in core tools (what arm B gets), `tier0` drops the harness's own tier-0 sections so the
/// system text is the instructions alone. `elision` passes tool results to the model unshortened
/// apart from a plain cut at [`crate::telemetry::baseline::TOOL_OUTPUT_CAP_CHARS`] (arm B's cap).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ToolAblation {
    pub plain: bool,
    pub fold: bool,
    pub residual: bool,
    pub hashline: bool,
    pub extras: bool,
    pub tier0: bool,
    pub elision: bool,
}

impl ToolAblation {
    /// Parse a comma list of `fold`, `residual`, `hashline`, `plain`, `extras`, `tier0`, `elision` (empty: none).
    pub fn parse(list: &str) -> std::result::Result<Self, String> {
        let mut a = Self::default();
        for part in list.split(',').map(str::trim).filter(|p| !p.is_empty()) {
            match part {
                "plain" => a.plain = true,
                "fold" => a.fold = true,
                "residual" => a.residual = true,
                "hashline" => a.hashline = true,
                "extras" => a.extras = true,
                "tier0" => a.tier0 = true,
                "elision" => a.elision = true,
                other => return Err(format!("unknown --a-disable value `{other}` (expected fold, residual, hashline, plain, extras, tier0, elision)")),
            }
        }
        Ok(a)
    }

    /// The switched-off parts by name, in a fixed order.
    pub fn names(&self) -> Vec<String> {
        [("fold", self.fold), ("residual", self.residual), ("hashline", self.hashline), ("plain", self.plain), ("extras", self.extras), ("tier0", self.tier0), ("elision", self.elision)]
            .into_iter()
            .filter_map(|(n, on)| on.then(|| n.to_string()))
            .collect()
    }
}

/// Receives the notices a tool call wants shown to the user.
pub type NoticeSink = Arc<dyn Fn(&str) + Send + Sync>;

mod implicit;
mod repeat;

impl<B: ContinuumBackend + Send + 'static> Clone for BuiltInToolSuite<B> {
    fn clone(&self) -> Self {
        Self {
            configured_root: self.configured_root.clone(),
            backend: self.backend.clone(),
            diff_tracker: Arc::clone(&self.diff_tracker),
            pending_reread: Arc::clone(&self.pending_reread),
            epoch_read_cache: Arc::clone(&self.epoch_read_cache),
            code_index: Arc::clone(&self.code_index),
            effector: Arc::clone(&self.effector),
            host_key: Arc::clone(&self.host_key),
            default_sandbox: self.default_sandbox,
            receipt_seq: Arc::clone(&self.receipt_seq),
            default_timeout: self.default_timeout,
            project_id_cache: Arc::clone(&self.project_id_cache),
            policy_root_from_host: self.policy_root_from_host,
            user_named: Arc::clone(&self.user_named),
            notice_sink: self.notice_sink.clone(),
            implicit_failed: Arc::clone(&self.implicit_failed),
            downgraded: Arc::clone(&self.downgraded),
            command_memory: Arc::clone(&self.command_memory),
            plain_outputs: self.plain_outputs,
            default_hashlines: self.default_hashlines,
            fold_long_reads: self.fold_long_reads,
            residual_stubs: self.residual_stubs,
            elision: self.elision.clone(),
            last_failed_diag: Arc::clone(&self.last_failed_diag),
        }
    }
}

impl<B: ContinuumBackend + Send + 'static> fmt::Debug for BuiltInToolSuite<B> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BuiltInToolSuite")
            .field("workspace_root", &self.configured_root)
            .field("default_sandbox", &self.default_sandbox)
            .field("default_timeout", &self.default_timeout)
            .finish_non_exhaustive()
    }
}

impl<B: ContinuumBackend + Send + 'static> BuiltInToolSuite<B> {
    /// Clone the shared incremental whole-repo Aessence code index handle.
    pub fn code_index_handle(
        &self,
    ) -> Arc<Mutex<aessence::code_scope::IncrementalCodeIndex>> {
        Arc::clone(&self.code_index)
    }

    /// Construct a new built-in tool suite rooted at `workspace_root` using `backend`, running
    /// its effects through a [`LocalEffector`] (probed once) rooted there. Use
    /// [`Self::with_effector`] to attach another effector.
    pub fn new(workspace_root: impl Into<PathBuf>, backend: SharedBackend<B>) -> Self {
        let configured_root: PathBuf = workspace_root.into();
        let effector: Arc<dyn Effector> = Arc::new(LocalEffector::probe(&configured_root));
        Self::with_effector_at(configured_root, backend, effector)
    }

    /// Like [`Self::new`] over an existing `effector`, constructing no host of its own (the
    /// daemon in client-effector mode must never build a local one).
    pub fn with_effector_at(
        workspace_root: impl Into<PathBuf>,
        backend: SharedBackend<B>,
        effector: Arc<dyn Effector>,
    ) -> Self {
        let configured_root: PathBuf = workspace_root.into();
        Self {
            configured_root,
            backend,
            diff_tracker: Arc::new(Mutex::new(TurnDiffTracker::new())),
            pending_reread: Arc::new(Mutex::new(BTreeSet::new())),
            epoch_read_cache: Arc::default(),
            code_index: Arc::new(Mutex::new(aessence::code_scope::IncrementalCodeIndex::new())),
            effector,
            host_key: Arc::new(Mutex::new(None)),
            default_sandbox: SandboxProfile::WorktreeRwNetDisabled,
            receipt_seq: Arc::new(AtomicU64::new(1)),
            default_timeout: Duration::from_millis(DEFAULT_BASH_TIMEOUT_MS),
            project_id_cache: Arc::new(Mutex::new(None)),
            policy_root_from_host: false,
            user_named: Arc::new(Mutex::new(agd_permissions::UserNamed::default())),
            notice_sink: None,
            implicit_failed: Arc::default(),
            downgraded: Arc::default(),
            command_memory: Arc::default(),
            plain_outputs: false,
            default_hashlines: true,
            fold_long_reads: true,
            residual_stubs: true,
            elision: ElisionConfig::default(),
            last_failed_diag: Arc::default(),
        }
    }

    /// Whether a long file read without a range is folded.
    fn folds_long_reads(&self) -> bool {
        !self.plain_outputs && self.fold_long_reads
    }

    /// Whether reads are remembered per epoch (repeated reads answered with a stub).
    fn stubs_repeat_reads(&self) -> bool {
        !self.plain_outputs && self.residual_stubs
    }

    /// Switch off parts of the tool-output shaping (`agd eval --a-disable`); the default
    /// [`ToolAblation`] changes nothing.
    pub fn with_ablation(mut self, a: ToolAblation) -> Self {
        self.plain_outputs |= a.plain;
        self.fold_long_reads &= !a.fold;
        self.residual_stubs &= !a.residual;
        self.default_hashlines &= !a.hashline;
        if a.elision {
            self.elision = ElisionConfig::off(crate::telemetry::baseline::TOOL_OUTPUT_CAP_CHARS);
        }
        self
    }

    /// How `verify_cmd` output is shortened; keep it equal to the engine's (`--a-disable elision`
    /// set through [`Self::with_ablation`] wins when this is not called).
    pub fn with_elision(mut self, elision: ElisionConfig) -> Self {
        self.elision = elision;
        self
    }

    /// Answer reads like an ordinary harness would (see [`Self::plain_outputs`] field docs):
    /// never fold a long file and never answer a repeated read with a stub.
    pub fn with_plain_outputs(mut self) -> Self {
        self.plain_outputs = true;
        self
    }

    /// Set whether `fs_read` includes `L:4hex | ` line hashes when the caller omits `hashlines`
    /// (defaults to `true`; pass `false` for read-only suites to save output tokens).
    pub fn with_default_hashlines(mut self, default_hashlines: bool) -> Self {
        self.default_hashlines = default_hashlines;
        self
    }

    /// New workspace-local caches and path classifiers, sharing the daemon's receipt sequence.
    pub(crate) fn in_workspace(&self, root: &Path, effector: Arc<dyn Effector>) -> Self {
        let mut suite = Self::with_effector_at(root, self.backend.clone(), effector);
        suite.notice_sink = self.notice_sink.clone();
        suite.receipt_seq = Arc::clone(&self.receipt_seq);
        suite.plain_outputs = self.plain_outputs;
        suite.default_hashlines = self.default_hashlines;
        suite.fold_long_reads = self.fold_long_reads;
        suite.residual_stubs = self.residual_stubs;
        suite.elision = self.elision.clone();
        suite
    }

    /// Where the notice about an implicitly opened folder goes.
    pub fn with_notice_sink(mut self, sink: NoticeSink) -> Self {
        self.notice_sink = Some(sink);
        self
    }

    /// Records the absolute and `~` paths in `text`, which the user typed to the mind: a
    /// `folder_open` for a path in it needs no question. Call this with the user's own typed
    /// text only, never tool output, file or web content or text another source injected. The
    /// record is in memory and ends with the process; a local daemon's permission engine is
    /// told as well.
    pub fn note_user_text(&self, text: &str) {
        let home = self
            .effector
            .host()
            .map(|h| h.home)
            .or_else(|| std::env::var("HOME").ok())
            .unwrap_or_default();
        self.user_named
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .note_lexical(text, &home);
        self.implicit_failed
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.effector.note_user_text(text);
    }

    /// The record handle, to share with the daemon's input path.
    pub fn user_named(&self) -> Arc<Mutex<agd_permissions::UserNamed>> {
        Arc::clone(&self.user_named)
    }

    /// Classify tool targets (for policy and approvals) against the attached host's workspace
    /// root instead of the configured one.
    pub fn with_policy_root_from_host(mut self) -> Self {
        self.policy_root_from_host = true;
        self
    }

    /// Share an external [`TurnDiffTracker`] (e.g. synchronized with `TurnEngine`).
    pub fn with_diff_tracker(mut self, diff_tracker: Arc<Mutex<TurnDiffTracker>>) -> Self {
        self.diff_tracker = diff_tracker;
        self
    }

    /// Run all effects through `effector` (the daemon passes one shared [`LocalEffector`]).
    pub fn with_effector(mut self, effector: Arc<dyn Effector>) -> Self {
        self.effector = effector;
        self
    }

    /// Use the sandbox capabilities of `sandbox_runner` with a [`LocalEffector`] rooted at this
    /// suite's workspace.
    pub fn with_sandbox_runner(mut self, sandbox_runner: Arc<SandboxedRunner>) -> Self {
        self.effector = Arc::new(LocalEffector::with_capabilities(
            &self.configured_root,
            sandbox_runner.capabilities.clone(),
        ));
        self
    }

    /// Use explicit [`SandboxCapabilities`] with a [`LocalEffector`] rooted at this suite's
    /// workspace.
    pub fn with_sandbox_capabilities(mut self, caps: SandboxCapabilities) -> Self {
        self.effector = Arc::new(LocalEffector::with_capabilities(&self.configured_root, caps));
        self
    }

    /// Override the fallback [`SandboxProfile`] when `ToolExecutionContext::sandbox` is `None`.
    pub fn with_default_sandbox(mut self, profile: SandboxProfile) -> Self {
        self.default_sandbox = profile;
        self
    }

    /// Share or initialize the atomic `ActionReceipt` sequence counter.
    pub fn with_receipt_seq(mut self, receipt_seq: Arc<AtomicU64>) -> Self {
        self.receipt_seq = receipt_seq;
        self
    }

    /// Override the default timeout for `bash` commands when `timeout_ms` is omitted.
    pub fn with_default_timeout(mut self, timeout: Duration) -> Self {
        self.default_timeout = timeout;
        self
    }

    /// Pre-populate the `project:<repo_id>` identifier used for `ObservedFile` storage.
    pub fn with_project_id(self, project_id: impl Into<String>) -> Self {
        let mut guard = self
            .project_id_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        *guard = Some(project_id.into());
        drop(guard);
        self
    }

    /// The workspace root this suite was configured with (used for policy classifiers). Effects
    /// resolve against [`Effector::host`] instead.
    pub fn workspace_root(&self) -> &Path {
        &self.configured_root
    }

    pub fn effector(&self) -> &Arc<dyn Effector> {
        &self.effector
    }

    pub fn backend(&self) -> &SharedBackend<B> {
        &self.backend
    }

    pub fn diff_tracker(&self) -> &Arc<Mutex<TurnDiffTracker>> {
        &self.diff_tracker
    }

    pub fn receipt_seq(&self) -> &Arc<AtomicU64> {
        &self.receipt_seq
    }

    pub fn default_sandbox(&self) -> SandboxProfile {
        self.default_sandbox
    }

    pub fn default_timeout(&self) -> Duration {
        self.default_timeout
    }

    /// Resolve and cache the `repo_id` used for `ShardId::Project(repo_id)`.
    pub async fn project_id(&self) -> String {
        {
            let guard = self
                .project_id_cache
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(cached) = guard.as_ref() {
                return cached.clone();
            }
        }

        // The host reports a canonical workspace root; without a host nothing is cached.
        let attached = self.effector.host();
        let root = match &attached {
            Some(info) => PathBuf::from(&info.workspace_root),
            None => normalize_lexical(&self.configured_root),
        };
        let computed = match git_common_dir_id_via(&*self.effector, &root).await {
            Ok(id) => id,
            Err(_) => blake3::hash(root.as_os_str().as_encoded_bytes())
                .to_hex()
                .to_string(),
        };
        if attached.is_none() {
            return computed;
        }

        let mut guard = self
            .project_id_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard.get_or_insert_with(|| computed).clone()
    }

    /// Returns the attached host's root and home, or the "no client is attached" tool error.
    /// When the attached host's `(host_id, workspace_root)` differs from the previous one, the
    /// residual read cache, the diff tracker baselines and the project id are reset.
    fn attached_host(&self) -> std::result::Result<HostCtx, RawToolOutput> {
        let Some(info) = self.effector.host() else {
            return Err(RawToolOutput::err(NO_HOST_MESSAGE));
        };
        let key = (info.host_id.clone(), info.workspace_root.clone());
        let changed = {
            let mut guard = self.host_key.lock().unwrap_or_else(|e| e.into_inner());
            match guard.as_ref() {
                Some(prev) if prev == &key => false,
                Some(_) => {
                    *guard = Some(key);
                    true
                }
                None => {
                    *guard = Some(key);
                    false
                }
            }
        };
        if changed {
            self.command_memory
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clear();
            self.epoch_read_cache
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .entries
                .clear();
            self.diff_tracker
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .reset_epoch();
            self.pending_reread
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clear();
            *self
                .project_id_cache
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = None;
        }
        let opened = self
            .effector
            .opened_folders()
            .into_iter()
            .map(|f| PathBuf::from(f.path))
            .collect();
        let dangerzone = self.effector.workspace_mode().as_deref() == Some("dangerzone");
        Ok(HostCtx::from_info(&info, opened, dangerzone))
    }

    /// Build [`CoreToolSpec`] descriptors for all six built-in tools backed by `self`.
    pub fn core_tool_specs(self: &Arc<Self>) -> Vec<CoreToolSpec> {
        let executor: Arc<dyn ToolExecutor> = Arc::clone(self) as Arc<dyn ToolExecutor>;
        let path_clf = |category: ActionCategory, default_to_workspace: bool| {
            let clf = PathToolClassifier::new(
                &self.configured_root,
                category,
                vec!["path"],
                default_to_workspace,
            );
            if self.policy_root_from_host {
                clf.with_host_root(Arc::clone(&self.effector))
            } else {
                clf
            }
        };
        let patch_clf = || {
            let clf = PatchToolClassifier::new(&self.configured_root);
            if self.policy_root_from_host {
                clf.with_host_root(Arc::clone(&self.effector))
            } else {
                clf
            }
        };
        vec![
            CoreToolSpec::new(
                fs_read_def(),
                ActionCategory::Read,
                Arc::clone(&executor),
            )
            .with_target_keys(["path"])
            .with_classifier(Arc::new(path_clf(ActionCategory::Read, false))),
            CoreToolSpec::new(
                fs_write_def(),
                ActionCategory::WorktreeEdit,
                Arc::clone(&executor),
            )
            .with_target_keys(["path"])
            .with_classifier(Arc::new(EditWithOptionalVerifyClassifier::new(Arc::new(
                path_clf(ActionCategory::WorktreeEdit, false),
            )))),
            CoreToolSpec::new(
                fs_edit_hashline_def(),
                ActionCategory::WorktreeEdit,
                Arc::clone(&executor),
            )
            .with_target_keys(["path"])
            .with_classifier(Arc::new(EditWithOptionalVerifyClassifier::new(Arc::new(
                path_clf(ActionCategory::WorktreeEdit, false),
            )))),
            CoreToolSpec::new(
                apply_patch_def(),
                ActionCategory::WorktreeEdit,
                Arc::clone(&executor),
            )
            .with_target_keys(["cwd"])
            .with_classifier(Arc::new(EditWithOptionalVerifyClassifier::new(Arc::new(
                patch_clf(),
            )))),
            CoreToolSpec::new(
                search_code_def(),
                ActionCategory::Read,
                Arc::clone(&executor),
            )
            .with_target_keys(["path"])
            .with_classifier(Arc::new(path_clf(ActionCategory::Read, true))),
            CoreToolSpec::new(
                folder_open_def(),
                ActionCategory::Read,
                Arc::clone(&executor),
            )
            .with_target_keys(["path"])
            .with_classifier(Arc::new(path_clf(ActionCategory::Read, false))),
            CoreToolSpec::new(bash_def(), ActionCategory::HostShell, executor)
                .with_target_keys(["command"])
                .with_classifier(Arc::new(BashToolClassifier)),
        ]
    }

    /// Register all six built-in tools into `registry`.
    pub fn register_into(&self, registry: &mut ToolRegistry) {
        let shared = Arc::new(self.clone());
        for spec in shared.core_tool_specs() {
            registry.register_core_tool(spec);
        }
        for name in [TOOL_APPLY_PATCH, TOOL_FOLDER_OPEN] {
            registry.defer_core_tool(name);
        }
    }

    async fn exec_fs_read(
        &self,
        args: Value,
        ctx: &ToolExecutionContext,
    ) -> EngineResult<RawToolOutput> {
        let parsed: FsReadArgs = match serde_json::from_value(args) {
            Ok(a) => a,
            Err(err) => {
                return Ok(RawToolOutput::err(format!(
                    "invalid fs_read arguments: {err}"
                )));
            }
        };
        if parsed.path.trim().is_empty() {
            return Ok(RawToolOutput::err("fs_read requires a non-empty 'path'"));
        }

        let host = match self.attached_host() {
            Ok(c) => c,
            Err(out) => return Ok(out.with_taint(TaintLevel::LocalRepo)),
        };
        let resolved = match self.resolve_and_guard_path(&host, &parsed.path).await {
            Ok(p) => p,
            Err(err_msg) => {
                return Ok(RawToolOutput::err(err_msg).with_taint(TaintLevel::LocalRepo));
            }
        };
        let resolved_str = resolved.to_string_lossy().into_owned();

        let stat = match self.effector.fs_stat(&resolved_str).await {
            Ok(st) if st.exists => st,
            Ok(_) => {
                return Ok(RawToolOutput::err(host.missing(
                    &resolved,
                    format!(
                        "failed to stat '{}': {}",
                        resolved.display(),
                        missing_path_error()
                    ),
                ))
                .with_taint(TaintLevel::LocalRepo));
            }
            Err(err) => {
                return Ok(RawToolOutput::err(format!(
                    "failed to stat '{}': {err}",
                    resolved.display()
                ))
                .with_taint(TaintLevel::LocalRepo));
            }
        };
        if stat.is_dir() {
            return Ok(RawToolOutput::err(format!("'{}' is a directory. List it to find the file to read.", resolved.display()))
                .with_taint(TaintLevel::LocalRepo));
        }
        if !stat.is_file() {
            return Ok(RawToolOutput::err(format!(
                "path '{}' is not a regular file",
                resolved.display()
            ))
            .with_taint(TaintLevel::LocalRepo));
        }

        let file = match self.effector.fs_read(&resolved_str).await {
            Ok(f) => f,
            Err(err) => {
                return Ok(RawToolOutput::err(format!(
                    "failed to read '{}': {err}",
                    resolved.display()
                ))
                .with_taint(TaintLevel::LocalRepo));
            }
        };
        let bytes = file.bytes;
        let content = match String::from_utf8(bytes.clone()) {
            Ok(text) => text,
            Err(_) => {
                return Ok(RawToolOutput::err(format!(
                    "file '{}' is not valid UTF-8 text",
                    resolved.display()
                ))
                .with_taint(TaintLevel::LocalRepo));
            }
        };

        let relpath = self.relpath_for(&host, &resolved).await;
        let mtime_ns = mtime_to_u64(file.mtime_ns);
        let fp = FileFingerprint::from_bytes(&bytes, mtime_ns);

        let lines: Vec<&str> = content.lines().collect();
        let total_lines = lines.len();

        // A long file read without a range folds, unless the whole file fits what the model may
        // be sent whole (folding would only cost a second call).
        let (eff_start_line, eff_end_line) = if parsed.start_line.is_none()
            && parsed.end_line.is_none()
            && let Some(sym) = parsed.symbol.as_deref().map(str::trim).filter(|s| !s.is_empty())
        {
            match find_symbol_line_range(&lines, sym) {
                Some((s, e)) => (Some(s), Some(e)),
                None => {
                    let fold = render_auto_fold(&relpath, &lines, parsed.hashlines.unwrap_or(self.default_hashlines));
                    return Ok(RawToolOutput::err(format!(
                        "symbol '{sym}' not found in '{relpath}'.\n{fold}"
                    ))
                    .with_taint(TaintLevel::LocalRepo));
                }
            }
        } else {
            (parsed.start_line, parsed.end_line)
        };
        let unranged = eff_start_line.is_none() && eff_end_line.is_none() && !parsed.force_full;
        let would_fold = unranged
            && self.folds_long_reads()
            && total_lines > AUTO_FOLD_LINE_THRESHOLD
            && !(self.elision.full_bytes > 0
                && self.render_slice(&lines, 1, total_lines, parsed.hashlines.unwrap_or(self.default_hashlines)).len()
                    <= self.elision.full_bytes);
        let (slice_label, range_bounds) = if total_lines == 0 {
            if let Some(start) = eff_start_line
                && start > 0
            {
                return Ok(RawToolOutput::err(format!(
                    "file '{relpath}' is empty (0 lines); requested start_line {start}"
                ))
                .with_taint(TaintLevel::LocalRepo));
            }
            if eff_start_line == Some(0) || eff_end_line == Some(0) {
                return Ok(RawToolOutput::err("line numbers are 1-based (>= 1)")
                    .with_taint(TaintLevel::LocalRepo));
            }
            (None, None)
        } else {
            let start = eff_start_line.unwrap_or(1);
            if start == 0 {
                return Ok(RawToolOutput::err("start_line must be >= 1")
                    .with_taint(TaintLevel::LocalRepo));
            }
            if start > total_lines {
                return Ok(RawToolOutput::err(format!(
                    "start_line {start} exceeds file '{relpath}' length ({total_lines} lines)"
                ))
                .with_taint(TaintLevel::LocalRepo));
            }
            let end = eff_end_line.unwrap_or(total_lines).min(total_lines);
            if end < start {
                return Ok(RawToolOutput::err(format!(
                    "end_line {end} is less than start_line {start}"
                ))
                .with_taint(TaintLevel::LocalRepo));
            }

            let slice = if eff_start_line.is_some() || eff_end_line.is_some() {
                Some(format!("{start}..={end}"))
            } else if would_fold {
                Some(format!(
                    "fold:1..={}/{}",
                    AUTO_FOLD_HEAD_LINES.min(total_lines),
                    total_lines
                ))
            } else {
                None
            };
            (slice, Some((start, end)))
        };

        let (epoch_empty, context_epoch) = {
            let tracker = self
                .diff_tracker
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            (tracker.tracked_paths().is_empty(), tracker.epoch())
        };
        let use_hashlines = parsed.hashlines.unwrap_or(self.default_hashlines);
        let remembers = reads_are_remembered_for(&ctx.principal) && self.stubs_repeat_reads();
        let cache_key = (
            relpath.clone(),
            eff_start_line,
            eff_end_line,
            use_hashlines,
        );
        let residual_hit = {
            let mut cache = self
                .epoch_read_cache
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            cache.sync_epoch(context_epoch);
            if epoch_empty {
                cache.entries.clear();
            }
            remembers
                && !parsed.force_full
                && cache
                    .entries
                    .get(&cache_key)
                    .is_some_and(|h| h == &fp.blake3_hex)
        };

        // What an ordinary harness would have received for this read: the requested lines in
        // full. Only when the answer given here is a residual stub or a folded view (telemetry
        // only; the model sees `rendered`).
        let folded = range_bounds.is_some() && would_fold;
        let baseline_full = match range_bounds {
            Some((start, end)) if residual_hit || folded => {
                Some(self.render_slice(&lines, start, end, use_hashlines))
            }
            _ => None,
        };

        let rendered = if residual_hit {
            let short_hash = &fp.blake3_hex[..12.min(fp.blake3_hex.len())];
            format!(
                "[unchanged_residual] {relpath} (blake3={short_hash}, {total_lines} lines) is unchanged since earlier fs_read in this epoch; reuse prior line hashes or pass force_full=true."
            )
        } else {
            let body = match range_bounds {
                None => String::new(),
                Some(_) if would_fold => {
                    render_auto_fold(&relpath, &lines, use_hashlines)
                }
                Some((start, end)) => self.render_slice(&lines, start, end, use_hashlines),
            };
            if remembers {
                let mut cache = self
                    .epoch_read_cache
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                cache.sync_epoch(context_epoch);
                cache.entries.insert(cache_key, fp.blake3_hex.clone());
            }
            body
        };

        // Record observation in TurnDiffTracker without resetting existing epoch baselines.
        {
            let mut tracker = self
                .diff_tracker
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if tracker.baseline_fingerprint(&relpath).is_none() {
                tracker.record_baseline(relpath.clone(), fp.clone(), Some(content));
            } else {
                let _ = tracker.check_external_drift(&relpath, Some(fp.clone()));
            }
        }
        {
            let mut pending = self
                .pending_reread
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            pending.remove(&relpath);
        }

        // Persist ObservedFile provenance fact into `ShardId::Project(repo_id)`.
        let repo_id = self.project_id().await;
        let observed = ObservedFile {
            relpath: relpath.clone(),
            blake3_hex: fp.blake3_hex,
            mtime_ns: fp.mtime_ns,
            size: fp.size,
            slice: slice_label,
        };
        let observed_bytes = serde_json::to_vec(&observed)?;
        let mut backend = self.backend.clone();
        backend.put_in_place(
            &ShardId::Project(repo_id),
            &keys::observed(&relpath),
            Prop::Json,
            &observed_bytes,
        )?;
        self.record_content(&relpath, &observed.blake3_hex).await;

        let explicit = parsed.force_full || parsed.start_line.is_some() || parsed.end_line.is_some();
        let mut out = RawToolOutput::ok(rendered)
            .with_taint(TaintLevel::LocalRepo)
            .with_explicit_request(explicit);
        if let Some(full) = &baseline_full {
            out = out.with_baseline_full(full);
        }
        Ok(out)
    }

    async fn exec_fs_write(
        &self,
        args: Value,
        ctx: &ToolExecutionContext,
    ) -> EngineResult<RawToolOutput> {
        let parsed: FsWriteArgs = match serde_json::from_value(args) {
            Ok(a) => a,
            Err(err) => {
                return Ok(RawToolOutput::err(format!(
                    "invalid fs_write arguments: {err}"
                )));
            }
        };
        if parsed.path.trim().is_empty() {
            return Ok(RawToolOutput::err("fs_write requires a non-empty 'path'"));
        }

        let host = match self.attached_host() {
            Ok(c) => c,
            Err(out) => return Ok(out),
        };
        let resolved = match self.resolve_and_guard_path(&host, &parsed.path).await {
            Ok(p) => p,
            Err(err_msg) => return Ok(RawToolOutput::err(err_msg)),
        };
        let resolved_str = resolved.to_string_lossy().into_owned();
        let relpath = self.relpath_for(&host, &resolved).await;

        // A symlink (even a dangling one) is "not a regular file", as `symlink_metadata` saw it.
        let existed_before = match self.effector.fs_stat(&resolved_str).await {
            Ok(st) if st.exists || st.is_symlink => {
                if st.is_symlink || !st.is_file() {
                    return Ok(RawToolOutput::err(format!(
                        "target '{}' exists and is not a regular file",
                        resolved.display()
                    )));
                }
                true
            }
            Ok(_) => false,
            Err(err) => {
                return Ok(RawToolOutput::err(format!(
                    "failed to stat '{}': {err}",
                    resolved.display()
                )));
            }
        };

        if existed_before && !parsed.overwrite {
            return Ok(RawToolOutput::err(format!(
                "file '{relpath}' already exists and overwrite is false"
            )));
        }

        let live_state = if existed_before {
            match read_live_fingerprint(&*self.effector, &resolved).await {
                Ok(info) => Some(info),
                Err(err) => {
                    return Ok(RawToolOutput::err(format!(
                        "failed to inspect existing file '{relpath}': {err}"
                    )));
                }
            }
        } else {
            None
        };

        if let Some(drift_err) = self.check_tracked_drift(
            &relpath,
            live_state.as_ref().map(|(fp, _)| fp.clone()),
        ) {
            return Ok(drift_err);
        }

        // Atomic write (temp file + rename); the host checks the expectation just before the
        // rename, so a file that changed since we read it is refused instead of clobbered.
        let expect = match &live_state {
            Some((fp, _)) => WriteExpectation::Hash(fp.blake3_hex.clone()),
            None => WriteExpectation::Absent,
        };
        let written = match self
            .effector
            .fs_write_approved(
                &resolved_str,
                parsed.content.as_bytes(),
                true,
                expect,
                ctx.approval.clone(),
            )
            .await
        {
            Ok(w) => w,
            Err(err) => {
                return Ok(RawToolOutput::err(format!(
                    "failed to write '{relpath}': {err}"
                )));
            }
        };
        let changed_files = if live_state.as_ref().is_none_or(|(_, bytes)| bytes != parsed.content.as_bytes()) {
            vec![relpath.clone()]
        } else {
            Vec::new()
        };
        let new_fp =
            FileFingerprint::from_bytes(parsed.content.as_bytes(), mtime_to_u64(written.mtime_ns));

        {
            let mut tracker = self
                .diff_tracker
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if tracker.baseline_fingerprint(&relpath).is_none()
                && let Some((old_fp, old_bytes)) = live_state
            {
                let old_text = String::from_utf8(old_bytes).ok();
                tracker.record_baseline(relpath.clone(), old_fp, old_text);
            }
            let tracker_content = existed_before.then(|| parsed.content.clone());
            tracker.record_tool_edit(relpath.clone(), new_fp.clone(), tracker_content);
        }
        self.record_content(&relpath, &new_fp.blake3_hex).await;
        self.invalidate_epoch_read_paths(&[relpath.as_str()]);

        let bytes_written = parsed.content.len();
        let lines_written = parsed.content.lines().count();
        let verb = if existed_before { "wrote" } else { "created" };
        let mut summary = format!("{verb} {relpath} ({bytes_written} bytes, {lines_written} lines)");
        let mut verify_sent = None;
        if let Some(v) = self
            .run_inline_verify(parsed.verify_cmd.as_deref(), ctx)
            .await?
        {
            verify_sent = v.append_to(&mut summary);
        }
        let notice =
            format!("fs_write: {verb} {relpath} ({bytes_written} bytes, {lines_written} lines)");

        Ok(edit_output(summary, verify_sent, notice, changed_files))
    }

    fn render_slice(&self, lines: &[&str], start: usize, end: usize, hashlines: bool) -> String {
        render_line_slice_mode(lines, start, end, hashlines, self.elision.strip_build_noise)
    }

    async fn apply_single_hashline_file(
        &self,
        host: &HostCtx,
        raw_path: &str,
        raw_edits: &[EditArgItem],
        ctx: &ToolExecutionContext,
    ) -> std::result::Result<(String, Option<String>, Vec<String>), RawToolOutput> {
        if raw_path.trim().is_empty() {
            return Err(RawToolOutput::err("fs_edit_hashline requires a non-empty 'path'"));
        }
        if raw_edits.is_empty() {
            return Err(RawToolOutput::err("fs_edit_hashline requires at least one edit in 'edits'"));
        }
        let resolved = self
            .resolve_and_guard_path(host, raw_path)
            .await
            .map_err(RawToolOutput::err)?;
        let resolved_str = resolved.to_string_lossy().into_owned();
        let relpath = self.relpath_for(host, &resolved).await;

        let mut converted_edits = Vec::with_capacity(raw_edits.len());
        for (idx, item) in raw_edits.iter().enumerate() {
            match item.to_hashline_edit() {
                Ok(edit) => converted_edits.push(edit),
                Err(msg) => {
                    return Err(RawToolOutput::err(format!(
                        "invalid edit at index {idx} for '{relpath}': {msg}"
                    )));
                }
            }
        }
        let (live_fp, live_bytes) = match read_live_fingerprint(&*self.effector, &resolved).await {
            Ok(info) => info,
            Err(err) => {
                if err.is_not_found() {
                    let _ = self.check_tracked_drift(&relpath, None);
                    return Err(RawToolOutput::err(host.missing(
                        &resolved,
                        format!("failed to read '{relpath}': {err}"),
                    )));
                }
                return Err(RawToolOutput::err(format!("failed to read '{relpath}': {err}")));
            }
        };
        let current_content = String::from_utf8(live_bytes)
            .map_err(|_| RawToolOutput::err(format!("file '{relpath}' is not valid UTF-8 text")))?;
        if let Some(drift_err) = self.check_tracked_drift(&relpath, Some(live_fp.clone())) {
            return Err(drift_err);
        }
        let updated_content = match apply_hashline_edits(&current_content, &converted_edits) {
            Ok(updated) => updated,
            Err(CoreError::PatchFailed(reason)) => {
                let fresh_context = format_surrounding_hashlines(&current_content, &converted_edits);
                let payload = json!({
                    "error": "hashline_patch_failed",
                    "path": relpath,
                    "reason": reason,
                    "fresh_hashlines": fresh_context,
                    "guidance": "Retry fs_edit_hashline using the fresh line numbers and hashes in fresh_hashlines."
                });
                let formatted = serde_json::to_string_pretty(&payload)
                    .unwrap_or_else(|_| format!("hashline_patch_failed: {reason}\n{fresh_context}"));
                return Err(RawToolOutput::err(formatted));
            }
            Err(err) => return Err(RawToolOutput::err(err.to_string())),
        };
        let written = self
            .effector
            .fs_write_approved(
                &resolved_str,
                updated_content.as_bytes(),
                false,
                WriteExpectation::Hash(live_fp.blake3_hex.clone()),
                ctx.approval.clone(),
            )
            .await
            .map_err(|err| RawToolOutput::err(format!("failed to write updated '{relpath}': {err}")))?;
        let new_fp = FileFingerprint::from_bytes(updated_content.as_bytes(), mtime_to_u64(written.mtime_ns));
        {
            let mut tracker = self.diff_tracker.lock().unwrap_or_else(|e| e.into_inner());
            if tracker.baseline_fingerprint(&relpath).is_none() {
                tracker.record_baseline(relpath.clone(), live_fp, Some(current_content.clone()));
            }
            tracker.record_tool_edit(relpath.clone(), new_fp.clone(), Some(updated_content.clone()));
        }
        self.record_content(&relpath, &new_fp.blake3_hex).await;
        self.invalidate_epoch_read_paths(&[relpath.as_str()]);

        let old_lines = current_content.lines().count();
        let new_lines = updated_content.lines().count();
        let edit_count = converted_edits.len();
        let short_hash = &new_fp.blake3_hex[..12.min(new_fp.blake3_hex.len())];
        let header = format!(
            "applied {edit_count} hashline edit(s) to {relpath} ({old_lines} -> {new_lines} lines) [blake3={short_hash}]"
        );
        let (echoed_window, single_window) = format_post_edit_hashlines(&updated_content, &converted_edits);
        if let Some((win_start, win_end)) = single_window
            && reads_are_remembered_for(&ctx.principal)
            && self.stubs_repeat_reads()
        {
            let epoch = self.context_epoch();
            let mut cache = self.epoch_read_cache.lock().unwrap_or_else(|e| e.into_inner());
            cache.sync_epoch(epoch);
            cache.entries.insert(
                (relpath.clone(), Some(win_start), Some(win_end), true),
                new_fp.blake3_hex,
            );
        }
        let summary = if echoed_window.is_empty() {
            header
        } else {
            format!("{header}\n{echoed_window}")
        };
        let notice = format!(
            "fs_edit_hashline: {edit_count} edit(s) on {relpath} ({old_lines} -> {new_lines} lines)"
        );
        let changed = if updated_content != current_content { vec![relpath] } else { Vec::new() };
        Ok((summary, Some(notice), changed))
    }

    async fn exec_fs_edit_hashline(
        &self,
        args: Value,
        ctx: &ToolExecutionContext,
    ) -> EngineResult<RawToolOutput> {
        let parsed: FsEditHashlineArgs = match serde_json::from_value(args) {
            Ok(a) => a,
            Err(err) => {
                return Ok(RawToolOutput::err(format!(
                    "invalid fs_edit_hashline arguments: {err}"
                )));
            }
        };
        let host = match self.attached_host() {
            Ok(c) => c,
            Err(out) => return Ok(out),
        };
        if !parsed.files.is_empty() {
            let mut summaries = Vec::with_capacity(parsed.files.len());
            let mut notices = Vec::with_capacity(parsed.files.len());
            let mut changed_files = Vec::new();
            for item in &parsed.files {
                match self
                    .apply_single_hashline_file(&host, &item.path, &item.edits, ctx)
                    .await
                {
                    Ok((s, n, c)) => {
                        summaries.push(s);
                        if let Some(note) = n {
                            notices.push(note);
                        }
                        changed_files.extend(c);
                    }
                    Err(err_out) => return Ok(err_out),
                }
            }
            let mut summary = summaries.join("\n");
            let mut verify_sent = None;
            if let Some(v) = self
                .run_inline_verify(parsed.verify_cmd.as_deref(), ctx)
                .await?
            {
                verify_sent = v.append_to(&mut summary);
            }
            let notice = notices.join("; ");
            return Ok(edit_output(summary, verify_sent, notice, changed_files));
        }

        let (mut summary, notice_opt, changed_files) = match self
            .apply_single_hashline_file(&host, &parsed.path, &parsed.edits, ctx)
            .await
        {
            Ok(res) => res,
            Err(err_out) => return Ok(err_out),
        };
        let mut verify_sent = None;
        if let Some(v) = self
            .run_inline_verify(parsed.verify_cmd.as_deref(), ctx)
            .await?
        {
            verify_sent = v.append_to(&mut summary);
        }
        Ok(edit_output(
            summary,
            verify_sent,
            notice_opt.unwrap_or_default(),
            changed_files,
        ))
    }

    async fn exec_apply_patch(
        &self,
        args: Value,
        ctx: &ToolExecutionContext,
    ) -> EngineResult<RawToolOutput> {
        let parsed: ApplyPatchArgs = match serde_json::from_value(args) {
            Ok(a) => a,
            Err(err) => {
                return Ok(RawToolOutput::err(format!(
                    "invalid apply_patch arguments: {err}"
                )));
            }
        };
        if parsed.patch.trim().is_empty() {
            return Ok(RawToolOutput::err(
                "apply_patch requires a non-empty 'patch'",
            ));
        }

        let host = match self.attached_host() {
            Ok(c) => c,
            Err(out) => return Ok(out),
        };
        let effective_cwd = match parsed.cwd.as_deref() {
            Some(raw) if !raw.trim().is_empty() => {
                match self.resolve_relative_contained_dir(&host, raw).await {
                    Ok(dir) => dir,
                    Err(msg) => return Ok(RawToolOutput::err(msg)),
                }
            }
            _ => host.root.clone(),
        };

        let touched_paths = extract_patch_paths(&parsed.patch);
        if touched_paths.is_empty() {
            return Ok(RawToolOutput::err(
                "invalid unified diff: no file headers (--- / +++) found",
            ));
        }

        let norm_workspace = host.root.clone();
        let mut validated_targets = Vec::with_capacity(touched_paths.len());

        for raw_rel in &touched_paths {
            if let Err(msg) =
                validate_patch_relpath(&*self.effector, raw_rel, &effective_cwd, &norm_workspace)
                    .await
            {
                return Ok(RawToolOutput::err(msg));
            }
            let target_abs = normalize_lexical(&effective_cwd.join(raw_rel));
            let relpath = self.relpath_for(&host, &target_abs).await;
            let pre_state = read_live_fingerprint(&*self.effector, &target_abs).await.ok();
            if let Some(drift_err) = self.check_tracked_drift(
                &relpath,
                pre_state.as_ref().map(|(fp, _)| fp.clone()),
            ) {
                return Ok(drift_err);
            }
            validated_targets.push((target_abs, relpath, pre_state));
        }

        if let Err(err_output) = run_git_apply(
            &*self.effector,
            &effective_cwd,
            &["apply", "--check"],
            parsed.patch.as_bytes(),
        )
        .await
        {
            return Ok(err_output);
        }

        if let Err(err_output) = run_git_apply(
            &*self.effector,
            &effective_cwd,
            &["apply"],
            parsed.patch.as_bytes(),
        )
        .await
        {
            return Ok(err_output);
        }

        let mut changed_relpaths = Vec::with_capacity(validated_targets.len());
        let mut confirmed_changes = Vec::new();
        for (target_abs, relpath, pre_state) in validated_targets {
            let post_state = read_live_fingerprint(&*self.effector, &target_abs).await.ok();
            if pre_state.as_ref().map(|(fp, _)| &fp.blake3_hex)
                != post_state.as_ref().map(|(fp, _)| &fp.blake3_hex)
            {
                confirmed_changes.push(relpath.clone());
            }
            let content_after = match &post_state {
                Some((fp, _)) => fp.blake3_hex.clone(),
                None => agd_core::backend::CONTENT_ABSENT.to_string(),
            };
            {
                let mut tracker = self
                    .diff_tracker
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                if tracker.baseline_fingerprint(&relpath).is_none()
                    && let Some((old_fp, old_bytes)) = pre_state
                {
                    tracker.record_baseline(
                        relpath.clone(),
                        old_fp,
                        String::from_utf8(old_bytes).ok(),
                    );
                }
                match post_state {
                    Some((new_fp, new_bytes)) => {
                        tracker.record_tool_edit(
                            relpath.clone(),
                            new_fp,
                            String::from_utf8(new_bytes).ok(),
                        );
                    }
                    None => {
                        tracker.record_tool_edit(
                            relpath.clone(),
                            FileFingerprint::from_bytes(&[], 0),
                            Some(String::new()),
                        );
                    }
                }
            }
            self.record_content(&relpath, &content_after).await;
            changed_relpaths.push(relpath);
        }
        let invalidated: Vec<&str> = changed_relpaths.iter().map(String::as_str).collect();
        self.invalidate_epoch_read_paths(&invalidated);

        let joined = changed_relpaths.join(", ");
        let mut summary = format!(
            "applied patch cleanly to {} file(s): {joined}",
            changed_relpaths.len()
        );
        let mut verify_sent = None;
        if let Some(v) = self
            .run_inline_verify(parsed.verify_cmd.as_deref(), ctx)
            .await?
        {
            verify_sent = v.append_to(&mut summary);
        }
        let notice = format!(
            "apply_patch: modified {} file(s): {joined}",
            changed_relpaths.len()
        );
        Ok(edit_output(summary, verify_sent, notice, confirmed_changes))
    }

    async fn exec_search_code(&self, args: Value) -> EngineResult<RawToolOutput> {
        let parsed: SearchCodeArgs = match serde_json::from_value(args) {
            Ok(a) => a,
            Err(err) => {
                return Ok(RawToolOutput::err(format!(
                    "invalid search_code arguments: {err}"
                )));
            }
        };
        if parsed.pattern.is_empty() {
            return Ok(RawToolOutput::err(
                "search_code requires a non-empty 'pattern'",
            ));
        }

        let host = match self.attached_host() {
            Ok(c) => c,
            Err(out) => return Ok(out.with_taint(TaintLevel::LocalRepo)),
        };
        let target = match parsed.path.as_deref() {
            Some(raw) if !raw.trim().is_empty() => {
                match self.resolve_and_guard_path(&host, raw).await {
                    Ok(p) => p,
                    Err(msg) => {
                        return Ok(RawToolOutput::err(msg).with_taint(TaintLevel::LocalRepo));
                    }
                }
            }
            _ => host.root.clone(),
        };
        let target_str = target.to_string_lossy().into_owned();

        let stat = match self.effector.fs_stat(&target_str).await {
            Ok(st) if st.exists => st,
            Ok(_) => {
                return Ok(RawToolOutput::err(host.missing(
                    &target,
                    format!(
                        "failed to stat search path '{}': {}",
                        target.display(),
                        missing_path_error()
                    ),
                ))
                .with_taint(TaintLevel::LocalRepo));
            }
            Err(err) => {
                return Ok(RawToolOutput::err(format!(
                    "failed to stat search path '{}': {err}",
                    target.display()
                ))
                .with_taint(TaintLevel::LocalRepo));
            }
        };

        if stat.is_file() {
            let content = match self.effector.fs_read(&target_str).await {
                Ok(f) => match String::from_utf8(f.bytes) {
                    Ok(text) => text,
                    Err(_) => {
                        return Ok(RawToolOutput::err(format!(
                            "failed to read '{}': stream did not contain valid UTF-8",
                            target.display()
                        ))
                        .with_taint(TaintLevel::LocalRepo));
                    }
                },
                Err(err) => {
                    return Ok(RawToolOutput::err(format!(
                        "failed to read '{}': {err}",
                        target.display()
                    ))
                    .with_taint(TaintLevel::LocalRepo));
                }
            };
            let rel = self.relpath_for(&host, &target).await;
            let mut lines = Vec::new();
            let mut truncated = false;
            for (idx, line) in content.lines().enumerate() {
                if line.contains(&parsed.pattern) {
                    if lines.len() >= parsed.max_matches {
                        truncated = true;
                        break;
                    }
                    lines.push(format!("{rel}:{}: {line}", idx + 1));
                }
            }
            if lines.is_empty() {
                return Ok(RawToolOutput::ok("No matches found.").with_taint(TaintLevel::LocalRepo));
            }
            if truncated {
                lines.push(format!(
                    "[truncated at {} matches; refine pattern or path]",
                    parsed.max_matches
                ));
            }
            return Ok(RawToolOutput::ok(lines.join("\n")).with_taint(TaintLevel::LocalRepo));
        }

        let search_out = match self
            .effector
            .search(&target_str, &parsed.pattern, parsed.max_matches)
            .await
        {
            Ok(out) => out,
            Err(err) => {
                return Ok(RawToolOutput::err(format!("search_code failed: {err}"))
                    .with_taint(TaintLevel::LocalRepo));
            }
        };

        let norm_ws = host.root.clone();
        let norm_target = normalize_lexical(&target);
        let prefix = norm_target.strip_prefix(&norm_ws).ok();

        let mut raw_entries: Vec<(String, usize, String)> = Vec::with_capacity(search_out.matches.len());
        for m in &search_out.matches {
            let display_path = match prefix {
                Some(p) if !p.as_os_str().is_empty() => p.join(&m.path),
                Some(_) => PathBuf::from(&m.path),
                None => norm_target.join(&m.path),
            };
            let display_str = display_path.to_string_lossy().replace('\\', "/");
            if is_sensitive_path_str(&display_str) {
                continue;
            }
            raw_entries.push((display_str, m.line_number as usize, m.line.clone()));
        }

        if raw_entries.is_empty() {
            return Ok(RawToolOutput::ok("No matches found.").with_taint(TaintLevel::LocalRepo));
        }
        let use_compact_grouped = raw_entries.len() > 12
            || self.elision.strip_build_noise
            || raw_entries.iter().any(|(_, _, l)| l.len() > 160);
        let mut rendered = format_search_matches(&raw_entries, use_compact_grouped);
        if search_out.truncated {
            rendered.push_str(&format!(
                "\n[truncated at {} matches; refine pattern or path]",
                parsed.max_matches
            ));
        }

        Ok(RawToolOutput::ok(rendered).with_taint(TaintLevel::LocalRepo))
    }

    async fn exec_bash(
        &self,
        args: Value,
        ctx: &ToolExecutionContext,
    ) -> EngineResult<RawToolOutput> {
        let parsed: BashArgs = match serde_json::from_value(args) {
            Ok(a) => a,
            Err(err) => {
                return Ok(RawToolOutput::err(format!("invalid bash arguments: {err}")));
            }
        };
        if parsed.command.trim().is_empty() {
            return Ok(RawToolOutput::err("bash requires a non-empty 'command'"));
        }

        let host = match self.attached_host() {
            Ok(c) => c,
            Err(out) => return Ok(out),
        };
        let effective_cwd = match parsed.cwd.as_deref() {
            Some(raw) if !raw.trim().is_empty() => {
                match self.resolve_and_guard_path(&host, raw).await {
                    Ok(p) => p,
                    Err(msg) => return Ok(RawToolOutput::err(msg)),
                }
            }
            _ => host.root.clone(),
        };
        match self
            .effector
            .fs_stat(&effective_cwd.to_string_lossy())
            .await
        {
            Ok(st) if st.is_dir() => {}
            Ok(st) if st.exists => {
                return Ok(RawToolOutput::err(format!(
                    "bash cwd '{}' is not a directory",
                    effective_cwd.display()
                )));
            }
            Ok(_) => {
                return Ok(RawToolOutput::err(host.missing(
                    &effective_cwd,
                    format!(
                        "bash cwd '{}' does not exist: {}",
                        effective_cwd.display(),
                        missing_path_error()
                    ),
                )));
            }
            Err(err) => {
                return Ok(RawToolOutput::err(format!(
                    "bash cwd '{}' does not exist: {err}",
                    effective_cwd.display()
                )));
            }
        }

        let mut effective_cwd = effective_cwd;
        let mut ran_confined: Option<String> = None;
        let requested = match parsed.needs.as_deref().map(str::trim) {
            None | Some("") => self.default_sandbox,
            Some("network") => SandboxProfile::ReadOnly,
            Some("unconfined") => {
                // Everything the command refers to is in a folder that is open (the user named
                // it): it does not need the whole machine. Run it confined and say so; asked
                // again, the normal question is raised.
                match self
                    .confine_instead_of_unconfined(&parsed.command, &effective_cwd, &host)
                    .await
                {
                    Some(d) => {
                        if let Some(cwd) = d.cwd {
                            effective_cwd = cwd;
                        }
                        ran_confined = Some(format!(
                            "ran confined: {} is open, so needs: unconfined was not required",
                            d.folder
                        ));
                        self.default_sandbox
                    }
                    None => SandboxProfile::HostFull,
                }
            }
            Some(other) => {
                return Ok(RawToolOutput::err(format!(
                    "invalid bash needs '{other}': use \"network\" or \"unconfined\", or leave it out"
                )));
            }
        };
        // The policy layer's verdict can only tighten what the tool asks for.
        let profile = tighter(requested, ctx.sandbox);
        let timeout = parsed
            .timeout_ms
            .map(Duration::from_millis)
            .unwrap_or(self.default_timeout);
        let outcome = self
            .run_sandboxed_shell(
                TOOL_BASH,
                &parsed.command,
                &effective_cwd,
                &host.root,
                profile,
                timeout,
                &parsed.secrets,
                ctx,
            )
            .await?;

        let (receipt_key, output) = match outcome {
            ShellOutcome::Finished {
                receipt_key,
                output,
            } => (receipt_key, output),
            ShellOutcome::SpawnFailed(err_msg) => {
                let text = match err_msg.strip_prefix(crate::effector::DENIED_PREFIX) {
                    Some(reason) => format!("bash was not run: {reason}"),
                    None => format!("bash failed to spawn: {err_msg}"),
                };
                return Ok(RawToolOutput::err(text)
                    .with_exit_code(None)
                    .with_taint(ctx.taint));
            }
        };

        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        // Sections before the output (a timeout or cancel), the output itself (exit code,
        // stdout, stderr: what a repeat is answered relative to) and the notes after it.
        let mut head = Vec::new();
        if output.timed_out {
            head.push(format!(
                "timed_out: true (limit {} ms)",
                parsed
                    .timeout_ms
                    .unwrap_or_else(|| u64::try_from(self.default_timeout.as_millis()).unwrap_or(DEFAULT_BASH_TIMEOUT_MS))
            ));
        } else if output.cancelled {
            head.push("cancelled: true".to_string());
        }
        let mut body = Vec::new();
        match output.exit_code {
            Some(code) => body.push(format!("exit_code: {code}")),
            None => body.push("exit_code: none".to_string()),
        }

        if !stdout.is_empty() {
            let trunc = if output.stdout_truncated {
                " [truncated]"
            } else {
                ""
            };
            body.push(format!("stdout{trunc}:\n{stdout}"));
        }
        if !stderr.is_empty() {
            let trunc = if output.stderr_truncated {
                " [truncated]"
            } else {
                ""
            };
            body.push(format!("stderr{trunc}:\n{stderr}"));
        }

        let is_error = output.timed_out || output.cancelled || output.exit_code != Some(0);
        let mut tail = Vec::new();
        if is_error
            && profile != SandboxProfile::HostFull
            && let Some(hint) = retry_hint(&stdout, &stderr, profile)
        {
            tail.push(hint.to_string());
        }
        if profile != SandboxProfile::HostFull
            && (!host.dangerzone || ctx.taint == TaintLevel::UntrustedExternal || stderr.contains("this command ran confined"))
            && names_hidden_path(&parsed.command, &effective_cwd, &host)
        {
            tail.push(HIDDEN_PATHS_NOTE.to_string());
        }
        // A repeat of the same command (same folder, same mode) is answered relative to its
        // previous run when that is still in the model's context.
        let (delta, count_change) = self.repeat_answer(
            ctx,
            repeat::CommandKey::new(
                TOOL_BASH,
                &parsed.command,
                &effective_cwd.to_string_lossy(),
                parsed.needs.as_deref(),
                &parsed.secrets,
                &format!("{profile:?}"),
            ),
            repeat::Run {
                stdout: stdout.to_string(),
                stderr: stderr.to_string(),
                exit: output.exit_code,
            },
            &output,
            !parsed.full,
        );
        if let Some(change) = count_change { head.push(change); }
        let assemble = |middle: &[String]| {
            // The line that explains why the command was not run as asked comes first.
            let mut sections: Vec<String> = ran_confined.iter().cloned().collect();
            sections.extend(head.iter().cloned());
            sections.extend(middle.iter().cloned());
            sections.extend(tail.iter().cloned());
            sections.join("\n")
        };
        let content = assemble(&body);
        let mut raw_out = RawToolOutput {
            content,
            is_error,
            exit_code: output.exit_code,
            taint: ctx.taint,
            notices: Vec::new(),
            baseline_full: None,
            model_text: None,
            explicit_request: parsed.full,
            changed_files: Vec::new(),
        };
        let cur_epoch = self
            .diff_tracker
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .epoch();
        if let Some(delta) = delta {
            raw_out.model_text = Some(assemble(&[delta]));
            let full = raw_out.content.clone();
            raw_out = raw_out.with_baseline_full(&full);
        } else if is_error && !parsed.full {
            let prev = {
                let mut slot = self
                    .last_failed_diag
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                let prev = slot
                    .as_ref()
                    .filter(|(ep, _)| *ep == cur_epoch)
                    .map(|(_, s)| s.clone());
                *slot = Some((cur_epoch, raw_out.content.clone()));
                prev
            };
            if let Some(prev_txt) = prev
                && let Some(diag_delta) =
                    agd_core::elision::diff_diagnostic_retry(&prev_txt, &raw_out.content)
            {
                let full = raw_out.content.clone();
                raw_out.model_text = Some(assemble(&[diag_delta]));
                raw_out = raw_out.with_baseline_full(&full);
            }
        } else if !is_error {
            let mut slot = self
                .last_failed_diag
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if slot.as_ref().is_some_and(|(ep, _)| *ep == cur_epoch) {
                *slot = None;
            }
        }
        if output.timed_out {
            raw_out.notices.push(format!(
                "bash command timed out (receipt {receipt_key} marked Indeterminate)"
            ));
        }
        Ok(raw_out)
    }

    async fn exec_folder_open(&self, args: Value) -> EngineResult<RawToolOutput> {
        let parsed: FolderOpenArgs = match serde_json::from_value(args) {
            Ok(a) => a,
            Err(err) => {
                return Ok(RawToolOutput::err(format!(
                    "invalid folder_open arguments: {err}"
                )));
            }
        };
        let raw = parsed.path.trim();
        if raw.is_empty() {
            return Ok(RawToolOutput::err("folder_open requires a non-empty 'path'"));
        }
        let host = match self.attached_host() {
            Ok(c) => c,
            Err(out) => return Ok(out.with_taint(TaintLevel::LocalRepo)),
        };
        // `~` and relative paths are resolved here with the host's home and workspace; the
        // symlinks are resolved on the machine with the hands, which also decides.
        let resolved = match self.resolve_and_guard_path(&host, raw).await {
            Ok(p) => p,
            Err(msg) => return Ok(RawToolOutput::err(msg).with_taint(TaintLevel::LocalRepo)),
        };
        let canonical = canonicalize_nearest_existing(&*self.effector, &resolved).await;
        // The claim that the user typed this path (the executing side confirms it): in the
        // record, by the path the mind gave or by where it leads.
        let claim = {
            let named = self.user_named.lock().unwrap_or_else(|e| e.into_inner());
            named.covers(&resolved) || canonical.as_deref().is_some_and(|c| named.covers(c))
        };
        let resp = self
            .effector
            .call(EffectRequest::FolderOpen {
                path: resolved.to_string_lossy().into_owned(),
                user_named: claim,
                implicit: false,
            })
            .await;
        Ok(match resp {
            EffectResponse::Folder {
                path,
                entries,
                entries_truncated,
                opened,
            } => {
                let mut lines = vec![format!("opened {path}")];
                let more = if entries_truncated { ", ..." } else { "" };
                if entries.is_empty() {
                    lines.push("(empty)".to_string());
                } else {
                    lines.push(format!("entries: {}{more}", entries.join("  ")));
                }
                let all: Vec<String> = opened.iter().map(|f| f.path.clone()).collect();
                lines.push(format!("opened folders besides the workspace: {}", all.join(", ")));
                RawToolOutput::ok(lines.join("\n")).with_taint(TaintLevel::LocalRepo)
            }
            EffectResponse::Error { code, message } => {
                let text = match code {
                    EffectErrorCode::DeniedByGuard | EffectErrorCode::DeniedByUser => {
                        format!("folder_open was not done: {message}")
                    }
                    _ => format!("folder_open failed: {message}"),
                };
                RawToolOutput::err(text).with_taint(TaintLevel::LocalRepo)
            }
            other => RawToolOutput::err(format!("folder_open: unexpected answer {other:?}"))
                .with_taint(TaintLevel::LocalRepo),
        })
    }

    /// Decide how a finished run is answered and remember it. Returns the delta text when the
    /// previous run of the same command is still in the model's context and the output is worth
    /// answering relative to it; `None` means "send the full output". Only the mind's own calls
    /// take part (a subagent has a context of its own). A run that was cancelled, timed out,
    /// had its output cut by the cap or has no exit code is never compared and makes the next
    /// run of that command a full one.
    fn repeat_answer(
        &self,
        ctx: &ToolExecutionContext,
        key: repeat::CommandKey,
        run: repeat::Run,
        output: &CommandOutput,
        allow_delta: bool,
    ) -> (Option<String>, Option<String>) {
        if ctx.principal != Principal::Continuum {
            return (None, None);
        }
        let clean = !output.timed_out
            && !output.cancelled
            && !output.stdout_truncated
            && !output.stderr_truncated
            && output.exit_code.is_some();
        let epoch = self
            .diff_tracker
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .epoch();
        let mut mem = self
            .command_memory
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        mem.sync_epoch(epoch);
        let answer = if clean && allow_delta {
            mem.previous(&key)
                .and_then(|prev| repeat::delta_answer(prev, &run))
        } else {
            None
        };
        let count_change = if clean {
            mem.previous(&key).and_then(|prev| prev.test_count_change(&run))
        } else { None };
        if clean {
            mem.remember(key, run);
        } else {
            mem.forget(&key);
        }
        (answer, count_change)
    }

    async fn run_inline_verify(
        &self,
        verify_cmd: Option<&str>,
        ctx: &ToolExecutionContext,
    ) -> EngineResult<Option<VerifyRun>> {
        let Some(cmd) = verify_cmd.map(str::trim).filter(|s| !s.is_empty()) else {
            return Ok(None);
        };

        let host = match self.attached_host() {
            Ok(h) => h,
            Err(out) => return Ok(Some(VerifyRun::plain(1, out.content))),
        };
        let effective_cwd = host.root.clone();
        let effective_sandbox = tighter(self.default_sandbox, ctx.sandbox);
        let outcome = self
            .run_sandboxed_shell(
                "verify_cmd",
                cmd,
                &effective_cwd,
                &host.root,
                effective_sandbox,
                self.default_timeout,
                &[],
                ctx,
            )
            .await?;

        let output = match outcome {
            ShellOutcome::Finished { output, .. } => output,
            ShellOutcome::SpawnFailed(err_msg) => {
                return Ok(Some(VerifyRun::plain(
                    1,
                    format!("verify_cmd failed to spawn: {err_msg}"),
                )));
            }
        };

        let exit_code = output.exit_code.unwrap_or(1);
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        let mut combined = String::new();
        if output.timed_out {
            combined.push_str(&format!(
                "timed_out: true (limit {} ms)\n",
                u64::try_from(self.default_timeout.as_millis()).unwrap_or(DEFAULT_BASH_TIMEOUT_MS)
            ));
        } else if output.cancelled {
            combined.push_str("cancelled: true\n");
        }
        if !stdout.is_empty() {
            combined.push_str(&stdout);
        }
        if !stderr.is_empty() {
            if !combined.is_empty() && !combined.ends_with('\n') {
                combined.push('\n');
            }
            combined.push_str("[stderr]\n");
            combined.push_str(&stderr);
        }
        let run = repeat::Run {
            stdout: stdout.to_string(),
            stderr: stderr.to_string(),
            exit: output.exit_code,
        };
        let key = repeat::CommandKey::new(
            "verify_cmd",
            cmd,
            &effective_cwd.to_string_lossy(),
            None,
            &[],
            &format!("{effective_sandbox:?}"),
        );
        let (delta, count_change) = self.repeat_answer(ctx, key, run, &output, true);
        if let Some(change) = &count_change {
            combined = format!("{change}\n{combined}");
        }
        let delta = delta.map(|text| match &count_change {
            Some(change) => format!("{change}\n{text}"),
            None => text,
        });
        let elided = elide_tool_output(&combined, Some(exit_code), &self.elision);
        Ok(Some(VerifyRun {
            exit: exit_code,
            text: elided.content,
            delta,
        }))
    }

    async fn run_sandboxed_shell(
        &self,
        tool_label: &str,
        command: &str,
        cwd: &Path,
        workspace_root: &Path,
        profile: SandboxProfile,
        timeout: Duration,
        secrets: &[String],
        ctx: &ToolExecutionContext,
    ) -> EngineResult<ShellOutcome> {
        let mut spec = SandboxCommandSpec::new("/bin/sh", cwd, profile);
        spec.args = vec!["-c".to_string(), command.to_string()];
        spec.worktree_dir = Some(normalize_lexical(workspace_root));

        let seq = self.allocate_receipt_seq()?;
        let receipt_key = keys::receipt(seq);

        // Persist durable Planned receipt in ShardId::Continuum BEFORE spawning.
        let initial_planned = ActionReceipt {
            seq,
            tool_call_id: ctx.tool_call_id.clone(),
            principal: ctx.principal.to_string(),
            tool: tool_label.to_string(),
            target: command.to_string(),
            taint: ctx.taint,
            status: ReceiptStatus::Planned { pgid: None, op_id: None },
            timestamp_ms: now_millis(),
        };
        self.persist_continuum_receipt(&receipt_key, &initial_planned)?;

        let mut req = RunRequest::new(
            seq,
            ctx.tool_call_id.clone(),
            ctx.principal.to_string(),
            tool_label,
            command.to_string(),
            ctx.taint,
            spec,
        );
        req.timeout = timeout;
        req.approval = ctx.approval.clone();
        req.secrets = secrets.to_vec();

        let backend_for_planned = self.backend.clone();
        let receipt_key_for_planned = receipt_key.clone();
        let planned_persist_err: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let planned_persist_err_c = Arc::clone(&planned_persist_err);

        let run_res = run_with_receipt_on(&*self.effector, req, None, move |planned_with_pgid| {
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

        let (output, final_receipt) = match run_res {
            Ok(pair) => pair,
            Err(err) => {
                let ind_receipt = ActionReceipt {
                    seq,
                    tool_call_id: ctx.tool_call_id.clone(),
                    principal: ctx.principal.to_string(),
                    tool: tool_label.to_string(),
                    target: command.to_string(),
                    taint: ctx.taint,
                    status: ReceiptStatus::Indeterminate {
                        reason: err.to_string(),
                    },
                    timestamp_ms: now_millis(),
                };
                self.persist_continuum_receipt(&receipt_key, &ind_receipt)?;
                let text = match &err {
                    agd_effector::SandboxError::Os(m) if m.starts_with(crate::effector::DENIED_PREFIX) => {
                        m.clone()
                    }
                    other => other.to_string(),
                };
                return Ok(ShellOutcome::SpawnFailed(text));
            }
        };

        self.persist_continuum_receipt(&receipt_key, &final_receipt)?;
        Ok(ShellOutcome::Finished {
            receipt_key,
            output,
        })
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

    /// Keeps the content fact of `relpath` (the hash that notes written `from` the file witness)
    /// as the file is now. A content change changes it, a touch does not. Best effort: a failure
    /// to write it never fails the tool.
    async fn record_content(&self, relpath: &str, hash: &str) {
        // Only with a project id already resolved: resolving it runs git on the host, and a
        // write must not cause effects of its own. (The refresh at the start of a turn covers
        // what this misses.)
        let cached = self
            .project_id_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let Some(repo_id) = cached else {
            return;
        };
        let mut backend = self.backend.clone();
        let _ = backend.set_observed_content(&ShardId::Project(repo_id), relpath, hash, true);
    }

    /// For `shard_write` with `from`: resolves each path against the workspace, and makes sure
    /// its content fact exists (taken from the file as it is now when the mind has not read or
    /// written it before; one the mind's own read or write made is left as it is, so that a
    /// change since is seen). Returns the project shard and the relative paths, or the message
    /// of the tool error.
    pub async fn ensure_note_sources(
        &self,
        from: &[String],
    ) -> std::result::Result<(ShardId, Vec<String>), String> {
        let host = self.attached_host().map_err(|out| out.content)?;
        let mut rels = Vec::with_capacity(from.len());
        for raw in from {
            if raw.trim().is_empty() {
                return Err("shard_write 'from' holds an empty path".to_string());
            }
            let resolved = self.resolve_and_guard_path(&host, raw).await?;
            let rel = self.relpath_for(&host, &resolved).await;
            let (fp, _) = read_live_fingerprint(&*self.effector, &resolved)
                .await
                .map_err(|e| format!("shard_write 'from': cannot read '{rel}': {e}"))?;
            let repo_id = self.project_id().await;
            let shard = ShardId::Project(repo_id);
            let backend = self.backend.clone();
            let existing = backend
                .get(
                    &shard,
                    &keys::observed(&rel),
                    &Prop::Custom(agd_core::backend::OBSERVED_CONTENT_PROP.to_string()),
                )
                .map_err(|e| e.to_string())?;
            if existing.is_none() {
                let mut backend = backend;
                backend
                    .set_observed_content(&shard, &rel, &fp.blake3_hex, true)
                    .map_err(|e| e.to_string())?;
            }
            rels.push(rel);
        }
        let repo_id = self.project_id().await;
        Ok((ShardId::Project(repo_id), rels))
    }

    /// Brings the content facts of the files that standing notes were written from up to date
    /// with the disk (a file that is gone becomes `absent`). The disk is outside the store, so
    /// this is what makes the library's staleness see an external change; it runs where the
    /// drift scan runs. Returns how many facts changed.
    pub async fn refresh_note_sources(&self) -> usize {
        let Some(info) = self.effector.host() else {
            return 0;
        };
        let root = PathBuf::from(&info.workspace_root);
        // Nothing to do, and no effect on the host (resolving the project id runs git), unless
        // some project shard holds a note written from files.
        let any_notes = self
            .backend
            .known_shards()
            .unwrap_or_default()
            .iter()
            .filter(|s| matches!(s, ShardId::Project(_)))
            .any(|s| self.backend.note_sources(s).map(|p| !p.is_empty()).unwrap_or(false));
        if !any_notes {
            return 0;
        }
        let repo_id = self.project_id().await;
        let shard = ShardId::Project(repo_id);
        let paths = match self.backend.note_sources(&shard) {
            Ok(p) => p,
            Err(_) => return 0,
        };
        let mut changed = 0;
        for rel in paths {
            let live = match read_live_fingerprint(&*self.effector, &root.join(&rel)).await {
                Ok((fp, _)) => fp.blake3_hex,
                Err(_) => agd_core::backend::CONTENT_ABSENT.to_string(),
            };
            let mut backend = self.backend.clone();
            if backend
                .set_observed_content(&shard, &rel, &live, true)
                .unwrap_or(false)
            {
                changed += 1;
            }
        }
        changed
    }

    async fn resolve_and_guard_path(
        &self,
        host: &HostCtx,
        raw: &str,
    ) -> std::result::Result<PathBuf, String> {
        let trimmed = raw.trim();
        if is_sensitive_path_str(trimmed) {
            return Err(format!("access to credential path '{trimmed}' is blocked"));
        }

        let resolved = resolve_lexical_path_in(&host.root, trimmed, &host.home);
        let resolved_str = resolved.to_string_lossy();
        if is_sensitive_path_str(&resolved_str) {
            return Err(format!("access to credential path '{trimmed}' is blocked"));
        }

        if let Some(canon) = canonicalize_nearest_existing(&*self.effector, &resolved).await {
            let canon_str = canon.to_string_lossy();
            if is_sensitive_path_str(&canon_str) {
                return Err(format!("access to credential path '{trimmed}' is blocked"));
            }
        }

        Ok(resolved)
    }

    async fn resolve_relative_contained_dir(
        &self,
        host: &HostCtx,
        raw: &str,
    ) -> std::result::Result<PathBuf, String> {
        let resolved = self.resolve_and_guard_path(host, raw).await?;
        let candidate_path = expand_tilde_in(raw.trim(), &host.home);
        if candidate_path.is_relative() {
            let norm_ws = host.root.clone();
            if !resolved.starts_with(&norm_ws) {
                return Err(format!(
                    "relative path '{raw}' escapes workspace root '{}'",
                    host.root.display()
                ));
            }
        }
        Ok(resolved)
    }

    async fn relpath_for(&self, host: &HostCtx, resolved: &Path) -> String {
        let norm_ws = host.root.clone();
        let norm_target = normalize_lexical(resolved);
        if let Ok(rel) = norm_target.strip_prefix(&norm_ws) {
            let s = rel.to_string_lossy().replace('\\', "/");
            return if s.is_empty() { ".".to_string() } else { s };
        }

        // The host reports a canonical workspace root.
        if let Some(canon_target) = canonicalize_nearest_existing(&*self.effector, resolved).await
            && let Ok(rel) = canon_target.strip_prefix(&host.root)
        {
            let s = rel.to_string_lossy().replace('\\', "/");
            return if s.is_empty() { ".".to_string() } else { s };
        }

        // Follow-up reads and edits must resolve back to this file outside the workspace.
        norm_target.to_string_lossy().replace('\\', "/")
    }

    fn check_tracked_drift(
        &self,
        relpath: &str,
        live_fp: Option<FileFingerprint>,
    ) -> Option<RawToolOutput> {
        let is_tracked = {
            let tracker = self
                .diff_tracker
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            tracker.baseline_fingerprint(relpath).is_some()
        };

        if !is_tracked {
            let mut pending = self
                .pending_reread
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            pending.remove(relpath);
            return None;
        }

        let already_pending = {
            let pending = self
                .pending_reread
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            pending.contains(relpath)
        };

        let drift = {
            let mut tracker = self
                .diff_tracker
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            tracker.check_external_drift(relpath, live_fp)
        };

        if !already_pending && drift == DriftKind::Unchanged {
            return None;
        }

        {
            let mut pending = self
                .pending_reread
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            pending.insert(relpath.to_string());
        }

        let detail = match drift {
            DriftKind::ModifiedExternally { old_hash, new_hash } => {
                format!("modified externally (old_hash={old_hash}, new_hash={new_hash})")
            }
            DriftKind::DeletedExternally => "deleted externally since last observation".to_string(),
            DriftKind::CreatedExternally => "recreated externally since last observation".to_string(),
            DriftKind::Unchanged => {
                "previously drifted externally and has not been re-read yet".to_string()
            }
        };

        let payload = json!({
            "error": "external_drift_detected",
            "path": relpath,
            "detail": detail,
            "guidance": format!("File '{relpath}' changed on disk since your last read/edit. Call fs_read on '{relpath}' first before modifying it.")
        });
        let text = serde_json::to_string_pretty(&payload).unwrap_or_else(|_| {
            format!(
                "external_drift_detected on '{relpath}': {detail}; call fs_read first before modifying it."
            )
        });
        Some(RawToolOutput::err(text))
    }

    fn invalidate_epoch_read_paths(&self, relpaths: &[&str]) {
        let mut cache = self
            .epoch_read_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        cache
            .entries
            .retain(|(p, _, _, _), _| !relpaths.contains(&p.as_str()));
    }

    /// How many times the model's context was rebuilt or shrunk (see [`ReadMemory`]).
    fn context_epoch(&self) -> u64 {
        self.diff_tracker
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .epoch()
    }

    /// Pre-hydrate up to 3 symbol definitions or `path:line` stack-trace windows extracted from
    /// `user_text` into `<pre_hydrated_symbols>` XML so the model can edit in 1 turn.
    pub async fn prehydrate_symbols_and_frames(
        &self,
        user_text: &str,
        policy: &PolicyConfig,
        principal: &Principal,
        taint: TaintLevel,
        max_total_bytes: usize,
    ) -> Option<String> {
        if max_total_bytes == 0 || user_text.trim().is_empty() {
            return None;
        }
        let host = self.attached_host().ok()?;
        let mut blocks: Vec<String> = Vec::new();
        let mut total_bytes: usize = 0;
        let mut seen: BTreeSet<(String, usize)> = BTreeSet::new();

        // 1. Extract `path:line` stack-trace frames (e.g., `--> src/foo.rs:42` or `src/bar.rs:17`).
        for tok in user_text.split_whitespace() {
            if blocks.len() >= 3 {
                break;
            }
            let cleaned = tok.trim_matches(|c: char| {
                matches!(c, '`' | '"' | '\'' | ',' | ';' | '(' | ')' | '[' | ']')
            });
            let Some((raw_path, rest)) = cleaned.split_once(':') else {
                continue;
            };
            if !(raw_path.contains('/') || raw_path.ends_with(".rs") || raw_path.ends_with(".py") || raw_path.ends_with(".ts") || raw_path.ends_with(".js")) {
                continue;
            }
            let line_digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
            let Ok(target_line) = line_digits.parse::<usize>() else {
                continue;
            };
            if target_line == 0 || is_sensitive_path_str(raw_path) {
                continue;
            }
            let Ok(resolved) = self.resolve_and_guard_path(&host, raw_path).await else {
                continue;
            };
            let resolved_str = resolved.to_string_lossy().into_owned();
            let Ok(stat) = self.effector.fs_stat(&resolved_str).await else {
                continue;
            };
            if !stat.is_file() || stat.size > 262_144 {
                continue;
            }
            let verdict = policy.evaluate(&PolicyRequest {
                principal: principal.clone(),
                tool: TOOL_FS_READ.to_string(),
                category: ActionCategory::Read,
                target: resolved_str.clone(),
                taint,
            });
            if !matches!(verdict, PolicyVerdict::Allow) {
                continue;
            }
            let Ok(file) = self.effector.fs_read(&resolved_str).await else {
                continue;
            };
            let Ok(content) = String::from_utf8(file.bytes.clone()) else {
                continue;
            };
            let lines: Vec<&str> = content.lines().collect();
            if lines.is_empty() || target_line > lines.len() {
                continue;
            }
            let relpath = self.relpath_for(&host, &resolved).await;
            let start = target_line.saturating_sub(18).max(1);
            let end = (target_line + 22).min(lines.len());
            if !seen.insert((relpath.clone(), start)) {
                continue;
            }
            let rendered = self.render_slice(&lines, start, end, true);
            let chunk = format!("[frame: {relpath}:{start}..={end}]\n{rendered}");
            if total_bytes + chunk.len() > max_total_bytes {
                break;
            }
            total_bytes += chunk.len();
            blocks.push(chunk);
            let mtime_ns = mtime_to_u64(file.mtime_ns);
            let fp = FileFingerprint::from_bytes(&file.bytes, mtime_ns);
            let mut tracker = self.diff_tracker.lock().unwrap_or_else(|e| e.into_inner());
            if tracker.baseline_fingerprint(&relpath).is_none() {
                tracker.record_baseline(relpath, fp, Some(content));
            }
        }

        // 1b. Extract qualified `Type::method` references first so only the single enclosing
        // method is sent instead of the entire `impl` block.
        let root_str = host.root.to_string_lossy().into_owned();
        let mut seen_methods = BTreeSet::new();
        for tok in user_text.split(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != ':') {
            if blocks.len() >= 3 || total_bytes >= max_total_bytes {
                break;
            }
            let Some((ty, method)) = tok.split_once("::") else {
                continue;
            };
            let ty = ty.trim();
            let method = method.trim();
            if ty.len() < 3 || method.len() < 2 || method.contains("::") {
                continue;
            }
            if !seen_methods.insert((ty.to_string(), method.to_string())) {
                continue;
            }
            let Ok(out) = self.effector.search(&root_str, ty, 8).await else {
                continue;
            };
            let Some(hit) = out.matches.iter().find(|m| {
                let p = m.path.replace('\\', "/");
                !is_sensitive_path_str(&p) && m.line.contains("impl ") && m.line.contains(ty)
            }).or_else(|| {
                out.matches.iter().find(|m| {
                    let p = m.path.replace('\\', "/");
                    !is_sensitive_path_str(&p) && is_symbol_definition_line(&m.line, ty)
                })
            }) else {
                continue;
            };
            let rel_candidate = hit.path.replace('\\', "/");
            let Ok(resolved) = self.resolve_and_guard_path(&host, &rel_candidate).await else {
                continue;
            };
            let resolved_str = resolved.to_string_lossy().into_owned();
            let verdict = policy.evaluate(&PolicyRequest {
                principal: principal.clone(),
                tool: TOOL_FS_READ.to_string(),
                category: ActionCategory::Read,
                target: resolved_str.clone(),
                taint,
            });
            if !matches!(verdict, PolicyVerdict::Allow) {
                continue;
            }
            let Ok(file) = self.effector.fs_read(&resolved_str).await else {
                continue;
            };
            let Ok(content) = String::from_utf8(file.bytes.clone()) else {
                continue;
            };
            let lines: Vec<&str> = content.lines().collect();
            let Some((start, raw_end)) = find_symbol_line_range(&lines, method) else {
                continue;
            };
            let end = raw_end.min(start + 35).min(lines.len());
            let relpath = self.relpath_for(&host, &resolved).await;
            if !seen.insert((relpath.clone(), start)) {
                continue;
            }
            let rendered = self.render_slice(&lines, start, end, true);
            let chunk = format!("[method: {ty}::{method} @ {relpath}:{start}..={end}]\n{rendered}");
            if total_bytes + chunk.len() > max_total_bytes {
                break;
            }
            total_bytes += chunk.len();
            blocks.push(chunk);
            let mtime_ns = mtime_to_u64(file.mtime_ns);
            let fp = FileFingerprint::from_bytes(&file.bytes, mtime_ns);
            let mut tracker = self.diff_tracker.lock().unwrap_or_else(|e| e.into_inner());
            if tracker.baseline_fingerprint(&relpath).is_none() {
                tracker.record_baseline(relpath, fp, Some(content));
            }
        }

        // 2. Extract symbol candidates (`>= 5` chars containing `_` or mixedCase) up to 3.
        let mut syms = Vec::new();
        let mut seen_syms = BTreeSet::new();
        for raw in user_text.split(|c: char| !c.is_ascii_alphanumeric() && c != '_') {
            if syms.len() >= 3 {
                break;
            }
            if raw.len() < 5 || raw.len() > 64 {
                continue;
            }
            let has_under = raw.contains('_');
            let has_upper = raw.chars().any(|c| c.is_ascii_uppercase());
            let has_lower = raw.chars().any(|c| c.is_ascii_lowercase());
            if !(has_under || (has_upper && has_lower && raw.chars().next().is_some_and(|c| c.is_ascii_alphabetic()))) {
                continue;
            }
            if seen_syms.insert(raw.to_string()) {
                syms.push(raw.to_string());
            }
        }
        for sym in syms {
            if blocks.len() >= 3 || total_bytes >= max_total_bytes {
                break;
            }
            let Ok(out) = self.effector.search(&root_str, &sym, 8).await else {
                continue;
            };
            let Some(hit) = out.matches.iter().find(|m| {
                let p = m.path.replace('\\', "/");
                if is_sensitive_path_str(&p) {
                    return false;
                }
                is_symbol_definition_line(&m.line, &sym)
            }) else {
                continue;
            };
            let rel_candidate = hit.path.replace('\\', "/");
            let Ok(resolved) = self.resolve_and_guard_path(&host, &rel_candidate).await else {
                continue;
            };
            let resolved_str = resolved.to_string_lossy().into_owned();
            let verdict = policy.evaluate(&PolicyRequest {
                principal: principal.clone(),
                tool: TOOL_FS_READ.to_string(),
                category: ActionCategory::Read,
                target: resolved_str.clone(),
                taint,
            });
            if !matches!(verdict, PolicyVerdict::Allow) {
                continue;
            }
            let Ok(file) = self.effector.fs_read(&resolved_str).await else {
                continue;
            };
            let Ok(content) = String::from_utf8(file.bytes.clone()) else {
                continue;
            };
            let lines: Vec<&str> = content.lines().collect();
            let Some((start, raw_end)) = find_symbol_line_range(&lines, &sym) else {
                continue;
            };
            let end = raw_end.min(start + 45).min(lines.len());
            let relpath = self.relpath_for(&host, &resolved).await;
            if !seen.insert((relpath.clone(), start)) {
                continue;
            }
            let rendered = self.render_slice(&lines, start, end, true);
            let chunk = format!("[symbol: {sym} @ {relpath}:{start}..={end}]\n{rendered}");
            if total_bytes + chunk.len() > max_total_bytes {
                break;
            }
            total_bytes += chunk.len();
            blocks.push(chunk);
            let mtime_ns = mtime_to_u64(file.mtime_ns);
            let fp = FileFingerprint::from_bytes(&file.bytes, mtime_ns);
            let mut tracker = self.diff_tracker.lock().unwrap_or_else(|e| e.into_inner());
            if tracker.baseline_fingerprint(&relpath).is_none() {
                tracker.record_baseline(relpath, fp, Some(content));
            }
        }

        // 3. Aessence formal Rust fault-localization slice when prompt references test failures.
        if user_text.contains("FAILED")
            || user_text.contains("assertion")
            || user_text.contains("panicked at")
            || user_text.contains("test_")
        {
            let mut rs_files: Vec<(String, String)> = Vec::new();
            let mut rs_seen: BTreeSet<String> = BTreeSet::new();
            for entry in walkdir::WalkDir::new(&host.root)
                .max_depth(4)
                .into_iter()
                .filter_map(Result::ok)
            {
                if rs_files.len() >= 128 {
                    break;
                }
                let p = entry.path();
                if !p.is_file() || p.extension().and_then(|e| e.to_str()) != Some("rs") {
                    continue;
                }
                let rel = p
                    .strip_prefix(&host.root)
                    .unwrap_or(p)
                    .to_string_lossy()
                    .replace('\\', "/");
                if rel.starts_with("target/")
                    || rel.starts_with(".git/")
                    || is_sensitive_path_str(&rel)
                    || !rs_seen.insert(rel.clone())
                {
                    continue;
                }
                let Ok(meta) = std::fs::metadata(p) else {
                    continue;
                };
                if meta.len() > 65_536 {
                    continue;
                }
                let Ok(text) = std::fs::read_to_string(p) else {
                    continue;
                };
                rs_files.push((rel, text));
            }
            if !rs_files.is_empty() {
                let refs: Vec<(&str, &str)> = rs_files
                    .iter()
                    .map(|(p, c)| (p.as_str(), c.as_str()))
                    .collect();
                let explicit_tests: Vec<&str> = user_text
                    .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
                    .filter(|t| t.starts_with("test_") && t.len() >= 6)
                    .collect();
                let model = {
                    let mut idx = self
                        .code_index
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    let _ = idx.sync_files(&refs);
                    idx.model().clone()
                };
                let loc =
                    aessence::code_scope::localize_fault(&model, &explicit_tests, user_text);
                let slice = loc.format_compact_slice(4);
                if !slice.is_empty() {
                    blocks.insert(0, slice);
                }
            }
        }

        if blocks.is_empty() {
            None
        } else {
            Some(format!(
                "<pre_hydrated_symbols>\n{}\n</pre_hydrated_symbols>",
                blocks.join("\n\n")
            ))
        }
    }

    /// Pre-hydrate up to 3 small readable workspace files into `<pre_hydrated_files>` XML
    /// while updating [`TurnDiffTracker`] and the epoch residual read cache.
    pub async fn prehydrate_paths(
        &self,
        candidate_paths: &[String],
        policy: &PolicyConfig,
        principal: &Principal,
        taint: TaintLevel,
        max_total_bytes: usize,
    ) -> Option<String> {
        let (epoch_empty, context_epoch) = {
            let tracker = self
                .diff_tracker
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            (tracker.tracked_paths().is_empty(), tracker.epoch())
        };
        // The pre-hydrated block goes into the caller's own context; only the main mind's is
        // the one the residual read answers speak for.
        let remembers = reads_are_remembered_for(principal);
        {
            let mut cache = self
                .epoch_read_cache
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            cache.sync_epoch(context_epoch);
            if epoch_empty {
                cache.entries.clear();
            }
        }

        if candidate_paths.is_empty() || max_total_bytes == 0 {
            return None;
        }
        let host = self.attached_host().ok()?;

        let mut seen_relpaths = BTreeSet::new();
        let mut blocks = Vec::new();
        let mut total_bytes: usize = 0;

        for raw_path in candidate_paths {
            if blocks.len() >= 3 {
                break;
            }
            let Ok(resolved) = self.resolve_and_guard_path(&host, raw_path).await else {
                continue;
            };
            let resolved_str = resolved.to_string_lossy().into_owned();
            let Ok(stat) = self.effector.fs_stat(&resolved_str).await else {
                continue;
            };
            if !stat.is_file() || stat.size > 32_768 {
                continue;
            }
            let verdict = policy.evaluate(&PolicyRequest {
                principal: principal.clone(),
                tool: TOOL_FS_READ.to_string(),
                category: ActionCategory::Read,
                target: resolved.to_string_lossy().into_owned(),
                taint,
            });
            if !matches!(verdict, PolicyVerdict::Allow) {
                continue;
            }
            let Ok(file) = self.effector.fs_read(&resolved_str).await else {
                continue;
            };
            let bytes = file.bytes;
            let Ok(content) = String::from_utf8(bytes.clone()) else {
                continue;
            };

            let relpath = self.relpath_for(&host, &resolved).await;
            if !seen_relpaths.insert(relpath.clone()) {
                continue;
            }
            let mtime_ns = mtime_to_u64(file.mtime_ns);
            let fp = FileFingerprint::from_bytes(&bytes, mtime_ns);
            let cache_key = (relpath.clone(), None, None, true);
            {
                let cache = self
                    .epoch_read_cache
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                if remembers && cache.entries.get(&cache_key) == Some(&fp.blake3_hex) {
                    continue;
                }
            }

            let all_lines: Vec<&str> = content.lines().collect();
            let total_lines = all_lines.len();
            let rendered = if total_lines > AUTO_FOLD_LINE_THRESHOLD {
                render_auto_fold(&relpath, &all_lines, true)
            } else {
                format_hashlines(&content, 1)
            };

            if !blocks.is_empty() && total_bytes.saturating_add(rendered.len()) > max_total_bytes {
                continue;
            }
            if blocks.is_empty() && rendered.len() > max_total_bytes {
                continue;
            }

            {
                let mut tracker = self
                    .diff_tracker
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                if tracker.baseline_fingerprint(&relpath).is_none() {
                    tracker.record_baseline(relpath.clone(), fp.clone(), Some(content));
                } else {
                    let _ = tracker.check_external_drift(&relpath, Some(fp.clone()));
                }
            }
            self.record_content(&relpath, &fp.blake3_hex).await;
            {
                let mut pending = self
                    .pending_reread
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                pending.remove(&relpath);
            }
            if remembers {
                let mut cache = self
                    .epoch_read_cache
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                cache.sync_epoch(context_epoch);
                cache.entries.insert(cache_key, fp.blake3_hex.clone());
            }

            total_bytes = total_bytes.saturating_add(rendered.len());
            let short_hash = &fp.blake3_hex[..12.min(fp.blake3_hex.len())];
            blocks.push(format!(
                "<pre_hydrated_file path=\"{relpath}\" blake3=\"{short_hash}\" lines=\"{total_lines}\">\n{rendered}\n</pre_hydrated_file>"
            ));
        }

        if blocks.is_empty() {
            None
        } else {
            Some(format!(
                "<pre_hydrated_files>\n{}\n</pre_hydrated_files>",
                blocks.join("\n")
            ))
        }
    }
}

impl<B: ContinuumBackend + Send + 'static> ToolExecutor for BuiltInToolSuite<B> {
    fn execute<'a>(
        &'a self,
        tool_name: &'a str,
        args: Value,
        ctx: &'a ToolExecutionContext,
    ) -> EngineFuture<'a, EngineResult<RawToolOutput>> {
        // The context's taint is known to the effector for the whole call: under untrusted
        // content the permission engine asks where it would have allowed.
        Box::pin(crate::effector::with_taint(ctx.taint, async move {
            // A folder the user named that this call refers to is opened first, as
            // `folder_open` would (so the call is decided with it open).
            self.open_referenced(tool_name, &args).await;
            match tool_name {
                TOOL_FS_READ => self.exec_fs_read(args, ctx).await,
                TOOL_FS_WRITE => self.exec_fs_write(args, ctx).await,
                TOOL_FS_EDIT_HASHLINE => self.exec_fs_edit_hashline(args, ctx).await,
                TOOL_APPLY_PATCH => self.exec_apply_patch(args, ctx).await,
                TOOL_SEARCH_CODE => self.exec_search_code(args).await,
                TOOL_BASH => self.exec_bash(args, ctx).await,
                TOOL_FOLDER_OPEN => self.exec_folder_open(args).await,
                other => Err(EngineError::Tool {
                    tool: other.to_string(),
                    message: format!("unknown built-in tool '{other}'"),
                }),
            }
        }))
    }
}

/// The profile to run with: what the tool asked for, unless the policy layer's verdict
/// (`verdict`) is a tighter one. A verdict never loosens the request.
fn tighter(requested: SandboxProfile, verdict: Option<SandboxProfile>) -> SandboxProfile {
    fn looseness(p: SandboxProfile) -> u8 {
        match p {
            SandboxProfile::WorktreeRwNetDisabled => 0,
            SandboxProfile::NetDisabled => 1,
            SandboxProfile::ReadOnly => 2,
            SandboxProfile::HostFull => 3,
        }
    }
    match verdict {
        Some(v) if looseness(v) < looseness(requested) => v,
        _ => requested,
    }
}

/// What a failed confined command's output says about why: when the engine's note says the
/// command ran confined and the output looks like a missing network or home directory, tell
/// the model it may retry with `needs`.
fn retry_hint(stdout: &str, stderr: &str, profile: SandboxProfile) -> Option<&'static str> {
    if !stderr.contains("this command ran confined") {
        return None;
    }
    let text = format!("{stdout}\n{stderr}").to_lowercase();
    let net = [
        "could not resolve host",
        "temporary failure in name resolution",
        "name or service not known",
        "network is unreachable",
        "no route to host",
        "failed to connect",
        "could not connect to server",
        "connection refused",
        "dns error",
        "unable to access 'http",
    ]
    .iter()
    .any(|p| text.contains(p));
    if net && profile != SandboxProfile::ReadOnly {
        return Some(
            "[agd] The command ran confined with the network off. If it needs the network, retry with needs=\"network\" (the user is asked unless a rule allows it).",
        );
    }
    let home = ["$home", "~/", "/.ssh", "/.config", "/.cargo", "/.npm", "/.gitconfig", "/.local"]
        .iter()
        .any(|p| text.contains(p))
        || (text.contains("/home/") && text.contains("no such file"));
    if home {
        return Some(
            "[agd] The command ran confined with the home directory hidden. If it needs files outside the workspace, retry with needs=\"unconfined\" (the user is asked unless a rule allows it).",
        );
    }
    None
}

/// What an inline `verify_cmd` produced: the (trimmed) output, and the delta against the
/// previous run when one applies.
struct VerifyRun {
    exit: i32,
    text: String,
    delta: Option<String>,
}

impl VerifyRun {
    fn plain(exit: i32, text: String) -> Self {
        Self { exit, text, delta: None }
    }

    /// Append the verify section to `summary` (the full text, archived) and return the text
    /// for the model when it differs.
    fn append_to(self, summary: &mut String) -> Option<String> {
        let head = format!("\n[verify_cmd exit={}]\n", self.exit);
        let base_len = summary.len();
        summary.push_str(&head);
        summary.push_str(&self.text);
        self.delta
            .map(|d| format!("{}{head}{d}", &summary[..base_len]))
    }
}

/// An edit tool's answer: `summary` is archived in full, `sent` (a verify delta) is what the
/// model gets when it differs.
fn edit_output(summary: String, sent: Option<String>, notice: String, changed_files: Vec<String>) -> RawToolOutput {
    let mut out = RawToolOutput::ok(summary.clone()).with_notice(notice);
    out.changed_files = changed_files;
    if let Some(sent) = sent {
        out = out.with_model_text(sent).with_baseline_full(&summary);
    }
    out
}

enum ShellOutcome {
    Finished {
        receipt_key: String,
        output: CommandOutput,
    },
    SpawnFailed(String),
}

// ============================================================================
// Tool Schema Definitions (Frozen PromptPlan.tools)
// ============================================================================

fn fs_read_def() -> ToolDef {
    ToolDef {
        name: TOOL_FS_READ.into(),
        description: "Read UTF-8 file (range or symbol).".into(),
        input_schema: json!({
            "type": "object",
            "properties": {
                "path": { "type": "string" },
                "start_line": { "type": "integer" },
                "end_line": { "type": "integer" },
                "symbol": { "type": "string" },
                "hashlines": {
                    "type": "boolean",
                    "default": true,
                    "description": "L:4hex hashes."
                },
                "force_full": { "type": "boolean" }
            },
            "required": ["path"]
        }),
    }
}

fn fs_write_def() -> ToolDef {
    ToolDef {
        name: TOOL_FS_WRITE.into(),
        description: "Write a UTF-8 file in the workspace; runs verify_cmd if given.".into(),
        input_schema: json!({
            "type": "object",
            "properties": {
                "path": { "type": "string" },
                "content": { "type": "string" },
                "overwrite": { "type": "boolean", "default": true },
                "verify_cmd": { "type": "string" }
            },
            "required": ["path", "content"]
        }),
    }
}

fn fs_edit_hashline_def() -> ToolDef {
    ToolDef {
        name: TOOL_FS_EDIT_HASHLINE.into(),
        description: "Edit file or files[] by line:hash anchors.".into(),
        input_schema: json!({
            "type": "object",
            "properties": {
                "path": { "type": "string" },
                "edits": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "properties": {
                            "span": { "type": "string", "description": "14:4528 or 14:4528..18:9abc" },
                            "new": { "type": "string" },
                            "insert_after": { "type": "string" }
                        },
                        "required": ["new"]
                    }
                },
                "files": { "type": "array" },
                "verify_cmd": { "type": "string" }
            }
        }),
    }
}

fn apply_patch_def() -> ToolDef {
    ToolDef {
        name: TOOL_APPLY_PATCH.into(),
        description: "Apply unified diff patch cleanly; runs optional verify_cmd.".into(),
        input_schema: json!({
            "type": "object",
            "properties": {
                "patch": { "type": "string" },
                "cwd": { "type": "string" },
                "verify_cmd": { "type": "string" }
            },
            "required": ["patch"]
        }),
    }
}

fn search_code_def() -> ToolDef {
    ToolDef {
        name: TOOL_SEARCH_CODE.into(),
        description: "Search files.".into(),
        input_schema: json!({
            "type": "object",
            "properties": {
                "pattern": { "type": "string" },
                "path": { "type": "string" },
                "max_matches": { "type": "integer", "default": 100 }
            },
            "required": ["pattern"]
        }),
    }
}

fn bash_def() -> ToolDef {
    ToolDef {
        name: TOOL_BASH.into(),
        description: "Run a shell command in the workspace (or cwd). Confined commands can use opened folders; `needs` asks for network or unconfined access.".into(),
        input_schema: json!({
            "type": "object",
            "properties": {
                "command": { "type": "string" },
                "cwd": { "type": "string" },
                "timeout_ms": { "type": "integer", "default": 30000 },
                "needs": {
                    "type": "string",
                    "enum": ["network", "unconfined"],
                    "description": "network: confined, network on. unconfined: no sandbox; unneeded for a folder the user mentioned."
                },
                "secrets": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Secret-index names, set as env vars, never shown."
                },
                "full": {
                    "type": "boolean",
                    "description": "true: whole output, not a delta."
                }
            },
            "required": ["command"]
        }),
    }
}

fn folder_open_def() -> ToolDef {
    ToolDef {
        name: TOOL_FOLDER_OPEN.into(),
        description: "Open another folder to work in; commands and file tools then work there. The user is asked unless they named the path.".into(),
        input_schema: json!({
            "type": "object",
            "properties": {
                "path": { "type": "string", "description": "Folder to open; `~` allowed." }
            },
            "required": ["path"]
        }),
    }
}

// ============================================================================
// Argument Deserialization Types
// ============================================================================

fn default_true() -> bool {
    true
}

fn default_max_matches() -> usize {
    DEFAULT_SEARCH_MAX_MATCHES
}

#[derive(Debug, Deserialize)]
struct FsReadArgs {
    path: String,
    #[serde(default)]
    start_line: Option<usize>,
    #[serde(default)]
    end_line: Option<usize>,
    #[serde(default)]
    symbol: Option<String>,
    #[serde(default)]
    hashlines: Option<bool>,
    #[serde(default)]
    force_full: bool,
}

#[derive(Debug, Deserialize)]
struct FsWriteArgs {
    path: String,
    content: String,
    #[serde(default = "default_true")]
    overwrite: bool,
    #[serde(default)]
    verify_cmd: Option<String>,
}

#[derive(Debug, Deserialize)]
struct FileEditBatchItem {
    path: String,
    edits: Vec<EditArgItem>,
}

#[derive(Debug, Deserialize)]
struct FsEditHashlineArgs {
    #[serde(default)]
    path: String,
    #[serde(default)]
    edits: Vec<EditArgItem>,
    #[serde(default)]
    files: Vec<FileEditBatchItem>,
    #[serde(default)]
    verify_cmd: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum ReplacementInput {
    Text(String),
    Lines(Vec<String>),
}

impl ReplacementInput {
    fn to_lines(&self) -> Vec<String> {
        match self {
            Self::Text(s) => {
                if s.is_empty() {
                    return Vec::new();
                }
                let stripped = s
                    .strip_suffix("\r\n")
                    .or_else(|| s.strip_suffix('\n'))
                    .unwrap_or(s);
                stripped
                    .split('\n')
                    .map(|line| line.strip_suffix('\r').unwrap_or(line).to_string())
                    .collect()
            }
            Self::Lines(lines) => lines.clone(),
        }
    }
}

#[derive(Debug, Default)]
enum OptionalField<T> {
    #[default]
    Missing,
    Null,
    Value(T),
}

impl<'de, T: Deserialize<'de>> Deserialize<'de> for OptionalField<T> {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        match Option::<T>::deserialize(deserializer)? {
            Some(v) => Ok(Self::Value(v)),
            None => Ok(Self::Null),
        }
    }
}

const HASHLINE_EDIT_EXAMPLE: &str =
    "(example: {\"span\":\"14:4528..18:9abc\",\"new\":\"replacement text\"})";

fn parse_line_anchor(raw: &str) -> std::result::Result<(usize, String), String> {
    let trimmed = raw.trim();
    let (line_str, hash_str) = trimmed.split_once(':').ok_or_else(|| {
        format!("invalid hashline anchor '{trimmed}'; expected 'LINE:HASH' {HASHLINE_EDIT_EXAMPLE}")
    })?;
    let line_digits = line_str.trim().trim_start_matches(['L', 'l']);
    let line: usize = line_digits.parse().map_err(|_| {
        format!("invalid line number in anchor '{trimmed}' {HASHLINE_EDIT_EXAMPLE}")
    })?;
    if line == 0 {
        return Err(format!(
            "line number in anchor '{trimmed}' must be >= 1 {HASHLINE_EDIT_EXAMPLE}"
        ));
    }
    let hash = hash_str.trim().trim_start_matches(['L', 'l']);
    if hash.is_empty() {
        return Err(format!(
            "missing line hash in anchor '{trimmed}' {HASHLINE_EDIT_EXAMPLE}"
        ));
    }
    Ok((line, hash.to_string()))
}

fn parse_span_spec(raw: &str) -> std::result::Result<(usize, String, usize, String), String> {
    let trimmed = raw.trim();
    let range_parts = trimmed
        .split_once("..=")
        .or_else(|| trimmed.split_once(".."))
        .or_else(|| trimmed.split_once('-'));
    if let Some((start_raw, end_raw)) = range_parts {
        let (sl, sh) = parse_line_anchor(start_raw)?;
        let (el, eh) = parse_line_anchor(end_raw)?;
        Ok((sl, sh, el, eh))
    } else {
        let (sl, sh) = parse_line_anchor(trimmed)?;
        Ok((sl, sh.clone(), sl, sh))
    }
}

#[derive(Debug, Deserialize)]
struct CompactEditArgs {
    #[serde(default)]
    op: Option<String>,
    #[serde(default, alias = "anchor")]
    span: Option<String>,
    #[serde(default)]
    insert_after: Option<String>,
    #[serde(default)]
    start_line: Option<usize>,
    #[serde(default)]
    start_hash: Option<String>,
    #[serde(default)]
    end_line: Option<usize>,
    #[serde(default)]
    end_hash: Option<String>,
    #[serde(default)]
    line: Option<usize>,
    #[serde(default)]
    hash: Option<String>,
    #[serde(default, alias = "replacement", alias = "lines")]
    new: OptionalField<ReplacementInput>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum EditArgItem {
    Explicit(HashlineEdit),
    Compact(CompactEditArgs),
}

impl EditArgItem {
    fn to_hashline_edit(&self) -> std::result::Result<HashlineEdit, String> {
        match self {
            Self::Explicit(edit) => Ok(edit.clone()),
            Self::Compact(compact) => {
                let op_norm = compact
                    .op
                    .as_deref()
                    .map(|s| s.trim().to_ascii_lowercase());
                let is_delete_op = matches!(
                    op_norm.as_deref(),
                    Some("delete" | "delete_range")
                );

                if let Some(insert_raw) = &compact.insert_after {
                    let (line, hash) = parse_line_anchor(insert_raw)?;
                    let lines = match &compact.new {
                        OptionalField::Value(r) => r.to_lines(),
                        OptionalField::Null => Vec::new(),
                        OptionalField::Missing => {
                            return Err("insert_after requires 'new' or 'replacement'".to_string());
                        }
                    };
                    return Ok(HashlineEdit::InsertAfter { line, hash, lines });
                }

                if op_norm.as_deref() == Some("insert_after")
                    && let (Some(line), Some(hash)) = (compact.line, &compact.hash)
                {
                    let lines = match &compact.new {
                        OptionalField::Value(r) => r.to_lines(),
                        OptionalField::Null => Vec::new(),
                        OptionalField::Missing => {
                            return Err("insert_after requires 'new' or 'lines'".to_string());
                        }
                    };
                    return Ok(HashlineEdit::InsertAfter {
                        line,
                        hash: hash.clone(),
                        lines,
                    });
                }

                let (start_line, start_hash, end_line, end_hash) = if let Some(span) = &compact.span
                {
                    parse_span_spec(span)?
                } else if let (Some(sl), Some(sh)) = (compact.start_line, &compact.start_hash) {
                    let el = compact.end_line.unwrap_or(sl);
                    let eh = match &compact.end_hash {
                        Some(h) => h.clone(),
                        None if el == sl => sh.clone(),
                        None => {
                            return Err(
                                "end_hash is required when end_line differs from start_line"
                                    .to_string(),
                            );
                        }
                    };
                    (sl, sh.clone(), el, eh)
                } else {
                    return Err(format!(
                        "edit requires 'span', 'insert_after', or ('start_line', 'start_hash') {HASHLINE_EDIT_EXAMPLE}"
                    ));
                };

                if is_delete_op {
                    return Ok(HashlineEdit::DeleteRange {
                        start_line,
                        start_hash,
                        end_line,
                        end_hash,
                    });
                }

                match &compact.new {
                    OptionalField::Null => Ok(HashlineEdit::DeleteRange {
                        start_line,
                        start_hash,
                        end_line,
                        end_hash,
                    }),
                    OptionalField::Value(replacement) => Ok(HashlineEdit::ReplaceRange {
                        start_line,
                        start_hash,
                        end_line,
                        end_hash,
                        replacement: replacement.to_lines(),
                    }),
                    OptionalField::Missing => Err(format!(
                        "edit requires 'new' or 'replacement' (or op='delete') {HASHLINE_EDIT_EXAMPLE}"
                    )),
                }
            }
        }
    }
}

#[derive(Debug, Deserialize)]
struct ApplyPatchArgs {
    patch: String,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    verify_cmd: Option<String>,
}

#[derive(Debug, Deserialize)]
struct SearchCodeArgs {
    pattern: String,
    #[serde(default)]
    path: Option<String>,
    #[serde(default = "default_max_matches")]
    max_matches: usize,
}

#[derive(Debug, Deserialize)]
struct FolderOpenArgs {
    path: String,
}

#[derive(Debug, Deserialize)]
struct BashArgs {
    command: String,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    timeout_ms: Option<u64>,
    /// `"network"` or `"unconfined"`: more than the confined default.
    #[serde(default)]
    needs: Option<String>,
    /// Names of stored secrets to expose to this command as environment variables.
    #[serde(default)]
    secrets: Vec<String>,
    /// Send the whole output even when it repeats the previous run of this command.
    #[serde(default)]
    full: bool,
}

// ============================================================================
// Helpers: Paths, Credentials, Patch Headers, Git Apply, Hashline Context
// ============================================================================

/// Check whether `path` is a protected credential path via [`is_credential_path`] or `.env` secret files.
fn is_sensitive_path_str(path: &str) -> bool {
    if is_credential_path(path) {
        return true;
    }
    let normalized = path.trim().replace('\\', "/").to_ascii_lowercase();
    normalized.split('/').any(|seg| {
        !seg.is_empty() && seg != "." && (seg == ".env" || seg.starts_with(".env."))
    })
}

fn is_core_protected_path(raw_rel: &str, resolved_str: &str) -> bool {
    for candidate in [raw_rel, resolved_str] {
        let norm = candidate.trim().replace('\\', "/");
        if norm == "core" || norm.starts_with("core/") || norm.contains("/core/") {
            return true;
        }
    }
    false
}

/// Expands a leading `~` using the daemon's own `HOME`. Only the policy classifiers use this;
/// tool effects expand against the attached host's home ([`expand_tilde_in`]).
fn expand_tilde(raw: &str) -> PathBuf {
    let home = std::env::var("HOME").unwrap_or_default();
    expand_tilde_in(raw, &home)
}

/// Expands a leading `~` using `home` (the host's home directory; empty means unknown).
fn expand_tilde_in(raw: &str, home: &str) -> PathBuf {
    if home.is_empty() {
        return PathBuf::from(raw);
    }
    if raw == "~" {
        return PathBuf::from(home);
    }
    if let Some(rest) = raw.strip_prefix("~/") {
        return PathBuf::from(home).join(rest);
    }
    PathBuf::from(raw)
}

fn resolve_lexical_path(base: &Path, raw: &str) -> PathBuf {
    let candidate = expand_tilde(raw.trim());
    let joined = if candidate.is_absolute() {
        candidate
    } else {
        base.join(candidate)
    };
    normalize_lexical(&joined)
}

fn resolve_lexical_path_in(base: &Path, raw: &str, home: &str) -> PathBuf {
    let candidate = expand_tilde_in(raw.trim(), home);
    let joined = if candidate.is_absolute() {
        candidate
    } else {
        base.join(candidate)
    };
    normalize_lexical(&joined)
}

fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(prefix) => out.push(prefix.as_os_str()),
            Component::RootDir => out.push(component.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if !matches!(
                    out.components().next_back(),
                    None | Some(Component::ParentDir | Component::RootDir | Component::Prefix(_))
                ) {
                    out.pop();
                } else if !out.is_absolute() {
                    out.push(component.as_os_str());
                }
            }
            Component::Normal(seg) => out.push(seg),
        }
    }
    out
}

/// Canonical form of the nearest existing ancestor of `path` (symlinks resolved), when the
/// effector can provide it. See [`Effector::canonicalize_nearest`].
async fn canonicalize_nearest_existing(effector: &dyn Effector, path: &Path) -> Option<PathBuf> {
    effector
        .canonicalize_nearest(&path.to_string_lossy())
        .await
        .map(PathBuf::from)
}

/// The I/O error text a missing path used to produce (`ENOENT`).
fn missing_path_error() -> std::io::Error {
    std::io::Error::from_raw_os_error(libc::ENOENT)
}

async fn read_live_fingerprint(
    effector: &dyn Effector,
    path: &Path,
) -> std::result::Result<(FileFingerprint, Vec<u8>), EffectError> {
    let file = effector.fs_read(&path.to_string_lossy()).await?;
    let mtime_ns = mtime_to_u64(file.mtime_ns);
    Ok((FileFingerprint::from_bytes(&file.bytes, mtime_ns), file.bytes))
}

const AUTO_FOLD_SYMBOL_PREFIXES: &[&str] = &[
    "pub fn ",
    "pub async fn ",
    "fn ",
    "async fn ",
    "pub struct ",
    "struct ",
    "pub enum ",
    "enum ",
    "pub trait ",
    "trait ",
    "impl ",
    "impl<",
    "def ",
    "async def ",
    "class ",
    "export function ",
    "export async function ",
    "export class ",
    "function ",
];

fn render_line_slice(lines: &[&str], start: usize, end: usize, hashlines: bool) -> String {
    render_line_slice_mode(lines, start, end, hashlines, false)
}

fn render_line_slice_mode(
    lines: &[&str],
    start: usize,
    end: usize,
    hashlines: bool,
    compact_2hex: bool,
) -> String {
    let slice = &lines[(start - 1)..end];
    if hashlines {
        slice
            .iter()
            .enumerate()
            .map(|(offset, line)| {
                let line_no = start + offset;
                if compact_2hex {
                    format!("{line_no}:{}|{line}", agd_core::edit::line_hash_short(line))
                } else {
                    format!("{line_no}:{} | {line}", line_hash(line))
                }
            })
            .collect::<Vec<_>>()
            .join("\n")
    } else {
        slice.join("\n")
    }
}

fn format_search_matches(entries: &[(String, usize, String)], compact_grouped: bool) -> String {
    if !compact_grouped {
        return entries
            .iter()
            .map(|(path, line_no, line)| format!("{path}:{line_no}: {line}"))
            .collect::<Vec<_>>()
            .join("\n");
    }
    let mut out = String::new();
    let mut current_file = "";
    for (path, line_no, line) in entries {
        if path != current_file {
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(&format!("== {path} =="));
            current_file = path.as_str();
        }
        let trimmed = line.trim();
        let clipped: String = if trimmed.chars().count() > 140 {
            let mut s: String = trimmed.chars().take(137).collect();
            s.push_str("...");
            s
        } else {
            trimmed.to_string()
        };
        out.push_str(&format!("\nL{line_no}: {clipped}"));
    }
    out
}

fn is_word_boundary_match(haystack: &str, needle: &str) -> bool {
    let mut start = 0;
    while let Some(pos) = haystack[start..].find(needle) {
        let abs = start + pos;
        let end = abs + needle.len();
        let prev_ok = haystack[..abs]
            .chars()
            .next_back()
            .is_none_or(|c| !c.is_ascii_alphanumeric() && c != '_');
        let next_ok = haystack[end..]
            .chars()
            .next()
            .is_none_or(|c| !c.is_ascii_alphanumeric() && c != '_');
        if prev_ok && next_ok {
            return true;
        }
        start = abs + needle.len().max(1);
    }
    false
}

fn is_symbol_definition_line(line: &str, symbol: &str) -> bool {
    let t = line.trim_start();
    let kw_prefixes = [
        "fn ",
        "pub fn ",
        "pub(crate) fn ",
        "pub(super) fn ",
        "async fn ",
        "pub async fn ",
        "struct ",
        "pub struct ",
        "pub(crate) struct ",
        "enum ",
        "pub enum ",
        "trait ",
        "pub trait ",
        "const ",
        "pub const ",
        "type ",
        "pub type ",
        "def ",
        "async def ",
        "class ",
        "function ",
        "export function ",
        "impl ",
    ];
    kw_prefixes.iter().any(|p| t.starts_with(p)) && is_word_boundary_match(t, symbol)
}

/// Locate the 1-based `(start_line, end_line)` enclosing `symbol`'s definition (including up to
/// 3 preceding doc/attribute lines, capped at `start + 120`).
pub(crate) fn find_symbol_line_range(lines: &[&str], symbol: &str) -> Option<(usize, usize)> {
    let sym = symbol.trim();
    if sym.is_empty() {
        return None;
    }
    let def_idx = lines.iter().position(|l| is_symbol_definition_line(l, sym))?;
    let mut start_idx = def_idx;
    for _ in 0..3 {
        if start_idx == 0 {
            break;
        }
        let prev = lines[start_idx - 1].trim_start();
        if prev.starts_with("///") || prev.starts_with("#[") || prev.starts_with("//") {
            start_idx -= 1;
        } else {
            break;
        }
    }
    let max_end_idx = (start_idx + 119).min(lines.len().saturating_sub(1));
    let def_trim = lines[def_idx].trim_start();
    if def_trim.starts_with("def ") || def_trim.starts_with("async def ") || def_trim.starts_with("class ") {
        let base_indent = lines[def_idx].len() - def_trim.len();
        let mut end_idx = def_idx;
        for (idx, line) in lines.iter().enumerate().take(max_end_idx + 1).skip(def_idx + 1) {
            let t = line.trim();
            if t.is_empty() {
                continue;
            }
            let indent = line.len() - line.trim_start().len();
            if indent <= base_indent {
                break;
            }
            end_idx = idx;
        }
        return Some((start_idx + 1, end_idx + 1));
    }

    let mut depth: i32 = 0;
    let mut saw_brace = false;
    let mut end_idx = def_idx;
    for (idx, line) in lines.iter().enumerate().take(max_end_idx + 1).skip(def_idx) {
        for ch in line.chars() {
            match ch {
                '{' => {
                    depth += 1;
                    saw_brace = true;
                }
                '}' => {
                    depth -= 1;
                }
                _ => {}
            }
        }
        end_idx = idx;
        if saw_brace && depth <= 0 {
            break;
        }
        if !saw_brace && line.trim_end().ends_with(';') {
            break;
        }
    }
    Some((start_idx + 1, end_idx + 1))
}

fn render_auto_fold(relpath: &str, lines: &[&str], hashlines: bool) -> String {
    let total_lines = lines.len();
    let head_end = AUTO_FOLD_HEAD_LINES.min(total_lines);
    let head_rendered = render_line_slice(lines, 1, head_end, hashlines);

    let mut symbol_entries = Vec::new();
    for (idx, line) in lines.iter().enumerate().skip(head_end) {
        let trimmed = line.trim();
        if !AUTO_FOLD_SYMBOL_PREFIXES
            .iter()
            .any(|prefix| trimmed.starts_with(prefix))
        {
            continue;
        }
        let line_no = idx + 1;
        let truncated: String = trimmed.chars().take(AUTO_FOLD_SYMBOL_MAX_CHARS).collect();
        if hashlines {
            symbol_entries.push(format!("L{line_no}:{} | {truncated}", line_hash(line)));
        } else {
            symbol_entries.push(format!("L{line_no}: {truncated}"));
        }
        if symbol_entries.len() >= AUTO_FOLD_MAX_SYMBOLS {
            break;
        }
    }

    let symbol_block = if symbol_entries.is_empty() {
        "(no structural symbol headers detected)".to_string()
    } else {
        symbol_entries.join("\n")
    };

    format!(
        "{head_rendered}\n\n[auto_fold_index: {relpath} has {total_lines} lines; showing fold 1..={head_end} + symbol index]\n{symbol_block}\n[use fs_read(path=\"{relpath}\", start_line=N, end_line=M) for a target window, or force_full=true for all {total_lines} lines]"
    )
}

fn merge_clamped_windows(
    spans: impl IntoIterator<Item = (usize, usize)>,
    total: usize,
    radius: usize,
) -> Vec<(usize, usize)> {
    let mut windows: Vec<(usize, usize)> = spans
        .into_iter()
        .map(|(a_start, a_end)| {
            let clamped_start = a_start.clamp(1, total);
            let clamped_end = a_end.clamp(1, total).max(clamped_start);
            let lo = clamped_start.saturating_sub(radius).max(1);
            let hi = clamped_end.saturating_add(radius).min(total);
            (lo, hi)
        })
        .collect();
    windows.sort_by_key(|w| w.0);

    let mut merged: Vec<(usize, usize)> = Vec::with_capacity(windows.len());
    for (lo, hi) in windows {
        match merged.last_mut() {
            Some((_, prev_hi)) if lo <= *prev_hi + 1 => {
                *prev_hi = (*prev_hi).max(hi);
            }
            _ => merged.push((lo, hi)),
        }
    }
    merged
}

fn render_merged_hashline_windows(
    lines: &[&str],
    merged: &[(usize, usize)],
    max_lines: Option<usize>,
) -> (String, Option<(usize, usize)>) {
    let mut remaining = max_lines.unwrap_or(usize::MAX);
    let mut sections = Vec::with_capacity(merged.len());
    let mut single_bounds = None;
    let mut truncated = false;

    for &(lo, hi) in merged {
        if remaining == 0 {
            truncated = true;
            break;
        }
        let win_len = hi - lo + 1;
        let take_len = win_len.min(remaining);
        let actual_hi = lo + take_len - 1;
        if take_len < win_len {
            truncated = true;
        }
        sections.push(render_line_slice(lines, lo, actual_hi, true));
        remaining -= take_len;
        single_bounds = if sections.len() == 1 && !truncated {
            Some((lo, actual_hi))
        } else {
            None
        };
    }

    let single_window = if merged.len() == 1 && !truncated {
        single_bounds
    } else {
        None
    };
    (sections.join("\n...\n"), single_window)
}

fn post_edit_spans(edits: &[HashlineEdit]) -> Vec<(usize, usize)> {
    let mut keyed: Vec<(usize, usize, bool, usize)> = edits
        .iter()
        .enumerate()
        .map(|(idx, edit)| match edit {
            HashlineEdit::ReplaceRange {
                start_line,
                end_line,
                ..
            }
            | HashlineEdit::DeleteRange {
                start_line,
                end_line,
                ..
            } => (*start_line, *end_line, false, idx),
            HashlineEdit::InsertAfter { line, .. } => (*line, *line, true, idx),
        })
        .collect();
    keyed.sort_by_key(|&(s, e, ins, _)| (s, e, ins));

    let mut delta: isize = 0;
    let mut out = Vec::with_capacity(keyed.len());
    for (_, _, _, idx) in keyed {
        match &edits[idx] {
            HashlineEdit::ReplaceRange {
                start_line,
                end_line,
                replacement,
                ..
            } => {
                let new_start = (*start_line as isize + delta).max(1) as usize;
                let old_len = end_line.saturating_sub(*start_line) + 1;
                let new_len = replacement.len();
                let new_end = if new_len == 0 {
                    new_start
                } else {
                    new_start + new_len - 1
                };
                delta += new_len as isize - old_len as isize;
                out.push((new_start, new_end));
            }
            HashlineEdit::DeleteRange {
                start_line,
                end_line,
                ..
            } => {
                let new_start = (*start_line as isize + delta).max(1) as usize;
                let old_len = end_line.saturating_sub(*start_line) + 1;
                delta -= old_len as isize;
                out.push((new_start, new_start));
            }
            HashlineEdit::InsertAfter {
                line,
                lines: new_lines,
                ..
            } => {
                let new_start = (*line as isize + delta).max(1) as usize;
                let new_end = new_start + new_lines.len();
                delta += new_lines.len() as isize;
                out.push((new_start, new_end));
            }
        }
    }
    out
}

fn format_post_edit_hashlines(
    updated_content: &str,
    edits: &[HashlineEdit],
) -> (String, Option<(usize, usize)>) {
    let lines: Vec<&str> = updated_content.lines().collect();
    if lines.is_empty() {
        return (String::new(), None);
    }
    let spans = post_edit_spans(edits);
    let merged = merge_clamped_windows(spans, lines.len(), POST_EDIT_CONTEXT_RADIUS);
    render_merged_hashline_windows(&lines, &merged, Some(POST_EDIT_MAX_WINDOW_LINES))
}

fn format_surrounding_hashlines(content: &str, edits: &[HashlineEdit]) -> String {
    let lines: Vec<&str> = content.lines().collect();
    if lines.is_empty() {
        return "(file is empty: 0 lines)".to_string();
    }
    let spans = edits.iter().map(|edit| match edit {
        HashlineEdit::ReplaceRange {
            start_line,
            end_line,
            ..
        }
        | HashlineEdit::DeleteRange {
            start_line,
            end_line,
            ..
        } => (*start_line, *end_line),
        HashlineEdit::InsertAfter { line, .. } => (*line, *line),
    });
    let merged = merge_clamped_windows(spans, lines.len(), HASHLINE_CONTEXT_RADIUS);
    render_merged_hashline_windows(&lines, &merged, None).0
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
                // Unexpected header / next diff section terminated the hunk early.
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

    let unquoted = if no_timestamp.starts_with('"') && no_timestamp.ends_with('"') && no_timestamp.len() >= 2 {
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

async fn validate_patch_relpath(
    effector: &dyn Effector,
    raw_rel: &str,
    effective_cwd: &Path,
    norm_workspace: &Path,
) -> std::result::Result<(), String> {
    if raw_rel.is_empty() || raw_rel.contains('\0') {
        return Err(format!("invalid patch path '{raw_rel}'"));
    }
    if is_sensitive_path_str(raw_rel) {
        return Err(format!("blocked credential path in patch: '{raw_rel}'"));
    }

    let p = Path::new(raw_rel);
    if p.is_absolute() {
        return Err(format!(
            "patch path '{raw_rel}' must be relative, not absolute"
        ));
    }
    for comp in p.components() {
        if matches!(comp, Component::ParentDir | Component::RootDir | Component::Prefix(_)) {
            return Err(format!(
                "patch path '{raw_rel}' contains disallowed traversal component"
            ));
        }
    }

    let joined = normalize_lexical(&effective_cwd.join(p));
    if !joined.starts_with(norm_workspace) {
        return Err(format!(
            "patch path '{raw_rel}' escapes workspace root '{}'",
            norm_workspace.display()
        ));
    }
    let joined_str = joined.to_string_lossy();
    if is_sensitive_path_str(&joined_str) {
        return Err(format!("blocked credential path in patch: '{raw_rel}'"));
    }

    if let Some(canon) = canonicalize_nearest_existing(effector, &joined).await {
        let canon_str = canon.to_string_lossy();
        if is_sensitive_path_str(&canon_str) {
            return Err(format!("blocked credential path in patch: '{raw_rel}'"));
        }
    }

    Ok(())
}

async fn run_git_apply(
    effector: &dyn Effector,
    cwd: &Path,
    args: &[&str],
    patch_bytes: &[u8],
) -> std::result::Result<(), RawToolOutput> {
    let mut argv = vec!["git".to_string()];
    argv.extend(args.iter().map(|a| (*a).to_string()));
    // `git apply` writes inside the workspace only: behind a guard it asks for the confined
    // profile (the guard allows that without a question); otherwise it runs as before.
    let (profile, opts) = crate::effector::internal_command_profile(effector, cwd);
    let mut spec = ExecSpec::new(argv, cwd.to_string_lossy().into_owned(), profile);
    spec.sandbox_opts = opts;
    spec.stdin = Some(patch_bytes.to_vec());
    spec.timeout = Duration::from_secs(600);

    let out = effector.exec(spec).await.map_err(|err| {
        RawToolOutput::err(format!("failed to spawn 'git {}': {err}", args.join(" ")))
    })?;

    if out.exit_code == Some(0) {
        Ok(())
    } else {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
        let code = out.exit_code;
        let payload = json!({
            "error": "git_apply_failed",
            "command": format!("git {}", args.join(" ")),
            "exit_code": code,
            "stderr": stderr,
            "stdout": stdout,
        });
        let msg = serde_json::to_string_pretty(&payload)
            .unwrap_or_else(|_| format!("git {} failed: {stderr}", args.join(" ")));
        Err(RawToolOutput::err(msg).with_exit_code(code))
    }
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
    use tokio::process::Command;
    use agd_core::elision::ElisionConfig;
    use agd_core::policy::{PolicyConfig, Principal};
    use agd_core::redact::SecretRedactor;
    use agd_core::schema::ToolCall;

    use crate::engine::{ApprovalDecision, FnApprovalHandler, ToolDispatcher};

    fn continuum_ctx() -> ToolExecutionContext {
        ToolExecutionContext {
            principal: Principal::Continuum,
            taint: TaintLevel::TrustedUser,
            sandbox: None,
            tool_call_id: "tc-1".to_string(),
            approval: None,
        }
    }

    fn host_full_caps() -> SandboxCapabilities {
        SandboxCapabilities {
            bwrap_path: None,
            bwrap_available: false,
            bwrap_error: Some("test container without user namespaces".to_string()),
            landlock_lsm_enabled: false,
            landlock_abi: None,
        }
    }

    async fn run_git(dir: &Path, args: &[&str]) {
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

    fn parse_hashline(line: &str) -> (usize, String, String) {
        let (prefix, body) = line.split_once(" | ").expect("hashline separator");
        let (lno_str, hash) = prefix.split_once(':').expect("line:hash separator");
        (
            lno_str.parse::<usize>().expect("valid line number"),
            hash.to_string(),
            body.to_string(),
        )
    }

    #[tokio::test]
    async fn fs_read_sliced_and_fs_edit_hashline_roundtrip_plus_stale_and_drift_detection() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path();
        let file_path = ws.join("src/lib.rs");
        std::fs::create_dir_all(file_path.parent().unwrap()).unwrap();
        std::fs::write(
            &file_path,
            "line_one\nline_two\nline_three\nline_four\nline_five\n",
        )
        .unwrap();

        let backend = SharedBackend::new(InMemoryBackend::new());
        let suite = Arc::new(
            BuiltInToolSuite::new(ws, backend.clone()).with_sandbox_capabilities(host_full_caps()),
        );
        let ctx = continuum_ctx();

        // 1. Full read records ObservedFile in Project shard + baseline in TurnDiffTracker.
        let full_out = suite
            .execute(TOOL_FS_READ, json!({ "path": "src/lib.rs" }), &ctx)
            .await
            .unwrap();
        assert!(!full_out.is_error);
        assert_eq!(full_out.taint, TaintLevel::LocalRepo);
        assert!(full_out.content.starts_with("1:"));
        assert!(full_out.content.contains("5:"));

        let proj_shard = ShardId::Project(suite.project_id().await);
        let obs_fact = backend
            .get(&proj_shard, &keys::observed("src/lib.rs"), &Prop::Json)
            .unwrap()
            .expect("ObservedFile fact recorded");
        let observed: ObservedFile = serde_json::from_slice(&obs_fact.value).unwrap();
        assert_eq!(observed.relpath, "src/lib.rs");
        assert_eq!(observed.slice, None);

        // 2. Sliced read produces exact 1-based line numbers + hashes matching full file!
        let slice_out = suite
            .execute(
                TOOL_FS_READ,
                json!({ "path": "src/lib.rs", "start_line": 3, "end_line": 4 }),
                &ctx,
            )
            .await
            .unwrap();
        assert!(!slice_out.is_error);
        let slice_lines: Vec<&str> = slice_out.content.lines().collect();
        assert_eq!(slice_lines.len(), 2);
        let (l3_no, l3_hash, l3_text) = parse_hashline(slice_lines[0]);
        let (l4_no, l4_hash, l4_text) = parse_hashline(slice_lines[1]);
        assert_eq!((l3_no, l3_text.as_str()), (3, "line_three"));
        assert_eq!((l4_no, l4_text.as_str()), (4, "line_four"));
        assert_eq!(l3_hash, line_hash("line_three"));
        assert_eq!(l4_hash, line_hash("line_four"));

        // 3. Edit using the sliced line numbers and hashes succeeds atomically!
        let edit_out = suite
            .execute(
                TOOL_FS_EDIT_HASHLINE,
                json!({
                    "path": "src/lib.rs",
                    "edits": [{
                        "start_line": l3_no,
                        "start_hash": l3_hash,
                        "end_line": l4_no,
                        "end_hash": l4_hash,
                        "replacement": "replaced_3\nreplaced_4"
                    }]
                }),
                &ctx,
            )
            .await
            .unwrap();
        assert!(!edit_out.is_error, "unexpected error: {}", edit_out.content);
        assert!(!edit_out.notices.is_empty());
        let after_edit = std::fs::read_to_string(&file_path).unwrap();
        assert_eq!(
            after_edit,
            "line_one\nline_two\nreplaced_3\nreplaced_4\nline_five\n"
        );
        assert_eq!(
            suite.diff_tracker().lock().unwrap().max_edit_count(),
            Some(("src/lib.rs".to_string(), 1))
        );

        // 4. Stale-hash rejection returns fresh surrounding hashlines for 1-turn self-correction.
        let stale_out = suite
            .execute(
                TOOL_FS_EDIT_HASHLINE,
                json!({
                    "path": "src/lib.rs",
                    "edits": [{
                        "start_line": 3,
                        "start_hash": "0000",
                        "replacement": "nope"
                    }]
                }),
                &ctx,
            )
            .await
            .unwrap();
        assert!(stale_out.is_error);
        let stale_json: Value = serde_json::from_str(&stale_out.content).unwrap();
        assert_eq!(stale_json["error"], "hashline_patch_failed");
        let fresh = stale_json["fresh_hashlines"].as_str().unwrap();
        let expected_fresh_l3 = format!("3:{} | replaced_3", line_hash("replaced_3"));
        assert!(fresh.contains(&expected_fresh_l3), "fresh={fresh}");

        // 5. External drift detection blocks both fs_edit_hashline and fs_write until re-read!
        std::fs::write(
            &file_path,
            "external_change\nline_two\nreplaced_3\nreplaced_4\nline_five\n",
        )
        .unwrap();

        let drift_edit = suite
            .execute(
                TOOL_FS_EDIT_HASHLINE,
                json!({
                    "path": "src/lib.rs",
                    "edits": [{
                        "start_line": 3,
                        "start_hash": line_hash("replaced_3"),
                        "replacement": "should_block"
                    }]
                }),
                &ctx,
            )
            .await
            .unwrap();
        assert!(drift_edit.is_error);
        assert!(drift_edit.content.contains("external_drift_detected"));

        let drift_write = suite
            .execute(
                TOOL_FS_WRITE,
                json!({ "path": "src/lib.rs", "content": "overwrite_blocked\n" }),
                &ctx,
            )
            .await
            .unwrap();
        assert!(drift_write.is_error);
        assert!(drift_write.content.contains("external_drift_detected"));

        // Re-reading clears the drift requirement and allows subsequent writes.
        let reread = suite
            .execute(TOOL_FS_READ, json!({ "path": "src/lib.rs" }), &ctx)
            .await
            .unwrap();
        assert!(!reread.is_error);

        let write_ok = suite
            .execute(
                TOOL_FS_WRITE,
                json!({ "path": "src/lib.rs", "content": "clean_overwrite\n" }),
                &ctx,
            )
            .await
            .unwrap();
        assert!(!write_ok.is_error, "unexpected error: {}", write_ok.content);
        assert!(!write_ok.notices.is_empty());
        assert_eq!(
            std::fs::read_to_string(&file_path).unwrap(),
            "clean_overwrite\n"
        );
    }

    #[tokio::test]
    async fn blocks_credential_paths_on_fs_read_and_fs_write() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path();
        std::fs::write(ws.join(".env"), "API_KEY=secret-123\n").unwrap();

        let backend = SharedBackend::new(InMemoryBackend::new());
        let suite = Arc::new(
            BuiltInToolSuite::new(ws, backend).with_sandbox_capabilities(host_full_caps()),
        );
        let ctx = continuum_ctx();

        for path in ["~/.ssh/id_rsa", ".env", ".aws/credentials", "sub/.env.local"] {
            let read_res = suite
                .execute(TOOL_FS_READ, json!({ "path": path }), &ctx)
                .await
                .unwrap();
            assert!(read_res.is_error, "fs_read should block {path}");
            assert!(read_res.content.contains("credential path"));

            let write_res = suite
                .execute(
                    TOOL_FS_WRITE,
                    json!({ "path": path, "content": "pwned" }),
                    &ctx,
                )
                .await
                .unwrap();
            assert!(write_res.is_error, "fs_write should block {path}");
            assert!(write_res.content.contains("credential path"));
        }
    }

    #[tokio::test]
    async fn apply_patch_applies_valid_diff_and_rejects_malformed_or_conflicting_patches() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path();
        run_git(repo, &["init"]).await;
        run_git(repo, &["config", "user.email", "test@agd.local"]).await;
        run_git(repo, &["config", "user.name", "agd test"]).await;
        std::fs::write(repo.join("alpha.txt"), "one\ntwo\nthree\n").unwrap();
        run_git(repo, &["add", "alpha.txt"]).await;
        run_git(repo, &["commit", "-m", "init"]).await;

        let backend = SharedBackend::new(InMemoryBackend::new());
        let suite = Arc::new(
            BuiltInToolSuite::new(repo, backend).with_sandbox_capabilities(host_full_caps()),
        );
        let ctx = continuum_ctx();

        let valid_patch = "\
--- a/alpha.txt
+++ b/alpha.txt
@@ -1,3 +1,4 @@
 one
-two
+two_updated
+two_extra
 three
";
        let ok_res = suite
            .execute(TOOL_APPLY_PATCH, json!({ "patch": valid_patch }), &ctx)
            .await
            .unwrap();
        assert!(!ok_res.is_error, "patch failed: {}", ok_res.content);
        assert_eq!(ok_res.changed_files, ["alpha.txt"]);
        assert!(!ok_res.notices.is_empty());
        assert_eq!(
            std::fs::read_to_string(repo.join("alpha.txt")).unwrap(),
            "one\ntwo_updated\ntwo_extra\nthree\n"
        );
        assert_eq!(
            suite.diff_tracker().lock().unwrap().max_edit_count(),
            Some(("alpha.txt".to_string(), 1))
        );

        // Conflicting / stale patch is rejected cleanly without mutating alpha.txt.
        let conflict_patch = "\
--- a/alpha.txt
+++ b/alpha.txt
@@ -1,3 +1,3 @@
 one
-wrong_line
+bad
 three
";
        let conflict_res = suite
            .execute(TOOL_APPLY_PATCH, json!({ "patch": conflict_patch }), &ctx)
            .await
            .unwrap();
        assert!(conflict_res.is_error);
        assert!(conflict_res.changed_files.is_empty());
        assert!(conflict_res.content.contains("git_apply_failed"));
        assert_eq!(
            std::fs::read_to_string(repo.join("alpha.txt")).unwrap(),
            "one\ntwo_updated\ntwo_extra\nthree\n"
        );

        // Traversal and credential-path patches are rejected before spawning git.
        let traversal_patch = "\
--- a/../escape.txt
+++ b/../escape.txt
@@ -1 +1 @@
-a
+b
";
        let trav_res = suite
            .execute(TOOL_APPLY_PATCH, json!({ "patch": traversal_patch }), &ctx)
            .await
            .unwrap();
        assert!(trav_res.is_error);
        assert!(trav_res.content.contains("traversal"));

        // Malformed patch with no headers is rejected cleanly.
        let malformed_res = suite
            .execute(TOOL_APPLY_PATCH, json!({ "patch": "not a diff\n" }), &ctx)
            .await
            .unwrap();
        assert!(malformed_res.is_error);
    }

    #[tokio::test]
    async fn search_code_finds_matches_across_nested_files() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path();
        std::fs::create_dir_all(ws.join("src/nested")).unwrap();
        std::fs::write(ws.join("src/main.rs"), "fn main() {\n    needle_alpha();\n}\n").unwrap();
        std::fs::write(
            ws.join("src/nested/mod.rs"),
            "pub fn needle_alpha() -> u32 {\n    42\n}\n",
        )
        .unwrap();

        let backend = SharedBackend::new(InMemoryBackend::new());
        let suite = Arc::new(
            BuiltInToolSuite::new(ws, backend).with_sandbox_capabilities(host_full_caps()),
        );
        let ctx = continuum_ctx();

        let res = suite
            .execute(
                TOOL_SEARCH_CODE,
                json!({ "pattern": "needle_alpha" }),
                &ctx,
            )
            .await
            .unwrap();
        assert!(!res.is_error, "search failed: {}", res.content);
        assert_eq!(res.taint, TaintLevel::LocalRepo);
        assert!(res.content.contains("src/main.rs:2: "));
        assert!(res.content.contains("src/nested/mod.rs:1: "));

        let trunc_res = suite
            .execute(
                TOOL_SEARCH_CODE,
                json!({ "pattern": "needle_alpha", "max_matches": 1 }),
                &ctx,
            )
            .await
            .unwrap();
        assert!(!trunc_res.is_error);
        assert!(trunc_res.content.contains("truncated"));
    }

    #[tokio::test]
    async fn bash_executes_host_full_and_persists_planned_to_observed_and_indeterminate_receipts() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path();
        let raw_backend = Arc::new(Mutex::new(InMemoryBackend::new()));
        let backend = SharedBackend::from_arc(Arc::clone(&raw_backend));

        let suite = Arc::new(
            BuiltInToolSuite::new(ws, backend.clone())
                .with_sandbox_capabilities(host_full_caps())
                .with_default_sandbox(SandboxProfile::HostFull),
        );

        let ctx1 = ToolExecutionContext {
            principal: Principal::Continuum,
            taint: TaintLevel::TrustedUser,
            sandbox: Some(SandboxProfile::HostFull),
            tool_call_id: "tc-bash-ok".to_string(),
            approval: None,
        };
        let ok_res = suite
            .execute(
                TOOL_BASH,
                json!({ "command": "printf 'hello-agd'; printf 'warn-msg' >&2" }),
                &ctx1,
            )
            .await
            .unwrap();
        assert!(!ok_res.is_error, "bash failed: {}", ok_res.content);
        assert_eq!(ok_res.exit_code, Some(0));
        assert!(ok_res.content.contains("hello-agd"));
        assert!(ok_res.content.contains("warn-msg"));

        let ctx2 = ToolExecutionContext {
            principal: Principal::Continuum,
            taint: TaintLevel::TrustedUser,
            sandbox: Some(SandboxProfile::HostFull),
            tool_call_id: "tc-bash-timeout".to_string(),
            approval: None,
        };
        let timeout_res = suite
            .execute(
                TOOL_BASH,
                json!({ "command": "sleep 10", "timeout_ms": 150 }),
                &ctx2,
            )
            .await
            .unwrap();
        assert!(timeout_res.is_error);
        assert!(timeout_res.content.contains("timed_out: true"));

        let b = raw_backend.lock().unwrap();
        let history = b.history(&ShardId::Continuum);

        let r1_statuses: Vec<ReceiptStatus> = history
            .iter()
            .filter(|f| f.key == keys::receipt(1))
            .map(|f| serde_json::from_slice::<ActionReceipt>(&f.value).unwrap().status)
            .collect();
        assert!(r1_statuses.len() >= 2);
        assert!(matches!(r1_statuses[0], ReceiptStatus::Planned { .. }));
        assert_eq!(
            r1_statuses.last().unwrap(),
            &ReceiptStatus::Observed { exit_code: Some(0) }
        );

        let r2_statuses: Vec<ReceiptStatus> = history
            .iter()
            .filter(|f| f.key == keys::receipt(2))
            .map(|f| serde_json::from_slice::<ActionReceipt>(&f.value).unwrap().status)
            .collect();
        assert!(r2_statuses.len() >= 2);
        assert!(matches!(r2_statuses[0], ReceiptStatus::Planned { .. }));
        assert!(matches!(
            r2_statuses.last().unwrap(),
            ReceiptStatus::Indeterminate { reason } if reason.contains("timed out")
        ));
    }

    #[tokio::test]
    async fn registers_into_tool_registry_and_dispatches_via_tool_dispatcher_with_policy_redaction_elision() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path();
        std::fs::create_dir_all(ws.join("src")).unwrap();

        let mut bulky_lines = vec![
            "fn secret_holder() {".to_string(),
            "  let tok = \"sk-ant-api03-abcdef1234567890XYZ\";".to_string(),
            "  let custom = \"super_secret_daemon_token_98765\";".to_string(),
        ];
        for idx in 0..40 {
            bulky_lines.push(format!("  let pad_{idx} = \"normal workspace padding line\";"));
        }
        bulky_lines.push("error: trailing diagnostic line".to_string());
        std::fs::write(ws.join("src/secret.rs"), bulky_lines.join("\n")).unwrap();

        let mut backend = SharedBackend::new(InMemoryBackend::new());
        let suite = BuiltInToolSuite::new(ws, backend.clone())
            .with_sandbox_capabilities(host_full_caps())
            .with_default_sandbox(SandboxProfile::HostFull);

        let mut registry = ToolRegistry::new();
        suite.register_into(&mut registry);

        let frozen_names: Vec<String> = registry
            .frozen_tools()
            .into_iter()
            .map(|t| t.name)
            .collect();
        for name in [
            TOOL_FS_READ,
            TOOL_FS_WRITE,
            TOOL_FS_EDIT_HASHLINE,
            TOOL_APPLY_PATCH,
            TOOL_SEARCH_CODE,
            TOOL_BASH,
        ] {
            assert!(frozen_names.contains(&name.to_string()), "missing {name}");
        }

        let policy = PolicyConfig::from_toml(
            r#"
            [[rules]]
            principal = "*"
            tool = "*"
            target = "*"
            categories = ["credential_path"]
            verdict = "deny"
            reason = "credential paths denied"

            [[rules]]
            principal = "*"
            tool = "*"
            target = "*"
            categories = ["host_shell"]
            verdict = "ask"
            lane = "now"
            reason = "shell approval required"

            [[rules]]
            principal = "*"
            tool = "*"
            target = "*"
            categories = ["worktree_edit"]
            verdict = "allow"

            [[rules]]
            principal = "*"
            tool = "*"
            target = "*"
            categories = ["read"]
            verdict = "allow"
            "#,
        )
        .unwrap();

        let redactor = SecretRedactor::new(&["super_secret_daemon_token_98765".to_string()]);
        let elision = ElisionConfig {
            max_bytes: 340,
            head_lines: 4,
            tail_lines: 4,
            max_diagnostic_lines: 5,
            off: false,
            full_bytes: 0,
            strip_build_noise: false,
        };
        let dispatcher = ToolDispatcher::new(registry, policy, redactor, elision)
            .with_approval_handler(Arc::new(FnApprovalHandler(
                |req: &agd_core::policy::PolicyRequest, _: &agd_core::policy::PolicyVerdict| {
                    if req.tool == TOOL_BASH && req.target.starts_with("printf") {
                        ApprovalDecision::Approve
                    } else {
                        ApprovalDecision::Reject {
                            note: Some("unapproved shell command".to_string()),
                        }
                    }
                },
            )));

        let mut receipt_seq = 100_u64;
        let mut tool_log_seq = 1_u64;

        // 1. fs_read runs -> redacted before History & elided for Present.
        let read_outcome = dispatcher
            .dispatch_call(
                &mut backend,
                &ShardId::Continuum,
                &Principal::Continuum,
                None,
                TaintLevel::TrustedUser,
                1_000,
                &mut receipt_seq,
                &mut tool_log_seq,
                &ToolCall {
                    id: "c-read".into(),
                    name: TOOL_FS_READ.into(),
                    arguments: json!({ "path": "src/secret.rs" }),
                    malformed: None,
                    repaired: false,
                },
            )
            .await
            .unwrap();
        assert!(!read_outcome.result.is_error);
        assert_eq!(read_outcome.result.taint, TaintLevel::LocalRepo);
        assert!(read_outcome.result.content.len() <= 340);
        assert!(!read_outcome.result.content.contains("sk-ant-api03-"));
        assert!(!read_outcome.result.content.contains("super_secret_daemon_token_98765"));

        // 2. Credential path blocked at PolicyConfig layer before executor runs.
        let cred_outcome = dispatcher
            .dispatch_call(
                &mut backend,
                &ShardId::Continuum,
                &Principal::Continuum,
                None,
                TaintLevel::TrustedUser,
                1_001,
                &mut receipt_seq,
                &mut tool_log_seq,
                &ToolCall {
                    id: "c-cred".into(),
                    name: TOOL_FS_READ.into(),
                    arguments: json!({ "path": "~/.ssh/id_rsa" }),
                    malformed: None,
                    repaired: false,
                },
            )
            .await
            .unwrap();
        assert!(cred_outcome.result.is_error);
        assert!(cred_outcome.result.content.contains("policy_denied"));

        // 3. fs_write dispatches cleanly and emits post-tool notice.
        let write_outcome = dispatcher
            .dispatch_call(
                &mut backend,
                &ShardId::Continuum,
                &Principal::Continuum,
                None,
                TaintLevel::TrustedUser,
                1_002,
                &mut receipt_seq,
                &mut tool_log_seq,
                &ToolCall {
                    id: "c-write".into(),
                    name: TOOL_FS_WRITE.into(),
                    arguments: json!({ "path": "notes/out.txt", "content": "hello\nworld\n" }),
                    malformed: None,
                    repaired: false,
                },
            )
            .await
            .unwrap();
        assert!(!write_outcome.result.is_error);
        assert_eq!(write_outcome.notices.len(), 1);
        assert_eq!(
            std::fs::read_to_string(ws.join("notes/out.txt")).unwrap(),
            "hello\nworld\n"
        );

        // 4. Approved bash runs cleanly; unapproved bash gets inline approval rejection.
        let bash_ok = dispatcher
            .dispatch_call(
                &mut backend,
                &ShardId::Continuum,
                &Principal::Continuum,
                None,
                TaintLevel::TrustedUser,
                1_003,
                &mut receipt_seq,
                &mut tool_log_seq,
                &ToolCall {
                    id: "c-bash-ok".into(),
                    name: TOOL_BASH.into(),
                    arguments: json!({ "command": "printf 'dispatched-ok'" }),
                    malformed: None,
                    repaired: false,
                },
            )
            .await
            .unwrap();
        assert!(!bash_ok.result.is_error);
        assert!(bash_ok.result.content.contains("dispatched-ok"));

        let bash_rej = dispatcher
            .dispatch_call(
                &mut backend,
                &ShardId::Continuum,
                &Principal::Continuum,
                None,
                TaintLevel::TrustedUser,
                1_004,
                &mut receipt_seq,
                &mut tool_log_seq,
                &ToolCall {
                    id: "c-bash-rej".into(),
                    name: TOOL_BASH.into(),
                    arguments: json!({ "command": "rm -rf /tmp/nope" }),
                    malformed: None,
                    repaired: false,
                },
            )
            .await
            .unwrap();
        assert!(bash_rej.result.is_error);
        assert!(bash_rej.result.content.contains("approval_rejected"));
        assert!(bash_rej.result.content.contains("unapproved shell command"));

        // 5. Verify policy classifiers directly.
        let path_clf = PathToolClassifier::new(ws, ActionCategory::Read, vec!["path"], false);
        assert_eq!(
            path_clf.classify(TOOL_FS_READ, &json!({ "path": "src/secret.rs" })),
            (
                ActionCategory::Read,
                ws.join("src/secret.rs").to_string_lossy().into_owned()
            )
        );
        assert_eq!(
            path_clf.classify(TOOL_FS_READ, &json!({ "path": ".env" })),
            (ActionCategory::CredentialPath, ".env".to_string())
        );

        let patch_clf = PatchToolClassifier::new(ws);
        let (patch_cat, patch_target) = patch_clf.classify(
            TOOL_APPLY_PATCH,
            &json!({ "patch": "--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -1 +1 @@\n-a\n+b\n" }),
        );
        assert_eq!(patch_cat, ActionCategory::WorktreeEdit);
        assert_eq!(
            patch_target,
            ws.join("src/lib.rs").to_string_lossy().into_owned()
        );

        let bash_clf = BashToolClassifier;
        assert_eq!(
            bash_clf.classify(TOOL_BASH, &json!({ "command": "echo ok" })),
            (ActionCategory::HostShell, "echo ok".to_string())
        );
    }

    /// The model sees a stub or a folded view; the baseline of `/agatho` is told the size of the
    /// whole file an ordinary harness would have received.
    #[tokio::test]
    async fn fs_read_reports_the_full_file_as_the_baseline_size_for_residual_and_folded_answers() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path();
        let small = "one\ntwo\nthree\nfour\nfive\nsix\n";
        std::fs::write(ws.join("small.rs"), small).unwrap();
        let big: String = (1..=210).map(|i| format!("pub fn f{i}() {{}}\n")).collect();
        std::fs::write(ws.join("big.rs"), &big).unwrap();
        let backend = SharedBackend::new(InMemoryBackend::new());
        let suite = Arc::new(BuiltInToolSuite::new(ws, backend).with_sandbox_capabilities(host_full_caps()));
        let ctx = continuum_ctx();
        let chars_of = |t: &str| (t.chars().count(), crate::telemetry::events::fnv1a64(t.as_bytes()));
        let read = |args: serde_json::Value| {
            let (suite, ctx) = (Arc::clone(&suite), ctx.clone());
            async move { suite.execute(TOOL_FS_READ, args, &ctx).await.unwrap() }
        };

        // A first, complete read: what the model sees is what the baseline sees.
        let first = read(json!({ "path": "small.rs", "hashlines": false })).await;
        assert!(first.baseline_full.is_none());
        // The second read is a stub for the model; the baseline counts the file again, with the
        // very text of the first read (same hash).
        let stub = read(json!({ "path": "small.rs", "hashlines": false })).await;
        assert!(stub.content.starts_with("[unchanged_residual]"));
        let (chars, hash) = stub.baseline_full.expect("residual reads carry the full size");
        assert_eq!((chars, hash), chars_of(&first.content));
        assert_eq!(chars, first.content.chars().count());
        assert_ne!(chars, stub.content.chars().count(), "the stub is not the file");

        // A large file read without a range is folded for the model; the baseline gets it whole.
        let folded = read(json!({ "path": "big.rs", "hashlines": false })).await;
        assert!(folded.content.contains("[auto_fold_index: big.rs has 210 lines"));
        let (chars, _) = folded.baseline_full.expect("folded reads carry the full size");
        assert_eq!(chars, big.trim_end_matches('\n').chars().count());
        assert!(chars > folded.content.chars().count(), "the fold is smaller than the file");
        let forced = read(json!({ "path": "big.rs", "hashlines": false, "force_full": true })).await;
        assert!(forced.baseline_full.is_none(), "a forced full read is the same for both");
        assert_eq!(chars_of(&forced.content).0, chars);
        // A sliced read is the same for both.
        let slice = read(json!({ "path": "big.rs", "start_line": 3, "end_line": 9 })).await;
        assert!(slice.baseline_full.is_none());
    }

    fn lined_file(lines: usize, width: usize) -> String {
        (1..=lines).map(|i| format!("{i:04} {}\n", "y".repeat(width - 6))).collect()
    }

    fn requested_dispatcher(elision: ElisionConfig) -> ToolDispatcher {
        ToolDispatcher::new(
            crate::engine::ToolRegistry::new(),
            PolicyConfig::default_personal(),
            SecretRedactor::new(&[]),
            elision,
        )
    }

    async fn read_for_model(suite_cfg: ElisionConfig, body: &str, args: serde_json::Value) -> (RawToolOutput, String) {
        let (_tmp, suite) = residual_suite(&[("f.txt", body)]);
        let suite = suite.with_elision(suite_cfg.clone());
        let raw = suite.execute(TOOL_FS_READ, args, &continuum_ctx()).await.unwrap();
        let sent = requested_dispatcher(suite_cfg).elide_for_model(TOOL_FS_READ, &raw, &raw.content).0.content;
        (raw, sent)
    }

    #[tokio::test]
    async fn force_full_and_ranged_reads_arrive_whole_at_a_small_budget() {
        let small = ElisionConfig::budget(8_000, 30_000);
        let big = lined_file(150, 100); // 15 KB
        let (raw, sent) = read_for_model(small.clone(), &big, json!({ "path": "f.txt", "hashlines": false, "force_full": true })).await;
        assert!(raw.explicit_request && raw.content.len() > 14_000);
        assert_eq!(sent, raw.content);
        let mid = lined_file(120, 100); // 12 KB
        let (raw, sent) = read_for_model(small, &mid, json!({ "path": "f.txt", "hashlines": false, "start_line": 1, "end_line": 120 })).await;
        assert!(raw.explicit_request && raw.content.len() > 11_000);
        assert_eq!(sent, raw.content);
    }

    #[tokio::test]
    async fn an_unranged_read_is_not_an_explicit_request() {
        let (raw, _) = read_for_model(ElisionConfig::default(), &lined_file(20, 40), json!({ "path": "f.txt" })).await;
        assert!(!raw.explicit_request);
    }

    #[tokio::test]
    async fn a_read_above_the_hard_cap_is_cut_and_says_how_to_read_the_rest() {
        let huge = lined_file(400, 100); // 40 KB
        let (_, sent) = read_for_model(
            ElisionConfig::budget(8_000, 30_000),
            &huge,
            json!({ "path": "f.txt", "hashlines": false, "force_full": true }),
        )
        .await;
        assert!(sent.len() <= 30_000, "{}", sent.len());
        assert!(sent.contains("fs_read start_line/end_line") && sent.contains("lines per call"), "{sent}");
    }

    #[tokio::test]
    async fn a_file_that_fits_the_elision_size_is_not_folded_and_a_larger_one_is() {
        let body = lined_file(300, 34); // 10 KB, 300 lines
        let args = json!({ "path": "f.txt", "hashlines": false });
        let roomy = ElisionConfig { max_bytes: 16_000, full_bytes: 16_000, ..ElisionConfig::default() };
        let (raw, _) = read_for_model(roomy, &body, args.clone()).await;
        assert!(!raw.content.contains("[auto_fold_index") && raw.baseline_full.is_none());
        assert_eq!(raw.content.lines().count(), 300);
        let (raw, _) = read_for_model(ElisionConfig::budget(8_000, 30_000), &body, args.clone()).await;
        assert!(raw.content.contains("[auto_fold_index"), "8 KiB does not hold 10 KB");
        // The legacy config (full_bytes 0) folds as before.
        let (raw, _) = read_for_model(ElisionConfig::default(), &body, args).await;
        assert!(raw.content.contains("[auto_fold_index"));
    }

    fn residual_suite(files: &[(&str, &str)]) -> (tempfile::TempDir, BuiltInToolSuite<InMemoryBackend>) {
        let tmp = tempfile::tempdir().unwrap();
        for (name, body) in files {
            std::fs::write(tmp.path().join(name), body).unwrap();
        }
        let suite = BuiltInToolSuite::new(tmp.path(), SharedBackend::new(InMemoryBackend::new()))
            .with_sandbox_capabilities(host_full_caps());
        (tmp, suite)
    }

    async fn read_of(
        suite: &BuiltInToolSuite<InMemoryBackend>,
        ctx: &ToolExecutionContext,
        path: &str,
    ) -> String {
        suite
            .execute(TOOL_FS_READ, json!({ "path": path }), ctx)
            .await
            .unwrap()
            .content
    }

    fn subagent_ctx() -> ToolExecutionContext {
        ToolExecutionContext {
            principal: Principal::Subagent("explore".to_string()),
            ..continuum_ctx()
        }
    }

    /// The engine's tracker is another object than the suite's and only shares the epoch signal
    /// with it: a rebase, an overflow recovery or a wake rebuild moves that signal, and an
    /// "unchanged since you last read it" stub is then no longer true.
    #[tokio::test]
    async fn a_residual_stub_is_not_given_after_the_context_epoch_moved() {
        let (_tmp, suite) = residual_suite(&[("a.txt", "one\ntwo\nthree\n")]);
        let mut engine_side = TurnDiffTracker::new();
        engine_side.share_epoch_signal_with(&suite.diff_tracker().lock().unwrap());
        let ctx = continuum_ctx();

        assert!(read_of(&suite, &ctx, "a.txt").await.contains("1:"));
        assert!(read_of(&suite, &ctx, "a.txt").await.starts_with("[unchanged_residual]"));

        // A rebase (the engine's tracker is reset; the suite's own is not).
        engine_side.reset_epoch();
        let after_rebase = read_of(&suite, &ctx, "a.txt").await;
        assert!(!after_rebase.contains("[unchanged_residual]"), "{after_rebase}");
        assert!(after_rebase.contains("3:"), "full content again: {after_rebase}");
        // ...and the new read is remembered for the new epoch.
        assert!(read_of(&suite, &ctx, "a.txt").await.starts_with("[unchanged_residual]"));

        // Overflow recovery and the model ejecting an exchange only bump the signal.
        engine_side.bump_epoch();
        let after_overflow = read_of(&suite, &ctx, "a.txt").await;
        assert!(after_overflow.contains("3:"), "{after_overflow}");
        assert!(read_of(&suite, &ctx, "a.txt").await.starts_with("[unchanged_residual]"));
    }

    /// A ranged read is keyed on its range; every kind of stub goes with the epoch.
    #[tokio::test]
    async fn ranged_residual_stubs_and_the_forced_read_follow_the_epoch_too() {
        let (_tmp, suite) = residual_suite(&[("a.txt", "one\ntwo\nthree\nfour\n")]);
        let ctx = continuum_ctx();
        let ranged = || json!({ "path": "a.txt", "start_line": 2, "end_line": 3 });
        suite.execute(TOOL_FS_READ, ranged(), &ctx).await.unwrap();
        let stub = suite.execute(TOOL_FS_READ, ranged(), &ctx).await.unwrap();
        assert!(stub.content.starts_with("[unchanged_residual]"));
        suite.diff_tracker().lock().unwrap().bump_epoch();
        let again = suite.execute(TOOL_FS_READ, ranged(), &ctx).await.unwrap();
        assert!(again.content.contains("2:") && again.content.contains("3:"));
        assert!(again.baseline_full.is_none(), "a full answer has no baseline gap");
    }

    /// Subagents, hooks and intentions have contexts of their own (a swarm's workers even share
    /// one suite): their reads neither get a stub nor make one for the main mind.
    #[tokio::test]
    async fn only_the_main_minds_own_reads_are_remembered() {
        let (_tmp, suite) = residual_suite(&[("a.txt", "one\ntwo\n"), ("b.txt", "x\ny\n")]);
        let main = continuum_ctx();
        let sub = subagent_ctx();

        // A subagent reading twice sees the file twice, and the main mind still gets it in full.
        assert!(read_of(&suite, &sub, "a.txt").await.contains("1:"));
        assert!(read_of(&suite, &sub, "a.txt").await.contains("1:"));
        assert!(read_of(&suite, &main, "a.txt").await.contains("1:"));
        // The main mind's read does not turn into a stub for a subagent either.
        assert!(read_of(&suite, &main, "a.txt").await.starts_with("[unchanged_residual]"));
        assert!(read_of(&suite, &sub, "a.txt").await.contains("1:"));

        // Pre-hydrating for a subagent puts the file into the subagent's task, not into the
        // main context: it must not make the main read a stub, nor be skipped itself.
        let policy = PolicyConfig::default_personal();
        let paths = vec!["b.txt".to_string()];
        let sub_principal = Principal::Subagent("explore".to_string());
        let hydrate = || {
            suite.prehydrate_paths(&paths, &policy, &sub_principal, TaintLevel::TrustedUser, 8_192)
        };
        assert!(hydrate().await.is_some());
        assert!(hydrate().await.is_some(), "no cache hit for a subagent");
        assert!(read_of(&suite, &main, "b.txt").await.contains("1:"));
    }

    #[tokio::test]
    async fn pre_hydrated_files_are_hydrated_again_after_the_epoch_moved() {
        let (_tmp, suite) = residual_suite(&[("a.txt", "one\ntwo\n")]);
        let policy = PolicyConfig::default_personal();
        let paths = vec!["a.txt".to_string()];
        let go = || {
            suite.prehydrate_paths(&paths, &policy, &Principal::Continuum, TaintLevel::TrustedUser, 8_192)
        };
        assert!(go().await.is_some());
        assert!(go().await.is_none(), "already in this context");
        suite.diff_tracker().lock().unwrap().bump_epoch();
        assert!(go().await.is_some(), "the earlier block left the context");
        // And the main read after a pre-hydration in the same epoch is a stub: it is in context.
        assert!(read_of(&suite, &continuum_ctx(), "a.txt").await.starts_with("[unchanged_residual]"));
    }

    #[tokio::test]
    async fn fs_read_returns_unchanged_residual_on_repeat_and_invalidates_after_edit() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path();
        let file_path = ws.join("src/mod.rs");
        std::fs::create_dir_all(file_path.parent().unwrap()).unwrap();
        std::fs::write(&file_path, "one\ntwo\nthree\nfour\nfive\nsix\n").unwrap();

        let backend = SharedBackend::new(InMemoryBackend::new());
        let suite = Arc::new(
            BuiltInToolSuite::new(ws, backend).with_sandbox_capabilities(host_full_caps()),
        );
        let ctx = continuum_ctx();

        // 1. Initial full read returns all lines.
        let r1 = suite
            .execute(TOOL_FS_READ, json!({ "path": "src/mod.rs" }), &ctx)
            .await
            .unwrap();
        assert!(!r1.is_error);
        assert!(r1.content.starts_with("1:"));
        assert!(r1.content.contains("6:"));

        // 2. Repeat read in the same epoch returns 1-line residual.
        let r2 = suite
            .execute(TOOL_FS_READ, json!({ "path": "src/mod.rs" }), &ctx)
            .await
            .unwrap();
        assert!(!r2.is_error);
        assert!(r2.content.starts_with("[unchanged_residual] src/mod.rs"));
        assert!(r2.content.contains("6 lines)"));
        assert_eq!(r2.content.lines().count(), 1);

        // 3. force_full=true bypasses the residual cache.
        let r_force = suite
            .execute(
                TOOL_FS_READ,
                json!({ "path": "src/mod.rs", "force_full": true }),
                &ctx,
            )
            .await
            .unwrap();
        assert!(!r_force.is_error);
        assert!(r_force.content.starts_with("1:"));
        assert!(r_force.content.contains("6:"));

        // 4. Sliced read caches independently per (path, start, end, hashlines).
        let s1 = suite
            .execute(
                TOOL_FS_READ,
                json!({ "path": "src/mod.rs", "start_line": 2, "end_line": 3 }),
                &ctx,
            )
            .await
            .unwrap();
        assert!(!s1.is_error);
        assert!(s1.content.starts_with("2:"));

        let s2 = suite
            .execute(
                TOOL_FS_READ,
                json!({ "path": "src/mod.rs", "start_line": 2, "end_line": 3 }),
                &ctx,
            )
            .await
            .unwrap();
        assert!(!s2.is_error);
        assert!(s2.content.starts_with("[unchanged_residual] src/mod.rs"));

        // 5. Editing via fs_edit_hashline invalidates cached reads for src/mod.rs.
        let edit_res = suite
            .execute(
                TOOL_FS_EDIT_HASHLINE,
                json!({
                    "path": "src/mod.rs",
                    "edits": [{
                        "start_line": 3,
                        "start_hash": line_hash("three"),
                        "replacement": "three_edited"
                    }]
                }),
                &ctx,
            )
            .await
            .unwrap();
        assert!(!edit_res.is_error, "edit failed: {}", edit_res.content);

        let r_after_edit = suite
            .execute(TOOL_FS_READ, json!({ "path": "src/mod.rs" }), &ctx)
            .await
            .unwrap();
        assert!(!r_after_edit.is_error);
        assert!(r_after_edit.content.contains("three_edited"));
        assert!(!r_after_edit.content.contains("[unchanged_residual]"));

        // 6. Writing via fs_write invalidates cached reads for src/mod.rs.
        let r_cached_again = suite
            .execute(TOOL_FS_READ, json!({ "path": "src/mod.rs" }), &ctx)
            .await
            .unwrap();
        assert!(r_cached_again.content.starts_with("[unchanged_residual]"));

        let write_res = suite
            .execute(
                TOOL_FS_WRITE,
                json!({ "path": "src/mod.rs", "content": "rewritten_a\nrewritten_b\n" }),
                &ctx,
            )
            .await
            .unwrap();
        assert!(!write_res.is_error);

        let r_after_write = suite
            .execute(TOOL_FS_READ, json!({ "path": "src/mod.rs" }), &ctx)
            .await
            .unwrap();
        assert!(r_after_write.content.contains("rewritten_a"));
        assert!(!r_after_write.content.contains("[unchanged_residual]"));

        // 7. Resetting epoch on TurnDiffTracker clears epoch_read_cache.
        let r_cached_pre_reset = suite
            .execute(TOOL_FS_READ, json!({ "path": "src/mod.rs" }), &ctx)
            .await
            .unwrap();
        assert!(r_cached_pre_reset.content.starts_with("[unchanged_residual]"));

        suite.diff_tracker().lock().unwrap().reset_epoch();
        let r_post_reset = suite
            .execute(TOOL_FS_READ, json!({ "path": "src/mod.rs" }), &ctx)
            .await
            .unwrap();
        assert!(r_post_reset.content.contains("rewritten_a"));
        assert!(!r_post_reset.content.contains("[unchanged_residual]"));
    }

    #[tokio::test]
    async fn fs_edit_hashline_echoes_updated_hashlines_and_auto_folds_large_files() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path();
        let file_path = ws.join("src/big.rs");
        std::fs::create_dir_all(file_path.parent().unwrap()).unwrap();

        let mut lines = Vec::new();
        for i in 1..=210 {
            if i == 180 {
                lines.push("pub fn target_worker() {".to_string());
            } else if i == 195 {
                lines.push("pub async fn helper_async() {}".to_string());
            } else {
                lines.push(format!("// padding line {i}"));
            }
        }
        std::fs::write(&file_path, lines.join("\n") + "\n").unwrap();

        let backend = SharedBackend::new(InMemoryBackend::new());
        let suite = Arc::new(
            BuiltInToolSuite::new(ws, backend.clone()).with_sandbox_capabilities(host_full_caps()),
        );
        let ctx = continuum_ctx();

        // 1. Unbounded fs_read on >160 line file returns 60-line fold + symbol index.
        let fold_out = suite
            .execute(TOOL_FS_READ, json!({ "path": "src/big.rs" }), &ctx)
            .await
            .unwrap();
        assert!(!fold_out.is_error);
        assert!(fold_out.content.contains("1:"));
        assert!(fold_out.content.contains("60:"));
        assert!(!fold_out.content.contains("\n61:"));
        assert!(
            fold_out
                .content
                .contains("[auto_fold_index: src/big.rs has 210 lines; showing fold 1..=60 + symbol index]")
        );
        let expected_sym_180 = format!(
            "L180:{} | pub fn target_worker() {{",
            line_hash("pub fn target_worker() {")
        );
        let expected_sym_195 = format!(
            "L195:{} | pub async fn helper_async() {{}}",
            line_hash("pub async fn helper_async() {}")
        );
        assert!(
            fold_out.content.contains(&expected_sym_180),
            "missing 180 symbol in:\n{}",
            fold_out.content
        );
        assert!(
            fold_out.content.contains(&expected_sym_195),
            "missing 195 symbol in:\n{}",
            fold_out.content
        );

        let proj_shard = ShardId::Project(suite.project_id().await);
        let obs_fact = backend
            .get(&proj_shard, &keys::observed("src/big.rs"), &Prop::Json)
            .unwrap()
            .expect("ObservedFile fact recorded");
        let observed: ObservedFile = serde_json::from_slice(&obs_fact.value).unwrap();
        assert_eq!(observed.slice.as_deref(), Some("fold:1..=60/210"));

        // 2. force_full=true returns all 210 lines without auto-folding.
        let full_out = suite
            .execute(
                TOOL_FS_READ,
                json!({ "path": "src/big.rs", "force_full": true }),
                &ctx,
            )
            .await
            .unwrap();
        assert!(!full_out.is_error);
        assert!(!full_out.content.contains("[auto_fold_index"));
        assert!(full_out.content.contains("180:"));
        assert!(full_out.content.contains("210:"));

        // 3. Sliced read returns the requested target window without auto-folding.
        let slice_out = suite
            .execute(
                TOOL_FS_READ,
                json!({ "path": "src/big.rs", "start_line": 178, "end_line": 184 }),
                &ctx,
            )
            .await
            .unwrap();
        assert!(!slice_out.is_error);
        assert!(!slice_out.content.contains("[auto_fold_index"));
        assert!(slice_out.content.starts_with("178:"));
        assert!(slice_out.content.contains("184:"));

        // 4. fs_edit_hashline echoes updated ±2 surrounding hashlines + blake3.
        let edit1 = suite
            .execute(
                TOOL_FS_EDIT_HASHLINE,
                json!({
                    "path": "src/big.rs",
                    "edits": [{
                        "start_line": 180,
                        "start_hash": line_hash("pub fn target_worker() {"),
                        "replacement": "pub fn target_worker_v2() {"
                    }]
                }),
                &ctx,
            )
            .await
            .unwrap();
        assert!(!edit1.is_error, "edit1 failed: {}", edit1.content);
        let mut edit1_lines = edit1.content.lines();
        let header = edit1_lines.next().unwrap();
        assert!(
            header.starts_with("applied 1 hashline edit(s) to src/big.rs (210 -> 210 lines) [blake3="),
            "unexpected header: {header}"
        );
        let echoed: Vec<&str> = edit1_lines.collect();
        assert_eq!(echoed.len(), 5); // lines 178..=182
        let (lno, new_hash, body) = parse_hashline(echoed[2]);
        assert_eq!(lno, 180);
        assert_eq!(body, "pub fn target_worker_v2() {");
        assert_eq!(new_hash, line_hash("pub fn target_worker_v2() {"));

        // 5. Follow-up edit succeeds immediately using the echoed hash with 0 extra fs_read calls.
        let edit2 = suite
            .execute(
                TOOL_FS_EDIT_HASHLINE,
                json!({
                    "path": "src/big.rs",
                    "edits": [{
                        "start_line": 180,
                        "start_hash": new_hash,
                        "replacement": "pub fn target_worker_v3() {"
                    }]
                }),
                &ctx,
            )
            .await
            .unwrap();
        assert!(!edit2.is_error, "edit2 failed: {}", edit2.content);
        assert!(edit2.content.contains("pub fn target_worker_v3() {"));
    }

    #[tokio::test]
    async fn edit_tools_execute_inline_verify_cmd_in_single_step() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path();
        std::fs::create_dir_all(ws.join("src")).unwrap();
        std::fs::write(ws.join("src/lib.rs"), "pub fn val() -> i32 {\n    1\n}\n").unwrap();

        let backend = SharedBackend::new(InMemoryBackend::new());
        let suite = Arc::new(
            BuiltInToolSuite::new(ws, backend)
                .with_sandbox_capabilities(host_full_caps())
                // These capabilities cannot confine: this test runs the command unconfined.
                .with_default_sandbox(SandboxProfile::HostFull),
        );
        let ctx = continuum_ctx();

        // 1. Verify classifier gates verify_cmd as WorktreeTest while preserving CredentialPath.
        let edit_clf = EditWithOptionalVerifyClassifier::new(Arc::new(PathToolClassifier::new(
            ws,
            ActionCategory::WorktreeEdit,
            vec!["path"],
            false,
        )));
        let (cat_no_verify, _) =
            edit_clf.classify(TOOL_FS_EDIT_HASHLINE, &json!({ "path": "src/lib.rs" }));
        assert_eq!(cat_no_verify, ActionCategory::WorktreeEdit);
        let (cat_with_verify, _) = edit_clf.classify(
            TOOL_FS_EDIT_HASHLINE,
            &json!({ "path": "src/lib.rs", "verify_cmd": "echo ok" }),
        );
        assert_eq!(cat_with_verify, ActionCategory::WorktreeTest);
        let (cat_cred, _) = edit_clf.classify(
            TOOL_FS_WRITE,
            &json!({ "path": ".env", "verify_cmd": "echo ok" }),
        );
        assert_eq!(cat_cred, ActionCategory::CredentialPath);

        // 2. fs_edit_hashline applies edit, echoes updated hashlines, and runs verify_cmd in 1 call.
        let edit_res = suite
            .execute(
                TOOL_FS_EDIT_HASHLINE,
                json!({
                    "path": "src/lib.rs",
                    "edits": [{
                        "start_line": 2,
                        "start_hash": line_hash("    1"),
                        "replacement": "    42"
                    }],
                    "verify_cmd": "python3 -c \"print('VERIFY_OK')\""
                }),
                &ctx,
            )
            .await
            .unwrap();
        assert!(!edit_res.is_error, "edit failed: {}", edit_res.content);
        assert!(edit_res.content.contains("applied 1 hashline edit(s) to src/lib.rs"));
        assert!(edit_res.content.contains("    42"));
        assert!(edit_res.content.contains("[verify_cmd exit=0]"));
        assert!(edit_res.content.contains("VERIFY_OK"));

        // 3. Non-zero verify_cmd still keeps edit is_error=false while reporting exit code.
        let write_res = suite
            .execute(
                TOOL_FS_WRITE,
                json!({
                    "path": "src/check.txt",
                    "content": "hello\n",
                    "verify_cmd": "printf 'fail-msg' >&2; exit 2"
                }),
                &ctx,
            )
            .await
            .unwrap();
        assert!(!write_res.is_error);
        assert!(write_res.content.contains("[verify_cmd exit=2]"));
        assert!(write_res.content.contains("fail-msg"));
    }

    #[tokio::test]
    async fn compact_span_new_hashline_edits_and_insert_delete() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path();
        std::fs::create_dir_all(ws.join("src")).unwrap();
        std::fs::write(
            ws.join("src/sample.rs"),
            "alpha\nbeta\ngamma\ndelta\nepsilon\nzeta\n",
        )
        .unwrap();

        let backend = SharedBackend::new(InMemoryBackend::new());
        let suite = BuiltInToolSuite::new(ws, backend);
        let ctx = continuum_ctx();

        let out = suite
            .execute(
                TOOL_FS_EDIT_HASHLINE,
                json!({
                    "path": "src/sample.rs",
                    "edits": [
                        {
                            "insert_after": format!("1:{}", line_hash("alpha")),
                            "new": "alpha_plus\n"
                        },
                        {
                            "span": format!("2:{}", line_hash("beta")),
                            "new": "beta_v2"
                        },
                        {
                            "span": format!("3:{}..4:{}", line_hash("gamma"), line_hash("delta")),
                            "new": "gamma_v2\ndelta_v2"
                        },
                        {
                            "span": format!("5:{}", line_hash("epsilon")),
                            "new": null
                        },
                        {
                            "span": format!("6:{}", line_hash("zeta")),
                            "new": ""
                        }
                    ]
                }),
                &ctx,
            )
            .await
            .unwrap();
        assert!(!out.is_error, "compact edit failed: {}", out.content);

        let updated = std::fs::read_to_string(ws.join("src/sample.rs")).unwrap();
        assert_eq!(
            updated,
            "alpha\nalpha_plus\nbeta_v2\ngamma_v2\ndelta_v2\n"
        );
    }

    #[tokio::test]
    async fn prehydrate_paths_hydrates_caches_and_enforces_policy() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path();
        std::fs::create_dir_all(ws.join("src")).unwrap();
        std::fs::write(ws.join("src/a.rs"), "pub fn a() -> i32 { 1 }\n").unwrap();
        std::fs::write(ws.join("src/b.rs"), "pub fn b() -> i32 { 2 }\n").unwrap();
        std::fs::write(ws.join(".env"), "SECRET=123\n").unwrap();

        let diff_tracker = Arc::new(Mutex::new(TurnDiffTracker::new()));
        let backend = SharedBackend::new(InMemoryBackend::new());
        let suite = BuiltInToolSuite::new(ws, backend).with_diff_tracker(Arc::clone(&diff_tracker));
        let policy = PolicyConfig::default_personal();
        let principal = Principal::Continuum;

        let candidates = vec![
            "src/a.rs".to_string(),
            ".env".to_string(),
            "missing.rs".to_string(),
            "src/b.rs".to_string(),
        ];

        let first = suite
            .prehydrate_paths(&candidates, &policy, &principal, TaintLevel::TrustedUser, 8_192)
            .await
            .expect("should hydrate readable files");
        assert!(first.starts_with("<pre_hydrated_files>"));
        assert!(first.contains("path=\"src/a.rs\""));
        assert!(first.contains("path=\"src/b.rs\""));
        assert!(!first.contains(".env"));
        assert!(!first.contains("SECRET=123"));

        // Second call in the same epoch skips already-cached files.
        let second = suite
            .prehydrate_paths(&candidates, &policy, &principal, TaintLevel::TrustedUser, 8_192)
            .await;
        assert!(second.is_none(), "expected epoch cache hit to skip re-hydration");

        // Resetting epoch clears tracked_paths and allows re-hydration.
        diff_tracker.lock().unwrap().reset_epoch();
        let third = suite
            .prehydrate_paths(&candidates, &policy, &principal, TaintLevel::TrustedUser, 8_192)
            .await;
        assert!(third.is_some());
    }

    #[tokio::test]
    async fn fs_read_hashlines_false_omits_hashes_saves_bytes_and_caches_separately() {
        let mut big_lines: Vec<String> = (1..=200).map(|i| format!("let x{i} = {i};")).collect();
        big_lines[180] = "pub fn inspect_target() {}".to_string();
        let big_content = format!("{}\n", big_lines.join("\n"));
        let (_tmp, suite) = residual_suite(&[
            ("notes.rs", "fn alpha() {}\nfn beta() {}\nfn gamma() {}\n"),
            ("large.rs", &big_content),
        ]);
        let ctx = continuum_ctx();

        // 1. ReadMemory keys hashlines: false and hashlines: true separately.
        let plain = suite
            .execute(
                TOOL_FS_READ,
                json!({ "path": "notes.rs", "hashlines": false }),
                &ctx,
            )
            .await
            .unwrap();
        assert!(!plain.is_error);
        assert_eq!(plain.content, "fn alpha() {}\nfn beta() {}\nfn gamma() {}");
        assert!(!plain.content.contains(" | "));

        // Repeat with hashlines: false hits residual cache.
        let plain_repeat = suite
            .execute(
                TOOL_FS_READ,
                json!({ "path": "notes.rs", "hashlines": false }),
                &ctx,
            )
            .await
            .unwrap();
        assert!(plain_repeat.content.starts_with("[unchanged_residual]"));

        // Switching to hashlines: true misses the hashlines=false cache entry and emits full hashlines.
        let hashed = suite
            .execute(
                TOOL_FS_READ,
                json!({ "path": "notes.rs", "hashlines": true }),
                &ctx,
            )
            .await
            .unwrap();
        assert!(!hashed.is_error);
        assert!(hashed.content.starts_with("1:"));
        assert!(hashed.content.contains(" | fn alpha() {}"));
        assert!(plain.content.len() < hashed.content.len());

        // Repeat with hashlines: true (omitted -> default true) hits residual cache.
        let hashed_repeat = suite
            .execute(TOOL_FS_READ, json!({ "path": "notes.rs" }), &ctx)
            .await
            .unwrap();
        assert!(hashed_repeat.content.starts_with("[unchanged_residual]"));

        // 2. Auto-fold with hashlines: false also omits `4hex | ` prefixes and is smaller than hashlines: true.
        let folded_plain = suite
            .execute(
                TOOL_FS_READ,
                json!({ "path": "large.rs", "hashlines": false }),
                &ctx,
            )
            .await
            .unwrap();
        let folded_hashed = suite
            .execute(
                TOOL_FS_READ,
                json!({ "path": "large.rs", "hashlines": true }),
                &ctx,
            )
            .await
            .unwrap();
        assert!(folded_plain.content.contains("L181: pub fn inspect_target() {}"));
        assert!(!folded_plain.content.contains(" | "));
        assert!(folded_hashed.content.contains(" | pub fn inspect_target() {}"));
        assert!(folded_plain.content.len() < folded_hashed.content.len());

        // 3. BuiltInToolSuite::with_default_hashlines(false) omits hashlines when omitted, while explicit true overrides.
        let (_tmp2, default_plain_suite) = residual_suite(&[("notes.rs", "fn alpha() {}\n")]);
        let default_plain_suite = default_plain_suite.with_default_hashlines(false);
        let omitted = default_plain_suite
            .execute(TOOL_FS_READ, json!({ "path": "notes.rs" }), &ctx)
            .await
            .unwrap();
        assert_eq!(omitted.content, "fn alpha() {}");
        let explicit_true = default_plain_suite
            .execute(
                TOOL_FS_READ,
                json!({ "path": "notes.rs", "hashlines": true }),
                &ctx,
            )
            .await
            .unwrap();
        assert!(explicit_true.content.contains(" | fn alpha() {}"));

        // 4. plain_outputs mode (Arm B) returns full lines in both modes without folding or stubs.
        let (_tmp3, arm_b_suite) = residual_suite(&[("large.rs", &big_content)]);
        let arm_b_suite = arm_b_suite.with_plain_outputs();
        let arm_b_plain = arm_b_suite
            .execute(
                TOOL_FS_READ,
                json!({ "path": "large.rs", "hashlines": false }),
                &ctx,
            )
            .await
            .unwrap();
        assert!(arm_b_plain.content.contains("pub fn inspect_target() {}"));
        assert!(!arm_b_plain.content.contains("[auto_fold_index"));
        assert!(!arm_b_plain.content.contains(" | "));
        let arm_b_default = arm_b_suite
            .execute(TOOL_FS_READ, json!({ "path": "large.rs" }), &ctx)
            .await
            .unwrap();
        assert!(arm_b_default.content.contains("181:"));
        assert!(arm_b_default.content.contains(" | pub fn inspect_target() {}"));
    }
}

/// E1b: every tool runs against a recording effector backed by an in-memory file map. The
/// recording effector performs no host access, so these prove the tools do none either.
#[cfg(test)]
mod effector_tests {
    use super::*;
    use agd_core::backend::InMemoryBackend;
    use agd_core::policy::{PolicyConfig, Principal};
    use agd_proto::effect::{EffectRequest, EffectResponse, FileContent};

    use crate::effector::testing::RecordingEffector;

    fn ctx() -> ToolExecutionContext {
        ToolExecutionContext {
            principal: Principal::Continuum,
            taint: TaintLevel::TrustedUser,
            sandbox: None,
            tool_call_id: "tc-eff".to_string(),
            approval: None,
        }
    }

    fn suite_on(
        rec: &Arc<RecordingEffector>,
    ) -> (
        Arc<BuiltInToolSuite<InMemoryBackend>>,
        SharedBackend<InMemoryBackend>,
    ) {
        let backend = SharedBackend::new(InMemoryBackend::new());
        let suite = BuiltInToolSuite::new("/ws", backend.clone())
            .with_effector(rec.clone())
            .with_project_id("proj-test");
        (Arc::new(suite), backend)
    }

    fn ops(rec: &RecordingEffector) -> Vec<&'static str> {
        rec.requests()
            .iter()
            .map(|r| match r {
                EffectRequest::FsStat { .. } => "stat",
                EffectRequest::FsRead { .. } => "read",
                EffectRequest::FsWrite { .. } => "write",
                EffectRequest::Search { .. } => "search",
                EffectRequest::Exec { .. } => "exec",
                EffectRequest::Cancel { .. } => "cancel",
                EffectRequest::FsRealpath { .. } => "realpath",
                EffectRequest::FolderOpen { .. } => "folder_open",
            })
            .collect()
    }

    fn exec_ok(stdout: &str) -> EffectResponse {
        EffectResponse::Exec {
            exit_code: Some(0),
            stdout: FileContent::Utf8(stdout.to_string()),
            stderr: FileContent::Utf8(String::new()),
            truncated: false,
            timed_out: false,
            cancelled: false,
            pgid: Some(777),
        }
    }

    fn argv_of(req: &EffectRequest) -> Vec<String> {
        match req {
            EffectRequest::Exec { argv, .. } => argv.clone(),
            other => panic!("not an exec: {other:?}"),
        }
    }

    #[tokio::test]
    async fn fs_read_goes_through_effector() {
        let rec = Arc::new(RecordingEffector::new(&[("/ws/src/lib.rs", "one\ntwo\nthree\n")]));
        let (suite, backend) = suite_on(&rec);

        let out = suite
            .execute(TOOL_FS_READ, json!({ "path": "src/lib.rs" }), &ctx())
            .await
            .unwrap();
        assert!(!out.is_error, "{}", out.content);
        assert!(out.content.starts_with("1:"), "{}", out.content);
        assert_eq!(out.taint, TaintLevel::LocalRepo);
        assert_eq!(ops(&rec), vec!["stat", "read"]);
        assert!(matches!(
            &rec.requests()[0],
            EffectRequest::FsStat { path } if path == "/ws/src/lib.rs"
        ));
        assert!(matches!(
            &rec.requests()[1],
            EffectRequest::FsRead { path, max_bytes: u64::MAX, if_hash_differs: None }
                if path == "/ws/src/lib.rs"
        ));
        let fact = backend
            .get(
                &ShardId::Project("proj-test".to_string()),
                &keys::observed("src/lib.rs"),
                &Prop::Json,
            )
            .unwrap()
            .expect("ObservedFile recorded");
        let observed: ObservedFile = serde_json::from_slice(&fact.value).unwrap();
        assert_eq!(observed.relpath, "src/lib.rs");
        assert_eq!(
            observed.blake3_hex,
            blake3::hash(b"one\ntwo\nthree\n").to_hex().to_string()
        );

        // Missing file keeps the original error text.
        let missing = suite
            .execute(TOOL_FS_READ, json!({ "path": "nope.rs" }), &ctx())
            .await
            .unwrap();
        assert!(missing.is_error);
        assert_eq!(
            missing.content,
            "failed to stat '/ws/nope.rs': No such file or directory (os error 2)"
        );
    }

    #[tokio::test]
    async fn fs_write_goes_through_effector_with_verify_cmd() {
        let rec = Arc::new(RecordingEffector::new(&[]));
        rec.set_exec_handler(|_, _| exec_ok("verify ok\n"));
        let (suite, _backend) = suite_on(&rec);

        let out = suite
            .execute(
                TOOL_FS_WRITE,
                json!({ "path": "notes/out.txt", "content": "hello\n", "verify_cmd": "cargo check" }),
                &ctx(),
            )
            .await
            .unwrap();
        assert!(!out.is_error, "{}", out.content);
        assert_eq!(out.changed_files, ["notes/out.txt"]);
        assert!(out.content.starts_with("created notes/out.txt (6 bytes, 1 lines)"));
        assert!(out.content.contains("[verify_cmd exit=0]\nverify ok"));
        assert_eq!(rec.file("/ws/notes/out.txt").as_deref(), Some("hello\n"));
        assert_eq!(ops(&rec), vec!["stat", "write", "exec"]);
        let reqs = rec.requests();
        assert!(matches!(
            &reqs[1],
            EffectRequest::FsWrite {
                path,
                create_dirs: true,
                expect: WriteExpectation::Absent,
                ..
            } if path == "/ws/notes/out.txt"
        ));
        match &reqs[2] {
            EffectRequest::Exec {
                argv,
                cwd,
                sandbox,
                sandbox_opts,
                ..
            } => {
                assert_eq!(argv, &["/bin/sh", "-c", "cargo check"]);
                assert_eq!(cwd, "/ws");
                assert_eq!(*sandbox, SandboxProfile::WorktreeRwNetDisabled);
                assert_eq!(sandbox_opts.worktree_dir.as_deref(), Some("/ws"));
            }
            other => panic!("{other:?}"),
        }

        // Overwrite: reads the live file and expects its hash at write time.
        rec.clear_requests();
        let out = suite
            .execute(
                TOOL_FS_WRITE,
                json!({ "path": "notes/out.txt", "content": "second\n" }),
                &ctx(),
            )
            .await
            .unwrap();
        assert!(!out.is_error, "{}", out.content);
        assert_eq!(rec.file("/ws/notes/out.txt").as_deref(), Some("second\n"));
        assert_eq!(ops(&rec), vec!["stat", "read", "write"]);
        let want = blake3::hash(b"hello\n").to_hex().to_string();
        assert!(matches!(
            &rec.requests()[2],
            EffectRequest::FsWrite { expect: WriteExpectation::Hash(h), create_dirs: true, .. }
                if h == &want
        ));
        let same = suite.execute(TOOL_FS_WRITE, json!({ "path": "notes/out.txt", "content": "second\n" }), &ctx()).await.unwrap();
        assert!(!same.is_error);
        assert!(same.changed_files.is_empty());
    }

    #[tokio::test]
    async fn fs_edit_hashline_goes_through_effector() {
        let rec = Arc::new(RecordingEffector::new(&[("/ws/a.txt", "one\ntwo\nthree\n")]));
        let (suite, _backend) = suite_on(&rec);

        let out = suite
            .execute(
                TOOL_FS_EDIT_HASHLINE,
                json!({
                    "path": "a.txt",
                    "edits": [{
                        "start_line": 2,
                        "start_hash": line_hash("two"),
                        "replacement": "TWO"
                    }]
                }),
                &ctx(),
            )
            .await
            .unwrap();
        assert!(!out.is_error, "{}", out.content);
        assert_eq!(rec.file("/ws/a.txt").as_deref(), Some("one\nTWO\nthree\n"));
        assert_eq!(ops(&rec), vec!["read", "write"]);
        let want = blake3::hash(b"one\ntwo\nthree\n").to_hex().to_string();
        assert!(matches!(
            &rec.requests()[1],
            EffectRequest::FsWrite { expect: WriteExpectation::Hash(h), create_dirs: false, .. }
                if h == &want
        ));
    }

    /// `git apply --check` / `git apply` are emulated at the Exec level: the recording
    /// effector's exec handler applies a single-hunk patch to its in-memory file map.
    #[tokio::test]
    async fn apply_patch_goes_through_effector_exec() {
        let rec = Arc::new(RecordingEffector::new(&[("/ws/alpha.txt", "one\ntwo\nthree\n")]));
        rec.set_exec_handler(|req, files| {
            let EffectRequest::Exec { argv, stdin, .. } = req else {
                panic!("expected exec");
            };
            if argv.last().map(String::as_str) == Some("--check") {
                return exec_ok("");
            }
            let patch = match stdin {
                Some(FileContent::Utf8(p)) => p.clone(),
                other => panic!("patch must be sent on stdin, got {other:?}"),
            };
            let removed: Vec<&str> = patch
                .lines()
                .filter(|l| l.starts_with('-') && !l.starts_with("---"))
                .map(|l| &l[1..])
                .collect();
            let added: Vec<&str> = patch
                .lines()
                .filter(|l| l.starts_with('+') && !l.starts_with("+++"))
                .map(|l| &l[1..])
                .collect();
            let (bytes, _) = files.get_mut("/ws/alpha.txt").unwrap();
            let text = String::from_utf8(bytes.clone()).unwrap();
            *bytes = text
                .replace(&removed.join("\n"), &added.join("\n"))
                .into_bytes();
            exec_ok("")
        });
        let (suite, _backend) = suite_on(&rec);

        let patch = "--- a/alpha.txt\n+++ b/alpha.txt\n@@ -1,3 +1,4 @@\n one\n-two\n+two_updated\n+two_extra\n three\n";
        let out = suite
            .execute(TOOL_APPLY_PATCH, json!({ "patch": patch }), &ctx())
            .await
            .unwrap();
        assert!(!out.is_error, "{}", out.content);
        assert!(out.content.starts_with("applied patch cleanly to 1 file(s): alpha.txt"));
        assert_eq!(
            rec.file("/ws/alpha.txt").as_deref(),
            Some("one\ntwo_updated\ntwo_extra\nthree\n")
        );
        assert_eq!(ops(&rec), vec!["read", "exec", "exec", "read"]);
        let reqs = rec.requests();
        assert_eq!(argv_of(&reqs[1]), ["git", "apply", "--check"]);
        assert_eq!(argv_of(&reqs[2]), ["git", "apply"]);
        for req in &reqs[1..3] {
            assert!(matches!(
                req,
                EffectRequest::Exec { cwd, sandbox: SandboxProfile::HostFull, .. } if cwd == "/ws"
            ));
        }
        assert_eq!(
            suite.diff_tracker().lock().unwrap().max_edit_count(),
            Some(("alpha.txt".to_string(), 1))
        );
    }

    #[tokio::test]
    async fn search_code_goes_through_effector() {
        let rec = Arc::new(RecordingEffector::new(&[
            ("/ws/src/a.rs", "fn main() {\n    needle_alpha();\n}\n"),
            ("/ws/src/b.rs", "fn other() {}\n"),
        ]));
        let (suite, _backend) = suite_on(&rec);

        let out = suite
            .execute(TOOL_SEARCH_CODE, json!({ "pattern": "needle_alpha" }), &ctx())
            .await
            .unwrap();
        assert!(!out.is_error, "{}", out.content);
        assert_eq!(out.content, "src/a.rs:2:     needle_alpha();");
        assert_eq!(ops(&rec), vec!["stat", "search"]);
        assert!(matches!(
            &rec.requests()[1],
            EffectRequest::Search { dir, pattern, max_matches: 100 }
                if dir == "/ws" && pattern == "needle_alpha"
        ));

        // A single-file target is stat'ed and read, not searched.
        rec.clear_requests();
        let out = suite
            .execute(
                TOOL_SEARCH_CODE,
                json!({ "pattern": "needle", "path": "src/a.rs" }),
                &ctx(),
            )
            .await
            .unwrap();
        assert_eq!(out.content, "src/a.rs:2:     needle_alpha();");
        assert_eq!(ops(&rec), vec!["stat", "read"]);
    }

    /// The profile and secrets of the `Exec` a `bash` call sent.
    async fn bash_request(
        args: serde_json::Value,
        verdict: Option<SandboxProfile>,
        stderr: &str,
    ) -> (EffectRequest, RawToolOutput) {
        let rec = Arc::new(RecordingEffector::new(&[("/ws/keep", "")]));
        let stderr = stderr.to_string();
        rec.set_exec_handler(move |_, _| {
            if stderr.is_empty() {
                exec_ok("fine\n")
            } else {
                EffectResponse::Exec {
                    exit_code: Some(6),
                    stdout: FileContent::Utf8(String::new()),
                    stderr: FileContent::Utf8(stderr.clone()),
                    truncated: false,
                    timed_out: false,
                    cancelled: false,
                    pgid: Some(1),
                }
            }
        });
        let (suite, _backend) = suite_on(&rec);
        let tool_ctx = ToolExecutionContext {
            sandbox: verdict,
            ..ctx()
        };
        let out = suite.execute(TOOL_BASH, args, &tool_ctx).await.unwrap();
        let reqs = rec.requests();
        let exec = reqs
            .into_iter()
            .find(|r| matches!(r, EffectRequest::Exec { .. }))
            .unwrap_or_else(|| panic!("no exec was sent: {}", out.content));
        (exec, out)
    }

    fn profile_of(req: &EffectRequest) -> SandboxProfile {
        match req {
            EffectRequest::Exec { sandbox, .. } => *sandbox,
            other => panic!("{other:?}"),
        }
    }

    #[tokio::test]
    async fn bash_asks_for_a_confined_run_unless_the_model_needs_more() {
        // Default: confined, whatever the policy layer's verdict says about looseness.
        for verdict in [None, Some(SandboxProfile::HostFull)] {
            let (req, _) = bash_request(json!({"command": "ls"}), verdict, "").await;
            assert_eq!(profile_of(&req), SandboxProfile::WorktreeRwNetDisabled, "{verdict:?}");
            let EffectRequest::Exec { sandbox_opts, secrets, .. } = &req else { panic!() };
            assert_eq!(sandbox_opts.worktree_dir.as_deref(), Some("/ws"));
            assert!(secrets.is_empty());
        }
        let (req, _) = bash_request(json!({"command": "ls", "needs": "network"}), None, "").await;
        assert_eq!(profile_of(&req), SandboxProfile::ReadOnly);
        let (req, _) = bash_request(json!({"command": "ls", "needs": "unconfined"}), None, "").await;
        assert_eq!(profile_of(&req), SandboxProfile::HostFull);
        // A tighter verdict wins over what the model asked for; a looser one never does.
        let (req, _) = bash_request(
            json!({"command": "ls", "needs": "unconfined"}),
            Some(SandboxProfile::WorktreeRwNetDisabled),
            "",
        )
        .await;
        assert_eq!(profile_of(&req), SandboxProfile::WorktreeRwNetDisabled);
        let (req, _) = bash_request(
            json!({"command": "ls", "needs": "network"}),
            Some(SandboxProfile::HostFull),
            "",
        )
        .await;
        assert_eq!(profile_of(&req), SandboxProfile::ReadOnly);
    }

    #[tokio::test]
    async fn bash_rejects_an_unknown_needs_and_passes_secret_names_on() {
        let rec = Arc::new(RecordingEffector::new(&[("/ws/keep", "")]));
        let (suite, _b) = suite_on(&rec);
        let out = suite
            .execute(TOOL_BASH, json!({"command": "ls", "needs": "root"}), &ctx())
            .await
            .unwrap();
        assert!(out.is_error && out.content.contains("invalid bash needs"), "{}", out.content);
        assert!(ops(&rec).iter().all(|o| *o != "exec"));
        let (req, _) = bash_request(
            json!({"command": "gh pr list", "secrets": ["GITHUB_TOKEN", "NPM_TOKEN"]}),
            None,
            "",
        )
        .await;
        let EffectRequest::Exec { secrets, .. } = &req else { panic!() };
        assert_eq!(secrets, &["GITHUB_TOKEN", "NPM_TOKEN"]);
    }

    #[tokio::test]
    async fn a_failed_confined_command_tells_the_model_it_may_retry_with_needs() {
        const NOTE: &str = "[golem] this command ran confined (home directory hidden, network off); if it needs more, allow it in /permissions";
        // The network was unavailable.
        let (_, out) = bash_request(
            json!({"command": "curl x"}),
            None,
            &format!("curl: (6) Could not resolve host: example.org\n{NOTE}\n"),
        )
        .await;
        assert!(out.is_error);
        assert!(out.content.contains("retry with needs=\"network\""), "{}", out.content);
        // The home directory was unavailable.
        let (_, out) = bash_request(
            json!({"command": "cat ~/.gitconfig"}),
            None,
            &format!("cat: /home/u/.gitconfig: No such file or directory\n{NOTE}\n"),
        )
        .await;
        assert!(out.content.contains("retry with needs=\"unconfined\""), "{}", out.content);
        // An ordinary failure (grep found nothing) gets no hint, and neither does a command that
        // already ran with what it needs.
        let (_, out) = bash_request(json!({"command": "grep x f"}), None, &format!("{NOTE}\n")).await;
        assert!(!out.content.contains("retry with needs"), "{}", out.content);
        let (_, out) = bash_request(
            json!({"command": "curl x", "needs": "unconfined"}),
            None,
            &format!("curl: (6) Could not resolve host: example.org\n{NOTE}\n"),
        )
        .await;
        assert!(!out.content.contains("retry with needs"), "{}", out.content);
    }

    fn folder_reply(path: &str) -> EffectResponse {
        EffectResponse::Folder {
            path: path.to_string(),
            entries: vec!["src/".into(), "README.md".into()],
            entries_truncated: false,
            opened: vec![agd_proto::effect::FolderEntry {
                path: path.to_string(),
                mode: "auto".into(),
            }],
        }
    }

    async fn run_bash_text(opened: &[&str], command: &str, needs: Option<&str>) -> String {
        let rec = Arc::new(RecordingEffector::new(&[("/ws/keep", "")]));
        rec.set_exec_handler(|_, _| exec_ok("fine\n"));
        rec.set_opened(opened);
        let (suite, _b) = suite_on(&rec);
        let mut args = json!({ "command": command });
        if let Some(n) = needs {
            args["needs"] = json!(n);
        }
        let tool_ctx = ToolExecutionContext {
            sandbox: Some(if needs.is_some() {
                SandboxProfile::HostFull
            } else {
                SandboxProfile::WorktreeRwNetDisabled
            }),
            ..ctx()
        };
        suite
            .execute(TOOL_BASH, args, &tool_ctx)
            .await
            .unwrap()
            .content
    }

    #[tokio::test]
    async fn a_confined_command_naming_a_hidden_path_carries_the_note() {
        let note = HIDDEN_PATHS_NOTE;
        assert_eq!(
            note,
            "paths outside the opened folders are hidden from this command; open a folder with folder_open, or ask for needs: unconfined"
        );
        // The failure that started this: listing the parent folder of the project.
        let out = run_bash_text(&[], "ls /home/tester/Code/", None).await;
        assert!(out.contains(note), "{out}");
        for cmd in [
            "ls ~/Code",
            "cd /home/tester/Code && ls",
            "cat /home/tester/Code/other/README.md",
            "git -C /home/tester/Code/other log",
            "ls --color=auto /home/tester/Code/other",
        ] {
            let out = run_bash_text(&[], cmd, None).await;
            assert!(out.contains(note), "{cmd}: {out}");
        }
        // Inside the workspace or an opened folder, or somewhere the sandbox shows: no note.
        for cmd in [
            "ls /ws/src",
            "ls /home/tester/Code/other/src",
            "cat /etc/hosts",
            "ls ~/.cargo/bin",
            "echo hi > /tmp/x",
            "ls ..",
            "echo https://example.com/a/b",
            "ls src",
        ] {
            let out = run_bash_text(&["/home/tester/Code/other"], cmd, None).await;
            assert!(!out.contains(note), "{cmd}: {out}");
        }
        // Asked for and given the whole machine: nothing is hidden.
        let out = run_bash_text(&[], "ls /home/tester/Code/", Some("unconfined")).await;
        assert!(!out.contains(note), "{out}");
    }

    #[tokio::test]
    async fn folder_open_sends_the_users_claim_only_for_what_the_user_typed() {
        let rec = Arc::new(RecordingEffector::new(&[("/ws/keep", "")]));
        rec.set_folder_reply(folder_reply("/home/tester/Code/b"));
        let (suite, _b) = suite_on(&rec);
        let claims = |rec: &RecordingEffector| -> Vec<(String, bool)> {
            rec.requests()
                .into_iter()
                .filter_map(|r| match r {
                    EffectRequest::FolderOpen { path, user_named, .. } => Some((path, user_named)),
                    _ => None,
                })
                .collect()
        };
        let open = |path: &str| {
            let suite = Arc::clone(&suite);
            let path = path.to_string();
            async move {
                suite
                    .execute(TOOL_FOLDER_OPEN, json!({ "path": path }), &ctx())
                    .await
                    .unwrap()
            }
        };
        // Nothing typed: no claim. A path that only a file or a command's output mentioned is
        // not recorded either (only `note_user_text` records, and the daemon calls it with the
        // user's typed text only).
        let out = open("~/Code/b").await;
        assert!(!out.is_error, "{}", out.content);
        assert!(out.content.contains("opened /home/tester/Code/b"), "{}", out.content);
        assert!(out.content.contains("src/") && out.content.contains("README.md"));
        assert_eq!(claims(&rec), [("/home/tester/Code/b".to_string(), false)]);
        // The user types the path (with ~): a claim for it and for folders below it.
        suite.note_user_text("what is in ~/Code/b?");
        assert_eq!(rec.typed(), ["what is in ~/Code/b?"]);
        open("/home/tester/Code/b").await;
        open("~/Code/b/src").await;
        // Its parent and a sibling are not covered.
        open("~/Code").await;
        open("~/Code/c").await;
        let got = claims(&rec);
        assert_eq!(
            got[1..],
            [
                ("/home/tester/Code/b".to_string(), true),
                ("/home/tester/Code/b/src".to_string(), true),
                ("/home/tester/Code".to_string(), false),
                ("/home/tester/Code/c".to_string(), false),
            ]
        );
        // `..` cannot walk out of what was typed.
        open("~/Code/b/../c").await;
        assert!(!claims(&rec).last().unwrap().1);
    }

    /// Implicit opening as the daemon sends it (the same request serves client mode, where
    /// golem's engine decides on what was typed in that golem).
    #[tokio::test]
    async fn a_place_below_what_the_user_typed_is_opened_with_an_implicit_request_and_nothing_else_is() {
        let rec = Arc::new(RecordingEffector::new(&[("/ws/keep", "")]));
        let (suite, _b) = suite_on(&rec);
        let opens = |rec: &RecordingEffector| -> Vec<(String, bool, bool)> {
            rec.requests()
                .into_iter()
                .filter_map(|r| match r {
                    EffectRequest::FolderOpen { path, user_named, implicit } => {
                        Some((path, user_named, implicit))
                    }
                    _ => None,
                })
                .collect()
        };
        let bash = |cmd: &str| {
            let suite = Arc::clone(&suite);
            let cmd = cmd.to_string();
            async move { suite.execute(TOOL_BASH, json!({ "command": cmd }), &ctx()).await.unwrap() }
        };
        // Nothing typed: nothing is sent, whatever the command names.
        bash("ls /home/tester/Code/b/src").await;
        assert!(opens(&rec).is_empty());
        suite.note_user_text("look at ~/Code/b please");
        // Not below it, a URL, a flag, a plain word, a sibling with the same prefix: nothing.
        bash("ls /home/tester/Code/c https://x.example/home/tester/Code/b --out src /home/tester/Code/b-2").await;
        assert!(opens(&rec).is_empty(), "{:?}", opens(&rec));
        // Below it: the folder the user typed, implicit.
        bash("ls /home/tester/Code/b/src").await;
        assert_eq!(opens(&rec), [("/home/tester/Code/b".to_string(), true, true)]);
        // Refused (the mock refuses): not sent again until the user types again.
        bash("cat /home/tester/Code/b/README.md").await;
        assert_eq!(opens(&rec).len(), 1);
        suite.note_user_text("still ~/Code/b");
        bash("cat /home/tester/Code/b/README.md").await;
        assert_eq!(opens(&rec).len(), 2);
        // Once open (the answer lists it), a place inside it sends nothing.
        rec.set_opened(&["/home/tester/Code/b"]);
        bash("cat /home/tester/Code/b/README.md").await;
        assert_eq!(opens(&rec).len(), 2);
    }

    #[tokio::test]
    async fn folder_open_refuses_credentials_and_reports_denials() {
        let rec = Arc::new(RecordingEffector::new(&[("/ws/keep", "")]));
        let (suite, _b) = suite_on(&rec);
        let out = suite
            .execute(TOOL_FOLDER_OPEN, json!({ "path": "~/.ssh" }), &ctx())
            .await
            .unwrap();
        assert!(out.is_error && out.content.contains("credential"), "{}", out.content);
        assert!(rec.requests().is_empty(), "nothing is sent for a credential path");
        rec.set_folder_reply(EffectResponse::Error {
            code: agd_proto::effect::EffectErrorCode::DeniedByUser,
            message: "the user declined to open folder".into(),
        });
        let out = suite
            .execute(TOOL_FOLDER_OPEN, json!({ "path": "~/Code/b" }), &ctx())
            .await
            .unwrap();
        assert!(out.is_error && out.content.starts_with("folder_open was not done"), "{}", out.content);
    }

    #[tokio::test]
    async fn a_missing_path_outside_the_opened_folders_is_hidden_or_missing_never_not_found() {
        let rec = Arc::new(RecordingEffector::new(&[("/ws/keep", "")]));
        let (suite, _b) = suite_on(&rec);
        let hidden = "hidden or missing (outside the opened folders); use folder_open";
        let out = suite
            .execute(TOOL_FS_READ, json!({ "path": "~/Code/b/README.md" }), &ctx())
            .await
            .unwrap();
        assert!(out.is_error && out.content.contains(hidden), "{}", out.content);
        assert!(!out.content.to_lowercase().contains("no such file"), "{}", out.content);
        let out = suite
            .execute(TOOL_SEARCH_CODE, json!({ "pattern": "x", "path": "~/Code/b" }), &ctx())
            .await
            .unwrap();
        assert!(out.content.contains(hidden), "{}", out.content);
        // Inside the workspace a missing file is plainly missing.
        let out = suite
            .execute(TOOL_FS_READ, json!({ "path": "nope.rs" }), &ctx())
            .await
            .unwrap();
        assert!(!out.content.contains("hidden or missing"), "{}", out.content);
        // Inside an opened folder too.
        rec.set_opened(&["/home/tester/Code/b"]);
        let out = suite
            .execute(TOOL_FS_READ, json!({ "path": "~/Code/b/README.md" }), &ctx())
            .await
            .unwrap();
        assert!(!out.content.contains("hidden or missing"), "{}", out.content);
    }

    #[tokio::test]
    async fn dangerzone_distinguishes_a_missing_file_from_folder_permissions() {
        let rec = Arc::new(RecordingEffector::new(&[
            ("/ws/keep", ""),
            ("/home/tester/Code/n0ise/latest/PLAN.md", "plan"),
        ]));
        rec.set_workspace_mode("dangerzone");
        rec.set_exec_handler(|_, _| exec_ok("PLAN.md\n"));
        let (suite, _b) = suite_on(&rec);
        let path = "~/Code/n0ise/latest";
        let read = |file: &str| json!({"path": format!("{path}/{file}")});
        let found = suite
            .execute(TOOL_FS_READ, read("PLAN.md"), &ctx())
            .await
            .unwrap();
        assert!(
            !found.is_error && found.content.contains("plan"),
            "{}",
            found.content
        );
        let directory = suite
            .execute(TOOL_FS_READ, json!({"path": path}), &ctx())
            .await
            .unwrap();
        assert!(
            directory.is_error && directory.content.contains("is a directory"),
            "{}",
            directory.content
        );
        let matches = suite
            .execute(
                TOOL_SEARCH_CODE,
                json!({"path":format!("{path}/PLAN.md"),"pattern":"plan"}),
                &ctx(),
            )
            .await
            .unwrap();
        assert!(
            matches
                .content
                .starts_with("/home/tester/Code/n0ise/latest/PLAN.md:1:"),
            "{}",
            matches.content
        );
        let missing = suite
            .execute(TOOL_FS_READ, read("README.md"), &ctx())
            .await
            .unwrap();
        assert!(
            missing.is_error && missing.content.contains("No such file"),
            "{}",
            missing.content
        );
        assert!(!missing.content.contains("folder_open"));
        let listed = suite
            .execute(TOOL_BASH, json!({"command": format!("ls {path}")}), &ctx())
            .await
            .unwrap();
        assert!(
            listed.content.contains("PLAN.md") && !listed.content.contains(HIDDEN_PATHS_NOTE),
            "{}",
            listed.content
        );
    }

    #[test]
    fn the_bash_tool_definition_is_small_and_stable() {
        let def = bash_def();
        let text = serde_json::to_string(&def).unwrap();
        // It sits in the cached prefix: changing it is a deliberate act (update both numbers).
        assert_eq!(
            text,
            r#"{"name":"bash","description":"Run a shell command in the workspace (or cwd). Confined commands can use opened folders; `needs` asks for network or unconfined access.","input_schema":{"properties":{"command":{"type":"string"},"cwd":{"type":"string"},"full":{"description":"true: whole output, not a delta.","type":"boolean"},"needs":{"description":"network: confined, network on. unconfined: no sandbox; unneeded for a folder the user mentioned.","enum":["network","unconfined"],"type":"string"},"secrets":{"description":"Secret-index names, set as env vars, never shown.","items":{"type":"string"},"type":"array"},"timeout_ms":{"default":30000,"type":"integer"}},"required":["command"],"type":"object"}}"#
        );
        assert!(text.len() < 740, "{} bytes", text.len());
    }

    #[tokio::test]
    async fn bash_goes_through_effector_and_keeps_receipts() {
        let rec = Arc::new(RecordingEffector::new(&[("/ws/sub/keep", "")]));
        rec.set_exec_handler(|_, _| exec_ok("hello\n"));
        let (suite, backend) = suite_on(&rec);
        let tool_ctx = ToolExecutionContext {
            sandbox: Some(SandboxProfile::HostFull),
            ..ctx()
        };

        let out = suite
            .execute(
                TOOL_BASH,
                json!({ "command": "echo hello", "cwd": "sub", "timeout_ms": 5000 }),
                &tool_ctx,
            )
            .await
            .unwrap();
        assert!(!out.is_error, "{}", out.content);
        assert_eq!(out.exit_code, Some(0));
        assert!(out.content.contains("stdout:\nhello"), "{}", out.content);
        assert_eq!(ops(&rec), vec!["stat", "exec"]);
        match &rec.requests()[1] {
            EffectRequest::Exec {
                argv,
                cwd,
                timeout_ms,
                sandbox,
                sandbox_opts,
                ..
            } => {
                assert_eq!(argv, &["/bin/sh", "-c", "echo hello"]);
                assert_eq!(cwd, "/ws/sub");
                assert_eq!(*timeout_ms, 5000);
                // The tool asks for a confined run unless the model asked for more.
                assert_eq!(*sandbox, SandboxProfile::WorktreeRwNetDisabled);
                assert_eq!(sandbox_opts.worktree_dir.as_deref(), Some("/ws"));
            }
            other => panic!("{other:?}"),
        }
        let fact = backend
            .get(&ShardId::Continuum, &keys::receipt(1), &Prop::Json)
            .unwrap()
            .expect("receipt persisted");
        let receipt: ActionReceipt = serde_json::from_slice(&fact.value).unwrap();
        assert_eq!(receipt.tool, "bash");
        assert_eq!(receipt.status, ReceiptStatus::Observed { exit_code: Some(0) });

        // A cwd that does not exist is refused before any command is run.
        rec.clear_requests();
        let out = suite
            .execute(
                TOOL_BASH,
                json!({ "command": "true", "cwd": "missing" }),
                &tool_ctx,
            )
            .await
            .unwrap();
        assert!(out.is_error);
        assert!(out.content.starts_with("bash cwd '/ws/missing' does not exist"));
        assert_eq!(ops(&rec), vec!["stat"]);
    }

    // ---- delta answers for repeated commands ------------------------------------------------

    fn log_lines(n: usize, bad: Option<usize>, tail: &str) -> String {
        let mut s: String = (1..=n)
            .map(|i| match bad {
                Some(b) if b == i => format!("test case_{i:03} ... FAILED\n"),
                _ => format!("test case_{i:03} ... ok\n"),
            })
            .collect();
        s.push_str(tail);
        s
    }

    fn exec_full(
        stdout: &str,
        stderr: &str,
        exit: i32,
        truncated: bool,
        timed_out: bool,
        cancelled: bool,
    ) -> EffectResponse {
        EffectResponse::Exec {
            exit_code: Some(exit),
            stdout: FileContent::Utf8(stdout.to_string()),
            stderr: FileContent::Utf8(stderr.to_string()),
            truncated,
            timed_out,
            cancelled,
            pgid: Some(1),
        }
    }

    /// A suite whose commands answer with `runs`, one after the other.
    fn suite_running(
        runs: Vec<EffectResponse>,
    ) -> (
        Arc<BuiltInToolSuite<InMemoryBackend>>,
        Arc<RecordingEffector>,
    ) {
        let rec = Arc::new(RecordingEffector::new(&[("/ws/sub/keep", "")]));
        let queue = Arc::new(Mutex::new(std::collections::VecDeque::from(runs)));
        rec.set_exec_handler(move |_, _| {
            queue.lock().unwrap().pop_front().expect("a scripted run")
        });
        let (suite, _) = suite_on(&rec);
        (suite, rec)
    }

    async fn run_cmd(
        suite: &BuiltInToolSuite<InMemoryBackend>,
        args: serde_json::Value,
    ) -> RawToolOutput {
        suite.execute(TOOL_BASH, args, &ctx()).await.unwrap()
    }

    fn sent(out: &RawToolOutput) -> &str {
        out.model_text.as_deref().unwrap_or(&out.content)
    }

    #[tokio::test]
    async fn rerun_reports_the_change_in_test_counts_without_using_another_commands_baseline() {
        let failing = "test result: FAILED. 4 passed; 1 failed; 0 ignored";
        let passing = "test result: ok. 5 passed; 0 failed; 0 ignored";
        let (suite, _) = suite_running(vec![
            exec_full(failing, "", 1, false, false, false),
            exec_full(passing, "", 0, false, false, false),
            exec_full(passing, "", 0, false, false, false),
        ]);
        let args = json!({"command": "cargo test"});
        let first = run_cmd(&suite, args.clone()).await;
        assert!(!sent(&first).contains("Test counts ·"));
        let other = run_cmd(&suite, json!({"command": "cargo test --lib"})).await;
        assert!(!sent(&other).contains("Test counts ·"));
        let fixed = run_cmd(&suite, args).await;
        assert!(sent(&fixed).contains("Test counts · 4 → 5 passed, 1 → 0 failed"));
    }

    #[tokio::test]
    async fn a_repeated_command_with_the_same_output_is_answered_as_the_same() {
        let log = log_lines(60, None, "");
        let (suite, _) = suite_running(vec![
            exec_full(&log, "", 0, false, false, false),
            exec_full(&log, "", 0, false, false, false),
        ]);
        let first = run_cmd(&suite, json!({"command": "cargo test"})).await;
        assert!(first.model_text.is_none() && first.baseline_full.is_none());
        let second = run_cmd(&suite, json!({"command": "cargo test"})).await;
        assert_eq!(
            sent(&second),
            "same output as the previous run of this command (exit 0, 60 lines)\n(full output: run with \"full\": true)"
        );
        // History and the baseline keep the full output.
        assert_eq!(second.content, first.content);
        assert_eq!(second.baseline_full.map(|b| b.0), Some(first.content.chars().count()));
        assert!(!second.is_error);
    }

    #[tokio::test]
    async fn a_small_change_in_a_long_output_shows_exactly_the_changed_lines() {
        let (suite, _) = suite_running(vec![
            exec_full(&log_lines(80, None, ""), "", 0, false, false, false),
            exec_full(&log_lines(80, Some(40), ""), "", 0, false, false, false),
        ]);
        run_cmd(&suite, json!({"command": "cargo test"})).await;
        let second = run_cmd(&suite, json!({"command": "cargo test"})).await;
        let text = sent(&second);
        assert_eq!(
            text,
            "2 lines changed of 80 since the previous run\n\
             stdout:\n\
             @@ -38,5 +38,5 @@\n \
             test case_038 ... ok\n \
             test case_039 ... ok\n\
             -test case_040 ... ok\n\
             +test case_040 ... FAILED\n \
             test case_041 ... ok\n \
             test case_042 ... ok\n\
             (full output: run with \"full\": true)"
        );
        assert!(second.content.contains("test case_001 ... ok"), "full output archived");
    }

    #[tokio::test]
    async fn an_exit_code_change_is_part_of_the_delta() {
        let log = log_lines(60, None, "");
        let (suite, _) = suite_running(vec![
            exec_full(&log, "", 0, false, false, false),
            exec_full(&log, "", 101, false, false, false),
        ]);
        run_cmd(&suite, json!({"command": "cargo test"})).await;
        let second = run_cmd(&suite, json!({"command": "cargo test"})).await;
        assert!(
            sent(&second).starts_with("0 lines changed of 60 since the previous run; exit code 0 -> 101"),
            "{}",
            sent(&second)
        );
        assert!(second.is_error);
    }

    #[tokio::test]
    async fn timing_only_differences_count_as_the_same() {
        let (suite, _) = suite_running(vec![
            exec_full(&log_lines(60, None, "test result: ok. finished in 0.42s\n"), "", 0, false, false, false),
            exec_full(&log_lines(60, None, "test result: ok. finished in 1.97s\n"), "", 0, false, false, false),
        ]);
        run_cmd(&suite, json!({"command": "cargo test"})).await;
        let second = run_cmd(&suite, json!({"command": "cargo test"})).await;
        assert!(sent(&second).starts_with("same output as the previous run"), "{}", sent(&second));
    }

    #[tokio::test]
    async fn a_rebase_between_runs_gives_the_full_output() {
        let log = log_lines(60, None, "");
        let (suite, _) = suite_running(vec![
            exec_full(&log, "", 0, false, false, false),
            exec_full(&log, "", 0, false, false, false),
            exec_full(&log, "", 0, false, false, false),
        ]);
        run_cmd(&suite, json!({"command": "cargo test"})).await;
        suite.diff_tracker().lock().unwrap().bump_epoch();
        let after = run_cmd(&suite, json!({"command": "cargo test"})).await;
        assert!(after.model_text.is_none());
        // The run after the rebase is the new reference.
        let again = run_cmd(&suite, json!({"command": "cargo test"})).await;
        assert!(again.model_text.is_some());
    }

    #[tokio::test]
    async fn a_different_folder_mode_or_secret_set_gives_the_full_output() {
        let log = log_lines(60, None, "");
        let (suite, _) = suite_running(vec![
            exec_full(&log, "", 0, false, false, false),
            exec_full(&log, "", 0, false, false, false),
            exec_full(&log, "", 0, false, false, false),
            exec_full(&log, "", 0, false, false, false),
            exec_full(&log, "", 0, false, false, false),
        ]);
        run_cmd(&suite, json!({"command": "cargo test"})).await;
        let other_cwd = run_cmd(&suite, json!({"command": "cargo test", "cwd": "sub"})).await;
        assert!(other_cwd.model_text.is_none());
        let other_mode = run_cmd(&suite, json!({"command": "cargo test", "needs": "network"})).await;
        assert!(other_mode.model_text.is_none());
        let secrets = run_cmd(&suite, json!({"command": "cargo test", "secrets": ["TOKEN"]})).await;
        assert!(secrets.model_text.is_none());
        // Back in the first place, the first run is still the reference.
        let back = run_cmd(&suite, json!({"command": "  cargo test\n"})).await;
        assert!(back.model_text.is_some());
    }

    #[tokio::test]
    async fn bash_full_true_is_an_explicit_request_and_passes_the_budget_elision() {
        let log = log_lines(600, None, ""); // ~12.6 KB
        assert!(log.len() > 9_000);
        let (suite, _) = suite_running(vec![
            exec_full(&log, "", 0, false, false, false),
            exec_full(&log, "", 0, false, false, false),
        ]);
        let cfg = agd_core::elision::ElisionConfig::budget(8_000, 30_000);
        let d = crate::engine::ToolDispatcher::new(
            crate::engine::ToolRegistry::new(),
            PolicyConfig::default_personal(),
            agd_core::redact::SecretRedactor::new(&[]),
            cfg,
        );
        let forced = run_cmd(&suite, json!({"command": "cargo test", "full": true})).await;
        assert!(forced.explicit_request);
        let (out, _) = d.elide_for_model(TOOL_BASH, &forced, &forced.content);
        assert!(!out.was_elided && out.content == forced.content);
        let plain = run_cmd(&suite, json!({"command": "cargo test --lib"})).await;
        assert!(!plain.explicit_request);
        assert!(d.elide_for_model(TOOL_BASH, &plain, &plain.content).0.was_elided);
    }

    #[tokio::test]
    async fn full_true_bypasses_the_delta_and_becomes_the_reference() {
        let log = log_lines(60, None, "");
        let (suite, _) = suite_running(vec![
            exec_full(&log, "", 0, false, false, false),
            exec_full(&log, "", 0, false, false, false),
            exec_full(&log, "", 0, false, false, false),
        ]);
        run_cmd(&suite, json!({"command": "cargo test"})).await;
        let forced = run_cmd(&suite, json!({"command": "cargo test", "full": true})).await;
        assert!(forced.model_text.is_none() && forced.baseline_full.is_none());
        assert!(forced.content.contains("test case_001 ... ok"));
        let next = run_cmd(&suite, json!({"command": "cargo test"})).await;
        assert!(next.model_text.is_some());
    }

    #[tokio::test]
    async fn an_unclean_earlier_run_gives_the_full_output() {
        let log = log_lines(60, None, "");
        for (truncated, timed_out, cancelled) in [(true, false, false), (false, true, false), (false, false, true)] {
            let (suite, _) = suite_running(vec![
                exec_full(&log, "", 0, false, false, false),
                exec_full(&log, "", 0, truncated, timed_out, cancelled),
                exec_full(&log, "", 0, false, false, false),
                exec_full(&log, "", 0, false, false, false),
            ]);
            run_cmd(&suite, json!({"command": "cargo test"})).await;
            // The unclean run itself is never a delta ...
            let unclean = run_cmd(&suite, json!({"command": "cargo test"})).await;
            assert!(unclean.model_text.is_none(), "{truncated} {timed_out} {cancelled}");
            // ... and the run after it has no reference.
            let after = run_cmd(&suite, json!({"command": "cargo test"})).await;
            assert!(after.model_text.is_none(), "{truncated} {timed_out} {cancelled}");
            let then = run_cmd(&suite, json!({"command": "cargo test"})).await;
            assert!(then.model_text.is_some(), "{truncated} {timed_out} {cancelled}");
        }
    }

    #[tokio::test]
    async fn small_outputs_and_large_deltas_and_other_principals_get_the_full_output() {
        let (suite, _) = suite_running(vec![
            exec_full("a\nb\nc\n", "", 0, false, false, false),
            exec_full("a\nb\nc\n", "", 0, false, false, false),
            exec_full(&log_lines(60, None, ""), "", 0, false, false, false),
            exec_full(&log_lines(60, Some(1), "").replace("ok", "FAILED"), "", 0, false, false, false),
            exec_full(&log_lines(60, None, ""), "", 0, false, false, false),
            exec_full(&log_lines(60, None, ""), "", 0, false, false, false),
        ]);
        run_cmd(&suite, json!({"command": "ls"})).await;
        let small = run_cmd(&suite, json!({"command": "ls"})).await;
        assert!(small.model_text.is_none(), "under 1 kB");
        run_cmd(&suite, json!({"command": "big"})).await;
        let large = run_cmd(&suite, json!({"command": "big"})).await;
        assert!(large.model_text.is_none(), "a delta over 60% of the output is not worth it");
        let sub_ctx = ToolExecutionContext {
            principal: Principal::Subagent("explore".into()),
            ..ctx()
        };
        let a = suite.execute(TOOL_BASH, json!({"command": "other"}), &sub_ctx).await.unwrap();
        let b = suite.execute(TOOL_BASH, json!({"command": "other"}), &sub_ctx).await.unwrap();
        assert!(a.model_text.is_none() && b.model_text.is_none(), "a subagent has its own context");
    }

    #[tokio::test]
    async fn the_mask_hides_noise_but_the_lines_shown_are_the_real_ones() {
        let noisy = |t: &str, pid: u32| {
            let mut s = log_lines(60, None, "");
            s.push_str(&format!("started pid {pid} at {t} in /tmp/.tmpAb{pid}Cd/x\n"));
            s
        };
        let (suite, _) = suite_running(vec![
            exec_full(&noisy("10:00:01", 4001), "", 0, false, false, false),
            exec_full(&noisy("10:07:59", 4999), "", 0, false, false, false),
        ]);
        run_cmd(&suite, json!({"command": "run"})).await;
        let second = run_cmd(&suite, json!({"command": "run"})).await;
        assert!(sent(&second).starts_with("same output"), "{}", sent(&second));
    }

    #[tokio::test]
    async fn verify_cmd_repeats_are_answered_as_deltas_and_the_edit_keeps_its_own_text() {
        let (suite, _) = suite_running(vec![
            exec_full(&log_lines(80, None, ""), "", 0, false, false, false),
            exec_full(&log_lines(80, Some(10), ""), "", 0, false, false, false),
        ]);
        let write = |content: &str| {
            json!({ "path": "notes/out.txt", "content": content, "verify_cmd": "cargo test" })
        };
        let first = suite.execute(TOOL_FS_WRITE, write("one\n"), &ctx()).await.unwrap();
        assert!(first.model_text.is_none());
        assert!(first.content.contains("[verify_cmd exit=0]\n"));
        let second = suite.execute(TOOL_FS_WRITE, write("two\n"), &ctx()).await.unwrap();
        let text = sent(&second);
        assert!(text.starts_with("wrote notes/out.txt (4 bytes, 1 lines)\n[verify_cmd exit=0]\n2 lines changed of 80 since the previous run\nstdout:\n@@ -8,5 +8,5 @@"), "{text}");
        assert!(text.contains("+test case_010 ... FAILED"));
        // The archived text has the verify output in full (as before).
        assert!(second.content.contains("test case_001 ... ok") || second.content.contains("omitted"), "{}", second.content);
        assert!(second.baseline_full.is_some());
    }

    #[tokio::test]
    async fn a_delta_answer_goes_through_the_dispatcher_with_history_in_full_and_telemetry_sizes() {
        use crate::engine::ToolDispatcher;
        let log = log_lines(120, None, "");
        let changed = log_lines(120, Some(60), "");
        let (suite, _) = suite_running(vec![
            exec_full(&log, "", 0, false, false, false),
            exec_full(&changed, "", 1, false, false, false),
        ]);
        let mut registry = ToolRegistry::new();
        suite.register_into(&mut registry);
        let policy = PolicyConfig::from_toml(
            r#"
            [[rules]]
            principal = "*"
            tool = "*"
            target = "*"
            categories = ["host_shell"]
            verdict = "allow"
            "#,
        )
        .unwrap();
        let dispatcher = ToolDispatcher::new(
            registry,
            policy,
            agd_core::redact::SecretRedactor::new(&[]),
            ElisionConfig::default(),
        );
        let mut backend = InMemoryBackend::new();
        let (mut receipt_seq, mut tool_seq) = (1u64, 1u64);
        let mut results = Vec::new();
        for id in ["c1", "c2"] {
            let call = agd_core::schema::ToolCall {
                id: id.into(),
                name: TOOL_BASH.into(),
                arguments: json!({"command": "cargo test"}),
                malformed: None,
                repaired: false,
            };
            let out = dispatcher
                .dispatch_call(
                    &mut backend,
                    &ShardId::Continuum,
                    &Principal::Continuum,
                    None,
                    TaintLevel::TrustedUser,
                    1_000,
                    &mut receipt_seq,
                    &mut tool_seq,
                    &call,
                )
                .await
                .unwrap();
            results.push(out);
        }
        let (first, second) = (&results[0], &results[1]);
        let a = first.raw_stats.unwrap();
        let b = second.raw_stats.unwrap();
        assert!(!a.delta_answer && a.baseline_full.is_none());
        assert!(b.delta_answer);
        // Raw size is the full output; what was kept is the delta; the baseline is the full text.
        assert!(b.chars > 2_000, "{}", b.chars);
        assert!(second.result.content.chars().count() < b.chars / 5, "{}", second.result.content);
        assert!(b.baseline_full.is_some_and(|(chars, _)| chars >= b.chars));
        assert!(second.result.content.contains("+test case_060 ... FAILED"));
        assert!(second.result.is_error);
        // The stored history of the second call holds the full output.
        let stored = backend
            .get(&ShardId::Continuum, "tools/00000000000000000002", &agd_core::schema::Prop::Raw)
            .unwrap()
            .expect("history entry");
        let stored = String::from_utf8(stored.value).unwrap();
        assert!(stored.contains("test case_001 ... ok") && stored.contains("test case_060 ... FAILED"), "{stored}");
        assert!(!stored.contains("lines changed of"));
    }

    #[tokio::test]
    async fn prehydrate_paths_goes_through_effector() {
        let rec = Arc::new(RecordingEffector::new(&[
            ("/ws/src/a.rs", "pub fn a() -> i32 { 1 }\n"),
            ("/ws/.env", "SECRET=1\n"),
        ]));
        let (suite, _backend) = suite_on(&rec);
        let policy = PolicyConfig::default_personal();
        let principal = Principal::Subagent("explore".to_string());
        let candidates = vec![
            "src/a.rs".to_string(),
            ".env".to_string(),
            "missing.rs".to_string(),
        ];

        let out = suite
            .prehydrate_paths(&candidates, &policy, &principal, TaintLevel::TrustedUser, 8_192)
            .await
            .expect("hydrates the readable file");
        assert!(out.contains("path=\"src/a.rs\""));
        assert!(!out.contains("SECRET"));
        // .env is refused before any request; the missing file is only stat'ed.
        assert_eq!(ops(&rec), vec!["stat", "read", "stat"]);
        assert!(
            rec.requests()
                .iter()
                .all(|r| !matches!(r, EffectRequest::FsRead { path, .. } if path.contains(".env")))
        );
    }

    #[tokio::test]
    async fn project_id_runs_git_through_effector() {
        let rec = Arc::new(RecordingEffector::new(&[]));
        rec.set_exec_handler(|_, _| exec_ok(".git\n"));
        let backend = SharedBackend::new(InMemoryBackend::new());
        let suite = BuiltInToolSuite::new("/ws", backend).with_effector(rec.clone());

        let id = suite.project_id().await;
        assert_eq!(id, blake3::hash(b"/ws/.git").to_hex().to_string());
        assert_eq!(ops(&rec), vec!["exec"]);
        let reqs = rec.requests();
        assert_eq!(argv_of(&reqs[0]), ["git", "rev-parse", "--git-common-dir"]);
        assert!(matches!(&reqs[0], EffectRequest::Exec { cwd, .. } if cwd == "/ws"));
        // Cached afterwards.
        assert_eq!(suite.project_id().await, id);
        assert_eq!(ops(&rec), vec!["exec"]);

        // Not a repository: falls back to hashing the host's workspace root.
        let rec2 = Arc::new(RecordingEffector::new(&[]));
        rec2.set_exec_handler(|_, _| EffectResponse::Exec {
            exit_code: Some(128),
            stdout: FileContent::Utf8(String::new()),
            stderr: FileContent::Utf8("fatal: not a git repository".into()),
            truncated: false,
            timed_out: false,
            cancelled: false,
            pgid: None,
        });
        let suite2 = BuiltInToolSuite::new("/ws", SharedBackend::new(InMemoryBackend::new()))
            .with_effector(rec2);
        assert_eq!(
            suite2.project_id().await,
            blake3::hash(b"/ws").to_hex().to_string()
        );
    }

    #[tokio::test]
    async fn tools_without_a_host_return_the_no_client_error() {
        let rec = Arc::new(RecordingEffector::new(&[("/ws/a.txt", "x\n")]).without_host());
        let (suite, _backend) = suite_on(&rec);
        let calls = [
            (TOOL_FS_READ, json!({ "path": "a.txt" })),
            (TOOL_FS_WRITE, json!({ "path": "a.txt", "content": "y" })),
            (
                TOOL_FS_EDIT_HASHLINE,
                json!({ "path": "a.txt", "edits": [{ "start_line": 1, "start_hash": "x", "replacement": "y" }] }),
            ),
            (
                TOOL_APPLY_PATCH,
                json!({ "patch": "--- a/a.txt\n+++ b/a.txt\n@@ -1 +1 @@\n-x\n+y\n" }),
            ),
            (TOOL_SEARCH_CODE, json!({ "pattern": "x" })),
            (TOOL_BASH, json!({ "command": "true" })),
        ];
        for (tool, args) in calls {
            let out = suite.execute(tool, args, &ctx()).await.unwrap();
            assert!(out.is_error, "{tool} should fail without a host");
            assert_eq!(
                out.content, "no client is attached to run tools on your machine",
                "{tool}"
            );
        }
        let policy = PolicyConfig::default_personal();
        let hydrated = suite
            .prehydrate_paths(
                &["a.txt".to_string()],
                &policy,
                &Principal::Continuum,
                TaintLevel::TrustedUser,
                8_192,
            )
            .await;
        assert!(hydrated.is_none());
        assert!(rec.requests().is_empty(), "no effect may be attempted");
        assert_eq!(rec.file("/ws/a.txt").as_deref(), Some("x\n"));
    }

    #[tokio::test]
    async fn switching_host_clears_residual_cache_and_diff_baselines() {
        let rec = Arc::new(RecordingEffector::new(&[("/ws/a.txt", "one\ntwo\n")]));
        let (suite, _backend) = suite_on(&rec);
        let tool_ctx = ctx();
        let read = || suite.execute(TOOL_FS_READ, json!({ "path": "a.txt" }), &tool_ctx);

        assert!(read().await.unwrap().content.starts_with("1:"));
        // Same host: the residual cache applies.
        assert!(
            read()
                .await
                .unwrap()
                .content
                .starts_with("[unchanged_residual]")
        );
        assert!(!suite.diff_tracker().lock().unwrap().tracked_paths().is_empty());

        let mut other = rec.default_host();
        other.host_id = "another-machine".to_string();
        rec.set_host(Some(other));
        // New host: cache and baselines were reset, so the file is rendered in full again.
        let again = read().await.unwrap();
        assert!(again.content.starts_with("1:"), "{}", again.content);
    }

    #[tokio::test]
    async fn fs_edit_hashline_schema_and_tolerant_anchors_work_with_legacy_fields() {
        let def = fs_edit_hashline_def();
        let items = &def.input_schema["properties"]["edits"]["items"];
        assert_eq!(items["properties"]["new"]["type"], json!("string"));
        assert_eq!(items["required"], json!(["new"]));
        assert!(items["properties"].get("op").is_none());
        assert!(items["properties"].get("start_line").is_none());

        assert_eq!(parse_line_anchor("14:4528").unwrap(), (14, "4528".into()));
        assert_eq!(parse_line_anchor("L14:4528").unwrap(), (14, "4528".into()));
        assert_eq!(parse_line_anchor("L14:L4528").unwrap(), (14, "4528".into()));
        assert!(
            parse_line_anchor("bad")
                .unwrap_err()
                .contains("14:4528..18:9abc")
        );

        let rec = Arc::new(RecordingEffector::new(&[("/ws/a.txt", "alpha\nbeta\ngamma\n")]));
        let (suite, _backend) = suite_on(&rec);
        let tool_ctx = ctx();
        let read_out = suite
            .execute(TOOL_FS_READ, json!({ "path": "a.txt" }), &tool_ctx)
            .await
            .unwrap();
        let second_hash = read_out
            .content
            .lines()
            .nth(1)
            .unwrap()
            .split(':')
            .nth(1)
            .unwrap()
            .split('|')
            .next()
            .unwrap()
            .trim()
            .to_string();

        // Tolerant `L2:L<hash>` compact span edit works.
        let compact_res = suite
            .execute(
                TOOL_FS_EDIT_HASHLINE,
                json!({
                    "path": "a.txt",
                    "edits": [{ "span": format!("L2:L{second_hash}"), "new": "BETA" }]
                }),
                &tool_ctx,
            )
            .await
            .unwrap();
        assert!(!compact_res.is_error, "{}", compact_res.content);
        assert_eq!(rec.file("/ws/a.txt").as_deref(), Some("alpha\nBETA\ngamma\n"));

        // Legacy `start_line` / `start_hash` / `replacement` edit still executes cleanly.
        let read_out2 = suite
            .execute(TOOL_FS_READ, json!({ "path": "a.txt" }), &tool_ctx)
            .await
            .unwrap();
        let third_hash = read_out2
            .content
            .lines()
            .nth(2)
            .unwrap()
            .split(':')
            .nth(1)
            .unwrap()
            .split('|')
            .next()
            .unwrap()
            .trim()
            .to_string();
        let legacy_res = suite
            .execute(
                TOOL_FS_EDIT_HASHLINE,
                json!({
                    "path": "a.txt",
                    "edits": [{ "start_line": 3, "start_hash": third_hash, "replacement": "GAMMA" }]
                }),
                &tool_ctx,
            )
            .await
            .unwrap();
        assert!(!legacy_res.is_error, "{}", legacy_res.content);
        assert_eq!(rec.file("/ws/a.txt").as_deref(), Some("alpha\nBETA\nGAMMA\n"));
    }

    #[tokio::test]
    async fn symbol_scoped_fs_read_and_compact_grouped_search_code() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path();
        std::fs::create_dir_all(ws.join("src")).unwrap();
        let mut src = String::from("// header\n");
        for i in 0..170 {
            src.push_str(&format!("fn filler_{i:03}() {{ let _x = {i}; }}\n"));
        }
        src.push_str("/// Target doc\n#[inline]\npub fn target_helper(x: i32) -> i32 {\n    x + 1\n}\n");
        std::fs::write(ws.join("src/big.rs"), &src).unwrap();

        let backend = SharedBackend::new(InMemoryBackend::new());
        let suite = Arc::new(BuiltInToolSuite::new(ws, backend));
        let ctx = ToolExecutionContext {
            principal: Principal::Continuum,
            taint: TaintLevel::TrustedUser,
            sandbox: None,
            tool_call_id: "tc-sym".to_string(),
            approval: None,
        };

        let res = suite
            .execute(
                TOOL_FS_READ,
                json!({ "path": "src/big.rs", "symbol": "target_helper" }),
                &ctx,
            )
            .await
            .unwrap();
        assert!(!res.is_error, "{}", res.content);
        assert!(res.content.contains("Target doc"), "{}", res.content);
        assert!(res.content.contains("pub fn target_helper"), "{}", res.content);
        assert!(!res.content.contains("filler_001"), "should skip unrelated lines");
        assert!(!res.content.contains("[auto_fold_index"), "symbol read must not fold");

        let pre = suite
            .prehydrate_symbols_and_frames(
                "Please fix target_helper bug",
                &PolicyConfig::default_personal(),
                &Principal::Continuum,
                TaintLevel::LocalRepo,
                4_096,
            )
            .await
            .expect("should prehydrate target_helper");
        assert!(pre.contains("<pre_hydrated_symbols>"), "{pre}");
        assert!(pre.contains("pub fn target_helper"), "{pre}");

        // Compact grouped search_code activates for >12 matches.
        let search_res = suite
            .execute(
                TOOL_SEARCH_CODE,
                json!({ "pattern": "filler_", "max_matches": 20 }),
                &ctx,
            )
            .await
            .unwrap();
        assert!(!search_res.is_error, "{}", search_res.content);
        assert!(search_res.content.contains("== src/big.rs =="), "{}", search_res.content);
        assert!(search_res.content.contains("L2: fn filler_000"), "{}", search_res.content);
    }

    #[tokio::test]
    async fn multi_file_fs_edit_hashline_applies_batch_and_runs_verify_once() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path();
        std::fs::create_dir_all(ws.join("src")).unwrap();
        std::fs::write(ws.join("src/a.rs"), "pub fn a() -> u32 { 1 }\n").unwrap();
        std::fs::write(ws.join("src/b.rs"), "pub fn b() -> u32 { 2 }\n").unwrap();

        let backend = SharedBackend::new(InMemoryBackend::new());
        let suite = Arc::new(
            BuiltInToolSuite::new(ws, backend).with_elision(ElisionConfig::local_compact()),
        );
        let ctx = ToolExecutionContext {
            principal: Principal::Continuum,
            taint: TaintLevel::TrustedUser,
            sandbox: None,
            tool_call_id: "tc-batch".to_string(),
            approval: None,
        };
        let ra = suite
            .execute(TOOL_FS_READ, json!({ "path": "src/a.rs" }), &ctx)
            .await
            .unwrap();
        assert!(
            ra.content.starts_with(&format!("1:{}|", agd_core::edit::line_hash_short("pub fn a() -> u32 { 1 }"))),
            "expected 2-hex compact hashline under local_compact: {}",
            ra.content
        );
        let ha = agd_core::edit::line_hash_short("pub fn a() -> u32 { 1 }");
        let hb = agd_core::edit::line_hash_short("pub fn b() -> u32 { 2 }");
        let edit_res = suite
            .execute(
                TOOL_FS_EDIT_HASHLINE,
                json!({
                    "files": [
                        { "path": "src/a.rs", "edits": [{ "span": format!("1:{ha}"), "new": "pub fn a() -> u32 { 10 }" }] },
                        { "path": "src/b.rs", "edits": [{ "span": format!("1:{hb}"), "new": "pub fn b() -> u32 { 20 }" }] }
                    ],
                    "verify_cmd": "echo BATCH_OK"
                }),
                &ctx,
            )
            .await
            .unwrap();
        assert!(!edit_res.is_error, "{}", edit_res.content);
        assert!(edit_res.content.contains("src/a.rs"));
        assert!(edit_res.content.contains("src/b.rs"));
        assert!(edit_res.content.contains("[verify_cmd exit=0]"));
        assert!(edit_res.content.contains("BATCH_OK"));
        assert_eq!(
            std::fs::read_to_string(ws.join("src/a.rs")).unwrap(),
            "pub fn a() -> u32 { 10 }\n"
        );
        assert_eq!(
            std::fs::read_to_string(ws.join("src/b.rs")).unwrap(),
            "pub fn b() -> u32 { 20 }\n"
        );
    }

    #[tokio::test]
    async fn prehydrate_qualified_type_method_extracts_only_target_method() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path();
        std::fs::create_dir_all(ws.join("src")).unwrap();
        std::fs::write(
            ws.join("src/cache.rs"),
            "pub struct LruPinCache { cap: usize }\nimpl LruPinCache {\n    pub fn new(cap: usize) -> Self { Self { cap } }\n    pub fn insert(&mut self, k: &str) {\n        let _ = k;\n    }\n    pub fn len(&self) -> usize { self.cap }\n}\n",
        )
        .unwrap();
        let backend = SharedBackend::new(InMemoryBackend::new());
        let suite = Arc::new(
            BuiltInToolSuite::new(ws, backend).with_elision(ElisionConfig::local_compact()),
        );
        let pre = suite
            .prehydrate_symbols_and_frames(
                "Fix bug in LruPinCache::insert",
                &PolicyConfig::default_personal(),
                &Principal::Continuum,
                TaintLevel::LocalRepo,
                4_096,
            )
            .await
            .expect("should prehydrate LruPinCache::insert");
        assert!(pre.contains("[method: LruPinCache::insert @ src/cache.rs:"), "{pre}");
        assert!(pre.contains("pub fn insert"), "{pre}");
        assert!(!pre.contains("pub fn new"), "must skip sibling method new: {pre}");
        assert!(!pre.contains("pub fn len"), "must skip sibling method len: {pre}");
    }

    #[tokio::test]
    async fn prehydrate_injects_aessence_fault_slice_on_failing_test_prompt() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path();
        std::fs::create_dir_all(ws.join("src")).unwrap();
        std::fs::write(
            ws.join("src/parser.rs"),
            "pub fn parse_limit(raw: &str) -> Option<usize> {\n    let val: usize = raw.trim().parse().ok()?;\n    if val <= 1024 { Some(val) } else { None }\n}\n\n#[test]\nfn test_parse_limit_rejects_zero() {\n    assert_eq!(parse_limit(\"0\"), None);\n}\n",
        )
        .unwrap();
        std::fs::write(
            ws.join("src/cache.rs"),
            "pub struct LruPinCache { cap: usize }\nimpl LruPinCache {\n    pub fn evict(&mut self) {\n        if self.cap == 0 { return; }\n    }\n}\n",
        )
        .unwrap();
        let backend = SharedBackend::new(InMemoryBackend::new());
        let suite = Arc::new(
            BuiltInToolSuite::new(ws, backend).with_elision(ElisionConfig::local_compact()),
        );
        let pre = suite
            .prehydrate_symbols_and_frames(
                "test test_parse_limit_rejects_zero ... FAILED\nassertion left == right failed: Some(0) != None",
                &PolicyConfig::default_personal(),
                &Principal::Continuum,
                TaintLevel::LocalRepo,
                4_096,
            )
            .await
            .expect("should inject aessence_fault_slice");
        assert!(pre.contains("<aessence_fault_slice>"), "{pre}");
        assert!(pre.contains("parse_limit"), "{pre}");
    }
}
