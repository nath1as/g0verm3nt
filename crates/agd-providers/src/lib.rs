#![forbid(unsafe_code)]
#![warn(clippy::all)]

//! Four clean HTTP/SSE wire dialects covering all five `agathodaemon` provider families:
//! - [`anthropic::AnthropicDialect`] — Anthropic (`/v1/messages`) & Synthetic (`/anthropic/v1`)
//! - [`openai_responses::OpenAiResponsesDialect`] — OpenAI (`/v1/responses`)
//! - [`chat_completions::ChatCompletionsDialect`] — Local (`llama.cpp`/`vLLM`/`SGLang`/`Ollama`/`Exo`) & Synthetic (`/openai/v1`)
//! - [`gemini::GeminiDialect`] — Gemini (`streamGenerateContent?alt=sse`, implicit caching)
//!
//! Coordinated by [`router::ModelRouter`] and [`router::LocalSlotGuard`].

pub mod anthropic;
pub mod catalogue;
pub mod codex;
pub mod chat_completions;
pub mod gemini;
pub mod openai_responses;
pub mod router;
pub mod types;

pub use anthropic::{AnthropicConfig, AnthropicDialect};
pub use catalogue::CatalogueKind;
pub use chat_completions::{ChatCompletionsConfig, ChatCompletionsDialect};
pub use gemini::{GeminiConfig, GeminiDialect};
pub use openai_responses::{OpenAiResponsesConfig, OpenAiResponsesDialect};
pub use router::{EndpointProfile, LocalSlotGuard, LocalSlotPolicy, ModelRouter};
pub use types::{
    BoxByteStream, CurlTransport, DialectResponse, GenerateOptions, HttpMethod, HttpRequest,
    HttpTransport,
    MockTransport, ProviderDialect, ProviderError, Result, SseFrame, SseParser, StopReason,
    StreamEvent,
};
