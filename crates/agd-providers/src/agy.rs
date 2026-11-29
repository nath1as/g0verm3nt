//! Antigravity CLI (`agy`) headless streaming NDJSON dialect.
//!
//! Invokes the official `agy` binary in an empty sandboxed working directory via
//! `--input-format stream-json --output-format stream-json --print=` without touching
//! or scraping credentials, while preserving deterministic Tier 0 -> Tier 1 -> Tier 2
//! prompt prefix ordering for server-side implicit prefix caching.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use agd_core::pricing::UsageReport;
use agd_core::resolve::PromptPlan;
use agd_core::schema::{ContentBlock, MessageRole, ToolCall, ToolDef, canonical_json_bytes};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;

use crate::types::{
    DialectResponse, GenerateOptions, HttpRequest, HttpTransport, ProviderDialect, ProviderError,
    ProviderFuture, Result, StopReason, StreamEvent, elapsed_ms,
};

const OPEN_TOOL_TAG: &str = "<agd_tool_call>";
const CLOSE_TOOL_TAG: &str = "</agd_tool_call>";
const MAX_STDERR_BYTES: usize = 64 * 1024;
const CLEANUP_TIMEOUT: Duration = Duration::from_secs(5);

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

/// Provider dialect backed by the headless `agy` streaming NDJSON protocol.
#[derive(Debug, Clone, Default)]
pub struct AgyCliDialect {
    config: AgyConfig,
}

impl AgyCliDialect {
    /// Construct a new [`AgyCliDialect`] from `config`.
    pub fn new(config: AgyConfig) -> Self {
        Self { config }
    }

    /// Inspect the active [`AgyConfig`].
    pub fn config(&self) -> &AgyConfig {
        &self.config
    }
}

/// Render a prefix-stable prompt envelope with deterministic Tier 0 -> Tier 1 -> Tier 2 ordering.
pub fn render_agy_prompt_envelope(plan: &PromptPlan) -> String {
    let mut out = String::with_capacity(4096);

    out.push_str(
        "[HARNESS_PROTOCOL]\n\
         You are acting strictly as the stateless LLM inference engine for agathodaemon.\n\
         NEVER invoke any Antigravity built-in tools (read_file, view_file, list_dir, grep_search, find_by_name, run_command, write_to_file, replace_file_content, search_web, etc.); your working directory is an empty sandbox.\n\
         If <available_agd_tools> is present and you want agathodaemon to execute one or more tools, emit one <agd_tool_call>{\"id\":\"call_1\",\"name\":\"<tool_name>\",\"arguments\":{...}}</agd_tool_call> block per tool call (using ONLY tool names listed in <available_agd_tools> and valid JSON object arguments) and stop immediately so agathodaemon executes them and supplies <agd_tool_result> in the next step.\n\
         Otherwise, write your normal assistant reply directly without <agd_tool_call> tags.\n\n",
    );

    out.push_str("<system_instructions>\n");
    for (idx, block) in plan.system_blocks.iter().enumerate() {
        if idx > 0 {
            out.push_str("\n\n");
        }
        out.push_str(&block.text);
    }
    out.push_str("\n</system_instructions>\n");

    if !plan.tools.is_empty() {
        out.push_str("\n<available_agd_tools>\n");
        for (idx, tool) in plan.tools.iter().enumerate() {
            if idx > 0 {
                out.push('\n');
            }
            out.push_str(&serialize_tool_def_deterministic(tool));
        }
        out.push_str("\n</available_agd_tools>\n");
    }

    out.push_str("\n<conversation_history>\n");
    for msg in &plan.messages {
        match msg.role {
            MessageRole::User => render_user_blocks(&msg.blocks, &mut out),
            MessageRole::Assistant => render_assistant_blocks(&msg.blocks, &mut out),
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
    out.push_str("</conversation_history>");

    out
}

fn serialize_tool_def_deterministic(tool: &ToolDef) -> String {
    let name_json = serde_json::to_string(&tool.name).unwrap_or_else(|_| "\"\"".to_string());
    let desc_json = serde_json::to_string(&tool.description).unwrap_or_else(|_| "\"\"".to_string());
    let schema_json = String::from_utf8(canonical_json_bytes(&tool.input_schema))
        .unwrap_or_else(|_| "{}".to_string());
    format!("{{\"name\":{name_json},\"description\":{desc_json},\"input_schema\":{schema_json}}}")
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

/// Parse `<agd_tool_call>...</agd_tool_call>` blocks and surrounding prose into normalized blocks.
pub fn parse_agy_response_blocks(raw: &str) -> (Vec<ContentBlock>, StopReason) {
    let mut blocks = Vec::new();
    let mut saw_tool_use = false;
    let mut next_call_idx: usize = 1;
    let mut cursor = 0;

    while cursor < raw.len() {
        let rest = &raw[cursor..];
        let Some(rel_start) = rest.find(OPEN_TOOL_TAG) else {
            push_trimmed_text(&mut blocks, rest);
            break;
        };

        let abs_start = cursor + rel_start;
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

/// Streaming filter holding back `<agd_tool_call>...</agd_tool_call>` spans from live `TextDelta`.
#[derive(Debug, Default)]
struct StreamingTagFilter {
    in_tag: bool,
    buf: String,
}

impl StreamingTagFilter {
    fn push(&mut self, chunk: &str, emit: &mut impl FnMut(String)) {
        if chunk.is_empty() {
            return;
        }
        self.buf.push_str(chunk);

        loop {
            if self.in_tag {
                if let Some(idx) = self.buf.find(CLOSE_TOOL_TAG) {
                    self.buf.drain(..idx + CLOSE_TOOL_TAG.len());
                    self.in_tag = false;
                    continue;
                }
                let keep_from = self.buf.len().saturating_sub(CLOSE_TOOL_TAG.len() - 1);
                let mut boundary = keep_from;
                while boundary < self.buf.len() && !self.buf.is_char_boundary(boundary) {
                    boundary += 1;
                }
                if boundary > 0 {
                    self.buf.drain(..boundary);
                }
                break;
            } else if let Some(idx) = self.buf.find(OPEN_TOOL_TAG) {
                if idx > 0 {
                    emit(self.buf[..idx].to_string());
                }
                self.buf.drain(..idx + OPEN_TOOL_TAG.len());
                self.in_tag = true;
            } else if let Some(lt_pos) = self.buf.rfind('<') {
                let tail = &self.buf[lt_pos..];
                if OPEN_TOOL_TAG.starts_with(tail) {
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
        if !self.in_tag && !self.buf.is_empty() {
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

            let temp_dir = SandboxTempDir::create().map_err(|err| {
                ProviderError::Transport(format!("failed to create agy sandbox dir: {err}"))
            })?;

            let mut cmd = Command::new(bin);
            cmd.current_dir(temp_dir.path())
                .arg("--disable-slash-commands");
            if self.config.sandbox {
                cmd.arg("--sandbox");
            }
            if let Some(eff) = opts.reasoning_effort.as_deref().map(str::trim)
                && matches!(eff, "low" | "medium" | "high" | "xhigh" | "max")
            {
                cmd.arg("--effort").arg(eff);
            }
            cmd.arg("--model")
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

            let mut child = cmd.spawn().map_err(|err| {
                ProviderError::Transport(format!("failed to spawn `{bin}`: {err}"))
            })?;

            let mut stdin = child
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

            let envelope = render_agy_prompt_envelope(plan);
            let mut input_line = serde_json::to_string(&json!({
                "event": "user",
                "message": { "content": envelope }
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

            let timeout_dur = Duration::from_millis(opts.timeout_ms.max(1_000));
            let mut state = AgyStreamState::default();

            let io_outcome = tokio::time::timeout(timeout_dur, async {
                let mut lines = BufReader::new(stdout).lines();
                while let Some(line) = lines.next_line().await.map_err(|err| {
                    ProviderError::Transport(format!("failed reading agy stdout: {err}"))
                })? {
                    let trimmed = line.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    state.handle_line(trimmed, on_event)?;
                }
                let status = child.wait().await.map_err(|err| {
                    ProviderError::Transport(format!("failed waiting for agy exit: {err}"))
                })?;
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
                    cleanup_conversation(bin, self.config.clean_conversations, &state.conversation_id)
                        .await;
                    return Err(ProviderError::Transport(format!(
                        "agy call timed out after {}ms",
                        timeout_dur.as_millis()
                    )));
                }
            };

            let stderr_text = stderr_task.await.unwrap_or_default();

            cleanup_conversation(bin, self.config.clean_conversations, &state.conversation_id)
                .await;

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

            Ok(DialectResponse {
                blocks,
                stop_reason,
                usage,
            })
        })
    }
}

#[derive(Default)]
struct AgyStreamState {
    conversation_id: String,
    assembled_text: String,
    tag_filter: StreamingTagFilter,
    usage: UsageReport,
    saw_result: bool,
    result_error: Option<ProviderError>,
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

                if let Some(u) = res.get("usage") {
                    if let Some(v) = u.get("input_tokens").and_then(Value::as_u64) {
                        self.usage.input_tokens = v;
                    }
                    if let Some(v) = u.get("cache_read_tokens").and_then(Value::as_u64) {
                        self.usage.cached_input_tokens = v;
                    }
                    if let Some(v) = u.get("output_tokens").and_then(Value::as_u64) {
                        self.usage.output_tokens = v;
                    }
                    if let Some(v) = u.get("thinking_tokens").and_then(Value::as_u64) {
                        self.usage.reasoning_tokens = v;
                    }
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
    let mut cmd = Command::new(bin);
    cmd.args(["conversations", "clean", "--yes", conversation_id])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let _ = tokio::time::timeout(CLEANUP_TIMEOUT, cmd.status()).await;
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

        let script = format!(
            r#"#!/usr/bin/env python3
import json, sys

if len(sys.argv) >= 2 and sys.argv[1] == "conversations":
    with open({clean_log:?}, "w") as f:
        f.write(" ".join(sys.argv[1:]))
    sys.exit(0)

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
        assert!(sent["message"]["content"]
            .as_str()
            .unwrap()
            .contains("[HARNESS_PROTOCOL]"));

        let recorded_args = std::fs::read_to_string(&args_log).unwrap();
        let args_lines: Vec<&str> = recorded_args.lines().collect();
        assert_eq!(
            args_lines,
            vec![
                "--disable-slash-commands",
                "--sandbox",
                "--effort",
                "medium",
                "--model",
                "gemini-3-flash",
                "--input-format",
                "stream-json",
                "--output-format",
                "stream-json",
                "--print=",
            ]
        );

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
}
