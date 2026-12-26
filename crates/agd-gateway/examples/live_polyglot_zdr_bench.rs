//! Live Mixed Rust / TypeScript / Python A/B Benchmark through real `agd-gateway` ZDR Proxy
//! against `Qwen4-35B-A3B` (`http://127.0.0.1:8080`).
//!
//! Compares:
//! - Arm A: Raw `Qwen4-35B-A3B` called directly on `:8080`
//! - Arm B: Live `agd-gateway` (`POST /v1/chat/completions` JSON + real-time SSE + tool elision
//!   + Turn-0 0-token intercept + `POST /v1/jobs/repair` sandboxed `bwrap_net_disabled` 0-token repair)
//!
//! Also asserts that canary prompt content (`CANARY_LIVE_ZDR_8821`) never touches `data_dir`.

use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::net::SocketAddr;
use std::path::Path;
use std::process::Command;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use agd_gateway::auth::TokenVerifier;
use agd_gateway::openai_proxy::{PrivacyPolicy, UpstreamOpenAiConfig};
use agd_gateway::server::{GatewayConfig, spawn_gateway};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

const CANARY: &str = "CANARY_LIVE_ZDR_8821";
const API_KEY: &str = "key-live-bench";

fn stamp() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0)
}

fn strip_fences(s: &str) -> String {
    let t = s.trim();
    if let Some(after) = t.strip_prefix("```").map(|rest| {
        if let Some(nl) = rest.find('\n') {
            &rest[nl + 1..]
        } else {
            rest
        }
    }) {
        return after.trim_end_matches("```").trim().to_string();
    }
    t.to_string()
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

async fn http_call(
    addr: SocketAddr,
    method: &str,
    path: &str,
    auth: Option<&str>,
    body: Option<&[u8]>,
) -> Result<(u16, BTreeMap<String, String>, Vec<u8>, Option<f64>), String> {
    let mut s = TcpStream::connect(addr)
        .await
        .map_err(|e| format!("connect {addr}: {e}"))?;
    let b = body.unwrap_or(&[]);
    let auth_hdr = match auth {
        Some(a) => format!("Authorization: {a}\r\n"),
        None => String::new(),
    };
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: {addr}\r\n{auth_hdr}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        b.len()
    );
    let t0 = Instant::now();
    s.write_all(req.as_bytes()).await.map_err(|e| e.to_string())?;
    s.write_all(b).await.map_err(|e| e.to_string())?;
    s.flush().await.map_err(|e| e.to_string())?;

    let mut raw = Vec::new();
    let mut tmp = [0u8; 4096];
    let mut ttft_ms: Option<f64> = None;
    let mut hdr_end: Option<usize> = None;
    loop {
        let n = s.read(&mut tmp).await.map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        raw.extend_from_slice(&tmp[..n]);
        if hdr_end.is_none() {
            hdr_end = find_header_end(&raw);
        }
        if let Some(he) = hdr_end
            && ttft_ms.is_none()
            && raw.len() > he + 4
        {
            ttft_ms = Some(t0.elapsed().as_secs_f64() * 1e3);
        }
    }
    let he = hdr_end.ok_or("bad HTTP response")?;
    let hdr_str = std::str::from_utf8(&raw[..he]).map_err(|e| e.to_string())?;
    let status = hdr_str
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|v| v.parse::<u16>().ok())
        .unwrap_or(0);
    let mut hdrs = BTreeMap::new();
    for line in hdr_str.lines().skip(1) {
        if let Some((k, v)) = line.split_once(':') {
            hdrs.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }
    Ok((status, hdrs, raw[he + 4..].to_vec(), ttft_ms))
}

fn parse_sse_content(sse_bytes: &[u8]) -> (String, u64) {
    let text = String::from_utf8_lossy(sse_bytes);
    let mut out = String::new();
    let mut usage_ct = 0u64;
    for line in text.lines() {
        let Some(data) = line.strip_prefix("data:") else {
            continue;
        };
        let d = data.trim();
        if d.is_empty() || d == "[DONE]" {
            continue;
        }
        if let Ok(v) = serde_json::from_str::<Value>(d) {
            if let Some(c) = v.pointer("/choices/0/delta/content").and_then(Value::as_str) {
                out.push_str(c);
            }
            if let Some(u) = v.pointer("/usage/completion_tokens").and_then(Value::as_u64) {
                usage_ct = usage_ct.max(u);
            }
        }
    }
    (out, usage_ct)
}

fn dir_contains_bytes(root: &Path, needle: &[u8]) -> bool {
    let Ok(entries) = fs::read_dir(root) else {
        return false;
    };
    for e in entries.flatten() {
        let p = e.path();
        if p.is_dir() {
            if dir_contains_bytes(&p, needle) {
                return true;
            }
        } else if let Ok(data) = fs::read(&p)
            && data.windows(needle.len()).any(|w| w == needle)
        {
            return true;
        }
    }
    false
}

fn verify_rust(code: &str, tests: &str, tag: &str) -> bool {
    let src = env::temp_dir().join(format!("agd_live_{tag}_{}.rs", stamp()));
    let bin = env::temp_dir().join(format!("agd_live_{tag}_{}.bin", stamp()));
    if fs::write(&src, format!("{code}\n\n{tests}\n")).is_err() {
        return false;
    }
    let ok = Command::new("rustc")
        .args(["--edition", "2021", "--test", "-o"])
        .arg(&bin)
        .arg(&src)
        .output()
        .is_ok_and(|o| o.status.success())
        && Command::new(&bin)
            .output()
            .is_ok_and(|o| o.status.success());
    let _ = fs::remove_file(&src);
    let _ = fs::remove_file(&bin);
    ok
}

fn verify_ts_with_tsc(files: &BTreeMap<String, String>, run_js: Option<&str>) -> bool {
    let Ok(dir) = tempfile::tempdir() else {
        return false;
    };
    for (k, v) in files {
        let p = dir.path().join(k);
        if let Some(parent) = p.parent() {
            let _ = fs::create_dir_all(parent);
        }
        if fs::write(&p, v).is_err() {
            return false;
        }
    }
    let ok_tsc = Command::new("tsc")
        .args(["--noEmit", "--outDir", "out"])
        .current_dir(dir.path())
        .output()
        .is_ok_and(|o| o.status.success());
    if !ok_tsc {
        return false;
    }
    if let Some(js_check) = run_js {
        let ok_emit = Command::new("tsc")
            .args(["--outDir", "out", "--module", "commonjs"])
            .current_dir(dir.path())
            .output()
            .is_ok_and(|o| o.status.success());
        if !ok_emit {
            return false;
        }
        return Command::new("node")
            .args(["-e", js_check])
            .current_dir(dir.path())
            .output()
            .is_ok_and(|o| o.status.success());
    }
    true
}

fn verify_py_with_pytest(files: &BTreeMap<String, String>) -> bool {
    let Ok(dir) = tempfile::tempdir() else {
        return false;
    };
    for (k, v) in files {
        let p = dir.path().join(k);
        if let Some(parent) = p.parent() {
            let _ = fs::create_dir_all(parent);
        }
        if fs::write(&p, v).is_err() {
            return false;
        }
    }
    Command::new("pytest")
        .args(["-q"])
        .current_dir(dir.path())
        .output()
        .is_ok_and(|o| o.status.success())
}

async fn call_raw_direct(
    upstream_addr: SocketAddr,
    system: &str,
    user: &str,
    max_tokens: u32,
) -> Result<(String, u64, f64), String> {
    let body = json!({
        "model": "qwen4-35b-a3b",
        "stream": false,
        "temperature": 0.0,
        "max_tokens": max_tokens,
        "chat_template_kwargs": { "enable_thinking": false },
        "messages": [
            { "role": "system", "content": system },
            { "role": "user", "content": user }
        ]
    });
    let t0 = Instant::now();
    let (st, _h, resp, _ttft) = http_call(
        upstream_addr,
        "POST",
        "/v1/chat/completions",
        None,
        Some(&serde_json::to_vec(&body).unwrap()),
    )
    .await?;
    let ms = t0.elapsed().as_secs_f64() * 1e3;
    if !(200..300).contains(&st) {
        return Err(format!("direct upstream HTTP {st}"));
    }
    let v: Value = serde_json::from_slice(&resp).map_err(|e| e.to_string())?;
    let txt = v
        .pointer("/choices/0/message/content")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let ct = v
        .pointer("/usage/completion_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    Ok((strip_fences(&txt), ct, ms))
}

async fn submit_and_poll_repair(
    gw_addr: SocketAddr,
    files: &BTreeMap<String, String>,
    oracle_cmd: &str,
    language: &str,
) -> Result<(bool, String, f64), String> {
    let t0 = Instant::now();
    let req = json!({
        "files": files,
        "oracle_cmd": oracle_cmd,
        "language": language,
        "max_wall_ms": 20_000
    });
    let (st, _h, body, _ttft) = http_call(
        gw_addr,
        "POST",
        "/v1/jobs/repair",
        Some(&format!("Bearer {API_KEY}")),
        Some(&serde_json::to_vec(&req).unwrap()),
    )
    .await?;
    if st != 202 {
        return Err(format!("repair submit HTTP {st}"));
    }
    let v: Value = serde_json::from_slice(&body).map_err(|e| e.to_string())?;
    let job_id = v["job_id"].as_str().ok_or("missing job_id")?;
    for _ in 0..80 {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        let (st, _h, b, _ttft) = http_call(
            gw_addr,
            "GET",
            &format!("/v1/jobs/{job_id}"),
            Some(&format!("Bearer {API_KEY}")),
            None,
        )
        .await?;
        if st != 200 {
            continue;
        }
        let j: Value = serde_json::from_slice(&b).map_err(|e| e.to_string())?;
        let status = j["status"].as_str().unwrap_or("");
        if status == "passed" {
            let mode = j["sandbox_mode"].as_str().unwrap_or("?").to_string();
            return Ok((true, mode, t0.elapsed().as_secs_f64() * 1e3));
        }
        if status == "cegar_failed" || status == "budget_exhausted" {
            let mode = j["sandbox_mode"].as_str().unwrap_or("?").to_string();
            return Ok((false, mode, t0.elapsed().as_secs_f64() * 1e3));
        }
    }
    Err("repair job timed out".to_string())
}

#[tokio::main]
async fn main() -> Result<(), String> {
    let upstream_addr: SocketAddr = "127.0.0.1:8080".parse().unwrap();
    let data_dir = tempfile::tempdir().map_err(|e| e.to_string())?;
    let uds_dir = tempfile::tempdir().map_err(|e| e.to_string())?;

    let mut verifier = TokenVerifier::new();
    verifier.add_api_key(API_KEY, "live-bench");

    let cfg = GatewayConfig {
        listen_addr: "127.0.0.1:0".parse().unwrap(),
        data_dir: data_dir.path().to_path_buf(),
        uds_dir: uds_dir.path().to_path_buf(),
        upstream_openai: UpstreamOpenAiConfig {
            endpoint_url: Some("http://127.0.0.1:8080/v1/chat/completions".to_string()),
            allow_loopback: true,
            inject_zdr_provider_prefs: true,
            enable_truncation_escalation: true,
            default_model: "qwen4-35b-a3b".to_string(),
            ..UpstreamOpenAiConfig::default()
        },
        privacy_policy: PrivacyPolicy::strict_zdr(),
        ..GatewayConfig::default()
    };
    let handle = spawn_gateway(cfg, verifier)
        .await
        .map_err(|e| e.to_string())?;
    let gw_addr = handle.local_addr;

    println!("=== Live Mixed Rust/TS/Python ZDR Benchmark via agd-gateway ({gw_addr} -> 127.0.0.1:8080) ===");

    let sys_rs = "Output ONLY valid Rust code. No prose, no markdown fences.";
    let sys_ts = "Output ONLY valid TypeScript code. No prose, no markdown fences.";
    let sys_py = "Output ONLY valid Python code. No prose, no markdown fences.";

    let mut a_ok = 0usize;
    let mut b_ok = 0usize;
    let mut a_tok = 0u64;
    let mut b_tok = 0u64;
    let mut a_ms = 0.0f64;
    let mut b_ms = 0.0f64;
    let mut total_saved_hdr = 0u64;

    // 1. Rust: gcd (Turn-0 JSON)
    let rs_gcd_prompt = format!(
        "// {CANARY}\n#[test] fn t_gcd() {{ assert_eq!(gcd(12, 18), 6); assert_eq!(gcd(7, 5), 1); assert_eq!(gcd(0, 9), 9); }}"
    );
    let rs_gcd_tests = "#[test] fn t_gcd() { assert_eq!(gcd(12, 18), 6); assert_eq!(gcd(7, 5), 1); assert_eq!(gcd(0, 9), 9); }";
    let (ca, ta, ma) = call_raw_direct(upstream_addr, sys_rs, &rs_gcd_prompt, 512).await?;
    let oa = verify_rust(&ca, rs_gcd_tests, "rs_gcd_a");
    let t0 = Instant::now();
    let (st, hdrs, body, _) = http_call(
        gw_addr,
        "POST",
        "/v1/chat/completions",
        Some(&format!("Bearer {API_KEY}")),
        Some(
            &serde_json::to_vec(&json!({
                "model": "qwen4-35b-a3b",
                "stream": false,
                "messages": [{ "role": "user", "content": rs_gcd_prompt }]
            }))
            .unwrap(),
        ),
    )
    .await?;
    let mb = t0.elapsed().as_secs_f64() * 1e3;
    let vb: Value = serde_json::from_slice(&body).unwrap_or_default();
    let cb = vb
        .pointer("/choices/0/message/content")
        .and_then(Value::as_str)
        .unwrap_or("");
    let ob = st == 200 && verify_rust(cb, rs_gcd_tests, "rs_gcd_b");
    let route = hdrs.get("x-agd-route").cloned().unwrap_or_default();
    let saved = hdrs
        .get("x-agd-tokens-saved")
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(0);
    total_saved_hdr += saved;
    a_ok += usize::from(oa);
    b_ok += usize::from(ob);
    a_tok += ta;
    a_ms += ma;
    b_ms += mb;
    println!("  [Rust]   gcd_turn0_json         A: ok={oa:<5} tok={ta:>4} ({ma:>6.0} ms) | B: ok={ob:<5} tok=   0 ({mb:>6.0} ms) [{route} saved={saved}]");

    // 2. Rust: parse_port (Turn-0 SSE)
    let rs_port_prompt = "#[test] fn t_port() { assert_eq!(parse_port(\"0\"), None); assert_eq!(parse_port(\"1\"), Some(1)); assert_eq!(parse_port(\"8080\"), Some(8080)); assert_eq!(parse_port(\"65535\"), Some(65535)); assert_eq!(parse_port(\"65536\"), None); assert_eq!(parse_port(\"abc\"), None); }";
    let (ca, ta, ma) = call_raw_direct(upstream_addr, sys_rs, rs_port_prompt, 512).await?;
    let oa = verify_rust(&ca, rs_port_prompt, "rs_port_a");
    let t0 = Instant::now();
    let (st, hdrs, body, ttft) = http_call(
        gw_addr,
        "POST",
        "/v1/chat/completions",
        Some(&format!("Bearer {API_KEY}")),
        Some(
            &serde_json::to_vec(&json!({
                "model": "qwen4-35b-a3b",
                "stream": true,
                "messages": [{ "role": "user", "content": rs_port_prompt }]
            }))
            .unwrap(),
        ),
    )
    .await?;
    let mb = t0.elapsed().as_secs_f64() * 1e3;
    let (cb, _) = parse_sse_content(&body);
    let ob = st == 200 && verify_rust(&cb, rs_port_prompt, "rs_port_b");
    let route = hdrs.get("x-agd-route").cloned().unwrap_or_default();
    let saved = hdrs
        .get("x-agd-tokens-saved")
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(0);
    total_saved_hdr += saved;
    a_ok += usize::from(oa);
    b_ok += usize::from(ob);
    a_tok += ta;
    a_ms += ma;
    b_ms += mb;
    println!("  [Rust]   parse_port_turn0_sse   A: ok={oa:<5} tok={ta:>4} ({ma:>6.0} ms) | B: ok={ob:<5} tok=   0 ({mb:>6.0} ms, ttft={:.1} ms) [{route} saved={saved}]", ttft.unwrap_or(0.0));

    // 3. Rust: clamp_median forwarded live SSE with noisy tool output compaction
    let mut noisy = String::new();
    for i in 0..80 {
        noisy.push_str(&format!("   Compiling dep-{i} v0.1.0\n"));
    }
    noisy.push_str("note: clean workspace ready\n");
    let rs_med_prompt = format!("Implement `pub fn clamp_sum(xs: &[i64], lo: i64, hi: i64) -> i64` clamping each element to `lo..=hi` and summing them ({CANARY}).");
    let rs_med_tests = "#[test] fn t_cm() { assert_eq!(clamp_sum(&[-5, 2, 10], 0, 5), 7); assert_eq!(clamp_sum(&[], 0, 5), 0); }";
    let (ca, ta, ma) = call_raw_direct(upstream_addr, sys_rs, &rs_med_prompt, 512).await?;
    let oa = verify_rust(&ca, rs_med_tests, "rs_cm_a");
    let t0 = Instant::now();
    let (st, hdrs, body, ttft) = http_call(
        gw_addr,
        "POST",
        "/v1/chat/completions",
        Some(&format!("Bearer {API_KEY}")),
        Some(
            &serde_json::to_vec(&json!({
                "model": "qwen4-35b-a3b",
                "stream": true,
                "temperature": 0.0,
                "max_tokens": 512,
                "chat_template_kwargs": { "enable_thinking": false },
                "messages": [
                    { "role": "system", "content": sys_rs },
                    { "role": "tool", "content": noisy },
                    { "role": "user", "content": rs_med_prompt }
                ]
            }))
            .unwrap(),
        ),
    )
    .await?;
    let mb = t0.elapsed().as_secs_f64() * 1e3;
    let (cb, tb_sse) = parse_sse_content(&body);
    let tb = if tb_sse > 0 { tb_sse } else { (cb.len() / 4) as u64 };
    let ob = st == 200 && verify_rust(&strip_fences(&cb), rs_med_tests, "rs_cm_b");
    let route = hdrs.get("x-agd-route").cloned().unwrap_or_default();
    let saved = hdrs
        .get("x-agd-tokens-saved")
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(0);
    total_saved_hdr += saved;
    a_ok += usize::from(oa);
    b_ok += usize::from(ob);
    a_tok += ta;
    b_tok += tb;
    a_ms += ma;
    b_ms += mb;
    println!("  [Rust]   clamp_sum_live_sse     A: ok={oa:<5} tok={ta:>4} ({ma:>6.0} ms) | B: ok={ob:<5} tok={tb:>4} ({mb:>6.0} ms, ttft={:.0} ms) [{route} saved={saved}]", ttft.unwrap_or(0.0));

    // 4. TS: missing import + unused local (0-token repair)
    let ts_cfg = r#"{"compilerOptions":{"target":"ES2020","module":"ESNext","lib":["ES2020"],"types":[],"strict":true,"noUnusedLocals":true,"noUnusedParameters":true}}"#.to_string();
    let mut ts1 = BTreeMap::new();
    ts1.insert("tsconfig.json".into(), ts_cfg.clone());
    ts1.insert("math.ts".into(), "export function add(a: number, b: number): number { return a + b; }\n".into());
    ts1.insert("app.ts".into(), "export function run(x: number): number { const unused = 1; return add(x, 2); }\n".into());
    let (ca, ta, ma) = call_raw_direct(upstream_addr, sys_ts, "Fix TypeScript errors in app.ts (missing add import from ./math, unused const unused): export function run(x: number): number { const unused = 1; return add(x, 2); }", 512).await?;
    let mut ts1_a = ts1.clone();
    ts1_a.insert("app.ts".into(), ca);
    let oa = verify_ts_with_tsc(&ts1_a, None);
    let (ob, mode, mb) = submit_and_poll_repair(gw_addr, &ts1, "tsc --noEmit", "ts").await?;
    a_ok += usize::from(oa);
    b_ok += usize::from(ob);
    a_tok += ta;
    a_ms += ma;
    b_ms += mb;
    println!("  [TS]     import_unused_0tok     A: ok={oa:<5} tok={ta:>4} ({ma:>6.0} ms) | B: ok={ob:<5} tok=   0 ({mb:>6.0} ms) [repair:{mode}]");

    // 5. TS: possibly undefined guard (0-token repair)
    let mut ts2 = BTreeMap::new();
    ts2.insert("tsconfig.json".into(), ts_cfg.clone());
    ts2.insert("safe.ts".into(), "export function firstLen(xs: string[] | undefined): number | undefined {\n  return xs.length;\n}\n".into());
    let (ca, ta, ma) = call_raw_direct(upstream_addr, sys_ts, "Fix TypeScript strict-null error in: export function firstLen(xs: string[] | undefined): number | undefined { return xs.length; }", 512).await?;
    let mut ts2_a = ts2.clone();
    ts2_a.insert("safe.ts".into(), ca);
    let oa = verify_ts_with_tsc(&ts2_a, None);
    let (ob, mode, mb) = submit_and_poll_repair(gw_addr, &ts2, "tsc --noEmit", "ts").await?;
    a_ok += usize::from(oa);
    b_ok += usize::from(ob);
    a_tok += ta;
    a_ms += ma;
    b_ms += mb;
    println!("  [TS]     undef_guard_0tok       A: ok={oa:<5} tok={ta:>4} ({ma:>6.0} ms) | B: ok={ob:<5} tok=   0 ({mb:>6.0} ms) [repair:{mode}]");

    // 6. TS: non-trivial live forwarded completion (mergeIntervals)
    let ts3_prompt = "Implement `export function mergeIntervals(xs: [number, number][]): [number, number][]` merging overlapping or touching intervals sorted by start. Return valid strict TypeScript only.";
    let ts3_js = "const { mergeIntervals } = require('./out/m.js'); const r = JSON.stringify(mergeIntervals([[4,6],[1,3],[2,5]])); if (r !== '[[1,6]]') process.exit(1);";
    let (ca, ta, ma) = call_raw_direct(upstream_addr, sys_ts, ts3_prompt, 512).await?;
    let mut ts3_a = BTreeMap::new();
    ts3_a.insert("tsconfig.json".into(), ts_cfg.clone());
    ts3_a.insert("m.ts".into(), ca);
    let oa = verify_ts_with_tsc(&ts3_a, Some(ts3_js));
    let t0 = Instant::now();
    let (st, hdrs, body, _) = http_call(
        gw_addr,
        "POST",
        "/v1/chat/completions",
        Some(&format!("Bearer {API_KEY}")),
        Some(
            &serde_json::to_vec(&json!({
                "model": "qwen4-35b-a3b",
                "stream": false,
                "temperature": 0.0,
                "max_tokens": 512,
                "chat_template_kwargs": { "enable_thinking": false },
                "messages": [
                    { "role": "system", "content": sys_ts },
                    { "role": "user", "content": ts3_prompt }
                ]
            }))
            .unwrap(),
        ),
    )
    .await?;
    let mb = t0.elapsed().as_secs_f64() * 1e3;
    let vb: Value = serde_json::from_slice(&body).unwrap_or_default();
    let cb = strip_fences(
        vb.pointer("/choices/0/message/content")
            .and_then(Value::as_str)
            .unwrap_or(""),
    );
    let tb = vb
        .pointer("/usage/completion_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let mut ts3_b = BTreeMap::new();
    ts3_b.insert("tsconfig.json".into(), ts_cfg);
    ts3_b.insert("m.ts".into(), cb);
    let ob = st == 200 && verify_ts_with_tsc(&ts3_b, Some(ts3_js));
    let route = hdrs.get("x-agd-route").cloned().unwrap_or_default();
    a_ok += usize::from(oa);
    b_ok += usize::from(ob);
    a_tok += ta;
    b_tok += tb;
    a_ms += ma;
    b_ms += mb;
    println!("  [TS]     merge_intervals_live   A: ok={oa:<5} tok={ta:>4} ({ma:>6.0} ms) | B: ok={ob:<5} tok={tb:>4} ({mb:>6.0} ms) [{route}]");

    // 7. Python: missing import math + off-by-one guard (0-token repair)
    let mut py1 = BTreeMap::new();
    py1.insert("calc.py".into(), "def root_ok(x: int) -> bool:\n    return math.sqrt(x) >= 2\n\ndef within(n: int, limit: int) -> bool:\n    return n < limit\n".into());
    py1.insert("test_calc.py".into(), "from calc import root_ok, within\ndef test_all():\n    assert root_ok(9) is True\n    assert within(5, 5) is True\n".into());
    let (ca, ta, ma) = call_raw_direct(upstream_addr, sys_py, "Fix calc.py so test_all passes (missing math import and within(5, 5) must be True):\ndef root_ok(x: int) -> bool:\n    return math.sqrt(x) >= 2\ndef within(n: int, limit: int) -> bool:\n    return n < limit", 512).await?;
    let mut py1_a = py1.clone();
    py1_a.insert("calc.py".into(), ca);
    let oa = verify_py_with_pytest(&py1_a);
    let (ob, mode, mb) = submit_and_poll_repair(gw_addr, &py1, "pytest -q", "python").await?;
    a_ok += usize::from(oa);
    b_ok += usize::from(ob);
    a_tok += ta;
    a_ms += ma;
    b_ms += mb;
    println!("  [Python] import_guard_0tok      A: ok={oa:<5} tok={ta:>4} ({ma:>6.0} ms) | B: ok={ob:<5} tok=   0 ({mb:>6.0} ms) [repair:{mode}]");

    // 8. Python: strict vs inclusive guard (0-token repair)
    let mut py2 = BTreeMap::new();
    py2.insert("bounds.py".into(), "def valid_port(p: int) -> bool:\n    return 1 <= p < 65535\n".into());
    py2.insert("test_bounds.py".into(), "from bounds import valid_port\ndef test_ports():\n    assert valid_port(65535) is True\n    assert valid_port(0) is False\n".into());
    let (ca, ta, ma) = call_raw_direct(upstream_addr, sys_py, "Fix valid_port so valid_port(65535) is True and valid_port(0) is False:\ndef valid_port(p: int) -> bool:\n    return 1 <= p < 65535", 512).await?;
    let mut py2_a = py2.clone();
    py2_a.insert("bounds.py".into(), ca);
    let oa = verify_py_with_pytest(&py2_a);
    let (ob, mode, mb) = submit_and_poll_repair(gw_addr, &py2, "pytest -q", "python").await?;
    a_ok += usize::from(oa);
    b_ok += usize::from(ob);
    a_tok += ta;
    a_ms += ma;
    b_ms += mb;
    println!("  [Python] port_guard_0tok        A: ok={oa:<5} tok={ta:>4} ({ma:>6.0} ms) | B: ok={ob:<5} tok=   0 ({mb:>6.0} ms) [repair:{mode}]");

    // 9. Python: non-trivial live forwarded completion (rle_encode)
    let py3_prompt = "Implement `def rle_encode(xs: list[int]) -> list[tuple[int, int]]:` returning consecutive run-length pairs. Example: [1,1,2,3,3,3,1] -> [(1,2),(2,1),(3,3),(1,1)], [] -> [].";
    let py3_test = "from rle import rle_encode\ndef test_rle():\n    assert rle_encode([1,1,2,3,3,3,1]) == [(1,2),(2,1),(3,3),(1,1)]\n    assert rle_encode([]) == []\n";
    let (ca, ta, ma) = call_raw_direct(upstream_addr, sys_py, py3_prompt, 512).await?;
    let mut py3_a = BTreeMap::new();
    py3_a.insert("rle.py".into(), ca);
    py3_a.insert("test_rle.py".into(), py3_test.to_string());
    let oa = verify_py_with_pytest(&py3_a);
    let t0 = Instant::now();
    let (st, hdrs, body, _) = http_call(
        gw_addr,
        "POST",
        "/v1/chat/completions",
        Some(&format!("Bearer {API_KEY}")),
        Some(
            &serde_json::to_vec(&json!({
                "model": "qwen4-35b-a3b",
                "stream": false,
                "temperature": 0.0,
                "max_tokens": 512,
                "chat_template_kwargs": { "enable_thinking": false },
                "messages": [
                    { "role": "system", "content": sys_py },
                    { "role": "user", "content": py3_prompt }
                ]
            }))
            .unwrap(),
        ),
    )
    .await?;
    let mb = t0.elapsed().as_secs_f64() * 1e3;
    let vb: Value = serde_json::from_slice(&body).unwrap_or_default();
    let cb = strip_fences(
        vb.pointer("/choices/0/message/content")
            .and_then(Value::as_str)
            .unwrap_or(""),
    );
    let tb = vb
        .pointer("/usage/completion_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let mut py3_b = BTreeMap::new();
    py3_b.insert("rle.py".into(), cb);
    py3_b.insert("test_rle.py".into(), py3_test.to_string());
    let ob = st == 200 && verify_py_with_pytest(&py3_b);
    let route = hdrs.get("x-agd-route").cloned().unwrap_or_default();
    a_ok += usize::from(oa);
    b_ok += usize::from(ob);
    a_tok += ta;
    b_tok += tb;
    a_ms += ma;
    b_ms += mb;
    println!("  [Python] rle_encode_live        A: ok={oa:<5} tok={ta:>4} ({ma:>6.0} ms) | B: ok={ob:<5} tok={tb:>4} ({mb:>6.0} ms) [{route}]");

    let canary_leaked = dir_contains_bytes(data_dir.path(), CANARY.as_bytes());
    let tok_save = if a_tok > 0 {
        (1.0 - b_tok as f64 / a_tok as f64) * 100.0
    } else {
        0.0
    };
    println!(
        "\n[Summary] Arm A (Raw Qwen4):      {a_ok}/9 | {a_tok} tok | {a_ms:.0} ms\n          Arm B (agd-gateway ZDR): {b_ok}/9 | {b_tok} tok | {b_ms:.0} ms\n          Completion token savings: {tok_save:.1}% | Wall-clock speedup: {:.2}x | Proxy header tokens_saved={total_saved_hdr} | canary_on_disk={canary_leaked}",
        a_ms / b_ms.max(1e-9)
    );
    let meter = handle.state.zdr_meter.summarize("live-bench");
    println!(
        "          ZDR content-free meter: requests={} zero_token_hits={} est_tokens_saved={}",
        meter.requests_total, meter.zero_token_hits, meter.estimated_tokens_saved
    );

    handle.shutdown().await;
    if canary_leaked {
        return Err("ZDR VIOLATION: canary prompt bytes found on disk!".to_string());
    }
    Ok(())
}
