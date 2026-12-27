//! Drop-in local loopback shim (`agd shim`) that unlocks gzip + zero-knowledge delta wire
//! transport (`POST /v1/zdr/session` + `X-Agd-Delta-Base`) and the full optimization header
//! profile for unmodified OpenAI / Anthropic / Responses coding harnesses.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agd_gateway::api_limits_v3::{SavingsReceipt, verify_savings_receipt};
use agd_gateway::api_limits_v4::{gzip_compress, gzip_decompress};
use clap::Args;
use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use zeroize::Zeroizing;

use crate::{CliError, Result};

const MAX_HEADER_BYTES: usize = 64 * 1024;
const MAX_BODY_BYTES: usize = 8 * 1024 * 1024;
const MAX_THREADS: usize = 16;

/// CLI arguments for `agd shim`.
#[derive(Debug, Clone, PartialEq, Args)]
pub struct ShimArgs {
    /// Local loopback address for harnesses to target (`OPENAI_BASE_URL` / `ANTHROPIC_BASE_URL`).
    #[arg(long, default_value = "127.0.0.1:8088")]
    pub listen: SocketAddr,
    /// Upstream gateway base URL (e.g. `http://127.0.0.1:18090`).
    #[arg(long, default_value = "http://127.0.0.1:18090")]
    pub upstream: String,
    /// Optional explicit API key forwarded as `Authorization: Bearer <key>`.
    #[arg(long)]
    pub api_key: Option<String>,
    /// Environment variable containing the upstream API key when `--api-key` is omitted.
    #[arg(long, default_value = "AGD_API_KEY")]
    pub api_key_env: String,
    /// Optional tenant ID used by `GET /shim/stats` to fetch and verify the signed savings receipt.
    #[arg(long)]
    pub tenant: Option<String>,
    /// Disable automatic client-keyed delta wire compression.
    #[arg(long)]
    pub disable_delta: bool,
    /// Enable zero-schema line-patch mode for self-hosted fast endpoints.
    #[arg(long)]
    pub enable_gbnf_patch: bool,
}

#[derive(Clone, Debug)]
struct ThreadCheckpoint {
    digest: String,
    msg_count: usize,
    tools_hash: [u8; 32],
    prefix_hashes: Vec<[u8; 32]>,
    seq: u64,
}

#[derive(Default)]
struct ShimMetrics {
    requests: u64,
    raw_upload_bytes: u64,
    wire_upload_bytes: u64,
    delta_hits: u64,
    next_seq: u64,
    threads: BTreeMap<[u8; 32], ThreadCheckpoint>,
}

/// Shared volatile-RAM state for one `agd shim` process.
pub struct ShimState {
    upstream_host: String,
    upstream_port: u16,
    upstream_base_path: String,
    api_key: Option<Zeroizing<String>>,
    tenant: Option<String>,
    disable_delta: bool,
    enable_gbnf_patch: bool,
    session_key: Zeroizing<String>,
    metrics: Mutex<ShimMetrics>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ShimStats {
    pub requests: u64,
    pub raw_upload_bytes: u64,
    pub wire_upload_bytes: u64,
    pub upload_saved_pct: f64,
    pub delta_hits: u64,
    pub receipt_verified: Option<bool>,
    pub receipt_savings_pct: Option<f64>,
    pub receipt_verified_equivalence_pct: Option<f64>,
}

pub struct ShimHandle {
    pub local_addr: SocketAddr,
    shutdown_tx: watch::Sender<bool>,
    task: JoinHandle<()>,
}

impl ShimHandle {
    pub async fn shutdown(self) {
        let _ = self.shutdown_tx.send(true);
        let _ = self.task.await;
    }
}

fn generate_session_key() -> Zeroizing<String> {
    let mut raw = [0u8; 24];
    SystemRandom::new()
        .fill(&mut raw)
        .expect("system RNG failed");
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(48);
    for b in raw {
        s.push(HEX[(b >> 4) as usize] as char);
        s.push(HEX[(b & 0x0f) as usize] as char);
    }
    Zeroizing::new(s)
}

fn parse_http_upstream(url: &str) -> Result<(String, u16, String)> {
    let rest = url
        .strip_prefix("http://")
        .ok_or_else(|| CliError::InvalidArgument("agd shim supports http:// loopback/proxy upstreams".into()))?;
    let (host_port, path) = match rest.find('/') {
        Some(i) => (&rest[..i], rest[i..].trim_end_matches('/').to_string()),
        None => (rest, String::new()),
    };
    let (host, port) = match host_port.rsplit_once(':') {
        Some((h, p)) => (
            h.to_string(),
            p.parse::<u16>()
                .map_err(|_| CliError::InvalidArgument(format!("invalid upstream port: {p}")))?,
        ),
        None => (host_port.to_string(), 80),
    };
    Ok((host, port, path))
}

impl ShimState {
    pub fn from_args(args: &ShimArgs) -> Result<Self> {
        let (upstream_host, upstream_port, upstream_base_path) =
            parse_http_upstream(&args.upstream)?;
        let api_key = args
            .api_key
            .clone()
            .or_else(|| std::env::var(&args.api_key_env).ok())
            .filter(|s| !s.trim().is_empty())
            .map(Zeroizing::new);
        Ok(Self {
            upstream_host,
            upstream_port,
            upstream_base_path,
            api_key,
            tenant: args.tenant.clone(),
            disable_delta: args.disable_delta,
            enable_gbnf_patch: args.enable_gbnf_patch,
            session_key: generate_session_key(),
            metrics: Mutex::new(ShimMetrics::default()),
        })
    }
}

pub async fn spawn_shim(args: ShimArgs) -> Result<ShimHandle> {
    let state = Arc::new(ShimState::from_args(&args)?);
    let listener = TcpListener::bind(args.listen).await?;
    let local_addr = listener.local_addr()?;
    let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
    let task = tokio::spawn(async move {
        loop {
            tokio::select! {
                res = listener.accept() => {
                    match res {
                        Ok((stream, _)) => {
                            let st = Arc::clone(&state);
                            tokio::spawn(async move {
                                let _ = handle_client_conn(stream, st).await;
                            });
                        }
                        Err(_) => break,
                    }
                }
                _ = shutdown_rx.changed() => {
                    if *shutdown_rx.borrow() {
                        break;
                    }
                }
            }
        }
    });
    Ok(ShimHandle {
        local_addr,
        shutdown_tx,
        task,
    })
}

pub async fn run_shim(args: ShimArgs) -> Result<()> {
    let handle = spawn_shim(args.clone()).await?;
    println!(
        "agd shim listening on http://{} -> {} (delta={})",
        handle.local_addr,
        args.upstream,
        !args.disable_delta
    );
    tokio::signal::ctrl_c().await?;
    handle.shutdown().await;
    Ok(())
}

struct ParsedHttpReq {
    method: String,
    target: String,
    path: String,
    headers: BTreeMap<String, String>,
    body: Vec<u8>,
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

async fn read_http_req(stream: &mut TcpStream) -> std::io::Result<Option<ParsedHttpReq>> {
    let mut buf = Vec::with_capacity(2048);
    let mut chunk = [0u8; 4096];
    let split = loop {
        if let Some(pos) = find_header_end(&buf) {
            break pos;
        }
        if buf.len() >= MAX_HEADER_BYTES {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "headers too large",
            ));
        }
        let n = tokio::time::timeout(Duration::from_secs(30), stream.read(&mut chunk))
            .await
            .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "header timeout"))??;
        if n == 0 {
            return Ok(None);
        }
        buf.extend_from_slice(&chunk[..n]);
    };
    let head = String::from_utf8_lossy(&buf[..split]).to_string();
    let mut lines = head.split("\r\n");
    let first = lines.next().unwrap_or("");
    let mut parts = first.split_whitespace();
    let method = parts.next().unwrap_or("").to_ascii_uppercase();
    let target = parts.next().unwrap_or("/").to_string();
    let path = target
        .split_once('?')
        .map(|(p, _)| p)
        .unwrap_or(&target)
        .to_string();
    let mut headers = BTreeMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }
    let content_len = headers
        .get("content-length")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(0)
        .min(MAX_BODY_BYTES);
    let mut body = buf[split + 4..].to_vec();
    while body.len() < content_len {
        let n = stream.read(&mut chunk).await?;
        if n == 0 {
            break;
        }
        body.extend_from_slice(&chunk[..n]);
    }
    body.truncate(content_len);
    Ok(Some(ParsedHttpReq {
        method,
        target,
        path,
        headers,
        body,
    }))
}

async fn send_upstream(
    state: &ShimState,
    method: &str,
    path: &str,
    headers: &[(String, String)],
    body: &[u8],
) -> std::io::Result<(u16, BTreeMap<String, String>, Vec<u8>)> {
    let addr = format!("{}:{}", state.upstream_host, state.upstream_port);
    let mut up = TcpStream::connect(&addr).await?;
    let full_path = format!("{}{path}", state.upstream_base_path);
    let mut head = format!(
        "{method} {full_path} HTTP/1.1\r\nHost: {addr}\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    for (k, v) in headers {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str("\r\n");
    up.write_all(head.as_bytes()).await?;
    if !body.is_empty() {
        up.write_all(body).await?;
    }
    up.flush().await?;

    let mut raw = Vec::new();
    up.read_to_end(&mut raw).await?;
    let Some(split) = find_header_end(&raw) else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "invalid upstream HTTP response",
        ));
    };
    let hs = String::from_utf8_lossy(&raw[..split]).to_string();
    let mut lines = hs.split("\r\n");
    let code = lines
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(502);
    let mut rh = BTreeMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            rh.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }
    Ok((code, rh, raw[split + 4..].to_vec()))
}

fn hash_value(v: &Value) -> [u8; 32] {
    let bytes = serde_json::to_vec(v).unwrap_or_default();
    *blake3::hash(&bytes).as_bytes()
}

fn thread_key(path: &str, v: &Value, arr_key: &str) -> Option<[u8; 32]> {
    let arr = v.get(arr_key)?.as_array()?;
    let first = arr.first()?;
    let mut h = blake3::Hasher::new();
    h.update(b"agd-shim-thread-v1:");
    h.update(path.as_bytes());
    h.update(b"\0");
    h.update(&serde_json::to_vec(first).unwrap_or_default());
    Some(*h.finalize().as_bytes())
}

fn build_auth_header(req: &ParsedHttpReq, state: &ShimState) -> Option<(String, String)> {
    if let Some(a) = req.headers.get("authorization") {
        Some(("Authorization".to_string(), a.clone()))
    } else if let Some(k) = req.headers.get("x-api-key") {
        Some(("X-Api-Key".to_string(), k.clone()))
    } else {
        state
            .api_key
            .as_ref()
            .map(|k| ("Authorization".to_string(), format!("Bearer {}", k.as_str())))
    }
}

fn optimization_headers(state: &ShimState) -> Vec<(String, String)> {
    let mut h = vec![
        ("X-Agd-Routing".to_string(), "auto".to_string()),
        ("X-Agd-Concise".to_string(), "true".to_string()),
        ("X-Agd-Compact-Out".to_string(), "true".to_string()),
        ("X-Agd-Stabilize-Prefix".to_string(), "true".to_string()),
        ("X-Agd-Prune-Tools".to_string(), "true".to_string()),
        ("X-Agd-Focus-Slice".to_string(), "true".to_string()),
        ("X-Agd-No-Think-Fast".to_string(), "true".to_string()),
        ("X-Agd-Virtual-Tools".to_string(), "true".to_string()),
        ("X-Agd-Zero-Token-Queries".to_string(), "true".to_string()),
        ("X-Agd-Diag-Automaton".to_string(), "true".to_string()),
        ("X-Agd-Micro-Schema".to_string(), "true".to_string()),
        ("X-Agd-Ssa-Plan".to_string(), "true".to_string()),
    ];
    if state.enable_gbnf_patch {
        h.push(("X-Agd-Gbnf-Patch".to_string(), "true".to_string()));
    }
    h
}

async fn write_http_resp(
    stream: &mut TcpStream,
    code: u16,
    content_type: &str,
    extra: &[(String, String)],
    body: &[u8],
) -> std::io::Result<()> {
    let reason = match code {
        200 => "OK",
        204 => "No Content",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        409 => "Conflict",
        502 => "Bad Gateway",
        _ => "Error",
    };
    let mut head = format!(
        "HTTP/1.1 {code} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    for (k, v) in extra {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes()).await?;
    stream.write_all(body).await?;
    stream.flush().await
}

async fn handle_stats(stream: &mut TcpStream, state: &ShimState) -> std::io::Result<()> {
    let (requests, raw_up, wire_up, delta_hits) = {
        let m = state.metrics.lock().unwrap_or_else(|e| e.into_inner());
        (m.requests, m.raw_upload_bytes, m.wire_upload_bytes, m.delta_hits)
    };
    let upload_saved_pct = if raw_up > 0 {
        (((raw_up as f64 - wire_up as f64) / raw_up as f64) * 1000.0).round() / 10.0
    } else {
        0.0
    };
    let mut receipt_verified = None;
    let mut receipt_savings_pct = None;
    let mut receipt_verified_equivalence_pct = None;
    if let Some(ref tenant) = state.tenant {
        let mut hdrs = Vec::new();
        if let Some(ref k) = state.api_key {
            hdrs.push(("Authorization".to_string(), format!("Bearer {}", k.as_str())));
        }
        if let Ok((200, _, rb)) =
            send_upstream(state, "GET", &format!("/v1/zdr/savings/{tenant}"), &hdrs, &[]).await
            && let Ok(rcpt) = serde_json::from_slice::<SavingsReceipt>(&rb)
        {
            receipt_verified = Some(verify_savings_receipt(&rcpt));
            receipt_savings_pct = Some(rcpt.savings_pct);
            receipt_verified_equivalence_pct = rcpt.verified_equivalence_pct;
        }
    }
    let stats = ShimStats {
        requests,
        raw_upload_bytes: raw_up,
        wire_upload_bytes: wire_up,
        upload_saved_pct,
        delta_hits,
        receipt_verified,
        receipt_savings_pct,
        receipt_verified_equivalence_pct,
    };
    let body = serde_json::to_vec(&stats).unwrap_or_else(|_| b"{}".to_vec());
    write_http_resp(stream, 200, "application/json", &[], &body).await
}

fn save_thread_checkpoint(
    state: &ShimState,
    tkey: [u8; 32],
    digest: String,
    msgs: &[Value],
    tools_hash: [u8; 32],
) {
    let prefix_hashes: Vec<[u8; 32]> = msgs.iter().map(hash_value).collect();
    let mut m = state.metrics.lock().unwrap_or_else(|e| e.into_inner());
    m.next_seq = m.next_seq.saturating_add(1);
    let seq = m.next_seq;
    m.threads.insert(
        tkey,
        ThreadCheckpoint {
            digest,
            msg_count: msgs.len(),
            tools_hash,
            prefix_hashes,
            seq,
        },
    );
    while m.threads.len() > MAX_THREADS {
        let oldest = m
            .threads
            .iter()
            .min_by_key(|(_, v)| v.seq)
            .map(|(k, _)| *k);
        if let Some(k) = oldest {
            m.threads.remove(&k);
        } else {
            break;
        }
    }
}

async fn handle_client_conn(mut stream: TcpStream, state: Arc<ShimState>) -> std::io::Result<()> {
    let Some(req) = read_http_req(&mut stream).await? else {
        return Ok(());
    };
    if req.method == "GET" && req.path == "/shim/stats" {
        return handle_stats(&mut stream, &state).await;
    }

    let is_proxy_post = req.method == "POST"
        && matches!(
            req.path.as_str(),
            "/v1/chat/completions" | "/v1/messages" | "/v1/responses"
        );

    if !is_proxy_post {
        let mut hdrs = Vec::new();
        if let Some(auth) = build_auth_header(&req, &state) {
            hdrs.push(auth);
        }
        if let Some(ct) = req.headers.get("content-type") {
            hdrs.push(("Content-Type".to_string(), ct.clone()));
        }
        let (code, rh, body) = send_upstream(&state, &req.method, &req.target, &hdrs, &req.body).await?;
        let ct = rh
            .get("content-type")
            .cloned()
            .unwrap_or_else(|| "application/json".to_string());
        return write_http_resp(&mut stream, code, &ct, &[], &body).await;
    }

    let raw_len = req.body.len() as u64;
    let parsed_opt = serde_json::from_slice::<Value>(&req.body).ok();
    let is_stream = parsed_opt
        .as_ref()
        .and_then(|v| v.get("stream").and_then(Value::as_bool))
        .unwrap_or(false);

    let mut base_hdrs = vec![("Content-Type".to_string(), "application/json".to_string())];
    if let Some(auth) = build_auth_header(&req, &state) {
        base_hdrs.push(auth);
    }
    if let Some(av) = req.headers.get("anthropic-version") {
        base_hdrs.push(("Anthropic-Version".to_string(), av.clone()));
    }
    base_hdrs.extend(optimization_headers(&state));

    let arr_key = if req.path == "/v1/responses" {
        "input"
    } else {
        "messages"
    };

    // Attempt zero-knowledge client-keyed delta transport for non-streaming/streaming matching prefixes.
    let mut tkey_opt = None;
    let mut cur_tools_hash = [0u8; 32];
    let mut full_msgs: Option<Vec<Value>> = None;
    if !state.disable_delta
        && let Some(ref v) = parsed_opt
        && let Some(msgs) = v.get(arr_key).and_then(Value::as_array)
        && let Some(tkey) = thread_key(&req.path, v, arr_key)
    {
        tkey_opt = Some(tkey);
        cur_tools_hash = v.get("tools").map(hash_value).unwrap_or([0u8; 32]);
        full_msgs = Some(msgs.clone());

        let match_cp = {
            let m = state.metrics.lock().unwrap_or_else(|e| e.into_inner());
            m.threads.get(&tkey).cloned()
        };
        if let Some(cp) = match_cp
            && cp.tools_hash == cur_tools_hash
            && msgs.len() > cp.msg_count
            && msgs[..cp.msg_count]
                .iter()
                .zip(cp.prefix_hashes.iter())
                .all(|(mv, ph)| hash_value(mv) == *ph)
        {
            let mut delta_obj = json!({});
            if let Some(obj) = delta_obj.as_object_mut() {
                obj.insert(arr_key.to_string(), Value::Array(msgs[cp.msg_count..].to_vec()));
                if let Some(v_obj) = v.as_object() {
                    for (k, val) in v_obj {
                        if k != arr_key && k != "tools" && k != "system" && k != "instructions" {
                            obj.insert(k.clone(), val.clone());
                        }
                    }
                }
            }
            let delta_raw = serde_json::to_vec(&delta_obj).unwrap_or_default();
            let mut d_hdrs = base_hdrs.clone();
            d_hdrs.push(("X-Agd-Delta-Base".to_string(), cp.digest.clone()));
            d_hdrs.push(("X-Agd-Session-Key".to_string(), state.session_key.as_str().to_string()));
            if !is_stream {
                d_hdrs.push(("Accept-Encoding".to_string(), "gzip".to_string()));
            }
            let (send_body, sent_gz) = if !is_stream && delta_raw.len() >= 256 {
                let gz = gzip_compress(&delta_raw);
                if gz.len() < delta_raw.len() {
                    (gz, true)
                } else {
                    (delta_raw, false)
                }
            } else {
                (delta_raw, false)
            };
            if sent_gz {
                d_hdrs.push(("Content-Encoding".to_string(), "gzip".to_string()));
            }
            let wire_len = send_body.len() as u64;
            let (code, rh, resp_body) =
                send_upstream(&state, "POST", &req.path, &d_hdrs, &send_body).await?;
            if code != 409 {
                {
                    let mut m = state.metrics.lock().unwrap_or_else(|e| e.into_inner());
                    m.requests = m.requests.saturating_add(1);
                    m.raw_upload_bytes = m.raw_upload_bytes.saturating_add(raw_len);
                    m.wire_upload_bytes = m.wire_upload_bytes.saturating_add(wire_len);
                    m.delta_hits = m.delta_hits.saturating_add(1);
                }
                if (200..300).contains(&code)
                    && let Some(nd) = rh.get("x-agd-delta-digest")
                {
                    save_thread_checkpoint(&state, tkey, nd.clone(), msgs, cur_tools_hash);
                }
                let final_body = if rh.get("content-encoding").is_some_and(|v| v.contains("gzip")) {
                    gzip_decompress(&resp_body, MAX_BODY_BYTES).unwrap_or(resp_body)
                } else {
                    resp_body
                };
                let ct = rh
                    .get("content-type")
                    .cloned()
                    .unwrap_or_else(|| "application/json".to_string());
                let mut out_h = Vec::new();
                for k in ["x-agd-route", "x-agd-model", "x-agd-zero-token-hit", "x-agd-delta-digest"] {
                    if let Some(v) = rh.get(k) {
                        out_h.push((k.to_string(), v.clone()));
                    }
                }
                return write_http_resp(&mut stream, code, &ct, &out_h, &final_body).await;
            }
        }
    }

    // Full turn (Turn 0 or prefix change / 409 fallback): gzip upload + seed encrypted session checkpoint.
    let mut f_hdrs = base_hdrs;
    if !is_stream {
        f_hdrs.push(("Accept-Encoding".to_string(), "gzip".to_string()));
    }
    let (send_body, sent_gz) = if !is_stream && req.body.len() >= 256 {
        let gz = gzip_compress(&req.body);
        if gz.len() < req.body.len() {
            (gz, true)
        } else {
            (req.body.clone(), false)
        }
    } else {
        (req.body.clone(), false)
    };
    if sent_gz {
        f_hdrs.push(("Content-Encoding".to_string(), "gzip".to_string()));
    }
    let wire_len = send_body.len() as u64;
    let (code, rh, resp_body) =
        send_upstream(&state, "POST", &req.path, &f_hdrs, &send_body).await?;
    {
        let mut m = state.metrics.lock().unwrap_or_else(|e| e.into_inner());
        m.requests = m.requests.saturating_add(1);
        m.raw_upload_bytes = m.raw_upload_bytes.saturating_add(raw_len);
        m.wire_upload_bytes = m.wire_upload_bytes.saturating_add(wire_len);
    }

    if (200..300).contains(&code)
        && !state.disable_delta
        && let Some(tkey) = tkey_opt
        && let Some(ref msgs) = full_msgs
    {
        let mut s_hdrs = vec![
            ("Content-Type".to_string(), "application/json".to_string()),
            ("X-Agd-Session-Key".to_string(), state.session_key.as_str().to_string()),
        ];
        if let Some(auth) = build_auth_header(&req, &state) {
            s_hdrs.push(auth);
        }
        if let Ok((200, _, srb)) =
            send_upstream(&state, "POST", "/v1/zdr/session", &s_hdrs, &req.body).await
            && let Ok(sv) = serde_json::from_slice::<Value>(&srb)
            && let Some(digest) = sv.get("session_digest").and_then(Value::as_str)
        {
            save_thread_checkpoint(&state, tkey, digest.to_string(), msgs, cur_tools_hash);
        }
    }

    let final_body = if rh.get("content-encoding").is_some_and(|v| v.contains("gzip")) {
        gzip_decompress(&resp_body, MAX_BODY_BYTES).unwrap_or(resp_body)
    } else {
        resp_body
    };
    let ct = rh
        .get("content-type")
        .cloned()
        .unwrap_or_else(|| "application/json".to_string());
    let mut out_h = Vec::new();
    for k in ["x-agd-route", "x-agd-model", "x-agd-zero-token-hit", "x-agd-virtual-hops"] {
        if let Some(v) = rh.get(k) {
            out_h.push((k.to_string(), v.clone()));
        }
    }
    write_http_resp(&mut stream, code, &ct, &out_h, &final_body).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use agd_gateway::auth::TokenVerifier;
    use agd_gateway::openai_proxy::UpstreamOpenAiConfig;
    use agd_gateway::server::{GatewayConfig, spawn_gateway};

    async fn post_plain(addr: SocketAddr, path: &str, body: &[u8]) -> (u16, Vec<u8>) {
        let mut s = TcpStream::connect(addr).await.unwrap();
        let h = format!(
            "POST {path} HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        s.write_all(h.as_bytes()).await.unwrap();
        s.write_all(body).await.unwrap();
        s.flush().await.unwrap();
        let mut raw = Vec::new();
        s.read_to_end(&mut raw).await.unwrap();
        let split = find_header_end(&raw).unwrap();
        let code = String::from_utf8_lossy(&raw[..split])
            .lines()
            .next()
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|x| x.parse::<u16>().ok())
            .unwrap();
        (code, raw[split + 4..].to_vec())
    }

    #[tokio::test]
    async fn shim_automatically_delta_compresses_unmodified_client_and_verifies_receipt() {
        let data_dir = tempfile::tempdir().unwrap();
        let uds_dir = tempfile::tempdir().unwrap();
        let mut verifier = TokenVerifier::new();
        verifier.add_api_key("shim-test-key", "shim-tenant");

        let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let up_addr = upstream.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut s, _)) = upstream.accept().await {
                if let Ok(Some(_)) = read_http_req(&mut s).await {
                    let ok = r#"{"id":"s1","object":"chat.completion","model":"m","choices":[{"index":0,"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}],"usage":{"prompt_tokens":100,"completion_tokens":2}}"#;
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{ok}",
                        ok.len()
                    );
                    let _ = s.write_all(resp.as_bytes()).await;
                }
            }
        });

        let gw_cfg = GatewayConfig {
            listen_addr: "127.0.0.1:0".parse().unwrap(),
            data_dir: data_dir.path().to_path_buf(),
            uds_dir: uds_dir.path().to_path_buf(),
            upstream_openai: UpstreamOpenAiConfig {
                allow_loopback: true,
                endpoint_url: Some(format!("http://{up_addr}/v1/chat/completions")),
                default_model: "m".to_string(),
                ..UpstreamOpenAiConfig::default()
            },
            ..GatewayConfig::default()
        };
        let gw = spawn_gateway(gw_cfg, verifier).await.unwrap();
        let shim = spawn_shim(ShimArgs {
            listen: "127.0.0.1:0".parse().unwrap(),
            upstream: format!("http://{}", gw.local_addr),
            api_key: Some("shim-test-key".to_string()),
            api_key_env: "AGD_API_KEY".to_string(),
            tenant: Some("shim-tenant".to_string()),
            disable_delta: false,
            enable_gbnf_patch: false,
        })
        .await
        .unwrap();

        let big_ctx = "pub fn archive_fn() { let x = 42; }\n".repeat(120);
        let mut msgs = vec![
            json!({ "role": "system", "content": "You are concise." }),
            json!({ "role": "user", "content": big_ctx }),
        ];
        for turn in 0..3 {
            if turn > 0 {
                msgs.push(json!({ "role": "assistant", "content": "ok" }));
                msgs.push(json!({ "role": "user", "content": format!("Turn {turn}?") }));
            }
            let body = serde_json::to_vec(&json!({ "model": "auto", "messages": msgs })).unwrap();
            let (st, _) = post_plain(shim.local_addr, "/v1/chat/completions", &body).await;
            assert_eq!(st, 200);
        }

        let mut s = TcpStream::connect(shim.local_addr).await.unwrap();
        s.write_all(format!("GET /shim/stats HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n\r\n", shim.local_addr).as_bytes()).await.unwrap();
        let mut raw = Vec::new();
        s.read_to_end(&mut raw).await.unwrap();
        let split = find_header_end(&raw).unwrap();
        let stats: ShimStats = serde_json::from_slice(&raw[split + 4..]).unwrap();
        assert_eq!(stats.requests, 3);
        assert!(stats.delta_hits >= 2, "expected >=2 delta hits, got {}", stats.delta_hits);
        assert!(stats.upload_saved_pct > 50.0, "expected >50% upload savings, got {}", stats.upload_saved_pct);
        assert_eq!(stats.receipt_verified, Some(true));

        shim.shutdown().await;
        gw.shutdown().await;
    }
}
