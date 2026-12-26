#![forbid(unsafe_code)]
#![warn(clippy::all)]

//! Pure, zero-IO domain core for the `agathodaemon` Continuum harness.
//!
//! All storage access goes through [`backend::ContinuumBackend`], allowing `agd-aex`
//! (`aexistence`) to plug in directly while keeping core domain logic fast, deterministic,
//! and thoroughly unit-testable.

pub mod aessence_engine;
pub mod apperception;
pub mod backend;
pub mod decider;
pub mod edit;
pub mod elision;
pub mod policy;
pub mod pricing;
pub mod redact;
pub mod resolve;
pub mod schema;
pub mod tool_args;
pub mod wire;

pub use backend::{ContinuumBackend, InMemoryBackend};
pub use schema::{
    ActionReceipt, AssistantStep, AttentionLane, ContentBlock, CoreError, FocusPin, HookConfig,
    HookEvent, HookVerdict, ImageAttachment, InputSource, MalformedArgs, MessageRole, ModelId, MountedShardView,
    ObservedFile, Prop, ProviderId, ReasoningBlob, ReasoningKind, ReceiptStatus, ShardEntry,
    ShardId, StreamExchange, TaintLevel, ToolCall, ToolDef, ToolResult, TurnOutcome,
};
