#![forbid(unsafe_code)]
#![warn(clippy::all)]

//! Multi-tenant hosted gateway (`agd-gateway`) for Milestones 3 & 4:
//! - [`auth`] — Offline Ed25519 JWT verification (`AUTH.md` §A7) and constant-time BLAKE3 Bearer API keys.
//! - [`egress`] — T4 SSRF egress guard blocking loopback, RFC1918, link-local/metadata, CGNAT, and IPv6 ULA/mapped ranges.
//! - [`tenant`] — Strict tenant ID validation, canonical directory isolation, concurrent/daily quotas, and ownership.
//! - [`jobs`] — Sanitized repair bundle runner invoking M1/M2 zero-token repair + `SandboxedRunner` (`--unshare-net`).
//! - [`webhook`] — GitHub App HMAC-SHA256 webhook verification, deduplication, and PR proposal formatting.
//! - [`billing`] — Idempotent per-tenant billing ledger, Stripe Meter Event export, and receipt reconciliation.
//! - [`lifecycle`] — T5 tenant export bundle and verified cryptographic deletion.
//! - [`openai_proxy`] — Drop-in OpenAI-compatible amplified proxy (`GET /v1/models`, `POST /v1/chat/completions`) with strict ZDR and anti-training isolation.
//! - [`server`] — Pure `tokio::net::TcpListener` HTTP/1.1 + RFC 6455 WebSocket-to-UDS relay server.

pub mod api_limits;
pub mod api_limits_v2;
pub mod api_limits_v3;
pub mod api_limits_v4;
pub mod api_limits_v5;
pub mod api_limits_v6;
pub mod api_limits_v7;
pub mod api_limits_v8;
pub mod api_limits_v9;
pub mod api_limits_v10;
pub mod api_limits_v11;
pub mod api_limits_v12;
pub mod auth;
pub mod billing;
pub mod egress;
pub mod http_pool;
pub mod jepa_router;
pub mod jobs;
pub mod lifecycle;
pub mod openai_proxy;
pub mod protocol_proxies;
pub mod proxy_accel;
pub mod server;
pub mod tenant;
pub mod webhook;
