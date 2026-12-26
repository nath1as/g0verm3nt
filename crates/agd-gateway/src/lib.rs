#![forbid(unsafe_code)]
#![warn(clippy::all)]

//! Multi-tenant hosted gateway (`agd-gateway`) for Milestone 3:
//! - [`auth`] — Offline Ed25519 JWT verification (`AUTH.md` §A7) and constant-time BLAKE3 Bearer API keys.
//! - [`egress`] — T4 SSRF egress guard blocking loopback, RFC1918, link-local/metadata, CGNAT, and IPv6 ULA/mapped ranges.
//! - [`tenant`] — Strict tenant ID validation, canonical directory isolation, concurrent/daily quotas, and ownership.
//! - [`jobs`] — Sanitized repair bundle runner invoking M1/M2 zero-token repair + `SandboxedRunner` (`--unshare-net`).
//! - [`server`] — Pure `tokio::net::TcpListener` HTTP/1.1 + RFC 6455 WebSocket-to-UDS relay server.

pub mod auth;
pub mod egress;
pub mod jobs;
pub mod server;
pub mod tenant;
