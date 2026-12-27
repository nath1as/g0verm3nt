//! Multi-turn external-harness benchmark for `agd-gateway`'s ZDR OpenAI proxy.
//!
//! Runs a realistic 5-turn coding session (verbose tool schemas, ANSI+noisy `cargo test` output,
//! interleaved file read, retried diagnostic output, repeated file read, and streaming SSE
//! follow-up) comparing raw upstream payloads vs. `agd-gateway` proxy payloads.
//!
//! Uses an in-process mock OpenAI upstream by default so it runs offline in < 1s; pass
//! `--live-url http://127.0.0.1:8080/v1/chat/completions` to measure real provider tokens.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use agd_gateway::auth::TokenVerifier;
use agd_gateway::openai_proxy::UpstreamOpenAiConfig;
use agd_gateway::server::{GatewayConfig, spawn_gateway};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

#[derive(Default, Clone)]
struct CapturedTurn {
    body: Value,
    body_bytes: usize,
}

fn dir_contains_bytes(dir: &std::path::Path, needle: &[u8]) -> bool {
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

fn build_noisy_cargo_test(extra_err: Option<&str>) -> String {
    let mut s = String::new();
    for i in 0..120 {
        s.push_str(&format!("\x1b[32m   Compiling\x1b[0m dep-{i:03} v0.1.{i}\n"));
    }
    s.push_str("\x1b[1;31merror[E0308]\x1b[0m: mismatched types\n");
    s.push_str("  --> src/lib.rs:42:12\n   |\n42 |     return \"bad\";\n   |            ^^^^^ expected `u64`, found `&str`\n");
    if let Some(e) = extra_err {
        s.push_str(e);
    }
    s
}

fn build_large_file() -> String {
    (0..80)
        .map(|i| {
            format!(
                "/// Computes value {i} for the state machine.\npub fn helper_{i}(x: u64) -> u64 {{ x.saturating_add({i}) }}\n"
            )
        })
        .collect::<String>()
}

fn build_tools() -> Value {
    json!([
        {
            "type": "function",
            "function": {
                "name": "bash",
                "description": "  Execute a shell command inside the workspace sandbox.   \n\n\n\n  Returns stdout, stderr, and exit code.   \n\n\n  Keep commands focused.  \n",
                "parameters": {
                    "type": "object",
                    "required": ["command"],
                    "properties": { "command": { "type": "string", "description": "Shell command" } }
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "fs_read",
                "description": "  Read a UTF-8 file from disk with line numbers.   \n\n\n\n  Use line ranges for large files.   \n",
                "parameters": {
                    "type": "object",
                    "required": ["path"],
                    "properties": { "path": { "type": "string", "description": "Relative path" } }
                }
            }
        }
    ])
}

async fn http_post_json(
    addr: std::net::SocketAddr,
    auth: Option<&str>,
    body: &[u8],
) -> (u16, BTreeMap<String, String>, Vec<u8>, u128) {
    let mut s = TcpStream::connect(addr).await.unwrap();
    let auth_line = auth
        .map(|k| format!("Authorization: Bearer {k}\r\n"))
        .unwrap_or_default();
    let req = format!(
        "POST /v1/chat/completions HTTP/1.1\r\nHost: {addr}\r\n{auth_line}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let t0 = Instant::now();
    s.write_all(req.as_bytes()).await.unwrap();
    s.write_all(body).await.unwrap();
    s.flush().await.unwrap();

    let mut raw = Vec::new();
    let mut buf = [0u8; 8192];
    let mut ttft_ms = 0u128;
    let mut saw_first = false;
    loop {
        let n = s.read(&mut buf).await.unwrap();
        if n == 0 {
            break;
        }
        raw.extend_from_slice(&buf[..n]);
        if !saw_first && let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") && raw.len() > pos + 4 {
            ttft_ms = t0.elapsed().as_millis();
            saw_first = true;
        }
    }
    let split = raw.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
    let hdr_str = std::str::from_utf8(&raw[..split]).unwrap();
    let status = hdr_str
        .lines()
        .next()
        .unwrap()
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    let mut hdrs = BTreeMap::new();
    for line in hdr_str.lines().skip(1) {
        if let Some((k, v)) = line.split_once(':') {
            hdrs.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }
    (status, hdrs, raw[split + 4..].to_vec(), ttft_ms)
}

async fn spawn_mock_upstream(captured: Arc<Mutex<Vec<CapturedTurn>>>) -> std::net::SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut s, _)) = listener.accept().await {
            let captured = Arc::clone(&captured);
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut tmp = [0u8; 8192];
                let split = loop {
                    if let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        break p;
                    }
                    let Ok(n) = s.read(&mut tmp).await else { return };
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                };
                let hdr_str = String::from_utf8_lossy(&buf[..split]).to_string();
                let content_len: usize = hdr_str
                    .lines()
                    .find_map(|l| {
                        let (k, v) = l.split_once(':')?;
                        k.trim().eq_ignore_ascii_case("content-length").then(|| v.trim().parse().ok())?
                    })
                    .unwrap_or(0);
                let mut body = buf[split + 4..].to_vec();
                while body.len() < content_len {
                    let Ok(n) = s.read(&mut tmp).await else { return };
                    if n == 0 {
                        break;
                    }
                    body.extend_from_slice(&tmp[..n]);
                }
                let body_v: Value = serde_json::from_slice(&body).unwrap_or(json!({}));
                let est_pt = (body.len() / 4) as u64;
                let stream = body_v.get("stream").and_then(Value::as_bool).unwrap_or(false);
                captured.lock().unwrap().push(CapturedTurn {
                    body: body_v,
                    body_bytes: body.len(),
                });
                if stream {
                    let c1 = "data: {\"id\":\"mock\",\"choices\":[{\"delta\":{\"content\":\"Fixed \"}}]}\n\n";
                    let c2 = format!(
                        "data: {{\"id\":\"mock\",\"choices\":[{{\"delta\":{{\"content\":\"cleanly.\"}},\"finish_reason\":\"stop\"}}]}}\n\ndata: {{\"id\":\"mock\",\"choices\":[],\"usage\":{{\"prompt_tokens\":{est_pt},\"prompt_tokens_details\":{{\"cached_tokens\":{}}},\"completion_tokens\":12}}}}\n\ndata: [DONE]\n\n",
                        (est_pt * 3) / 4
                    );
                    let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n";
                    let _ = s.write_all(head.as_bytes()).await;
                    let _ = s.write_all(format!("{:x}\r\n{}\r\n", c1.len(), c1).as_bytes()).await;
                    let _ = s.flush().await;
                    tokio::time::sleep(Duration::from_millis(80)).await;
                    let _ = s.write_all(format!("{:x}\r\n{}\r\n0\r\n\r\n", c2.len(), c2).as_bytes()).await;
                    let _ = s.flush().await;
                } else {
                    let payload = json!({
                        "id": "mock-json",
                        "object": "chat.completion",
                        "model": "qwen4-35b-a3b",
                        "choices": [{
                            "index": 0,
                            "message": { "role": "assistant", "content": "ok" },
                            "finish_reason": "stop"
                        }],
                        "usage": {
                            "prompt_tokens": est_pt,
                            "prompt_tokens_details": { "cached_tokens": (est_pt * 3) / 4 },
                            "completion_tokens": 16
                        }
                    });
                    let b = serde_json::to_vec(&payload).unwrap();
                    let head = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        b.len()
                    );
                    let _ = s.write_all(head.as_bytes()).await;
                    let _ = s.write_all(&b).await;
                    let _ = s.flush().await;
                }
            });
        }
    });
    addr
}

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().collect();
    let live_url = args
        .windows(2)
        .find(|w| w[0] == "--live-url")
        .map(|w| w[1].clone());

    let captured = Arc::new(Mutex::new(Vec::<CapturedTurn>::new()));
    let (upstream_url, mode_label) = match live_url {
        Some(u) => (u, "live"),
        None => {
            let mock_addr = spawn_mock_upstream(Arc::clone(&captured)).await;
            (format!("http://{mock_addr}/v1/chat/completions"), "mock-offline")
        }
    };

    let data_dir = tempfile::tempdir().unwrap();
    let uds_dir = tempfile::tempdir().unwrap();
    let mut verifier = TokenVerifier::new();
    verifier.add_api_key("bench-key", "bench-tenant");

    let cfg = GatewayConfig {
        listen_addr: "127.0.0.1:0".parse().unwrap(),
        data_dir: data_dir.path().to_path_buf(),
        uds_dir: uds_dir.path().to_path_buf(),
        upstream_openai: UpstreamOpenAiConfig {
            endpoint_url: Some(upstream_url),
            default_model: "qwen4-35b-a3b".to_string(),
            allow_loopback: true,
            inject_zdr_provider_prefs: true,
            inject_prompt_cache_key: true,
            enable_truncation_escalation: true,
            ..UpstreamOpenAiConfig::default()
        },
        ..GatewayConfig::default()
    };
    let handle = spawn_gateway(cfg, verifier).await.unwrap();
    let gw_addr = handle.local_addr;

    let tools = build_tools();
    let test_err_1 = build_noisy_cargo_test(None);
    let test_err_2 = build_noisy_cargo_test(Some(
        "\x1b[1;31merror[E0425]\x1b[0m: cannot find value `missing_var` in this scope\n  --> src/lib.rs:44:5\n",
    ));
    let big_file = build_large_file();
    let big_file_edited = big_file.replace(
        "pub fn helper_40(x: u64) -> u64 { x.saturating_add(40) }",
        "pub fn helper_40(x: u64) -> u64 { x.saturating_add(41) }",
    );

    let mut messages = vec![
        json!({ "role": "system", "content": "You are a precise coding assistant. CANARY_MULTITURN_ZDR_4092" }),
        json!({ "role": "user", "content": "Fix the failing cargo test in src/lib.rs." }),
    ];

    let turns: Vec<(bool, Vec<Value>)> = vec![
        (false, vec![json!({ "role": "tool", "content": test_err_1 })]),
        (false, vec![
            json!({ "role": "assistant", "content": "Reading src/lib.rs." }),
            json!({ "role": "tool", "content": big_file.clone() }),
        ]),
        (false, vec![
            json!({ "role": "assistant", "content": "Rerunning cargo test after edit." }),
            json!({ "role": "tool", "content": test_err_2 }),
        ]),
        (false, vec![
            json!({ "role": "assistant", "content": "Re-checking src/lib.rs." }),
            json!({ "role": "tool", "content": big_file }),
        ]),
        (false, vec![
            json!({ "role": "assistant", "content": "Edited helper_40; re-reading src/lib.rs." }),
            json!({ "role": "tool", "content": big_file_edited }),
        ]),
        (true, vec![
            json!({ "role": "user", "content": "Summarize the fix in one sentence." }),
        ]),
    ];

    let mut raw_total_bytes = 0usize;
    let mut sse_ttft_ms = 0u128;
    let mut reported_saved_tok = 0u64;
    let mut per_turn_raw = Vec::new();
    for (idx, (stream, append)) in turns.into_iter().enumerate() {
        messages.extend(append);
        let req = json!({
            "model": "qwen4-35b-a3b",
            "stream": stream,
            "max_tokens": 256,
            "tools": tools,
            "messages": messages,
        });
        let req_bytes = serde_json::to_vec(&req).unwrap();
        raw_total_bytes += req_bytes.len();
        per_turn_raw.push(req_bytes.len());
        let (st, hdrs, _resp, ttft) = http_post_json(gw_addr, Some("bench-key"), &req_bytes).await;
        assert_eq!(st, 200, "turn {} failed with {st}", idx + 1);
        let saved: u64 = hdrs
            .get("x-agd-tokens-saved")
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        reported_saved_tok = reported_saved_tok.max(saved);
        if stream {
            sse_ttft_ms = ttft;
        }
    }

    // Allow SSE usage scanner to flush.
    let mut meter = handle.state.zdr_meter.summarize("bench-tenant");
    for _ in 0..20 {
        if meter.requests_total == 6 && meter.prompt_tokens > 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
        meter = handle.state.zdr_meter.summarize("bench-tenant");
    }

    // Verify Python Turn-0 0-token synthesis intercept.
    let py_req = serde_json::to_vec(&json!({
        "model": "qwen4-35b-a3b",
        "messages": [{
            "role": "user",
            "content": "assert gcd(12, 18) == 6\nassert gcd(7, 5) == 1\nassert gcd(0, 9) == 9\n"
        }]
    }))
    .unwrap();
    let (py_st, py_hdrs, py_body, _) = http_post_json(gw_addr, Some("bench-key"), &py_req).await;
    assert_eq!(py_st, 200);
    assert_eq!(py_hdrs.get("x-agd-zero-token-hit").map(String::as_str), Some("true"));
    let py_resp: Value = serde_json::from_slice(&py_body).unwrap();
    assert!(py_resp["choices"][0]["message"]["content"].as_str().unwrap().contains("def gcd("));
    println!("  py_turn0_zero_token   : PASS");

    let canary_on_disk = dir_contains_bytes(data_dir.path(), b"CANARY_MULTITURN_ZDR_4092");
    println!("proxy_multiturn_bench ({mode_label}):");
    println!("  requests_total        : {}", meter.requests_total);
    println!("  prompt_tokens         : {}", meter.prompt_tokens);
    println!("  cached_prompt_tokens  : {}", meter.cached_prompt_tokens);
    println!("  completion_tokens     : {}", meter.completion_tokens);
    println!("  estimated_tokens_saved: {}", meter.estimated_tokens_saved);
    println!("  sse_ttft_ms           : {sse_ttft_ms}");
    println!("  canary_on_disk        : {canary_on_disk}");
    assert!(!canary_on_disk, "ZDR violation: canary found on disk!");

    if mode_label == "mock-offline" {
        let caps = captured.lock().unwrap();
        let fwd_total_bytes: usize = caps.iter().map(|c| c.body_bytes).sum();
        let mut prefix_breaks = 0usize;
        let first_key = caps[0].body["prompt_cache_key"].as_str().unwrap_or("");
        let mut all_keys_match = !first_key.is_empty();
        for i in 1..caps.len() {
            let prev = caps[i - 1].body["messages"].as_array().unwrap();
            let curr = caps[i].body["messages"].as_array().unwrap();
            if curr.len() < prev.len() || curr[..prev.len()] != prev[..] {
                prefix_breaks += 1;
            }
            if caps[i].body["prompt_cache_key"].as_str().unwrap_or("") != first_key {
                all_keys_match = false;
            }
        }
        let raw_tok_est = raw_total_bytes as f64 / 4.0;
        let fwd_tok_est = fwd_total_bytes as f64 / 4.0;
        let pct_saved = (1.0 - fwd_tok_est / raw_tok_est) * 100.0;
        let raw_cost_41 = raw_tok_est * 2.0 / 1e6;
        let fwd_cost_41 = fwd_tok_est * 2.0 / 1e6;
        let raw_cost_mini = raw_tok_est * 0.40 / 1e6;
        let fwd_cost_mini = fwd_tok_est * 0.40 / 1e6;
        println!("  raw_bytes_total       : {raw_total_bytes} (~{raw_tok_est:.0} tok)");
        println!("  proxied_bytes_total   : {fwd_total_bytes} (~{fwd_tok_est:.0} tok)");
        println!("  byte_payload_saving   : {pct_saved:.1}%");
        println!("  implied_uncached_4.1  : ${raw_cost_41:.6} -> ${fwd_cost_41:.6}");
        println!("  implied_uncached_mini : ${raw_cost_mini:.6} -> ${fwd_cost_mini:.6}");
        println!("  prefix_breaks         : {prefix_breaks} / {}", caps.len() - 1);
        println!("  prompt_cache_key      : {first_key} (stable={all_keys_match})");
        println!("  per_turn_bytes        :");
        for (i, (rb, cap)) in per_turn_raw.iter().zip(caps.iter()).enumerate() {
            let pct = (1.0 - cap.body_bytes as f64 / *rb as f64) * 100.0;
            println!("    turn {}: raw={rb} -> proxied={} ({pct:+.1}%)", i + 1, cap.body_bytes);
        }
        assert_eq!(prefix_breaks, 0, "KV prefix broken across turns!");
        assert!(all_keys_match, "prompt_cache_key changed mid-conversation!");
    }

    handle.shutdown().await;
}
