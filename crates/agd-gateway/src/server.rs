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
use crate::egress::validate_egress_url;
use crate::jobs::{JobRecord, RepairJobRequest, execute_repair_job, validate_request};
use crate::tenant::{TenantError, TenantQuota, TenantRegistry, validate_tenant_id};

const MAX_HEADER_BYTES: usize = 64 * 1024;
const MAX_BODY_BYTES: usize = 8 * 1024 * 1024;
const MAX_WS_FRAME_BYTES: usize = 16 * 1024 * 1024;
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
        }
    }
}

pub struct GatewayState {
    pub verifier: TokenVerifier,
    pub registry: TenantRegistry,
    pub jobs: RwLock<BTreeMap<String, JobRecord>>,
    pub uds_dir: PathBuf,
    pub conceptd_url: Option<String>,
    pub allow_loopback_conceptd: bool,
    pub max_ws_connection_duration: Duration,
    job_seq: AtomicU64,
}

impl GatewayState {
    pub fn new(config: &GatewayConfig, verifier: TokenVerifier) -> Self {
        Self {
            verifier,
            registry: TenantRegistry::new(&config.data_dir, config.default_quota),
            jobs: RwLock::new(BTreeMap::new()),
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
    headers: BTreeMap<String, String>,
    body: Vec<u8>,
    extra: Vec<u8>,
}

async fn read_http_request(stream: &mut TcpStream) -> Result<Option<HttpRequest>, (u16, String)> {
    let mut buf = Vec::with_capacity(2048);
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
        let n = tokio::time::timeout(Duration::from_secs(10), stream.read(&mut chunk))
            .await
            .map_err(|_| (408, "request header timeout".to_string()))?
            .map_err(|e| (400, format!("read error: {e}")))?;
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
    let _version = req_parts
        .next()
        .ok_or_else(|| (400, "missing HTTP version".to_string()))?;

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

    let content_len = match headers.get("content-length") {
        Some(v) => v
            .parse::<usize>()
            .map_err(|_| (400, "invalid Content-Length".to_string()))?,
        None => 0,
    };
    if content_len > MAX_BODY_BYTES {
        return Err((413, "request body too large".to_string()));
    }

    let mut body = Vec::new();
    let mut extra = Vec::new();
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

    Ok(Some(HttpRequest {
        method,
        path,
        headers,
        body,
        extra,
    }))
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

fn status_reason(code: u16) -> &'static str {
    match code {
        200 => "OK",
        202 => "Accepted",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        408 => "Request Timeout",
        413 => "Payload Too Large",
        429 => "Too Many Requests",
        431 => "Request Header Fields Too Large",
        500 => "Internal Server Error",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        _ => "Error",
    }
}

async fn write_json_response<T: Serialize>(
    stream: &mut TcpStream,
    code: u16,
    payload: &T,
) -> std::io::Result<()> {
    let body = serde_json::to_vec(payload).unwrap_or_else(|_| b"{}".to_vec());
    let reason = status_reason(code);
    let head = format!(
        "HTTP/1.1 {code} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes()).await?;
    stream.write_all(&body).await?;
    stream.flush().await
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

async fn handle_connection(mut stream: TcpStream, state: Arc<GatewayState>) -> std::io::Result<()> {
    let req = match read_http_request(&mut stream).await {
        Ok(Some(r)) => r,
        Ok(None) => return Ok(()),
        Err((code, msg)) => return write_error(&mut stream, code, msg).await,
    };

    if req.method == "GET" && req.path == "/health" {
        #[derive(Serialize)]
        struct Health {
            status: &'static str,
        }
        return write_json_response(&mut stream, 200, &Health { status: "ok" }).await;
    }

    if req.method == "GET" && req.path == "/ws" {
        return handle_ws_upgrade(stream, req, state).await;
    }

    let Some(auth_hdr) = req.headers.get("authorization") else {
        return write_error(&mut stream, 401, "missing Authorization header").await;
    };
    let auth = match state.verifier.verify_bearer(auth_hdr, now_unix_secs()) {
        Ok(ctx) => ctx,
        Err(err) => return write_error(&mut stream, auth_error_status(&err), err.to_string()).await,
    };

    if req.method == "POST" && req.path == "/v1/jobs/repair" {
        let parsed: RepairJobRequest = match serde_json::from_slice(&req.body) {
            Ok(v) => v,
            Err(e) => return write_error(&mut stream, 400, format!("invalid JSON: {e}")).await,
        };
        if let Err(err) = validate_request(&parsed) {
            return write_error(&mut stream, 400, err.to_string()).await;
        }

        let job_id = state.next_job_id();
        let (dirs, quota) = match state.registry.try_acquire_job(&auth.tenant_id, &job_id) {
            Ok(v) => v,
            Err(TenantError::QuotaExceeded(msg)) => return write_error(&mut stream, 429, msg).await,
            Err(TenantError::InvalidTenantId(msg)) => return write_error(&mut stream, 400, msg).await,
            Err(err) => return write_error(&mut stream, 500, err.to_string()).await,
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

        let bg_state = Arc::clone(&state);
        let bg_job_id = job_id.clone();
        let bg_tenant = auth.tenant_id.clone();
        tokio::spawn(async move {
            {
                let mut guard = bg_state.jobs.write().await;
                if let Some(rec) = guard.get_mut(&bg_job_id) {
                    rec.status = "running".to_string();
                }
            }
            let record = execute_repair_job(&bg_job_id, &bg_tenant, &dirs, quota, &parsed).await;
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
            bg_state
                .jobs
                .write()
                .await
                .insert(bg_job_id, record);
            bg_state
                .registry
                .finish_job(&bg_tenant, passed, zero_token, budget_exhausted, tokens);
        });

        #[derive(Serialize)]
        struct QueuedResponse {
            job_id: String,
            status: &'static str,
        }
        return write_json_response(
            &mut stream,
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
            return write_error(&mut stream, 404, "job not found").await;
        }
        match state.registry.authorize_job(&auth.tenant_id, job_id) {
            Ok(()) => {}
            Err(TenantError::JobNotFound) => return write_error(&mut stream, 404, "job not found").await,
            Err(TenantError::Forbidden) => {
                return write_error(&mut stream, 403, "cross-tenant job access denied").await;
            }
            Err(err) => return write_error(&mut stream, 400, err.to_string()).await,
        }
        let guard = state.jobs.read().await;
        return match guard.get(job_id) {
            Some(rec) => write_json_response(&mut stream, 200, rec).await,
            None => write_error(&mut stream, 404, "job not found").await,
        };
    }

    if req.method == "POST" && req.path == "/v1/policies/compile" {
        let parsed: CompilePolicyRequest = match serde_json::from_slice(&req.body) {
            Ok(v) => v,
            Err(e) => return write_error(&mut stream, 400, format!("invalid JSON: {e}")).await,
        };
        if let Some(conceptd_url) = state.conceptd_url.as_deref()
            && let Err(err) = validate_egress_url(conceptd_url, state.allow_loopback_conceptd)
        {
            return write_error(&mut stream, 403, format!("conceptd_url blocked by egress guard: {err}")).await;
        }
        match aessence::parse(&parsed.source, aessence::Channel::Model) {
            Ok(program) => {
                let hash = blake3::hash(parsed.source.as_bytes()).to_hex().to_string();
                return write_json_response(
                    &mut stream,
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
                return write_error(&mut stream, 400, format!("policy parse error: {err}")).await;
            }
        }
    }

    if req.method == "GET"
        && let Some(tenant_id) = req.path.strip_prefix("/v1/usage/")
    {
        if validate_tenant_id(tenant_id).is_err() {
            return write_error(&mut stream, 400, "invalid tenant id").await;
        }
        if auth.tenant_id != tenant_id {
            return write_error(&mut stream, 403, "cross-tenant usage access denied").await;
        }
        return match state.registry.usage(tenant_id) {
            Ok(usage) => write_json_response(&mut stream, 200, &usage).await,
            Err(err) => write_error(&mut stream, 400, err.to_string()).await,
        };
    }

    write_error(&mut stream, 404, "route not found").await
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
    use crate::tenant::TenantUsage;
    use agd_aex::home::MemHome;
    use agd_aex::{AexBackend, AexConfig, DynHome, HomedOptions, StoreDurability};
    use agd_core::backend::ContinuumBackend;
    use agd_core::schema::{Prop, ShardId, keys};
    use std::time::Instant;
    use tempfile::TempDir;
    use tokio::net::UnixListener;

    async fn http_call(
        addr: SocketAddr,
        method: &str,
        path: &str,
        auth: Option<&str>,
        body: Option<&[u8]>,
    ) -> (u16, Vec<u8>) {
        let mut s = TcpStream::connect(addr).await.unwrap();
        let body_bytes = body.unwrap_or(&[]);
        let mut req = format!(
            "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nContent-Length: {}\r\nConnection: close\r\n",
            body_bytes.len()
        );
        if let Some(a) = auth {
            req.push_str(&format!("Authorization: {a}\r\n"));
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
}
