//! A scripted model for offline runs: an [`HttpTransport`] that answers each request of the
//! Anthropic dialect through a closure, with usage numbers derived from the request's size so
//! that cost, caching and statistics behave like a real run. Used by `agd eval self-test` and the
//! tests; the real run never touches it.

use std::sync::{Arc, Mutex};

use agd_providers::types::ProviderFuture;
use agd_providers::{BoxByteStream, HttpRequest, HttpTransport, ProviderError};
use bytes::Bytes;
use serde_json::{Value, json};

/// What the scripted model sees of one request.
#[derive(Debug, Clone)]
pub struct ScriptedRequest {
    /// Zero-based number of this request on this transport.
    pub index: usize,
    pub body: Value,
}

impl ScriptedRequest {
    /// Number of messages in the request.
    pub fn message_count(&self) -> usize {
        self.body["messages"].as_array().map_or(0, Vec::len)
    }
    /// Names of the tools offered.
    pub fn tool_names(&self) -> Vec<String> {
        self.body["tools"]
            .as_array()
            .map(|a| a.iter().filter_map(|t| t["name"].as_str().map(String::from)).collect())
            .unwrap_or_default()
    }
    /// The text of the first user message (the prompt).
    pub fn first_user_text(&self) -> String {
        let first = &self.body["messages"][0]["content"];
        match first {
            Value::String(s) => s.clone(),
            Value::Array(a) => a.iter().filter_map(|b| b["text"].as_str()).collect::<Vec<_>>().join("\n"),
            _ => String::new(),
        }
    }
    /// Everything the request carries, as one string (to search for markers).
    pub fn text(&self) -> String {
        self.body.to_string()
    }
}

/// What the scripted model answers.
#[derive(Debug, Clone)]
pub enum Reply {
    Text(String),
    /// Tool calls `(id, name, arguments)` with an optional text before them.
    Tools(Vec<(String, String, Value)>),
    /// A provider error (`ContextOverflow` and others).
    Error(ProviderErrorKind),
}

#[derive(Debug, Clone)]
pub enum ProviderErrorKind {
    Transport(String),
    Overflow,
}

type Script = dyn Fn(&ScriptedRequest) -> Reply + Send + Sync;

#[derive(Clone)]
pub struct ScriptedTransport {
    script: Arc<Script>,
    recorded: Arc<Mutex<Vec<ScriptedRequest>>>,
    last_prompt_tokens: Arc<Mutex<u64>>,
}

impl ScriptedTransport {
    pub fn new(script: impl Fn(&ScriptedRequest) -> Reply + Send + Sync + 'static) -> Self {
        Self {
            script: Arc::new(script),
            recorded: Arc::default(),
            last_prompt_tokens: Arc::default(),
        }
    }

    /// Every request seen so far, oldest first.
    pub fn requests(&self) -> Vec<ScriptedRequest> {
        self.recorded.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn call_count(&self) -> usize {
        self.recorded.lock().unwrap_or_else(|e| e.into_inner()).len()
    }
}

fn frame(event: &str, data: Value) -> Bytes {
    Bytes::from(format!("event: {event}\ndata: {data}\n\n"))
}

impl HttpTransport for ScriptedTransport {
    fn post_stream<'a>(&'a self, req: HttpRequest) -> ProviderFuture<'a, agd_providers::Result<BoxByteStream>> {
        let body: Value = serde_json::from_slice(&req.body).unwrap_or(Value::Null);
        let index = {
            let mut g = self.recorded.lock().unwrap_or_else(|e| e.into_inner());
            let i = g.len();
            g.push(ScriptedRequest { index: i, body: body.clone() });
            i
        };
        let request = ScriptedRequest { index, body };
        let reply = (self.script)(&request);
        // Plausible usage: four characters per token; the previous call's prompt is a cache hit
        // (the harness' own breakpoints made it a prefix), the rest is new input.
        let prompt_tokens = (req.body.len() as u64 / 4).max(1);
        let prev = {
            let mut g = self.last_prompt_tokens.lock().unwrap_or_else(|e| e.into_inner());
            let p = *g;
            *g = prompt_tokens;
            p
        };
        let cached = prev.min(prompt_tokens);
        let fresh = prompt_tokens - cached;
        Box::pin(async move {
            let usage = |out: u64| json!({"input_tokens": fresh, "cache_read_input_tokens": cached, "cache_creation_input_tokens": 0, "output_tokens": out});
            let mut chunks: Vec<Bytes> = Vec::new();
            match reply {
                Reply::Error(ProviderErrorKind::Transport(m)) => return Err(ProviderError::Transport(m)),
                Reply::Error(ProviderErrorKind::Overflow) => {
                    return Err(ProviderError::ContextOverflow { actual_tokens: None, message: "scripted overflow".into() });
                }
                Reply::Text(text) => {
                    chunks.push(frame("message_start", json!({"type":"message_start","message":{"id":"m","model":"scripted","role":"assistant","usage":usage(0)}})));
                    chunks.push(frame("content_block_start", json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":text}})));
                    chunks.push(frame("content_block_stop", json!({"type":"content_block_stop","index":0})));
                    chunks.push(frame("message_delta", json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens": (text.len() as u64 / 4).max(1)}})));
                }
                Reply::Tools(calls) => {
                    chunks.push(frame("message_start", json!({"type":"message_start","message":{"id":"m","model":"scripted","role":"assistant","usage":usage(0)}})));
                    for (i, (id, name, args)) in calls.iter().enumerate() {
                        chunks.push(frame("content_block_start", json!({"type":"content_block_start","index":i,"content_block":{"type":"tool_use","id":id,"name":name,"input":args}})));
                        chunks.push(frame("content_block_stop", json!({"type":"content_block_stop","index":i})));
                    }
                    chunks.push(frame("message_delta", json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens": 20 * calls.len() as u64}})));
                }
            }
            chunks.push(frame("message_stop", json!({"type":"message_stop"})));
            let stream = futures::stream::iter(chunks.into_iter().map(Ok));
            Ok(Box::pin(stream) as BoxByteStream)
        })
    }
}
