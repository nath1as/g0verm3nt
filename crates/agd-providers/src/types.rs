//! Shared HTTP/SSE transport, streaming events, and error types for `agd-providers`.

use std::collections::VecDeque;
use std::future::Future;
use std::pin::Pin;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use bytes::Bytes;
use futures::Stream;
use agd_core::pricing::UsageReport;
use agd_core::schema::{ContentBlock, ModelId, ReasoningBlob, ToolCall};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::sync::mpsc;

/// Unified provider error type, explicitly surfacing `413` / `prompt_too_long` for reactive shrinking.
#[derive(Debug, Error)]
pub enum ProviderError {
    #[error("context window overflow (actual_tokens={actual_tokens:?}): {message}")]
    ContextOverflow {
        actual_tokens: Option<usize>,
        message: String,
    },
    #[error("local server slot busy on single-slot endpoint `{endpoint}`")]
    SlotBusy { endpoint: String },
    #[error("HTTP status {status}: {body}")]
    HttpStatus { status: u16, body: String },
    #[error("transport error: {0}")]
    Transport(String),
    #[error("wire decode error: {0}")]
    Decode(String),
    #[error("invalid request configuration: {0}")]
    InvalidConfig(String),
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
}

impl ProviderError {
    /// True for a failure a retry of the identical request can plausibly cure: a curl transport
    /// failure (DNS, refused or reset connection, timeout) or an overload-class HTTP status.
    /// Never for auth or request errors, context overflow, or a quota/usage-limit answer.
    pub fn is_transient(&self) -> bool {
        match self {
            Self::HttpStatus { status, body } => {
                let lower = body.to_ascii_lowercase();
                !(lower.contains("insufficient_quota") || lower.contains("usage limit"))
                    && (matches!(status, 408 | 425 | 429 | 500 | 502 | 503 | 504 | 529)
                        || lower.contains("overloaded"))
            }
            Self::Transport(msg) => msg
                .strip_prefix("curl exited with exit status: ")
                .and_then(|rest| rest.split(':').next())
                .and_then(|code| code.trim().parse::<i32>().ok())
                // 6 DNS, 7 refused, 28 timeout, 35 TLS connect, 52 empty reply, 55/56 send/recv reset.
                .is_some_and(|code| matches!(code, 6 | 7 | 28 | 35 | 52 | 55 | 56)),
            _ => false,
        }
    }
}

pub type Result<T> = std::result::Result<T, ProviderError>;

/// Pinned async stream of raw HTTP response chunks.
pub type BoxByteStream = Pin<Box<dyn Stream<Item = Result<Bytes>> + Send>>;

/// Helper alias for boxed `Send` futures.
pub type ProviderFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Per-call inference options layered onto a materialized `PromptPlan`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GenerateOptions {
    pub max_output_tokens: u32,
    pub temperature: Option<f32>,
    /// Thinking / reasoning budget in tokens (Anthropic / Gemini) or effort hint.
    pub thinking_budget_tokens: Option<u32>,
    pub reasoning_effort: Option<String>,
    /// Stable cache routing key for OpenAI Responses API.
    pub prompt_cache_key: Option<String>,
    /// Optional explicit KV slot ID for `llama.cpp` (`n_parallel >= 2`).
    pub local_slot_id: Option<i32>,
    /// Optional OpenAI-compatible `tool_choice` override (`"auto"`, `"required"`, `"none"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_choice: Option<String>,
    /// Optional `llama.cpp` GBNF grammar string for zero-schema logit-constrained output.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grammar: Option<String>,
    /// Timeout in milliseconds for the HTTP call.
    pub timeout_ms: u64,
}

impl Default for GenerateOptions {
    fn default() -> Self {
        Self {
            max_output_tokens: 8_192,
            temperature: None,
            thinking_budget_tokens: None,
            reasoning_effort: None,
            prompt_cache_key: None,
            local_slot_id: None,
            tool_choice: None,
            grammar: None,
            timeout_ms: 120_000,
        }
    }
}

/// Normalized stop reason across all 4 wire dialects.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopReason {
    EndTurn,
    ToolUse,
    MaxTokens,
    StopSequence,
    SafetyOrRefusal,
    Unknown(String),
}

/// Normalized incremental streaming event emitted while decoding a provider SSE response.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum StreamEvent {
    TextDelta { text: String },
    ReasoningDelta { text: String },
    ReasoningCompleted { blob: ReasoningBlob },
    ToolUseCompleted { call: ToolCall },
    Usage { usage: UsageReport },
    Finished { stop_reason: StopReason },
    /// Emitted by the turn engine (never by a provider) after a tool batch ran: one per
    /// call, in call order. `content` is the raw, unredacted tool output.
    ToolFinished {
        #[serde(default)]
        tool_name: String,
        tool_call_id: String,
        is_error: bool,
        content: String,
    },
    /// An applied steer starts a new user exchange after all events for the preceding one.
    Steered { message: String, node: Option<agd_core::schema::PromptNode>, timestamp_ms: u64 },
    /// Emitted by the turn engine after each completed LLM call (per-call usage).
    CallCompleted { model: ModelId, usage: UsageReport },
    /// Emitted by the turn engine when it performed a context rebase; `trigger` is the
    /// `RebaseTrigger` kind name.
    Rebased { trigger: String },
}

/// Assembled final response from a completed streaming or non-streaming dialect call.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DialectResponse {
    pub blocks: Vec<ContentBlock>,
    pub stop_reason: StopReason,
    pub usage: UsageReport,
}

/// HTTP method of an [`HttpRequest`]. Streaming inference is always `Post`; `Get` is used for
/// model-catalogue listing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum HttpMethod {
    #[default]
    Post,
    Get,
}

impl HttpMethod {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Post => "POST",
            Self::Get => "GET",
        }
    }
}

/// Outbound HTTP request built by a wire dialect.
#[derive(Clone)]
pub struct HttpRequest {
    pub url: String,
    /// `(header_name, header_value)` — kept out of process `argv` by `CurlTransport`.
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    pub timeout_ms: u64,
    /// Defaults to `Post`.
    pub method: HttpMethod,
}

impl std::fmt::Debug for HttpRequest {
    /// Header values (`Authorization`, `x-api-key`) are never printed, only the header names.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HttpRequest")
            .field("method", &self.method)
            .field("url", &self.url)
            .field("header_names", &self.headers.iter().map(|(k, _)| k).collect::<Vec<_>>())
            .field("body_len", &self.body.len())
            .field("timeout_ms", &self.timeout_ms)
            .finish()
    }
}

/// Pluggable HTTP/SSE transport so wire dialects are 100% deterministic in offline tests
/// while using system TLS/HTTP2 in production.
pub trait HttpTransport: Send + Sync {
    fn post_stream<'a>(&'a self, req: HttpRequest) -> ProviderFuture<'a, Result<BoxByteStream>>;
}

/// Production streaming HTTP transport backed by `/usr/bin/curl --config -`.
///
/// Passes URL and secret headers (`Authorization`, `x-api-key`) strictly over `stdin` so
/// credentials NEVER appear in `ps aux` or `/proc/<pid>/cmdline`, and uses `env_clear()`
/// with minimal locale/proxy-safe environment.
#[derive(Debug, Clone, Default)]
pub struct CurlTransport {
    pub curl_bin: Option<String>,
}

impl CurlTransport {
    pub fn new() -> Self {
        Self { curl_bin: None }
    }

    fn escape_curl_config_value(val: &str) -> String {
        let mut out = String::with_capacity(val.len() + 2);
        out.push('"');
        for ch in val.chars() {
            match ch {
                '\\' => out.push_str("\\\\"),
                '"' => out.push_str("\\\""),
                '\n' => out.push_str("\\n"),
                '\r' => out.push_str("\\r"),
                '\t' => out.push_str("\\t"),
                c => out.push(c),
            }
        }
        out.push('"');
        out
    }
}

const CURL_STATUS_SENTINEL: &str = "\n__AGD_HTTP_STATUS__:";

impl HttpTransport for CurlTransport {
    fn post_stream<'a>(&'a self, req: HttpRequest) -> ProviderFuture<'a, Result<BoxByteStream>> {
        Box::pin(async move {
            let bin = self.curl_bin.as_deref().unwrap_or("curl");
            let max_time_secs = (req.timeout_ms.max(1_000) as f64) / 1000.0;

            let mut config = String::new();
            config.push_str(&format!("url = {}\n", Self::escape_curl_config_value(&req.url)));
            config.push_str(&format!("request = \"{}\"\n", req.method.as_str()));
            config.push_str("silent\nshow-error\nno-buffer\n");
            config.push_str(&format!("max-time = {max_time_secs:.3}\n"));
            config.push_str(&format!(
                "write-out = {}\n",
                Self::escape_curl_config_value(&format!("{CURL_STATUS_SENTINEL}%{{http_code}}\n"))
            ));
            for (k, v) in &req.headers {
                config.push_str(&format!(
                    "header = {}\n",
                    Self::escape_curl_config_value(&format!("{k}: {v}"))
                ));
            }

            // A GET has no body; a POST body goes through a 0600 temp file.
            let body_file = if req.method == HttpMethod::Post {
                let body_file = tempfile_in_mem_or_tmp(&req.body).await?;
                let body_path_str = body_file
                    .to_str()
                    .ok_or_else(|| ProviderError::Transport("non-utf8 temp body path".into()))?
                    .to_string();
                config.push_str(&format!(
                    "data-binary = {}\n",
                    Self::escape_curl_config_value(&format!("@{body_path_str}"))
                ));
                body_file
            } else {
                std::path::PathBuf::from("/nonexistent/agd-no-body")
            };

            let mut cmd = Command::new(bin);
            cmd.env_clear();
            for var in [
                "PATH",
                "SSL_CERT_FILE",
                "SSL_CERT_DIR",
                "HTTPS_PROXY",
                "HTTP_PROXY",
                "NO_PROXY",
            ] {
                if let Ok(val) = std::env::var(var) {
                    cmd.env(var, val);
                }
            }
            cmd.arg("--config")
                .arg("-")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true);

            let mut child = cmd
                .spawn()
                .map_err(|e| ProviderError::Transport(format!("failed to spawn curl: {e}")))?;

            if let Some(mut stdin) = child.stdin.take() {
                stdin
                    .write_all(config.as_bytes())
                    .await
                    .map_err(|e| ProviderError::Transport(format!("curl stdin write: {e}")))?;
                drop(stdin);
            }

            let stdout = child
                .stdout
                .take()
                .ok_or_else(|| ProviderError::Transport("missing curl stdout".into()))?;
            let stderr = child
                .stderr
                .take()
                .ok_or_else(|| ProviderError::Transport("missing curl stderr".into()))?;

            let (tx, rx) = mpsc::channel::<Result<Bytes>>(64);
            tokio::spawn(async move {
                let mut reader = BufReader::new(stdout);
                let mut err_reader = BufReader::new(stderr);
                let mut line = Vec::new();
                let mut error_body = Vec::new();
                let mut status_code: Option<u16> = None;

                loop {
                    line.clear();
                    match reader.read_until(b'\n', &mut line).await {
                        Ok(0) => break,
                        Ok(_) => {
                            if let Ok(s) = std::str::from_utf8(&line)
                                && let Some(code_str) =
                                    s.trim_end().strip_prefix(CURL_STATUS_SENTINEL.trim_start())
                                && let Ok(code) = code_str.trim().parse::<u16>()
                            {
                                status_code = Some(code);
                                continue;
                            }
                            error_body.extend_from_slice(&line);
                            if tx.send(Ok(Bytes::copy_from_slice(&line))).await.is_err() {
                                let _ = tokio::fs::remove_file(&body_file).await;
                                return;
                            }
                        }
                        Err(e) => {
                            let _ = tx
                                .send(Err(ProviderError::Transport(format!(
                                    "curl stdout read: {e}"
                                ))))
                                .await;
                            let _ = tokio::fs::remove_file(&body_file).await;
                            return;
                        }
                    }
                }

                let mut stderr_str = String::new();
                let _ = tokio::io::AsyncReadExt::read_to_string(&mut err_reader, &mut stderr_str)
                    .await;
                let wait_res = child.wait().await;
                let _ = tokio::fs::remove_file(&body_file).await;

                if let Some(code) = status_code
                    && code >= 400
                {
                    let body_text = String::from_utf8_lossy(&error_body).into_owned();
                    let err = classify_http_error(code, body_text);
                    let _ = tx.send(Err(err)).await;
                    return;
                }

                if let Ok(exit) = wait_res
                    && !exit.success()
                {
                    let _ = tx
                        .send(Err(ProviderError::Transport(format!(
                            "curl exited with {exit}: {}",
                            stderr_str.trim()
                        ))))
                        .await;
                }
            });

            let stream = futures::stream::unfold(rx, |mut rx| async move {
                rx.recv().await.map(|item| (item, rx))
            });
            Ok(Box::pin(stream) as BoxByteStream)
        })
    }
}

async fn tempfile_in_mem_or_tmp(bytes: &[u8]) -> Result<std::path::PathBuf> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(1);
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let base = if std::path::Path::new("/dev/shm").is_dir() {
        std::path::PathBuf::from("/dev/shm")
    } else {
        std::env::temp_dir()
    };
    let path = base.join(format!("agd-req-{pid}-{seq}.bin"));
    let mut f = tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)
        .await
        .map_err(|e| ProviderError::Transport(format!("create temp request file: {e}")))?;
    f.write_all(bytes)
        .await
        .map_err(|e| ProviderError::Transport(format!("write temp request file: {e}")))?;
    Ok(path)
}

/// Classify HTTP error codes, mapping `413` and known context-length error bodies to
/// [`ProviderError::ContextOverflow`] for reactive Materializer shrinking.
pub fn classify_http_error(status: u16, body: String) -> ProviderError {
    let lower = body.to_ascii_lowercase();
    let is_overflow = status == 413
        || lower.contains("prompt is too long")
        || lower.contains("context_length_exceeded")
        || lower.contains("maximum context length")
        || lower.contains("exceeds the maximum number of tokens")
        || lower.contains("input token count exceeds")
        || lower.contains("exceed_context_size_error")
        || lower.contains("exceeds the available context size");
    if is_overflow {
        let actual_tokens = extract_first_token_number(&lower);
        ProviderError::ContextOverflow {
            actual_tokens,
            message: body,
        }
    } else {
        ProviderError::HttpStatus { status, body }
    }
}

fn extract_first_token_number(lower: &str) -> Option<usize> {
    // Look for patterns like "210450 tokens > 200000" or "resulted in 135000 tokens".
    let tokens: Vec<&str> = lower.split_whitespace().collect();
    for window in tokens.windows(2) {
        if window[1].starts_with("token") {
            let cleaned: String = window[0].chars().filter(|c| c.is_ascii_digit()).collect();
            if let Ok(n) = cleaned.parse::<usize>()
                && n > 0
            {
                return Some(n);
            }
        }
    }
    // Fallback for llama.cpp JSON field `"n_prompt_tokens":16659`.
    if let Some(pos) = lower.find("\"n_prompt_tokens\"") {
        let rest = &lower[pos + "\"n_prompt_tokens\"".len()..];
        if let Some(colon) = rest.find(':') {
            let digits: String = rest[colon + 1..]
                .trim_start()
                .chars()
                .take_while(|c| c.is_ascii_digit())
                .collect();
            if let Ok(n) = digits.parse::<usize>()
                && n > 0
            {
                return Some(n);
            }
        }
    }
    None
}

/// A scripted GET answer: the URL substring it answers, and the chunks or error.
type ScriptedGet = (String, Result<Vec<Bytes>>);

/// Deterministic mock transport recording outbound requests and replaying scripted chunks/errors.
#[derive(Clone, Default)]
pub struct MockTransport {
    recorded: Arc<Mutex<Vec<HttpRequest>>>,
    responses: Arc<Mutex<VecDeque<Result<Vec<Bytes>>>>>,
    /// Scripted answers for GET requests: `(substring of the URL, answer)`; the first match is
    /// consumed. A GET with no match fails like an unscripted POST.
    get_responses: Arc<Mutex<Vec<ScriptedGet>>>,
    /// When set, the `message_start` usage of every POST answer reports the request body's
    /// length divided by this as `input_tokens` (no cache tokens): a provider with that ratio.
    usage_chars_per_token: Arc<Mutex<Option<f64>>>,
}

impl MockTransport {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push_sse_chunks(&self, chunks: impl IntoIterator<Item = impl Into<Bytes>>) {
        let vec = chunks.into_iter().map(Into::into).collect();
        self.responses.lock().unwrap().push_back(Ok(vec));
    }

    /// Make scripted Anthropic answers report usage that implies `cpt` request bytes per token.
    pub fn with_usage_chars_per_token(self, cpt: f64) -> Self {
        *self.usage_chars_per_token.lock().unwrap() = Some(cpt);
        self
    }

    pub fn push_error(&self, err: ProviderError) {
        self.responses.lock().unwrap().push_back(Err(err));
    }

    /// Script the answer to the next GET whose URL contains `url_contains`.
    pub fn push_get_body(&self, url_contains: &str, body: impl Into<Bytes>) {
        self.get_responses.lock().unwrap().push((url_contains.to_string(), Ok(vec![body.into()])));
    }

    /// Script a failure for the next GET whose URL contains `url_contains`.
    pub fn push_get_error(&self, url_contains: &str, err: ProviderError) {
        self.get_responses.lock().unwrap().push((url_contains.to_string(), Err(err)));
    }

    pub fn take_recorded(&self) -> Vec<HttpRequest> {
        std::mem::take(&mut *self.recorded.lock().unwrap())
    }
}

impl HttpTransport for MockTransport {
    fn post_stream<'a>(&'a self, req: HttpRequest) -> ProviderFuture<'a, Result<BoxByteStream>> {
        let method = req.method;
        let url = req.url.clone();
        let body_len = req.body.len();
        self.recorded.lock().unwrap().push(req);
        let next = if method == HttpMethod::Get {
            let mut gets = self.get_responses.lock().unwrap();
            match gets.iter().position(|(needle, _)| url.contains(needle.as_str())) {
                Some(i) => gets.remove(i).1,
                None => Err(ProviderError::Transport("no scripted mock GET response".into())),
            }
        } else {
            self.responses.lock().unwrap().pop_front().unwrap_or_else(|| Err(ProviderError::Transport("no scripted mock response".into())))
        };
        let usage_cpt = *self.usage_chars_per_token.lock().unwrap();
        Box::pin(async move {
            let mut chunks = next?;
            if let Some(cpt) = usage_cpt {
                for chunk in &mut chunks {
                    let Ok(text) = std::str::from_utf8(chunk) else { continue };
                    let Some(data) = text.strip_prefix("event: message_start\ndata: ") else { continue };
                    let Ok(mut v) = serde_json::from_str::<serde_json::Value>(data.trim()) else { continue };
                    v["message"]["usage"] = serde_json::json!({
                        "input_tokens": (body_len as f64 / cpt).round() as u64,
                        "cache_read_input_tokens": 0,
                        "cache_creation_input_tokens": 0,
                        "output_tokens": 0,
                    });
                    *chunk = Bytes::from(format!("event: message_start\ndata: {v}\n\n"));
                }
            }
            let stream = futures::stream::iter(chunks.into_iter().map(Ok));
            Ok(Box::pin(stream) as BoxByteStream)
        })
    }
}

/// One parsed Server-Sent Events (`text/event-stream`) frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SseFrame {
    pub event: Option<String>,
    pub data: String,
}

/// Incremental byte-chunk SSE parser handling arbitrary chunk splits and `\r\n` / `\n` endings.
#[derive(Debug, Default)]
pub struct SseParser {
    buf: Vec<u8>,
    cur_event: Option<String>,
    cur_data: Vec<String>,
}

impl SseParser {
    pub fn new() -> Self {
        Self::default()
    }

    /// Feed raw bytes and drain any completed SSE frames.
    pub fn push(&mut self, chunk: &[u8]) -> Result<Vec<SseFrame>> {
        self.buf.extend_from_slice(chunk);
        let mut frames = Vec::new();

        while let Some(nl_pos) = self.buf.iter().position(|&b| b == b'\n') {
            let mut line_bytes: Vec<u8> = self.buf.drain(..=nl_pos).collect();
            if line_bytes.last() == Some(&b'\n') {
                line_bytes.pop();
            }
            if line_bytes.last() == Some(&b'\r') {
                line_bytes.pop();
            }

            if line_bytes.is_empty() {
                if !self.cur_data.is_empty() || self.cur_event.is_some() {
                    frames.push(SseFrame {
                        event: self.cur_event.take(),
                        data: self.cur_data.join("\n"),
                    });
                    self.cur_data.clear();
                }
                continue;
            }

            let line = std::str::from_utf8(&line_bytes)
                .map_err(|e| ProviderError::Decode(format!("invalid UTF-8 in SSE line: {e}")))?;

            if line.starts_with(':') {
                continue;
            }
            if let Some(rest) = line.strip_prefix("event:") {
                self.cur_event = Some(rest.strip_prefix(' ').unwrap_or(rest).to_string());
            } else if let Some(rest) = line.strip_prefix("data:") {
                self.cur_data
                    .push(rest.strip_prefix(' ').unwrap_or(rest).to_string());
            }
        }

        Ok(frames)
    }

    /// Flush any trailing frame when the stream closes without a final blank line.
    pub fn finish(&mut self) -> Option<SseFrame> {
        if !self.buf.is_empty()
            && let Ok(line) = std::str::from_utf8(&self.buf)
        {
            let trimmed = line.trim_end_matches(['\r', '\n']);
            if let Some(rest) = trimmed.strip_prefix("data:") {
                self.cur_data
                    .push(rest.strip_prefix(' ').unwrap_or(rest).to_string());
            }
            self.buf.clear();
        }
        if !self.cur_data.is_empty() || self.cur_event.is_some() {
            let data = std::mem::take(&mut self.cur_data).join("\n");
            Some(SseFrame {
                event: self.cur_event.take(),
                data,
            })
        } else {
            None
        }
    }
}

/// Common trait implemented by all four wire dialects.
pub trait ProviderDialect: Send + Sync {
    /// Encode a materialized [`agd_core::resolve::PromptPlan`] into an outbound [`HttpRequest`].
    fn build_request(
        &self,
        model: &str,
        plan: &agd_core::resolve::PromptPlan,
        opts: &GenerateOptions,
    ) -> Result<HttpRequest>;

    /// Execute a streaming inference call against `transport`, invoking `on_event` incrementally
    /// and returning the assembled [`DialectResponse`] with latency filled in.
    fn generate<'a>(
        &'a self,
        transport: &'a dyn HttpTransport,
        model: &'a str,
        plan: &'a agd_core::resolve::PromptPlan,
        opts: &'a GenerateOptions,
        on_event: &'a mut (dyn FnMut(StreamEvent) + Send),
    ) -> ProviderFuture<'a, Result<DialectResponse>>;
}

/// Measure elapsed milliseconds cleanly with saturating u64 conversion.
pub fn elapsed_ms(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}

/// Shared cases for the per-dialect "malformed tool arguments" tests.
#[cfg(test)]
pub(crate) mod arg_cases {
    use agd_core::schema::{ToolCall, ToolDef};
    use serde_json::json;

    /// `read_file`, with a strict schema (`path` is a required string) or a lax one.
    pub fn tool(strict: bool) -> ToolDef {
        ToolDef {
            name: "read_file".into(),
            description: "Read".into(),
            input_schema: if strict {
                json!({"type":"object","properties":{"path":{"type":"string"}},"required":["path"]})
            } else {
                json!({"type":"object"})
            },
        }
    }

    /// Raw argument text and whether a strict schema lets the safe repair fix it.
    pub const CASES: &[(&str, bool)] = &[
        ("not json at all", false),
        (r#"["src/lib.rs"]"#, false),
        (r#"{"path":"src/li"#, false),
        (r#"{"path": src/lib.rs}"#, true),
    ];

    pub fn check(call: &ToolCall, raw: &str, strict: bool, repairable: bool) {
        assert_eq!(call.name, "read_file", "{raw}");
        if strict && repairable {
            assert_eq!(call.arguments, json!({"path":"src/lib.rs"}), "{raw}");
            assert!(call.repaired && call.malformed.is_none(), "{raw}");
        } else {
            assert_eq!(call.arguments, json!({}), "{raw}");
            assert!(!call.repaired, "{raw}");
            let m = call.malformed.as_ref().unwrap_or_else(|| panic!("{raw} not marked"));
            assert_eq!(m.raw, raw);
            assert!(!m.error.is_empty());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn curl_transport_sends_a_get_without_a_body_and_with_headers() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let mut buf = [0u8; 4096];
            let n = sock.read(&mut buf).unwrap();
            let seen = String::from_utf8_lossy(&buf[..n]).into_owned();
            let body = r#"{"data":[{"id":"m1"}]}"#;
            write!(
                sock,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
            seen
        });
        let req = HttpRequest {
            url: format!("http://127.0.0.1:{port}/v1/models"),
            headers: vec![("x-api-key".into(), "k-123".into())],
            body: Vec::new(),
            timeout_ms: 5000,
            method: HttpMethod::Get,
        };
        let mut stream = CurlTransport::new().post_stream(req).await.unwrap();
        let mut got = Vec::new();
        while let Some(chunk) = futures::StreamExt::next(&mut stream).await {
            got.extend_from_slice(&chunk.unwrap());
        }
        assert_eq!(String::from_utf8(got).unwrap().trim(), r#"{"data":[{"id":"m1"}]}"#);
        let seen = server.join().unwrap().to_ascii_lowercase();
        assert!(seen.starts_with("get /v1/models "), "{seen}");
        assert!(seen.contains("x-api-key: k-123"));
        assert!(!seen.contains("content-length: ") || seen.contains("content-length: 0"));
    }


    #[test]
    fn sse_parser_handles_split_chunks_and_crlf() {
        let mut p = SseParser::new();
        assert!(p.push(b"event: content_block_").unwrap().is_empty());
        let frames = p
            .push(b"delta\r\ndata: {\"a\":1}\r\ndata: {\"b\":2}\r\n\r\n")
            .unwrap();
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].event.as_deref(), Some("content_block_delta"));
        assert_eq!(frames[0].data, "{\"a\":1}\n{\"b\":2}");
    }

    #[test]
    fn transient_classification() {
        let t = |m: &str| ProviderError::Transport(m.into()).is_transient();
        assert!(t("curl exited with exit status: 28: curl: (28) Operation timed out"));
        assert!(t("curl exited with exit status: 7: refused"));
        assert!(!t("curl exited with exit status: 60: ssl cert"));
        assert!(!t("Codex CLI timed out"));
        let h = |status, body: &str| ProviderError::HttpStatus { status, body: body.into() }.is_transient();
        assert!(h(503, "") && h(429, "slow down") && h(529, "") && h(400, "Overloaded"));
        assert!(!h(401, "") && !h(400, "bad") && !h(429, "insufficient_quota"));
    }

    #[test]
    fn classify_http_error_detects_413_and_context_overflow_messages() {
        let err = classify_http_error(
            400,
            r#"{"error":{"message":"prompt is too long: 214500 tokens > 200000 maximum"}}"#.into(),
        );
        match err {
            ProviderError::ContextOverflow { actual_tokens, .. } => {
                assert_eq!(actual_tokens, Some(214_500));
            }
            other => panic!("expected ContextOverflow, got {other:?}"),
        }
    }

    #[test]
    fn classify_http_error_detects_llama_cpp_exceed_context_size_error() {
        let err = classify_http_error(
            400,
            r#"{"error":{"code":400,"message":"request (16659 tokens) exceeds the available context size (16384 tokens), try increasing it","type":"exceed_context_size_error","n_prompt_tokens":16659,"n_ctx":16384}}"#.into(),
        );
        match err {
            ProviderError::ContextOverflow { actual_tokens, .. } => {
                assert_eq!(actual_tokens, Some(16_659));
            }
            other => panic!("expected ContextOverflow, got {other:?}"),
        }
    }
}
