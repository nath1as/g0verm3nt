//! Zero-payload-state persistent HTTP/1.1 keep-alive connection pool for upstream providers.
//!
//! Eliminates repeated TCP + TLS 1.3 handshakes (`60–200 ms` per turn) across multi-turn
//! coding sessions. Keys contain ONLY `(is_https, host, port)` — zero tenant data, zero
//! auth headers, and zero request/response payload state ever enters the pool.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use tokio::net::TcpStream;

pub(crate) type TlsStream = rustls::StreamOwned<rustls::ClientConnection, std::net::TcpStream>;

const MAX_IDLE_PER_KEY: usize = 4;
const MAX_KEYS: usize = 16;
const IDLE_TTL: Duration = Duration::from_secs(45);

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct PoolKey {
    host: String,
    port: u16,
}

struct Pooled<T> {
    stream: T,
    inserted_at: Instant,
}

static POOL_HITS: AtomicU64 = AtomicU64::new(0);
static POOL_MISSES: AtomicU64 = AtomicU64::new(0);

fn tcp_pool() -> &'static Mutex<HashMap<PoolKey, VecDeque<Pooled<TcpStream>>>> {
    static POOL: OnceLock<Mutex<HashMap<PoolKey, VecDeque<Pooled<TcpStream>>>>> = OnceLock::new();
    POOL.get_or_init(|| Mutex::new(HashMap::new()))
}

fn tls_pool() -> &'static Mutex<HashMap<PoolKey, VecDeque<Pooled<TlsStream>>>> {
    static POOL: OnceLock<Mutex<HashMap<PoolKey, VecDeque<Pooled<TlsStream>>>>> = OnceLock::new();
    POOL.get_or_init(|| Mutex::new(HashMap::new()))
}

fn pop_fresh<T>(map: &mut HashMap<PoolKey, VecDeque<Pooled<T>>>, key: &PoolKey) -> Option<T> {
    let now = Instant::now();
    let q = map.get_mut(key)?;
    while let Some(entry) = q.pop_front() {
        if now.duration_since(entry.inserted_at) <= IDLE_TTL {
            POOL_HITS.fetch_add(1, Ordering::Relaxed);
            return Some(entry.stream);
        }
    }
    if q.is_empty() {
        map.remove(key);
    }
    None
}

fn push_idle<T>(map: &mut HashMap<PoolKey, VecDeque<Pooled<T>>>, key: PoolKey, stream: T) {
    let now = Instant::now();
    // Prune expired entries opportunistically.
    map.retain(|_, q| {
        q.retain(|e| now.duration_since(e.inserted_at) <= IDLE_TTL);
        !q.is_empty()
    });
    if !map.contains_key(&key)
        && map.len() >= MAX_KEYS
        && let Some(evict_key) = map.keys().next().cloned()
    {
        map.remove(&evict_key);
    }
    let q = map.entry(key).or_default();
    while q.len() >= MAX_IDLE_PER_KEY {
        let _ = q.pop_front();
    }
    q.push_back(Pooled {
        stream,
        inserted_at: now,
    });
}

/// Borrow an idle plain-TCP keep-alive socket for `(host, port)`, if one is fresh.
pub(crate) fn take_tcp(host: &str, port: u16) -> Option<TcpStream> {
    let key = PoolKey {
        host: host.to_string(),
        port,
    };
    let mut guard = tcp_pool().lock().ok()?;
    let stream = pop_fresh(&mut guard, &key);
    if stream.is_none() {
        POOL_MISSES.fetch_add(1, Ordering::Relaxed);
    }
    stream
}

/// Return a clean, drained plain-TCP keep-alive socket to the pool.
pub(crate) fn put_tcp(host: String, port: u16, stream: TcpStream) {
    let key = PoolKey { host, port };
    if let Ok(mut guard) = tcp_pool().lock() {
        push_idle(&mut guard, key, stream);
    }
}

/// Borrow an idle TLS keep-alive socket for `(host, port)`, if one is fresh.
pub(crate) fn take_tls(host: &str, port: u16) -> Option<TlsStream> {
    let key = PoolKey {
        host: host.to_string(),
        port,
    };
    let mut guard = tls_pool().lock().ok()?;
    let stream = pop_fresh(&mut guard, &key);
    if stream.is_none() {
        POOL_MISSES.fetch_add(1, Ordering::Relaxed);
    }
    stream
}

/// Return a clean, drained TLS keep-alive socket to the pool.
pub(crate) fn put_tls(host: String, port: u16, stream: TlsStream) {
    let key = PoolKey { host, port };
    if let Ok(mut guard) = tls_pool().lock() {
        push_idle(&mut guard, key, stream);
    }
}

/// Returns cumulative `(hits, misses)` for keep-alive pool borrows.
pub fn pool_reuse_stats() -> (u64, u64) {
    (
        POOL_HITS.load(Ordering::Relaxed),
        POOL_MISSES.load(Ordering::Relaxed),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::atomic::AtomicUsize;
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn keep_alive_pool_reuses_socket_across_sequential_requests() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let accepts = Arc::new(AtomicUsize::new(0));
        let accepts_srv = Arc::clone(&accepts);

        let srv = tokio::spawn(async move {
            for _ in 0..2 {
                let (mut sock, _) = match listener.accept().await {
                    Ok(v) => v,
                    Err(_) => break,
                };
                accepts_srv.fetch_add(1, Ordering::SeqCst);
                let mut buf = [0u8; 4096];
                loop {
                    let n = match sock.read(&mut buf).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => n,
                    };
                    if buf[..n].windows(4).any(|w| w == b"\r\n\r\n") {
                        let body = r#"{"ok":true}"#;
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: keep-alive\r\n\r\n{body}",
                            body.len()
                        );
                        if sock.write_all(resp.as_bytes()).await.is_err() {
                            break;
                        }
                    }
                }
            }
        });

        let url = format!("http://127.0.0.1:{}/v1/chat/completions", addr.port());
        let (hits_before, _) = pool_reuse_stats();

        let (st1, _, b1) =
            crate::openai_proxy::post_upstream_json_with_headers(&url, &[], &json!({"n": 1}))
                .await
                .unwrap();
        assert_eq!(st1, 200);
        assert!(b1.windows(11).any(|w| w == b"{\"ok\":true}"));

        let (st2, _, b2) =
            crate::openai_proxy::post_upstream_json_with_headers(&url, &[], &json!({"n": 2}))
                .await
                .unwrap();
        assert_eq!(st2, 200);
        assert!(b2.windows(11).any(|w| w == b"{\"ok\":true}"));

        let (hits_after, _) = pool_reuse_stats();
        assert!(
            hits_after > hits_before,
            "expected pool hit increment: before={hits_before} after={hits_after}"
        );
        assert_eq!(accepts.load(Ordering::SeqCst), 1, "expected 1 TCP accept for 2 requests");
        srv.abort();
    }

    #[tokio::test]
    async fn stale_keep_alive_socket_retries_transparently() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let accepts = Arc::new(AtomicUsize::new(0));
        let accepts_srv = Arc::clone(&accepts);

        let srv = tokio::spawn(async move {
            for i in 0..2 {
                let (mut sock, _) = listener.accept().await.unwrap();
                accepts_srv.fetch_add(1, Ordering::SeqCst);
                let mut buf = [0u8; 4096];
                let _ = sock.read(&mut buf).await;
                let body = format!(r#"{{"req":{i}}}"#);
                // Lie by omitting Connection: close on req 0, then immediately drop socket!
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
                drop(sock);
            }
        });

        let url = format!("http://127.0.0.1:{}/v1/chat/completions", addr.port());
        let (st1, _, _) =
            crate::openai_proxy::post_upstream_json_with_headers(&url, &[], &json!({"n": 1}))
                .await
                .unwrap();
        assert_eq!(st1, 200);

        let (st2, _, b2) =
            crate::openai_proxy::post_upstream_json_with_headers(&url, &[], &json!({"n": 2}))
                .await
                .unwrap();
        assert_eq!(st2, 200);
        assert!(String::from_utf8_lossy(&b2).contains("\"req\":1"));
        assert_eq!(accepts.load(Ordering::SeqCst), 2);
        let _ = srv.await;
    }
}
