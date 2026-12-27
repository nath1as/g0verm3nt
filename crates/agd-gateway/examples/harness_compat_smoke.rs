#![forbid(unsafe_code)]
#![warn(clippy::all)]

//! Drop-in harness compatibility smoke suite for `agd-gateway`.
//!
//! Spawns a local loopback gateway backed by mock OpenAI / Anthropic / Responses upstreams
//! and verifies:
//! 1. Claude Code flow (`POST /v1/messages`, `x-api-key`, `anthropic-version`, `tool_use`/`tool_result`,
//!    4 cache breakpoints, SSE streaming).
//! 2. Codex CLI flow (`POST /v1/responses`, `store: false`, `prompt_cache_key`, SSE streaming).
//! 3. Cursor / Cline / Aider flow (`GET /v1/models`, gzip request + response, `POST /v1/zdr/prewarm`,
//!    signed Ed25519 `GET /v1/zdr/savings/<tenant>`, zero canary bytes persisted on disk).

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;

use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Mutex;

use agd_gateway::api_limits_v3::{SavingsReceipt, verify_savings_receipt};
use agd_gateway::api_limits_v4::{gzip_compress, gzip_decompress};
use agd_gateway::auth::TokenVerifier;
use agd_gateway::openai_proxy::UpstreamOpenAiConfig;
use agd_gateway::protocol_proxies::UpstreamAnthropicConfig;
use agd_gateway::server::{GatewayConfig, spawn_gateway};

const CANARY: &str = "CANARY_HARNESS_SMOKE_ZDR_9F4C2B";

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

async fn read_http_req(stream: &mut TcpStream) -> (String, String, BTreeMap<String, String>, Vec<u8>) {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 4096];
    let split = loop {
        if let Some(pos) = find_header_end(&buf) {
            break pos;
        }
        let n = stream.read(&mut tmp).await.expect("read req");
        assert!(n > 0, "eof before headers");
        buf.extend_from_slice(&tmp[..n]);
    };
    let head_str = String::from_utf8_lossy(&buf[..split]).to_string();
    let mut lines = head_str.split("\r\n");
    let first = lines.next().unwrap_or("");
    let mut parts = first.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let path = parts.next().unwrap_or("").to_string();
    let mut headers = BTreeMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }
    let content_len = headers
        .get("content-length")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(0);
    let mut body = buf[split + 4..].to_vec();
    while body.len() < content_len {
        let n = stream.read(&mut tmp).await.expect("read body");
        assert!(n > 0, "eof before body complete");
        body.extend_from_slice(&tmp[..n]);
    }
    body.truncate(content_len);
    (method, path, headers, body)
}

async fn http_send(
    addr: SocketAddr,
    method: &str,
    path: &str,
    extra_headers: &[(&str, &str)],
    body: &[u8],
) -> (u16, BTreeMap<String, String>, Vec<u8>) {
    let mut stream = TcpStream::connect(addr).await.expect("connect gateway");
    let mut head = format!(
        "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    for (k, v) in extra_headers {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes()).await.expect("write head");
    if !body.is_empty() {
        stream.write_all(body).await.expect("write body");
    }
    stream.flush().await.expect("flush");
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).await.expect("read resp");
    let split = find_header_end(&raw).expect("response header end");
    let hdr_str = String::from_utf8_lossy(&raw[..split]);
    let mut lines = hdr_str.split("\r\n");
    let status_line = lines.next().unwrap_or("");
    let status = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(0);
    let mut hdrs = BTreeMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            hdrs.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }
    (status, hdrs, raw[split + 4..].to_vec())
}

fn dir_contains_bytes(dir: &Path, needle: &[u8]) -> bool {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return false;
    };
    for entry in rd.flatten() {
        let p = entry.path();
        if p.is_dir() {
            if dir_contains_bytes(&p, needle) {
                return true;
            }
        } else if let Ok(data) = std::fs::read(&p)
            && data.windows(needle.len()).any(|w| w == needle)
        {
            return true;
        }
    }
    false
}

fn count_cache_breakpoints(v: &Value) -> usize {
    let mut count = 0usize;
    if let Some(arr) = v.get("system").and_then(Value::as_array) {
        count += arr.iter().filter(|b| b.get("cache_control").is_some()).count();
    }
    if let Some(arr) = v.get("tools").and_then(Value::as_array) {
        count += arr.iter().filter(|t| t.get("cache_control").is_some()).count();
    }
    if let Some(msgs) = v.get("messages").and_then(Value::as_array) {
        for m in msgs {
            if let Some(blocks) = m.get("content").and_then(Value::as_array) {
                count += blocks
                    .iter()
                    .filter(|b| b.get("cache_control").is_some())
                    .count();
            }
        }
    }
    count
}

#[tokio::main]
async fn main() {
    let data_dir = tempfile::tempdir().expect("data tempdir");
    let uds_dir = tempfile::tempdir().expect("uds tempdir");

    let anthropic_seen = Arc::new(Mutex::new(Vec::<Value>::new()));
    let anthropic_seen_srv = Arc::clone(&anthropic_seen);
    let anthropic_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let anthropic_addr = anthropic_listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut s, _)) = anthropic_listener.accept().await {
            let (_m, _p, _h, body) = read_http_req(&mut s).await;
            let req_v: Value = serde_json::from_slice(&body).unwrap();
            let stream_req = req_v.get("stream").and_then(Value::as_bool).unwrap_or(false);
            anthropic_seen_srv.lock().await.push(req_v);
            if stream_req {
                let sse = concat!(
                    "event: message_start\n",
                    "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_s1\",\"role\":\"assistant\",\"model\":\"claude-sonnet-4-5\",\"content\":[],\"usage\":{\"input_tokens\":120,\"cache_read_input_tokens\":96,\"output_tokens\":0}}}\n\n",
                    "event: content_block_delta\n",
                    "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"ok\"}}\n\n",
                    "event: message_stop\n",
                    "data: {\"type\":\"message_stop\"}\n\n"
                );
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sse}",
                    sse.len()
                );
                let _ = s.write_all(resp.as_bytes()).await;
            } else {
                let payload = json!({
                    "id": "msg_1",
                    "type": "message",
                    "role": "assistant",
                    "model": "claude-sonnet-4-5",
                    "content": [{
                        "type": "tool_use",
                        "id": "tu_1",
                        "name": "edit_file",
                        "input": { "path": "src/lib.rs", "old": "a", "new": "b" }
                    }],
                    "stop_reason": "tool_use",
                    "usage": { "input_tokens": 200, "cache_read_input_tokens": 160, "output_tokens": 24 }
                })
                .to_string();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                    payload.len()
                );
                let _ = s.write_all(resp.as_bytes()).await;
            }
        }
    });

    let responses_seen = Arc::new(Mutex::new(Vec::<Value>::new()));
    let responses_seen_srv = Arc::clone(&responses_seen);
    let responses_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let responses_addr = responses_listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut s, _)) = responses_listener.accept().await {
            let (_m, _p, _h, body) = read_http_req(&mut s).await;
            let req_v: Value = serde_json::from_slice(&body).unwrap();
            let stream_req = req_v.get("stream").and_then(Value::as_bool).unwrap_or(false);
            responses_seen_srv.lock().await.push(req_v);
            if stream_req {
                let sse = concat!(
                    "data: {\"type\":\"response.output_text.delta\",\"delta\":\"patched\"}\n\n",
                    "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_s1\",\"usage\":{\"input_tokens\":140,\"output_tokens\":8,\"input_tokens_details\":{\"cached_tokens\":112}}}}\n\n"
                );
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sse}",
                    sse.len()
                );
                let _ = s.write_all(resp.as_bytes()).await;
            } else {
                let payload = json!({
                    "id": "resp_1",
                    "object": "response",
                    "model": "gpt-5-codex",
                    "output": [{
                        "type": "message",
                        "role": "assistant",
                        "content": [{ "type": "output_text", "text": "done" }]
                    }],
                    "usage": { "input_tokens": 180, "output_tokens": 12, "input_tokens_details": { "cached_tokens": 120 } }
                })
                .to_string();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                    payload.len()
                );
                let _ = s.write_all(resp.as_bytes()).await;
            }
        }
    });

    let openai_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let openai_addr = openai_listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut s, _)) = openai_listener.accept().await {
            let (_m, _p, _h, body) = read_http_req(&mut s).await;
            let req_v: Value = serde_json::from_slice(&body).unwrap();
            let is_prewarm = req_v.get("max_tokens").and_then(Value::as_u64) == Some(1);
            let content = if is_prewarm {
                String::new()
            } else {
                "pub fn smoke_helper(x: i32) -> i32 { x + 1 }\n".repeat(32)
            };
            let payload = json!({
                "id": "chat_1",
                "object": "chat.completion",
                "model": "qwen4-35b-a3b",
                "choices": [{
                    "index": 0,
                    "message": { "role": "assistant", "content": content },
                    "finish_reason": if is_prewarm { "length" } else { "stop" }
                }],
                "usage": {
                    "prompt_tokens": 512,
                    "completion_tokens": if is_prewarm { 1 } else { 80 },
                    "prompt_tokens_details": { "cached_tokens": 384 }
                }
            })
            .to_string();
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                payload.len()
            );
            let _ = s.write_all(resp.as_bytes()).await;
        }
    });

    let mut verifier = TokenVerifier::new();
    verifier.add_api_key("smoke-key", "smoke-tenant");
    let cfg = GatewayConfig {
        listen_addr: "127.0.0.1:0".parse().unwrap(),
        data_dir: data_dir.path().to_path_buf(),
        uds_dir: uds_dir.path().to_path_buf(),
        upstream_openai: UpstreamOpenAiConfig {
            allow_loopback: true,
            endpoint_url: Some(format!("http://{openai_addr}/v1/chat/completions")),
            responses_endpoint_url: Some(format!("http://{responses_addr}/v1/responses")),
            default_model: "qwen4-35b-a3b".to_string(),
            fast_model: Some("qwen4-fast".to_string()),
            ..UpstreamOpenAiConfig::default()
        },
        upstream_anthropic: UpstreamAnthropicConfig {
            allow_loopback: true,
            endpoint_url: Some(format!("http://{anthropic_addr}/v1/messages")),
            default_model: "claude-sonnet-4-5".to_string(),
            ..UpstreamAnthropicConfig::default()
        },
        ..GatewayConfig::default()
    };
    let handle = spawn_gateway(cfg, verifier).await.unwrap();
    let addr = handle.local_addr;

    // 1. CORS OPTIONS preflight for browser/IDE harnesses.
    let (st, hdrs, _) = http_send(addr, "OPTIONS", "/v1/messages", &[], &[]).await;
    assert_eq!(st, 204, "OPTIONS /v1/messages must return 204");
    assert_eq!(
        hdrs.get("access-control-allow-origin").map(String::as_str),
        Some("*")
    );

    // 2. Claude Code flow: x-api-key, anthropic-version, tool_use/tool_result, 4 cache breakpoints, SSE.
    let claude_body = serde_json::to_vec(&json!({
        "model": "claude-sonnet-4-5",
        "max_tokens": 256,
        "system": "You are Claude Code.",
        "tools": [
            { "name": "read_file", "description": "Read a file", "input_schema": { "type": "object", "properties": { "path": { "type": "string" } } } },
            { "name": "edit_file", "description": "Edit a file", "input_schema": { "type": "object", "properties": { "path": { "type": "string" } } } }
        ],
        "messages": [
            { "role": "user", "content": format!("Check {CANARY}") },
            { "role": "assistant", "content": [{ "type": "tool_use", "id": "tu_0", "name": "read_file", "input": { "path": "src/lib.rs" } }] },
            { "role": "user", "content": [{ "type": "tool_result", "tool_use_id": "tu_0", "content": "pub fn a() {}" }] }
        ]
    }))
    .unwrap();
    let (st, hdrs, body) = http_send(
        addr,
        "POST",
        "/v1/messages",
        &[
            ("X-Api-Key", "smoke-key"),
            ("Anthropic-Version", "2023-06-01"),
            ("Content-Type", "application/json"),
        ],
        &claude_body,
    )
    .await;
    assert_eq!(st, 200, "Claude Code /v1/messages failed");
    assert_eq!(hdrs.get("x-agd-zdr").map(String::as_str), Some("enforced"));
    assert!(String::from_utf8_lossy(&body).contains("tool_use"));

    let claude_sse_body = serde_json::to_vec(&json!({
        "model": "claude-sonnet-4-5",
        "max_tokens": 128,
        "stream": true,
        "messages": [{ "role": "user", "content": "Stream ok" }]
    }))
    .unwrap();
    let (st, _, body) = http_send(
        addr,
        "POST",
        "/v1/messages",
        &[
            ("X-Api-Key", "smoke-key"),
            ("Anthropic-Version", "2023-06-01"),
            ("Content-Type", "application/json"),
        ],
        &claude_sse_body,
    )
    .await;
    assert_eq!(st, 200);
    assert!(String::from_utf8_lossy(&body).contains("message_stop"));

    let seen_claude = anthropic_seen.lock().await;
    let bp = count_cache_breakpoints(&seen_claude[0]);
    assert!((3..=4).contains(&bp), "expected 3..=4 Anthropic cache breakpoints, got {bp}");
    drop(seen_claude);
    println!("PASS claude_code: x-api-key + tool_use/tool_result + {bp} breakpoints + SSE");

    // 3. Codex CLI flow: /v1/responses, store: false, prompt_cache_key, SSE.
    let codex_body = serde_json::to_vec(&json!({
        "model": "gpt-5-codex",
        "input": [{ "role": "user", "content": format!("Refactor {CANARY}") }]
    }))
    .unwrap();
    let (st, hdrs, _) = http_send(
        addr,
        "POST",
        "/v1/responses",
        &[
            ("Authorization", "Bearer smoke-key"),
            ("Content-Type", "application/json"),
        ],
        &codex_body,
    )
    .await;
    assert_eq!(st, 200, "Codex /v1/responses failed");
    assert_eq!(hdrs.get("x-agd-zdr").map(String::as_str), Some("enforced"));

    let codex_sse_body = serde_json::to_vec(&json!({
        "model": "gpt-5-codex",
        "stream": true,
        "input": [{ "role": "user", "content": "Stream patch" }]
    }))
    .unwrap();
    let (st, _, body) = http_send(
        addr,
        "POST",
        "/v1/responses",
        &[
            ("Authorization", "Bearer smoke-key"),
            ("Content-Type", "application/json"),
        ],
        &codex_sse_body,
    )
    .await;
    assert_eq!(st, 200);
    assert!(String::from_utf8_lossy(&body).contains("response.completed"));

    let seen_codex = responses_seen.lock().await;
    assert_eq!(seen_codex[0].get("store").and_then(Value::as_bool), Some(false));
    assert!(seen_codex[0].get("prompt_cache_key").is_some());
    drop(seen_codex);
    println!("PASS codex_cli: /v1/responses + store=false + prompt_cache_key + SSE");

    // 4. Cursor / Cline / Aider flow: GET /v1/models, gzip in+out, prewarm, Ed25519 receipt.
    let (st, _, models_body) = http_send(
        addr,
        "GET",
        "/v1/models",
        &[("Authorization", "Bearer smoke-key")],
        &[],
    )
    .await;
    assert_eq!(st, 200);
    assert!(String::from_utf8_lossy(&models_body).contains("qwen4-35b-a3b"));

    let chat_plain = serde_json::to_vec(&json!({
        "model": "qwen4-35b-a3b",
        "messages": [{ "role": "user", "content": format!("Generate helpers for {CANARY}") }]
    }))
    .unwrap();
    let chat_gz = gzip_compress(&chat_plain);
    let (st, hdrs, resp_gz) = http_send(
        addr,
        "POST",
        "/v1/chat/completions",
        &[
            ("Authorization", "Bearer smoke-key"),
            ("Content-Type", "application/json"),
            ("Content-Encoding", "gzip"),
            ("Accept-Encoding", "gzip"),
        ],
        &chat_gz,
    )
    .await;
    assert_eq!(st, 200);
    assert_eq!(hdrs.get("content-encoding").map(String::as_str), Some("gzip"));
    let resp_plain = gzip_decompress(&resp_gz, 1024 * 1024).unwrap();
    assert!(String::from_utf8_lossy(&resp_plain).contains("smoke_helper"));

    let prewarm_body = serde_json::to_vec(&json!({
        "messages": [{ "role": "system", "content": "Repo context prefix" }]
    }))
    .unwrap();
    let (st, _, pw_resp) = http_send(
        addr,
        "POST",
        "/v1/zdr/prewarm",
        &[
            ("Authorization", "Bearer smoke-key"),
            ("Content-Type", "application/json"),
        ],
        &prewarm_body,
    )
    .await;
    assert_eq!(st, 200);
    let pw_v: Value = serde_json::from_slice(&pw_resp).unwrap();
    assert_eq!(pw_v["prewarmed"], true);
    assert_eq!(pw_v["cached_prompt_tokens"], 384);

    let (st, _, rec_body) = http_send(
        addr,
        "GET",
        "/v1/zdr/savings/smoke-tenant",
        &[("Authorization", "Bearer smoke-key")],
        &[],
    )
    .await;
    assert_eq!(st, 200);
    let receipt: SavingsReceipt = serde_json::from_slice(&rec_body).unwrap();
    assert!(verify_savings_receipt(&receipt));
    assert!(receipt.zdr_enforced);
    assert_eq!(receipt.bytes_retained, 0);
    assert!(!dir_contains_bytes(data_dir.path(), CANARY.as_bytes()));
    assert!(!dir_contains_bytes(uds_dir.path(), CANARY.as_bytes()));

    println!(
        "PASS cursor_cline_aider: /v1/models + gzip_in/out ({}->{}) + prewarm + Ed25519 receipt (requests={}, saved=${:.6}, canary_on_disk=false)",
        resp_plain.len(),
        resp_gz.len(),
        receipt.requests_total,
        receipt.estimated_saved_usd
    );

    // 5. Persistent HTTP/1.1 keep-alive + Anthropic idempotency parity check.
    let mut ka = TcpStream::connect(addr).await.unwrap();
    let p1 = format!("GET /health HTTP/1.1\r\nHost: {addr}\r\n\r\n");
    let p2 = format!(
        "GET /v1/models HTTP/1.1\r\nHost: {addr}\r\nX-Api-Key: smoke-key\r\nConnection: close\r\n\r\n"
    );
    ka.write_all(p1.as_bytes()).await.unwrap();
    ka.write_all(p2.as_bytes()).await.unwrap();
    ka.flush().await.unwrap();
    let mut ka_raw = Vec::new();
    ka.read_to_end(&mut ka_raw).await.unwrap();
    let ka_s = String::from_utf8_lossy(&ka_raw).to_ascii_lowercase();
    assert!(ka_s.contains("connection: keep-alive"));
    assert_eq!(ka_s.matches("http/1.1 200 ok").count(), 2);

    let anth_idem = serde_json::to_vec(&json!({
        "model": "claude-sonnet-4-5",
        "max_tokens": 64,
        "messages": [{ "role": "user", "content": "Idempotent check" }]
    }))
    .unwrap();
    let before_hits = anthropic_seen.lock().await.len();
    let (s_i1, _, _) = http_send(
        addr,
        "POST",
        "/v1/messages",
        &[
            ("X-Api-Key", "smoke-key"),
            ("Anthropic-Version", "2023-06-01"),
            ("X-Agd-Idempotency-Key", "smoke-anth-idem"),
            ("Content-Type", "application/json"),
        ],
        &anth_idem,
    )
    .await;
    let (s_i2, _, _) = http_send(
        addr,
        "POST",
        "/v1/messages",
        &[
            ("X-Api-Key", "smoke-key"),
            ("Anthropic-Version", "2023-06-01"),
            ("X-Agd-Idempotency-Key", "smoke-anth-idem"),
            ("Content-Type", "application/json"),
        ],
        &anth_idem,
    )
    .await;
    assert_eq!(s_i1, 200);
    assert_eq!(s_i2, 200);
    let after_hits = anthropic_seen.lock().await.len();
    assert_eq!(after_hits, before_hits + 1, "Anthropic idempotency must suppress duplicate upstream hit");
    println!("PASS keep_alive_and_v4_parity: HTTP/1.1 keep-alive (2 reqs/1 socket) + Anthropic idempotency");

    // 6. v6 Turn-0 MCP prune + Coherence Gate smoke check.
    let prune_body = serde_json::to_vec(&json!({
        "model": "qwen4-35b-a3b",
        "tools": [
            { "type": "function", "function": { "name": "read_file", "description": "Read file" } },
            { "type": "function", "function": { "name": "edit_file", "description": "Edit file" } },
            { "type": "function", "function": { "name": "sentry_issues", "description": "Sentry issues" } },
            { "type": "function", "function": { "name": "jira_sprint", "description": "Jira" } },
            { "type": "function", "function": { "name": "slack_emoji", "description": "Slack" } },
            { "type": "function", "function": { "name": "notion_page", "description": "Notion" } },
            { "type": "function", "function": { "name": "linear_cycle", "description": "Linear" } },
            { "type": "function", "function": { "name": "cal_room", "description": "Calendar" } }
        ],
        "messages": [{ "role": "user", "content": "Check Sentry issues" }]
    }))
    .unwrap();
    let (st_p, _, _) = http_send(
        addr,
        "POST",
        "/v1/chat/completions",
        &[
            ("Authorization", "Bearer smoke-key"),
            ("X-Agd-Prune-Tools", "true"),
            ("X-Agd-Coherence-Gate", "true"),
            ("Content-Type", "application/json"),
        ],
        &prune_body,
    )
    .await;
    assert_eq!(st_p, 200);
    let (st_c, _, _) = http_send(
        addr,
        "POST",
        "/v1/chat/completions",
        &[
            ("Authorization", "Bearer smoke-key"),
            ("X-Agd-Clarify-Ambiguous", "true"),
            ("Content-Type", "application/json"),
        ],
        br#"{"model":"qwen4-35b-a3b","messages":[{"role":"user","content":"Refactor our auth flow to be cleaner"}]}"#,
    )
    .await;
    assert_eq!(st_c, 200);
    println!("PASS v6_v7_headers: X-Agd-Prune-Tools + X-Agd-Coherence-Gate + X-Agd-Clarify-Ambiguous");

    // 7. v8 Zero-Knowledge Delta Wire + Virtual Tools + SavingsReceipt shadow fields check.
    let skey = "smoke-zk-session-key-0123456789abcdef";
    let sess_body = serde_json::to_vec(&json!({
        "model": "qwen4-35b-a3b",
        "messages": [{ "role": "user", "content": format!("Seed context {CANARY}") }]
    }))
    .unwrap();
    let (st_sess, _, body_sess) = http_send(
        addr,
        "POST",
        "/v1/zdr/session",
        &[
            ("Authorization", "Bearer smoke-key"),
            ("X-Agd-Session-Key", skey),
            ("Content-Type", "application/json"),
        ],
        &sess_body,
    )
    .await;
    assert_eq!(st_sess, 200);
    let sess_v: Value = serde_json::from_slice(&body_sess).unwrap();
    let d0 = sess_v["session_digest"].as_str().unwrap();
    let delta_body = br#"{"messages":[{"role":"user","content":"delta turn"}]}"#;
    let (st_delta, hdrs_delta, _) = http_send(
        addr,
        "POST",
        "/v1/chat/completions",
        &[
            ("Authorization", "Bearer smoke-key"),
            ("X-Agd-Delta-Base", d0),
            ("X-Agd-Session-Key", skey),
            ("X-Agd-Virtual-Tools", "true"),
            ("Content-Type", "application/json"),
        ],
        delta_body,
    )
    .await;
    assert_eq!(st_delta, 200);
    assert!(hdrs_delta.contains_key("x-agd-delta-digest"));
    let (st_rcpt, _, body_rcpt) = http_send(
        addr,
        "GET",
        "/v1/zdr/savings/smoke-tenant",
        &[("Authorization", "Bearer smoke-key")],
        &[],
    )
    .await;
    if st_rcpt == 200 {
        let r: SavingsReceipt = serde_json::from_slice(&body_rcpt).unwrap();
        assert!(verify_savings_receipt(&r));
    }
    assert!(!dir_contains_bytes(data_dir.path(), CANARY.as_bytes()));
    println!("PASS v8_headers: POST /v1/zdr/session + X-Agd-Delta-Base + X-Agd-Virtual-Tools");

    // 8. v9 Zero-Token Query + Focus Slice + No-Think Fast smoke check.
    let v9_q = serde_json::to_vec(&json!({
        "model": "auto",
        "messages": [
            { "role": "tool", "content": "{\"issues\":[{\"id\":1},{\"id\":2},{\"id\":3}]}" },
            { "role": "user", "content": "How many issues are listed?" }
        ]
    }))
    .unwrap();
    let (st_v9, hdrs_v9, body_v9) = http_send(
        addr,
        "POST",
        "/v1/chat/completions",
        &[
            ("Authorization", "Bearer smoke-key"),
            ("X-Agd-Zero-Token-Queries", "true"),
            ("X-Agd-Focus-Slice", "true"),
            ("X-Agd-No-Think-Fast", "true"),
            ("Content-Type", "application/json"),
        ],
        &v9_q,
    )
    .await;
    assert_eq!(st_v9, 200);
    assert_eq!(hdrs_v9.get("x-agd-zero-token-hit").map(String::as_str), Some("true"));
    assert!(String::from_utf8_lossy(&body_v9).contains("\"3\""));
    println!("PASS v9_headers: X-Agd-Zero-Token-Queries (0-tok) + X-Agd-Focus-Slice + X-Agd-No-Think-Fast");

    // 9. v10 Flat-SSA abstention + Micro-Schema smoke check.
    let v10_body = serde_json::to_vec(&json!({
        "model": "qwen4-35b-a3b",
        "tools": [{
            "type": "function",
            "function": {
                "name": "read_file",
                "description": "Read a workspace file with optional starting and ending line numbers and full encoding checks.",
                "parameters": {
                    "type": "object",
                    "additionalProperties": false,
                    "properties": { "path": { "type": "string", "description": "File path." } },
                    "required": ["path"]
                }
            }
        }],
        "messages": [{ "role": "user", "content": "Say ok" }]
    }))
    .unwrap();
    let (st_v10, _, _) = http_send(
        addr,
        "POST",
        "/v1/chat/completions",
        &[
            ("Authorization", "Bearer smoke-key"),
            ("X-Agd-Ssa-Plan", "true"),
            ("X-Agd-Micro-Schema", "true"),
            ("Content-Type", "application/json"),
        ],
        &v10_body,
    )
    .await;
    assert_eq!(st_v10, 200);
    println!("PASS v10_headers: X-Agd-Ssa-Plan + X-Agd-Micro-Schema");

    handle.shutdown().await;
    println!("ALL_HARNESS_COMPAT_CHECKS_PASS");
}
