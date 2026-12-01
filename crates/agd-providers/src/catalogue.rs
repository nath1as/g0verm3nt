//! Model-catalogue listing: the `GET` request each provider answers with its model ids, and a
//! lenient parser for the answers.
//!
//! The URL of each request is derived from the same configured base URL the provider's dialect
//! builds its POST URL from (see each dialect's `endpoint_url`), so a custom base URL reaches
//! the same host and path prefix. Keys travel in headers only. Nothing here returns or logs a
//! response body: [`fetch_catalogue`] reports a failure as a [`CatalogueError`] that carries at
//! most an HTTP status code.

use std::time::Duration;

use bytes::BytesMut;
use futures::StreamExt;
use serde_json::Value;

use crate::types::{HttpMethod, HttpRequest, HttpTransport, ProviderError};

/// Largest catalogue answer read (a bound against a hostile or broken endpoint).
const MAX_BODY_BYTES: usize = 4 * 1024 * 1024;
/// Most ids kept from one catalogue.
const MAX_IDS: usize = 1000;

/// Which listing shape and auth a provider uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CatalogueKind {
    /// `GET {base}/v1/models`, `x-api-key` + `anthropic-version`; `data[].id`.
    Anthropic,
    /// `GET {base}/models` under the Responses base, `Authorization: Bearer`; `data[].id`.
    OpenAi,
    /// `GET {base}/v1beta/models`, `x-goog-api-key`; `models[].name`.
    Gemini,
    /// `GET {openai_base_url}/models`, `Authorization: Bearer`; `data[].id`.
    Synthetic,
}

/// Why a catalogue could not be fetched. Never carries a response body or a key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CatalogueError {
    Timeout,
    Transport,
    Status(u16),
    TooLarge,
    Unparseable,
}

fn trim_base(base: &str) -> &str {
    base.trim().trim_end_matches('/')
}

/// The listing URL for `kind`, from the dialect's configured `base_url`.
pub fn catalogue_url(kind: CatalogueKind, base_url: &str) -> Option<String> {
    let base = trim_base(base_url);
    if base.is_empty() {
        return None;
    }
    Some(match kind {
        CatalogueKind::Anthropic => {
            let root = base.strip_suffix("/messages").unwrap_or(base);
            if root.ends_with("/v1") {
                format!("{root}/models?limit=1000")
            } else {
                format!("{root}/v1/models?limit=1000")
            }
        }
        CatalogueKind::OpenAi => {
            let root = base.strip_suffix("/responses").unwrap_or(base);
            format!("{root}/models")
        }
        CatalogueKind::Gemini => {
            let root = if let Some(i) = base.find("/models/") {
                format!("{}/models", &base[..i])
            } else if base.ends_with("/models") {
                base.to_string()
            } else if base.ends_with("/v1beta") || base.ends_with("/v1") || base.ends_with("/v1alpha") {
                format!("{base}/models")
            } else {
                format!("{base}/v1beta/models")
            };
            format!("{root}?pageSize=1000")
        }
        CatalogueKind::Synthetic => {
            let root = base.strip_suffix("/chat/completions").unwrap_or(base);
            if root.ends_with("/v1") {
                format!("{root}/models")
            } else {
                format!("{root}/v1/models")
            }
        }
    })
}

/// The GET request for `kind`. The key goes in a header, never in the URL.
pub fn catalogue_request(
    kind: CatalogueKind,
    base_url: &str,
    key: &str,
    timeout: Duration,
) -> Option<HttpRequest> {
    let url = catalogue_url(kind, base_url)?;
    let mut headers = vec![("accept".to_string(), "application/json".to_string())];
    match kind {
        CatalogueKind::Anthropic => {
            headers.push(("anthropic-version".into(), "2023-06-01".into()));
            headers.push(("x-api-key".into(), key.to_string()));
        }
        CatalogueKind::OpenAi | CatalogueKind::Synthetic => {
            headers.push(("authorization".into(), format!("Bearer {key}")));
        }
        CatalogueKind::Gemini => {
            headers.push(("x-goog-api-key".into(), key.to_string()));
        }
    }
    Some(HttpRequest {
        url,
        headers,
        body: Vec::new(),
        timeout_ms: u64::try_from(timeout.as_millis()).unwrap_or(5_000).max(1),
        method: HttpMethod::Get,
    })
}

/// Ids in the OpenAI listing that are not chat models (embeddings, speech, images).
const OPENAI_SKIP: [&str; 9] = [
    "embedding", "whisper", "tts", "dall-e", "moderation", "transcribe", "audio", "realtime", "image",
];

fn usable_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 200 && !id.chars().any(|c| c.is_control() || c.is_whitespace())
}

/// Model ids from a catalogue answer, or `None` when the body is not a usable listing.
pub fn parse_catalogue(kind: CatalogueKind, body: &[u8]) -> Option<Vec<String>> {
    let value: Value = serde_json::from_slice(body).ok()?;
    let mut ids: Vec<String> = Vec::new();
    match kind {
        CatalogueKind::Anthropic | CatalogueKind::OpenAi | CatalogueKind::Synthetic => {
            for item in value.get("data")?.as_array()? {
                let Some(id) = item.get("id").and_then(Value::as_str) else {
                    continue;
                };
                let id = id.trim();
                if kind == CatalogueKind::OpenAi {
                    let lower = id.to_ascii_lowercase();
                    if OPENAI_SKIP.iter().any(|s| lower.contains(s)) {
                        continue;
                    }
                }
                if usable_id(id) {
                    ids.push(id.to_string());
                }
            }
        }
        CatalogueKind::Gemini => {
            for item in value.get("models")?.as_array()? {
                let Some(name) = item.get("name").and_then(Value::as_str) else {
                    continue;
                };
                if let Some(methods) = item.get("supportedGenerationMethods").and_then(Value::as_array)
                    && !methods.iter().any(|m| m.as_str() == Some("generateContent"))
                {
                    continue;
                }
                let name = name.trim();
                let name = name.strip_prefix("models/").unwrap_or(name);
                if usable_id(name) {
                    ids.push(name.to_string());
                }
            }
        }
    }
    let mut seen = std::collections::HashSet::new();
    ids.retain(|id| seen.insert(id.clone()));
    ids.truncate(MAX_IDS);
    if ids.is_empty() { None } else { Some(ids) }
}

/// Run `req` and parse the answer. Bounded by `timeout`; every failure is a [`CatalogueError`].
pub async fn fetch_catalogue(
    transport: &dyn HttpTransport,
    kind: CatalogueKind,
    req: HttpRequest,
    timeout: Duration,
) -> Result<Vec<String>, CatalogueError> {
    let work = async {
        let mut stream = transport.post_stream(req).await.map_err(|e| match e {
            ProviderError::HttpStatus { status, .. } => CatalogueError::Status(status),
            _ => CatalogueError::Transport,
        })?;
        let mut body = BytesMut::new();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|e| match e {
                ProviderError::HttpStatus { status, .. } => CatalogueError::Status(status),
                _ => CatalogueError::Transport,
            })?;
            if body.len() + chunk.len() > MAX_BODY_BYTES {
                return Err(CatalogueError::TooLarge);
            }
            body.extend_from_slice(&chunk);
        }
        parse_catalogue(kind, &body).ok_or(CatalogueError::Unparseable)
    };
    tokio::time::timeout(timeout, work).await.map_err(|_| CatalogueError::Timeout)?
}

#[cfg(test)]
mod tests {
    use super::*;

    fn url(kind: CatalogueKind, base: &str) -> String {
        catalogue_url(kind, base).unwrap()
    }

    #[test]
    fn urls_follow_the_dialects_base_url_rules() {
        use CatalogueKind::*;
        assert_eq!(url(Anthropic, "https://api.anthropic.com"), "https://api.anthropic.com/v1/models?limit=1000");
        assert_eq!(url(Anthropic, "https://api.anthropic.com/v1/messages/"), "https://api.anthropic.com/v1/models?limit=1000");
        assert_eq!(url(Anthropic, "http://h:1/v1"), "http://h:1/v1/models?limit=1000");
        assert_eq!(url(OpenAi, "https://api.openai.com/v1/responses"), "https://api.openai.com/v1/models");
        assert_eq!(url(OpenAi, "http://h:1/v1"), "http://h:1/v1/models");
        assert_eq!(url(Gemini, "https://generativelanguage.googleapis.com"), "https://generativelanguage.googleapis.com/v1beta/models?pageSize=1000");
        assert_eq!(url(Gemini, "http://h/v1beta"), "http://h/v1beta/models?pageSize=1000");
        assert_eq!(url(Synthetic, "https://api.synthetic.new/openai/v1"), "https://api.synthetic.new/openai/v1/models");
        assert_eq!(url(Synthetic, "http://h:2/v1/chat/completions"), "http://h:2/v1/models");
        assert_eq!(url(Synthetic, "http://h:2"), "http://h:2/v1/models");
        assert!(catalogue_url(Synthetic, "  ").is_none());
    }

    #[test]
    fn requests_are_gets_with_the_key_in_a_header_only() {
        use CatalogueKind::*;
        let t = Duration::from_secs(5);
        for (kind, header) in [(Anthropic, "x-api-key"), (OpenAi, "authorization"), (Gemini, "x-goog-api-key"), (Synthetic, "authorization")] {
            let req = catalogue_request(kind, "http://h", "sk-SECRET-1234", t).unwrap();
            assert_eq!(req.method, HttpMethod::Get);
            assert!(!req.url.contains("SECRET"));
            assert!(req.headers.iter().any(|(k, v)| k == header && v.contains("sk-SECRET-1234")));
            assert!(!format!("{req:?}").contains("SECRET"));
            assert_eq!(req.timeout_ms, 5000);
        }
    }

    #[test]
    fn parsing_is_lenient() {
        use CatalogueKind::*;
        let a = br#"{"data":[{"id":"claude-x"},{"nope":1},{"id":"claude-y"},{"id":"claude-x"}],"has_more":false}"#;
        assert_eq!(parse_catalogue(Anthropic, a).unwrap(), vec!["claude-x", "claude-y"]);
        let o = br#"{"data":[{"id":"gpt-9"},{"id":"text-embedding-3-small"},{"id":"whisper-1"}]}"#;
        assert_eq!(parse_catalogue(OpenAi, o).unwrap(), vec!["gpt-9"]);
        let g = br#"{"models":[{"name":"models/gemini-9","supportedGenerationMethods":["generateContent"]},{"name":"models/embed-1","supportedGenerationMethods":["embedContent"]},{"name":"gemini-8"}]}"#;
        assert_eq!(parse_catalogue(Gemini, g).unwrap(), vec!["gemini-9", "gemini-8"]);
        assert!(parse_catalogue(Synthetic, b"<html>").is_none());
        assert!(parse_catalogue(Synthetic, br#"{"data":[]}"#).is_none());
        assert!(parse_catalogue(Gemini, br#"{"data":[{"id":"x"}]}"#).is_none());
    }
}
