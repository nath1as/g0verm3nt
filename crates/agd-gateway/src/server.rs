//! Pure `tokio::net::TcpListener` HTTP/1.1 + RFC 6455 WebSocket-to-UDS relay server.

use std::collections::BTreeMap;
use std::io::Cursor;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UnixStream};
use tokio::sync::{RwLock, mpsc, watch};
use tokio::task::JoinHandle;

use crate::auth::{AuthError, TokenVerifier, parse_bearer_token};
use crate::billing::{
    BillingLedger, BillingSummary, DEFAULT_BASELINE_TOKENS_PER_FIX,
    DEFAULT_USD_PER_MILLION_TOKENS, StripeMeterEvent,
};
use crate::egress::validate_egress_url;
use crate::jobs::{JobRecord, RepairJobRequest, execute_repair_job, validate_request};
use crate::lifecycle::{delete_tenant, export_tenant};
use crate::tenant::{TenantDirs, TenantError, TenantQuota, TenantRegistry, validate_tenant_id};
use crate::webhook::{
    PrProposal, WebhookDeduper, format_pr_plan, parse_github_ci_event, verify_github_signature,
};

const MAX_HEADER_BYTES: usize = 64 * 1024;
const MAX_BODY_BYTES: usize = 8 * 1024 * 1024;
const MAX_WS_FRAME_BYTES: usize = 16 * 1024 * 1024;
const MAX_KEEPALIVE_REQS: usize = 64;
const KEEPALIVE_IDLE_SECS: u64 = 15;
const WS_GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";
/// `AUTH.md` §A7: closes WebSocket connections after 24 hours so revoked devices cannot stay connected indefinitely.
pub const MAX_WS_CONNECTION_SECS: u64 = 24 * 60 * 60;

#[derive(Debug, Clone)]
pub struct GatewayConfig {
    pub listen_addr: SocketAddr,
    pub data_dir: PathBuf,
    pub uds_dir: PathBuf,
    pub default_quota: TenantQuota,
    pub conceptd_url: Option<String>,
    pub allow_loopback_conceptd: bool,
    pub max_ws_connection_duration: Duration,
    pub github_webhook_secret: Option<Vec<u8>>,
    pub shared_pool_dir: Option<PathBuf>,
    pub upstream_openai: crate::openai_proxy::UpstreamOpenAiConfig,
    pub upstream_anthropic: crate::protocol_proxies::UpstreamAnthropicConfig,
    pub privacy_policy: crate::openai_proxy::PrivacyPolicy,
    pub rate_limit: crate::api_limits_v4::RateLimitConfig,
}

impl Default for GatewayConfig {
    fn default() -> Self {
        Self {
            listen_addr: "127.0.0.1:8090".parse().unwrap(),
            data_dir: PathBuf::from("./data"),
            uds_dir: PathBuf::from("/run/agd"),
            default_quota: TenantQuota::default(),
            conceptd_url: None,
            allow_loopback_conceptd: false,
            max_ws_connection_duration: Duration::from_secs(MAX_WS_CONNECTION_SECS),
            github_webhook_secret: None,
            shared_pool_dir: None,
            upstream_openai: crate::openai_proxy::UpstreamOpenAiConfig::default(),
            upstream_anthropic: crate::protocol_proxies::UpstreamAnthropicConfig::default(),
            privacy_policy: crate::openai_proxy::PrivacyPolicy::strict_zdr(),
            rate_limit: crate::api_limits_v4::RateLimitConfig::default(),
        }
    }
}

mod decisions;

pub struct GatewayState {
    pub verifier: TokenVerifier,
    pub registry: TenantRegistry,
    pub jobs: RwLock<BTreeMap<String, JobRecord>>,
    pub billing: BillingLedger,
    pub zdr_meter: Arc<crate::openai_proxy::ZdrMeterLedger>,
    pub coalesce_pool: Arc<crate::api_limits_v4::CoalesceAndIdempotencyPool>,
    pub prefix_pool: Arc<crate::api_limits_v6::PrefixCoalescePool>,
    pub session_tools: Arc<crate::api_limits_v7::SessionToolState>,
    decisions: decisions::Cache,
    pub router_calibrator: Arc<crate::api_limits_v6::OnlineRouterCalibrator>,
    pub shadow_tracker: Arc<crate::api_limits_v8::ShadowEquivalenceTracker>,
    pub endpoint_perf: Arc<crate::api_limits_v11::EndpointPerfTracker>,
    pub delta_store: Arc<crate::api_limits_v8::EncryptedDeltaStore>,
    pub zk_cache: Arc<crate::api_limits_v11::EncryptedResponseCache>,
    pub provider_health: Arc<crate::api_limits_v4::ProviderHealthTracker>,
    pub rate_limiter: Arc<crate::api_limits_v4::TenantRateLimiter>,
    pub receipt_keypair_pkcs8: zeroize::Zeroizing<Vec<u8>>,
    pub webhook_deduper: WebhookDeduper,
    pub github_webhook_secret: Option<Vec<u8>>,
    pub shared_pool: Option<Arc<agd_aex::SharedPool>>,
    pub upstream_openai: crate::openai_proxy::UpstreamOpenAiConfig,
    pub upstream_anthropic: crate::protocol_proxies::UpstreamAnthropicConfig,
    pub privacy_policy: crate::openai_proxy::PrivacyPolicy,
    pub uds_dir: PathBuf,
    pub conceptd_url: Option<String>,
    pub allow_loopback_conceptd: bool,
    pub max_ws_connection_duration: Duration,
    job_seq: AtomicU64,
}

impl GatewayState {
    pub fn new(config: &GatewayConfig, verifier: TokenVerifier) -> Self {
        let shared_pool = config
            .shared_pool_dir
            .as_deref()
            .and_then(|dir| agd_aex::SharedPool::open_local(dir).ok())
            .map(Arc::new);
        let (receipt_pkcs8, _) = crate::auth::generate_ed25519_keypair_pkcs8()
            .expect("failed to generate Ed25519 receipt keypair");
        Self {
            verifier,
            registry: TenantRegistry::new(&config.data_dir, config.default_quota),
            jobs: RwLock::new(BTreeMap::new()),
            billing: BillingLedger::new(),
            zdr_meter: Arc::new(crate::openai_proxy::ZdrMeterLedger::new()),
            coalesce_pool: Arc::new(crate::api_limits_v4::CoalesceAndIdempotencyPool::new()),
            prefix_pool: Arc::new(crate::api_limits_v6::PrefixCoalescePool::new()),
            session_tools: Arc::new(crate::api_limits_v7::SessionToolState::new()),
            decisions: decisions::Cache::default(),
            router_calibrator: Arc::new(crate::api_limits_v6::OnlineRouterCalibrator::new()),
            shadow_tracker: Arc::new(crate::api_limits_v8::ShadowEquivalenceTracker::new()),
            endpoint_perf: Arc::new(crate::api_limits_v11::EndpointPerfTracker::new()),
            delta_store: Arc::new(crate::api_limits_v8::EncryptedDeltaStore::new()),
            zk_cache: Arc::new(crate::api_limits_v11::EncryptedResponseCache::new()),
            provider_health: Arc::new(crate::api_limits_v4::ProviderHealthTracker::new()),
            rate_limiter: Arc::new(crate::api_limits_v4::TenantRateLimiter::new(
                config.rate_limit,
            )),
            receipt_keypair_pkcs8: zeroize::Zeroizing::new(receipt_pkcs8),
            webhook_deduper: WebhookDeduper::new(),
            github_webhook_secret: config.github_webhook_secret.clone(),
            shared_pool,
            upstream_openai: config.upstream_openai.clone(),
            upstream_anthropic: config.upstream_anthropic.clone(),
            privacy_policy: config.privacy_policy,
            uds_dir: config.uds_dir.clone(),
            conceptd_url: config.conceptd_url.clone(),
            allow_loopback_conceptd: config.allow_loopback_conceptd,
            max_ws_connection_duration: config.max_ws_connection_duration,
            job_seq: AtomicU64::new(1),
        }
    }

    fn next_job_id(&self) -> String {
        let seq = self.job_seq.fetch_add(1, Ordering::Relaxed);
        let ts = now_unix_secs();
        format!("job-{ts}-{seq}")
    }
}

pub struct GatewayHandle {
    pub local_addr: SocketAddr,
    pub state: Arc<GatewayState>,
    shutdown_tx: watch::Sender<bool>,
    task: JoinHandle<()>,
}

impl GatewayHandle {
    pub async fn shutdown(self) {
        let _ = self.shutdown_tx.send(true);
        let _ = self.task.await;
    }
}

pub async fn spawn_gateway(
    config: GatewayConfig,
    verifier: TokenVerifier,
) -> std::io::Result<GatewayHandle> {
    let listener = TcpListener::bind(config.listen_addr).await?;
    let local_addr = listener.local_addr()?;
    let state = Arc::new(GatewayState::new(&config, verifier));
    let (shutdown_tx, mut shutdown_rx) = watch::channel(false);

    let accept_state = Arc::clone(&state);
    let task = tokio::spawn(async move {
        loop {
            tokio::select! {
                res = listener.accept() => {
                    match res {
                        Ok((stream, _peer)) => {
                            let conn_state = Arc::clone(&accept_state);
                            tokio::spawn(async move {
                                let _ = handle_connection(stream, conn_state).await;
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

    Ok(GatewayHandle {
        local_addr,
        state,
        shutdown_tx,
        task,
    })
}

pub async fn run_gateway(config: GatewayConfig, verifier: TokenVerifier) -> std::io::Result<()> {
    let handle = spawn_gateway(config, verifier).await?;
    tracing::info!(addr = %handle.local_addr, "agd-gateway listening");
    tokio::signal::ctrl_c().await?;
    handle.shutdown().await;
    Ok(())
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[derive(Debug)]
struct HttpRequest {
    method: String,
    path: String,
    version: String,
    headers: BTreeMap<String, String>,
    body: Vec<u8>,
    extra: Vec<u8>,
}

fn wants_keep_alive(req: &HttpRequest) -> bool {
    if !req.version.eq_ignore_ascii_case("HTTP/1.1") {
        return false;
    }
    !req.headers
        .get("connection")
        .is_some_and(|v| v.to_ascii_lowercase().contains("close"))
}

#[cfg(test)]
async fn read_http_request(stream: &mut TcpStream) -> Result<Option<HttpRequest>, (u16, String)> {
    let mut carry = Vec::new();
    read_http_request_with_prefix(stream, &mut carry, Duration::from_secs(10), false).await
}

async fn read_http_request_with_prefix(
    stream: &mut TcpStream,
    carry: &mut Vec<u8>,
    header_timeout: Duration,
    idle_close_on_timeout: bool,
) -> Result<Option<HttpRequest>, (u16, String)> {
    let mut buf = std::mem::take(carry);
    if buf.capacity() < 2048 {
        buf.reserve(2048 - buf.capacity());
    }
    let mut chunk = [0u8; 2048];
    let header_end;

    loop {
        if let Some(pos) = find_header_end(&buf) {
            header_end = pos;
            break;
        }
        if buf.len() >= MAX_HEADER_BYTES {
            return Err((431, "request headers too large".to_string()));
        }
        let n = match tokio::time::timeout(header_timeout, stream.read(&mut chunk)).await {
            Ok(Ok(n)) => n,
            Ok(Err(e)) => return Err((400, format!("read error: {e}"))),
            Err(_) => {
                if idle_close_on_timeout && buf.is_empty() {
                    return Ok(None);
                }
                return Err((408, "request header timeout".to_string()));
            }
        };
        if n == 0 {
            if buf.is_empty() {
                return Ok(None);
            }
            return Err((400, "incomplete HTTP request".to_string()));
        }
        buf.extend_from_slice(&chunk[..n]);
    }

    let header_bytes = &buf[..header_end];
    let leftover = buf[header_end + 4..].to_vec();
    let header_str = std::str::from_utf8(header_bytes)
        .map_err(|_| (400, "invalid UTF-8 in request headers".to_string()))?;

    let mut lines = header_str.split("\r\n");
    let request_line = lines
        .next()
        .ok_or_else(|| (400, "missing request line".to_string()))?;
    let mut req_parts = request_line.split_whitespace();
    let method = req_parts
        .next()
        .ok_or_else(|| (400, "missing HTTP method".to_string()))?
        .to_ascii_uppercase();
    let raw_target = req_parts
        .next()
        .ok_or_else(|| (400, "missing request target".to_string()))?;
    let version = req_parts
        .next()
        .ok_or_else(|| (400, "missing HTTP version".to_string()))?
        .to_ascii_uppercase();

    let path = raw_target
        .split_once('?')
        .map(|(p, _)| p)
        .unwrap_or(raw_target)
        .to_string();

    let mut headers = BTreeMap::new();
    for line in lines {
        if line.is_empty() {
            continue;
        }
        let Some((name, val)) = line.split_once(':') else {
            return Err((400, "malformed HTTP header".to_string()));
        };
        headers.insert(name.trim().to_ascii_lowercase(), val.trim().to_string());
    }

    let is_chunked = headers
        .get("transfer-encoding")
        .is_some_and(|v| v.to_ascii_lowercase().contains("chunked"));

    let mut body = Vec::new();
    let mut extra = Vec::new();
    if is_chunked {
        let mut raw = leftover;
        let mut chunk_buf = [0u8; 8192];
        loop {
            if let Some((decoded, rest)) = try_decode_chunked_request(&raw)? {
                body = decoded;
                extra = rest;
                break;
            }
            if raw.len() > MAX_BODY_BYTES.saturating_add(65_536) {
                return Err((413, "chunked request body too large".to_string()));
            }
            let n = tokio::time::timeout(Duration::from_secs(15), stream.read(&mut chunk_buf))
                .await
                .map_err(|_| (408, "request body timeout".to_string()))?
                .map_err(|e| (400, format!("failed reading chunked request body: {e}")))?;
            if n == 0 {
                return Err((400, "truncated chunked request body".to_string()));
            }
            raw.extend_from_slice(&chunk_buf[..n]);
        }
    } else {
        let content_len = match headers.get("content-length") {
            Some(v) => v
                .parse::<usize>()
                .map_err(|_| (400, "invalid Content-Length".to_string()))?,
            None => 0,
        };
        if content_len > MAX_BODY_BYTES {
            return Err((413, "request body too large".to_string()));
        }

        if content_len == 0 {
            extra = leftover;
        } else if leftover.len() >= content_len {
            body.extend_from_slice(&leftover[..content_len]);
            extra.extend_from_slice(&leftover[content_len..]);
        } else {
            body.extend_from_slice(&leftover);
            let remaining = content_len - body.len();
            let mut rest = vec![0u8; remaining];
            tokio::time::timeout(Duration::from_secs(15), stream.read_exact(&mut rest))
                .await
                .map_err(|_| (408, "request body timeout".to_string()))?
                .map_err(|e| (400, format!("failed reading request body: {e}")))?;
            body.extend_from_slice(&rest);
        }
    }

    if headers
        .get("content-encoding")
        .is_some_and(|v| v.to_ascii_lowercase().contains("gzip"))
        && !body.is_empty()
    {
        body = crate::api_limits_v4::gzip_decompress(&body, MAX_BODY_BYTES)
            .map_err(|e| (400, format!("invalid gzip request body: {e}")))?;
    }

    Ok(Some(HttpRequest {
        method,
        path,
        version,
        headers,
        body,
        extra,
    }))
}

type ChunkedDecodeResult = Result<Option<(Vec<u8>, Vec<u8>)>, (u16, String)>;

fn try_decode_chunked_request(raw: &[u8]) -> ChunkedDecodeResult {
    let mut out = Vec::new();
    let mut i = 0usize;
    loop {
        let Some(rel_crlf) = raw[i..].windows(2).position(|w| w == b"\r\n") else {
            return Ok(None);
        };
        let size_line = std::str::from_utf8(&raw[i..i + rel_crlf])
            .map_err(|_| (400, "invalid chunk size encoding".to_string()))?;
        let size_hex = size_line.split(';').next().unwrap_or("").trim();
        let size = usize::from_str_radix(size_hex, 16)
            .map_err(|_| (400, "invalid hex chunk size".to_string()))?;
        i += rel_crlf + 2;
        if size == 0 {
            if raw[i..].len() < 2 {
                return Ok(None);
            }
            if &raw[i..i + 2] == b"\r\n" {
                return Ok(Some((out, raw[i + 2..].to_vec())));
            }
            let Some(end_trailers) = raw[i..].windows(4).position(|w| w == b"\r\n\r\n") else {
                return Ok(None);
            };
            return Ok(Some((out, raw[i + end_trailers + 4..].to_vec())));
        }
        if out.len().saturating_add(size) > MAX_BODY_BYTES {
            return Err((413, "chunked request body too large".to_string()));
        }
        if raw[i..].len() < size + 2 {
            return Ok(None);
        }
        out.extend_from_slice(&raw[i..i + size]);
        if &raw[i + size..i + size + 2] != b"\r\n" {
            return Err((400, "malformed chunk terminator".to_string()));
        }
        i += size + 2;
    }
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

fn status_reason(code: u16) -> &'static str {
    match code {
        200 => "OK",
        202 => "Accepted",
        204 => "No Content",
        400 => "Bad Request",
        401 => "Unauthorized",
        402 => "Payment Required",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        408 => "Request Timeout",
        409 => "Conflict",
        413 => "Payload Too Large",
        429 => "Too Many Requests",
        431 => "Request Header Fields Too Large",
        500 => "Internal Server Error",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        _ => "Error",
    }
}

fn accepts_gzip(headers: &BTreeMap<String, String>) -> bool {
    headers
        .get("accept-encoding")
        .is_some_and(|v| v.to_ascii_lowercase().contains("gzip"))
}

const CORS_ALLOW_HEADERS: &str = "X-Agd-Concepts, X-Agd-Concept-Batch, X-Agd-Concept-Order, Authorization, Content-Type, Content-Encoding, X-Api-Key, Anthropic-Version, Anthropic-Beta, X-Agd-Routing, X-Agd-Concise, X-Agd-Compact-Out, X-Agd-Stabilize-Prefix, X-Agd-Epistemic-Guard, X-Agd-Auto-Propagate, X-Agd-Max-Context-Tokens, X-Agd-Avoid-Long-Context-Cliff, X-Agd-Dedup-Calls, X-Agd-Tight-Output, X-Agd-Idempotency-Key, X-Agd-Max-Usd, X-Agd-Adaptive-Triage, X-Agd-Auto-Verify, X-Agd-Plan-Batch, X-Agd-Hedge-Ms, X-Agd-Coherence-Gate, X-Agd-Prune-Tools, X-Agd-Prefix-Coalesce, X-Agd-Clarify-Ambiguous, X-Agd-Virtual-Tools, X-Agd-Enforce-Compact-Schema, X-Agd-Shadow-Sample, X-Agd-Delta-Base, X-Agd-Session-Key, X-Agd-Gbnf-Patch, X-Agd-No-Think-Fast, X-Agd-Focus-Slice, X-Agd-Zero-Token-Queries, X-Agd-Diag-Automaton, X-Agd-Ssa-Plan, X-Agd-Micro-Schema, X-Agd-Zk-Cache, X-Agd-Auto-Scout, X-Agd-Post-Green";
const CORS_EXPOSE_HEADERS: &str = "X-Agd-Concepts-Calls, X-Agd-Concepts-Reordered, X-Agd-Concepts-Sent, X-Agd-Concepts-Reused, X-Agd-Zdr, X-Agd-Training, X-Agd-Route, X-Agd-Model, X-Agd-Tokens-Saved, X-Agd-Cost-Saved-Usd, X-Agd-Zero-Token-Hit, X-Agd-Cache-Hit-Pct, X-Agd-Budget-Mode, X-Agd-Virtual-Hops, X-Agd-Delta-Digest, X-Agd-Zk-Cache-Hit, Retry-After";

async fn write_raw_response_maybe_gzip(
    stream: &mut TcpStream,
    code: u16,
    content_type: &str,
    extra_headers: &[(&str, &str)],
    body: &[u8],
    client_accepts_gzip: bool,
) -> std::io::Result<()> {
    write_raw_response_maybe_gzip_ka(
        stream,
        code,
        content_type,
        extra_headers,
        body,
        client_accepts_gzip,
        false,
    )
    .await
}

async fn write_raw_response_maybe_gzip_ka(
    stream: &mut TcpStream,
    code: u16,
    content_type: &str,
    extra_headers: &[(&str, &str)],
    body: &[u8],
    client_accepts_gzip: bool,
    keep_alive: bool,
) -> std::io::Result<()> {
    if client_accepts_gzip && body.len() >= 512 {
        let gz = crate::api_limits_v4::gzip_compress(body);
        if gz.len() < body.len() {
            let mut hdrs = Vec::with_capacity(extra_headers.len() + 2);
            hdrs.extend_from_slice(extra_headers);
            hdrs.push(("Content-Encoding", "gzip"));
            hdrs.push(("Vary", "Accept-Encoding"));
            return write_raw_response_with_headers_ka(
                stream,
                code,
                content_type,
                &hdrs,
                &gz,
                keep_alive,
            )
            .await;
        }
    }
    write_raw_response_with_headers_ka(stream, code, content_type, extra_headers, body, keep_alive)
        .await
}

async fn write_json_response_maybe_gzip<T: Serialize>(
    stream: &mut TcpStream,
    code: u16,
    extra_headers: &[(&str, &str)],
    payload: &T,
    client_accepts_gzip: bool,
) -> std::io::Result<()> {
    let body = serde_json::to_vec(payload).unwrap_or_else(|_| b"{}".to_vec());
    write_raw_response_maybe_gzip(
        stream,
        code,
        "application/json",
        extra_headers,
        &body,
        client_accepts_gzip,
    )
    .await
}

/// Enforce optional `X-Agd-Max-Usd` spend cap (`Normal`, `Conserve` >= 85%, `Exceeded` >= 100% -> `402`)
/// and per-tenant sliding-window RPM/TPM (`429`).
/// Returns `Ok(Some(budget_conserve))` if allowed, `Ok(None)` if an error response was already written.
async fn enforce_spend_and_rate_limits(
    stream: &mut TcpStream,
    state: &GatewayState,
    tenant_id: &str,
    headers: &BTreeMap<String, String>,
    body_len: usize,
) -> std::io::Result<Option<bool>> {
    let mut budget_conserve = false;
    if let Some(raw_cap) = headers.get("x-agd-max-usd")
        && let Ok(max_usd) = raw_cap.trim().parse::<f64>()
    {
        let summary = state.zdr_meter.summarize(tenant_id);
        match crate::api_limits_v5::evaluate_budget_action(&summary, max_usd) {
            crate::api_limits_v5::BudgetAction::Normal => {}
            crate::api_limits_v5::BudgetAction::Conserve => {
                budget_conserve = true;
            }
            crate::api_limits_v5::BudgetAction::Exceeded { spent, cap } => {
                write_error(
                    stream,
                    402,
                    format!("spend cap exceeded: estimated ${spent:.6} >= limit ${cap:.6}"),
                )
                .await?;
                return Ok(None);
            }
        }
    }
    let est_tokens = (body_len as u64 / 4).max(1);
    if let Err(rej) =
        state
            .rate_limiter
            .check_and_record_request(tenant_id, est_tokens, now_unix_secs())
    {
        let retry_s = rej.retry_after_secs.to_string();
        let body = serde_json::to_vec(&serde_json::json!({ "error": rej.reason }))
            .unwrap_or_else(|_| b"{}".to_vec());
        write_raw_response_with_headers(
            stream,
            429,
            "application/json",
            &[("Retry-After", retry_s.as_str())],
            &body,
        )
        .await?;
        return Ok(None);
    }
    Ok(Some(budget_conserve))
}

async fn write_raw_response_with_headers_ka(
    stream: &mut TcpStream,
    code: u16,
    content_type: &str,
    extra_headers: &[(&str, &str)],
    body: &[u8],
    keep_alive: bool,
) -> std::io::Result<()> {
    let reason = status_reason(code);
    let conn_hdr = if keep_alive {
        "Connection: keep-alive\r\nKeep-Alive: timeout=15, max=64\r\n"
    } else {
        "Connection: close\r\n"
    };
    let mut head = format!(
        "HTTP/1.1 {code} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\n{conn_hdr}",
        body.len()
    );
    for (k, v) in extra_headers {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes()).await?;
    stream.write_all(body).await?;
    stream.flush().await
}

async fn write_raw_response_with_headers(
    stream: &mut TcpStream,
    code: u16,
    content_type: &str,
    extra_headers: &[(&str, &str)],
    body: &[u8],
) -> std::io::Result<()> {
    write_raw_response_with_headers_ka(stream, code, content_type, extra_headers, body, false).await
}

fn header_bool(headers: &BTreeMap<String, String>, key: &str) -> bool {
    headers
        .get(key)
        .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "true" | "1" | "yes"))
}

fn parse_proxy_meta(
    headers: &BTreeMap<String, String>,
    tenant_id: &str,
    budget_conserve: bool,
    state: &GatewayState,
) -> crate::openai_proxy::ProxyRequestMeta {
    let auto_routing = budget_conserve
        || headers
            .get("x-agd-routing")
            .is_some_and(|v| v.trim().eq_ignore_ascii_case("auto"));
    let concise = budget_conserve || header_bool(headers, "x-agd-concise");
    let compact_out = budget_conserve || header_bool(headers, "x-agd-compact-out");
    let stabilize_prefix = header_bool(headers, "x-agd-stabilize-prefix");
    let epistemic_guard = header_bool(headers, "x-agd-epistemic-guard");
    let auto_propagate = header_bool(headers, "x-agd-auto-propagate");
    let max_context_tokens = headers
        .get("x-agd-max-context-tokens")
        .and_then(|v| v.trim().parse::<usize>().ok());
    let avoid_long_context_cliff = header_bool(headers, "x-agd-avoid-long-context-cliff");
    let dedup_calls = header_bool(headers, "x-agd-dedup-calls");
    let tight_output = budget_conserve || header_bool(headers, "x-agd-tight-output");
    let adaptive_triage = header_bool(headers, "x-agd-adaptive-triage");
    let auto_verify = header_bool(headers, "x-agd-auto-verify");
    let plan_batch = header_bool(headers, "x-agd-plan-batch");
    let hedge_ms = headers
        .get("x-agd-hedge-ms")
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|&ms| ms >= 50);
    let coherence_gate = header_bool(headers, "x-agd-coherence-gate");
    let prune_tools = header_bool(headers, "x-agd-prune-tools");
    let clarify_ambiguous = header_bool(headers, "x-agd-clarify-ambiguous");
    let prefix_coalesce_ms = headers.get("x-agd-prefix-coalesce").and_then(|v| {
        let t = v.trim();
        if matches!(t.to_ascii_lowercase().as_str(), "true" | "1" | "yes") {
            Some(1500u64)
        } else {
            t.parse::<u64>().ok().map(|ms| ms.clamp(50, 4000))
        }
    });
    let virtual_tools = header_bool(headers, "x-agd-virtual-tools");
    let enforce_compact_schema = header_bool(headers, "x-agd-enforce-compact-schema");
    let shadow_sample_rate = headers
        .get("x-agd-shadow-sample")
        .and_then(|v| v.trim().parse::<f64>().ok())
        .filter(|r| r.is_finite())
        .map(|r| r.clamp(0.0, 1.0))
        .unwrap_or(0.0);
    let gbnf_patch = header_bool(headers, "x-agd-gbnf-patch");
    let no_think_fast = header_bool(headers, "x-agd-no-think-fast");
    let focus_slice = header_bool(headers, "x-agd-focus-slice");
    let zero_token_queries = header_bool(headers, "x-agd-zero-token-queries");
    let diag_automaton = header_bool(headers, "x-agd-diag-automaton");
    let ssa_plan = header_bool(headers, "x-agd-ssa-plan");
    let micro_schema = header_bool(headers, "x-agd-micro-schema");
    let auto_scout = header_bool(headers, "x-agd-auto-scout");
    let post_green = header_bool(headers, "x-agd-post-green");
    crate::openai_proxy::ProxyRequestMeta {
        tenant_id: tenant_id.to_string(),
        auto_routing,
        concise,
        compact_out,
        stabilize_prefix,
        epistemic_guard,
        auto_propagate,
        max_context_tokens,
        avoid_long_context_cliff,
        dedup_calls,
        tight_output,
        adaptive_triage,
        auto_verify,
        plan_batch,
        hedge_ms,
        budget_conserve,
        coherence_gate,
        prune_tools,
        clarify_ambiguous,
        prefix_coalesce_ms,
        virtual_tools,
        enforce_compact_schema,
        shadow_sample_rate,
        gbnf_patch,
        no_think_fast,
        focus_slice,
        zero_token_queries,
        diag_automaton,
        ssa_plan,
        micro_schema,
        auto_scout,
        post_green,
        prefix_pool: Some(Arc::clone(&state.prefix_pool)),
        session_tools: Some(Arc::clone(&state.session_tools)),
        router_calibrator: Some(Arc::clone(&state.router_calibrator)),
        shadow_tracker: Some(Arc::clone(&state.shadow_tracker)),
        endpoint_perf: Some(Arc::clone(&state.endpoint_perf)),
        provider_health: Some(Arc::clone(&state.provider_health)),
        usage_ledger: Some(Arc::clone(&state.zdr_meter)),
        shared_pool: state.shared_pool.clone(),
    }
}

#[allow(clippy::too_many_arguments)]
async fn serve_proxy_endpoint(
    stream: &mut TcpStream,
    state: &GatewayState,
    req: &HttpRequest,
    tenant_id: &str,
    client_accepts_gzip: bool,
    keep_alive: bool,
) -> std::io::Result<bool> {
    // v8 #4: Expand zero-knowledge encrypted delta wire payload BEFORE stream/singleflight checks.
    let mut delta_next_digest: Option<String> = None;
    let expanded_body: Option<zeroize::Zeroizing<Vec<u8>>> = if let Some(base_digest) = req
        .headers
        .get("x-agd-delta-base")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
    {
        let Some(session_key) = req
            .headers
            .get("x-agd-session-key")
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
        else {
            write_error(stream, 400, "missing X-Agd-Session-Key header").await?;
            return Ok(false);
        };
        let delta_val: serde_json::Value = match serde_json::from_slice(&req.body) {
            Ok(v) => v,
            Err(e) => {
                write_error(stream, 400, format!("invalid delta JSON: {e}")).await?;
                return Ok(false);
            }
        };
        match state.delta_store.expand_and_advance(
            tenant_id,
            session_key,
            base_digest,
            &delta_val,
            now_unix_secs(),
        ) {
            Ok((merged, next_digest)) => {
                let bytes = match serde_json::to_vec(&merged) {
                    Ok(b) => zeroize::Zeroizing::new(b),
                    Err(e) => {
                        write_error(stream, 500, format!("delta serialize error: {e}")).await?;
                        return Ok(false);
                    }
                };
                delta_next_digest = Some(next_digest);
                Some(bytes)
            }
            Err(crate::api_limits_v8::DeltaError::InvalidSessionKey) => {
                write_error(stream, 400, "invalid X-Agd-Session-Key").await?;
                return Ok(false);
            }
            Err(crate::api_limits_v8::DeltaError::InvalidPayload(msg)) => {
                write_error(stream, 400, msg).await?;
                return Ok(false);
            }
            Err(crate::api_limits_v8::DeltaError::AuthFailed) => {
                write_error(stream, 403, "invalid session key or delta authentication failed")
                    .await?;
                return Ok(false);
            }
            Err(crate::api_limits_v8::DeltaError::BaseNotFoundOrExpired) => {
                write_error(stream, 409, "delta_base_expired: resend full context").await?;
                return Ok(false);
            }
        }
    } else {
        None
    };
    let effective_body: &[u8] = expanded_body
        .as_deref()
        .map(Vec::as_slice)
        .unwrap_or(&req.body);

    let Some(budget_conserve) =
        enforce_spend_and_rate_limits(stream, state, tenant_id, &req.headers, effective_body.len())
            .await?
    else {
        return Ok(false);
    };
    if req.path == "/v1/chat/completions"
        && req.headers.contains_key("x-agd-concepts")
        && let Some(result) = decisions::chat(state, tenant_id, req).await
    {
        return match result {
            Ok((headers, body)) => {
                let headers: Vec<_> = headers.iter().map(|(k, v)| (*k, v.as_str())).collect();
                write_raw_response_maybe_gzip_ka(
                    stream, 200, "application/json", &headers, &body, client_accepts_gzip, keep_alive,
                )
                .await?;
                Ok(keep_alive)
            }
            Err((code, message)) => {
                write_error(stream, code, message).await?;
                Ok(false)
            }
        };
    }
    let idemp_key = req
        .headers
        .get("x-agd-idempotency-key")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let effective_parsed_json = serde_json::from_slice::<serde_json::Value>(effective_body).ok();
    let is_stream = effective_parsed_json
        .as_ref()
        .and_then(|v| v.get("stream").and_then(serde_json::Value::as_bool))
        .unwrap_or(false);
    // v11 #4: Zero-knowledge client-keyed volatile RAM response cache lookup.
    let zk_cache_ctx = if !is_stream
        && header_bool(&req.headers, "x-agd-zk-cache")
        && let Some(sk) = req
            .headers
            .get("x-agd-session-key")
            .map(|s| s.trim().to_string())
            .filter(|s| s.len() >= 16)
        && let Some(ref pv) = effective_parsed_json
        && let Some(tag) = crate::api_limits_v11::EncryptedResponseCache::compute_cache_tag(
            tenant_id, &sk, &req.path, pv,
        ) {
        Some((sk, tag))
    } else {
        None
    };
    if let Some((ref sk, tag)) = zk_cache_ctx
        && let Some(hit) = state.zk_cache.get(tenant_id, sk, tag, now_unix_secs())
    {
        state.zdr_meter.record(
            tenant_id,
            true,
            false,
            0,
            0,
            0,
            hit.est_tokens_saved,
        );
        let saved_str = hit.est_tokens_saved.to_string();
        let cost_saved_str = format!(
            "{:.6}",
            crate::api_limits_v3::estimate_request_saved_usd(hit.est_tokens_saved, 0, true)
        );
        let mut hdrs = vec![
            ("X-Agd-Zdr", state.privacy_policy.zdr_header_value()),
            ("X-Agd-Training", state.privacy_policy.training_header_value()),
            ("X-Agd-Route", hit.route.as_str()),
            ("X-Agd-Model", hit.selected_model.as_str()),
            ("X-Agd-Tokens-Saved", saved_str.as_str()),
            ("X-Agd-Cost-Saved-Usd", cost_saved_str.as_str()),
            ("X-Agd-Zero-Token-Hit", "true"),
            ("X-Agd-Zk-Cache-Hit", "true"),
            ("X-Agd-Cache-Hit-Pct", "100"),
        ];
        if budget_conserve {
            hdrs.push(("X-Agd-Budget-Mode", "conserve"));
        }
        write_raw_response_maybe_gzip_ka(
            stream,
            200,
            &hit.content_type,
            &hdrs,
            &hit.body,
            client_accepts_gzip,
            keep_alive,
        )
        .await?;
        return Ok(keep_alive);
    }
    if !is_stream
        && let Some(ref ik) = idemp_key
        && let Some(cached) =
            state
                .coalesce_pool
                .get_idempotent(tenant_id, ik, now_unix_secs())
    {
        let saved_str = cached.tokens_saved.to_string();
        let zero_str = if cached.zero_token_hit { "true" } else { "false" };
        let cost_saved_str = format!(
            "{:.6}",
            crate::api_limits_v3::estimate_request_saved_usd(
                cached.tokens_saved,
                cached.cached_prompt_tokens,
                cached.zero_token_hit,
            )
        );
        let mut hdrs = vec![
            ("X-Agd-Zdr", state.privacy_policy.zdr_header_value()),
            ("X-Agd-Training", state.privacy_policy.training_header_value()),
            ("X-Agd-Route", cached.route.as_str()),
            ("X-Agd-Model", cached.selected_model.as_str()),
            ("X-Agd-Tokens-Saved", saved_str.as_str()),
            ("X-Agd-Cost-Saved-Usd", cost_saved_str.as_str()),
            ("X-Agd-Zero-Token-Hit", zero_str),
        ];
        if budget_conserve {
            hdrs.push(("X-Agd-Budget-Mode", "conserve"));
        }
        write_raw_response_maybe_gzip_ka(
            stream,
            cached.status,
            &cached.content_type,
            &hdrs,
            &cached.body,
            client_accepts_gzip,
            keep_alive,
        )
        .await?;
        return Ok(keep_alive);
    }
    let sf_guard = if !is_stream {
        let sf_hash = crate::api_limits_v4::CoalesceAndIdempotencyPool::hash_request_key(
            &req.path,
            effective_body,
        );
        match state.coalesce_pool.begin_singleflight(tenant_id, sf_hash) {
            crate::api_limits_v4::SingleflightRole::Leader(g) => Some(g),
            crate::api_limits_v4::SingleflightRole::Follower(mut rx) => {
                let cached_opt = if rx.changed().await.is_ok() {
                    rx.borrow().clone()
                } else {
                    None
                };
                if let Some(cached) = cached_opt {
                    let saved_str = cached.tokens_saved.to_string();
                    let zero_str = if cached.zero_token_hit { "true" } else { "false" };
                    let cost_saved_str = format!(
                        "{:.6}",
                        crate::api_limits_v3::estimate_request_saved_usd(
                            cached.tokens_saved,
                            cached.cached_prompt_tokens,
                            cached.zero_token_hit,
                        )
                    );
                    let mut hdrs = vec![
                        ("X-Agd-Zdr", state.privacy_policy.zdr_header_value()),
                        ("X-Agd-Training", state.privacy_policy.training_header_value()),
                        ("X-Agd-Route", cached.route.as_str()),
                        ("X-Agd-Model", cached.selected_model.as_str()),
                        ("X-Agd-Tokens-Saved", saved_str.as_str()),
                        ("X-Agd-Cost-Saved-Usd", cost_saved_str.as_str()),
                        ("X-Agd-Zero-Token-Hit", zero_str),
                    ];
                    if budget_conserve {
                        hdrs.push(("X-Agd-Budget-Mode", "conserve"));
                    }
                    write_raw_response_maybe_gzip_ka(
                        stream,
                        cached.status,
                        &cached.content_type,
                        &hdrs,
                        &cached.body,
                        client_accepts_gzip,
                        keep_alive,
                    )
                    .await?;
                    return Ok(keep_alive);
                }
                None
            }
        }
    } else {
        None
    };

    let meta = parse_proxy_meta(&req.headers, tenant_id, budget_conserve, state);
    let proxy_res = match req.path.as_str() {
        "/v1/chat/completions" => {
            crate::openai_proxy::handle_chat_completion(
                effective_body,
                &state.upstream_openai,
                state.privacy_policy,
                meta,
            )
            .await
        }
        "/v1/messages" => {
            crate::protocol_proxies::handle_anthropic_messages(
                effective_body,
                &state.upstream_anthropic,
                state.privacy_policy,
                meta,
            )
            .await
        }
        _ => {
            crate::protocol_proxies::handle_openai_responses(
                effective_body,
                &state.upstream_openai,
                state.privacy_policy,
                meta,
            )
            .await
        }
    };

    match proxy_res {
        Ok(resp) => {
            state.zdr_meter.record(
                tenant_id,
                resp.zero_token_hit,
                resp.truncation_escalated,
                resp.prompt_tokens,
                resp.cached_prompt_tokens,
                resp.completion_tokens,
                resp.tokens_saved,
            );
            state.rate_limiter.record_actual_tokens(
                tenant_id,
                resp.prompt_tokens.saturating_add(resp.completion_tokens),
                now_unix_secs(),
            );
            let saved_str = resp.tokens_saved.to_string();
            let zero_str = if resp.zero_token_hit { "true" } else { "false" };
            let cost_saved_str = format!(
                "{:.6}",
                crate::api_limits_v3::estimate_request_saved_usd(
                    resp.tokens_saved,
                    resp.cached_prompt_tokens,
                    resp.zero_token_hit,
                )
            );
            let cache_pct_str = if resp.prompt_tokens > 0 {
                format!(
                    "{:.0}",
                    (resp.cached_prompt_tokens.min(resp.prompt_tokens) as f64
                        / resp.prompt_tokens as f64)
                        * 100.0
                )
            } else {
                String::new()
            };
            let vhops_str = resp.virtual_tool_hops.to_string();
            let mut hdrs = vec![
                ("X-Agd-Zdr", state.privacy_policy.zdr_header_value()),
                ("X-Agd-Training", state.privacy_policy.training_header_value()),
                ("X-Agd-Route", resp.route.as_str()),
                ("X-Agd-Model", resp.selected_model.as_str()),
                ("X-Agd-Tokens-Saved", saved_str.as_str()),
                ("X-Agd-Cost-Saved-Usd", cost_saved_str.as_str()),
                ("X-Agd-Zero-Token-Hit", zero_str),
            ];
            if !cache_pct_str.is_empty() {
                hdrs.push(("X-Agd-Cache-Hit-Pct", cache_pct_str.as_str()));
            }
            if budget_conserve {
                hdrs.push(("X-Agd-Budget-Mode", "conserve"));
            }
            if resp.virtual_tool_hops > 0 {
                hdrs.push(("X-Agd-Virtual-Hops", vhops_str.as_str()));
            }
            if let Some(ref nd) = delta_next_digest {
                hdrs.push(("X-Agd-Delta-Digest", nd.as_str()));
            }
            match resp.body {
                crate::openai_proxy::ProxyBody::Buffered(bytes) => {
                    if (200..300).contains(&resp.status) {
                        let cached = Arc::new(crate::api_limits_v4::CachedProxyOutcome {
                            status: resp.status,
                            content_type: resp.content_type.clone(),
                            body: bytes.clone(),
                            route: resp.route.clone(),
                            selected_model: resp.selected_model.clone(),
                            zero_token_hit: resp.zero_token_hit,
                            truncation_escalated: resp.truncation_escalated,
                            prompt_tokens: resp.prompt_tokens,
                            cached_prompt_tokens: resp.cached_prompt_tokens,
                            completion_tokens: resp.completion_tokens,
                            tokens_saved: resp.tokens_saved,
                        });
                        if let Some(ref ik) = idemp_key {
                            state.coalesce_pool.put_idempotent(
                                tenant_id,
                                ik,
                                Arc::clone(&cached),
                                now_unix_secs(),
                            );
                        }
                        if let Some(g) = sf_guard {
                            g.publish(cached);
                        }
                        if !resp.zero_token_hit
                            && let Some((ref sk, tag)) = zk_cache_ctx
                        {
                            let est_saved = resp
                                .prompt_tokens
                                .saturating_add(resp.completion_tokens)
                                .saturating_add(resp.tokens_saved)
                                .max((effective_body.len() / 4) as u64);
                            state.zk_cache.put(
                                tenant_id,
                                sk,
                                tag,
                                &crate::api_limits_v11::CachedZkResponse {
                                    content_type: resp.content_type.clone(),
                                    body: bytes.to_vec(),
                                    route: resp.route.clone(),
                                    selected_model: resp.selected_model.clone(),
                                    est_tokens_saved: est_saved,
                                },
                                now_unix_secs(),
                            );
                        }
                    }
                    write_raw_response_maybe_gzip_ka(
                        stream,
                        resp.status,
                        &resp.content_type,
                        &hdrs,
                        &bytes,
                        client_accepts_gzip,
                        keep_alive,
                    )
                    .await?;
                    Ok(keep_alive)
                }
                crate::openai_proxy::ProxyBody::Stream(mut rx) => {
                    let reason = status_reason(resp.status);
                    let mut head = format!(
                        "HTTP/1.1 {} {reason}\r\nContent-Type: {}\r\nCache-Control: no-cache\r\nConnection: close\r\n",
                        resp.status, resp.content_type
                    );
                    for (k, v) in hdrs {
                        head.push_str(&format!("{k}: {v}\r\n"));
                    }
                    head.push_str("\r\n");
                    stream.write_all(head.as_bytes()).await?;
                    stream.flush().await?;
                    while let Some(chunk) = rx.recv().await {
                        if chunk.is_empty() {
                            continue;
                        }
                        stream.write_all(&chunk).await?;
                        stream.flush().await?;
                    }
                    Ok(false)
                }
            }
        }
        Err(crate::openai_proxy::ProxyError::EgressBlocked(msg)) => {
            write_error(stream, 403, msg).await?;
            Ok(false)
        }
        Err(crate::openai_proxy::ProxyError::UpstreamNotConfigured) => {
            write_error(stream, 503, "upstream endpoint not configured").await?;
            Ok(false)
        }
        Err(err) => {
            write_error(stream, 502, err.to_string()).await?;
            Ok(false)
        }
    }
}

async fn write_json_response_with_headers<T: Serialize>(
    stream: &mut TcpStream,
    code: u16,
    extra_headers: &[(&str, &str)],
    payload: &T,
) -> std::io::Result<()> {
    let body = serde_json::to_vec(payload).unwrap_or_else(|_| b"{}".to_vec());
    write_raw_response_with_headers(stream, code, "application/json", extra_headers, &body).await
}

async fn write_json_response<T: Serialize>(
    stream: &mut TcpStream,
    code: u16,
    payload: &T,
) -> std::io::Result<()> {
    write_json_response_with_headers(stream, code, &[], payload).await
}

async fn write_error(stream: &mut TcpStream, code: u16, msg: impl Into<String>) -> std::io::Result<()> {
    #[derive(Serialize)]
    struct ErrBody {
        error: String,
    }
    write_json_response(stream, code, &ErrBody { error: msg.into() }).await
}

fn auth_error_status(err: &AuthError) -> u16 {
    let _ = err;
    401
}

#[derive(Deserialize)]
struct CompilePolicyRequest {
    source: String,
}

#[derive(Serialize)]
struct CompilePolicyResponse {
    ok: bool,
    blake3: String,
    statements: usize,
}

async fn run_and_record_repair_job(
    state: &GatewayState,
    job_id: &str,
    tenant_id: &str,
    dirs: &TenantDirs,
    quota: TenantQuota,
    req: &RepairJobRequest,
) -> JobRecord {
    {
        let mut guard = state.jobs.write().await;
        if let Some(rec) = guard.get_mut(job_id) {
            rec.status = "running".to_string();
        }
    }
    let record = execute_repair_job(job_id, tenant_id, dirs, quota, req).await;
    let passed = record.status == "passed";
    let zero_token = record
        .cegar_receipt
        .as_ref()
        .is_some_and(|r| r.zero_token_rescued);
    let budget_exhausted = record.status == "budget_exhausted";
    let tokens = record
        .cegar_receipt
        .as_ref()
        .map_or(0, |r| r.total_tokens);

    if let Some(receipt) = record.cegar_receipt.as_ref()
        && let Err(err) = state.billing.record_from_receipt(
            &dirs.root,
            tenant_id,
            job_id,
            receipt,
            DEFAULT_BASELINE_TOKENS_PER_FIX,
            DEFAULT_USD_PER_MILLION_TOKENS,
        )
    {
        tracing::warn!(
            tenant_id = %tenant_id,
            job_id = %job_id,
            error = %err,
            "failed to record billing entry"
        );
    }

    state
        .jobs
        .write()
        .await
        .insert(job_id.to_string(), record.clone());
    state
        .registry
        .finish_job(tenant_id, passed, zero_token, budget_exhausted, tokens);
    record
}

async fn handle_github_webhook(
    mut stream: TcpStream,
    req: HttpRequest,
    state: Arc<GatewayState>,
) -> std::io::Result<()> {
    let Some(secret) = state.github_webhook_secret.as_deref() else {
        return write_error(&mut stream, 401, "github webhook secret not configured").await;
    };
    let Some(sig_hdr) = req.headers.get("x-hub-signature-256") else {
        return write_error(&mut stream, 401, "missing X-Hub-Signature-256 header").await;
    };
    if !verify_github_signature(secret, &req.body, sig_hdr) {
        return write_error(&mut stream, 401, "invalid webhook signature").await;
    }

    let Some(event_type) = req.headers.get("x-github-event") else {
        return write_error(&mut stream, 400, "missing X-GitHub-Event header").await;
    };
    let event = match parse_github_ci_event(event_type, &req.body) {
        Ok(ev) => ev,
        Err(msg) => return write_error(&mut stream, 400, msg).await,
    };

    if validate_tenant_id(&event.tenant_id).is_err() {
        return write_error(&mut stream, 400, "invalid tenant id").await;
    }
    if state.registry.is_deleted(&event.tenant_id) {
        return write_error(&mut stream, 403, "tenant_deleted").await;
    }

    if event.conclusion != "failure" {
        #[derive(Serialize)]
        struct IgnoredResp {
            status: &'static str,
            conclusion: String,
        }
        return write_json_response(
            &mut stream,
            200,
            &IgnoredResp {
                status: "ignored",
                conclusion: event.conclusion,
            },
        )
        .await;
    }

    let dedupe_key = WebhookDeduper::key_for_event(&event);
    let job_id = state.next_job_id();
    if let Err(existing_job_id) = state.webhook_deduper.insert_if_absent(&dedupe_key, &job_id) {
        #[derive(Serialize)]
        struct DupResp {
            status: &'static str,
            job_id: String,
        }
        return write_json_response(
            &mut stream,
            200,
            &DupResp {
                status: "duplicate",
                job_id: existing_job_id,
            },
        )
        .await;
    }

    let Some(bundle) = event.repair_bundle.clone() else {
        state.webhook_deduper.remove(&dedupe_key);
        return write_error(&mut stream, 400, "missing repair_bundle").await;
    };
    if let Err(err) = validate_request(&bundle) {
        state.webhook_deduper.remove(&dedupe_key);
        return write_error(&mut stream, 400, err.to_string()).await;
    }

    let (dirs, quota) = match state.registry.try_acquire_job(&event.tenant_id, &job_id) {
        Ok(v) => v,
        Err(TenantError::Deleted) => {
            state.webhook_deduper.remove(&dedupe_key);
            return write_error(&mut stream, 403, "tenant_deleted").await;
        }
        Err(TenantError::QuotaExceeded(msg)) => {
            state.webhook_deduper.remove(&dedupe_key);
            return write_error(&mut stream, 429, msg).await;
        }
        Err(TenantError::InvalidTenantId(msg)) => {
            state.webhook_deduper.remove(&dedupe_key);
            return write_error(&mut stream, 400, msg).await;
        }
        Err(err) => {
            state.webhook_deduper.remove(&dedupe_key);
            return write_error(&mut stream, 500, err.to_string()).await;
        }
    };

    let queued = JobRecord {
        job_id: job_id.clone(),
        tenant_id: event.tenant_id.clone(),
        status: "queued".to_string(),
        sandbox_mode: "pending".to_string(),
        cegar_receipt: None,
        patched_files: BTreeMap::new(),
        error: None,
    };
    state.jobs.write().await.insert(job_id.clone(), queued);

    if event.sync {
        let record =
            run_and_record_repair_job(&state, &job_id, &event.tenant_id, &dirs, quota, &bundle)
                .await;
        let pr_proposal = format_pr_plan(&event, &record);
        #[derive(Serialize)]
        struct WebhookSyncResponse {
            status: String,
            job_id: String,
            job: JobRecord,
            pr_proposal: Option<PrProposal>,
        }
        return write_json_response(
            &mut stream,
            200,
            &WebhookSyncResponse {
                status: record.status.clone(),
                job_id,
                job: record,
                pr_proposal,
            },
        )
        .await;
    }

    let bg_state = Arc::clone(&state);
    let bg_job_id = job_id.clone();
    let bg_tenant = event.tenant_id.clone();
    tokio::spawn(async move {
        let _ = run_and_record_repair_job(
            &bg_state,
            &bg_job_id,
            &bg_tenant,
            &dirs,
            quota,
            &bundle,
        )
        .await;
    });

    #[derive(Serialize)]
    struct QueuedResponse {
        job_id: String,
        status: &'static str,
    }
    write_json_response(
        &mut stream,
        202,
        &QueuedResponse {
            job_id,
            status: "queued",
        },
    )
    .await
}

async fn handle_connection(mut stream: TcpStream, state: Arc<GatewayState>) -> std::io::Result<()> {
    let mut carry = Vec::new();
    for req_idx in 0..MAX_KEEPALIVE_REQS {
        let timeout = if req_idx == 0 {
            Duration::from_secs(10)
        } else {
            Duration::from_secs(KEEPALIVE_IDLE_SECS)
        };
        let mut req = match read_http_request_with_prefix(&mut stream, &mut carry, timeout, req_idx > 0).await {
            Ok(Some(r)) => r,
            Ok(None) => return Ok(()),
            Err((code, msg)) => return write_error(&mut stream, code, msg).await,
        };
        let keep_alive = wants_keep_alive(&req) && req_idx + 1 < MAX_KEEPALIVE_REQS;
        if req.method == "POST" && req.path == "/v1/webhooks/github" {
            return handle_github_webhook(stream, req, state).await;
        }
        if req.method == "GET" && req.path == "/ws" {
            return handle_ws_upgrade(stream, req, state).await;
        }
        // Carry over pipelined bytes (only for non-WS requests).
        if !req.extra.is_empty() {
            carry = std::mem::take(&mut req.extra);
        }
        let continue_conn = handle_single_request(&mut stream, req, &state, keep_alive).await?;
        if !continue_conn {
            return Ok(());
        }
    }
    Ok(())
}

async fn handle_single_request(
    stream: &mut TcpStream,
    req: HttpRequest,
    state: &Arc<GatewayState>,
    keep_alive: bool,
) -> std::io::Result<bool> {
    if req.method == "GET" && req.path == "/health" {
        let body = br#"{"status":"ok"}"#;
        write_raw_response_with_headers_ka(stream, 200, "application/json", &[], body, keep_alive)
            .await?;
        return Ok(keep_alive);
    }

    if req.method == "OPTIONS" && req.path.starts_with("/v1/") {
        let hdrs = [
            ("Access-Control-Allow-Origin", "*"),
            ("Access-Control-Allow-Methods", "GET, POST, DELETE, OPTIONS"),
            ("Access-Control-Allow-Headers", CORS_ALLOW_HEADERS),
            ("Access-Control-Expose-Headers", CORS_EXPOSE_HEADERS),
            ("Access-Control-Max-Age", "86400"),
        ];
        write_raw_response_with_headers_ka(stream, 204, "text/plain", &hdrs, &[], keep_alive)
            .await?;
        return Ok(keep_alive);
    }

    let client_accepts_gzip = accepts_gzip(&req.headers);

    let auth_owned;
    let auth_hdr = if let Some(h) = req.headers.get("authorization") {
        h.as_str()
    } else if let Some(api_key) = req.headers.get("x-api-key").filter(|v| !v.trim().is_empty()) {
        auth_owned = format!("Bearer {}", api_key.trim());
        auth_owned.as_str()
    } else {
        write_error(stream, 401, "missing Authorization header").await?;
        return Ok(false);
    };
    let auth = match state.verifier.verify_bearer(auth_hdr, now_unix_secs()) {
        Ok(ctx) => ctx,
        Err(err) => {
            write_error(stream, auth_error_status(&err), err.to_string()).await?;
            return Ok(false);
        }
    };
    if state.registry.is_deleted(&auth.tenant_id) {
        write_error(stream, 403, "tenant_deleted").await?;
        return Ok(false);
    }

    // A client asking for a local preview must never hit another provider route.
    if req.method == "POST"
        && (req.headers.contains_key("x-agd-concept-batch")
            || req.headers.contains_key("x-agd-concept-order"))
        && !req.headers.contains_key("x-agd-concepts")
    {
        write_error(stream, 400, "concept options require X-Agd-Concepts").await?;
        return Ok(false);
    }
    if req.method == "POST"
        && req.path != "/v1/chat/completions"
        && req.headers.contains_key("x-agd-concepts")
    {
        write_error(stream, 400, "X-Agd-Concepts requires /v1/chat/completions").await?;
        return Ok(false);
    }

    if req.method == "POST"
        && matches!(
            req.path.as_str(),
            "/v1/chat/completions" | "/v1/messages" | "/v1/responses"
        )
    {
        return serve_proxy_endpoint(
            stream,
            state,
            &req,
            &auth.tenant_id,
            client_accepts_gzip,
            keep_alive,
        )
        .await;
    }

    if req.method == "GET" && req.path == "/v1/models" {
        let payload = crate::openai_proxy::build_models_list_json(
            &state.upstream_openai.default_model,
            state.upstream_openai.fast_model.as_deref(),
        );
        let body = serde_json::to_vec(&payload).unwrap_or_else(|_| b"{}".to_vec());
        let hdrs = [
            ("X-Agd-Zdr", state.privacy_policy.zdr_header_value()),
            ("X-Agd-Training", state.privacy_policy.training_header_value()),
        ];
        write_raw_response_maybe_gzip_ka(
            stream,
            200,
            "application/json",
            &hdrs,
            &body,
            client_accepts_gzip,
            keep_alive,
        )
        .await?;
        return Ok(keep_alive);
    }

    // Remaining routes close the socket after responding to preserve exact legacy behavior.
    handle_misc_authed_route(stream, req, state, auth, client_accepts_gzip).await?;
    Ok(false)
}

async fn handle_misc_authed_route(
    stream: &mut TcpStream,
    req: HttpRequest,
    state: &Arc<GatewayState>,
    auth: crate::auth::AuthContext,
    client_accepts_gzip: bool,
) -> std::io::Result<()> {

    if req.method == "POST" && req.path == "/v1/decisions" {
        if enforce_spend_and_rate_limits(stream, state, &auth.tenant_id, &req.headers, req.body.len())
            .await?
            .is_none()
        {
            return Ok(());
        }
        return decisions::serve(stream, state, &req, &auth.tenant_id, client_accepts_gzip).await;
    }

    if req.method == "POST" && req.path == "/v1/jobs/repair" {
        let parsed: RepairJobRequest = match serde_json::from_slice(&req.body) {
            Ok(v) => v,
            Err(e) => return write_error(stream, 400, format!("invalid JSON: {e}")).await,
        };
        if let Err(err) = validate_request(&parsed) {
            return write_error(stream, 400, err.to_string()).await;
        }

        let job_id = state.next_job_id();
        let (dirs, quota) = match state.registry.try_acquire_job(&auth.tenant_id, &job_id) {
            Ok(v) => v,
            Err(TenantError::Deleted) => return write_error(stream, 403, "tenant_deleted").await,
            Err(TenantError::QuotaExceeded(msg)) => return write_error(stream, 429, msg).await,
            Err(TenantError::InvalidTenantId(msg)) => return write_error(stream, 400, msg).await,
            Err(err) => return write_error(stream, 500, err.to_string()).await,
        };

        let queued = JobRecord {
            job_id: job_id.clone(),
            tenant_id: auth.tenant_id.clone(),
            status: "queued".to_string(),
            sandbox_mode: "pending".to_string(),
            cegar_receipt: None,
            patched_files: BTreeMap::new(),
            error: None,
        };
        state.jobs.write().await.insert(job_id.clone(), queued);

        let bg_state = Arc::clone(state);
        let bg_job_id = job_id.clone();
        let bg_tenant = auth.tenant_id.clone();
        tokio::spawn(async move {
            let _ = run_and_record_repair_job(
                &bg_state,
                &bg_job_id,
                &bg_tenant,
                &dirs,
                quota,
                &parsed,
            )
            .await;
        });

        #[derive(Serialize)]
        struct QueuedResponse {
            job_id: String,
            status: &'static str,
        }
        return write_json_response(
            stream,
            202,
            &QueuedResponse {
                job_id,
                status: "queued",
            },
        )
        .await;
    }

    if req.method == "GET"
        && let Some(job_id) = req.path.strip_prefix("/v1/jobs/")
    {
        if job_id.is_empty() || job_id.contains('/') {
            return write_error(stream, 404, "job not found").await;
        }
        match state.registry.authorize_job(&auth.tenant_id, job_id) {
            Ok(()) => {}
            Err(TenantError::JobNotFound) => return write_error(stream, 404, "job not found").await,
            Err(TenantError::Forbidden) => {
                return write_error(stream, 403, "cross-tenant job access denied").await;
            }
            Err(err) => return write_error(stream, 400, err.to_string()).await,
        }
        let guard = state.jobs.read().await;
        return match guard.get(job_id) {
            Some(rec) => write_json_response(stream, 200, rec).await,
            None => write_error(stream, 404, "job not found").await,
        };
    }

    if req.method == "POST" && req.path == "/v1/policies/compile" {
        let parsed: CompilePolicyRequest = match serde_json::from_slice(&req.body) {
            Ok(v) => v,
            Err(e) => return write_error(stream, 400, format!("invalid JSON: {e}")).await,
        };
        if let Some(conceptd_url) = state.conceptd_url.as_deref()
            && let Err(err) = validate_egress_url(conceptd_url, state.allow_loopback_conceptd)
        {
            return write_error(stream, 403, format!("conceptd_url blocked by egress guard: {err}")).await;
        }
        match aessence::parse(&parsed.source, aessence::Channel::Model) {
            Ok(program) => {
                let hash = blake3::hash(parsed.source.as_bytes()).to_hex().to_string();
                return write_json_response(
                    stream,
                    200,
                    &CompilePolicyResponse {
                        ok: true,
                        blake3: hash,
                        statements: program.lines.len(),
                    },
                )
                .await;
            }
            Err(err) => {
                return write_error(stream, 400, format!("policy parse error: {err}")).await;
            }
        }
    }

    if req.method == "GET"
        && let Some(tenant_id) = req.path.strip_prefix("/v1/usage/")
    {
        if validate_tenant_id(tenant_id).is_err() {
            return write_error(stream, 400, "invalid tenant id").await;
        }
        if auth.tenant_id != tenant_id {
            return write_error(stream, 403, "cross-tenant usage access denied").await;
        }
        return match state.registry.usage(tenant_id) {
            Ok(usage) => write_json_response(stream, 200, &usage).await,
            Err(TenantError::Deleted) => write_error(stream, 403, "tenant_deleted").await,
            Err(err) => write_error(stream, 400, err.to_string()).await,
        };
    }

    if req.method == "GET"
        && let Some(tenant_id) = req.path.strip_prefix("/v1/zdr/savings/")
    {
        if tenant_id.contains('/') || validate_tenant_id(tenant_id).is_err() {
            return write_error(stream, 400, "invalid tenant id").await;
        }
        if auth.tenant_id != tenant_id {
            return write_error(stream, 403, "cross-tenant savings access denied").await;
        }
        let summary = state.zdr_meter.summarize(tenant_id);
        let (shadow_checks, shadow_matches) = state.shadow_tracker.summarize(tenant_id);
        return match crate::api_limits_v3::sign_savings_receipt_with_shadow(
            tenant_id,
            &summary,
            shadow_checks,
            shadow_matches,
            now_unix_secs(),
            &state.receipt_keypair_pkcs8,
        ) {
            Ok(receipt) => {
                write_json_response_maybe_gzip(stream, 200, &[], &receipt, client_accepts_gzip)
                    .await
            }
            Err(err) => write_error(stream, 500, err).await,
        };
    }

    if req.method == "POST" && req.path == "/v1/zdr/session" {
        if enforce_spend_and_rate_limits(
            stream,
            state,
            &auth.tenant_id,
            &req.headers,
            req.body.len(),
        )
        .await?
        .is_none()
        {
            return Ok(());
        }
        let Some(session_key) = req
            .headers
            .get("x-agd-session-key")
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
        else {
            return write_error(stream, 400, "missing X-Agd-Session-Key header").await;
        };
        let payload: serde_json::Value = match serde_json::from_slice(&req.body) {
            Ok(v) => v,
            Err(e) => return write_error(stream, 400, format!("invalid JSON: {e}")).await,
        };
        return match state.delta_store.put_session(
            &auth.tenant_id,
            session_key,
            &payload,
            now_unix_secs(),
        ) {
            Ok((digest, bytes_stored_encrypted)) => {
                let hdrs = [
                    ("X-Agd-Zdr", state.privacy_policy.zdr_header_value()),
                    ("X-Agd-Training", state.privacy_policy.training_header_value()),
                    ("X-Agd-Delta-Digest", digest.as_str()),
                ];
                let resp = serde_json::json!({
                    "session_digest": digest,
                    "ttl_secs": crate::api_limits_v8::DELTA_TTL_SECS,
                    "bytes_stored_encrypted": bytes_stored_encrypted,
                });
                write_json_response_maybe_gzip(stream, 200, &hdrs, &resp, client_accepts_gzip)
                    .await
            }
            Err(crate::api_limits_v8::DeltaError::InvalidSessionKey) => {
                write_error(stream, 400, "invalid X-Agd-Session-Key").await
            }
            Err(crate::api_limits_v8::DeltaError::InvalidPayload(msg)) => {
                write_error(stream, 400, msg).await
            }
            Err(err) => write_error(stream, 400, format!("{err:?}")).await,
        };
    }

    if req.method == "POST" && req.path == "/v1/zdr/prewarm" {
        if enforce_spend_and_rate_limits(
            stream,
            state,
            &auth.tenant_id,
            &req.headers,
            req.body.len(),
        )
        .await?
        .is_none()
        {
            return Ok(());
        }
        let mut payload: serde_json::Value =
            match serde_json::from_slice::<serde_json::Value>(&req.body) {
                Ok(v) if v.is_object() => v,
                Ok(_) => {
                    return write_error(stream, 400, "prewarm payload must be a JSON object")
                        .await;
                }
                Err(e) => return write_error(stream, 400, format!("invalid JSON: {e}")).await,
            };
        let dialect = if payload.get("input").is_some() && payload.get("messages").is_none() {
            crate::openai_proxy::UsageDialect::OpenAiResponses
        } else {
            crate::openai_proxy::UsageDialect::OpenAi
        };
        crate::api_limits_v2::stabilize_kv_prefix(&mut payload, dialect);
        if let Some(msgs) = payload
            .get_mut("messages")
            .and_then(serde_json::Value::as_array_mut)
        {
            let _ = crate::openai_proxy::compact_openai_messages(msgs);
        }
        let _ = crate::openai_proxy::compact_tool_definitions(&mut payload);
        if let Some(obj) = payload.as_object_mut() {
            if obj.get("model").and_then(serde_json::Value::as_str).is_none_or(str::is_empty) {
                let model = state
                    .upstream_openai
                    .fast_model
                    .as_deref()
                    .unwrap_or(&state.upstream_openai.default_model);
                obj.insert("model".to_string(), serde_json::json!(model));
            }
            obj.insert("max_tokens".to_string(), serde_json::json!(1));
            obj.insert("stream".to_string(), serde_json::json!(false));
            obj.insert("cache_prompt".to_string(), serde_json::json!(true));
        }
        let (target_url, target_key) = if let Some(fu) = state
            .upstream_openai
            .fast_endpoint_url
            .as_deref()
            .filter(|u| !u.is_empty())
        {
            (
                fu,
                state
                    .upstream_openai
                    .fast_api_key
                    .as_ref()
                    .or(state.upstream_openai.api_key.as_ref()),
            )
        } else if let Some(eu) = state
            .upstream_openai
            .endpoint_url
            .as_deref()
            .filter(|u| !u.is_empty())
        {
            (eu, state.upstream_openai.api_key.as_ref())
        } else {
            return write_error(stream, 503, "upstream endpoint not configured").await;
        };
        if let Err(err) = validate_egress_url(target_url, state.upstream_openai.allow_loopback) {
            return write_error(stream, 403, format!("prewarm url blocked: {err}")).await;
        }
        let start = std::time::Instant::now();
        return match crate::openai_proxy::post_upstream_json(target_url, target_key, &payload).await
        {
            Ok((status, _, bytes)) if (200..300).contains(&status) => {
                let latency_ms = start.elapsed().as_millis() as u64;
                let (prompt_tokens, cached_prompt_tokens, completion_tokens) =
                    serde_json::from_slice::<serde_json::Value>(&bytes)
                        .ok()
                        .map(|v| {
                            crate::openai_proxy::extract_usage_counts_for_dialect(&v, dialect)
                        })
                        .unwrap_or((0, 0, 0));
                state.rate_limiter.record_actual_tokens(
                    &auth.tenant_id,
                    prompt_tokens.saturating_add(completion_tokens),
                    now_unix_secs(),
                );
                let hdrs = [
                    ("X-Agd-Zdr", state.privacy_policy.zdr_header_value()),
                    ("X-Agd-Training", state.privacy_policy.training_header_value()),
                ];
                let resp = serde_json::json!({
                    "prewarmed": true,
                    "prompt_tokens": prompt_tokens,
                    "cached_prompt_tokens": cached_prompt_tokens,
                    "latency_ms": latency_ms,
                });
                write_json_response_maybe_gzip(stream, 200, &hdrs, &resp, client_accepts_gzip)
                    .await
            }
            Ok((status, _, _)) => {
                write_error(stream, 502, format!("upstream prewarm returned {status}")).await
            }
            Err(err) => write_error(stream, 502, err.to_string()).await,
        };
    }

    if req.method == "GET"
        && let Some(tenant_id) = req.path.strip_prefix("/v1/billing/")
    {
        if tenant_id.contains('/') || validate_tenant_id(tenant_id).is_err() {
            return write_error(stream, 400, "invalid tenant id").await;
        }
        if auth.tenant_id != tenant_id {
            return write_error(stream, 403, "cross-tenant billing access denied").await;
        }
        #[derive(Serialize)]
        struct BillingResponse {
            summary: BillingSummary,
            stripe_meter_events: Vec<StripeMeterEvent>,
        }
        let resp = BillingResponse {
            summary: state.billing.summarize(tenant_id),
            stripe_meter_events: state.billing.export_stripe_meter_events(tenant_id),
        };
        return write_json_response(stream, 200, &resp).await;
    }

    if req.method == "GET"
        && let Some(rest) = req.path.strip_prefix("/v1/tenants/")
        && let Some(tenant_id) = rest.strip_suffix("/export")
    {
        if tenant_id.contains('/') || validate_tenant_id(tenant_id).is_err() {
            return write_error(stream, 400, "invalid tenant id").await;
        }
        if auth.tenant_id != tenant_id {
            return write_error(stream, 403, "cross-tenant export denied").await;
        }
        return match export_tenant(state, tenant_id).await {
            Ok(bundle) => write_json_response(stream, 200, &bundle).await,
            Err(TenantError::Deleted) => write_error(stream, 403, "tenant_deleted").await,
            Err(err) => write_error(stream, 400, err.to_string()).await,
        };
    }

    if req.method == "DELETE"
        && let Some(tenant_id) = req.path.strip_prefix("/v1/tenants/")
    {
        if tenant_id.contains('/') || validate_tenant_id(tenant_id).is_err() {
            return write_error(stream, 400, "invalid tenant id").await;
        }
        if auth.tenant_id != tenant_id {
            return write_error(stream, 403, "cross-tenant delete denied").await;
        }
        return match delete_tenant(state, tenant_id).await {
            Ok(receipt) => {
                state.decisions.purge_tenant(tenant_id);
                state.zdr_meter.purge_tenant(tenant_id);
                state.coalesce_pool.purge_tenant(tenant_id);
                state.prefix_pool.purge_tenant(tenant_id);
                state.session_tools.purge_tenant(tenant_id);
                state.shadow_tracker.purge_tenant(tenant_id);
                state.endpoint_perf.purge_tenant(tenant_id);
                state.delta_store.purge_tenant(tenant_id);
                state.zk_cache.purge_tenant(tenant_id);
                state.rate_limiter.purge_tenant(tenant_id);
                write_json_response(stream, 200, &receipt).await
            }
            Err(TenantError::Deleted) => write_error(stream, 403, "tenant_deleted").await,
            Err(err) => write_error(stream, 400, err.to_string()).await,
        };
    }

    if let Some(rest) = req.path.strip_prefix("/v1/shared/") {
        if req.method != "GET" {
            return write_error(stream, 405, "shared_pool_read_only").await;
        }
        let Some((first_slug, first_key)) = rest.split_once('/') else {
            return write_error(stream, 400, "expected /v1/shared/<slug>/<key>").await;
        };
        let valid_pair = |slug: &str, key: &str| {
            !slug.is_empty()
                && slug.split('/').all(|seg| validate_tenant_id(seg).is_ok())
                && !key.is_empty()
                && !key.contains("..")
                && !key.contains('\\')
                && !key.contains('\0')
        };
        let Some(pool) = state.shared_pool.as_ref() else {
            return write_error(stream, 503, "shared pool not configured").await;
        };
        let lookup = |slug: &str, key: &str| match pool.get(slug, key, agd_core::schema::Prop::Json) {
            Ok(Some(v)) => Ok(Some(v)),
            Ok(None) => pool.get(slug, key, agd_core::schema::Prop::Text),
            Err(e) => Err(e),
        };
        if !valid_pair(first_slug, first_key) {
            return write_error(stream, 400, "invalid shared pool slug or key").await;
        }
        let mut slug = first_slug;
        let mut key = first_key;
        let mut found = lookup(slug, key);
        if matches!(found, Ok(None))
            && let Some((alt_slug, alt_key)) = rest.rsplit_once('/')
            && (alt_slug != first_slug || alt_key != first_key)
            && valid_pair(alt_slug, alt_key)
        {
            slug = alt_slug;
            key = alt_key;
            found = lookup(slug, key);
        }
        return match found {
            Ok(Some(bytes)) => {
                let hash = blake3::hash(&bytes).to_hex().to_string();
                let value_utf8 = String::from_utf8_lossy(&bytes).into_owned();
                #[derive(Serialize)]
                struct SharedFactResp<'a> {
                    slug: &'a str,
                    key: &'a str,
                    value_utf8: String,
                    blake3: String,
                    source: &'static str,
                }
                write_json_response(
                    stream,
                    200,
                    &SharedFactResp {
                        slug,
                        key,
                        value_utf8,
                        blake3: hash,
                        source: "shared_read_pool",
                    },
                )
                .await
            }
            Ok(None) => write_error(stream, 404, "shared fact not found").await,
            Err(err) => write_error(stream, 500, err.to_string()).await,
        };
    }

    write_error(stream, 404, "route not found").await
}

async fn handle_ws_upgrade(
    mut stream: TcpStream,
    req: HttpRequest,
    state: Arc<GatewayState>,
) -> std::io::Result<()> {
    let Some(auth_hdr) = req.headers.get("authorization") else {
        return write_error(&mut stream, 401, "missing Authorization header").await;
    };
    let token = match parse_bearer_token(auth_hdr) {
        Ok(t) => t,
        Err(err) => return write_error(&mut stream, 401, err.to_string()).await,
    };
    let claims = match state.verifier.verify_jwt(token, now_unix_secs()) {
        Ok(c) => c,
        Err(err) => return write_error(&mut stream, 401, err.to_string()).await,
    };
    if state.registry.is_deleted(&claims.sub) {
        return write_error(&mut stream, 403, "tenant_deleted").await;
    }

    let upgrade_ok = req
        .headers
        .get("upgrade")
        .is_some_and(|v| v.eq_ignore_ascii_case("websocket"));
    let conn_ok = req
        .headers
        .get("connection")
        .is_some_and(|v| v.to_ascii_lowercase().contains("upgrade"));
    let Some(ws_key) = req.headers.get("sec-websocket-key").filter(|k| !k.is_empty()) else {
        return write_error(&mut stream, 400, "missing Sec-WebSocket-Key").await;
    };
    if !upgrade_ok || !conn_ok {
        return write_error(&mut stream, 400, "invalid WebSocket upgrade headers").await;
    }

    let sock_path = state.uds_dir.join(format!("{}.sock", claims.sub));
    let uds = match UnixStream::connect(&sock_path).await {
        Ok(s) => s,
        Err(_) => return write_error(&mut stream, 503, "daemon_unavailable").await,
    };

    let accept_input = format!("{ws_key}{WS_GUID}");
    let accept = STANDARD.encode(sha1_digest(accept_input.as_bytes()));
    let handshake = format!(
        "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
    );
    stream.write_all(handshake.as_bytes()).await?;
    stream.flush().await?;

    let (tcp_read, tcp_write) = stream.into_split();
    let ws_reader = Cursor::new(req.extra).chain(tcp_read);
    let _ = tokio::time::timeout(
        state.max_ws_connection_duration,
        relay_ws_and_uds(ws_reader, tcp_write, uds),
    )
    .await;
    Ok(())
}

async fn relay_ws_and_uds<R, W>(
    mut ws_read: R,
    mut ws_write: W,
    uds: UnixStream,
) -> std::io::Result<()>
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let (mut uds_read, mut uds_write) = uds.into_split();
    let (out_tx, mut out_rx) = mpsc::channel::<(u8, Vec<u8>)>(64);

    let ws_writer_task = tokio::spawn(async move {
        while let Some((opcode, payload)) = out_rx.recv().await {
            if write_ws_frame(&mut ws_write, opcode, &payload).await.is_err() {
                break;
            }
            if opcode == 0x8 {
                break;
            }
        }
    });

    let uds_to_ws_tx = out_tx.clone();
    let uds_reader_task = tokio::spawn(async move {
        while let Ok(Some(frame)) = read_uds_frame(&mut uds_read).await {
            if uds_to_ws_tx.send((0x2, frame)).await.is_err() {
                break;
            }
        }
    });

    let mut frag_buf: Option<Vec<u8>> = None;
    loop {
        let Some(frame) = read_ws_frame(&mut ws_read).await? else {
            break;
        };
        match frame.opcode {
            0x8 => {
                let _ = out_tx.send((0x8, frame.payload)).await;
                break;
            }
            0x9 => {
                let _ = out_tx.send((0xA, frame.payload)).await;
            }
            0xA => {}
            0x1 | 0x2 => {
                if frame.fin {
                    write_uds_frame(&mut uds_write, &frame.payload).await?;
                } else {
                    frag_buf = Some(frame.payload);
                }
            }
            0x0 => {
                if let Some(buf) = frag_buf.as_mut() {
                    if buf.len().saturating_add(frame.payload.len()) > MAX_WS_FRAME_BYTES {
                        break;
                    }
                    buf.extend_from_slice(&frame.payload);
                    if frame.fin {
                        let complete = frag_buf.take().unwrap_or_default();
                        write_uds_frame(&mut uds_write, &complete).await?;
                    }
                }
            }
            _ => break,
        }
    }

    drop(out_tx);
    uds_reader_task.abort();
    let _ = ws_writer_task.await;
    Ok(())
}

struct WsFrame {
    fin: bool,
    opcode: u8,
    payload: Vec<u8>,
}

async fn read_ws_frame<R: AsyncRead + Unpin>(r: &mut R) -> std::io::Result<Option<WsFrame>> {
    let mut hdr = [0u8; 2];
    match r.read_exact(&mut hdr).await {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }

    let fin = (hdr[0] & 0x80) != 0;
    let opcode = hdr[0] & 0x0f;
    let masked = (hdr[1] & 0x80) != 0;
    let len7 = hdr[1] & 0x7f;

    let payload_len: usize = match len7 {
        0..=125 => len7 as usize,
        126 => {
            let mut ext = [0u8; 2];
            r.read_exact(&mut ext).await?;
            u16::from_be_bytes(ext) as usize
        }
        127 => {
            let mut ext = [0u8; 8];
            r.read_exact(&mut ext).await?;
            usize::try_from(u64::from_be_bytes(ext))
                .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidData, "frame too big"))?
        }
        _ => unreachable!(),
    };

    if payload_len > MAX_WS_FRAME_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "websocket frame exceeds max size",
        ));
    }

    let mask = if masked {
        let mut m = [0u8; 4];
        r.read_exact(&mut m).await?;
        Some(m)
    } else {
        None
    };

    let mut payload = vec![0u8; payload_len];
    r.read_exact(&mut payload).await?;
    if let Some(m) = mask {
        for (i, b) in payload.iter_mut().enumerate() {
            *b ^= m[i & 3];
        }
    }

    Ok(Some(WsFrame {
        fin,
        opcode,
        payload,
    }))
}

async fn write_ws_frame<W: AsyncWrite + Unpin>(
    w: &mut W,
    opcode: u8,
    payload: &[u8],
) -> std::io::Result<()> {
    let mut header = Vec::with_capacity(10);
    header.push(0x80 | (opcode & 0x0f));
    let len = payload.len();
    if len < 126 {
        header.push(len as u8);
    } else if len <= u16::MAX as usize {
        header.push(126);
        header.extend_from_slice(&(len as u16).to_be_bytes());
    } else {
        header.push(127);
        header.extend_from_slice(&(len as u64).to_be_bytes());
    }
    w.write_all(&header).await?;
    w.write_all(payload).await?;
    w.flush().await
}

async fn read_uds_frame<R: AsyncRead + Unpin>(r: &mut R) -> std::io::Result<Option<Vec<u8>>> {
    let mut len_buf = [0u8; 4];
    match r.read_exact(&mut len_buf).await {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let len = u32::from_le_bytes(len_buf) as usize;
    if len > MAX_WS_FRAME_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "UDS frame exceeds max size",
        ));
    }
    let mut payload = vec![0u8; len];
    r.read_exact(&mut payload).await?;
    Ok(Some(payload))
}

async fn write_uds_frame<W: AsyncWrite + Unpin>(w: &mut W, payload: &[u8]) -> std::io::Result<()> {
    let len = u32::try_from(payload.len())
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "frame too big"))?;
    w.write_all(&len.to_le_bytes()).await?;
    w.write_all(payload).await?;
    w.flush().await
}

/// Pure-Rust RFC 3174 SHA-1 used exclusively for RFC 6455 `Sec-WebSocket-Accept`.
pub fn sha1_digest(data: &[u8]) -> [u8; 20] {
    let mut h: [u32; 5] = [0x67452301, 0xEFCDAB89, 0x98BADCFE, 0x10325476, 0xC3D2E1F0];
    let mut msg = data.to_vec();
    let bit_len = (data.len() as u64).wrapping_mul(8);
    msg.push(0x80);
    while (msg.len() % 64) != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    let (blocks, _) = msg.as_chunks::<64>();
    for block in blocks {
        let mut w = [0u32; 80];
        for (i, word) in w.iter_mut().take(16).enumerate() {
            let j = i * 4;
            *word = u32::from_be_bytes([block[j], block[j + 1], block[j + 2], block[j + 3]]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let [mut a, mut b, mut c, mut d, mut e] = h;
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A827999u32),
                20..=39 => (b ^ c ^ d, 0x6ED9EBA1u32),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1BBCDCu32),
                _ => (b ^ c ^ d, 0xCA62C1D6u32),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
    }

    let mut out = [0u8; 20];
    for (i, val) in h.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&val.to_be_bytes());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::{
        DEFAULT_EXPECTED_AUD, DEFAULT_EXPECTED_ISS, JwtClaims, generate_ed25519_keypair_pkcs8,
        sign_ed25519_jwt,
    };
    use crate::lifecycle::{DeletionReceipt, TenantExportBundle};
    use crate::tenant::TenantUsage;
    use crate::webhook::compute_github_hmac_sha256;
    use agd_aex::home::MemHome;
    use agd_aex::{AexBackend, AexConfig, DynHome, HomedOptions, StoreDurability};
    use agd_core::backend::ContinuumBackend;
    use agd_core::schema::{Prop, ShardId, keys};
    use std::time::Instant;
    use tempfile::TempDir;
    use tokio::net::UnixListener;

    include!("server/decision_tests.rs");

    async fn http_call_with_headers(
        addr: SocketAddr,
        method: &str,
        path: &str,
        headers: &[(&str, &str)],
        body: Option<&[u8]>,
    ) -> (u16, Vec<u8>) {
        let mut s = TcpStream::connect(addr).await.unwrap();
        let body_bytes = body.unwrap_or(&[]);
        let mut req = format!(
            "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nContent-Length: {}\r\nConnection: close\r\n",
            body_bytes.len()
        );
        for (k, v) in headers {
            req.push_str(&format!("{k}: {v}\r\n"));
        }
        if body.is_some() {
            req.push_str("Content-Type: application/json\r\n");
        }
        req.push_str("\r\n");
        s.write_all(req.as_bytes()).await.unwrap();
        if !body_bytes.is_empty() {
            s.write_all(body_bytes).await.unwrap();
        }
        s.flush().await.unwrap();

        let mut resp = Vec::new();
        s.read_to_end(&mut resp).await.unwrap();
        let end = find_header_end(&resp).unwrap();
        let head = std::str::from_utf8(&resp[..end]).unwrap();
        let status: u16 = head
            .lines()
            .next()
            .unwrap()
            .split_whitespace()
            .nth(1)
            .unwrap()
            .parse()
            .unwrap();
        (status, resp[end + 4..].to_vec())
    }

    async fn http_call(
        addr: SocketAddr,
        method: &str,
        path: &str,
        auth: Option<&str>,
        body: Option<&[u8]>,
    ) -> (u16, Vec<u8>) {
        match auth {
            Some(a) => {
                http_call_with_headers(addr, method, path, &[("Authorization", a)], body).await
            }
            None => http_call_with_headers(addr, method, path, &[], body).await,
        }
    }

    #[test]
    fn sha1_matches_rfc_6455_example() {
        let accept = STANDARD.encode(sha1_digest(
            b"dGhlIHNhbXBsZSBub25jZQ==258EAFA5-E914-47DA-95CA-C5AB0DC85B11",
        ));
        assert_eq!(accept, "s3pPLMBiTxaQ9kYGzzhZRbK+xOo=");
    }

    #[tokio::test]
    async fn server_e2e_repair_and_tenant_isolation_and_policy_compile() {
        let tmp = TempDir::new().unwrap();
        let mut verifier = TokenVerifier::new();
        verifier.add_api_key("key-tenant-a", "tenant-a");
        verifier.add_api_key("key-tenant-b", "tenant-b");

        let cfg = GatewayConfig {
            listen_addr: "127.0.0.1:0".parse().unwrap(),
            data_dir: tmp.path().join("data"),
            uds_dir: tmp.path().join("uds"),
            ..GatewayConfig::default()
        };
        let handle = spawn_gateway(cfg, verifier).await.unwrap();
        let addr = handle.local_addr;

        // Health check
        let (st, _) = http_call(addr, "GET", "/health", None, None).await;
        assert_eq!(st, 200);

        // Tenant A submits broken Python fixture (missing `import math`)
        let repair_payload = serde_json::json!({
            "files": {
                "calc.py": "def area(r):\n    return math.pi * r * r\n",
                "test_calc.py": "from calc import area\n\ndef test_area():\n    assert round(area(1), 2) == 3.14\n"
            },
            "oracle_cmd": "pytest -q",
            "language": "python"
        });
        let body = serde_json::to_vec(&repair_payload).unwrap();
        let (st, resp_bytes) = http_call(
            addr,
            "POST",
            "/v1/jobs/repair",
            Some("Bearer key-tenant-a"),
            Some(&body),
        )
        .await;
        assert_eq!(st, 202);
        let queued: serde_json::Value = serde_json::from_slice(&resp_bytes).unwrap();
        let job_id = queued["job_id"].as_str().unwrap().to_string();

        // Poll until terminal state
        let mut final_rec: Option<JobRecord> = None;
        for _ in 0..100 {
            let (st, jb) = http_call(
                addr,
                "GET",
                &format!("/v1/jobs/{job_id}"),
                Some("Bearer key-tenant-a"),
                None,
            )
            .await;
            assert_eq!(st, 200);
            let rec: JobRecord = serde_json::from_slice(&jb).unwrap();
            if rec.status != "queued" && rec.status != "running" {
                final_rec = Some(rec);
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let rec = final_rec.expect("repair job did not finish in time");
        println!(
            "[e2e repair] status={} sandbox_mode={} receipt={:?}",
            rec.status, rec.sandbox_mode, rec.cegar_receipt
        );
        assert_eq!(rec.status, "passed", "job error: {:?}", rec.error);
        let receipt = rec.cegar_receipt.as_ref().unwrap();
        assert!(receipt.verify_hash());
        assert!(receipt.zero_token_rescued);
        assert!(rec.patched_files["calc.py"].contains("import math"));

        // Usage check for Tenant A
        let (st, ub) = http_call(
            addr,
            "GET",
            "/v1/usage/tenant-a",
            Some("Bearer key-tenant-a"),
            None,
        )
        .await;
        assert_eq!(st, 200);
        let usage: TenantUsage = serde_json::from_slice(&ub).unwrap();
        assert_eq!(usage.jobs_passed, 1);
        assert_eq!(usage.zero_token_fixes, 1);

        // Tenant B cross-tenant isolation checks -> strictly 403
        let (st, _) = http_call(
            addr,
            "GET",
            &format!("/v1/jobs/{job_id}"),
            Some("Bearer key-tenant-b"),
            None,
        )
        .await;
        assert_eq!(st, 403);
        let (st, _) = http_call(
            addr,
            "GET",
            "/v1/usage/tenant-a",
            Some("Bearer key-tenant-b"),
            None,
        )
        .await;
        assert_eq!(st, 403);

        // Policy compile endpoint
        let compile_req = serde_json::to_vec(&serde_json::json!({
            "source": "water = fluid clear\ndice = cube"
        }))
        .unwrap();
        let (st, cb) = http_call(
            addr,
            "POST",
            "/v1/policies/compile",
            Some("Bearer key-tenant-a"),
            Some(&compile_req),
        )
        .await;
        assert_eq!(st, 200);
        let compiled: serde_json::Value = serde_json::from_slice(&cb).unwrap();
        assert_eq!(compiled["ok"], true);
        assert_eq!(compiled["statements"], 2);
        assert_eq!(compiled["blake3"].as_str().unwrap().len(), 64);

        // Invalid syntax returns 400
        let bad_compile = serde_json::to_vec(&serde_json::json!({
            "source": "=== invalid ==="
        }))
        .unwrap();
        let (st, _) = http_call(
            addr,
            "POST",
            "/v1/policies/compile",
            Some("Bearer key-tenant-a"),
            Some(&bad_compile),
        )
        .await;
        assert_eq!(st, 400);

        handle.shutdown().await;
    }

    #[tokio::test]
    async fn server_enforces_429_quota_and_403_ssrf_conceptd_url() {
        let tmp = TempDir::new().unwrap();
        let mut verifier = TokenVerifier::new();
        verifier.add_api_key("key-q", "tenant-q");

        let cfg = GatewayConfig {
            listen_addr: "127.0.0.1:0".parse().unwrap(),
            data_dir: tmp.path().join("data"),
            uds_dir: tmp.path().join("uds"),
            default_quota: TenantQuota {
                max_concurrent_jobs: 1,
                max_daily_jobs: 1,
                max_job_tokens: 1000,
                max_job_wall_ms: 5000,
            },
            conceptd_url: Some("http://169.254.169.254/compile".to_string()),
            allow_loopback_conceptd: false,
            ..GatewayConfig::default()
        };
        let handle = spawn_gateway(cfg, verifier).await.unwrap();
        let addr = handle.local_addr;

        // SSRF conceptd_url rejected with 403
        let compile_req = serde_json::to_vec(&serde_json::json!({
            "source": "water = fluid"
        }))
        .unwrap();
        let (st, _) = http_call(
            addr,
            "POST",
            "/v1/policies/compile",
            Some("Bearer key-q"),
            Some(&compile_req),
        )
        .await;
        assert_eq!(st, 403);

        // First job accepted (202), second hits quota (429)
        let job_req = serde_json::to_vec(&serde_json::json!({
            "files": { "a.py": "x = 1\n" },
            "oracle_cmd": "true"
        }))
        .unwrap();
        let (st, _) = http_call(
            addr,
            "POST",
            "/v1/jobs/repair",
            Some("Bearer key-q"),
            Some(&job_req),
        )
        .await;
        assert_eq!(st, 202);
        let (st, _) = http_call(
            addr,
            "POST",
            "/v1/jobs/repair",
            Some("Bearer key-q"),
            Some(&job_req),
        )
        .await;
        assert_eq!(st, 429);

        handle.shutdown().await;
    }

    #[tokio::test]
    async fn server_ws_relay_echo_and_jwt_auth() {
        let tmp = TempDir::new().unwrap();
        let uds_dir = tmp.path().join("uds");
        std::fs::create_dir_all(&uds_dir).unwrap();
        let sock_path = uds_dir.join("tenant-ws.sock");
        let uds_listener = UnixListener::bind(&sock_path).unwrap();

        let uds_task = tokio::spawn(async move {
            if let Ok((mut s, _)) = uds_listener.accept().await {
                while let Ok(Some(payload)) = read_uds_frame(&mut s).await {
                    let mut out = b"echo:".to_vec();
                    out.extend_from_slice(&payload);
                    if write_uds_frame(&mut s, &out).await.is_err() {
                        break;
                    }
                }
            }
        });

        let (pkcs8, pubkey) = generate_ed25519_keypair_pkcs8().unwrap();
        let verifier = TokenVerifier::new().with_pinned_key("k1", pubkey).unwrap();
        let cfg = GatewayConfig {
            listen_addr: "127.0.0.1:0".parse().unwrap(),
            data_dir: tmp.path().join("data"),
            uds_dir,
            ..GatewayConfig::default()
        };
        let handle = spawn_gateway(cfg, verifier).await.unwrap();
        let addr = handle.local_addr;

        // Missing/invalid token rejected with 401
        let (st, _) = http_call(addr, "GET", "/ws", None, None).await;
        assert_eq!(st, 401);
        let (st, _) = http_call(addr, "GET", "/ws", Some("Bearer bad.jwt.tok"), None).await;
        assert_eq!(st, 401);

        // Valid Ed25519 JWT upgrades and relays binary WS <-> 4-byte LE UDS frames
        let now = now_unix_secs();
        let jwt = sign_ed25519_jwt(
            &pkcs8,
            "k1",
            &JwtClaims {
                iss: DEFAULT_EXPECTED_ISS.to_string(),
                aud: DEFAULT_EXPECTED_AUD.to_string(),
                sub: "tenant-ws".to_string(),
                uid: Some("u1".to_string()),
                did: Some("d1".to_string()),
                iat: now,
                exp: now + 300,
                jti: Some("j1".to_string()),
            },
        )
        .unwrap();

        let mut client = TcpStream::connect(addr).await.unwrap();
        let ws_key = STANDARD.encode(b"0123456789abcdef");
        let upgrade_req = format!(
            "GET /ws HTTP/1.1\r\nHost: {addr}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {ws_key}\r\nSec-WebSocket-Version: 13\r\nAuthorization: Bearer {jwt}\r\n\r\n"
        );
        client.write_all(upgrade_req.as_bytes()).await.unwrap();
        client.flush().await.unwrap();

        let mut resp_buf = Vec::new();
        let mut tmp_b = [0u8; 512];
        let hdr_end = loop {
            let n = client.read(&mut tmp_b).await.unwrap();
            assert!(n > 0);
            resp_buf.extend_from_slice(&tmp_b[..n]);
            if let Some(pos) = find_header_end(&resp_buf) {
                break pos;
            }
        };
        let head = std::str::from_utf8(&resp_buf[..hdr_end]).unwrap();
        assert!(head.starts_with("HTTP/1.1 101"), "unexpected response: {head}");

        // Send masked binary frame from client -> server -> UDS -> server -> client
        let msg = b"hello-golem-proto";
        let mask = [0x12u8, 0x34, 0x56, 0x78];
        let mut frame = vec![0x82u8, 0x80 | (msg.len() as u8)];
        frame.extend_from_slice(&mask);
        for (i, b) in msg.iter().enumerate() {
            frame.push(b ^ mask[i & 3]);
        }
        client.write_all(&frame).await.unwrap();
        client.flush().await.unwrap();

        let mut reader = Cursor::new(resp_buf[hdr_end + 4..].to_vec()).chain(client);
        let reply = read_ws_frame(&mut reader).await.unwrap().unwrap();
        assert_eq!(reply.opcode, 0x2);
        assert_eq!(reply.payload, b"echo:hello-golem-proto");

        uds_task.abort();
        handle.shutdown().await;
    }

    fn read_proc_rss_kb() -> Option<u64> {
        let statm = std::fs::read_to_string("/proc/self/statm").ok()?;
        let resident_pages: u64 = statm.split_whitespace().nth(1)?.parse().ok()?;
        Some(resident_pages * 4)
    }

    fn count_proc_open_fds() -> Option<usize> {
        std::fs::read_dir("/proc/self/fd").ok().map(|it| it.count())
    }

    #[test]
    fn t2_footprint_measurement() {
        let tmp = TempDir::new().unwrap();
        let home = MemHome::new();

        let rss_before_kb = read_proc_rss_kb().unwrap_or(0);
        let fds_before = count_proc_open_fds().unwrap_or(0);

        let t_cold_init = Instant::now();
        {
            let mut backend = AexBackend::open_homed(
                tmp.path().join("seed-store"),
                DynHome::new(home.clone()),
                tmp.path().join("seed-cache"),
                HomedOptions {
                    durability: StoreDurability::Flush,
                    cache_budget_bytes: None,
                },
                AexConfig {
                    max_open_shards: 8,
                    sync_on_write: false,
                },
            )
            .unwrap();
            backend
                .put_in_place(
                    &ShardId::Continuum,
                    &keys::core("identity"),
                    Prop::Text,
                    b"tenant-t2-seed",
                )
                .unwrap();
            backend.flush().unwrap();
        }
        let seed_ms = t_cold_init.elapsed().as_secs_f64() * 1000.0;

        let t_wake = Instant::now();
        let woken = AexBackend::open_homed(
            tmp.path().join("wake-store"),
            DynHome::new(home),
            tmp.path().join("wake-cache"),
            HomedOptions {
                durability: StoreDurability::Flush,
                cache_budget_bytes: None,
            },
            AexConfig {
                max_open_shards: 8,
                sync_on_write: false,
            },
        )
        .unwrap();
        let facts = woken
            .list_prefix(&ShardId::Continuum, "", usize::MAX)
            .unwrap();
        let wake_ms = t_wake.elapsed().as_secs_f64() * 1000.0;

        let rss_after_kb = read_proc_rss_kb().unwrap_or(0);
        let fds_after = count_proc_open_fds().unwrap_or(0);
        assert_eq!(facts.len(), 1);
        assert_eq!(facts[0].value, b"tenant-t2-seed");

        println!(
            "[T2_FOOTPRINT] rss_before_kb={} rss_after_kb={} rss_delta_kb={} fds_before={} fds_after={} fds_delta={} seed_ms={:.3} wake_ms={:.3} open_shards={}",
            rss_before_kb,
            rss_after_kb,
            rss_after_kb as i64 - rss_before_kb as i64,
            fds_before,
            fds_after,
            fds_after as isize - fds_before as isize,
            seed_ms,
            wake_ms,
            woken.open_shard_count()
        );
    }

    #[tokio::test]
    async fn webhook_rejects_tampered_hmac_and_deduplicates_deliveries() {
        let tmp = TempDir::new().unwrap();
        let secret = b"whsec_test_m4_secret".to_vec();
        let verifier = TokenVerifier::new();
        let cfg = GatewayConfig {
            listen_addr: "127.0.0.1:0".parse().unwrap(),
            data_dir: tmp.path().join("data"),
            uds_dir: tmp.path().join("uds"),
            github_webhook_secret: Some(secret.clone()),
            ..GatewayConfig::default()
        };
        let handle = spawn_gateway(cfg, verifier).await.unwrap();
        let addr = handle.local_addr;

        let payload = serde_json::to_vec(&serde_json::json!({
            "installation": { "id": 101 },
            "repository": { "full_name": "acme/ci-repo", "owner": { "login": "tenant-wh" } },
            "check_suite": {
                "id": 7001,
                "head_branch": "main",
                "head_sha": "deadbeef00112233",
                "conclusion": "failure"
            },
            "tenant_id": "tenant-wh",
            "repair_bundle": {
                "files": { "ok.py": "x = 1\n" },
                "oracle_cmd": "true",
                "language": "python"
            },
            "sync": false
        }))
        .unwrap();

        // Missing signature -> 401
        let (st, _) = http_call_with_headers(
            addr,
            "POST",
            "/v1/webhooks/github",
            &[("X-GitHub-Event", "check_suite")],
            Some(&payload),
        )
        .await;
        assert_eq!(st, 401);

        // Tampered HMAC -> 401
        let valid_sig = compute_github_hmac_sha256(&secret, &payload);
        let mut tampered_sig = valid_sig.clone();
        tampered_sig.pop();
        tampered_sig.push(if valid_sig.ends_with('0') { '1' } else { '0' });
        let (st, _) = http_call_with_headers(
            addr,
            "POST",
            "/v1/webhooks/github",
            &[
                ("X-GitHub-Event", "check_suite"),
                ("X-Hub-Signature-256", &tampered_sig),
            ],
            Some(&payload),
        )
        .await;
        assert_eq!(st, 401);

        // First valid delivery -> 202 queued
        let (st, b1) = http_call_with_headers(
            addr,
            "POST",
            "/v1/webhooks/github",
            &[
                ("X-GitHub-Event", "check_suite"),
                ("X-Hub-Signature-256", &valid_sig),
            ],
            Some(&payload),
        )
        .await;
        assert_eq!(st, 202);
        let j1: serde_json::Value = serde_json::from_slice(&b1).unwrap();
        let job_id_1 = j1["job_id"].as_str().unwrap().to_string();

        // Identical duplicate delivery -> 200 duplicate with same job_id
        let (st, b2) = http_call_with_headers(
            addr,
            "POST",
            "/v1/webhooks/github",
            &[
                ("X-GitHub-Event", "check_suite"),
                ("X-Hub-Signature-256", &valid_sig),
            ],
            Some(&payload),
        )
        .await;
        assert_eq!(st, 200);
        let j2: serde_json::Value = serde_json::from_slice(&b2).unwrap();
        assert_eq!(j2["status"], "duplicate");
        assert_eq!(j2["job_id"], job_id_1);

        // Non-failure conclusion is ignored (200)
        let success_payload = serde_json::to_vec(&serde_json::json!({
            "installation": { "id": 101 },
            "repository": { "full_name": "acme/ci-repo" },
            "workflow_run": {
                "id": 7002,
                "workflow_id": 7002,
                "head_branch": "main",
                "head_sha": "cafe000011112222",
                "conclusion": "success"
            },
            "tenant_id": "tenant-wh"
        }))
        .unwrap();
        let success_sig = compute_github_hmac_sha256(&secret, &success_payload);
        let (st, b3) = http_call_with_headers(
            addr,
            "POST",
            "/v1/webhooks/github",
            &[
                ("X-GitHub-Event", "workflow_run"),
                ("X-Hub-Signature-256", &success_sig),
            ],
            Some(&success_payload),
        )
        .await;
        assert_eq!(st, 200);
        let j3: serde_json::Value = serde_json::from_slice(&b3).unwrap();
        assert_eq!(j3["status"], "ignored");

        handle.shutdown().await;
    }

    #[tokio::test]
    async fn webhook_staging_e2e_repairs_failing_ci_and_produces_pr_comment_and_billing() {
        let tmp = TempDir::new().unwrap();
        let secret = b"whsec_staging_secret".to_vec();
        let mut verifier = TokenVerifier::new();
        verifier.add_api_key("key-staging", "tenant-staging");

        let cfg = GatewayConfig {
            listen_addr: "127.0.0.1:0".parse().unwrap(),
            data_dir: tmp.path().join("data"),
            uds_dir: tmp.path().join("uds"),
            github_webhook_secret: Some(secret.clone()),
            ..GatewayConfig::default()
        };
        let handle = spawn_gateway(cfg, verifier).await.unwrap();
        let addr = handle.local_addr;

        let payload = serde_json::to_vec(&serde_json::json!({
            "installation": { "id": 505 },
            "repository": { "full_name": "acme/python-ci", "owner": { "login": "acme" } },
            "workflow_run": {
                "id": 9901,
                "workflow_id": 44,
                "head_branch": "main",
                "head_sha": "abc12345fedcba9876",
                "conclusion": "failure"
            },
            "tenant_id": "tenant-staging",
            "sync": true,
            "repair_bundle": {
                "files": {
                    "calc.py": "def area(r):\n    return math.pi * r * r\n",
                    "test_calc.py": "from calc import area\n\ndef test_area():\n    assert round(area(1), 2) == 3.14\n"
                },
                "oracle_cmd": "pytest -q",
                "language": "python"
            }
        }))
        .unwrap();
        let sig = compute_github_hmac_sha256(&secret, &payload);

        let (st, resp_bytes) = http_call_with_headers(
            addr,
            "POST",
            "/v1/webhooks/github",
            &[
                ("X-GitHub-Event", "workflow_run"),
                ("X-Hub-Signature-256", &sig),
            ],
            Some(&payload),
        )
        .await;
        assert_eq!(st, 200);
        let resp: serde_json::Value = serde_json::from_slice(&resp_bytes).unwrap();
        assert_eq!(resp["status"], "passed");

        let job: JobRecord = serde_json::from_value(resp["job"].clone()).unwrap();
        let receipt = job.cegar_receipt.as_ref().unwrap();
        assert!(receipt.passed);
        assert!(receipt.verify_hash());
        assert!(receipt.zero_token_rescued);

        let proposal: PrProposal =
            serde_json::from_value(resp["pr_proposal"].clone()).unwrap();
        assert_eq!(proposal.branch, "xenosynthesis/fix-abc12345");
        assert_eq!(proposal.receipt_hash, receipt.receipt_hash);
        assert!(proposal.comment_markdown.contains(&receipt.receipt_hash));
        assert!(proposal.comment_markdown.contains("zero_token"));

        // Verify billing summary + stripe meter events via GET /v1/billing/:tenant_id
        let (st, bill_bytes) = http_call(
            addr,
            "GET",
            "/v1/billing/tenant-staging",
            Some("Bearer key-staging"),
            None,
        )
        .await;
        assert_eq!(st, 200);
        let bill: serde_json::Value = serde_json::from_slice(&bill_bytes).unwrap();
        assert_eq!(bill["summary"]["verified_green_fixes"], 1);
        assert_eq!(bill["summary"]["zero_token_fixes"], 1);
        assert_eq!(bill["stripe_meter_events"].as_array().unwrap().len(), 1);

        handle.shutdown().await;
    }

    #[tokio::test]
    async fn tenant_export_and_cryptographic_delete_removes_artifacts_and_blocks_tokens() {
        let tmp = TempDir::new().unwrap();
        let (pkcs8, pubkey) = generate_ed25519_keypair_pkcs8().unwrap();
        let mut verifier = TokenVerifier::new().with_pinned_key("k1", pubkey).unwrap();
        verifier.add_api_key("key-t5", "tenant-t5");

        let data_dir = tmp.path().join("data");
        let cfg = GatewayConfig {
            listen_addr: "127.0.0.1:0".parse().unwrap(),
            data_dir: data_dir.clone(),
            uds_dir: tmp.path().join("uds"),
            ..GatewayConfig::default()
        };
        let handle = spawn_gateway(cfg, verifier).await.unwrap();
        let addr = handle.local_addr;

        // Run a passing repair job for tenant-t5
        let job_req = serde_json::to_vec(&serde_json::json!({
            "files": {
                "calc.py": "def area(r):\n    return math.pi * r * r\n",
                "test_calc.py": "from calc import area\n\ndef test_area():\n    assert round(area(1), 2) == 3.14\n"
            },
            "oracle_cmd": "pytest -q",
            "language": "python"
        }))
        .unwrap();
        let (st, qb) = http_call(
            addr,
            "POST",
            "/v1/jobs/repair",
            Some("Bearer key-t5"),
            Some(&job_req),
        )
        .await;
        assert_eq!(st, 202);
        let qv: serde_json::Value = serde_json::from_slice(&qb).unwrap();
        let job_id = qv["job_id"].as_str().unwrap().to_string();

        for _ in 0..100 {
            let (st, jb) = http_call(
                addr,
                "GET",
                &format!("/v1/jobs/{job_id}"),
                Some("Bearer key-t5"),
                None,
            )
            .await;
            assert_eq!(st, 200);
            let rec: JobRecord = serde_json::from_slice(&jb).unwrap();
            if rec.status != "queued" && rec.status != "running" {
                assert_eq!(rec.status, "passed");
                break;
            }
            tokio::time::sleep(Duration::from_millis(40)).await;
        }

        // Seed an aeXistence artifact under tenant-t5/aexistence/
        let aex_file = data_dir
            .join("tenants")
            .join("tenant-t5")
            .join("aexistence")
            .join("history.aex");
        std::fs::write(&aex_file, b"sensitive-tenant-t5-memory-payload").unwrap();

        // Export bundle
        let (st, exp_bytes) = http_call(
            addr,
            "GET",
            "/v1/tenants/tenant-t5/export",
            Some("Bearer key-t5"),
            None,
        )
        .await;
        assert_eq!(st, 200);
        let bundle: TenantExportBundle = serde_json::from_slice(&exp_bytes).unwrap();
        assert_eq!(bundle.tenant_id, "tenant-t5");
        assert_eq!(bundle.jobs.len(), 1);
        assert_eq!(bundle.billing.verified_green_fixes, 1);
        assert!(bundle.aexistence_files.iter().any(|f| f.contains("history.aex")));

        // Delete tenant (cryptographic shred + purge)
        let (st, del_bytes) = http_call(
            addr,
            "DELETE",
            "/v1/tenants/tenant-t5",
            Some("Bearer key-t5"),
            None,
        )
        .await;
        assert_eq!(st, 200);
        let receipt: DeletionReceipt = serde_json::from_slice(&del_bytes).unwrap();
        assert_eq!(receipt.tenant_id, "tenant-t5");
        assert!(receipt.files_shredded >= 2);
        assert!(receipt.bytes_zeroed > 0);
        assert_eq!(receipt.jobs_purged, 1);
        assert!(!data_dir.join("tenants").join("tenant-t5").exists());

        // Subsequent API-key requests -> 403 {"error":"tenant_deleted"}
        let (st, err_bytes) = http_call(
            addr,
            "GET",
            "/v1/usage/tenant-t5",
            Some("Bearer key-t5"),
            None,
        )
        .await;
        assert_eq!(st, 403);
        let ev: serde_json::Value = serde_json::from_slice(&err_bytes).unwrap();
        assert_eq!(ev["error"], "tenant_deleted");

        // Subsequent Ed25519 JWT requests -> 403 {"error":"tenant_deleted"}
        let now = now_unix_secs();
        let jwt = sign_ed25519_jwt(
            &pkcs8,
            "k1",
            &JwtClaims {
                iss: DEFAULT_EXPECTED_ISS.to_string(),
                aud: DEFAULT_EXPECTED_AUD.to_string(),
                sub: "tenant-t5".to_string(),
                uid: Some("u-t5".to_string()),
                did: Some("d-t5".to_string()),
                iat: now,
                exp: now + 300,
                jti: Some("jti-t5".to_string()),
            },
        )
        .unwrap();
        let (st, err_jwt_bytes) = http_call(
            addr,
            "GET",
            "/v1/billing/tenant-t5",
            Some(&format!("Bearer {jwt}")),
            None,
        )
        .await;
        assert_eq!(st, 403);
        let ev_jwt: serde_json::Value = serde_json::from_slice(&err_jwt_bytes).unwrap();
        assert_eq!(ev_jwt["error"], "tenant_deleted");

        // WebSocket upgrade for deleted tenant -> 403 {"error":"tenant_deleted"}
        let (st, ws_err) = http_call(
            addr,
            "GET",
            "/ws",
            Some(&format!("Bearer {jwt}")),
            None,
        )
        .await;
        assert_eq!(st, 403);
        let ev_ws: serde_json::Value = serde_json::from_slice(&ws_err).unwrap();
        assert_eq!(ev_ws["error"], "tenant_deleted");

        handle.shutdown().await;
    }

    #[tokio::test]
    async fn multi_tenant_burst_load_test() {
        let tmp = TempDir::new().unwrap();
        let mut verifier = TokenVerifier::new();
        let tenants = ["burst-t0", "burst-t1", "burst-t2", "burst-t3"];
        for t in &tenants {
            verifier.add_api_key(&format!("key-{t}"), *t);
        }

        let cfg = GatewayConfig {
            listen_addr: "127.0.0.1:0".parse().unwrap(),
            data_dir: tmp.path().join("data"),
            uds_dir: tmp.path().join("uds"),
            default_quota: TenantQuota {
                max_concurrent_jobs: 4,
                max_daily_jobs: 50,
                max_job_tokens: 100_000,
                max_job_wall_ms: 30_000,
            },
            ..GatewayConfig::default()
        };
        let handle = spawn_gateway(cfg, verifier).await.unwrap();
        let addr = handle.local_addr;

        // 4 tenants x 3 concurrent sandboxed repair jobs = 12 jobs
        let mut tasks = Vec::new();
        for (ti, tenant_id) in tenants.iter().enumerate() {
            for ji in 0..3usize {
                let t_name = (*tenant_id).to_string();
                let auth = format!("Bearer key-{t_name}");
                let mod_name = format!("calc_{ti}_{ji}");
                let test_name = format!("test_{ti}_{ji}");
                let payload = serde_json::to_vec(&serde_json::json!({
                    "files": {
                        format!("{mod_name}.py"): "def area(r):\n    return math.pi * r * r\n",
                        format!("{test_name}.py"): format!("from {mod_name} import area\n\ndef test_area():\n    assert round(area(1), 2) == 3.14\n")
                    },
                    "oracle_cmd": format!("pytest -q {test_name}.py"),
                    "language": "python"
                }))
                .unwrap();

                tasks.push(tokio::spawn(async move {
                    let started = Instant::now();
                    let (st, qb) = http_call(
                        addr,
                        "POST",
                        "/v1/jobs/repair",
                        Some(&auth),
                        Some(&payload),
                    )
                    .await;
                    assert_eq!(st, 202, "submit failed for {t_name}/{ji}");
                    let qv: serde_json::Value = serde_json::from_slice(&qb).unwrap();
                    let job_id = qv["job_id"].as_str().unwrap().to_string();

                    let mut final_rec: Option<JobRecord> = None;
                    for _ in 0..600 {
                        let (st, jb) = http_call(
                            addr,
                            "GET",
                            &format!("/v1/jobs/{job_id}"),
                            Some(&auth),
                            None,
                        )
                        .await;
                        assert_eq!(st, 200);
                        let rec: JobRecord = serde_json::from_slice(&jb).unwrap();
                        if rec.status != "queued" && rec.status != "running" {
                            final_rec = Some(rec);
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(25)).await;
                    }
                    let rec = final_rec.expect("burst repair job timed out");
                    let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
                    (t_name, mod_name, rec, elapsed_ms)
                }));
            }
        }

        let mut latencies_ms = Vec::with_capacity(12);
        let mut receipts_by_tenant: BTreeMap<String, Vec<agd_runtime::cegar::CegarReceipt>> =
            BTreeMap::new();
        let mut sample_jobs: Vec<(String, String)> = Vec::new();

        for task in tasks {
            let (tenant_id, mod_name, rec, ms) = task.await.unwrap();
            assert_eq!(rec.status, "passed", "job failed: {:?}", rec.error);
            assert_eq!(rec.tenant_id, tenant_id);
            assert!(rec.patched_files.contains_key(&format!("{mod_name}.py")));
            assert_eq!(rec.patched_files.len(), 2);
            let receipt = rec.cegar_receipt.unwrap();
            assert!(receipt.verify_hash());
            receipts_by_tenant
                .entry(tenant_id.clone())
                .or_default()
                .push(receipt);
            sample_jobs.push((tenant_id, rec.job_id));
            latencies_ms.push(ms);
        }
        assert_eq!(latencies_ms.len(), 12);

        // Zero cross-tenant leakage & exact billing reconciliation per tenant
        for (idx, t) in tenants.iter().enumerate() {
            let other = tenants[(idx + 1) % tenants.len()];
            let other_job = &sample_jobs
                .iter()
                .find(|(owner, _)| owner == other)
                .unwrap()
                .1;
            let (st, _) = http_call(
                addr,
                "GET",
                &format!("/v1/jobs/{other_job}"),
                Some(&format!("Bearer key-{t}")),
                None,
            )
            .await;
            assert_eq!(st, 403);

            let receipts = &receipts_by_tenant[*t];
            assert_eq!(receipts.len(), 3);
            handle
                .state
                .billing
                .reconcile_against_receipts(t, receipts)
                .unwrap();

            let (st, bill_bytes) = http_call(
                addr,
                "GET",
                &format!("/v1/billing/{t}"),
                Some(&format!("Bearer key-{t}")),
                None,
            )
            .await;
            assert_eq!(st, 200);
            let bill: serde_json::Value = serde_json::from_slice(&bill_bytes).unwrap();
            assert_eq!(bill["summary"]["verified_green_fixes"], 3);
            assert_eq!(bill["stripe_meter_events"].as_array().unwrap().len(), 3);
        }

        latencies_ms.sort_by(|a, b| a.total_cmp(b));
        let p50 = latencies_ms[latencies_ms.len() / 2];
        let p95_idx = ((latencies_ms.len() as f64) * 0.95).ceil() as usize - 1;
        let p95 = latencies_ms[p95_idx.min(latencies_ms.len() - 1)];
        let max = *latencies_ms.last().unwrap();
        println!(
            "[MULTI_TENANT_BURST] jobs=12 tenants=4 passed=12 p50_ms={p50:.2} p95_ms={p95:.2} max_ms={max:.2}"
        );

        handle.shutdown().await;
    }

    #[tokio::test]
    async fn shared_read_pool_serves_multiple_tenants_blocks_writes_and_survives_tenant_deletion() {
        let data_dir = tempfile::tempdir().unwrap();
        let uds_dir = tempfile::tempdir().unwrap();
        let shared_dir = tempfile::tempdir().unwrap();

        let mut curator = agd_aex::SharedPoolCurator::open_local(shared_dir.path()).unwrap();
        let motif_bytes = br#"{"rule":"1..=65535"}"#;
        let jepa_bytes = br#"{"d_lat":6,"version":1}"#;
        curator
            .publish(
                "public_motifs",
                "port_range",
                agd_core::schema::Prop::Json,
                motif_bytes,
            )
            .unwrap();
        curator
            .publish(
                "public_jepa",
                "model/latest",
                agd_core::schema::Prop::Json,
                jepa_bytes,
            )
            .unwrap();
        let expected_motif_hash = blake3::hash(motif_bytes).to_hex().to_string();
        let expected_jepa_hash = blake3::hash(jepa_bytes).to_hex().to_string();

        let mut verifier = TokenVerifier::new();
        verifier.add_api_key("key-a", "tenant-a");
        verifier.add_api_key("key-b", "tenant-b");

        let config = GatewayConfig {
            listen_addr: "127.0.0.1:0".parse().unwrap(),
            data_dir: data_dir.path().to_path_buf(),
            uds_dir: uds_dir.path().to_path_buf(),
            shared_pool_dir: Some(shared_dir.path().to_path_buf()),
            ..GatewayConfig::default()
        };
        let handle = spawn_gateway(config, verifier).await.unwrap();
        let addr = handle.local_addr;

        for key in ["Bearer key-a", "Bearer key-b"] {
            let (st, body) = http_call(
                addr,
                "GET",
                "/v1/shared/public_motifs/port_range",
                Some(key),
                None,
            )
            .await;
            assert_eq!(st, 200);
            let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(v["source"], "shared_read_pool");
            assert_eq!(v["blake3"], expected_motif_hash);

            let (st, body) = http_call(
                addr,
                "GET",
                "/v1/shared/public_jepa/model/latest",
                Some(key),
                None,
            )
            .await;
            assert_eq!(st, 200);
            let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(v["source"], "shared_read_pool");
            assert_eq!(v["blake3"], expected_jepa_hash);
        }

        // Write attempts by tenants are strictly refused with 405 Method Not Allowed.
        let (st, _) = http_call(
            addr,
            "POST",
            "/v1/shared/public_motifs/poison",
            Some("Bearer key-a"),
            Some(br#"{"evil":true}"#),
        )
        .await;
        assert_eq!(st, 405);

        // Path traversal is refused.
        let (st, _) = http_call(
            addr,
            "GET",
            "/v1/shared/public_motifs/../secret",
            Some("Bearer key-a"),
            None,
        )
        .await;
        assert_eq!(st, 400);

        // Tenant A T5 deletion blocks Tenant A while Tenant B keeps reading the intact shared pool.
        let (st, _) = http_call(
            addr,
            "DELETE",
            "/v1/tenants/tenant-a",
            Some("Bearer key-a"),
            None,
        )
        .await;
        assert_eq!(st, 200);

        let (st, _) = http_call(
            addr,
            "GET",
            "/v1/shared/public_motifs/port_range",
            Some("Bearer key-a"),
            None,
        )
        .await;
        assert_eq!(st, 403);

        let (st, body) = http_call(
            addr,
            "GET",
            "/v1/shared/public_motifs/port_range",
            Some("Bearer key-b"),
            None,
        )
        .await;
        assert_eq!(st, 200);
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["blake3"], expected_motif_hash);

        handle.shutdown().await;
    }

    async fn http_call_raw(
        addr: SocketAddr,
        method: &str,
        path: &str,
        auth: Option<&str>,
        body: Option<&[u8]>,
    ) -> (u16, BTreeMap<String, String>, Vec<u8>) {
        let mut s = TcpStream::connect(addr).await.unwrap();
        let b = body.unwrap_or(&[]);
        let auth_hdr = match auth {
            Some(a) => format!("Authorization: {a}\r\n"),
            None => String::new(),
        };
        let req = format!(
            "{method} {path} HTTP/1.1\r\nHost: {addr}\r\n{auth_hdr}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            b.len()
        );
        s.write_all(req.as_bytes()).await.unwrap();
        s.write_all(b).await.unwrap();
        s.flush().await.unwrap();
        let mut raw = Vec::new();
        s.read_to_end(&mut raw).await.unwrap();
        let split = find_header_end(&raw).unwrap();
        let hdr_str = std::str::from_utf8(&raw[..split]).unwrap();
        let status = hdr_str
            .lines()
            .next()
            .unwrap()
            .split_whitespace()
            .nth(1)
            .unwrap()
            .parse::<u16>()
            .unwrap();
        let mut hdrs = BTreeMap::new();
        for line in hdr_str.lines().skip(1) {
            if let Some((k, v)) = line.split_once(':') {
                hdrs.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
            }
        }
        (status, hdrs, raw[split + 4..].to_vec())
    }

    fn dir_contains_bytes(root: &std::path::Path, needle: &[u8]) -> bool {
        if !root.exists() {
            return false;
        }
        let Ok(entries) = std::fs::read_dir(root) else {
            return false;
        };
        for entry in entries.flatten() {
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

    #[tokio::test]
    async fn zdr_openai_proxy_e2e_turn0_json_and_sse_with_zero_disk_persistence() {
        let data_dir = tempfile::tempdir().unwrap();
        let uds_dir = tempfile::tempdir().unwrap();
        let mut verifier = TokenVerifier::new();
        verifier.add_api_key("key-zdr", "tenant-zdr");

        let config = GatewayConfig {
            listen_addr: "127.0.0.1:0".parse().unwrap(),
            data_dir: data_dir.path().to_path_buf(),
            uds_dir: uds_dir.path().to_path_buf(),
            ..GatewayConfig::default()
        };
        let handle = spawn_gateway(config, verifier).await.unwrap();
        let addr = handle.local_addr;

        // 1. GET /v1/models
        let (st, hdrs, body) =
            http_call_raw(addr, "GET", "/v1/models", Some("Bearer key-zdr"), None).await;
        assert_eq!(st, 200);
        assert_eq!(hdrs.get("x-agd-zdr").map(String::as_str), Some("enforced"));
        assert_eq!(
            hdrs.get("x-agd-training").map(String::as_str),
            Some("disabled")
        );
        let models: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(models["object"], "list");
        assert_eq!(models["data"][0]["zdr"], true);
        assert_eq!(models["data"][0]["training"], false);

        // 2. Non-streaming Turn-0 synthesis at 0 upstream tokens
        let req_json = serde_json::json!({
            "model": "qwen4-35b-a3b",
            "stream": false,
            "messages": [{
                "role": "user",
                "content": "// CANARY_ZDR_TURN0_7741\n#[test] fn t_gcd() { assert_eq!(gcd(12, 18), 6); assert_eq!(gcd(7, 5), 1); assert_eq!(gcd(0, 9), 9); }"
            }]
        });
        let (st, hdrs, body) = http_call_raw(
            addr,
            "POST",
            "/v1/chat/completions",
            Some("Bearer key-zdr"),
            Some(&serde_json::to_vec(&req_json).unwrap()),
        )
        .await;
        assert_eq!(st, 200);
        assert_eq!(hdrs.get("x-agd-zdr").map(String::as_str), Some("enforced"));
        assert_eq!(
            hdrs.get("x-agd-training").map(String::as_str),
            Some("disabled")
        );
        assert_eq!(
            hdrs.get("x-agd-zero-token-hit").map(String::as_str),
            Some("true")
        );
        let resp: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert!(
            resp["choices"][0]["message"]["content"]
                .as_str()
                .unwrap()
                .contains("pub fn gcd")
        );

        // 3. Streaming SSE Turn-0 synthesis
        let mut req_sse = req_json.clone();
        req_sse["stream"] = serde_json::json!(true);
        let (st, hdrs, body) = http_call_raw(
            addr,
            "POST",
            "/v1/chat/completions",
            Some("Bearer key-zdr"),
            Some(&serde_json::to_vec(&req_sse).unwrap()),
        )
        .await;
        assert_eq!(st, 200);
        assert_eq!(
            hdrs.get("content-type").map(String::as_str),
            Some("text/event-stream")
        );
        let sse_txt = String::from_utf8_lossy(&body);
        assert!(sse_txt.contains("pub fn gcd") && sse_txt.contains("data: [DONE]"));

        // Verify content-free meter incremented and zero prompt bytes hit disk.
        let meter = handle.state.zdr_meter.summarize("tenant-zdr");
        assert_eq!(meter.requests_total, 2);
        assert_eq!(meter.zero_token_hits, 2);
        assert!(!dir_contains_bytes(data_dir.path(), b"CANARY_ZDR_TURN0_7741"));

        handle.shutdown().await;
    }

    #[tokio::test]
    async fn zdr_openai_proxy_forwards_escalates_truncation_and_zero_canary_on_disk() {
        let data_dir = tempfile::tempdir().unwrap();
        let uds_dir = tempfile::tempdir().unwrap();

        // Mock upstream OpenAI server returning finish_reason="length" on call 1, "stop" on call 2.
        let upstream_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let upstream_addr = upstream_listener.local_addr().unwrap();
        let call_count = Arc::new(AtomicU64::new(0));
        let saw_zdr_prefs = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let cc_clone = Arc::clone(&call_count);
        let zdr_clone = Arc::clone(&saw_zdr_prefs);
        let mock_task = tokio::spawn(async move {
            for _ in 0..2 {
                let (mut s, _) = upstream_listener.accept().await.unwrap();
                let req = read_http_request(&mut s).await.unwrap().unwrap();
                let body_v: serde_json::Value = serde_json::from_slice(&req.body).unwrap();
                if body_v.pointer("/provider/data_collection") == Some(&serde_json::json!("deny"))
                    && body_v.pointer("/provider/zdr") == Some(&serde_json::json!(true))
                {
                    zdr_clone.store(true, Ordering::Relaxed);
                }
                let n = cc_clone.fetch_add(1, Ordering::Relaxed);
                let payload = if n == 0 {
                    serde_json::json!({
                        "id": "u1",
                        "object": "chat.completion",
                        "model": "qwen4-35b-a3b",
                        "choices": [{ "index": 0, "message": { "role": "assistant", "content": "half..." }, "finish_reason": "length" }],
                        "usage": { "prompt_tokens": 20, "completion_tokens": 1024 }
                    })
                } else {
                    assert!(body_v["max_tokens"].as_u64().unwrap() >= 2048);
                    serde_json::json!({
                        "id": "u2",
                        "object": "chat.completion",
                        "model": "qwen4-35b-a3b",
                        "choices": [{ "index": 0, "message": { "role": "assistant", "content": "complete answer" }, "finish_reason": "stop" }],
                        "usage": { "prompt_tokens": 25, "completion_tokens": 42 }
                    })
                };
                let b = serde_json::to_vec(&payload).unwrap();
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    b.len()
                );
                s.write_all(head.as_bytes()).await.unwrap();
                s.write_all(&b).await.unwrap();
                s.flush().await.unwrap();
            }
        });

        let mut verifier = TokenVerifier::new();
        verifier.add_api_key("key-fwd", "tenant-fwd");
        let config = GatewayConfig {
            listen_addr: "127.0.0.1:0".parse().unwrap(),
            data_dir: data_dir.path().to_path_buf(),
            uds_dir: uds_dir.path().to_path_buf(),
            upstream_openai: crate::openai_proxy::UpstreamOpenAiConfig {
                endpoint_url: Some(format!("http://{upstream_addr}/v1/chat/completions")),
                allow_loopback: true,
                inject_zdr_provider_prefs: true,
                enable_truncation_escalation: true,
                ..crate::openai_proxy::UpstreamOpenAiConfig::default()
            },
            ..GatewayConfig::default()
        };
        let handle = spawn_gateway(config, verifier).await.unwrap();
        let addr = handle.local_addr;

        let mut noisy = String::new();
        for i in 0..80 {
            noisy.push_str(&format!("   Compiling crate-{i} v1.0.0\n"));
        }
        noisy.push_str("error[E0425]: cannot find value `x`\n");
        let req_json = serde_json::json!({
            "model": "qwen4-35b-a3b",
            "max_tokens": 1024,
            "messages": [
                { "role": "system", "content": "CANARY_ZDR_SECRET_9917 system" },
                { "role": "tool", "content": noisy },
                { "role": "user", "content": "Explain CANARY_ZDR_SECRET_9917 error briefly" }
            ]
        });
        let (st, hdrs, body) = http_call_raw(
            addr,
            "POST",
            "/v1/chat/completions",
            Some("Bearer key-fwd"),
            Some(&serde_json::to_vec(&req_json).unwrap()),
        )
        .await;
        mock_task.await.unwrap();

        assert_eq!(st, 200);
        assert!(saw_zdr_prefs.load(Ordering::Relaxed));
        assert_eq!(call_count.load(Ordering::Relaxed), 2);
        assert_eq!(
            hdrs.get("x-agd-route").map(String::as_str),
            Some("standard")
        );
        let saved: u64 = hdrs["x-agd-tokens-saved"].parse().unwrap();
        assert!(saved > 100, "expected compaction savings, got {saved}");
        let resp: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(resp["choices"][0]["message"]["content"], "complete answer");

        // Zero bytes of canary prompt ever touched disk!
        assert!(!dir_contains_bytes(data_dir.path(), b"CANARY_ZDR_SECRET_9917"));

        let meter = handle.state.zdr_meter.summarize("tenant-fwd");
        assert_eq!(meter.truncation_escalations, 1);
        assert_eq!(meter.requests_total, 1);

        handle.shutdown().await;
    }

    #[tokio::test]
    async fn zdr_openai_proxy_enforces_ssrf_guard_and_blocks_deleted_tenants() {
        let data_dir = tempfile::tempdir().unwrap();
        let uds_dir = tempfile::tempdir().unwrap();
        let mut verifier = TokenVerifier::new();
        verifier.add_api_key("key-s", "tenant-s");

        // Loopback upstream blocked when allow_loopback == false.
        let config = GatewayConfig {
            listen_addr: "127.0.0.1:0".parse().unwrap(),
            data_dir: data_dir.path().to_path_buf(),
            uds_dir: uds_dir.path().to_path_buf(),
            upstream_openai: crate::openai_proxy::UpstreamOpenAiConfig {
                endpoint_url: Some("http://127.0.0.1:8080/v1/chat/completions".to_string()),
                allow_loopback: false,
                ..crate::openai_proxy::UpstreamOpenAiConfig::default()
            },
            ..GatewayConfig::default()
        };
        let handle = spawn_gateway(config, verifier).await.unwrap();
        let addr = handle.local_addr;

        let req_json = serde_json::json!({
            "messages": [{ "role": "user", "content": "hello" }]
        });
        let (st, _) = http_call(
            addr,
            "POST",
            "/v1/chat/completions",
            Some("Bearer key-s"),
            Some(&serde_json::to_vec(&req_json).unwrap()),
        )
        .await;
        assert_eq!(st, 403);

        // Deleted tenant blocked on both /v1/models and /v1/chat/completions.
        let (st, _) = http_call(
            addr,
            "DELETE",
            "/v1/tenants/tenant-s",
            Some("Bearer key-s"),
            None,
        )
        .await;
        assert_eq!(st, 200);
        let (st, _) = http_call(addr, "GET", "/v1/models", Some("Bearer key-s"), None).await;
        assert_eq!(st, 403);
        let (st, _) = http_call(
            addr,
            "POST",
            "/v1/chat/completions",
            Some("Bearer key-s"),
            Some(&serde_json::to_vec(&req_json).unwrap()),
        )
        .await;
        assert_eq!(st, 403);

        handle.shutdown().await;

        // Metadata IP always rejected even when allow_loopback == true.
        let meta_cfg = crate::openai_proxy::UpstreamOpenAiConfig {
            endpoint_url: Some("http://169.254.169.254/latest/meta-data/".to_string()),
            allow_loopback: true,
            ..crate::openai_proxy::UpstreamOpenAiConfig::default()
        };
        let err = crate::openai_proxy::handle_chat_completion(
            &serde_json::to_vec(&req_json).unwrap(),
            &meta_cfg,
            crate::openai_proxy::PrivacyPolicy::strict_zdr(),
            crate::openai_proxy::ProxyRequestMeta::default(),
        )
        .await;
        assert!(matches!(
            err,
            Err(crate::openai_proxy::ProxyError::EgressBlocked(_))
        ));
    }

    #[tokio::test]
    async fn zdr_openai_proxy_streams_sse_chunks_in_real_time_before_upstream_finishes() {
        let data_dir = tempfile::tempdir().unwrap();
        let uds_dir = tempfile::tempdir().unwrap();

        let upstream_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let upstream_addr = upstream_listener.local_addr().unwrap();
        let mock_task = tokio::spawn(async move {
            let (mut s, _) = upstream_listener.accept().await.unwrap();
            let req = read_http_request(&mut s).await.unwrap().unwrap();
            let body_v: serde_json::Value = serde_json::from_slice(&req.body).unwrap();
            assert_eq!(body_v["stream"], serde_json::json!(true));

            let chunk1_payload = b"data: {\"id\":\"sse1\",\"choices\":[{\"delta\":{\"content\":\"hello \"}}]}\n\n";
            let chunk1_frame = format!("{:x}\r\n", chunk1_payload.len());
            let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n";
            s.write_all(head.as_bytes()).await.unwrap();
            s.write_all(chunk1_frame.as_bytes()).await.unwrap();
            s.write_all(chunk1_payload).await.unwrap();
            s.write_all(b"\r\n").await.unwrap();
            s.flush().await.unwrap();

            tokio::time::sleep(Duration::from_millis(250)).await;

            let chunk2_payload = b"data: {\"id\":\"sse1\",\"choices\":[{\"delta\":{\"content\":\"world\"},\"finish_reason\":\"stop\"}]}\n\ndata: {\"id\":\"sse1\",\"choices\":[],\"usage\":{\"prompt_tokens\":120,\"prompt_tokens_details\":{\"cached_tokens\":80},\"completion_tokens\":25}}\n\ndata: [DONE]\n\n";
            let chunk2_frame = format!("{:x}\r\n", chunk2_payload.len());
            s.write_all(chunk2_frame.as_bytes()).await.unwrap();
            s.write_all(chunk2_payload).await.unwrap();
            s.write_all(b"\r\n0\r\n\r\n").await.unwrap();
            s.flush().await.unwrap();
        });

        let mut verifier = TokenVerifier::new();
        verifier.add_api_key("key-sse", "tenant-sse");
        let config = GatewayConfig {
            listen_addr: "127.0.0.1:0".parse().unwrap(),
            data_dir: data_dir.path().to_path_buf(),
            uds_dir: uds_dir.path().to_path_buf(),
            upstream_openai: crate::openai_proxy::UpstreamOpenAiConfig {
                endpoint_url: Some(format!("http://{upstream_addr}/v1/chat/completions")),
                allow_loopback: true,
                inject_zdr_provider_prefs: true,
                ..crate::openai_proxy::UpstreamOpenAiConfig::default()
            },
            ..GatewayConfig::default()
        };
        let handle = spawn_gateway(config, verifier).await.unwrap();
        let addr = handle.local_addr;

        let req_bytes = serde_json::to_vec(&serde_json::json!({
            "model": "qwen4-35b-a3b",
            "stream": true,
            "messages": [
                { "role": "user", "content": "CANARY_SSE_REALTIME_5512 hello world" }
            ]
        }))
        .unwrap();

        let mut client = TcpStream::connect(addr).await.unwrap();
        let http_req = format!(
            "POST /v1/chat/completions HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer key-sse\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            req_bytes.len()
        );
        let t0 = std::time::Instant::now();
        client.write_all(http_req.as_bytes()).await.unwrap();
        client.write_all(&req_bytes).await.unwrap();
        client.flush().await.unwrap();

        let mut raw = Vec::new();
        let mut tmp = [0u8; 4096];
        let measured_ttft_ms = loop {
            let n = client.read(&mut tmp).await.unwrap();
            assert!(n > 0, "unexpected EOF before chunk 1 arrived");
            raw.extend_from_slice(&tmp[..n]);
            if let Some(split) = find_header_end(&raw) {
                let body_so_far = String::from_utf8_lossy(&raw[split + 4..]);
                if body_so_far.contains("\"content\":\"hello \"") {
                    break t0.elapsed().as_millis();
                }
            }
        };
        eprintln!("measured_sse_ttft_ms={measured_ttft_ms}");
        assert!(
            measured_ttft_ms < 150,
            "chunk 1 took {measured_ttft_ms} ms (>= 150 ms), indicating buffering instead of real-time SSE streaming"
        );

        // Read the remaining stream (chunk 2 + [DONE]).
        client.read_to_end(&mut raw).await.unwrap();
        let split = find_header_end(&raw).unwrap();
        let hdr_str = std::str::from_utf8(&raw[..split]).unwrap();
        assert!(hdr_str.starts_with("HTTP/1.1 200 OK"), "{hdr_str}");
        let hdr_lower = hdr_str.to_ascii_lowercase();
        assert!(hdr_lower.contains("content-type: text/event-stream"), "{hdr_str}");
        assert!(hdr_lower.contains("cache-control: no-cache"), "{hdr_str}");
        assert!(hdr_lower.contains("x-agd-route: standard"), "{hdr_str}");
        assert!(hdr_lower.contains("x-agd-model: qwen4-35b-a3b"), "{hdr_str}");
        assert!(hdr_lower.contains("x-agd-zdr: enforced"), "{hdr_str}");

        let body_str = String::from_utf8_lossy(&raw[split + 4..]);
        assert!(body_str.contains("\"content\":\"hello \""), "{body_str}");
        assert!(body_str.contains("\"content\":\"world\""), "{body_str}");
        assert!(body_str.contains("data: [DONE]"), "{body_str}");
        assert!(!dir_contains_bytes(data_dir.path(), b"CANARY_SSE_REALTIME_5512"));

        // Allow spawned SSE usage scanner to flush delta into ZdrMeterLedger.
        let mut meter = handle.state.zdr_meter.summarize("tenant-sse");
        for _ in 0..20 {
            if meter.prompt_tokens == 120 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
            meter = handle.state.zdr_meter.summarize("tenant-sse");
        }
        assert_eq!(meter.requests_total, 1);
        assert_eq!(meter.prompt_tokens, 120);
        assert_eq!(meter.cached_prompt_tokens, 80);
        assert_eq!(meter.completion_tokens, 25);

        mock_task.await.unwrap();
        handle.shutdown().await;
    }

    #[tokio::test]
    async fn zdr_openai_proxy_auto_tiering_and_models_list_emit_x_agd_model() {
        let data_dir = tempfile::tempdir().unwrap();
        let uds_dir = tempfile::tempdir().unwrap();

        let upstream_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let upstream_addr = upstream_listener.local_addr().unwrap();
        let mock_task = tokio::spawn(async move {
            let (mut s, _) = upstream_listener.accept().await.unwrap();
            let req = read_http_request(&mut s).await.unwrap().unwrap();
            let body_v: serde_json::Value = serde_json::from_slice(&req.body).unwrap();
            assert_eq!(body_v["model"], serde_json::json!("gpt-4.1-mini"));
            let cache_key = body_v["prompt_cache_key"].as_str().unwrap_or("");
            assert!(cache_key.starts_with("agd-") && cache_key.len() <= 64, "{cache_key}");
            let payload = serde_json::json!({
                "id": "m1",
                "object": "chat.completion",
                "model": "gpt-4.1-mini",
                "choices": [{ "index": 0, "message": { "role": "assistant", "content": "hi" }, "finish_reason": "stop" }],
                "usage": { "prompt_tokens": 18, "prompt_tokens_details": { "cached_tokens": 10 }, "completion_tokens": 2 }
            });
            let b = serde_json::to_vec(&payload).unwrap();
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                b.len()
            );
            s.write_all(head.as_bytes()).await.unwrap();
            s.write_all(&b).await.unwrap();
            s.flush().await.unwrap();
        });

        let mut verifier = TokenVerifier::new();
        verifier.add_api_key("key-auto", "tenant-auto");
        let config = GatewayConfig {
            listen_addr: "127.0.0.1:0".parse().unwrap(),
            data_dir: data_dir.path().to_path_buf(),
            uds_dir: uds_dir.path().to_path_buf(),
            upstream_openai: crate::openai_proxy::UpstreamOpenAiConfig {
                endpoint_url: Some(format!("http://{upstream_addr}/v1/chat/completions")),
                default_model: "gpt-4.1".to_string(),
                fast_model: Some("gpt-4.1-mini".to_string()),
                allow_loopback: true,
                inject_prompt_cache_key: true,
                ..crate::openai_proxy::UpstreamOpenAiConfig::default()
            },
            ..GatewayConfig::default()
        };
        let handle = spawn_gateway(config, verifier).await.unwrap();
        let addr = handle.local_addr;

        // GET /v1/models should advertise default, auto, and fast model.
        let (st, _, models_body) =
            http_call_raw(addr, "GET", "/v1/models", Some("Bearer key-auto"), None).await;
        assert_eq!(st, 200);
        let models_v: serde_json::Value = serde_json::from_slice(&models_body).unwrap();
        let ids: Vec<&str> = models_v["data"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|m| m["id"].as_str())
            .collect();
        assert_eq!(ids, vec!["gpt-4.1", "auto", "gpt-4.1-mini"]);

        let req_json = serde_json::json!({
            "model": "auto",
            "messages": [{ "role": "user", "content": "Say hi" }]
        });
        let (st, hdrs, _) = http_call_raw(
            addr,
            "POST",
            "/v1/chat/completions",
            Some("Bearer key-auto"),
            Some(&serde_json::to_vec(&req_json).unwrap()),
        )
        .await;
        mock_task.await.unwrap();
        assert_eq!(st, 200);
        assert_eq!(hdrs.get("x-agd-route").map(String::as_str), Some("fast"));
        assert_eq!(
            hdrs.get("x-agd-model").map(String::as_str),
            Some("gpt-4.1-mini")
        );
        let meter = handle.state.zdr_meter.summarize("tenant-auto");
        assert_eq!(meter.cached_prompt_tokens, 10);

        handle.shutdown().await;
    }

    #[tokio::test]
    async fn zdr_openai_proxy_speculative_cascade_escalates_broken_fast_output() {
        let data_dir = tempfile::tempdir().unwrap();
        let uds_dir = tempfile::tempdir().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let upstream_addr = listener.local_addr().unwrap();
        let calls = Arc::new(AtomicU64::new(0));
        let calls_c = Arc::clone(&calls);
        let mock = tokio::spawn(async move {
            for _ in 0..2 {
                let (mut s, _) = listener.accept().await.unwrap();
                let req = read_http_request(&mut s).await.unwrap().unwrap();
                let body_v: serde_json::Value = serde_json::from_slice(&req.body).unwrap();
                let n = calls_c.fetch_add(1, Ordering::Relaxed);
                let payload = if n == 0 {
                    assert_eq!(body_v["model"], serde_json::json!("gpt-4.1-mini"));
                    serde_json::json!({
                        "id": "fast-bad",
                        "object": "chat.completion",
                        "model": "gpt-4.1-mini",
                        "choices": [{
                            "index": 0,
                            "message": { "role": "assistant", "content": "```rust\npub fn broken() { let x = 1;" },
                            "finish_reason": "stop"
                        }],
                        "usage": { "prompt_tokens": 20, "completion_tokens": 12 }
                    })
                } else {
                    assert_eq!(body_v["model"], serde_json::json!("gpt-4.1"));
                    serde_json::json!({
                        "id": "std-ok",
                        "object": "chat.completion",
                        "model": "gpt-4.1",
                        "choices": [{
                            "index": 0,
                            "message": { "role": "assistant", "content": "```rust\npub fn fixed() -> i32 { 1 }\n```" },
                            "finish_reason": "stop"
                        }],
                        "usage": { "prompt_tokens": 22, "completion_tokens": 14 }
                    })
                };
                let b = serde_json::to_vec(&payload).unwrap();
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    b.len()
                );
                s.write_all(head.as_bytes()).await.unwrap();
                s.write_all(&b).await.unwrap();
                s.flush().await.unwrap();
            }
        });

        let mut verifier = TokenVerifier::new();
        verifier.add_api_key("key-cas", "tenant-cas");
        let config = GatewayConfig {
            listen_addr: "127.0.0.1:0".parse().unwrap(),
            data_dir: data_dir.path().to_path_buf(),
            uds_dir: uds_dir.path().to_path_buf(),
            upstream_openai: crate::openai_proxy::UpstreamOpenAiConfig {
                endpoint_url: Some(format!("http://{upstream_addr}/v1/chat/completions")),
                default_model: "gpt-4.1".to_string(),
                fast_model: Some("gpt-4.1-mini".to_string()),
                allow_loopback: true,
                enable_speculative_cascade: true,
                ..crate::openai_proxy::UpstreamOpenAiConfig::default()
            },
            ..GatewayConfig::default()
        };
        let handle = spawn_gateway(config, verifier).await.unwrap();
        let req_json = serde_json::json!({
            "model": "auto",
            "messages": [{ "role": "user", "content": "Write a tiny function returning 1." }]
        });
        let (st, hdrs, body) = http_call_raw(
            handle.local_addr,
            "POST",
            "/v1/chat/completions",
            Some("Bearer key-cas"),
            Some(&serde_json::to_vec(&req_json).unwrap()),
        )
        .await;
        mock.await.unwrap();

        assert_eq!(st, 200);
        assert_eq!(calls.load(Ordering::Relaxed), 2);
        assert_eq!(hdrs.get("x-agd-route").map(String::as_str), Some("standard"));
        assert_eq!(hdrs.get("x-agd-model").map(String::as_str), Some("gpt-4.1"));
        let resp: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert!(resp["choices"][0]["message"]["content"].as_str().unwrap().contains("pub fn fixed()"));
        handle.shutdown().await;
    }

    #[tokio::test]
    async fn zdr_anthropic_messages_and_openai_responses_and_seeded_shared_pool_e2e() {
        let data_dir = tempfile::tempdir().unwrap();
        let uds_dir = tempfile::tempdir().unwrap();
        let shared_dir = tempfile::tempdir().unwrap();
        {
            let mut curator = agd_aex::SharedPoolCurator::open_local(shared_dir.path()).unwrap();
            let seeded = curator.seed_builtin_public_scopes().unwrap();
            assert!(seeded >= 5);
        }

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let upstream_addr = listener.local_addr().unwrap();
        let mock = tokio::spawn(async move {
            // Call 1: Anthropic /v1/messages JSON
            {
                let (mut s, _) = listener.accept().await.unwrap();
                let req = read_http_request(&mut s).await.unwrap().unwrap();
                assert_eq!(req.headers.get("anthropic-version").map(String::as_str), Some("2023-06-01"));
                assert_eq!(req.headers.get("x-api-key").map(String::as_str), Some("sk-ant-test"));
                let payload = serde_json::json!({
                    "id": "msg_1",
                    "type": "message",
                    "role": "assistant",
                    "content": [{ "type": "text", "text": "fixed anth" }],
                    "usage": { "input_tokens": 50, "cache_read_input_tokens": 30, "output_tokens": 7 }
                });
                let b = serde_json::to_vec(&payload).unwrap();
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    b.len()
                );
                s.write_all(head.as_bytes()).await.unwrap();
                s.write_all(&b).await.unwrap();
                s.flush().await.unwrap();
            }
            // Call 2: OpenAI /v1/responses JSON (verifies store: false + prompt_cache_key)
            {
                let (mut s, _) = listener.accept().await.unwrap();
                let req = read_http_request(&mut s).await.unwrap().unwrap();
                let bv: serde_json::Value = serde_json::from_slice(&req.body).unwrap();
                assert_eq!(bv["store"], serde_json::json!(false));
                assert!(bv["prompt_cache_key"].as_str().unwrap_or("").starts_with("agd-"));
                let payload = serde_json::json!({
                    "id": "resp_1",
                    "object": "response",
                    "output": [{ "type": "message", "content": [{ "type": "output_text", "text": "fixed resp" }] }],
                    "usage": { "input_tokens": 40, "input_tokens_details": { "cached_tokens": 20 }, "output_tokens": 5 }
                });
                let b = serde_json::to_vec(&payload).unwrap();
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    b.len()
                );
                s.write_all(head.as_bytes()).await.unwrap();
                s.write_all(&b).await.unwrap();
                s.flush().await.unwrap();
            }
        });

        let mut verifier = TokenVerifier::new();
        verifier.add_api_key("key-proto", "tenant-proto");
        let config = GatewayConfig {
            listen_addr: "127.0.0.1:0".parse().unwrap(),
            data_dir: data_dir.path().to_path_buf(),
            uds_dir: uds_dir.path().to_path_buf(),
            shared_pool_dir: Some(shared_dir.path().to_path_buf()),
            upstream_openai: crate::openai_proxy::UpstreamOpenAiConfig {
                endpoint_url: Some(format!("http://{upstream_addr}/v1/chat/completions")),
                allow_loopback: true,
                ..crate::openai_proxy::UpstreamOpenAiConfig::default()
            },
            upstream_anthropic: crate::protocol_proxies::UpstreamAnthropicConfig {
                endpoint_url: Some(format!("http://{upstream_addr}/v1/messages")),
                api_key: Some(zeroize::Zeroizing::new("sk-ant-test".to_string())),
                allow_loopback: true,
                ..crate::protocol_proxies::UpstreamAnthropicConfig::default()
            },
            ..GatewayConfig::default()
        };
        let handle = spawn_gateway(config, verifier).await.unwrap();
        let addr = handle.local_addr;

        let anth_req = serde_json::json!({
            "model": "claude-sonnet-4-5",
            "max_tokens": 128,
            "messages": [{ "role": "user", "content": "CANARY_PROTO_ANTH_711" }]
        });
        let (st, hdrs, _) = http_call_raw(
            addr,
            "POST",
            "/v1/messages",
            Some("Bearer key-proto"),
            Some(&serde_json::to_vec(&anth_req).unwrap()),
        )
        .await;
        assert_eq!(st, 200);
        assert_eq!(hdrs.get("x-agd-zdr").map(String::as_str), Some("enforced"));

        let resp_req = serde_json::json!({
            "model": "gpt-4.1",
            "store": true,
            "input": [{ "role": "user", "content": "CANARY_PROTO_RESP_822" }]
        });
        let (st, hdrs, _) = http_call_raw(
            addr,
            "POST",
            "/v1/responses",
            Some("Bearer key-proto"),
            Some(&serde_json::to_vec(&resp_req).unwrap()),
        )
        .await;
        assert_eq!(st, 200);
        assert_eq!(hdrs.get("x-agd-zdr").map(String::as_str), Some("enforced"));

        mock.await.unwrap();

        let meter = handle.state.zdr_meter.summarize("tenant-proto");
        assert_eq!(meter.requests_total, 2);
        assert_eq!(meter.prompt_tokens, 90);
        assert_eq!(meter.cached_prompt_tokens, 50);
        assert_eq!(meter.completion_tokens, 12);
        assert!(!dir_contains_bytes(data_dir.path(), b"CANARY_PROTO_ANTH_711"));
        assert!(!dir_contains_bytes(data_dir.path(), b"CANARY_PROTO_RESP_822"));

        // Verify multi-segment seeded shared pool lookup: stdlib/tokio/spawn_cancel_safety
        let (st, _, body) = http_call_raw(
            addr,
            "GET",
            "/v1/shared/stdlib/tokio/spawn_cancel_safety",
            Some("Bearer key-proto"),
            None,
        )
        .await;
        assert_eq!(st, 200);
        let sv: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(sv["slug"], "stdlib/tokio");
        assert_eq!(sv["key"], "spawn_cancel_safety");
        assert!(sv["value_utf8"].as_str().unwrap().contains("cancel-safe"));

        handle.shutdown().await;
    }

    #[tokio::test]
    async fn zdr_proxy_physical_limit_concise_low_reasoning_cache_pct_and_belnap_cascade() {
        let data_dir = tempfile::tempdir().unwrap();
        let uds_dir = tempfile::tempdir().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let upstream_addr = listener.local_addr().unwrap();
        let mock = tokio::spawn(async move {
            // Fast call receives concise directive + reasoning_effort="low" and returns Belnap Both dup fn.
            for idx in 0..2 {
                let (mut s, _) = listener.accept().await.unwrap();
                let req = read_http_request(&mut s).await.unwrap().unwrap();
                let bv: serde_json::Value = serde_json::from_slice(&req.body).unwrap();
                let sys_str = bv["messages"][0]["content"].as_str().unwrap_or("");
                assert!(sys_str.contains("Be maximally concise:"), "{sys_str}");
                assert_eq!(bv["reasoning_effort"], serde_json::json!("low"));
                let payload = if idx == 0 {
                    assert_eq!(bv["model"], serde_json::json!("gpt-4.1-mini"));
                    serde_json::json!({
                        "id": "f1",
                        "object": "chat.completion",
                        "model": "gpt-4.1-mini",
                        "choices": [{
                            "index": 0,
                            "message": { "role": "assistant", "content": "```rust\npub fn dup(x: i32) -> i32 { x }\npub fn dup(x: i32) -> i32 { x + 1 }\n```" },
                            "finish_reason": "stop"
                        }],
                        "usage": { "prompt_tokens": 100, "prompt_tokens_details": { "cached_tokens": 75 }, "completion_tokens": 20 }
                    })
                } else {
                    assert_eq!(bv["model"], serde_json::json!("gpt-4.1"));
                    serde_json::json!({
                        "id": "s1",
                        "object": "chat.completion",
                        "model": "gpt-4.1",
                        "choices": [{
                            "index": 0,
                            "message": { "role": "assistant", "content": "```rust\npub fn dup(x: i32) -> i32 { x + 1 }\n```" },
                            "finish_reason": "stop"
                        }],
                        "usage": { "prompt_tokens": 100, "prompt_tokens_details": { "cached_tokens": 80 }, "completion_tokens": 15 }
                    })
                };
                let b = serde_json::to_vec(&payload).unwrap();
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    b.len()
                );
                s.write_all(head.as_bytes()).await.unwrap();
                s.write_all(&b).await.unwrap();
                s.flush().await.unwrap();
            }
        });

        let mut verifier = TokenVerifier::new();
        verifier.add_api_key("key-phys", "tenant-phys");
        let config = GatewayConfig {
            listen_addr: "127.0.0.1:0".parse().unwrap(),
            data_dir: data_dir.path().to_path_buf(),
            uds_dir: uds_dir.path().to_path_buf(),
            upstream_openai: crate::openai_proxy::UpstreamOpenAiConfig {
                endpoint_url: Some(format!("http://{upstream_addr}/v1/chat/completions")),
                default_model: "gpt-4.1".to_string(),
                fast_model: Some("gpt-4.1-mini".to_string()),
                allow_loopback: true,
                enable_speculative_cascade: true,
                ..crate::openai_proxy::UpstreamOpenAiConfig::default()
            },
            ..GatewayConfig::default()
        };
        let handle = spawn_gateway(config, verifier).await.unwrap();

        let body = serde_json::to_vec(&serde_json::json!({
            "model": "auto",
            "messages": [{ "role": "user", "content": "Write dup returning x + 1" }]
        }))
        .unwrap();
        let mut client = TcpStream::connect(handle.local_addr).await.unwrap();
        let req = format!(
            "POST /v1/chat/completions HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer key-phys\r\nX-Agd-Concise: true\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            handle.local_addr,
            body.len()
        );
        client.write_all(req.as_bytes()).await.unwrap();
        client.write_all(&body).await.unwrap();
        client.flush().await.unwrap();
        let mut raw = Vec::new();
        client.read_to_end(&mut raw).await.unwrap();
        mock.await.unwrap();

        let split = find_header_end(&raw).unwrap();
        let hdr_str = String::from_utf8_lossy(&raw[..split]).to_ascii_lowercase();
        assert!(hdr_str.starts_with("http/1.1 200 ok"), "{hdr_str}");
        assert!(hdr_str.contains("x-agd-route: standard"), "{hdr_str}");
        assert!(hdr_str.contains("x-agd-model: gpt-4.1"), "{hdr_str}");
        assert!(hdr_str.contains("x-agd-cache-hit-pct: 78"), "{hdr_str}");

        handle.shutdown().await;
    }

    #[tokio::test]
    async fn zdr_proxy_accepts_chunked_client_request_body() {
        let data_dir = tempfile::tempdir().unwrap();
        let uds_dir = tempfile::tempdir().unwrap();
        let mut verifier = TokenVerifier::new();
        verifier.add_api_key("key-chunk", "tenant-chunk");

        let config = GatewayConfig {
            listen_addr: "127.0.0.1:0".parse().unwrap(),
            data_dir: data_dir.path().to_path_buf(),
            uds_dir: uds_dir.path().to_path_buf(),
            ..GatewayConfig::default()
        };
        let handle = spawn_gateway(config, verifier).await.unwrap();

        let body = serde_json::to_vec(&serde_json::json!({
            "model": "auto",
            "messages": [{ "role": "user", "content": "assert dedup([1, 2, 1]) == [1, 2]\nassert dedup([4, 4]) == [4]\n" }]
        }))
        .unwrap();
        let mid = body.len() / 2;
        let c1 = &body[..mid];
        let c2 = &body[mid..];

        let mut client = TcpStream::connect(handle.local_addr).await.unwrap();
        let req_head = format!(
            "POST /v1/chat/completions HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer key-chunk\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
            handle.local_addr
        );
        client.write_all(req_head.as_bytes()).await.unwrap();
        client
            .write_all(format!("{:x}\r\n", c1.len()).as_bytes())
            .await
            .unwrap();
        client.write_all(c1).await.unwrap();
        client.write_all(b"\r\n").await.unwrap();
        client
            .write_all(format!("{:x}\r\n", c2.len()).as_bytes())
            .await
            .unwrap();
        client.write_all(c2).await.unwrap();
        client.write_all(b"\r\n0\r\n\r\n").await.unwrap();
        client.flush().await.unwrap();

        let mut raw = Vec::new();
        client.read_to_end(&mut raw).await.unwrap();
        let split = find_header_end(&raw).unwrap();
        let hdr_str = String::from_utf8_lossy(&raw[..split]).to_ascii_lowercase();
        let body_str = String::from_utf8_lossy(&raw[split + 4..]);
        assert!(hdr_str.starts_with("http/1.1 200 ok"), "{hdr_str}");
        assert!(hdr_str.contains("x-agd-zero-token-hit: true"), "{hdr_str}");
        assert!(body_str.contains("seen = set()"), "{body_str}");

        handle.shutdown().await;
    }

    #[tokio::test]
    async fn zdr_savings_receipt_endpoint_signs_verifies_and_emits_cost_header() {
        let data_dir = tempfile::tempdir().unwrap();
        let uds_dir = tempfile::tempdir().unwrap();
        let mut verifier = TokenVerifier::new();
        verifier.add_api_key("key-rec", "tenant-rec");
        let cfg = GatewayConfig {
            listen_addr: "127.0.0.1:0".parse().unwrap(),
            data_dir: data_dir.path().to_path_buf(),
            uds_dir: uds_dir.path().to_path_buf(),
            ..GatewayConfig::default()
        };
        let handle = spawn_gateway(cfg, verifier).await.unwrap();
        let addr = handle.local_addr;

        // Trigger one 0-token Turn-0 hit so meter has non-zero savings.
        let body = serde_json::to_vec(&serde_json::json!({
            "model": "auto",
            "messages": [{ "role": "user", "content": "assert dedup([1, 2, 1]) == [1, 2]\nassert dedup([3, 3]) == [3]\n" }]
        }))
        .unwrap();
        let (st, hdrs, _) = http_call_raw(
            addr,
            "POST",
            "/v1/chat/completions",
            Some("Bearer key-rec"),
            Some(&body),
        )
        .await;
        assert_eq!(st, 200);
        assert!(hdrs.contains_key("x-agd-cost-saved-usd"));

        // Fetch signed receipt for own tenant.
        let (st_r, _, body_r) = http_call_raw(
            addr,
            "GET",
            "/v1/zdr/savings/tenant-rec",
            Some("Bearer key-rec"),
            None,
        )
        .await;
        assert_eq!(st_r, 200);
        let receipt: crate::api_limits_v3::SavingsReceipt =
            serde_json::from_slice(&body_r).unwrap();
        assert!(crate::api_limits_v3::verify_savings_receipt(&receipt));
        assert!(receipt.zdr_enforced);
        assert_eq!(receipt.bytes_retained, 0);
        assert!(receipt.zero_token_hits >= 1);

        // Cross-tenant receipt access must be forbidden.
        let (st_x, _, _) = http_call_raw(
            addr,
            "GET",
            "/v1/zdr/savings/other-tenant",
            Some("Bearer key-rec"),
            None,
        )
        .await;
        assert_eq!(st_x, 403);

        handle.shutdown().await;
    }

    #[tokio::test]
    async fn v4_gzip_idempotency_failover_and_hosted_fast_split_e2e() {
        let data_dir = tempfile::tempdir().unwrap();
        let uds_dir = tempfile::tempdir().unwrap();
        let mut verifier = TokenVerifier::new();
        verifier.add_api_key("key-v4", "tenant-v4");

        // Mock failing primary (503) + healthy backup (200) for failover test.
        let bad_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let bad_addr = bad_listener.local_addr().unwrap();
        tokio::spawn(async move {
            if let Ok((mut s, _)) = bad_listener.accept().await {
                let _ = read_http_request(&mut s).await;
                let _ = s
                    .write_all(b"HTTP/1.1 503 Service Unavailable\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}")
                    .await;
            }
        });
        let ok_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ok_addr = ok_listener.local_addr().unwrap();
        tokio::spawn(async move {
            if let Ok((mut s, _)) = ok_listener.accept().await {
                let _ = read_http_request(&mut s).await;
                let payload = r#"{"id":"b1","object":"chat.completion","model":"std","choices":[{"index":0,"message":{"role":"assistant","content":"backup ok"},"finish_reason":"stop"}],"usage":{"prompt_tokens":10,"completion_tokens":2}}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                    payload.len()
                );
                let _ = s.write_all(resp.as_bytes()).await;
            }
        });

        let cfg = GatewayConfig {
            listen_addr: "127.0.0.1:0".parse().unwrap(),
            data_dir: data_dir.path().to_path_buf(),
            uds_dir: uds_dir.path().to_path_buf(),
            upstream_openai: crate::openai_proxy::UpstreamOpenAiConfig {
                allow_loopback: true,
                endpoint_url: Some(format!("http://{bad_addr}/v1/chat/completions")),
                upstream_providers: vec![
                    crate::jepa_router::UpstreamProviderEntry {
                        provider_id: "primary-503".to_string(),
                        endpoint_url: format!("http://{bad_addr}/v1/chat/completions"),
                        api_key: None,
                        input_usd_per_mtok: 1.0,
                        cached_input_usd_per_mtok: 0.1,
                        output_usd_per_mtok: 4.0,
                        zdr_supported: true,
                    },
                    crate::jepa_router::UpstreamProviderEntry {
                        provider_id: "backup-200".to_string(),
                        endpoint_url: format!("http://{ok_addr}/v1/chat/completions"),
                        api_key: None,
                        input_usd_per_mtok: 2.0,
                        cached_input_usd_per_mtok: 0.2,
                        output_usd_per_mtok: 8.0,
                        zdr_supported: true,
                    },
                ],
                ..crate::openai_proxy::UpstreamOpenAiConfig::default()
            },
            ..GatewayConfig::default()
        };
        let handle = spawn_gateway(cfg, verifier).await.unwrap();
        let addr = handle.local_addr;

        // 1. Gzip request body + X-Agd-Idempotency-Key + failover to backup-200.
        let plain = br#"{"model":"std","messages":[{"role":"user","content":"ping"}]}"#;
        let gz = crate::api_limits_v4::gzip_compress(plain);
        let mut client = TcpStream::connect(addr).await.unwrap();
        let head = format!(
            "POST /v1/chat/completions HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer key-v4\r\nContent-Type: application/json\r\nContent-Encoding: gzip\r\nX-Agd-Idempotency-Key: idem-42\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            gz.len()
        );
        client.write_all(head.as_bytes()).await.unwrap();
        client.write_all(&gz).await.unwrap();
        client.flush().await.unwrap();
        let mut raw = Vec::new();
        client.read_to_end(&mut raw).await.unwrap();
        let split = find_header_end(&raw).unwrap();
        let body_str = String::from_utf8_lossy(&raw[split + 4..]);
        assert!(String::from_utf8_lossy(&raw[..split]).starts_with("HTTP/1.1 200 OK"));
        assert!(body_str.contains("backup ok"), "{body_str}");

        // 2. Second request with same idempotency key returns cached response without hitting upstream.
        let mut c2 = TcpStream::connect(addr).await.unwrap();
        let h2 = format!(
            "POST /v1/chat/completions HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer key-v4\r\nContent-Type: application/json\r\nX-Agd-Idempotency-Key: idem-42\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            plain.len()
        );
        c2.write_all(h2.as_bytes()).await.unwrap();
        c2.write_all(plain).await.unwrap();
        c2.flush().await.unwrap();
        let mut raw2 = Vec::new();
        c2.read_to_end(&mut raw2).await.unwrap();
        let split2 = find_header_end(&raw2).unwrap();
        assert!(String::from_utf8_lossy(&raw2[..split2]).starts_with("HTTP/1.1 200 OK"));
        assert!(String::from_utf8_lossy(&raw2[split2 + 4..]).contains("backup ok"));

        handle.shutdown().await;
    }

    #[tokio::test]
    async fn x_api_key_auth_and_cors_options_preflight_e2e() {
        let data_dir = tempfile::tempdir().unwrap();
        let uds_dir = tempfile::tempdir().unwrap();
        let mut verifier = TokenVerifier::new();
        verifier.add_api_key("sk-claude-key", "tenant-claude");

        let cfg = GatewayConfig {
            listen_addr: "127.0.0.1:0".parse().unwrap(),
            data_dir: data_dir.path().to_path_buf(),
            uds_dir: uds_dir.path().to_path_buf(),
            ..GatewayConfig::default()
        };
        let handle = spawn_gateway(cfg, verifier).await.unwrap();
        let addr = handle.local_addr;

        // 1. OPTIONS /v1/messages returns 204 with CORS headers (no auth required).
        let mut c1 = TcpStream::connect(addr).await.unwrap();
        let req1 = format!(
            "OPTIONS /v1/messages HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n"
        );
        c1.write_all(req1.as_bytes()).await.unwrap();
        c1.flush().await.unwrap();
        let mut raw1 = Vec::new();
        c1.read_to_end(&mut raw1).await.unwrap();
        let hdr1 = String::from_utf8_lossy(&raw1).to_ascii_lowercase();
        assert!(hdr1.starts_with("http/1.1 204 no content"), "{hdr1}");
        assert!(hdr1.contains("access-control-allow-origin: *"), "{hdr1}");
        assert!(hdr1.contains("x-api-key"), "{hdr1}");
        assert!(hdr1.contains("anthropic-version"), "{hdr1}");
        assert!(hdr1.contains("x-agd-max-usd"), "{hdr1}");

        // 2. x-api-key fallback authenticates GET /v1/models without Authorization header.
        let mut c2 = TcpStream::connect(addr).await.unwrap();
        let req2 = format!(
            "GET /v1/models HTTP/1.1\r\nHost: {addr}\r\nX-Api-Key: sk-claude-key\r\nAnthropic-Version: 2023-06-01\r\nConnection: close\r\n\r\n"
        );
        c2.write_all(req2.as_bytes()).await.unwrap();
        c2.flush().await.unwrap();
        let mut raw2 = Vec::new();
        c2.read_to_end(&mut raw2).await.unwrap();
        let split2 = find_header_end(&raw2).unwrap();
        assert!(String::from_utf8_lossy(&raw2[..split2]).starts_with("HTTP/1.1 200 OK"));
        assert!(String::from_utf8_lossy(&raw2[split2 + 4..]).contains("\"object\":\"list\""));

        handle.shutdown().await;
    }

    #[tokio::test]
    async fn outbound_gzip_negotiation_on_chat_e2e() {
        let data_dir = tempfile::tempdir().unwrap();
        let uds_dir = tempfile::tempdir().unwrap();
        let mut verifier = TokenVerifier::new();
        verifier.add_api_key("key-gz", "tenant-gz");

        let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let up_addr = upstream.local_addr().unwrap();
        let long_content = "pub fn helper(x: i32) -> i32 { x + 1 }\n".repeat(40);
        let up_resp_body = serde_json::json!({
            "id": "gz1",
            "object": "chat.completion",
            "model": "std",
            "choices": [{
                "index": 0,
                "message": { "role": "assistant", "content": long_content },
                "finish_reason": "stop"
            }],
            "usage": { "prompt_tokens": 12, "completion_tokens": 120 }
        })
        .to_string();
        let up_resp_body_clone = up_resp_body.clone();
        tokio::spawn(async move {
            if let Ok((mut s, _)) = upstream.accept().await {
                let _ = read_http_request(&mut s).await;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{up_resp_body_clone}",
                    up_resp_body_clone.len()
                );
                let _ = s.write_all(resp.as_bytes()).await;
            }
        });

        let cfg = GatewayConfig {
            listen_addr: "127.0.0.1:0".parse().unwrap(),
            data_dir: data_dir.path().to_path_buf(),
            uds_dir: uds_dir.path().to_path_buf(),
            upstream_openai: crate::openai_proxy::UpstreamOpenAiConfig {
                allow_loopback: true,
                endpoint_url: Some(format!("http://{up_addr}/v1/chat/completions")),
                ..crate::openai_proxy::UpstreamOpenAiConfig::default()
            },
            ..GatewayConfig::default()
        };
        let handle = spawn_gateway(cfg, verifier).await.unwrap();
        let addr = handle.local_addr;

        let body = br#"{"model":"std","messages":[{"role":"user","content":"generate helpers"}]}"#;
        let mut c = TcpStream::connect(addr).await.unwrap();
        let head = format!(
            "POST /v1/chat/completions HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer key-gz\r\nAccept-Encoding: gzip\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        c.write_all(head.as_bytes()).await.unwrap();
        c.write_all(body).await.unwrap();
        c.flush().await.unwrap();
        let mut raw = Vec::new();
        c.read_to_end(&mut raw).await.unwrap();
        let split = find_header_end(&raw).unwrap();
        let hdr = String::from_utf8_lossy(&raw[..split]).to_ascii_lowercase();
        assert!(hdr.starts_with("http/1.1 200 ok"), "{hdr}");
        assert!(hdr.contains("content-encoding: gzip"), "{hdr}");
        assert!(hdr.contains("vary: accept-encoding"), "{hdr}");
        let compressed = &raw[split + 4..];
        assert!(compressed.len() < up_resp_body.len());
        let plain = crate::api_limits_v4::gzip_decompress(compressed, 1024 * 1024).unwrap();
        let plain_s = String::from_utf8_lossy(&plain);
        assert!(plain_s.contains("pub fn helper"), "{plain_s}");

        handle.shutdown().await;
    }

    #[tokio::test]
    async fn spend_cap_402_and_rate_limit_429_retry_after_e2e() {
        let data_dir = tempfile::tempdir().unwrap();
        let uds_dir = tempfile::tempdir().unwrap();
        let mut verifier = TokenVerifier::new();
        verifier.add_api_key("key-lim", "tenant-lim");

        let cfg = GatewayConfig {
            listen_addr: "127.0.0.1:0".parse().unwrap(),
            data_dir: data_dir.path().to_path_buf(),
            uds_dir: uds_dir.path().to_path_buf(),
            rate_limit: crate::api_limits_v4::RateLimitConfig {
                default_rpm: 1,
                default_tpm: 100_000,
            },
            ..GatewayConfig::default()
        };
        let handle = spawn_gateway(cfg, verifier).await.unwrap();
        let addr = handle.local_addr;

        // Pre-seed spend above $0.50.
        handle
            .state
            .zdr_meter
            .record("tenant-lim", false, false, 1_000_000, 0, 0, 0);

        let body = br#"{"model":"auto","messages":[{"role":"user","content":"hi"}]}"#;
        // 1. Spend cap exceeded -> 402 Payment Required.
        let mut c1 = TcpStream::connect(addr).await.unwrap();
        let h1 = format!(
            "POST /v1/chat/completions HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer key-lim\r\nX-Agd-Max-Usd: 0.50\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        c1.write_all(h1.as_bytes()).await.unwrap();
        c1.write_all(body).await.unwrap();
        c1.flush().await.unwrap();
        let mut raw1 = Vec::new();
        c1.read_to_end(&mut raw1).await.unwrap();
        assert!(
            String::from_utf8_lossy(&raw1).starts_with("HTTP/1.1 402 Payment Required"),
            "{}",
            String::from_utf8_lossy(&raw1)
        );

        // 2. Two requests without cap -> 1st consumes RPM=1 slot, 2nd gets 429 + Retry-After.
        let zt_body = br#"{"model":"auto","messages":[{"role":"user","content":"assert dedup([1, 2, 1]) == [1, 2]\nassert dedup([3, 3]) == [3]\n"}]}"#;
        let (st1, _, _) = http_call_raw(
            addr,
            "POST",
            "/v1/chat/completions",
            Some("Bearer key-lim"),
            Some(zt_body),
        )
        .await;
        assert_eq!(st1, 200);
        let (st2, hdrs2, _) = http_call_raw(
            addr,
            "POST",
            "/v1/chat/completions",
            Some("Bearer key-lim"),
            Some(zt_body),
        )
        .await;
        assert_eq!(st2, 429);
        assert!(hdrs2.contains_key("retry-after"), "{hdrs2:?}");

        handle.shutdown().await;
    }

    #[tokio::test]
    async fn zdr_prewarm_endpoint_compacts_and_returns_cache_metrics_e2e() {
        let data_dir = tempfile::tempdir().unwrap();
        let uds_dir = tempfile::tempdir().unwrap();
        let mut verifier = TokenVerifier::new();
        verifier.add_api_key("key-pw", "tenant-pw");

        let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let up_addr = upstream.local_addr().unwrap();
        let seen_tx = Arc::new(tokio::sync::Mutex::new(None::<serde_json::Value>));
        let seen_rx = Arc::clone(&seen_tx);
        tokio::spawn(async move {
            if let Ok((mut s, _)) = upstream.accept().await {
                if let Ok(Some(req)) = read_http_request(&mut s).await {
                    let v: serde_json::Value = serde_json::from_slice(&req.body).unwrap();
                    *seen_rx.lock().await = Some(v);
                }
                let payload = r#"{"id":"pw1","object":"chat.completion","model":"fast","choices":[{"index":0,"message":{"role":"assistant","content":""},"finish_reason":"length"}],"usage":{"prompt_tokens":1024,"completion_tokens":1,"prompt_tokens_details":{"cached_tokens":512}}}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                    payload.len()
                );
                let _ = s.write_all(resp.as_bytes()).await;
            }
        });

        let cfg = GatewayConfig {
            listen_addr: "127.0.0.1:0".parse().unwrap(),
            data_dir: data_dir.path().to_path_buf(),
            uds_dir: uds_dir.path().to_path_buf(),
            upstream_openai: crate::openai_proxy::UpstreamOpenAiConfig {
                allow_loopback: true,
                fast_endpoint_url: Some(format!("http://{up_addr}/v1/chat/completions")),
                fast_model: Some("fast-qwen".to_string()),
                ..crate::openai_proxy::UpstreamOpenAiConfig::default()
            },
            ..GatewayConfig::default()
        };
        let handle = spawn_gateway(cfg, verifier).await.unwrap();
        let addr = handle.local_addr;

        let req_body = serde_json::to_vec(&serde_json::json!({
            "messages": [
                { "role": "system", "content": "You are a coding assistant. Current date: 2026-12-27" },
                { "role": "user", "content": "Warm up prefix" }
            ]
        }))
        .unwrap();
        let (st, hdrs, body) = http_call_raw(
            addr,
            "POST",
            "/v1/zdr/prewarm",
            Some("Bearer key-pw"),
            Some(&req_body),
        )
        .await;
        assert_eq!(st, 200);
        assert_eq!(hdrs.get("x-agd-zdr").map(String::as_str), Some("enforced"));
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["prewarmed"], true);
        assert_eq!(v["prompt_tokens"], 1024);
        assert_eq!(v["cached_prompt_tokens"], 512);
        assert!(v["latency_ms"].is_u64());

        let captured = seen_tx.lock().await.clone().unwrap();
        assert_eq!(captured["max_tokens"], 1);
        assert_eq!(captured["stream"], false);
        assert_eq!(captured["cache_prompt"], true);
        assert_eq!(captured["model"], "fast-qwen");

        handle.shutdown().await;
    }

    #[tokio::test]
    async fn http11_keep_alive_serves_multiple_requests_on_single_tcp_socket() {
        let data_dir = tempfile::tempdir().unwrap();
        let uds_dir = tempfile::tempdir().unwrap();
        let mut verifier = TokenVerifier::new();
        verifier.add_api_key("key-ka", "tenant-ka");
        let cfg = GatewayConfig {
            listen_addr: "127.0.0.1:0".parse().unwrap(),
            data_dir: data_dir.path().to_path_buf(),
            uds_dir: uds_dir.path().to_path_buf(),
            ..GatewayConfig::default()
        };
        let handle = spawn_gateway(cfg, verifier).await.unwrap();
        let addr = handle.local_addr;

        let mut sock = TcpStream::connect(addr).await.unwrap();
        // Send two requests on the exact same socket: first keeps alive, second closes.
        let r1 = format!("GET /health HTTP/1.1\r\nHost: {addr}\r\n\r\n");
        let r2 = format!(
            "GET /v1/models HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer key-ka\r\nConnection: close\r\n\r\n"
        );
        sock.write_all(r1.as_bytes()).await.unwrap();
        sock.write_all(r2.as_bytes()).await.unwrap();
        sock.flush().await.unwrap();

        let mut raw = Vec::new();
        sock.read_to_end(&mut raw).await.unwrap();
        let text = String::from_utf8_lossy(&raw).to_ascii_lowercase();
        assert!(text.contains("connection: keep-alive"), "{text}");
        assert!(text.contains("{\"status\":\"ok\"}"), "{text}");
        assert!(text.contains("\"object\":\"list\""), "{text}");
        assert_eq!(text.matches("http/1.1 200 ok").count(), 2, "{text}");

        handle.shutdown().await;
    }

    #[tokio::test]
    async fn budget_conserve_mode_triggers_at_85_pct_before_402_hard_cap() {
        let data_dir = tempfile::tempdir().unwrap();
        let uds_dir = tempfile::tempdir().unwrap();
        let mut verifier = TokenVerifier::new();
        verifier.add_api_key("key-bc", "tenant-bc");
        let cfg = GatewayConfig {
            listen_addr: "127.0.0.1:0".parse().unwrap(),
            data_dir: data_dir.path().to_path_buf(),
            uds_dir: uds_dir.path().to_path_buf(),
            ..GatewayConfig::default()
        };
        let handle = spawn_gateway(cfg, verifier).await.unwrap();
        let addr = handle.local_addr;

        // $3.00 spent (1M uncached prompt tokens) against $3.40 cap => 88.2% => Conserve mode.
        handle
            .state
            .zdr_meter
            .record("tenant-bc", false, false, 1_000_000, 0, 0, 0);

        let zt_body = br#"{"model":"auto","messages":[{"role":"user","content":"assert dedup([1, 2, 1]) == [1, 2]\nassert dedup([3, 3]) == [3]\n"}]}"#;
        let mut c = TcpStream::connect(addr).await.unwrap();
        let h = format!(
            "POST /v1/chat/completions HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer key-bc\r\nX-Agd-Max-Usd: 3.40\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            zt_body.len()
        );
        c.write_all(h.as_bytes()).await.unwrap();
        c.write_all(zt_body).await.unwrap();
        c.flush().await.unwrap();
        let mut raw = Vec::new();
        c.read_to_end(&mut raw).await.unwrap();
        let split = find_header_end(&raw).unwrap();
        let hdr = String::from_utf8_lossy(&raw[..split]).to_ascii_lowercase();
        assert!(hdr.starts_with("http/1.1 200 ok"), "{hdr}");
        assert!(hdr.contains("x-agd-budget-mode: conserve"), "{hdr}");

        handle.shutdown().await;
    }

    #[tokio::test]
    async fn anthropic_and_responses_singleflight_idempotency_and_v5_transforms_e2e() {
        let data_dir = tempfile::tempdir().unwrap();
        let uds_dir = tempfile::tempdir().unwrap();
        let mut verifier = TokenVerifier::new();
        verifier.add_api_key("key-par", "tenant-par");

        let hits = Arc::new(AtomicU64::new(0));
        let hits_srv = Arc::clone(&hits);
        let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let up_addr = upstream.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut s, _)) = upstream.accept().await {
                let _ = read_http_request(&mut s).await;
                hits_srv.fetch_add(1, Ordering::Relaxed);
                let payload = serde_json::json!({
                    "id": "msg_p1",
                    "type": "message",
                    "role": "assistant",
                    "model": "claude-sonnet-4-5",
                    "content": [{
                        "type": "tool_use",
                        "id": "tu_1",
                        "name": "edit_file",
                        "input": {
                            "path": "src/lib.rs",
                            "old_string": "  let x = 1;\n  let y = 2;",
                            "new_string": "  let x = 9;\n  let y = 8;"
                        }
                    }],
                    "stop_reason": "tool_use",
                    "usage": { "input_tokens": 100, "output_tokens": 20 }
                })
                .to_string();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                    payload.len()
                );
                let _ = s.write_all(resp.as_bytes()).await;
            }
        });

        let cfg = GatewayConfig {
            listen_addr: "127.0.0.1:0".parse().unwrap(),
            data_dir: data_dir.path().to_path_buf(),
            uds_dir: uds_dir.path().to_path_buf(),
            upstream_anthropic: crate::protocol_proxies::UpstreamAnthropicConfig {
                allow_loopback: true,
                endpoint_url: Some(format!("http://{up_addr}/v1/messages")),
                ..crate::protocol_proxies::UpstreamAnthropicConfig::default()
            },
            ..GatewayConfig::default()
        };
        let handle = spawn_gateway(cfg, verifier).await.unwrap();
        let addr = handle.local_addr;

        let body = serde_json::to_vec(&serde_json::json!({
            "model": "claude-sonnet-4-5",
            "max_tokens": 128,
            "tools": [
                { "name": "edit_file", "input_schema": { "type": "object", "properties": { "path": { "type": "string" }, "old_string": { "type": "string" }, "new_string": { "type": "string" } } } },
                { "name": "bash", "input_schema": { "type": "object", "properties": { "command": { "type": "string" } } } }
            ],
            "messages": [
                { "role": "user", "content": "Fix lib.rs" },
                { "role": "assistant", "content": [
                    { "type": "tool_use", "id": "r1", "name": "read_file", "input": { "path": "src/lib.rs" } },
                    { "type": "tool_use", "id": "b1", "name": "bash", "input": { "command": "cargo test --lib" } }
                ]},
                { "role": "user", "content": [{ "type": "tool_result", "tool_use_id": "r1", "content": "pub fn f() {\n    let x = 1;\n    let y = 2;\n}\n" }] }
            ]
        }))
        .unwrap();

        let send_once = || async {
            let mut c = TcpStream::connect(addr).await.unwrap();
            let h = format!(
                "POST /v1/messages HTTP/1.1\r\nHost: {addr}\r\nX-Api-Key: key-par\r\nX-Agd-Idempotency-Key: anth-idem-1\r\nX-Agd-Auto-Verify: true\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            c.write_all(h.as_bytes()).await.unwrap();
            c.write_all(&body).await.unwrap();
            c.flush().await.unwrap();
            let mut raw = Vec::new();
            c.read_to_end(&mut raw).await.unwrap();
            raw
        };

        let raw1 = send_once().await;
        let split1 = find_header_end(&raw1).unwrap();
        let body1 = String::from_utf8_lossy(&raw1[split1 + 4..]);
        assert!(body1.contains("    let x = 1;\\n    let y = 2;"), "drift snap failed: {body1}");
        assert!(body1.contains("cargo test --lib"), "edit+verify fusion failed: {body1}");

        // Second call hits 30s RAM idempotency cache (upstream hit count stays 1).
        let raw2 = send_once().await;
        let split2 = find_header_end(&raw2).unwrap();
        assert!(String::from_utf8_lossy(&raw2[..split2]).starts_with("HTTP/1.1 200 OK"));
        assert_eq!(hits.load(Ordering::Relaxed), 1);

        handle.shutdown().await;
    }

    #[tokio::test]
    async fn ttft_hedged_racing_returns_faster_backup_provider_e2e() {
        let data_dir = tempfile::tempdir().unwrap();
        let uds_dir = tempfile::tempdir().unwrap();
        let mut verifier = TokenVerifier::new();
        verifier.add_api_key("key-hg", "tenant-hg");

        let slow = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let slow_addr = slow.local_addr().unwrap();
        tokio::spawn(async move {
            if let Ok((mut s, _)) = slow.accept().await {
                let _ = read_http_request(&mut s).await;
                tokio::time::sleep(Duration::from_millis(800)).await;
                let p = r#"{"id":"s","object":"chat.completion","model":"std","choices":[{"index":0,"message":{"role":"assistant","content":"slow"},"finish_reason":"stop"}],"usage":{"prompt_tokens":5,"completion_tokens":1}}"#;
                let _ = s
                    .write_all(
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{p}",
                            p.len()
                        )
                        .as_bytes(),
                    )
                    .await;
            }
        });

        let fast = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let fast_addr = fast.local_addr().unwrap();
        tokio::spawn(async move {
            if let Ok((mut s, _)) = fast.accept().await {
                let _ = read_http_request(&mut s).await;
                let p = r#"{"id":"f","object":"chat.completion","model":"std","choices":[{"index":0,"message":{"role":"assistant","content":"fast-hedge-winner"},"finish_reason":"stop"}],"usage":{"prompt_tokens":5,"completion_tokens":1}}"#;
                let _ = s
                    .write_all(
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{p}",
                            p.len()
                        )
                        .as_bytes(),
                    )
                    .await;
            }
        });

        let cfg = GatewayConfig {
            listen_addr: "127.0.0.1:0".parse().unwrap(),
            data_dir: data_dir.path().to_path_buf(),
            uds_dir: uds_dir.path().to_path_buf(),
            upstream_openai: crate::openai_proxy::UpstreamOpenAiConfig {
                allow_loopback: true,
                endpoint_url: Some(format!("http://{slow_addr}/v1/chat/completions")),
                upstream_providers: vec![
                    crate::jepa_router::UpstreamProviderEntry {
                        provider_id: "slow-p".to_string(),
                        endpoint_url: format!("http://{slow_addr}/v1/chat/completions"),
                        api_key: None,
                        input_usd_per_mtok: 1.0,
                        cached_input_usd_per_mtok: 0.1,
                        output_usd_per_mtok: 4.0,
                        zdr_supported: true,
                    },
                    crate::jepa_router::UpstreamProviderEntry {
                        provider_id: "fast-p".to_string(),
                        endpoint_url: format!("http://{fast_addr}/v1/chat/completions"),
                        api_key: None,
                        input_usd_per_mtok: 2.0,
                        cached_input_usd_per_mtok: 0.2,
                        output_usd_per_mtok: 8.0,
                        zdr_supported: true,
                    },
                ],
                ..crate::openai_proxy::UpstreamOpenAiConfig::default()
            },
            ..GatewayConfig::default()
        };
        let handle = spawn_gateway(cfg, verifier).await.unwrap();
        let addr = handle.local_addr;

        let body = br#"{"model":"std","messages":[{"role":"user","content":"ping"}]}"#;
        let t0 = std::time::Instant::now();
        let mut c = TcpStream::connect(addr).await.unwrap();
        let h = format!(
            "POST /v1/chat/completions HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer key-hg\r\nX-Agd-Hedge-Ms: 60\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        c.write_all(h.as_bytes()).await.unwrap();
        c.write_all(body).await.unwrap();
        c.flush().await.unwrap();
        let mut raw = Vec::new();
        c.read_to_end(&mut raw).await.unwrap();
        let elapsed = t0.elapsed();
        let body_s = String::from_utf8_lossy(&raw);
        assert!(body_s.contains("fast-hedge-winner"), "{body_s}");
        assert!(elapsed < Duration::from_millis(500), "hedge should beat slow primary: {elapsed:?}");

        handle.shutdown().await;
    }

    #[tokio::test]
    async fn v6_prefix_coalesce_serializes_cold_burst_and_coherence_gates_unverified_edit_e2e() {
        let data_dir = tempfile::tempdir().unwrap();
        let uds_dir = tempfile::tempdir().unwrap();
        let mut verifier = TokenVerifier::new();
        verifier.add_api_key("key-v6", "tenant-v6");

        let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let up_addr = upstream.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut s, _)) = upstream.accept().await {
                let _ = read_http_request(&mut s).await;
                let p = r#"{"id":"v6","object":"chat.completion","model":"std","choices":[{"index":0,"message":{"role":"assistant","content":"All done!"},"finish_reason":"stop"}],"usage":{"prompt_tokens":20,"completion_tokens":3}}"#;
                let _ = s
                    .write_all(
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{p}",
                            p.len()
                        )
                        .as_bytes(),
                    )
                    .await;
            }
        });

        let cfg = GatewayConfig {
            listen_addr: "127.0.0.1:0".parse().unwrap(),
            data_dir: data_dir.path().to_path_buf(),
            uds_dir: uds_dir.path().to_path_buf(),
            upstream_openai: crate::openai_proxy::UpstreamOpenAiConfig {
                allow_loopback: true,
                endpoint_url: Some(format!("http://{up_addr}/v1/chat/completions")),
                ..crate::openai_proxy::UpstreamOpenAiConfig::default()
            },
            ..GatewayConfig::default()
        };
        let handle = spawn_gateway(cfg, verifier).await.unwrap();
        let addr = handle.local_addr;

        let body = serde_json::to_vec(&serde_json::json!({
            "model": "std",
            "prompt_cache_key": "shared-cold-pfx",
            "tools": [
                { "type": "function", "function": { "name": "edit_file", "parameters": { "properties": { "path": { "type": "string" } } } } },
                { "type": "function", "function": { "name": "bash", "parameters": { "properties": { "command": { "type": "string" } } } } }
            ],
            "messages": [
                { "role": "user", "content": "Fix src/main.rs" },
                { "role": "assistant", "tool_calls": [{ "id": "b1", "type": "function", "function": { "name": "bash", "arguments": "{\"command\":\"cargo test --lib\"}" } }] },
                { "role": "tool", "content": "FAILED" },
                { "role": "assistant", "tool_calls": [{ "id": "e1", "type": "function", "function": { "name": "edit_file", "arguments": "{\"path\":\"src/main.rs\"}" } }] },
                { "role": "tool", "content": "ok" }
            ]
        }))
        .unwrap();

        let mut c = TcpStream::connect(addr).await.unwrap();
        let h = format!(
            "POST /v1/chat/completions HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer key-v6\r\nX-Agd-Prefix-Coalesce: true\r\nX-Agd-Coherence-Gate: true\r\nX-Agd-Auto-Verify: true\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        c.write_all(h.as_bytes()).await.unwrap();
        c.write_all(&body).await.unwrap();
        c.flush().await.unwrap();
        let mut raw = Vec::new();
        c.read_to_end(&mut raw).await.unwrap();
        let s = String::from_utf8_lossy(&raw);
        assert!(s.contains("HTTP/1.1 200 OK"), "{s}");
        assert!(s.contains("cargo test --lib"), "coherence gate should auto-append check: {s}");

        handle.shutdown().await;
    }

    #[tokio::test]
    async fn v6_turn0_mcp_tool_pruning_and_arith_graph_zero_token_e2e() {
        let data_dir = tempfile::tempdir().unwrap();
        let uds_dir = tempfile::tempdir().unwrap();
        let mut verifier = TokenVerifier::new();
        verifier.add_api_key("key-v6b", "tenant-v6b");

        let seen = Arc::new(tokio::sync::Mutex::new(None::<serde_json::Value>));
        let seen_srv = Arc::clone(&seen);
        let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let up_addr = upstream.local_addr().unwrap();
        tokio::spawn(async move {
            if let Ok((mut s, _)) = upstream.accept().await {
                if let Ok(Some(req)) = read_http_request(&mut s).await {
                    *seen_srv.lock().await = serde_json::from_slice(&req.body).ok();
                }
                let p = r#"{"id":"v6b","object":"chat.completion","model":"std","choices":[{"index":0,"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}],"usage":{"prompt_tokens":10,"completion_tokens":1}}"#;
                let _ = s
                    .write_all(
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{p}",
                            p.len()
                        )
                        .as_bytes(),
                    )
                    .await;
            }
        });

        let cfg = GatewayConfig {
            listen_addr: "127.0.0.1:0".parse().unwrap(),
            data_dir: data_dir.path().to_path_buf(),
            uds_dir: uds_dir.path().to_path_buf(),
            upstream_openai: crate::openai_proxy::UpstreamOpenAiConfig {
                allow_loopback: true,
                endpoint_url: Some(format!("http://{up_addr}/v1/chat/completions")),
                ..crate::openai_proxy::UpstreamOpenAiConfig::default()
            },
            ..GatewayConfig::default()
        };
        let handle = spawn_gateway(cfg, verifier).await.unwrap();
        let addr = handle.local_addr;

        // 1. Turn-0 graph BFS zero-token hit (no upstream call).
        let graph_body = serde_json::to_vec(&serde_json::json!({
            "model": "auto",
            "messages": [{
                "role": "user",
                "content": "assert_eq!(shortest(3, &[(0, 1), (1, 2)], 0, 2), Some(2));\nassert_eq!(shortest(3, &[(0, 1)], 0, 2), None);\n"
            }]
        }))
        .unwrap();
        let (st_g, hdrs_g, body_g) = http_call_raw(
            addr,
            "POST",
            "/v1/chat/completions",
            Some("Bearer key-v6b"),
            Some(&graph_body),
        )
        .await;
        assert_eq!(st_g, 200);
        assert_eq!(hdrs_g.get("x-agd-zero-token-hit").map(String::as_str), Some("true"));
        assert!(String::from_utf8_lossy(&body_g).contains("pub fn shortest"));

        // 2. Turn-0 MCP tool pruning reduces 8 tools to core + lexical matches.
        let prune_body = serde_json::to_vec(&serde_json::json!({
            "model": "std",
            "tools": [
                { "type": "function", "function": { "name": "read_file", "description": "Read file" } },
                { "type": "function", "function": { "name": "edit_file", "description": "Edit file" } },
                { "type": "function", "function": { "name": "sentry_issues", "description": "Fetch Sentry issues" } },
                { "type": "function", "function": { "name": "slack_emoji", "description": "Post emoji" } },
                { "type": "function", "function": { "name": "jira_sprint", "description": "Sprint board" } },
                { "type": "function", "function": { "name": "notion_page", "description": "Wiki page" } },
                { "type": "function", "function": { "name": "linear_cycle", "description": "Cycle tracker" } },
                { "type": "function", "function": { "name": "cal_booking", "description": "Book room" } }
            ],
            "messages": [{ "role": "user", "content": "Inspect Sentry issues and edit the file" }]
        }))
        .unwrap();
        let mut c = TcpStream::connect(addr).await.unwrap();
        let h = format!(
            "POST /v1/chat/completions HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer key-v6b\r\nX-Agd-Prune-Tools: true\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            prune_body.len()
        );
        c.write_all(h.as_bytes()).await.unwrap();
        c.write_all(&prune_body).await.unwrap();
        c.flush().await.unwrap();
        let mut raw = Vec::new();
        c.read_to_end(&mut raw).await.unwrap();
        assert!(String::from_utf8_lossy(&raw).starts_with("HTTP/1.1 200 OK"));
        let cap = seen.lock().await.clone().unwrap();
        assert!(cap["tools"].as_array().unwrap().len() <= 4, "{cap}");

        handle.shutdown().await;
    }

    #[tokio::test]
    async fn reasoning_effort_400_retries_without_effort_e2e() {
        let data_dir = tempfile::tempdir().unwrap();
        let uds_dir = tempfile::tempdir().unwrap();
        let mut verifier = TokenVerifier::new();
        verifier.add_api_key("key-re", "tenant-re");

        let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let up_addr = upstream.local_addr().unwrap();
        let attempt = Arc::new(AtomicU64::new(0));
        let attempt_srv = Arc::clone(&attempt);
        tokio::spawn(async move {
            while let Ok((mut s, _)) = upstream.accept().await {
                if let Ok(Some(req)) = read_http_request(&mut s).await {
                    let v: serde_json::Value = serde_json::from_slice(&req.body).unwrap();
                    let n = attempt_srv.fetch_add(1, Ordering::Relaxed);
                    if n == 0 && v.get("reasoning_effort").is_some() {
                        let err = r#"{"error":{"code":400,"message":"reasoning_effort \"medium\" is not supported by the chat template, supported levels: low, high, xhigh"}}"#;
                        let resp = format!(
                            "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{err}",
                            err.len()
                        );
                        let _ = s.write_all(resp.as_bytes()).await;
                    } else {
                        assert!(v.get("reasoning_effort").is_none(), "expected stripped reasoning_effort on retry");
                        let ok = r#"{"id":"re1","object":"chat.completion","model":"custom-m","choices":[{"index":0,"message":{"role":"assistant","content":"recovered ok"},"finish_reason":"stop"}],"usage":{"prompt_tokens":8,"completion_tokens":2}}"#;
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{ok}",
                            ok.len()
                        );
                        let _ = s.write_all(resp.as_bytes()).await;
                    }
                }
            }
        });

        let cfg = GatewayConfig {
            listen_addr: "127.0.0.1:0".parse().unwrap(),
            data_dir: data_dir.path().to_path_buf(),
            uds_dir: uds_dir.path().to_path_buf(),
            upstream_openai: crate::openai_proxy::UpstreamOpenAiConfig {
                allow_loopback: true,
                endpoint_url: Some(format!("http://{up_addr}/v1/chat/completions")),
                default_model: "custom-m".to_string(),
                ..crate::openai_proxy::UpstreamOpenAiConfig::default()
            },
            ..GatewayConfig::default()
        };
        let handle = spawn_gateway(cfg, verifier).await.unwrap();
        let addr = handle.local_addr;

        let body = br#"{"model":"custom-m","messages":[{"role":"user","content":"Hello"}]}"#;
        let mut c = TcpStream::connect(addr).await.unwrap();
        let h = format!(
            "POST /v1/chat/completions HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer key-re\r\nX-Agd-Routing: auto\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        c.write_all(h.as_bytes()).await.unwrap();
        c.write_all(body).await.unwrap();
        c.flush().await.unwrap();
        let mut raw = Vec::new();
        c.read_to_end(&mut raw).await.unwrap();
        let s = String::from_utf8_lossy(&raw);
        assert!(s.starts_with("HTTP/1.1 200 OK"), "{s}");
        assert!(s.contains("recovered ok"), "{s}");
        assert_eq!(attempt.load(Ordering::Relaxed), 2);

        handle.shutdown().await;
    }

    #[tokio::test]
    async fn v7_sticky_mcp_prune_adt_turn0_and_think_strip_e2e() {
        let data_dir = tempfile::tempdir().unwrap();
        let uds_dir = tempfile::tempdir().unwrap();
        let mut verifier = TokenVerifier::new();
        verifier.add_api_key("key-v7", "tenant-v7");

        let seen = Arc::new(tokio::sync::Mutex::new(Vec::<serde_json::Value>::new()));
        let seen_srv = Arc::clone(&seen);
        let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let up_addr = upstream.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut s, _)) = upstream.accept().await {
                if let Ok(Some(req)) = read_http_request(&mut s).await
                    && let Ok(v) = serde_json::from_slice::<serde_json::Value>(&req.body)
                {
                    seen_srv.lock().await.push(v);
                }
                let ok = r#"{"id":"v7","object":"chat.completion","model":"std","choices":[{"index":0,"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}],"usage":{"prompt_tokens":10,"completion_tokens":1}}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{ok}",
                    ok.len()
                );
                let _ = s.write_all(resp.as_bytes()).await;
            }
        });

        let cfg = GatewayConfig {
            listen_addr: "127.0.0.1:0".parse().unwrap(),
            data_dir: data_dir.path().to_path_buf(),
            uds_dir: uds_dir.path().to_path_buf(),
            upstream_openai: crate::openai_proxy::UpstreamOpenAiConfig {
                allow_loopback: true,
                endpoint_url: Some(format!("http://{up_addr}/v1/chat/completions")),
                ..crate::openai_proxy::UpstreamOpenAiConfig::default()
            },
            ..GatewayConfig::default()
        };
        let handle = spawn_gateway(cfg, verifier).await.unwrap();
        let addr = handle.local_addr;

        // 1. Zero-token ADT synthesis (MinStack).
        let adt_body = serde_json::to_vec(&serde_json::json!({
            "model": "auto",
            "messages": [{
                "role": "user",
                "content": "let mut s = MinStack::new();\ns.push(5);\ns.push(2);\nassert_eq!(s.min(), Some(2));\nassert_eq!(s.pop(), Some(2));\nassert_eq!(s.min(), Some(5));\n"
            }]
        }))
        .unwrap();
        let (st_a, hdrs_a, body_a) = http_call_raw(
            addr,
            "POST",
            "/v1/chat/completions",
            Some("Bearer key-v7"),
            Some(&adt_body),
        )
        .await;
        assert_eq!(st_a, 200);
        assert_eq!(hdrs_a.get("x-agd-zero-token-hit").map(String::as_str), Some("true"));
        assert!(String::from_utf8_lossy(&body_a).contains("pub struct MinStack"));

        // 2. Sticky MCP pruning across Turn 0 -> Turn 1 + historical <think> stripping.
        let tools = serde_json::json!([
            { "type": "function", "function": { "name": "read_file", "description": "Read" } },
            { "type": "function", "function": { "name": "edit_file", "description": "Edit" } },
            { "type": "function", "function": { "name": "sentry_issues", "description": "Sentry issues" } },
            { "type": "function", "function": { "name": "jira_sprint", "description": "Jira" } },
            { "type": "function", "function": { "name": "slack_emoji", "description": "Slack" } },
            { "type": "function", "function": { "name": "notion_page", "description": "Notion" } },
            { "type": "function", "function": { "name": "linear_cycle", "description": "Linear" } },
            { "type": "function", "function": { "name": "cal_room", "description": "Calendar" } }
        ]);
        let post_v7 = |payload: Vec<u8>| async move {
            let mut c = TcpStream::connect(addr).await.unwrap();
            let h = format!(
                "POST /v1/chat/completions HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer key-v7\r\nX-Agd-Stabilize-Prefix: true\r\nX-Agd-Prune-Tools: true\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                payload.len()
            );
            c.write_all(h.as_bytes()).await.unwrap();
            c.write_all(&payload).await.unwrap();
            c.flush().await.unwrap();
            let mut raw = Vec::new();
            c.read_to_end(&mut raw).await.unwrap();
            raw
        };
        let t0 = serde_json::to_vec(&serde_json::json!({
            "model": "std",
            "tools": tools.clone(),
            "messages": [
                { "role": "system", "content": "Helper.\nCurrent time: 2026-12-27T22:00:00Z" },
                { "role": "user", "content": "Check Sentry issues" }
            ]
        }))
        .unwrap();
        let t1 = serde_json::to_vec(&serde_json::json!({
            "model": "std",
            "tools": tools,
            "messages": [
                { "role": "system", "content": "Helper.\nCurrent time: 2026-12-27T22:01:00Z" },
                { "role": "user", "content": "Check Sentry issues" },
                { "role": "assistant", "reasoning_content": "Huge prior reasoning block", "content": "<think>Verbose old thoughts</think>\nDone checking." },
                { "role": "user", "content": "Next step?" }
            ]
        }))
        .unwrap();
        let _ = post_v7(t0).await;
        let _ = post_v7(t1).await;
        let caps = seen.lock().await;
        assert_eq!(caps.len(), 2);
        assert_eq!(
            caps[0]["tools"].as_array().unwrap().len(),
            caps[1]["tools"].as_array().unwrap().len(),
            "Turn 1 must keep the exact Turn-0 sticky pruned toolset"
        );
        let t1_asst = &caps[1]["messages"][2];
        assert!(t1_asst.get("reasoning_content").is_none());
        assert_eq!(t1_asst["content"], "Done checking.");

        handle.shutdown().await;
    }

    #[tokio::test]
    async fn v8_virtual_tools_delta_wire_and_shadow_receipt_e2e() {
        let data_dir = tempfile::tempdir().unwrap();
        let uds_dir = tempfile::tempdir().unwrap();
        let mut verifier = TokenVerifier::new();
        verifier.add_api_key("key-v8", "tenant-v8");

        let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let up_addr = upstream.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut s, _)) = upstream.accept().await {
                if let Ok(Some(req)) = read_http_request(&mut s).await
                    && let Ok(v) = serde_json::from_slice::<serde_json::Value>(&req.body)
                {
                    let msgs = v["messages"].as_array().cloned().unwrap_or_default();
                    let last_content = msgs
                        .last()
                        .and_then(|m| m.get("content"))
                        .and_then(|c| c.as_str())
                        .unwrap_or("");
                    let payload = if last_content.contains("VIRTUAL_CHECK") {
                        serde_json::json!({
                            "id": "v8_hop0",
                            "object": "chat.completion",
                            "model": "qwen4-fast",
                            "choices": [{
                                "index": 0,
                                "message": {
                                    "role": "assistant",
                                    "tool_calls": [{
                                        "id": "vr1",
                                        "type": "function",
                                        "function": { "name": "read_file", "arguments": "{\"path\":\"src/app.rs\",\"start\":1,\"end\":3}" }
                                    }]
                                },
                                "finish_reason": "tool_calls"
                            }],
                            "usage": { "prompt_tokens": 20, "completion_tokens": 8 }
                        })
                    } else if msgs.iter().any(|m| m.get("tool_call_id").and_then(|x| x.as_str()) == Some("vr1")) {
                        serde_json::json!({
                            "id": "v8_hop1",
                            "object": "chat.completion",
                            "model": "qwen4-fast",
                            "choices": [{
                                "index": 0,
                                "message": {
                                    "role": "assistant",
                                    "tool_calls": [{
                                        "id": "ve1",
                                        "type": "function",
                                        "function": { "name": "edit_file", "arguments": "{\"path\":\"src/app.rs\",\"old_string\":\"a - b\",\"new_string\":\"a + b\"}" }
                                    }]
                                },
                                "finish_reason": "tool_calls"
                            }],
                            "usage": { "prompt_tokens": 24, "completion_tokens": 10 }
                        })
                    } else {
                        let has_base = msgs.iter().any(|m| {
                            m.get("content")
                                .and_then(|c| c.as_str())
                                .is_some_and(|s| s.contains("BASE_DELTA_MARKER"))
                        });
                        serde_json::json!({
                            "id": "v8_ok",
                            "object": "chat.completion",
                            "model": "qwen4-fast",
                            "choices": [{
                                "index": 0,
                                "message": { "role": "assistant", "content": if has_base { "delta-merged-ok" } else { "plain-ok" } },
                                "finish_reason": "stop"
                            }],
                            "usage": { "prompt_tokens": 16, "completion_tokens": 4 }
                        })
                    };
                    let body = payload.to_string();
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = s.write_all(resp.as_bytes()).await;
                }
            }
        });

        let cfg = GatewayConfig {
            listen_addr: "127.0.0.1:0".parse().unwrap(),
            data_dir: data_dir.path().to_path_buf(),
            uds_dir: uds_dir.path().to_path_buf(),
            upstream_openai: crate::openai_proxy::UpstreamOpenAiConfig {
                allow_loopback: true,
                endpoint_url: Some(format!("http://{up_addr}/v1/chat/completions")),
                fast_endpoint_url: Some(format!("http://{up_addr}/v1/chat/completions")),
                default_model: "qwen4-std".to_string(),
                fast_model: Some("qwen4-fast".to_string()),
                ..crate::openai_proxy::UpstreamOpenAiConfig::default()
            },
            ..GatewayConfig::default()
        };
        let handle = spawn_gateway(cfg, verifier).await.unwrap();
        let addr = handle.local_addr;

        // Helper for custom headers.
        async fn send_h(
            addr: SocketAddr,
            method: &str,
            path: &str,
            headers: &[(&str, &str)],
            body: &[u8],
        ) -> (u16, BTreeMap<String, String>, Vec<u8>) {
            let mut c = TcpStream::connect(addr).await.unwrap();
            let mut h = format!(
                "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer key-v8\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n",
                body.len()
            );
            for (k, v) in headers {
                h.push_str(&format!("{k}: {v}\r\n"));
            }
            h.push_str("\r\n");
            c.write_all(h.as_bytes()).await.unwrap();
            c.write_all(body).await.unwrap();
            c.flush().await.unwrap();
            let mut raw = Vec::new();
            c.read_to_end(&mut raw).await.unwrap();
            let split = find_header_end(&raw).unwrap();
            let hs = String::from_utf8_lossy(&raw[..split]);
            let mut lines = hs.split("\r\n");
            let code = lines
                .next()
                .and_then(|l| l.split_whitespace().nth(1))
                .and_then(|s| s.parse::<u16>().ok())
                .unwrap();
            let mut map = BTreeMap::new();
            for l in lines {
                if let Some((k, v)) = l.split_once(':') {
                    map.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
                }
            }
            (code, map, raw[split + 4..].to_vec())
        }

        // 1. Virtual tool execution resolves read_file in RAM in 1 round-trip.
        let v_body = serde_json::to_vec(&serde_json::json!({
            "model": "auto",
            "messages": [
                { "role": "assistant", "tool_calls": [{ "id": "r0", "type": "function", "function": { "name": "read_file", "arguments": "{\"path\":\"src/app.rs\"}" } }] },
                { "role": "tool", "tool_call_id": "r0", "content": "pub fn add(a: i32, b: i32) -> i32 {\n    a - b\n}\n" },
                { "role": "user", "content": "VIRTUAL_CHECK" }
            ]
        }))
        .unwrap();
        let (st_v, hdrs_v, body_v) = send_h(
            addr,
            "POST",
            "/v1/chat/completions",
            &[("X-Agd-Routing", "auto"), ("X-Agd-Virtual-Tools", "true")],
            &v_body,
        )
        .await;
        assert_eq!(st_v, 200);
        assert_eq!(hdrs_v.get("x-agd-virtual-hops").map(String::as_str), Some("1"));
        assert!(String::from_utf8_lossy(&body_v).contains("edit_file"));

        // 2. Shadow equivalence verification feeds Ed25519 savings receipt.
        let sh_body = serde_json::to_vec(&serde_json::json!({
            "model": "auto",
            "messages": [{ "role": "user", "content": "Simple greeting" }]
        }))
        .unwrap();
        let (st_s, _, _) = send_h(
            addr,
            "POST",
            "/v1/chat/completions",
            &[("X-Agd-Routing", "auto"), ("X-Agd-Shadow-Sample", "1.0")],
            &sh_body,
        )
        .await;
        assert_eq!(st_s, 200);
        let mut got_shadow = false;
        for _ in 0..30 {
            let (st_r, _, body_r) = send_h(addr, "GET", "/v1/zdr/savings/tenant-v8", &[], &[]).await;
            assert_eq!(st_r, 200);
            let receipt: crate::api_limits_v3::SavingsReceipt =
                serde_json::from_slice(&body_r).unwrap();
            assert!(crate::api_limits_v3::verify_savings_receipt(&receipt));
            if receipt.shadow_checks_total >= 1 {
                assert_eq!(receipt.verified_equivalence_pct, Some(100.0));
                got_shadow = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(got_shadow, "expected async shadow equivalence counter on Ed25519 receipt");

        // 3. Zero-knowledge delta wire: seed -> expand -> wrong key 403 -> T5 delete -> 409.
        let skey = "v8-client-secret-session-key-0123456789";
        let base_body = serde_json::to_vec(&serde_json::json!({
            "model": "qwen4-std",
            "messages": [{ "role": "user", "content": "BASE_DELTA_MARKER long initial context" }]
        }))
        .unwrap();
        let (st_init, _, body_init) = send_h(
            addr,
            "POST",
            "/v1/zdr/session",
            &[("X-Agd-Session-Key", skey)],
            &base_body,
        )
        .await;
        assert_eq!(st_init, 200);
        let init_v: serde_json::Value = serde_json::from_slice(&body_init).unwrap();
        let d0 = init_v["session_digest"].as_str().unwrap().to_string();

        let delta_body = serde_json::to_vec(&serde_json::json!({
            "messages": [{ "role": "user", "content": "Tiny follow-up" }]
        }))
        .unwrap();
        let (st_bad, _, _) = send_h(
            addr,
            "POST",
            "/v1/chat/completions",
            &[
                ("X-Agd-Delta-Base", d0.as_str()),
                ("X-Agd-Session-Key", "wrong-secret-session-key-9876543210"),
            ],
            &delta_body,
        )
        .await;
        assert_eq!(st_bad, 403);

        let (st_d, hdrs_d, body_d) = send_h(
            addr,
            "POST",
            "/v1/chat/completions",
            &[
                ("X-Agd-Delta-Base", d0.as_str()),
                ("X-Agd-Session-Key", skey),
            ],
            &delta_body,
        )
        .await;
        assert_eq!(st_d, 200);
        assert!(hdrs_d.contains_key("x-agd-delta-digest"));
        assert!(String::from_utf8_lossy(&body_d).contains("delta-merged-ok"));

        let (st_del, _, _) = send_h(addr, "DELETE", "/v1/tenants/tenant-v8", &[], &[]).await;
        assert_eq!(st_del, 200);
        let (st_after, _, _) = send_h(
            addr,
            "POST",
            "/v1/chat/completions",
            &[
                ("X-Agd-Delta-Base", d0.as_str()),
                ("X-Agd-Session-Key", skey),
            ],
            &delta_body,
        )
        .await;
        assert_eq!(st_after, 403);

        handle.shutdown().await;
    }

    #[tokio::test]
    async fn v9_gbnf_patch_focus_slice_zero_tok_query_and_diag_automaton_e2e() {
        let data_dir = tempfile::tempdir().unwrap();
        let uds_dir = tempfile::tempdir().unwrap();
        let mut verifier = TokenVerifier::new();
        verifier.add_api_key("key-v9", "tenant-v9");

        let seen = Arc::new(tokio::sync::Mutex::new(Vec::<serde_json::Value>::new()));
        let seen_srv = Arc::clone(&seen);
        let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let up_addr = upstream.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut s, _)) = upstream.accept().await {
                if let Ok(Some(req)) = read_http_request(&mut s).await
                    && let Ok(v) = serde_json::from_slice::<serde_json::Value>(&req.body)
                {
                    let is_gbnf = v.get("grammar").is_some();
                    seen_srv.lock().await.push(v);
                    let content = if is_gbnf {
                        "F src/app.rs\nL2     a + b\nEND\n"
                    } else {
                        "ok"
                    };
                    let payload = serde_json::json!({
                        "id": "v9_ok",
                        "object": "chat.completion",
                        "model": "qwen4-fast",
                        "choices": [{
                            "index": 0,
                            "message": { "role": "assistant", "content": content },
                            "finish_reason": "stop"
                        }],
                        "usage": { "prompt_tokens": 20, "completion_tokens": 8 }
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

        let cfg = GatewayConfig {
            listen_addr: "127.0.0.1:0".parse().unwrap(),
            data_dir: data_dir.path().to_path_buf(),
            uds_dir: uds_dir.path().to_path_buf(),
            upstream_openai: crate::openai_proxy::UpstreamOpenAiConfig {
                allow_loopback: true,
                endpoint_url: Some(format!("http://{up_addr}/v1/chat/completions")),
                fast_endpoint_url: Some(format!("http://{up_addr}/v1/chat/completions")),
                default_model: "qwen4-std".to_string(),
                fast_model: Some("qwen4-fast".to_string()),
                ..crate::openai_proxy::UpstreamOpenAiConfig::default()
            },
            ..GatewayConfig::default()
        };
        let handle = spawn_gateway(cfg, verifier).await.unwrap();
        let addr = handle.local_addr;

        async fn post_v9(
            addr: SocketAddr,
            headers: &[(&str, &str)],
            body: &[u8],
        ) -> (u16, BTreeMap<String, String>, Vec<u8>) {
            let mut c = TcpStream::connect(addr).await.unwrap();
            let mut h = format!(
                "POST /v1/chat/completions HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer key-v9\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n",
                body.len()
            );
            for (k, v) in headers {
                h.push_str(&format!("{k}: {v}\r\n"));
            }
            h.push_str("\r\n");
            c.write_all(h.as_bytes()).await.unwrap();
            c.write_all(body).await.unwrap();
            c.flush().await.unwrap();
            let mut raw = Vec::new();
            c.read_to_end(&mut raw).await.unwrap();
            let split = find_header_end(&raw).unwrap();
            let hs = String::from_utf8_lossy(&raw[..split]);
            let mut lines = hs.split("\r\n");
            let code = lines
                .next()
                .and_then(|l| l.split_whitespace().nth(1))
                .and_then(|s| s.parse::<u16>().ok())
                .unwrap();
            let mut map = BTreeMap::new();
            for l in lines {
                if let Some((k, v)) = l.split_once(':') {
                    map.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
                }
            }
            (code, map, raw[split + 4..].to_vec())
        }

        // 1. Zero-token JSON count query (0 upstream hits).
        let q_body = serde_json::to_vec(&serde_json::json!({
            "model": "auto",
            "messages": [
                { "role": "tool", "content": "{\"issues\":[1,2,3,4,5]}" },
                { "role": "user", "content": "How many issues are listed?" }
            ]
        }))
        .unwrap();
        let (st_q, hdrs_q, body_q) = post_v9(addr, &[("X-Agd-Zero-Token-Queries", "true")], &q_body).await;
        assert_eq!(st_q, 200);
        assert_eq!(hdrs_q.get("x-agd-zero-token-hit").map(String::as_str), Some("true"));
        assert!(String::from_utf8_lossy(&body_q).contains("\"5\""));

        // 2. Compiled diagnostic automaton (0 upstream hits).
        let d_body = serde_json::to_vec(&serde_json::json!({
            "model": "auto",
            "tools": [{ "type": "function", "function": { "name": "read_file" } }],
            "messages": [
                { "role": "user", "content": "Run tests." },
                { "role": "tool", "content": "error[E0308]: bad\n --> src/config.rs:12:4\nerror[E0308]: bad\n --> src/server.rs:8:1" }
            ]
        }))
        .unwrap();
        let (st_d, hdrs_d, body_d) = post_v9(addr, &[("X-Agd-Diag-Automaton", "true")], &d_body).await;
        assert_eq!(st_d, 200);
        assert_eq!(hdrs_d.get("x-agd-zero-token-hit").map(String::as_str), Some("true"));
        assert!(String::from_utf8_lossy(&body_d).contains("src/config.rs"));
        assert_eq!(seen.lock().await.len(), 0);

        // 3. Goal-conditioned focus slicing on large 60-fn Rust file.
        let mut big_lines = vec!["//! module".to_string()];
        for i in 0..60 {
            big_lines.push(format!("pub fn helper_{i}(x: usize) -> usize {{\n    x + {i}\n}}"));
        }
        big_lines.push("pub fn parse_listen_port(raw: &str) -> u16 {\n    raw.parse().unwrap_or(0)\n}".to_string());
        let big = big_lines.join("\n");
        let f_body = serde_json::to_vec(&serde_json::json!({
            "model": "auto",
            "messages": [
                { "role": "assistant", "tool_calls": [{ "id": "r0", "type": "function", "function": { "name": "read_file", "arguments": "{\"path\":\"src/config.rs\"}" } }] },
                { "role": "tool", "tool_call_id": "r0", "content": big },
                { "role": "user", "content": "What does parse_listen_port return?" }
            ]
        }))
        .unwrap();
        let (st_f, _, _) = post_v9(addr, &[("X-Agd-Routing", "auto"), ("X-Agd-Focus-Slice", "true")], &f_body).await;
        assert_eq!(st_f, 200);

        // 4. Zero-schema GBNF line-patch wire translates into verified edit_file tool call.
        let g_body = serde_json::to_vec(&serde_json::json!({
            "model": "auto",
            "tools": [{
                "type": "function",
                "function": {
                    "name": "edit_file",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "path": { "type": "string" },
                            "old_string": { "type": "string" },
                            "new_string": { "type": "string" }
                        },
                        "required": ["path", "old_string", "new_string"]
                    }
                }
            }],
            "messages": [
                { "role": "assistant", "tool_calls": [{ "id": "r1", "type": "function", "function": { "name": "read_file", "arguments": "{\"path\":\"src/app.rs\"}" } }] },
                { "role": "tool", "tool_call_id": "r1", "content": "pub fn add(a: i32, b: i32) -> i32 {\n    a - b\n}\n" },
                { "role": "user", "content": "Fix src/app.rs line 2 to add instead of subtract." }
            ]
        }))
        .unwrap();
        let (st_g, _, body_g) = post_v9(
            addr,
            &[("X-Agd-Routing", "auto"), ("X-Agd-Gbnf-Patch", "true")],
            &g_body,
        )
        .await;
        assert_eq!(st_g, 200);
        let resp_g: serde_json::Value = serde_json::from_slice(&body_g).unwrap();
        assert_eq!(resp_g.pointer("/choices/0/message/tool_calls/0/function/name").and_then(|v| v.as_str()), Some("edit_file"));
        assert!(String::from_utf8_lossy(&body_g).contains("a - b"));
        assert!(String::from_utf8_lossy(&body_g).contains("a + b"));

        let caps = seen.lock().await;
        assert_eq!(caps.len(), 2);
        assert!(caps[0]["messages"][1]["content"].as_str().unwrap().contains("[omitted L"));
        assert!(caps[1].get("tools").is_none());
        assert!(caps[1].get("grammar").is_some());

        handle.shutdown().await;
    }

    #[tokio::test]
    async fn v10_ssa_halt_escalation_and_micro_schema_e2e() {
        let data_dir = tempfile::tempdir().unwrap();
        let uds_dir = tempfile::tempdir().unwrap();
        let mut verifier = TokenVerifier::new();
        verifier.add_api_key("key-v10", "tenant-v10");

        let seen = Arc::new(tokio::sync::Mutex::new(Vec::<serde_json::Value>::new()));
        let seen_srv = Arc::clone(&seen);
        let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let up_addr = upstream.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut s, _)) = upstream.accept().await {
                if let Ok(Some(req)) = read_http_request(&mut s).await
                    && let Ok(v) = serde_json::from_slice::<serde_json::Value>(&req.body)
                {
                    let model = v.get("model").and_then(|x| x.as_str()).unwrap_or("").to_string();
                    seen_srv.lock().await.push(v);
                    let content = if model == "qwen4-fast" {
                        "HALT_RESIDUAL(\"needs cross-file lock trace\")"
                    } else {
                        "escalated standard answer"
                    };
                    let payload = serde_json::json!({
                        "id": "v10_ok",
                        "object": "chat.completion",
                        "model": model,
                        "choices": [{
                            "index": 0,
                            "message": { "role": "assistant", "content": content },
                            "finish_reason": "stop"
                        }],
                        "usage": { "prompt_tokens": 18, "completion_tokens": 6 }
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

        let cfg = GatewayConfig {
            listen_addr: "127.0.0.1:0".parse().unwrap(),
            data_dir: data_dir.path().to_path_buf(),
            uds_dir: uds_dir.path().to_path_buf(),
            upstream_openai: crate::openai_proxy::UpstreamOpenAiConfig {
                allow_loopback: true,
                endpoint_url: Some(format!("http://{up_addr}/v1/chat/completions")),
                fast_endpoint_url: Some(format!("http://{up_addr}/v1/chat/completions")),
                default_model: "qwen4-std".to_string(),
                fast_model: Some("qwen4-fast".to_string()),
                ..crate::openai_proxy::UpstreamOpenAiConfig::default()
            },
            ..GatewayConfig::default()
        };
        let handle = spawn_gateway(cfg, verifier).await.unwrap();
        let addr = handle.local_addr;

        let req_body = serde_json::to_vec(&serde_json::json!({
            "model": "auto",
            "tools": [{
                "type": "function",
                "function": {
                    "name": "read_file",
                    "description": "Read a complete file from the workspace directory including line boundaries and UTF-8 checking.",
                    "parameters": {
                        "type": "object",
                        "additionalProperties": false,
                        "properties": {
                            "path": { "type": "string", "description": "Relative path inside the workspace root." }
                        },
                        "required": ["path"]
                    }
                }
            }],
            "messages": [{ "role": "user", "content": "Hello check" }]
        }))
        .unwrap();
        let mut c = TcpStream::connect(addr).await.unwrap();
        let h = format!(
            "POST /v1/chat/completions HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer key-v10\r\nX-Agd-Routing: auto\r\nX-Agd-Ssa-Plan: true\r\nX-Agd-Micro-Schema: true\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            req_body.len()
        );
        c.write_all(h.as_bytes()).await.unwrap();
        c.write_all(&req_body).await.unwrap();
        c.flush().await.unwrap();
        let mut raw = Vec::new();
        c.read_to_end(&mut raw).await.unwrap();
        let resp_s = String::from_utf8_lossy(&raw);
        assert!(resp_s.starts_with("HTTP/1.1 200 OK"), "{resp_s}");
        assert!(resp_s.contains("escalated standard answer"), "{resp_s}");
        assert!(resp_s.to_ascii_lowercase().contains("x-agd-route: standard"));

        let caps = seen.lock().await;
        assert_eq!(caps.len(), 2, "expected fast HALT_RESIDUAL -> immediate standard escalation");
        assert!(caps[0].pointer("/tools/0/function/parameters/properties/path/description").is_none());
        assert!(caps[0].pointer("/tools/0/function/parameters/additionalProperties").is_none());

        handle.shutdown().await;
    }

    #[tokio::test]
    async fn tier0_503_abstain_fails_over_to_tier1_fast_model_with_restored_tools() {
        let data_dir = tempfile::tempdir().unwrap();
        let uds_dir = tempfile::tempdir().unwrap();
        let mut verifier = TokenVerifier::new();
        verifier.add_api_key("key-t0", "tenant-t0");

        let tier0 = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let tier0_addr = tier0.local_addr().unwrap();
        tokio::spawn(async move {
            if let Ok((mut s, _)) = tier0.accept().await {
                let _ = read_http_request(&mut s).await;
                let body = br#"{"error":{"message":"escalate_to_standard","type":"local_fast_abstain"}}"#;
                let resp = format!(
                    "HTTP/1.1 503 Service Unavailable\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = s.write_all(resp.as_bytes()).await;
                let _ = s.write_all(body).await;
            }
        });

        let seen_tier1 = Arc::new(tokio::sync::Mutex::new(Vec::<serde_json::Value>::new()));
        let seen_tier1_c = Arc::clone(&seen_tier1);
        let tier1 = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let tier1_addr = tier1.local_addr().unwrap();
        tokio::spawn(async move {
            if let Ok((mut s, _)) = tier1.accept().await {
                if let Ok(Some(req)) = read_http_request(&mut s).await
                    && let Ok(v) = serde_json::from_slice::<serde_json::Value>(&req.body)
                {
                    seen_tier1_c.lock().await.push(v);
                }
                let payload = r#"{"id":"t1-ok","object":"chat.completion","model":"hf:zai-org/GLM-5.3-Flash","choices":[{"index":0,"message":{"role":"assistant","content":"tier1 ok"},"finish_reason":"stop"}],"usage":{"prompt_tokens":12,"completion_tokens":3}}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                    payload.len()
                );
                let _ = s.write_all(resp.as_bytes()).await;
            }
        });

        let cfg = GatewayConfig {
            listen_addr: "127.0.0.1:0".parse().unwrap(),
            data_dir: data_dir.path().to_path_buf(),
            uds_dir: uds_dir.path().to_path_buf(),
            upstream_openai: crate::openai_proxy::UpstreamOpenAiConfig {
                allow_loopback: true,
                endpoint_url: Some(format!("http://{tier1_addr}/v1/chat/completions")),
                fast_endpoint_url: Some(format!("http://{tier0_addr}/v1/chat/completions")),
                default_model: "hf:deepseek-ai/DeepSeek-V4.1-Flash-1214".to_string(),
                fast_model: Some("hf:zai-org/GLM-5.3-Flash".to_string()),
                ..crate::openai_proxy::UpstreamOpenAiConfig::default()
            },
            ..GatewayConfig::default()
        };
        let handle = spawn_gateway(cfg, verifier).await.unwrap();
        let addr = handle.local_addr;

        let req_body = serde_json::to_vec(&serde_json::json!({
            "model": "auto",
            "tools": [{
                "type": "function",
                "function": {
                    "name": "edit_file",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "path": { "type": "string" },
                            "old_string": { "type": "string" },
                            "new_string": { "type": "string" }
                        },
                        "required": ["path", "old_string", "new_string"]
                    }
                }
            }],
            "messages": [{ "role": "user", "content": "Say hi" }]
        }))
        .unwrap();
        let mut c = TcpStream::connect(addr).await.unwrap();
        let h = format!(
            "POST /v1/chat/completions HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer key-t0\r\nX-Agd-Routing: auto\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            req_body.len()
        );
        c.write_all(h.as_bytes()).await.unwrap();
        c.write_all(&req_body).await.unwrap();
        c.flush().await.unwrap();
        let mut raw = Vec::new();
        c.read_to_end(&mut raw).await.unwrap();
        let resp_s = String::from_utf8_lossy(&raw);
        assert!(resp_s.starts_with("HTTP/1.1 200 OK"), "{resp_s}");
        assert!(resp_s.contains("tier1 ok"), "{resp_s}");
        assert!(
            resp_s
                .to_ascii_lowercase()
                .contains("x-agd-model: hf:zai-org/glm-5.3-flash"),
            "{resp_s}"
        );
        let caps = seen_tier1.lock().await;
        assert_eq!(caps.len(), 1);
        assert_eq!(caps[0]["model"], "hf:zai-org/GLM-5.3-Flash");
        assert!(caps[0].get("chat_template_kwargs").is_none());

        handle.shutdown().await;
    }
}
