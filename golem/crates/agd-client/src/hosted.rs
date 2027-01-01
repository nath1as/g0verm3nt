//! Everything a client needs to reach a hosted daemon: a WebSocket [`Transport`], the device
//! login flow, access-token exchange, the credentials store and [`connect_hosted`].
//!
//! The HTTP contract is `docs/specs/AUTH.md` A6 and A7. Secrets (device codes, refresh
//! tokens, access tokens) are never part of `Debug`/`Display` output or error messages.

use std::fmt;
use std::io::Write as _;
use std::net::IpAddr;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

use agd_proto::{ClientInfo, DEFAULT_MAX_IPC_FRAME_BYTES, Frame};
use futures_util::{SinkExt, StreamExt};
use reqwest::Url;
use serde::{Deserialize, Serialize};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::{self, Message, http};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

use crate::{Client, ClientError, Transport, Welcome};

/// Server used when the caller does not override it.
pub const DEFAULT_SERVER_URL: &str = "https://xenosynthesis.com";

const HTTP_TIMEOUT: Duration = Duration::from_secs(30);
const WS_CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_HTTP_BODY: usize = 64 * 1024;

pub type Result<T> = std::result::Result<T, HostedError>;

/// Errors from the hosted-access helpers. No variant ever carries a secret.
#[derive(Debug, thiserror::Error)]
pub enum HostedError {
    #[error(
        "refusing insecure URL {0}: use https:// / wss:// (plain http/ws only for loopback hosts)"
    )]
    InsecureUrl(String),
    #[error("invalid URL: {0}")]
    InvalidUrl(String),
    #[error("HTTP request failed: {0}")]
    Http(String),
    #[error("unexpected HTTP status {status}{}", .error.as_deref().map(|e| format!(" ({e})")).unwrap_or_default())]
    Unexpected { status: u16, error: Option<String> },
    /// The user denied the login in the browser.
    #[error("login was denied")]
    AccessDenied,
    /// The server reported the device code expired.
    #[error("the login code expired; start again")]
    ExpiredToken,
    /// `expires_in` elapsed locally before the user approved.
    #[error("timed out waiting for the login to be approved")]
    LoginTimedOut,
    /// Refresh token revoked or unknown: log in again.
    #[error("this device is no longer authorized (revoked or unknown); log in again")]
    InvalidToken,
    #[error("your account has no hosted tenant")]
    NoTenant,
    #[error("your hosted tenant is suspended")]
    TenantSuspended,
    #[error("hosting is not available yet for your tenant")]
    HostingUnavailable,
    #[error("WebSocket connection failed: {0}")]
    WebSocket(String),
    #[error("WebSocket upgrade rejected with HTTP status {0}")]
    WsRejected(u16),
    #[error(
        "credentials file {path} is accessible by group/others (mode {mode:o}); run `chmod 600` on it or log in again"
    )]
    CredentialsPermissions { path: PathBuf, mode: u32 },
    #[error("credentials file {path} is malformed: {message}")]
    CredentialsFormat { path: PathBuf, message: String },
    #[error("cannot determine the config directory (set XDG_CONFIG_HOME or HOME)")]
    NoConfigDir,
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Client(#[from] ClientError),
}

// ---------------------------------------------------------------------------------------
// URL policy

fn is_loopback(url: &Url) -> bool {
    let Some(host) = url.host_str() else {
        return false;
    };
    let host = host.trim_start_matches('[').trim_end_matches(']');
    host.eq_ignore_ascii_case("localhost")
        || host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

fn parse_checked(raw: &str, secure: &str, plain: &str) -> Result<Url> {
    let url = Url::parse(raw).map_err(|e| HostedError::InvalidUrl(format!("{raw}: {e}")))?;
    if url.host_str().is_none() {
        return Err(HostedError::InvalidUrl(format!("{raw}: missing host")));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(HostedError::InvalidUrl(
            "credentials in URL are not allowed".into(),
        ));
    }
    let scheme = url.scheme();
    if scheme == secure || (scheme == plain && is_loopback(&url)) {
        Ok(url)
    } else if scheme == plain {
        Err(HostedError::InsecureUrl(raw.to_string()))
    } else {
        Err(HostedError::InvalidUrl(format!(
            "{raw}: unsupported scheme {scheme:?}"
        )))
    }
}

/// Validate a server base URL: `https://`, or `http://` only for loopback hosts.
/// Performs no network I/O.
pub fn validate_server_url(raw: &str) -> Result<Url> {
    parse_checked(raw, "https", "http")
}

/// Resolve the server URL: `override_url` (e.g. from `GOLEM_SERVER`) or
/// [`DEFAULT_SERVER_URL`], validated, without a trailing slash.
pub fn resolve_server_url(override_url: Option<&str>) -> Result<String> {
    let raw = override_url
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_SERVER_URL);
    let url = validate_server_url(raw)?;
    Ok(url.as_str().trim_end_matches('/').to_string())
}

/// Validate a daemon endpoint: `wss://`, or `ws://` only for loopback hosts. The server may
/// also hand out an `https://`/`http://` URL, which is mapped to `wss://`/`ws://`.
pub fn validate_ws_url(raw: &str) -> Result<Url> {
    if let Some(rest) = raw.strip_prefix("https://") {
        return parse_checked(&format!("wss://{rest}"), "wss", "ws");
    }
    if let Some(rest) = raw.strip_prefix("http://") {
        return parse_checked(&format!("ws://{rest}"), "wss", "ws");
    }
    parse_checked(raw, "wss", "ws")
}

fn api_url(server_url: &str, segments: &[&str]) -> Result<Url> {
    let mut url = validate_server_url(server_url)?;
    url.path_segments_mut()
        .map_err(|()| HostedError::InvalidUrl(server_url.to_string()))?
        .pop_if_empty()
        .extend(segments);
    Ok(url)
}

// ---------------------------------------------------------------------------------------
// HTTP plumbing

fn http_client() -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .timeout(HTTP_TIMEOUT)
        // Never follow redirects: a bearer token must only go where the caller pointed it.
        .redirect(reqwest::redirect::Policy::none())
        .user_agent(concat!("golem-agd-client/", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|e| HostedError::Http(e.without_url().to_string()))
}

/// One bounded decision check. Forward only a caller-supplied provider allowlist.
pub async fn post_decision(
    origin: &str,
    api_key: &str,
    session_key: Option<&str>,
    request: &serde_json::Value,
) -> Result<serde_json::Value> {
    let url = api_url(origin, &["v1", "decisions"])?;
    let mut post = http_client()?.post(url).bearer_auth(api_key).json(request);
    if let Some(key) = session_key {
        post = post
            .header("X-Agd-Zk-Cache", "true")
            .header("X-Agd-Session-Key", key);
    }
    let reply = send(post).await?;
    if reply.status != 200 {
        return Err(HostedError::Unexpected {
            status: reply.status,
            error: None,
        });
    }
    parse_ok(&reply)
}

struct RawResponse {
    status: u16,
    /// The `error` string of a JSON error body, if any.
    error: Option<String>,
    body: Vec<u8>,
}

async fn send(req: reqwest::RequestBuilder) -> Result<RawResponse> {
    let mut resp = req
        .send()
        .await
        .map_err(|e| HostedError::Http(e.without_url().to_string()))?;
    let status = resp.status().as_u16();
    let mut body = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| HostedError::Http(e.without_url().to_string()))?
    {
        if body.len() + chunk.len() > MAX_HTTP_BODY {
            return Err(HostedError::Http("response body too large".into()));
        }
        body.extend_from_slice(&chunk);
    }
    #[derive(Deserialize)]
    struct ErrBody {
        error: String,
    }
    let error = serde_json::from_slice::<ErrBody>(&body)
        .ok()
        .map(|b| b.error.chars().take(64).collect::<String>());
    Ok(RawResponse {
        status,
        error,
        body,
    })
}

fn unexpected(r: &RawResponse) -> HostedError {
    HostedError::Unexpected {
        status: r.status,
        error: r.error.clone(),
    }
}

fn parse_ok<T: for<'de> Deserialize<'de>>(r: &RawResponse) -> Result<T> {
    serde_json::from_slice(&r.body).map_err(|_| HostedError::Unexpected {
        status: r.status,
        error: Some("malformed response body".into()),
    })
}

fn redacted(
    f: &mut fmt::Formatter<'_>,
    name: &str,
    fields: &[(&str, &dyn fmt::Debug)],
    secrets: &[&str],
) -> fmt::Result {
    let mut d = f.debug_struct(name);
    for (k, v) in fields {
        d.field(k, v);
    }
    for k in secrets {
        d.field(k, &"<redacted>");
    }
    d.finish()
}

// ---------------------------------------------------------------------------------------
// Device login (AUTH.md A6)

/// Step 1 result. `device_code` is secret; show `user_code` and `verification_uri_complete`.
#[derive(Clone, Deserialize)]
pub struct DeviceAuthorization {
    pub device_code: String,
    pub user_code: String,
    pub verification_uri: String,
    pub verification_uri_complete: String,
    pub expires_in: u64,
    pub interval: u64,
}

impl fmt::Debug for DeviceAuthorization {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        redacted(
            f,
            "DeviceAuthorization",
            &[
                ("user_code", &self.user_code),
                ("verification_uri", &self.verification_uri),
                ("verification_uri_complete", &self.verification_uri_complete),
                ("expires_in", &self.expires_in),
                ("interval", &self.interval),
            ],
            &["device_code"],
        )
    }
}

/// Successful device login: persist it as [`Credentials`].
#[derive(Clone, Deserialize)]
pub struct DeviceGrant {
    pub refresh_token: String,
    pub device_id: String,
}

impl fmt::Debug for DeviceGrant {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        redacted(
            f,
            "DeviceGrant",
            &[("device_id", &self.device_id)],
            &["refresh_token"],
        )
    }
}

/// Timing knobs for [`poll_device_login_with`]; the defaults follow RFC 8628 / AUTH.md.
#[derive(Debug, Clone, Copy)]
pub struct PollTiming {
    /// Added to the interval (permanently) on every `slow_down`.
    pub slow_down_step: Duration,
    /// Lower bound for the wait between polls, whatever the server says.
    pub min_interval: Duration,
}

impl Default for PollTiming {
    fn default() -> Self {
        Self {
            slow_down_step: Duration::from_secs(5),
            min_interval: Duration::from_secs(1),
        }
    }
}

/// `POST /api/device/code`.
pub async fn start_device_login(
    server_url: &str,
    client_name: &str,
) -> Result<DeviceAuthorization> {
    let url = api_url(server_url, &["api", "device", "code"])?;
    let r = send(
        http_client()?
            .post(url)
            .json(&serde_json::json!({ "client_name": client_name })),
    )
    .await?;
    if r.status != 200 {
        return Err(unexpected(&r));
    }
    parse_ok(&r)
}

/// Poll `POST /api/device/token` until the user approves, with default timing.
///
/// Waits `interval` before every poll, adds 5 s on `slow_down`, keeps going on
/// `authorization_pending`, and fails with [`HostedError::AccessDenied`],
/// [`HostedError::ExpiredToken`] or [`HostedError::LoginTimedOut`] (`expires_in` elapsed).
/// A plain future: drop it to cancel.
pub async fn poll_device_login(
    server_url: &str,
    auth: &DeviceAuthorization,
) -> Result<DeviceGrant> {
    poll_device_login_with(server_url, auth, PollTiming::default()).await
}

/// [`poll_device_login`] with explicit timing (tests).
pub async fn poll_device_login_with(
    server_url: &str,
    auth: &DeviceAuthorization,
    timing: PollTiming,
) -> Result<DeviceGrant> {
    let url = api_url(server_url, &["api", "device", "token"])?;
    let client = http_client()?;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(auth.expires_in);
    let mut interval = Duration::from_secs(auth.interval).max(timing.min_interval);
    loop {
        let wake = tokio::time::Instant::now() + interval;
        if wake > deadline {
            tokio::time::sleep_until(deadline).await;
            return Err(HostedError::LoginTimedOut);
        }
        tokio::time::sleep_until(wake).await;
        let r = send(
            client
                .post(url.clone())
                .json(&serde_json::json!({ "device_code": auth.device_code })),
        )
        .await?;
        match (r.status, r.error.as_deref()) {
            (200, _) => return parse_ok(&r),
            (400, Some("authorization_pending")) => {}
            // 429 is not in the spec but is the obvious reading of "polling too fast".
            (400, Some("slow_down")) | (429, _) => interval += timing.slow_down_step,
            (400, Some("access_denied")) => return Err(HostedError::AccessDenied),
            (400, Some("expired_token")) => return Err(HostedError::ExpiredToken),
            _ => return Err(unexpected(&r)),
        }
    }
}

// ---------------------------------------------------------------------------------------
// Access tokens (AUTH.md A7)

/// A short-lived access token and where to present it.
#[derive(Clone, Deserialize)]
pub struct AccessGrant {
    pub access_token: String,
    pub expires_in: u64,
    pub endpoint: String,
}

impl fmt::Debug for AccessGrant {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        redacted(
            f,
            "AccessGrant",
            &[
                ("expires_in", &self.expires_in),
                ("endpoint", &self.endpoint),
            ],
            &["access_token"],
        )
    }
}

/// `POST /api/token` with the refresh token as bearer.
pub async fn fetch_access_token(server_url: &str, refresh_token: &str) -> Result<AccessGrant> {
    let url = api_url(server_url, &["api", "token"])?;
    let mut auth = http::HeaderValue::from_str(&format!("Bearer {refresh_token}"))
        .map_err(|_| HostedError::InvalidUrl("refresh token is not a valid header value".into()))?;
    auth.set_sensitive(true);
    let r = send(
        http_client()?
            .post(url)
            .header(reqwest::header::AUTHORIZATION, auth),
    )
    .await?;
    match (r.status, r.error.as_deref()) {
        (200, _) => parse_ok(&r),
        (401, Some("invalid_token")) => Err(HostedError::InvalidToken),
        (403, Some("no_tenant")) => Err(HostedError::NoTenant),
        (403, Some("tenant_suspended")) => Err(HostedError::TenantSuspended),
        (503, Some("hosting_unavailable")) => Err(HostedError::HostingUnavailable),
        _ => Err(unexpected(&r)),
    }
}

// ---------------------------------------------------------------------------------------
// Credentials store

/// What golem keeps between runs. The refresh token is secret.
#[derive(Clone, Serialize, Deserialize)]
pub struct Credentials {
    pub server_url: String,
    pub device_id: String,
    pub refresh_token: String,
}

impl fmt::Debug for Credentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        redacted(
            f,
            "Credentials",
            &[
                ("server_url", &self.server_url),
                ("device_id", &self.device_id),
            ],
            &["refresh_token"],
        )
    }
}

impl Credentials {
    pub fn new(server_url: impl Into<String>, grant: DeviceGrant) -> Self {
        Self {
            server_url: server_url.into(),
            device_id: grant.device_id,
            refresh_token: grant.refresh_token,
        }
    }

    /// `$XDG_CONFIG_HOME/golem/credentials.json`, default `~/.config/golem/credentials.json`.
    pub fn default_path() -> Result<PathBuf> {
        let base = match std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
            Some(x) => PathBuf::from(x),
            None => PathBuf::from(
                std::env::var_os("HOME")
                    .filter(|v| !v.is_empty())
                    .ok_or(HostedError::NoConfigDir)?,
            )
            .join(".config"),
        };
        Ok(base.join("golem").join("credentials.json"))
    }

    /// Load from the default path; `Ok(None)` when not logged in.
    pub fn load() -> Result<Option<Self>> {
        Self::load_from(&Self::default_path()?)
    }

    /// Load from `path`. Refuses a file readable by group or others.
    pub fn load_from(path: &Path) -> Result<Option<Self>> {
        let file = match std::fs::File::open(path) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let mode = file.metadata()?.permissions().mode() & 0o777;
        if mode & 0o077 != 0 {
            return Err(HostedError::CredentialsPermissions {
                path: path.to_owned(),
                mode,
            });
        }
        serde_json::from_reader(std::io::BufReader::new(file))
            .map(Some)
            // serde_json errors describe positions, never contents.
            .map_err(|e| HostedError::CredentialsFormat {
                path: path.to_owned(),
                message: e.to_string(),
            })
    }

    pub fn save(&self) -> Result<()> {
        self.save_to(&Self::default_path()?)
    }

    /// Write atomically (temp file in the same directory, mode 0600, then rename). A missing
    /// parent directory is created with mode 0700.
    pub fn save_to(&self, path: &Path) -> Result<()> {
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        if !parent.exists() {
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(parent)?;
        }
        let tmp = parent.join(format!(".credentials.{}.tmp", std::process::id()));
        let _ = std::fs::remove_file(&tmp);
        let result = (|| -> Result<()> {
            let mut f = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&tmp)?;
            f.write_all(&serde_json::to_vec_pretty(self).map_err(ClientError::Json)?)?;
            f.write_all(b"\n")?;
            f.sync_all()?;
            std::fs::rename(&tmp, path)?;
            Ok(())
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        result
    }

    /// Logout: remove the default credentials file. Returns whether one existed.
    pub fn delete() -> Result<bool> {
        Self::delete_at(&Self::default_path()?)
    }

    pub fn delete_at(path: &Path) -> Result<bool> {
        match std::fs::remove_file(path) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e.into()),
        }
    }
}

// ---------------------------------------------------------------------------------------
// WebSocket transport

/// Protocol v1 over WebSocket: one JSON frame per TEXT message, no length prefix.
pub struct WsTransport {
    ws: WebSocketStream<MaybeTlsStream<TcpStream>>,
    max_frame_bytes: usize,
}

impl fmt::Debug for WsTransport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WsTransport")
            .field("max_frame_bytes", &self.max_frame_bytes)
            .finish_non_exhaustive()
    }
}

impl WsTransport {
    /// Connect to `endpoint_url` (`wss://`, or `ws://` for loopback), sending
    /// `Authorization: Bearer <access_token>` on the upgrade request.
    pub async fn connect(endpoint_url: &str, access_token: &str) -> Result<Self> {
        Self::connect_with_limit(endpoint_url, access_token, DEFAULT_MAX_IPC_FRAME_BYTES).await
    }

    pub async fn connect_with_limit(
        endpoint_url: &str,
        access_token: &str,
        max_frame_bytes: usize,
    ) -> Result<Self> {
        use tungstenite::client::IntoClientRequest;
        let url = validate_ws_url(endpoint_url)?; // before any network I/O
        let max_frame_bytes = max_frame_bytes.max(1024);
        let mut request = url
            .as_str()
            .into_client_request()
            .map_err(|e| HostedError::WebSocket(e.to_string()))?;
        let mut auth =
            http::HeaderValue::from_str(&format!("Bearer {access_token}")).map_err(|_| {
                HostedError::InvalidUrl("access token is not a valid header value".into())
            })?;
        auth.set_sensitive(true);
        request
            .headers_mut()
            .insert(http::header::AUTHORIZATION, auth);
        let config = tungstenite::protocol::WebSocketConfig::default()
            .max_message_size(Some(max_frame_bytes))
            .max_frame_size(Some(max_frame_bytes));
        let connect = tokio_tungstenite::connect_async_with_config(request, Some(config), false);
        let (ws, _resp) = tokio::time::timeout(WS_CONNECT_TIMEOUT, connect)
            .await
            .map_err(|_| HostedError::WebSocket("connection timed out".into()))?
            .map_err(|e| match e {
                tungstenite::Error::Http(resp) => HostedError::WsRejected(resp.status().as_u16()),
                other => HostedError::WebSocket(other.to_string()),
            })?;
        Ok(Self {
            ws,
            max_frame_bytes,
        })
    }

    fn parse(&self, bytes: &[u8]) -> crate::Result<Frame> {
        if bytes.len() > self.max_frame_bytes {
            return Err(ClientError::FrameTooLarge {
                size: bytes.len(),
                max: self.max_frame_bytes,
            });
        }
        Ok(agd_proto::decode_frame_payload(bytes)?)
    }
}

impl Transport for WsTransport {
    async fn send(&mut self, frame: Frame) -> crate::Result<()> {
        let text = serde_json::to_string(&frame)?;
        if text.len() > self.max_frame_bytes {
            return Err(ClientError::FrameTooLarge {
                size: text.len(),
                max: self.max_frame_bytes,
            });
        }
        self.ws.send(Message::text(text)).await.map_err(ws_io_error)
    }

    async fn recv(&mut self) -> crate::Result<Option<Frame>> {
        loop {
            // `StreamExt::next` is cancel-safe: a partially read message stays inside the
            // WebSocket state machine.
            let msg = match self.ws.next().await {
                None => return Ok(None),
                Some(Ok(msg)) => msg,
                Some(Err(
                    tungstenite::Error::ConnectionClosed | tungstenite::Error::AlreadyClosed,
                )) => {
                    return Ok(None);
                }
                Some(Err(tungstenite::Error::Capacity(_))) => {
                    return Err(ClientError::FrameTooLarge {
                        size: self.max_frame_bytes.saturating_add(1),
                        max: self.max_frame_bytes,
                    });
                }
                Some(Err(e)) => return Err(ws_io_error(e)),
            };
            match msg {
                Message::Text(t) => return self.parse(t.as_bytes()).map(Some),
                Message::Binary(b) => return self.parse(&b).map(Some),
                Message::Close(_) => return Ok(None),
                // Pongs for pings are queued and flushed by tungstenite itself.
                Message::Ping(_) | Message::Pong(_) | Message::Frame(_) => {}
            }
        }
    }
}

fn ws_io_error(e: tungstenite::Error) -> ClientError {
    match e {
        tungstenite::Error::ConnectionClosed | tungstenite::Error::AlreadyClosed => {
            ClientError::ConnectionClosed
        }
        tungstenite::Error::Io(e) => ClientError::Io(e),
        other => ClientError::Io(std::io::Error::other(other.to_string())),
    }
}

// ---------------------------------------------------------------------------------------
// Putting it together

/// Exchange the refresh token for an access token, open the WebSocket and handshake.
pub async fn connect_hosted(
    credentials: &Credentials,
    info: ClientInfo,
) -> Result<(Client<WsTransport>, Welcome)> {
    let grant = fetch_access_token(&credentials.server_url, &credentials.refresh_token).await?;
    let transport = WsTransport::connect(&grant.endpoint, &grant.access_token).await?;
    Ok(Client::connect(transport, info).await?)
}
