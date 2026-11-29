//! Antigravity CLI (`agy`) headless streaming NDJSON dialect.
//!
//! Invokes the official `agy` binary in an empty sandboxed working directory via
//! `--input-format stream-json --output-format stream-json --print=` without touching
//! or scraping credentials, while preserving deterministic Tier 0 -> Tier 1 -> Tier 2
//! prompt prefix ordering for server-side implicit prefix caching.

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use agd_core::edit::FileFingerprint;
use agd_core::pricing::UsageReport;
use agd_core::resolve::{PromptPlan, SystemBlock};
use agd_core::schema::{ContentBlock, MessageRole, ToolCall, ToolDef, canonical_json_bytes};
use agd_core::wire::WireMessage;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::Mutex;

use crate::types::{
    DialectResponse, GenerateOptions, HttpRequest, HttpTransport, ProviderDialect, ProviderError,
    ProviderFuture, Result, StopReason, StreamEvent, elapsed_ms,
};

const OPEN_TOOL_TAG: &str = "<agd_tool_call>";
const CLOSE_TOOL_TAG: &str = "</agd_tool_call>";
/// Opening tag for a conditional turn-completion summary attached to a verified tool batch.
pub const OPEN_COMMIT_TAG: &str = "<agd_commit_if_ok>";
/// Closing tag for a conditional turn-completion summary attached to a verified tool batch.
pub const CLOSE_COMMIT_TAG: &str = "</agd_commit_if_ok>";
const MAX_STDERR_BYTES: usize = 64 * 1024;
const CLEANUP_TIMEOUT: Duration = Duration::from_millis(60);

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Configuration for [`AgyCliDialect`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgyConfig {
    /// Path or binary name for the Antigravity CLI (default: `"agy"`).
    pub agy_bin: String,
    /// Pass `--sandbox` to `agy` so any accidental built-in tool probe is sandboxed (default: `true`).
    pub sandbox: bool,
    /// Automatically delete the ephemeral `agy` conversation via
    /// `agy conversations clean --yes <conversation_id>` after each call (default: `true`).
    pub clean_conversations: bool,
}

impl Default for AgyConfig {
    fn default() -> Self {
        Self {
            agy_bin: "agy".to_string(),
            sandbox: true,
            clean_conversations: true,
        }
    }
}

/// Locate the `agy` CLI binary either as an explicit path or on `PATH`.
pub fn find_agy_in_path(agy_bin: &str) -> Option<PathBuf> {
    let trimmed = agy_bin.trim();
    if trimmed.is_empty() {
        return None;
    }

    if trimmed.contains('/') {
        let candidate = PathBuf::from(trimmed);
        return is_executable_file(&candidate).then_some(candidate);
    }

    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(trimmed);
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
    }
    None
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

const MAX_RESIDENT_SESSIONS: usize = 2;

/// Provider dialect backed by the headless `agy` streaming NDJSON protocol.
#[derive(Clone)]
pub struct AgyCliDialect {
    config: AgyConfig,
    persistent_session: bool,
    sessions: Arc<Mutex<Vec<ResidentAgySession>>>,
}

impl std::fmt::Debug for AgyCliDialect {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AgyCliDialect")
            .field("config", &self.config)
            .field("persistent_session", &self.persistent_session)
            .finish_non_exhaustive()
    }
}

impl Default for AgyCliDialect {
    fn default() -> Self {
        Self::new(AgyConfig::default())
    }
}

impl AgyCliDialect {
    /// Construct a new [`AgyCliDialect`] from `config` with persistent sessions enabled by default.
    pub fn new(config: AgyConfig) -> Self {
        Self {
            config,
            persistent_session: true,
            sessions: Arc::new(Mutex::new(Vec::with_capacity(MAX_RESIDENT_SESSIONS))),
        }
    }

    /// Enable or disable keeping a resident `agy` subprocess warm across turns.
    pub fn with_persistent_session(mut self, enabled: bool) -> Self {
        self.persistent_session = enabled;
        self
    }

    /// Inspect the active [`AgyConfig`].
    pub fn config(&self) -> &AgyConfig {
        &self.config
    }
}

/// Render a prefix-stable prompt envelope with deterministic Tier 0 -> Tier 1 -> Tier 2 ordering.
pub fn render_agy_prompt_envelope(plan: &PromptPlan) -> String {
    let mut out = String::with_capacity(4096);
    render_header_prefix(&plan.system_blocks, &plan.tools, &mut out);
    out.push('\n');
    append_conversation_history(&plan.messages, &mut out);
    out
}

fn render_conversation_history(messages: &[WireMessage]) -> String {
    let mut out = String::with_capacity(1024);
    append_conversation_history(messages, &mut out);
    out
}

fn append_conversation_history(messages: &[WireMessage], out: &mut String) {
    out.push_str("<conversation_history>\n");
    render_messages(messages, out);
    out.push_str("</conversation_history>");
}

fn render_header_prefix(system_blocks: &[SystemBlock], tools: &[ToolDef], out: &mut String) {
    out.push_str(
        "[HARNESS_PROTOCOL]\n\
         You are the stateless LLM inference engine for agathodaemon. NEVER invoke Antigravity built-in tools; your cwd is an empty sandbox.\n\
         To execute tools, emit <agd_tool_call>{\"id\":\"c1\",\"name\":\"<tool>\",\"arguments\":{...}}</agd_tool_call> blocks (ONLY tools from <available_agd_tools>) and stop.\n\
         ZERO-PROSE RULE: On tool-calling steps, output ZERO prose before, between, or after tags — start character 0 with <agd_tool_call>. If <pre_hydrated_files> already gives L:hash lines for a file, edit it directly with fs_edit_hashline (using compact {\"span\":\"L:hash\",\"new\":\"...\"} and verify_cmd) without calling fs_read first.\n\
         BATCHING RULE & CONDITIONAL YIELD: Batch all independent calls in ONE response. When a batch of verified edits (with verify_cmd) and/or shard_write will finish the user's request if verify_cmd exits 0, append <agd_commit_if_ok>concise 1-2 sentence summary</agd_commit_if_ok> right after the <agd_tool_call> blocks; agathodaemon commits it immediately on exit 0 (saving a round-trip) or discards it if verify_cmd fails.\n\
         Otherwise reply concisely without tags.\n\n",
    );

    out.push_str("<system_instructions>\n");
    for (idx, block) in system_blocks.iter().enumerate() {
        if idx > 0 {
            out.push_str("\n\n");
        }
        out.push_str(&block.text);
    }
    out.push_str("\n</system_instructions>\n");

    if !tools.is_empty() {
        out.push_str("\n<available_agd_tools>\n");
        for (idx, tool) in tools.iter().enumerate() {
            if idx > 0 {
                out.push('\n');
            }
            out.push_str(&format_tool_signature(tool));
        }
        out.push_str("\n</available_agd_tools>\n");
    }
}

fn format_tool_signature(tool: &ToolDef) -> String {
    let mut params_rendered = Vec::new();
    if let Value::Object(schema) = &tool.input_schema {
        let required: BTreeSet<&str> = schema
            .get("required")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();

        if let Some(Value::Object(props)) = schema.get("properties") {
            let mut keys: Vec<&String> = props.keys().collect();
            keys.sort_by_key(|k| (!required.contains(k.as_str()), k.as_str()));
            for key in keys {
                let ty = props[key]
                    .get("type")
                    .and_then(Value::as_str)
                    .unwrap_or("any");
                if required.contains(key.as_str()) {
                    params_rendered.push(format!("{key}: {ty}"));
                } else {
                    params_rendered.push(format!("{key}?: {ty}"));
                }
            }
        }
    }

    let desc = tool
        .description
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let params = params_rendered.join(", ");
    if desc.is_empty() {
        format!("- {}({params})", tool.name)
    } else {
        format!("- {}({params}) — {desc}", tool.name)
    }
}

fn render_messages(messages: &[WireMessage], out: &mut String) {
    for msg in messages {
        match msg.role {
            MessageRole::User => render_user_blocks(&msg.blocks, out),
            MessageRole::Assistant => render_assistant_blocks(&msg.blocks, out),
            MessageRole::System => {
                for block in &msg.blocks {
                    if let ContentBlock::Text { text } = block {
                        let _ = writeln!(out, "<system>\n{text}\n</system>");
                    }
                }
            }
            MessageRole::Tool => {
                for block in &msg.blocks {
                    if let ContentBlock::ToolResult(tr) = block {
                        let _ = writeln!(
                            out,
                            "<agd_tool_result id=\"{}\" is_error=\"{}\">\n{}\n</agd_tool_result>",
                            tr.tool_call_id, tr.is_error, tr.content
                        );
                    }
                }
            }
        }
    }
}

fn render_user_blocks(blocks: &[ContentBlock], out: &mut String) {
    for block in blocks {
        match block {
            ContentBlock::Text { text } => {
                let _ = writeln!(out, "<user>\n{text}\n</user>");
            }
            ContentBlock::ToolResult(tr) => {
                let _ = writeln!(
                    out,
                    "<agd_tool_result id=\"{}\" is_error=\"{}\">\n{}\n</agd_tool_result>",
                    tr.tool_call_id, tr.is_error, tr.content
                );
            }
            ContentBlock::Image(_) => {
                out.push_str("<user>\n[image attachment omitted on CLI text bridge]\n</user>\n");
            }
            ContentBlock::Reasoning(_) | ContentBlock::ToolUse(_) => {}
        }
    }
}

fn render_assistant_blocks(blocks: &[ContentBlock], out: &mut String) {
    let mut rendered = String::new();
    for block in blocks {
        match block {
            ContentBlock::Text { text } => {
                let trimmed = text.trim();
                if trimmed.starts_with(OPEN_COMMIT_TAG) && trimmed.ends_with(CLOSE_COMMIT_TAG) {
                    continue;
                }
                if !text.is_empty() {
                    if !rendered.is_empty() {
                        rendered.push('\n');
                    }
                    rendered.push_str(text);
                }
            }
            ContentBlock::ToolUse(tc) => {
                if !rendered.is_empty() {
                    rendered.push('\n');
                }
                let args_json = String::from_utf8(canonical_json_bytes(&tc.arguments))
                    .unwrap_or_else(|_| "{}".to_string());
                let id_json = serde_json::to_string(&tc.id).unwrap_or_else(|_| "\"\"".to_string());
                let name_json =
                    serde_json::to_string(&tc.name).unwrap_or_else(|_| "\"\"".to_string());
                let _ = write!(
                    rendered,
                    "{OPEN_TOOL_TAG}{{\"id\":{id_json},\"name\":{name_json},\"arguments\":{args_json}}}{CLOSE_TOOL_TAG}"
                );
            }
            ContentBlock::Reasoning(_) | ContentBlock::ToolResult(_) | ContentBlock::Image(_) => {}
        }
    }

    if !rendered.is_empty() {
        let _ = writeln!(out, "<assistant>\n{rendered}\n</assistant>");
    }
}

/// Parse `<agd_tool_call>...</agd_tool_call>` blocks, `<agd_commit_if_ok>...</agd_commit_if_ok>` summaries, and surrounding prose into normalized blocks.
pub fn parse_agy_response_blocks(raw: &str) -> (Vec<ContentBlock>, StopReason) {
    let mut blocks = Vec::new();
    let mut saw_tool_use = false;
    let mut commit_summaries: Vec<String> = Vec::new();
    let mut next_call_idx: usize = 1;
    let mut cursor = 0;

    while cursor < raw.len() {
        let rest = &raw[cursor..];
        let next_tool = rest.find(OPEN_TOOL_TAG).map(|idx| (idx, false));
        let next_commit = rest.find(OPEN_COMMIT_TAG).map(|idx| (idx, true));
        let next = match (next_tool, next_commit) {
            (Some(t), Some(c)) => Some(if t.0 <= c.0 { t } else { c }),
            (Some(t), None) => Some(t),
            (None, Some(c)) => Some(c),
            (None, None) => None,
        };

        let Some((rel_start, is_commit)) = next else {
            push_trimmed_text(&mut blocks, rest);
            break;
        };

        let abs_start = cursor + rel_start;
        if is_commit {
            let after_open = abs_start + OPEN_COMMIT_TAG.len();
            let Some(rel_end) = raw[after_open..].find(CLOSE_COMMIT_TAG) else {
                push_trimmed_text(&mut blocks, &raw[cursor..abs_start]);
                cursor = after_open;
                continue;
            };

            push_trimmed_text(&mut blocks, &raw[cursor..abs_start]);
            let abs_end = after_open + rel_end;
            let trimmed_summary = raw[after_open..abs_end].trim();
            if !trimmed_summary.is_empty() {
                commit_summaries.push(trimmed_summary.to_string());
            }
            cursor = abs_end + CLOSE_COMMIT_TAG.len();
        } else {
            let after_open = abs_start + OPEN_TOOL_TAG.len();
            let Some(rel_end) = raw[after_open..].find(CLOSE_TOOL_TAG) else {
                push_trimmed_text(&mut blocks, rest);
                break;
            };

            let abs_end = after_open + rel_end;
            let inner = &raw[after_open..abs_end];

            if let Some(call) = parse_tool_call_payload(inner, next_call_idx) {
                push_trimmed_text(&mut blocks, &raw[cursor..abs_start]);
                next_call_idx += 1;
                saw_tool_use = true;
                blocks.push(ContentBlock::ToolUse(call));
            } else {
                let span_end = abs_end + CLOSE_TOOL_TAG.len();
                push_trimmed_text(&mut blocks, &raw[cursor..span_end]);
            }

            cursor = abs_end + CLOSE_TOOL_TAG.len();
        }
    }

    if !commit_summaries.is_empty() {
        let joined = commit_summaries.join("\n");
        if saw_tool_use {
            blocks.push(ContentBlock::Text {
                text: format!("{OPEN_COMMIT_TAG}{joined}{CLOSE_COMMIT_TAG}"),
            });
        } else {
            push_trimmed_text(&mut blocks, &joined);
        }
    }

    let stop_reason = if saw_tool_use {
        StopReason::ToolUse
    } else {
        StopReason::EndTurn
    };

    (blocks, stop_reason)
}

fn push_trimmed_text(blocks: &mut Vec<ContentBlock>, slice: &str) {
    let trimmed = slice.trim();
    if trimmed.is_empty() {
        return;
    }
    if let Some(ContentBlock::Text { text }) = blocks.last_mut() {
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str(trimmed);
    } else {
        blocks.push(ContentBlock::Text {
            text: trimmed.to_string(),
        });
    }
}

fn parse_tool_call_payload(inner: &str, fallback_index: usize) -> Option<ToolCall> {
    let cleaned = strip_optional_code_fence(inner);
    let Value::Object(obj) = serde_json::from_str::<Value>(cleaned).ok()? else {
        return None;
    };

    let name = obj
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?
        .to_string();

    let id = obj
        .get("id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format!("agy_call_{fallback_index}"));

    let arguments = match obj.get("arguments") {
        None | Some(Value::Null) => json!({}),
        Some(Value::String(s)) => match serde_json::from_str::<Value>(s) {
            Ok(Value::Object(parsed)) => Value::Object(parsed),
            _ => Value::String(s.clone()),
        },
        Some(other) => other.clone(),
    };

    Some(ToolCall {
        id,
        name,
        arguments,
    })
}

fn strip_optional_code_fence(raw: &str) -> &str {
    let mut s = raw.trim();
    if let Some(after_ticks) = s.strip_prefix("```") {
        if let Some(nl) = after_ticks.find('\n') {
            let after_header = &after_ticks[nl + 1..];
            if let Some(stripped) = after_header.trim_end().strip_suffix("```") {
                s = stripped.trim();
            } else {
                s = after_header.trim();
            }
        } else if let Some(stripped) = after_ticks.strip_suffix("```") {
            s = stripped.trim();
        }
    }
    s
}

/// Streaming filter holding back `<agd_tool_call>...</agd_tool_call>` and
/// `<agd_commit_if_ok>...</agd_commit_if_ok>` spans from live `TextDelta`.
#[derive(Debug, Default)]
struct StreamingTagFilter {
    active_close_tag: Option<&'static str>,
    buf: String,
}

impl StreamingTagFilter {
    fn push(&mut self, chunk: &str, emit: &mut impl FnMut(String)) {
        if chunk.is_empty() {
            return;
        }
        self.buf.push_str(chunk);

        loop {
            if let Some(close_tag) = self.active_close_tag {
                if let Some(idx) = self.buf.find(close_tag) {
                    self.buf.drain(..idx + close_tag.len());
                    self.active_close_tag = None;
                    continue;
                }
                let keep_from = self.buf.len().saturating_sub(close_tag.len() - 1);
                let mut boundary = keep_from;
                while boundary < self.buf.len() && !self.buf.is_char_boundary(boundary) {
                    boundary += 1;
                }
                if boundary > 0 {
                    self.buf.drain(..boundary);
                }
                break;
            } else if let Some((idx, open_tag, close_tag)) = [
                (OPEN_TOOL_TAG, CLOSE_TOOL_TAG),
                (OPEN_COMMIT_TAG, CLOSE_COMMIT_TAG),
            ]
            .into_iter()
            .filter_map(|(open, close)| self.buf.find(open).map(|idx| (idx, open, close)))
            .min_by_key(|(idx, _, _)| *idx)
            {
                if idx > 0 {
                    emit(self.buf[..idx].to_string());
                }
                self.buf.drain(..idx + open_tag.len());
                self.active_close_tag = Some(close_tag);
            } else if let Some(lt_pos) = self.buf.rfind('<') {
                let tail = &self.buf[lt_pos..];
                if OPEN_TOOL_TAG.starts_with(tail) || OPEN_COMMIT_TAG.starts_with(tail) {
                    if lt_pos > 0 {
                        emit(self.buf[..lt_pos].to_string());
                        self.buf.drain(..lt_pos);
                    }
                    break;
                }
                emit(std::mem::take(&mut self.buf));
                break;
            } else {
                if !self.buf.is_empty() {
                    emit(std::mem::take(&mut self.buf));
                }
                break;
            }
        }
    }

    fn finish(&mut self, emit: &mut impl FnMut(String)) {
        if self.active_close_tag.is_none() && !self.buf.is_empty() {
            emit(std::mem::take(&mut self.buf));
        }
        self.buf.clear();
    }
}

/// Ephemeral `0700` empty directory cleaned up automatically on drop.
struct SandboxTempDir {
    path: PathBuf,
}

impl SandboxTempDir {
    fn create() -> std::io::Result<Self> {
        let base = std::env::temp_dir();
        let pid = std::process::id();
        for _ in 0..64 {
            let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let candidate = base.join(format!("agd_agy_{pid}_{nanos}_{seq}"));
            match std::fs::create_dir(&candidate) {
                Ok(()) => {
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt;
                        std::fs::set_permissions(
                            &candidate,
                            std::fs::Permissions::from_mode(0o700),
                        )?;
                    }
                    return Ok(Self { path: candidate });
                }
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(err) => return Err(err),
            }
        }
        Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "failed to allocate unique sandbox temp directory",
        ))
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for SandboxTempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

struct ResidentAgySession {
    agy_bin: String,
    clean_conversations: bool,
    model: String,
    effort: Option<String>,
    tools_hash: [u8; 32],
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    stderr_task: Option<tokio::task::JoinHandle<String>>,
    _temp_dir: SandboxTempDir,
    conversation_id: String,
    synced_prefix_hash: [u8; 32],
    synced_msg_count: usize,
    prev_result_input_tokens: u64,
    prev_result_output_tokens: u64,
    prev_result_thinking_tokens: u64,
}

impl ResidentAgySession {
    async fn shutdown_and_clean(mut self) {
        let _ = self.stdin.shutdown().await;
        let _ = self.child.kill().await;
        let _ = self.child.wait().await;
        if let Some(task) = self.stderr_task.take() {
            task.abort();
        }
        let cid = std::mem::take(&mut self.conversation_id);
        cleanup_conversation(&self.agy_bin, self.clean_conversations, &cid).await;
    }

    async fn finish_and_collect_error(
        mut self,
        fallback_err: Option<ProviderError>,
    ) -> ProviderError {
        let _ = self.stdin.shutdown().await;
        let status = self.child.wait().await.ok();
        let stderr_text = match self.stderr_task.take() {
            Some(task) => task.await.unwrap_or_default(),
            None => String::new(),
        };
        let cid = std::mem::take(&mut self.conversation_id);
        cleanup_conversation(&self.agy_bin, self.clean_conversations, &cid).await;

        if let Some(err) = fallback_err {
            if stderr_text.is_empty() {
                return err;
            }
            return ProviderError::Transport(format!("{err}: {stderr_text}"));
        }
        if let Some(exit_status) = status
            && !exit_status.success()
        {
            let detail = if stderr_text.is_empty() {
                format!("exit status {exit_status}")
            } else {
                format!("exit status {exit_status}: {stderr_text}")
            };
            return ProviderError::Transport(format!("agy failed ({detail})"));
        }
        ProviderError::Transport("agy exited before emitting result".into())
    }
}

impl Drop for ResidentAgySession {
    fn drop(&mut self) {
        let _ = self.child.start_kill();
        if let Some(task) = self.stderr_task.take() {
            task.abort();
        }
        if self.clean_conversations
            && !self.conversation_id.is_empty()
            && let Ok(mut child) = std::process::Command::new(&self.agy_bin)
                .args(["conversations", "clean", "--yes", &self.conversation_id])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
        {
            let mut reaped = false;
            for attempt in 0..=6 {
                match child.try_wait() {
                    Ok(Some(_)) | Err(_) => {
                        reaped = true;
                        break;
                    }
                    Ok(None) if attempt < 6 => std::thread::sleep(Duration::from_millis(10)),
                    Ok(None) => {}
                }
            }
            if !reaped {
                std::thread::spawn(move || {
                    let _ = child.wait();
                });
            }
        }
    }
}

fn normalize_effort(effort: Option<&str>) -> Option<String> {
    effort
        .map(str::trim)
        .filter(|eff| matches!(*eff, "low" | "medium" | "high" | "xhigh" | "max"))
        .map(str::to_string)
}

fn compute_tools_hash(tools: &[ToolDef]) -> [u8; 32] {
    let mut rendered = String::new();
    for (idx, tool) in tools.iter().enumerate() {
        if idx > 0 {
            rendered.push('\n');
        }
        rendered.push_str(&format_tool_signature(tool));
    }
    let hex = FileFingerprint::from_bytes(rendered.as_bytes(), 0).blake3_hex;
    decode_hex_32(&hex)
}

fn compute_prefix_hash(
    system_blocks: &[SystemBlock],
    tools: &[ToolDef],
    messages: &[WireMessage],
) -> [u8; 32] {
    // Hash the exact rendered header + message prefix so rolling `cache_breakpoint` markers
    // (`BP3`) never invalidate a warm `agy` stream whose rendered text is unchanged.
    let mut rendered = String::with_capacity(4096);
    render_header_prefix(system_blocks, tools, &mut rendered);
    rendered.push_str("\n---AGD_MSG_BOUNDARY---\n");
    render_messages(messages, &mut rendered);
    let hex = FileFingerprint::from_bytes(rendered.as_bytes(), 0).blake3_hex;
    decode_hex_32(&hex)
}

fn decode_hex_32(hex: &str) -> [u8; 32] {
    let mut out = [0_u8; 32];
    let bytes = hex.as_bytes();
    for (idx, slot) in out.iter_mut().enumerate() {
        let hi = hex_nibble(bytes.get(idx * 2).copied().unwrap_or(b'0'));
        let lo = hex_nibble(bytes.get(idx * 2 + 1).copied().unwrap_or(b'0'));
        *slot = (hi << 4) | lo;
    }
    out
}

fn hex_nibble(b: u8) -> u8 {
    match b {
        b'0'..=b'9' => b - b'0',
        b'a'..=b'f' => b - b'a' + 10,
        b'A'..=b'F' => b - b'A' + 10,
        _ => 0,
    }
}

struct SpawnedAgy {
    temp_dir: SandboxTempDir,
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    stderr_task: tokio::task::JoinHandle<String>,
}

fn write_minimal_agent_profile(
    sandbox_root: &Path,
    header_markdown: &str,
) -> std::io::Result<()> {
    // Create an empty `.git` boundary so `agy` stops hierarchical customization discovery here.
    std::fs::create_dir_all(sandbox_root.join(".git"))?;
    let agents_dir = sandbox_root.join(".agents").join("agents");
    std::fs::create_dir_all(&agents_dir)?;

    let body = if header_markdown.trim().is_empty() {
        "You are a concise stateless inference engine.\n"
    } else {
        header_markdown
    };
    let content = format!(
        "---\n\
         name: agd-infer\n\
         description: Stateless inference engine for agathodaemon.\n\
         mainAgent: true\n\
         subagent: false\n\
         tools: []\n\
         skills: []\n\
         ---\n\
         {body}"
    );
    std::fs::write(agents_dir.join("agd-infer.md"), content)
}

fn spawn_agy_process(
    bin: &str,
    sandbox: bool,
    model: &str,
    effort: Option<&str>,
    header_markdown: &str,
) -> Result<SpawnedAgy> {
    let temp_dir = SandboxTempDir::create().map_err(|err| {
        ProviderError::Transport(format!("failed to create agy sandbox dir: {err}"))
    })?;
    write_minimal_agent_profile(temp_dir.path(), header_markdown).map_err(|err| {
        ProviderError::Transport(format!("failed to write agy agent profile: {err}"))
    })?;

    let mut cmd = Command::new(bin);
    cmd.current_dir(temp_dir.path())
        .arg("--disable-slash-commands");
    if sandbox {
        cmd.arg("--sandbox");
    }
    if let Some(eff) = effort {
        cmd.arg("--effort").arg(eff);
    }
    cmd.arg("--agent")
        .arg("agd-infer")
        .arg("--model")
        .arg(model)
        .arg("--input-format")
        .arg("stream-json")
        .arg("--output-format")
        .arg("stream-json")
        .arg("--print=")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .env("AGD_NO_HOOKS", "1");

    let mut child = cmd
        .spawn()
        .map_err(|err| ProviderError::Transport(format!("failed to spawn `{bin}`: {err}")))?;

    let stdin = child
        .stdin
        .take()
        .ok_or_else(|| ProviderError::Transport("missing agy stdin pipe".into()))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| ProviderError::Transport("missing agy stdout pipe".into()))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| ProviderError::Transport("missing agy stderr pipe".into()))?;
    let stderr_task = tokio::spawn(read_bounded_stderr(stderr));

    Ok(SpawnedAgy {
        temp_dir,
        child,
        stdin,
        stdout: BufReader::new(stdout),
        stderr_task,
    })
}

enum PersistentTurnOutcome {
    Success(Box<AgyStreamState>),
    ResultError(ProviderError),
    TimedOut,
    IoOrEof(Option<ProviderError>),
}

async fn run_persistent_turn(
    sess: &mut ResidentAgySession,
    content: &str,
    timeout_dur: Duration,
    on_event: &mut (dyn FnMut(StreamEvent) + Send),
) -> PersistentTurnOutcome {
    let mut state = AgyStreamState {
        conversation_id: sess.conversation_id.clone(),
        prev_result_input_tokens: sess.prev_result_input_tokens,
        prev_result_output_tokens: sess.prev_result_output_tokens,
        prev_result_thinking_tokens: sess.prev_result_thinking_tokens,
        ..AgyStreamState::default()
    };

    let mut input_line = match serde_json::to_string(&json!({
        "event": "user",
        "message": { "content": content }
    })) {
        Ok(s) => s,
        Err(err) => return PersistentTurnOutcome::IoOrEof(Some(err.into())),
    };
    input_line.push('\n');

    let io_outcome = tokio::time::timeout(timeout_dur, async {
        sess.stdin
            .write_all(input_line.as_bytes())
            .await
            .map_err(|err| ProviderError::Transport(format!("agy stdin write failed: {err}")))?;
        sess.stdin
            .flush()
            .await
            .map_err(|err| ProviderError::Transport(format!("agy stdin flush failed: {err}")))?;

        let mut line = String::new();
        loop {
            line.clear();
            let n = sess
                .stdout
                .read_line(&mut line)
                .await
                .map_err(|err| ProviderError::Transport(format!("failed reading agy stdout: {err}")))?;
            if n == 0 {
                break;
            }
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            state.handle_line(trimmed, on_event)?;
            if state.saw_result {
                break;
            }
        }
        Ok::<_, ProviderError>(())
    })
    .await;

    if !state.conversation_id.is_empty() {
        sess.conversation_id = state.conversation_id.clone();
    }

    let Ok(inner) = io_outcome else {
        return PersistentTurnOutcome::TimedOut;
    };

    if let Err(err) = inner {
        return PersistentTurnOutcome::IoOrEof(Some(err));
    }

    if let Some(err) = state.result_error {
        return PersistentTurnOutcome::ResultError(err);
    }

    if !state.saw_result {
        return PersistentTurnOutcome::IoOrEof(None);
    }

    state.tag_filter.finish(&mut |text| {
        if !text.is_empty() {
            on_event(StreamEvent::TextDelta { text });
        }
    });

    sess.prev_result_input_tokens = state.prev_result_input_tokens;
    sess.prev_result_output_tokens = state.prev_result_output_tokens;
    sess.prev_result_thinking_tokens = state.prev_result_thinking_tokens;

    PersistentTurnOutcome::Success(Box::new(state))
}

fn finalize_response(
    started: Instant,
    state: AgyStreamState,
    on_event: &mut (dyn FnMut(StreamEvent) + Send),
) -> DialectResponse {
    let (blocks, stop_reason) = parse_agy_response_blocks(&state.assembled_text);
    for block in &blocks {
        if let ContentBlock::ToolUse(call) = block {
            on_event(StreamEvent::ToolUseCompleted { call: call.clone() });
        }
    }

    let mut usage = state.usage;
    usage.latency_ms = elapsed_ms(started);

    on_event(StreamEvent::Usage { usage });
    on_event(StreamEvent::Finished {
        stop_reason: stop_reason.clone(),
    });

    DialectResponse {
        blocks,
        stop_reason,
        usage,
    }
}

impl ProviderDialect for AgyCliDialect {
    fn build_request(
        &self,
        model: &str,
        plan: &PromptPlan,
        opts: &GenerateOptions,
    ) -> Result<HttpRequest> {
        let model = model.trim();
        if model.is_empty() {
            return Err(ProviderError::InvalidConfig(
                "agy model must not be empty".into(),
            ));
        }
        let body = serde_json::to_vec(&json!({
            "event": "user",
            "message": {
                "content": render_agy_prompt_envelope(plan),
            }
        }))?;
        Ok(HttpRequest {
            url: format!("agy://{model}"),
            headers: Vec::new(),
            body,
            timeout_ms: opts.timeout_ms,
        })
    }

    fn generate<'a>(
        &'a self,
        transport: &'a dyn HttpTransport,
        model: &'a str,
        plan: &'a PromptPlan,
        opts: &'a GenerateOptions,
        on_event: &'a mut (dyn FnMut(StreamEvent) + Send),
    ) -> ProviderFuture<'a, Result<DialectResponse>> {
        let _ = transport;
        Box::pin(async move {
            let started = Instant::now();
            let bin = self.config.agy_bin.trim();
            if bin.is_empty() {
                return Err(ProviderError::InvalidConfig(
                    "agy_bin must not be empty".into(),
                ));
            }
            let model = model.trim();
            if model.is_empty() {
                return Err(ProviderError::InvalidConfig(
                    "agy model must not be empty".into(),
                ));
            }

            let effort = normalize_effort(opts.reasoning_effort.as_deref());
            let timeout_dur = Duration::from_millis(opts.timeout_ms.max(1_000));

            if !self.persistent_session {
                let drained: Vec<ResidentAgySession> = {
                    let mut guard = self.sessions.lock().await;
                    guard.drain(..).collect()
                };
                for old_sess in drained {
                    old_sess.shutdown_and_clean().await;
                }
                return run_oneshot_agy(
                    started,
                    bin,
                    self.config.sandbox,
                    self.config.clean_conversations,
                    model,
                    effort.as_deref(),
                    plan,
                    timeout_dur,
                    on_event,
                )
                .await;
            }

            let tools_hash = compute_tools_hash(&plan.tools);
            let mut dead_or_stale: Vec<ResidentAgySession> = Vec::new();
            let matched = {
                let mut guard = self.sessions.lock().await;
                let mut i = 0;
                while i < guard.len() {
                    if !matches!(guard[i].child.try_wait(), Ok(None)) {
                        dead_or_stale.push(guard.remove(i));
                    } else {
                        i += 1;
                    }
                }

                let mut found_idx = None;
                for (idx, sess) in guard.iter().enumerate().rev() {
                    if sess.model == model
                        && sess.effort == effort
                        && plan.messages.len() > sess.synced_msg_count
                        && compute_prefix_hash(
                            &plan.system_blocks,
                            &plan.tools,
                            &plan.messages[..sess.synced_msg_count],
                        ) == sess.synced_prefix_hash
                    {
                        found_idx = Some(idx);
                        break;
                    }
                }

                if let Some(idx) = found_idx {
                    Some(guard.remove(idx))
                } else {
                    // If an existing session shares the same toolset (e.g. Continuum rebase),
                    // retire it immediately while keeping any distinct subagent/Continuum slot warm.
                    if let Some(stale_idx) = guard.iter().position(|s| s.tools_hash == tools_hash) {
                        dead_or_stale.push(guard.remove(stale_idx));
                    } else if guard.len() >= MAX_RESIDENT_SESSIONS {
                        dead_or_stale.push(guard.remove(0));
                    }
                    None
                }
            };

            for old_sess in dead_or_stale {
                old_sess.shutdown_and_clean().await;
            }

            // Try reusing warm resident session for a delta turn (without holding the pool lock).
            if let Some(mut sess) = matched {
                let delta_start =
                    if plan.messages[sess.synced_msg_count].role == MessageRole::Assistant {
                        sess.synced_msg_count + 1
                    } else {
                        sess.synced_msg_count
                    };
                let mut delta_buf = String::new();
                render_messages(&plan.messages[delta_start..], &mut delta_buf);
                let delta_trimmed = delta_buf.trim_end_matches('\n');

                if !delta_trimmed.is_empty() {
                    match run_persistent_turn(&mut sess, delta_trimmed, timeout_dur, on_event).await
                    {
                        PersistentTurnOutcome::Success(state) => {
                            sess.synced_msg_count = plan.messages.len();
                            sess.synced_prefix_hash = compute_prefix_hash(
                                &plan.system_blocks,
                                &plan.tools,
                                &plan.messages,
                            );
                            let evicted = {
                                let mut guard = self.sessions.lock().await;
                                let ev = if guard.len() >= MAX_RESIDENT_SESSIONS {
                                    Some(guard.remove(0))
                                } else {
                                    None
                                };
                                guard.push(sess);
                                ev
                            };
                            if let Some(old_sess) = evicted {
                                old_sess.shutdown_and_clean().await;
                            }
                            return Ok(finalize_response(started, *state, on_event));
                        }
                        PersistentTurnOutcome::ResultError(err) => {
                            sess.shutdown_and_clean().await;
                            return Err(err);
                        }
                        PersistentTurnOutcome::TimedOut => {
                            sess.shutdown_and_clean().await;
                            return Err(ProviderError::Transport(format!(
                                "agy call timed out after {}ms",
                                timeout_dur.as_millis()
                            )));
                        }
                        PersistentTurnOutcome::IoOrEof(_) => {
                            // Transient EOF / pipe error on delta send: clean up and fall back once.
                            sess.shutdown_and_clean().await;
                        }
                    }
                } else {
                    sess.shutdown_and_clean().await;
                }
            }

            // Fresh persistent session: header prefix goes into `.agents/agents/agd-infer.md`,
            // while Turn 1 stdin carries only `<conversation_history>`.
            let mut header_markdown = String::with_capacity(2048);
            render_header_prefix(&plan.system_blocks, &plan.tools, &mut header_markdown);
            let spawned = spawn_agy_process(
                bin,
                self.config.sandbox,
                model,
                effort.as_deref(),
                &header_markdown,
            )?;
            let mut sess = ResidentAgySession {
                agy_bin: bin.to_string(),
                clean_conversations: self.config.clean_conversations,
                model: model.to_string(),
                effort,
                tools_hash,
                child: spawned.child,
                stdin: spawned.stdin,
                stdout: spawned.stdout,
                stderr_task: Some(spawned.stderr_task),
                _temp_dir: spawned.temp_dir,
                conversation_id: String::new(),
                synced_prefix_hash: [0_u8; 32],
                synced_msg_count: 0,
                prev_result_input_tokens: 0,
                prev_result_output_tokens: 0,
                prev_result_thinking_tokens: 0,
            };

            let turn1_content = render_conversation_history(&plan.messages);
            match run_persistent_turn(&mut sess, &turn1_content, timeout_dur, on_event).await {
                PersistentTurnOutcome::Success(state) => {
                    sess.synced_msg_count = plan.messages.len();
                    sess.synced_prefix_hash =
                        compute_prefix_hash(&plan.system_blocks, &plan.tools, &plan.messages);
                    let evicted = {
                        let mut guard = self.sessions.lock().await;
                        let ev = if guard.len() >= MAX_RESIDENT_SESSIONS {
                            Some(guard.remove(0))
                        } else {
                            None
                        };
                        guard.push(sess);
                        ev
                    };
                    if let Some(old_sess) = evicted {
                        old_sess.shutdown_and_clean().await;
                    }
                    Ok(finalize_response(started, *state, on_event))
                }
                PersistentTurnOutcome::ResultError(err) => {
                    sess.shutdown_and_clean().await;
                    Err(err)
                }
                PersistentTurnOutcome::TimedOut => {
                    sess.shutdown_and_clean().await;
                    Err(ProviderError::Transport(format!(
                        "agy call timed out after {}ms",
                        timeout_dur.as_millis()
                    )))
                }
                PersistentTurnOutcome::IoOrEof(err_opt) => {
                    Err(sess.finish_and_collect_error(err_opt).await)
                }
            }
        })
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_oneshot_agy(
    started: Instant,
    bin: &str,
    sandbox: bool,
    clean_conversations: bool,
    model: &str,
    effort: Option<&str>,
    plan: &PromptPlan,
    timeout_dur: Duration,
    on_event: &mut (dyn FnMut(StreamEvent) + Send),
) -> Result<DialectResponse> {
    let mut header_markdown = String::with_capacity(2048);
    render_header_prefix(&plan.system_blocks, &plan.tools, &mut header_markdown);
    let spawned = spawn_agy_process(bin, sandbox, model, effort, &header_markdown)?;
    let _temp_dir = spawned.temp_dir;
    let mut child = spawned.child;
    let mut stdin = spawned.stdin;
    let mut stdout = spawned.stdout;
    let stderr_task = spawned.stderr_task;

    let turn1_content = render_conversation_history(&plan.messages);
    let mut input_line = serde_json::to_string(&json!({
        "event": "user",
        "message": { "content": turn1_content }
    }))?;
    input_line.push('\n');

    stdin
        .write_all(input_line.as_bytes())
        .await
        .map_err(|err| ProviderError::Transport(format!("agy stdin write failed: {err}")))?;
    stdin
        .flush()
        .await
        .map_err(|err| ProviderError::Transport(format!("agy stdin flush failed: {err}")))?;
    stdin
        .shutdown()
        .await
        .map_err(|err| ProviderError::Transport(format!("agy stdin close failed: {err}")))?;
    drop(stdin);

    let mut state = AgyStreamState::default();
    let io_outcome = tokio::time::timeout(timeout_dur, async {
        let mut line = String::new();
        loop {
            line.clear();
            let n = stdout
                .read_line(&mut line)
                .await
                .map_err(|err| ProviderError::Transport(format!("failed reading agy stdout: {err}")))?;
            if n == 0 {
                break;
            }
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            state.handle_line(trimmed, on_event)?;
        }
        let status = child
            .wait()
            .await
            .map_err(|err| ProviderError::Transport(format!("failed waiting for agy exit: {err}")))?;
        Ok::<_, ProviderError>(status)
    })
    .await;

    state.tag_filter.finish(&mut |text| {
        if !text.is_empty() {
            on_event(StreamEvent::TextDelta { text });
        }
    });

    let status = match io_outcome {
        Ok(res) => res,
        Err(_) => {
            let _ = child.kill().await;
            let _ = child.wait().await;
            cleanup_conversation(bin, clean_conversations, &state.conversation_id).await;
            return Err(ProviderError::Transport(format!(
                "agy call timed out after {}ms",
                timeout_dur.as_millis()
            )));
        }
    };

    let stderr_text = stderr_task.await.unwrap_or_default();
    cleanup_conversation(bin, clean_conversations, &state.conversation_id).await;

    if let Some(err) = state.result_error {
        return Err(err);
    }

    let exit_status = status?;
    if !state.saw_result && !exit_status.success() {
        let detail = if stderr_text.is_empty() {
            format!("exit status {exit_status}")
        } else {
            format!("exit status {exit_status}: {stderr_text}")
        };
        return Err(ProviderError::Transport(format!("agy failed ({detail})")));
    }

    Ok(finalize_response(started, state, on_event))
}

#[derive(Default)]
struct AgyStreamState {
    conversation_id: String,
    assembled_text: String,
    tag_filter: StreamingTagFilter,
    usage: UsageReport,
    saw_result: bool,
    result_error: Option<ProviderError>,
    turn_step_input: u64,
    turn_step_cache_read: u64,
    turn_step_output: u64,
    turn_step_thinking: u64,
    prev_result_input_tokens: u64,
    prev_result_output_tokens: u64,
    prev_result_thinking_tokens: u64,
}

impl AgyStreamState {
    fn handle_line(
        &mut self,
        line: &str,
        on_event: &mut (dyn FnMut(StreamEvent) + Send),
    ) -> Result<()> {
        let value: Value = serde_json::from_str(line)
            .map_err(|err| ProviderError::Decode(format!("invalid agy NDJSON line: {err}")))?;

        match value.get("event").and_then(Value::as_str) {
            Some("init") => {
                if let Some(id) = value
                    .get("conversation_id")
                    .and_then(Value::as_str)
                    .or_else(|| {
                        value
                            .get("init")
                            .and_then(|v| v.get("conversation_id"))
                            .and_then(Value::as_str)
                    })
                    && !id.is_empty()
                {
                    self.conversation_id = id.to_string();
                }
            }
            Some("step_update") => {
                let su = value.get("step_update").unwrap_or(&value);
                if su.get("step_type").and_then(Value::as_str) == Some("agent_response")
                    && let Some(delta) = su.get("text_delta").and_then(Value::as_str)
                    && !delta.is_empty()
                {
                    self.assembled_text.push_str(delta);
                    self.tag_filter.push(delta, &mut |text| {
                        if !text.is_empty() {
                            on_event(StreamEvent::TextDelta { text });
                        }
                    });
                }
                if let Some(u) = su.get("usage").or_else(|| value.get("usage")) {
                    self.turn_step_input +=
                        u.get("input_tokens").and_then(Value::as_u64).unwrap_or(0);
                    self.turn_step_cache_read += u
                        .get("cache_read_tokens")
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                    self.turn_step_output +=
                        u.get("output_tokens").and_then(Value::as_u64).unwrap_or(0);
                    self.turn_step_thinking += u
                        .get("thinking_tokens")
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                }
            }
            Some("result") => {
                self.saw_result = true;
                let res = value.get("result").unwrap_or(&value);
                if let Some(id) = res
                    .get("conversation_id")
                    .and_then(Value::as_str)
                    .or_else(|| value.get("conversation_id").and_then(Value::as_str))
                    && !id.is_empty()
                {
                    self.conversation_id = id.to_string();
                }

                if let Some(status) = res.get("status").and_then(Value::as_str)
                    && status.eq_ignore_ascii_case("ERROR")
                {
                    let err_str = extract_error_string(res);
                    self.result_error = Some(classify_agy_error(&err_str));
                    return Ok(());
                }

                if self.assembled_text.is_empty()
                    && let Some(resp) = res.get("response").and_then(Value::as_str)
                    && !resp.is_empty()
                {
                    self.assembled_text.push_str(resp);
                    self.tag_filter.push(resp, &mut |text| {
                        if !text.is_empty() {
                            on_event(StreamEvent::TextDelta { text });
                        }
                    });
                }

                let res_usage = res.get("usage").or_else(|| value.get("usage"));
                let res_input = res_usage
                    .and_then(|u| u.get("input_tokens"))
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                let res_cache_read = res_usage
                    .and_then(|u| u.get("cache_read_tokens"))
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                let res_output = res_usage
                    .and_then(|u| u.get("output_tokens"))
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                let res_thinking = res_usage
                    .and_then(|u| u.get("thinking_tokens"))
                    .and_then(Value::as_u64)
                    .unwrap_or(0);

                let delta_input = if self.turn_step_input > 0 {
                    self.turn_step_input
                } else {
                    res_input.saturating_sub(self.prev_result_input_tokens)
                };
                let delta_cached = if self.turn_step_cache_read > 0 {
                    self.turn_step_cache_read
                } else {
                    res_cache_read
                };
                let delta_output = if self.turn_step_output > 0 {
                    self.turn_step_output
                } else {
                    res_output.saturating_sub(self.prev_result_output_tokens)
                };
                let delta_thinking = if self.turn_step_thinking > 0 {
                    self.turn_step_thinking
                } else {
                    res_thinking.saturating_sub(self.prev_result_thinking_tokens)
                };

                self.usage.input_tokens = delta_input;
                self.usage.cached_input_tokens = delta_cached;
                self.usage.output_tokens = delta_output;
                self.usage.reasoning_tokens = delta_thinking;

                if res_usage.is_some() {
                    self.prev_result_input_tokens = res_input;
                    self.prev_result_output_tokens = res_output;
                    self.prev_result_thinking_tokens = res_thinking;
                }
            }
            _ => {}
        }

        Ok(())
    }
}

fn extract_error_string(res: &Value) -> String {
    match res.get("error") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Object(map)) => map
            .get("message")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| Value::Object(map.clone()).to_string()),
        Some(other) => other.to_string(),
        None => "unknown error".to_string(),
    }
}

fn classify_agy_error(err_str: &str) -> ProviderError {
    let lower = err_str.to_ascii_lowercase();
    if lower.contains("too long")
        || lower.contains("context")
        || lower.contains("token limit")
        || lower.contains("exceeds")
    {
        ProviderError::ContextOverflow {
            actual_tokens: None,
            message: err_str.to_string(),
        }
    } else {
        ProviderError::Transport(format!("agy error: {err_str}"))
    }
}

async fn read_bounded_stderr(mut stderr: tokio::process::ChildStderr) -> String {
    let mut captured = Vec::new();
    let mut chunk = [0_u8; 4096];
    loop {
        match stderr.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                let remaining = MAX_STDERR_BYTES.saturating_sub(captured.len());
                if remaining > 0 {
                    captured.extend_from_slice(&chunk[..n.min(remaining)]);
                }
            }
        }
    }
    String::from_utf8_lossy(&captured).trim().to_string()
}

async fn cleanup_conversation(bin: &str, enabled: bool, conversation_id: &str) {
    if !enabled || conversation_id.is_empty() {
        return;
    }
    let Ok(mut child) = Command::new(bin)
        .args(["conversations", "clean", "--yes", conversation_id])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return;
    };

    if tokio::time::timeout(CLEANUP_TIMEOUT, child.wait())
        .await
        .is_err()
    {
        tokio::spawn(async move {
            let _ = child.wait().await;
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agd_core::resolve::{RebaseTrigger, SystemBlock};
    use agd_core::schema::{ImageAttachment, TaintLevel, ToolResult};
    use agd_core::wire::WireMessage;
    use crate::types::MockTransport;

    fn sample_plan(tools: Vec<ToolDef>, messages: Vec<WireMessage>) -> PromptPlan {
        PromptPlan {
            tools,
            system_blocks: vec![
                SystemBlock {
                    text: "Tier 0 core".into(),
                    cache_breakpoint: None,
                },
                SystemBlock {
                    text: "Tier 1 shard".into(),
                    cache_breakpoint: None,
                },
            ],
            messages,
            estimated_tokens: 128,
            effective_taint: TaintLevel::TrustedUser,
            rebase_trigger: RebaseTrigger::None,
            manifest: String::new(),
            bp1_active: true,
            bp2_active: true,
            bp3_message_index: None,
        }
    }

    fn write_mock_agy_script(dir: &Path, name: &str, script_body: &str) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, script_body).expect("write mock agy script");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
                .expect("chmod mock agy script");
        }
        path
    }

    #[tokio::test]
    async fn streams_prose_records_usage_and_cleans_conversation() {
        let dir = SandboxTempDir::create().expect("temp dir");
        let stdin_log = dir.path().join("stdin.json");
        let clean_log = dir.path().join("clean.log");
        let args_log = dir.path().join("args.log");
        let agent_log = dir.path().join("agent.md");

        let script = format!(
            r#"#!/usr/bin/env python3
import json, os, sys

if len(sys.argv) >= 2 and sys.argv[1] == "conversations":
    with open({clean_log:?}, "w") as f:
        f.write(" ".join(sys.argv[1:]))
    sys.exit(0)

assert os.path.isdir(".git"), "expected .git workspace boundary"
with open(os.path.join(".agents", "agents", "agd-infer.md")) as af, open({agent_log:?}, "w") as out_af:
    out_af.write(af.read())

with open({args_log:?}, "w") as f:
    f.write("\n".join(sys.argv[1:]))

line = sys.stdin.readline()
with open({stdin_log:?}, "w") as f:
    f.write(line)

print(json.dumps({{"event": "init", "conversation_id": "conv-12345"}}), flush=True)
print(json.dumps({{"event": "step_update", "step_update": {{"step_type": "agent_response", "text_delta": "Hello, "}}}}), flush=True)
print(json.dumps({{"event": "step_update", "step_update": {{"step_type": "agent_response", "text_delta": "world!"}}}}), flush=True)
print(json.dumps({{
    "event": "result",
    "result": {{
        "conversation_id": "conv-12345",
        "status": "OK",
        "usage": {{
            "input_tokens": 120,
            "cache_read_tokens": 8857,
            "output_tokens": 14,
            "thinking_tokens": 3
        }}
    }}
}}), flush=True)
"#,
            clean_log = clean_log.display().to_string(),
            agent_log = agent_log.display().to_string(),
            args_log = args_log.display().to_string(),
            stdin_log = stdin_log.display().to_string(),
        );

        let bin = write_mock_agy_script(dir.path(), "mock_agy", &script);
        assert_eq!(
            find_agy_in_path(bin.to_str().unwrap()),
            Some(bin.clone())
        );

        let dialect = AgyCliDialect::new(AgyConfig {
            agy_bin: bin.to_string_lossy().into_owned(),
            sandbox: true,
            clean_conversations: true,
        });
        let plan = sample_plan(
            vec![],
            vec![WireMessage::new(
                MessageRole::User,
                vec![ContentBlock::Text {
                    text: "Say hello".into(),
                }],
            )],
        );
        let opts = GenerateOptions {
            reasoning_effort: Some("medium".into()),
            ..GenerateOptions::default()
        };

        let req = dialect
            .build_request("gemini-3-flash", &plan, &opts)
            .expect("build_request");
        assert_eq!(req.url, "agy://gemini-3-flash");

        let mut events = Vec::new();
        let resp = dialect
            .generate(&MockTransport::default(), "gemini-3-flash", &plan, &opts, &mut |ev| {
                events.push(ev);
            })
            .await
            .expect("generate prose");

        assert_eq!(resp.stop_reason, StopReason::EndTurn);
        assert_eq!(
            resp.blocks,
            vec![ContentBlock::Text {
                text: "Hello, world!".into()
            }]
        );
        assert_eq!(resp.usage.input_tokens, 120);
        assert_eq!(resp.usage.cached_input_tokens, 8857);
        assert_eq!(resp.usage.output_tokens, 14);
        assert_eq!(resp.usage.reasoning_tokens, 3);

        let deltas: String = events
            .iter()
            .filter_map(|e| match e {
                StreamEvent::TextDelta { text } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(deltas, "Hello, world!");
        assert!(matches!(events.last(), Some(StreamEvent::Finished { stop_reason: StopReason::EndTurn })));

        let sent: Value = serde_json::from_str(&std::fs::read_to_string(&stdin_log).unwrap())
            .expect("valid stdin ndjson");
        assert_eq!(sent["event"], "user");
        let sent_content = sent["message"]["content"].as_str().unwrap();
        assert!(sent_content.contains("<conversation_history>"));
        assert!(sent_content.contains("Say hello"));
        assert!(!sent_content.contains("[HARNESS_PROTOCOL]"));

        let agent_md = std::fs::read_to_string(&agent_log).unwrap();
        assert!(agent_md.contains("name: agd-infer"));
        assert!(agent_md.contains("tools: []"));
        assert!(agent_md.contains("skills: []"));
        assert!(agent_md.contains("[HARNESS_PROTOCOL]"));
        assert!(agent_md.contains("BATCHING RULE"));
        assert!(agent_md.contains("<system_instructions>"));

        let recorded_args = std::fs::read_to_string(&args_log).unwrap();
        let args_lines: Vec<&str> = recorded_args.lines().collect();
        assert_eq!(
            args_lines,
            vec![
                "--disable-slash-commands",
                "--sandbox",
                "--effort",
                "medium",
                "--agent",
                "agd-infer",
                "--model",
                "gemini-3-flash",
                "--input-format",
                "stream-json",
                "--output-format",
                "stream-json",
                "--print=",
            ]
        );

        drop(dialect);
        let clean_args = std::fs::read_to_string(&clean_log).expect("cleanup invoked");
        assert_eq!(clean_args, "conversations clean --yes conv-12345");
    }

    #[tokio::test]
    async fn parses_split_tool_calls_without_leaking_xml_and_renders_tool_results() {
        let dir = SandboxTempDir::create().expect("temp dir");
        let script = r#"#!/usr/bin/env python3
import json, sys

if len(sys.argv) >= 2 and sys.argv[1] == "conversations":
    sys.exit(0)

_ = sys.stdin.readline()

deltas = [
    "Checking files now.\n<agd_",
    "tool_call>\n```json\n{\"id\":\"c1\",\"name\":\"read_file\",\"arguments\":{\"path\":\"Cargo.toml\"}}\n```\n</agd_tool_",
    "call>\n<agd_tool_call>{\"name\":\"list_dir\",\"arguments\":\"{\\\"path\\\":\\\".\\\"}\"}</agd_tool_call>\n",
]

print(json.dumps({"event": "init", "conversation_id": "conv-tools"}), flush=True)
for d in deltas:
    print(json.dumps({"event": "step_update", "step_update": {"step_type": "agent_response", "text_delta": d}}), flush=True)
print(json.dumps({
    "event": "result",
    "result": {
        "conversation_id": "conv-tools",
        "status": "OK",
        "usage": {"input_tokens": 50, "cache_read_tokens": 0, "output_tokens": 25}
    }
}), flush=True)
"#;
        let bin = write_mock_agy_script(dir.path(), "mock_agy", script);
        let dialect = AgyCliDialect::new(AgyConfig {
            agy_bin: bin.to_string_lossy().into_owned(),
            sandbox: true,
            clean_conversations: true,
        });

        let plan = sample_plan(
            vec![
                ToolDef {
                    name: "read_file".into(),
                    description: "Read a file".into(),
                    input_schema: json!({"type": "object", "properties": {"path": {"type": "string"}}}),
                },
                ToolDef {
                    name: "list_dir".into(),
                    description: "List directory".into(),
                    input_schema: json!({"type": "object"}),
                },
            ],
            vec![
                WireMessage::new(
                    MessageRole::User,
                    vec![
                        ContentBlock::Text {
                            text: "Inspect Cargo.toml".into(),
                        },
                        ContentBlock::Image(ImageAttachment {
                            id: "img1".into(),
                            media_type: "image/png".into(),
                            width: 100,
                            height: 100,
                            bytes_len: 42,
                            caption: "screenshot".into(),
                            data_base64: None,
                        }),
                    ],
                ),
                WireMessage::new(
                    MessageRole::Assistant,
                    vec![ContentBlock::ToolUse(ToolCall {
                        id: "prev_1".into(),
                        name: "list_dir".into(),
                        arguments: json!({"path": "."}),
                    })],
                ),
                WireMessage::new(
                    MessageRole::User,
                    vec![ContentBlock::ToolResult(ToolResult {
                        tool_call_id: "prev_1".into(),
                        content: "Cargo.toml\ncrates/".into(),
                        is_error: false,
                        taint: TaintLevel::LocalRepo,
                    })],
                ),
            ],
        );

        let envelope = render_agy_prompt_envelope(&plan);
        assert!(envelope.contains("<available_agd_tools>"));
        assert!(envelope.contains("- read_file(path?: string) — Read a file"));
        assert!(envelope.contains("- list_dir() — List directory"));
        assert!(!envelope.contains("\"input_schema\""));
        assert!(envelope.contains("[image attachment omitted on CLI text bridge]"));
        assert!(envelope.contains("<agd_tool_result id=\"prev_1\" is_error=\"false\">\nCargo.toml\ncrates/\n</agd_tool_result>"));

        let mut events = Vec::new();
        let resp = dialect
            .generate(
                &MockTransport::default(),
                "gemini-3-flash",
                &plan,
                &GenerateOptions::default(),
                &mut |ev| events.push(ev),
            )
            .await
            .expect("generate tool calls");

        assert_eq!(resp.stop_reason, StopReason::ToolUse);
        assert_eq!(
            resp.blocks,
            vec![
                ContentBlock::Text {
                    text: "Checking files now.".into()
                },
                ContentBlock::ToolUse(ToolCall {
                    id: "c1".into(),
                    name: "read_file".into(),
                    arguments: json!({"path": "Cargo.toml"}),
                }),
                ContentBlock::ToolUse(ToolCall {
                    id: "agy_call_2".into(),
                    name: "list_dir".into(),
                    arguments: json!({"path": "."}),
                }),
            ]
        );

        let streamed_prose: String = events
            .iter()
            .filter_map(|e| match e {
                StreamEvent::TextDelta { text } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert!(!streamed_prose.contains("<agd_tool_call>"));
        assert!(!streamed_prose.contains("</agd_tool_call>"));
        assert!(!streamed_prose.contains("read_file"));
        assert_eq!(streamed_prose.trim(), "Checking files now.");

        let tool_events: Vec<&ToolCall> = events
            .iter()
            .filter_map(|e| match e {
                StreamEvent::ToolUseCompleted { call } => Some(call),
                _ => None,
            })
            .collect();
        assert_eq!(tool_events.len(), 2);
        assert_eq!(tool_events[0].id, "c1");
        assert_eq!(tool_events[1].id, "agy_call_2");
    }

    #[tokio::test]
    async fn maps_error_results_to_context_overflow_and_transport() {
        let dir = SandboxTempDir::create().expect("temp dir");

        let overflow_script = r#"#!/usr/bin/env python3
import json, sys
if len(sys.argv) >= 2 and sys.argv[1] == "conversations":
    sys.exit(0)
_ = sys.stdin.readline()
print(json.dumps({"event": "init", "conversation_id": "conv-err1"}), flush=True)
print(json.dumps({
    "event": "result",
    "result": {
        "conversation_id": "conv-err1",
        "status": "ERROR",
        "error": "Prompt is too long: exceeds context window token limit"
    }
}), flush=True)
"#;
        let overflow_bin = write_mock_agy_script(dir.path(), "mock_agy_overflow", overflow_script);
        let dialect_overflow = AgyCliDialect::new(AgyConfig {
            agy_bin: overflow_bin.to_string_lossy().into_owned(),
            sandbox: false,
            clean_conversations: true,
        });

        let plan = sample_plan(
            vec![],
            vec![WireMessage::new(
                MessageRole::User,
                vec![ContentBlock::Text { text: "hi".into() }],
            )],
        );

        let err1 = dialect_overflow
            .generate(
                &MockTransport::default(),
                "gemini-3-flash",
                &plan,
                &GenerateOptions::default(),
                &mut |_| {},
            )
            .await
            .expect_err("expected ContextOverflow");
        assert!(matches!(err1, ProviderError::ContextOverflow { .. }));

        let generic_script = r#"#!/usr/bin/env python3
import json, sys
if len(sys.argv) >= 2 and sys.argv[1] == "conversations":
    sys.exit(0)
_ = sys.stdin.readline()
print(json.dumps({
    "event": "result",
    "result": {
        "conversation_id": "conv-err2",
        "status": "ERROR",
        "error": "backend unavailable"
    }
}), flush=True)
"#;
        let generic_bin = write_mock_agy_script(dir.path(), "mock_agy_generic", generic_script);
        let dialect_generic = AgyCliDialect::new(AgyConfig {
            agy_bin: generic_bin.to_string_lossy().into_owned(),
            sandbox: true,
            clean_conversations: false,
        });

        let err2 = dialect_generic
            .generate(
                &MockTransport::default(),
                "gemini-3-flash",
                &plan,
                &GenerateOptions::default(),
                &mut |_| {},
            )
            .await
            .expect_err("expected Transport error");
        match err2 {
            ProviderError::Transport(msg) => assert!(msg.contains("backend unavailable")),
            other => panic!("unexpected error variant: {other:?}"),
        }
    }

    #[tokio::test]
    async fn persistent_session_reuses_process_sends_delta_and_resets_on_rebase() {
        let dir = SandboxTempDir::create().expect("temp dir");
        let calls_log = dir.path().join("calls.jsonl");
        let clean_log = dir.path().join("clean.log");

        let script = format!(
            r#"#!/usr/bin/env python3
import json, os, sys

if len(sys.argv) >= 2 and sys.argv[1] == "conversations":
    with open({clean_log:?}, "a") as f:
        f.write(" ".join(sys.argv[1:]) + "\n")
    sys.exit(0)

pid = os.getpid()
cid = f"conv-{{pid}}"
turn = 0

while True:
    line = sys.stdin.readline()
    if not line:
        break
    turn += 1
    payload = json.loads(line)
    with open(os.path.join(".agents", "agents", "agd-infer.md")) as af:
        agent_md = af.read()
    with open({calls_log:?}, "a") as f:
        f.write(json.dumps({{"pid": pid, "turn": turn, "content": payload["message"]["content"], "agent_md": agent_md}}) + "\n")

    if turn == 1:
        print(json.dumps({{"event": "init", "conversation_id": cid}}), flush=True)
        print(json.dumps({{
            "event": "step_update",
            "step_update": {{
                "step_type": "agent_response",
                "text_delta": "<agd_tool_call>{{\"id\":\"tc_1\",\"name\":\"fs_read\",\"arguments\":{{\"path\":\"src/lib.rs\"}}}}</agd_tool_call>",
                "usage": {{"input_tokens": 100, "cache_read_tokens": 0, "output_tokens": 20, "thinking_tokens": 5}}
            }}
        }}), flush=True)
        print(json.dumps({{
            "event": "result",
            "result": {{
                "conversation_id": cid,
                "status": "OK",
                "usage": {{"input_tokens": 100, "cache_read_tokens": 0, "output_tokens": 20, "thinking_tokens": 5}}
            }}
        }}), flush=True)
    elif turn == 2:
        # Turn 2: no init event; step_update carries per-turn usage, result carries cumulative usage.
        print(json.dumps({{
            "event": "step_update",
            "step_update": {{
                "step_type": "agent_response",
                "text_delta": "Read completed.",
                "usage": {{"input_tokens": 18, "cache_read_tokens": 95, "output_tokens": 12, "thinking_tokens": 2}}
            }}
        }}), flush=True)
        print(json.dumps({{
            "event": "result",
            "result": {{
                "conversation_id": cid,
                "status": "OK",
                "usage": {{"input_tokens": 118, "cache_read_tokens": 95, "output_tokens": 32, "thinking_tokens": 7}}
            }}
        }}), flush=True)
    else:
        # Turn 3 (if ever reached): no step_update.usage -> tests cumulative result.usage subtraction fallback.
        print(json.dumps({{
            "event": "step_update",
            "step_update": {{"step_type": "agent_response", "text_delta": "Followup ok."}}
        }}), flush=True)
        print(json.dumps({{
            "event": "result",
            "result": {{
                "conversation_id": cid,
                "status": "OK",
                "usage": {{"input_tokens": 140, "cache_read_tokens": 110, "output_tokens": 40, "thinking_tokens": 10}}
            }}
        }}), flush=True)
"#,
            clean_log = clean_log.display().to_string(),
            calls_log = calls_log.display().to_string(),
        );

        let bin = write_mock_agy_script(dir.path(), "mock_agy_persist", &script);
        let dialect = AgyCliDialect::new(AgyConfig {
            agy_bin: bin.to_string_lossy().into_owned(),
            sandbox: true,
            clean_conversations: true,
        });
        assert!(dialect.persistent_session);

        let fs_read_tool = ToolDef {
            name: "fs_read".into(),
            description: "Read file slice with hashline digests.".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "start_line": { "type": "integer" },
                    "end_line": { "type": "integer" },
                    "hashlines": { "type": "boolean" },
                    "force_full": { "type": "boolean" }
                },
                "required": ["path"]
            }),
        };

        let mut plan = sample_plan(
            vec![fs_read_tool],
            vec![WireMessage::new(
                MessageRole::User,
                vec![ContentBlock::Text {
                    text: "Read src/lib.rs".into(),
                }],
            )],
        );

        let envelope_t1 = render_agy_prompt_envelope(&plan);
        assert!(envelope_t1.contains(
            "- fs_read(path: string, end_line?: integer, force_full?: boolean, hashlines?: boolean, start_line?: integer) — Read file slice with hashline digests."
        ));

        // Call 1: spawns PID #1 with full envelope.
        let r1 = dialect
            .generate(
                &MockTransport::default(),
                "gemini-3-flash",
                &plan,
                &GenerateOptions::default(),
                &mut |_| {},
            )
            .await
            .expect("call 1");
        assert_eq!(r1.stop_reason, StopReason::ToolUse);
        assert_eq!(r1.usage.input_tokens, 100);
        assert_eq!(r1.usage.output_tokens, 20);
        assert_eq!(r1.usage.reasoning_tokens, 5);

        // Call 2: append assistant tool call + user tool result -> reuses PID #1 with delta only.
        plan.messages.push(WireMessage::new(
            MessageRole::Assistant,
            vec![ContentBlock::ToolUse(ToolCall {
                id: "tc_1".into(),
                name: "fs_read".into(),
                arguments: json!({"path": "src/lib.rs"}),
            })],
        ));
        plan.messages.push(WireMessage::new(
            MessageRole::User,
            vec![ContentBlock::ToolResult(ToolResult {
                tool_call_id: "tc_1".into(),
                content: "1:abcd | pub fn demo() {}".into(),
                is_error: false,
                taint: TaintLevel::LocalRepo,
            })],
        ));

        plan.messages[1].cache_breakpoint = Some(agd_core::wire::CacheBreakpoint::RollingTier2);

        let r2 = dialect
            .generate(
                &MockTransport::default(),
                "gemini-3-flash",
                &plan,
                &GenerateOptions::default(),
                &mut |_| {},
            )
            .await
            .expect("call 2");
        assert_eq!(r2.stop_reason, StopReason::EndTurn);
        assert_eq!(
            r2.blocks,
            vec![ContentBlock::Text {
                text: "Read completed.".into()
            }]
        );
        assert_eq!(r2.usage.input_tokens, 18);
        assert_eq!(r2.usage.cached_input_tokens, 95);
        assert_eq!(r2.usage.output_tokens, 12);
        assert_eq!(r2.usage.reasoning_tokens, 2);

        // Interleave a subagent call with distinct toolset -> uses slot 2 without evicting PID #1.
        let subagent_plan = sample_plan(
            Vec::new(),
            vec![WireMessage::new(
                MessageRole::User,
                vec![ContentBlock::Text {
                    text: "Audit invariants".into(),
                }],
            )],
        );
        let _r_sub = dialect
            .generate(
                &MockTransport::default(),
                "gemini-3-flash",
                &subagent_plan,
                &GenerateOptions::default(),
                &mut |_| {},
            )
            .await
            .expect("subagent call");

        // Call 2b: roll BP3 forward (mutating `messages[1].cache_breakpoint = None`) and verify
        // PID #1 is STILL reused and cumulative result subtraction remains exact!
        plan.messages[1].cache_breakpoint = None;
        plan.messages.push(WireMessage::new(
            MessageRole::Assistant,
            vec![ContentBlock::Text {
                text: "Read completed.".into(),
            }],
        ));
        plan.messages[3].cache_breakpoint = Some(agd_core::wire::CacheBreakpoint::RollingTier2);
        plan.messages.push(WireMessage::new(
            MessageRole::User,
            vec![ContentBlock::Text {
                text: "Thanks".into(),
            }],
        ));
        let r2b = dialect
            .generate(
                &MockTransport::default(),
                "gemini-3-flash",
                &plan,
                &GenerateOptions::default(),
                &mut |_| {},
            )
            .await
            .expect("call 2b");
        assert_eq!(r2b.usage.input_tokens, 22);
        assert_eq!(r2b.usage.cached_input_tokens, 110);
        assert_eq!(r2b.usage.output_tokens, 8);
        assert_eq!(r2b.usage.reasoning_tokens, 3);

        // Call 3: modify system_blocks (simulating epoch rebase) -> cleans old conv & spawns PID #2.
        plan.system_blocks[1].text = "Tier 1 shard (rebased)".into();
        let r3 = dialect
            .generate(
                &MockTransport::default(),
                "gemini-3-flash",
                &plan,
                &GenerateOptions::default(),
                &mut |_| {},
            )
            .await
            .expect("call 3");
        assert_eq!(r3.stop_reason, StopReason::ToolUse);

        let recorded: Vec<Value> = std::fs::read_to_string(&calls_log)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(recorded.len(), 5);

        let pid1 = recorded[0]["pid"].as_u64().unwrap();
        let pid2 = recorded[1]["pid"].as_u64().unwrap();
        let pid_sub = recorded[2]["pid"].as_u64().unwrap();
        let pid2b = recorded[3]["pid"].as_u64().unwrap();
        let pid3 = recorded[4]["pid"].as_u64().unwrap();

        assert_eq!(pid1, pid2);
        assert_ne!(pid1, pid_sub);
        assert_eq!(pid1, pid2b);
        assert_ne!(pid1, pid3);

        let agent1 = recorded[0]["agent_md"].as_str().unwrap();
        let agent3 = recorded[4]["agent_md"].as_str().unwrap();
        assert!(agent1.contains("tools: []"));
        assert!(agent1.contains("skills: []"));
        assert!(agent1.contains("<system_instructions>"));
        assert!(agent1.contains("<available_agd_tools>"));
        assert!(agent1.contains("BATCHING RULE"));
        assert!(agent3.contains("Tier 1 shard (rebased)"));

        let c1 = recorded[0]["content"].as_str().unwrap();
        let c2 = recorded[1]["content"].as_str().unwrap();
        let c2b = recorded[3]["content"].as_str().unwrap();
        let c3 = recorded[4]["content"].as_str().unwrap();

        assert!(c1.contains("<conversation_history>"));
        assert!(c1.contains("Read src/lib.rs"));
        assert!(!c1.contains("<available_agd_tools>"));
        assert!(!c1.contains("<system_instructions>"));
        assert!(!c2.contains("<system_instructions>"));
        assert!(!c2.contains("<available_agd_tools>"));
        assert!(!c2.contains("<agd_tool_call>"));
        assert!(c2.contains("<agd_tool_result id=\"tc_1\" is_error=\"false\">"));
        assert!(c2b.contains("<user>\nThanks\n</user>"));
        assert!(!c2b.contains("Read completed."));
        assert!(c3.contains("<conversation_history>"));
        assert!(c3.contains("Thanks"));
        assert!(!c3.contains("<system_instructions>"));
        assert!(!c3.contains("<available_agd_tools>"));

        let cleans_before_drop = std::fs::read_to_string(&clean_log).unwrap();
        assert!(cleans_before_drop.contains(&format!("conversations clean --yes conv-{pid1}")));

        drop(dialect);
        let cleans_after_drop = std::fs::read_to_string(&clean_log).unwrap();
        assert!(cleans_after_drop.contains(&format!("conversations clean --yes conv-{pid3}")));
    }

    #[test]
    fn parses_and_filters_commit_if_ok_without_streaming_leak() {
        let chunks = [
            "<agd_tool_",
            "call>{\"id\":\"c1\",\"name\":\"fs_edit_hashline\",\"arguments\":{\"path\":\"src/lib.rs\"}}</agd_tool_",
            "call><agd_commit_",
            "if_ok>Fixed and ",
            "verified.</agd_commit_if",
            "_ok>",
        ];

        let mut filter = StreamingTagFilter::default();
        let mut streamed = String::new();
        for chunk in chunks {
            filter.push(chunk, &mut |delta| streamed.push_str(&delta));
        }
        filter.finish(&mut |delta| streamed.push_str(&delta));
        assert!(
            streamed.is_empty(),
            "expected zero streamed prose for tool+commit batch, got {streamed:?}"
        );

        let raw = chunks.concat();
        let (blocks, stop_reason) = parse_agy_response_blocks(&raw);
        assert_eq!(stop_reason, StopReason::ToolUse);
        assert_eq!(
            blocks,
            vec![
                ContentBlock::ToolUse(ToolCall {
                    id: "c1".into(),
                    name: "fs_edit_hashline".into(),
                    arguments: json!({"path": "src/lib.rs"}),
                }),
                ContentBlock::Text {
                    text: format!("{OPEN_COMMIT_TAG}Fixed and verified.{CLOSE_COMMIT_TAG}"),
                },
            ]
        );

        let mut rendered = String::new();
        render_assistant_blocks(&blocks, &mut rendered);
        assert!(!rendered.contains(OPEN_COMMIT_TAG));
        assert!(!rendered.contains("Fixed and verified."));
        assert!(rendered.contains("fs_edit_hashline"));

        // Ensure standalone `<agd_commit_if_ok>` without tool calls falls back to plain prose.
        let (prose_only_blocks, prose_stop) =
            parse_agy_response_blocks("<agd_commit_if_ok>Fixed and verified.</agd_commit_if_ok>");
        assert_eq!(prose_stop, StopReason::EndTurn);
        assert_eq!(
            prose_only_blocks,
            vec![ContentBlock::Text {
                text: "Fixed and verified.".into(),
            }]
        );
    }
}
