//! Hosted-access tests against in-process servers on 127.0.0.1.

use std::collections::VecDeque;
use std::os::unix::fs::PermissionsExt;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agd_client::hosted::*;
use agd_client::{Client, ClientError, ServerMessage, Transport};
use agd_proto::{ClientInfo, Frame, Request, Response, SequencedTurnEvent, TurnEventKind};
use futures_util::{SinkExt, StreamExt};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::Message;

const SECRET: &str = "s3cr3t-token-value-0123456789";

// ------------------------------------------------------------------ tiny HTTP server

#[derive(Debug, Clone)]
struct Seen {
    path: String,
    headers: String,
    body: String,
}

struct HttpServer {
    url: String,
    seen: Arc<Mutex<Vec<Seen>>>,
}

/// Serves `script` (status, body) in order, repeating the last entry.
async fn http_server(script: Vec<(u16, &'static str)>) -> HttpServer {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let queue = Arc::new(Mutex::new(VecDeque::from(script)));
    let seen2 = seen.clone();
    tokio::spawn(async move {
        loop {
            let (mut sock, _) = listener.accept().await.unwrap();
            let (seen, queue) = (seen2.clone(), queue.clone());
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let (head_end, len) = loop {
                    let mut chunk = [0u8; 4096];
                    let n = sock.read(&mut chunk).await.unwrap();
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                    if let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        let head = String::from_utf8_lossy(&buf[..p]).to_lowercase();
                        let len = head
                            .lines()
                            .find_map(|l| l.strip_prefix("content-length:"))
                            .map(|v| v.trim().parse::<usize>().unwrap())
                            .unwrap_or(0);
                        break (p + 4, len);
                    }
                };
                while buf.len() < head_end + len {
                    let mut chunk = [0u8; 4096];
                    let n = sock.read(&mut chunk).await.unwrap();
                    buf.extend_from_slice(&chunk[..n]);
                }
                let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
                let path = head.split_whitespace().nth(1).unwrap().to_string();
                seen.lock().unwrap().push(Seen {
                    path,
                    headers: head,
                    body: String::from_utf8_lossy(&buf[head_end..]).to_string(),
                });
                let (status, body) = {
                    let mut q = queue.lock().unwrap();
                    if q.len() > 1 {
                        q.pop_front().unwrap()
                    } else {
                        q[0]
                    }
                };
                let resp = format!(
                    "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                sock.write_all(resp.as_bytes()).await.unwrap();
                let _ = sock.shutdown().await;
            });
        }
    });
    HttpServer { url, seen }
}

const FAST: PollTiming = PollTiming {
    slow_down_step: Duration::ZERO,
    min_interval: Duration::ZERO,
};

fn auth(expires_in: u64) -> DeviceAuthorization {
    DeviceAuthorization {
        device_code: SECRET.into(),
        user_code: "BCDF-GHJK".into(),
        verification_uri: "https://x/device".into(),
        verification_uri_complete: "https://x/device?c=BCDF-GHJK".into(),
        expires_in,
        interval: 0,
    }
}

#[tokio::test]
async fn start_device_login_parses_and_sends_client_name() {
    let s = http_server(vec![(
        200,
        r#"{"device_code":"dc","user_code":"BCDF-GHJK","verification_uri":"https://x/d","verification_uri_complete":"https://x/d?c=1","expires_in":600,"interval":5}"#,
    )])
    .await;
    let a = start_device_login(&format!("{}/", s.url), "golem on box")
        .await
        .unwrap();
    assert_eq!(
        (a.expires_in, a.interval, a.user_code.as_str()),
        (600, 5, "BCDF-GHJK")
    );
    let seen = s.seen.lock().unwrap();
    assert_eq!(seen[0].path, "/api/device/code");
    assert!(seen[0].body.contains("golem on box"));
}

#[tokio::test]
async fn device_flow_pending_slow_down_success() {
    let s = http_server(vec![
        (400, r#"{"error":"authorization_pending"}"#),
        (400, r#"{"error":"slow_down"}"#),
        (400, r#"{"error":"authorization_pending"}"#),
        (200, r#"{"refresh_token":"rt","device_id":"dev1"}"#),
    ])
    .await;
    let g = poll_device_login_with(&s.url, &auth(60), FAST)
        .await
        .unwrap();
    assert_eq!(g.device_id, "dev1");
    assert_eq!(g.refresh_token, "rt");
    let seen = s.seen.lock().unwrap();
    assert_eq!(seen.len(), 4);
    assert!(
        seen.iter()
            .all(|x| x.path == "/api/device/token" && x.body.contains(SECRET))
    );
}

#[tokio::test]
async fn slow_down_adds_to_interval() {
    let s = http_server(vec![
        (400, r#"{"error":"slow_down"}"#),
        (200, r#"{"refresh_token":"rt","device_id":"d"}"#),
    ])
    .await;
    let timing = PollTiming {
        slow_down_step: Duration::from_millis(300),
        min_interval: Duration::ZERO,
    };
    let t = std::time::Instant::now();
    poll_device_login_with(&s.url, &auth(60), timing)
        .await
        .unwrap();
    assert!(t.elapsed() >= Duration::from_millis(300));
}

#[tokio::test]
async fn device_flow_access_denied() {
    let s = http_server(vec![
        (400, r#"{"error":"authorization_pending"}"#),
        (400, r#"{"error":"access_denied"}"#),
    ])
    .await;
    let e = poll_device_login_with(&s.url, &auth(60), FAST)
        .await
        .unwrap_err();
    assert!(matches!(e, HostedError::AccessDenied), "{e:?}");
}

#[tokio::test]
async fn device_flow_expired_token() {
    let s = http_server(vec![(400, r#"{"error":"expired_token"}"#)]).await;
    let e = poll_device_login_with(&s.url, &auth(60), FAST)
        .await
        .unwrap_err();
    assert!(matches!(e, HostedError::ExpiredToken), "{e:?}");
}

#[tokio::test]
async fn device_flow_local_timeout() {
    let s = http_server(vec![(400, r#"{"error":"authorization_pending"}"#)]).await;
    let timing = PollTiming {
        slow_down_step: Duration::ZERO,
        min_interval: Duration::from_millis(50),
    };
    let mut a = auth(1);
    a.interval = 0;
    let e = poll_device_login_with(&s.url, &a, timing)
        .await
        .unwrap_err();
    assert!(matches!(e, HostedError::LoginTimedOut), "{e:?}");
}

#[tokio::test]
async fn device_flow_unexpected_status() {
    let s = http_server(vec![(500, "oops")]).await;
    let e = poll_device_login_with(&s.url, &auth(60), FAST)
        .await
        .unwrap_err();
    assert!(
        matches!(e, HostedError::Unexpected { status: 500, .. }),
        "{e:?}"
    );
}

#[tokio::test]
async fn access_token_table() {
    let ok = r#"{"access_token":"at","expires_in":300,"endpoint":"wss://h/x"}"#;
    let cases: Vec<(u16, &'static str, fn(&HostedError) -> bool)> = vec![
        (401, r#"{"error":"invalid_token"}"#, |e| {
            matches!(e, HostedError::InvalidToken)
        }),
        (403, r#"{"error":"no_tenant"}"#, |e| {
            matches!(e, HostedError::NoTenant)
        }),
        (403, r#"{"error":"tenant_suspended"}"#, |e| {
            matches!(e, HostedError::TenantSuspended)
        }),
        (503, r#"{"error":"hosting_unavailable"}"#, |e| {
            matches!(e, HostedError::HostingUnavailable)
        }),
        (500, r#"{"error":"boom"}"#, |e| {
            matches!(e, HostedError::Unexpected { status: 500, .. })
        }),
        (403, r#"{"error":"something_else"}"#, |e| {
            matches!(e, HostedError::Unexpected { status: 403, .. })
        }),
        (200, "not json", |e| {
            matches!(e, HostedError::Unexpected { status: 200, .. })
        }),
    ];
    for (status, body, check) in cases {
        let s = http_server(vec![(status, body)]).await;
        let e = fetch_access_token(&s.url, SECRET).await.unwrap_err();
        assert!(check(&e), "{status} {body}: {e:?}");
        assert!(!format!("{e} {e:?}").contains(SECRET));
    }
    let s = http_server(vec![(200, ok)]).await;
    let g = fetch_access_token(&s.url, SECRET).await.unwrap();
    assert_eq!(
        (g.access_token.as_str(), g.expires_in, g.endpoint.as_str()),
        ("at", 300, "wss://h/x")
    );
    let seen = s.seen.lock().unwrap();
    assert_eq!(seen[0].path, "/api/token");
    assert!(
        seen[0]
            .headers
            .to_lowercase()
            .contains(&format!("authorization: bearer {}", SECRET.to_lowercase()))
    );
}

// ------------------------------------------------------------------ URL policy

#[tokio::test]
async fn insecure_urls_refused_without_io() {
    // 192.0.2.1 is TEST-NET-1; a connection attempt would hang, so a prompt error proves no I/O.
    let t = std::time::Instant::now();
    assert!(matches!(
        WsTransport::connect("ws://192.0.2.1:9/x", "t").await,
        Err(HostedError::InsecureUrl(_))
    ));
    assert!(matches!(
        WsTransport::connect("ws://example.com/x", "t").await,
        Err(HostedError::InsecureUrl(_))
    ));
    assert!(matches!(
        fetch_access_token("http://192.0.2.1", "t").await,
        Err(HostedError::InsecureUrl(_))
    ));
    assert!(matches!(
        start_device_login("http://example.com", "n").await,
        Err(HostedError::InsecureUrl(_))
    ));
    assert!(t.elapsed() < Duration::from_secs(1));
}

#[test]
fn url_policy() {
    for ok in [
        "https://xenosynthesis.com",
        "http://127.0.0.1:8080",
        "http://[::1]:1",
        "http://localhost",
    ] {
        validate_server_url(ok).unwrap();
    }
    for ok in [
        "wss://a.b/c",
        "ws://127.0.0.1:1/x",
        "ws://[::1]/",
        "ws://localhost/",
        "https://a.b/ws",
    ] {
        validate_ws_url(ok).unwrap();
    }
    assert!(validate_server_url("http://localhost.evil.com").is_err());
    assert!(validate_server_url("ftp://x").is_err());
    assert!(validate_server_url("https://user:pw@x.com").is_err());
    assert!(validate_ws_url("http://example.com").is_err());
    assert_eq!(resolve_server_url(None).unwrap(), DEFAULT_SERVER_URL);
    assert_eq!(resolve_server_url(Some("")).unwrap(), DEFAULT_SERVER_URL);
    assert_eq!(
        resolve_server_url(Some("http://127.0.0.1:3000/")).unwrap(),
        "http://127.0.0.1:3000"
    );
    assert!(resolve_server_url(Some("http://evil.example")).is_err());
}

// ------------------------------------------------------------------ credentials

fn creds() -> Credentials {
    Credentials {
        server_url: "https://x.example".into(),
        device_id: "dev".into(),
        refresh_token: SECRET.into(),
    }
}

#[test]
fn credentials_round_trip_and_modes() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("golem").join("credentials.json");
    assert!(Credentials::load_from(&path).unwrap().is_none());
    creds().save_to(&path).unwrap();
    assert_eq!(
        std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(
        std::fs::metadata(path.parent().unwrap())
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o700
    );
    let back = Credentials::load_from(&path).unwrap().unwrap();
    assert_eq!(
        (
            back.server_url.as_str(),
            back.device_id.as_str(),
            back.refresh_token.as_str()
        ),
        ("https://x.example", "dev", SECRET)
    );
    // overwrite is atomic and leaves no temp files
    let mut c2 = creds();
    c2.device_id = "dev2".into();
    c2.save_to(&path).unwrap();
    assert_eq!(
        Credentials::load_from(&path).unwrap().unwrap().device_id,
        "dev2"
    );
    assert_eq!(
        std::fs::read_dir(path.parent().unwrap()).unwrap().count(),
        1
    );
    assert!(Credentials::delete_at(&path).unwrap());
    assert!(!Credentials::delete_at(&path).unwrap());
}

#[test]
fn credentials_refuse_open_permissions() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("credentials.json");
    creds().save_to(&path).unwrap();
    for mode in [0o644, 0o640, 0o604] {
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
        let e = Credentials::load_from(&path).unwrap_err();
        assert!(
            matches!(e, HostedError::CredentialsPermissions { .. }),
            "{e:?}"
        );
        let msg = e.to_string();
        assert!(msg.contains("chmod 600") && !msg.contains(SECRET));
    }
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    std::fs::write(&path, "{ not json").unwrap();
    let e = Credentials::load_from(&path).unwrap_err();
    assert!(matches!(e, HostedError::CredentialsFormat { .. }), "{e:?}");
}

#[test]
fn debug_output_redacts_secrets() {
    let c = creds();
    let a = auth(5);
    let g = DeviceGrant {
        refresh_token: SECRET.into(),
        device_id: "d".into(),
    };
    let t = AccessGrant {
        access_token: SECRET.into(),
        expires_in: 300,
        endpoint: "wss://h".into(),
    };
    for s in [
        format!("{c:?}"),
        format!("{c:#?}"),
        format!("{a:?}"),
        format!("{g:?}"),
        format!("{t:?}"),
        format!("{t:#?}"),
    ] {
        assert!(!s.contains(SECRET), "{s}");
        assert!(s.contains("<redacted>"));
    }
}

// ------------------------------------------------------------------ WebSocket end to end

fn text(frame: &Frame) -> Message {
    Message::text(serde_json::to_string(frame).unwrap())
}

/// Accepts one connection, requires `Bearer <SECRET>`, then: welcome, evt, ping, echo loop.
async fn ws_server() -> String {
    use tokio_tungstenite::tungstenite::handshake::server::{
        ErrorResponse, Request as HReq, Response as HRes,
    };
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let (sock, _) = listener.accept().await.unwrap();
            tokio::spawn(async move {
                let cb = |req: &HReq, resp: HRes| -> std::result::Result<HRes, ErrorResponse> {
                    let ok = req
                        .headers()
                        .get("authorization")
                        .and_then(|v| v.to_str().ok())
                        == Some(&format!("Bearer {SECRET}"));
                    if ok {
                        Ok(resp)
                    } else {
                        let mut e = ErrorResponse::new(Some("no".into()));
                        *e.status_mut() =
                            tokio_tungstenite::tungstenite::http::StatusCode::UNAUTHORIZED;
                        Err(e)
                    }
                };
                let Ok(mut ws) = tokio_tungstenite::accept_hdr_async(sock, cb).await else {
                    return;
                };
                let Some(Ok(Message::Text(t))) = ws.next().await else {
                    return;
                };
                let Frame::Req {
                    id,
                    body: Request::Hello { .. },
                } = serde_json::from_str(&t).unwrap()
                else {
                    panic!("expected hello")
                };
                let welcome = Response::Welcome {
                    protocol_version: 1,
                    server_version: "test".into(),
                    capabilities: vec!["x".into()],
                    continuum_id: "c1".into(),
                    latest_event_id: None,
                };
                ws.send(text(&Frame::Res { id, body: welcome }))
                    .await
                    .unwrap();
                while let Some(Ok(msg)) = ws.next().await {
                    match msg {
                        Message::Text(t) => {
                            let Frame::Req { id, body } = serde_json::from_str(&t).unwrap() else {
                                continue;
                            };
                            if matches!(body, Request::Subscribe { .. }) {
                                let body = Response::Subscribed {
                                    events: vec![],
                                    latest_event_id: None,
                                    gap_detected: false,
                                    snapshot: None,
                                };
                                ws.send(text(&Frame::Res { id, body })).await.unwrap();
                                let evt = SequencedTurnEvent {
                                    event_id: 1,
                                    timestamp_ms: 0,
                                    kind: TurnEventKind::TextDelta { text: "hi".into() },
                                };
                                ws.send(text(&Frame::Evt {
                                    id: 1,
                                    body: evt.clone(),
                                }))
                                .await
                                .unwrap();
                                ws.send(Message::Ping(vec![1].into())).await.unwrap();
                                // same event again as a BINARY message: must be accepted too
                                let bin = serde_json::to_vec(&Frame::Evt {
                                    id: 2,
                                    body: SequencedTurnEvent { event_id: 2, ..evt },
                                })
                                .unwrap();
                                ws.send(Message::Binary(bin.into())).await.unwrap();
                            } else if matches!(body, Request::Ping) {
                                ws.send(text(&Frame::Res {
                                    id,
                                    body: Response::Pong {
                                        continuum_idle: true,
                                    },
                                }))
                                .await
                                .unwrap();
                            }
                        }
                        Message::Close(_) => break,
                        _ => {}
                    }
                }
            });
        }
    });
    format!("ws://{addr}/agd")
}

#[tokio::test]
async fn connect_hosted_end_to_end() {
    let endpoint = ws_server().await;
    let body: &'static str = Box::leak(
        format!(r#"{{"access_token":"{SECRET}","expires_in":300,"endpoint":"{endpoint}"}}"#)
            .into_boxed_str(),
    );
    let api = http_server(vec![(200, body)]).await;
    let c = Credentials {
        server_url: api.url.clone(),
        device_id: "d".into(),
        refresh_token: "refresh-xyz".into(),
    };
    let (mut client, welcome) = connect_hosted(&c, ClientInfo::new("golem", "0"))
        .await
        .unwrap();
    assert_eq!(welcome.continuum_id, "c1");
    client.subscribe(None).await.unwrap();
    // text evt, then binary evt, interleaved with a ping (handled by the transport)
    for want in [1, 2] {
        match client.next_event().await.unwrap() {
            Some(ServerMessage::Event(e)) => assert_eq!(e.event_id, want),
            other => panic!("{other:?}"),
        }
    }
    assert!(client.ping().await.unwrap());
    // cancel-safety: dropped recv futures lose nothing
    for _ in 0..3 {
        let r = tokio::time::timeout(Duration::from_millis(20), client.next_event()).await;
        assert!(r.is_err());
    }
    assert!(client.ping().await.unwrap());
}

#[tokio::test]
async fn ws_rejects_bad_token_and_closed_is_none() {
    let endpoint = ws_server().await;
    let e = WsTransport::connect(&endpoint, "wrong").await.unwrap_err();
    assert!(matches!(e, HostedError::WsRejected(401)), "{e:?}");
    assert!(!format!("{e:?}").contains("wrong"));

    // server that closes right after the upgrade
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        let (s, _) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(s).await.unwrap();
        ws.close(None).await.unwrap();
        let _ = ws.next().await;
    });
    let mut t = WsTransport::connect(&url, "x").await.unwrap();
    assert!(t.recv().await.unwrap().is_none());
}

#[tokio::test]
async fn ws_enforces_frame_limit_both_ways() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        let (s, _) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(s).await.unwrap();
        let big = "a".repeat(5000);
        let _ = ws
            .send(text(&Frame::Evt {
                id: 1,
                body: SequencedTurnEvent {
                    event_id: 1,
                    timestamp_ms: 0,
                    kind: TurnEventKind::TextDelta { text: big },
                },
            }))
            .await;
        let _ = ws.next().await;
    });
    let mut t = WsTransport::connect_with_limit(&url, "x", 2048)
        .await
        .unwrap();
    let big = Frame::Req {
        id: 1,
        body: Request::Hello {
            protocol_version: 1,
            client: ClientInfo::new("a".repeat(3000), "0"),
            capabilities: vec![],
        },
    };
    assert!(matches!(
        t.send(big).await,
        Err(ClientError::FrameTooLarge { .. })
    ));
    assert!(matches!(
        t.recv().await,
        Err(ClientError::FrameTooLarge { .. })
    ));
    let _ = Client::new(t);
}
