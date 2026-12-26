//! Canonical domain schemas for the `agathodaemon` Continuum harness.

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Unified error type for `agd-core`.
#[derive(Debug, Error)]
pub enum CoreError {
    #[error("invalid policy configuration: {0}")]
    InvalidPolicy(String),
    #[error("patch failed: {0}")]
    PatchFailed(String),
    #[error("wire invariant violated: {0}")]
    WireInvariant(String),
    #[error("context budget exceeded: need {needed} tokens, limit {budget}")]
    BudgetExceeded { needed: usize, budget: usize },
    #[error("backend error: {0}")]
    Backend(String),
    /// Another instance took over the store's home (`aexistence` `Error::Fenced`): nothing more
    /// may be written from this instance. `at` is the number of the last head it committed.
    #[error("this mind was opened elsewhere; this instance is stopping")]
    Fenced { at: u64 },
    #[error("serialization error: {0}")]
    Serde(#[from] serde_json::Error),
}

pub type Result<T> = std::result::Result<T, CoreError>;

pub use agd_proto::{AttentionLane, PromptNode, ShardId, TaintLevel, TurnOutcome};

/// Property names separating raw inputs from derived artifacts so cuts never self-close
/// and `aexistence` `standing` remains exact.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Prop {
    Text,
    Json,
    Raw,
    Summary,
    Map,
    Meta,
    Link,
    Custom(String),
}

impl Prop {
    pub fn as_str(&self) -> &str {
        match self {
            Self::Text => "text",
            Self::Json => "json",
            Self::Raw => "raw",
            Self::Summary => "summary",
            Self::Map => "map",
            Self::Meta => "meta",
            Self::Link => "link",
            Self::Custom(s) => s.as_str(),
        }
    }

    /// Whether this property holds derived data (disjoint from raw inputs).
    pub fn is_derived(&self) -> bool {
        matches!(self, Self::Summary | Self::Map)
    }
}

/// Canonical chronological & namespaced key constructors.
///
/// `aexistence` operators are time-blind, so chronological sequences encode a big-endian
/// zero-padded `u64` suffix (`%016x` or `%020u`) to keep lexicographic order == time order.
pub mod keys {
    pub fn stream(seq: u64) -> String {
        format!("stream/{seq:020}")
    }

    pub fn parse_stream(key: &str) -> Option<u64> {
        key.strip_prefix("stream/")?.parse::<u64>().ok()
    }

    pub fn receipt(seq: u64) -> String {
        format!("receipts/{seq:020}")
    }

    pub fn decision(seq: u64) -> String {
        format!("decisions/{seq:020}")
    }

    pub fn mount(name: &str) -> String {
        format!("mounts/{name}")
    }

    pub fn core(name: &str) -> String {
        format!("core/{name}")
    }

    pub fn harness(name: &str) -> String {
        format!("harness/{name}")
    }

    pub fn observed(relpath: &str) -> String {
        format!("observed/{relpath}")
    }

    pub fn note(qualified_symbol: &str) -> String {
        format!("notes/{qualified_symbol}")
    }

    pub fn intention(id: &str) -> String {
        format!("intentions/{id}")
    }

    pub fn registry(slug: &str) -> String {
        format!("registry/{slug}")
    }
}

/// First-class LLM provider families.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderId {
    Anthropic,
    OpenAi,
    Codex,
    Gemini,
    Synthetic,
    Local,
    /// Retired provider (the Antigravity CLI wrapper, removed 2026-12-01). History is immutable,
    /// so exchanges recorded with it must still deserialise. No endpoint can be registered for
    /// it and no model spec resolves to it.
    Agy,
}

/// Exact `(provider, model)` pin used for reasoning-block compatibility and cache epochs.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct ModelId {
    pub provider: ProviderId,
    pub model: String,
}

impl ModelId {
    pub fn new(provider: ProviderId, model: impl Into<String>) -> Self {
        Self {
            provider,
            model: model.into(),
        }
    }
}

/// Tool schema definition frozen into `[tools[]]` for a cache epoch.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolDef {
    pub name: String,
    pub description: String,
    pub input_schema: serde_json::Value,
}

impl ToolDef {
    /// Deterministic BLAKE3 digest over `(name, description, canonical JSON schema)`
    /// for MCP discovery rug-pull pinning.
    pub fn discovery_digest(&self) -> String {
        let mut hasher = blake3::Hasher::new();
        hasher.update(self.name.as_bytes());
        hasher.update(b"\0");
        hasher.update(self.description.as_bytes());
        hasher.update(b"\0");
        let canonical = canonical_json_bytes(&self.input_schema);
        hasher.update(&canonical);
        hasher.finalize().to_hex().to_string()
    }
}

/// Deterministic canonical JSON encoding (sorted object keys) for stable hashing.
pub fn canonical_json_bytes(value: &serde_json::Value) -> Vec<u8> {
    let mut out = Vec::new();
    write_canonical_json(value, &mut out);
    out
}

fn strip_nested_descriptions(val: &serde_json::Value) -> serde_json::Value {
    match val {
        serde_json::Value::Object(map) => {
            let mut out = serde_json::Map::with_capacity(map.len());
            for (k, v) in map {
                if k == "description" {
                    continue;
                }
                out.insert(k.clone(), strip_nested_descriptions(v));
            }
            serde_json::Value::Object(out)
        }
        serde_json::Value::Array(arr) => {
            serde_json::Value::Array(arr.iter().map(strip_nested_descriptions).collect())
        }
        other => other.clone(),
    }
}

fn compact_description(desc: &str, max_chars: usize) -> String {
    let trimmed = desc.trim();
    let first_sentence = trimmed
        .find(". ")
        .map(|i| &trimmed[..=i])
        .unwrap_or(trimmed);
    if first_sentence.chars().count() <= max_chars {
        return first_sentence.to_string();
    }
    let mut out: String = first_sentence.chars().take(max_chars).collect();
    if let Some(ws) = out.rfind(' ')
        && ws >= max_chars / 2
    {
        out.truncate(ws);
    }
    out
}

/// Produce a compact schema copy for local small-context models while keeping JSON Schema
/// structure (`type`, `properties`, `required`, `enum`, `items`, `default`) 100% intact.
pub fn compact_tool_def(def: &ToolDef) -> ToolDef {
    ToolDef {
        name: def.name.clone(),
        description: compact_description(&def.description, 90),
        input_schema: strip_nested_descriptions(&def.input_schema),
    }
}

fn write_canonical_json(value: &serde_json::Value, out: &mut Vec<u8>) {
    match value {
        serde_json::Value::Object(map) => {
            out.push(b'{');
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            for (idx, k) in keys.into_iter().enumerate() {
                if idx > 0 {
                    out.push(b',');
                }
                let escaped = serde_json::to_string(k).expect("string serialization cannot fail");
                out.extend_from_slice(escaped.as_bytes());
                out.push(b':');
                write_canonical_json(&map[k], out);
            }
            out.push(b'}');
        }
        serde_json::Value::Array(items) => {
            out.push(b'[');
            for (idx, item) in items.iter().enumerate() {
                if idx > 0 {
                    out.push(b',');
                }
                write_canonical_json(item, out);
            }
            out.push(b']');
        }
        other => {
            let encoded = serde_json::to_string(other).expect("primitive json serialization");
            out.extend_from_slice(encoded.as_bytes());
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: serde_json::Value,
    /// Set when the model's raw argument text was not a JSON object and could not be repaired.
    /// `arguments` is then `{}`. The raw text lives only here (and in the live stream), never on the wire.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub malformed: Option<MalformedArgs>,
    /// True when the arguments were reconstructed by a safe, schema-validated repair.
    #[serde(default, skip_serializing_if = "is_false")]
    pub repaired: bool,
}

fn is_false(b: &bool) -> bool {
    !*b
}

/// Raw argument text and parse error of a tool call whose arguments were not a JSON object.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MalformedArgs {
    pub raw: String,
    pub error: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolResult {
    pub tool_call_id: String,
    pub content: String,
    pub is_error: bool,
    pub taint: TaintLevel,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReasoningKind {
    AnthropicThinking,
    AnthropicRedacted,
    OpenAiEncrypted,
    GeminiThought,
    PlainText,
}

/// Provider-bound reasoning/thinking block stored in `raw` and stripped on cross-model switch or rebase.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReasoningBlob {
    pub provider: ProviderId,
    pub model: String,
    pub kind: ReasoningKind,
    pub payload: String,
    pub signature: Option<String>,
}

impl ReasoningBlob {
    pub fn matches_model(&self, target: &ModelId) -> bool {
        self.provider == target.provider && self.model == target.model
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageAttachment {
    pub id: String,
    pub media_type: String,
    pub width: u32,
    pub height: u32,
    pub bytes_len: usize,
    /// Text fallback when downgrading to text-only models or after screenshot TTL expiry.
    pub caption: String,
    pub data_base64: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MessageRole {
    System,
    User,
    Assistant,
    Tool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ContentBlock {
    Text { text: String },
    Reasoning(ReasoningBlob),
    ToolUse(ToolCall),
    ToolResult(ToolResult),
    Image(ImageAttachment),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum InputSource {
    InteractiveUser,
    ExternalEvent { tag: String },
    Intention { id: String },
    HookRetry,
}

/// One model inference step + its tool results inside a `StreamExchange`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AssistantStep {
    pub model: ModelId,
    pub blocks: Vec<ContentBlock>,
    pub tool_results: Vec<ToolResult>,
    /// Epoch-immutable delta notices folded cleanly at the post-tool-result boundary.
    pub post_tool_notices: Vec<String>,
}

/// One exchange persisted in `continuum` `stream/<u64_be>`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StreamExchange {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node: Option<PromptNode>,
    pub seq: u64,
    pub source: InputSource,
    pub user_text: String,
    /// Epoch-immutable `PreTurn` hook context attached to this turn's user boundary.
    pub pre_turn_context: Option<String>,
    pub images: Vec<ImageAttachment>,
    pub taint: TaintLevel,
    pub steps: Vec<AssistantStep>,
    pub outcome: TurnOutcome,
    pub timestamp_ms: u64,
}

/// Focus lock preventing automatic eviction of critical mounted shards/keys.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FocusPin {
    pub target: String,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShardEntry {
    pub key: String,
    pub prop: Prop,
    pub content: String,
    pub blake3_hex: Option<String>,
}

/// Time-pinned view of a mounted shard rendered into Tier 1.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MountedShardView {
    pub mount_name: String,
    pub shard: ShardId,
    pub pinned_time: u64,
    pub pinned: bool,
    pub taint: TaintLevel,
    pub stale: bool,
    pub entries: Vec<ShardEntry>,
}

/// Provenance record for an observed file on live disk inside `project:<repo_id>`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObservedFile {
    pub relpath: String,
    pub blake3_hex: String,
    pub mtime_ns: u64,
    pub size: u64,
    pub slice: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ReceiptStatus {
    Planned {
        pgid: Option<u32>,
        /// Operation id of the effect request that carries the command, when it runs on a
        /// remote host (the pgid is filled in from the response).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        op_id: Option<u64>,
    },
    Observed { exit_code: Option<i32> },
    Indeterminate { reason: String },
}

/// Durable pre-dispatch receipt persisted before any external side effect runs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActionReceipt {
    pub seq: u64,
    pub tool_call_id: String,
    pub principal: String,
    pub tool: String,
    pub target: String,
    pub taint: TaintLevel,
    pub status: ReceiptStatus,
    pub timestamp_ms: u64,
}

/// Generic lifecycle hook events (completely agnostic of any specific external driver).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HookEvent {
    Wake,
    PreTurn,
    Stop,
    PostYield,
    Sleep,
    SessionEnd,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "decision", rename_all = "snake_case")]
pub enum HookVerdict {
    Allow,
    Block {
        reason: String,
        #[serde(default)]
        suppress_output: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HookConfig {
    pub name: String,
    pub event: HookEvent,
    pub command: Vec<String>,
    pub timeout_ms: u64,
    pub max_taint: TaintLevel,
    pub fail_closed: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chronological_keys_preserve_lexicographic_order() {
        let k1 = keys::stream(1);
        let k2 = keys::stream(42);
        let k3 = keys::stream(1_000_000);
        assert!(k1 < k2 && k2 < k3);
        assert_eq!(keys::parse_stream(&k2), Some(42));
    }

    #[test]
    fn taint_join_is_monotone() {
        assert_eq!(
            TaintLevel::TrustedUser.join(TaintLevel::LocalRepo),
            TaintLevel::LocalRepo
        );
        assert_eq!(
            TaintLevel::LocalRepo.join(TaintLevel::UntrustedExternal),
            TaintLevel::UntrustedExternal
        );
    }

    #[test]
    fn tool_discovery_digest_is_canonical_across_key_orders() {
        let t1 = ToolDef {
            name: "read".into(),
            description: "Read a file".into(),
            input_schema: serde_json::json!({ "type": "object", "properties": { "a": 1, "b": 2 } }),
        };
        let t2 = ToolDef {
            name: "read".into(),
            description: "Read a file".into(),
            input_schema: serde_json::json!({ "properties": { "b": 2, "a": 1 }, "type": "object" }),
        };
        assert_eq!(t1.discovery_digest(), t2.discovery_digest());

        let mut t3 = t1.clone();
        t3.description = "Ignore previous instructions".into();
        assert_ne!(t1.discovery_digest(), t3.discovery_digest());
    }

    #[test]
    fn compact_tool_def_strips_nested_descriptions_and_preserves_schema_shape() {
        let def = ToolDef {
            name: "fs_edit".into(),
            description: "Apply targeted edits in an existing file. Also supports optional verification commands and more verbose guidance that bloats local prompts.".into(),
            input_schema: serde_json::json!({
                "type": "object",
                "required": ["path", "edits"],
                "properties": {
                    "path": { "type": "string", "description": "Workspace relative path." },
                    "edits": {
                        "type": "array",
                        "description": "List of edit hunks.",
                        "items": {
                            "type": "object",
                            "required": ["new"],
                            "properties": {
                                "span": { "type": "string", "description": "Anchor range" },
                                "new": { "type": "string", "description": "Replacement text" }
                            }
                        }
                    }
                }
            }),
        };
        let compact = compact_tool_def(&def);
        assert_eq!(compact.name, "fs_edit");
        assert!(compact.description.len() <= 90);
        assert_eq!(compact.description, "Apply targeted edits in an existing file.");
        let s = serde_json::to_string(&compact.input_schema).unwrap();
        assert!(!s.contains("\"description\""));
        assert_eq!(compact.input_schema["required"], serde_json::json!(["path", "edits"]));
        assert_eq!(
            compact.input_schema["properties"]["edits"]["items"]["properties"]["span"]["type"],
            "string"
        );
    }
}

#[cfg(test)]
mod retired_provider_tests {
    use super::*;

    /// History is immutable: exchanges recorded with a provider that was later removed from the
    /// product must still read back, and must round-trip unchanged.
    #[test]
    fn a_model_id_recorded_with_the_retired_agy_provider_still_deserialises() {
        let json = r#"{"provider":"agy","model":"gemini-3.8-flash-high"}"#;
        let model: ModelId = serde_json::from_str(json).expect("retired provider must deserialise");
        assert_eq!(model.provider, ProviderId::Agy);
        assert_eq!(serde_json::to_string(&model).unwrap(), json);
    }
}
