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
use serde::{Deserialize, Serialize};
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

/// List prices of one catalogue entry, in USD per million tokens. `cache_read` and
/// `cache_write` are `None` when the entry does not list them.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct CataloguePrice {
    pub input: f64,
    pub output: f64,
    #[serde(default)]
    pub cache_read: Option<f64>,
    #[serde(default)]
    pub cache_write: Option<f64>,
}

/// One model of a catalogue: its id and what the listing says about price and window.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CatalogueModel {
    pub id: String,
    #[serde(default)]
    pub price: Option<CataloguePrice>,
    #[serde(default)]
    pub context_length: Option<u64>,
}

/// A USD-per-token amount as a provider prints it: `"$0.0000001"`, `"0.0000005"`, `"0"` or a
/// bare number. `None` for anything else, a negative amount (OpenRouter's `-1` means "varies")
/// or a non-finite one.
fn per_token_usd(v: &Value) -> Option<f64> {
    let x = match v {
        Value::Number(n) => n.as_f64()?,
        Value::String(s) => s.trim().trim_start_matches('$').trim().parse::<f64>().ok()?,
        _ => return None,
    };
    (x.is_finite() && x >= 0.0).then_some(x)
}

/// USD per token to USD per million tokens, without float noise (`0.0000001` is `0.1`).
fn per_mtok(per_token: f64) -> f64 {
    (per_token * 1e6 * 1e9).round() / 1e9
}

/// The `pricing` object of an OpenRouter-style catalogue entry. Needs `prompt` and `completion`;
/// the cache fields are optional (`input_cache_reads`/`input_cache_read`, and the same for
/// writes).
fn parse_price(item: &Value) -> Option<CataloguePrice> {
    let p = item.get("pricing")?.as_object()?;
    let input = per_token_usd(p.get("prompt")?)?;
    let output = per_token_usd(p.get("completion")?)?;
    let field = |names: [&str; 2]| names.iter().find_map(|n| p.get(*n)).and_then(per_token_usd);
    Some(CataloguePrice {
        input: per_mtok(input),
        output: per_mtok(output),
        cache_read: field(["input_cache_reads", "input_cache_read"]).map(per_mtok),
        cache_write: field(["input_cache_writes", "input_cache_write"]).map(per_mtok),
    })
}

fn parse_context_length(item: &Value) -> Option<u64> {
    let v = item
        .get("context_length")
        .or_else(|| item.get("context_window"))
        .or_else(|| item.get("meta").and_then(|m| m.get("n_ctx")))?;
    let n = match v {
        Value::Number(n) => n.as_u64().or_else(|| n.as_f64().filter(|f| *f >= 1.0).map(|f| f as u64))?,
        Value::String(s) => s.trim().parse::<u64>().ok()?,
        _ => return None,
    };
    (n > 0).then_some(n)
}

/// Model ids from a catalogue answer, or `None` when the body is not a usable listing.
pub fn parse_catalogue(kind: CatalogueKind, body: &[u8]) -> Option<Vec<String>> {
    parse_catalogue_models(kind, body).map(|m| m.into_iter().map(|e| e.id).collect())
}

/// Models of a catalogue answer with their list prices and context lengths when the listing
/// carries them (the OpenRouter-style `pricing` and `context_length` of a `data[]` entry, which
/// Synthetic uses). `None` when the body is not a usable listing. Only numbers are kept from an
/// entry; nothing else of the body survives.
pub fn parse_catalogue_models(kind: CatalogueKind, body: &[u8]) -> Option<Vec<CatalogueModel>> {
    let value: Value = serde_json::from_slice(body).ok()?;
    let mut ids: Vec<CatalogueModel> = Vec::new();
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
                    ids.push(CatalogueModel {
                        id: id.to_string(),
                        price: parse_price(item),
                        context_length: parse_context_length(item),
                    });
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
                    ids.push(CatalogueModel {
                        id: name.to_string(),
                        price: None,
                        context_length: item
                            .get("inputTokenLimit")
                            .and_then(Value::as_u64)
                            .filter(|n| *n > 0),
                    });
                }
            }
        }
    }
    let mut seen = std::collections::HashSet::new();
    ids.retain(|m| seen.insert(m.id.clone()));
    ids.truncate(MAX_IDS);
    if ids.is_empty() { None } else { Some(ids) }
}

/// Run `req` and parse the answer (ids, and prices where the listing has them). Bounded by `timeout`; every failure is a [`CatalogueError`].
pub async fn fetch_catalogue(
    transport: &dyn HttpTransport,
    kind: CatalogueKind,
    req: HttpRequest,
    timeout: Duration,
) -> Result<Vec<CatalogueModel>, CatalogueError> {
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
        parse_catalogue_models(kind, &body).ok_or(CatalogueError::Unparseable)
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

    #[test]
    fn synthetic_pricing_and_context_length_are_parsed_leniently() {
        let body = br#"{"data":[
          {"id":"syn:small:text","context_length":196608,"pricing":{"prompt":"$0.0000001","completion":"$0.0000005","input_cache_reads":"$0.00000002","input_cache_writes":"0","image":"0","request":"0"}},
          {"id":"hf:zai-org/GLM-5.3","context_length":"131072","pricing":{"prompt":"0.0000014","completion":"0.0000044","input_cache_reads":"0.00000026","input_cache_writes":0}},
          {"id":"no-cache-fields","pricing":{"prompt":"$0.000001","completion":"$0.000002"}},
          {"id":"varies","pricing":{"prompt":"-1","completion":"-1"}},
          {"id":"half","pricing":{"prompt":"$0.000001"}},
          {"id":"junk","pricing":{"prompt":"free","completion":"$x"},"context_length":"lots"},
          {"id":"bare"}
        ]}"#;
        let m = parse_catalogue_models(CatalogueKind::Synthetic, body).unwrap();
        let by = |id: &str| m.iter().find(|e| e.id == id).unwrap();
        let small = by("syn:small:text");
        assert_eq!(small.context_length, Some(196_608));
        assert_eq!(
            small.price,
            Some(CataloguePrice { input: 0.1, output: 0.5, cache_read: Some(0.02), cache_write: Some(0.0) })
        );
        let glm = by("hf:zai-org/GLM-5.3");
        assert_eq!(glm.context_length, Some(131_072));
        assert_eq!(glm.price.unwrap().input, 1.4);
        assert_eq!(glm.price.unwrap().output, 4.4);
        assert_eq!(glm.price.unwrap().cache_read, Some(0.26));
        assert_eq!(glm.price.unwrap().cache_write, Some(0.0));
        let nc = by("no-cache-fields").price.unwrap();
        assert_eq!((nc.input, nc.output, nc.cache_read, nc.cache_write), (1.0, 2.0, None, None));
        for id in ["varies", "half", "junk", "bare"] {
            assert_eq!(by(id).price, None, "{id}");
        }
        assert_eq!(by("junk").context_length, None);
        // Ids alone still parse the same way.
        assert_eq!(parse_catalogue(CatalogueKind::Synthetic, body).unwrap().len(), 7);
    }

    #[test]
    fn llama_cpp_meta_n_ctx_is_parsed_as_context_length() {
        let body = br#"{"data":[{"id":"qwen4-35b-a3b","meta":{"n_ctx":16384,"n_ctx_train":1048576}}]}"#;
        let models = parse_catalogue_models(CatalogueKind::OpenAi, body).unwrap();
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].context_length, Some(16_384));
    }
}
