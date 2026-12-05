//! Login and hosted session against in-process servers on 127.0.0.1 (plain http/ws are
//! allowed for loopback).

use std::collections::VecDeque;
use std::os::unix::fs::PermissionsExt;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agd_client::hosted::{Credentials, PollTiming};
use agd_proto::{
    DaemonStatusSnapshot, Frame, Request, Response, StreamSnapshotData, TaintLevel, UsageReport,
};
use futures_util::{SinkExt, StreamExt};
use golem::GolemError;
use golem::cli::LoginArgs;
use golem::hosted::{hosted_once_frame, login, logout, whoami};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::Message;

const ACCESS: &str = "access-token-s3cr3t-0123456789";
const REFRESH: &str = "refresh-token-s3cr3t-9876543210";

/// Serves `script` (status, body) in order, repeating the last entry; records request heads.
async fn http_server(script: Vec<(u16, String)>) -> (String, Arc<Mutex<Vec<String>>>) {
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
                seen.lock().unwrap().push(head);
                let (status, body) = {
                    let mut q = queue.lock().unwrap();
                    if q.len() > 1 {
                        q.pop_front().unwrap()
                    } else {
                        q[0].clone()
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
    (url, seen)
}

fn snapshot() -> StreamSnapshotData {
    StreamSnapshotData {
        committed_lines: vec!["User: hello from the hosted stub".into()],
        provisional_buffer: String::new(),
        status: DaemonStatusSnapshot {
            continuum_idle: true,
            active_model: "stub-model".into(),
            effective_taint: TaintLevel::TrustedUser,
            kv_cache_hit_pct: 0.0,
            total_billed_usd: 0.0,
            total_usage: UsageReport::default(),
            llm_calls: 0,
            active_workers: 0,
            worker_activity: Vec::new(),
            recent_workers: Vec::new(),
            tasks: Vec::new(),
            pending_questions: Vec::new(),
            pending_approvals: Vec::new(),
            queued_steers: 0,
            queued_follow_ups: 0,
            shards: Vec::new(),
            intentions_count: 0,
            sleep_triggers: 0,
        },
        latest_event_id: None,
        transcript: vec![],
        partial_text: None,
        partial_reasoning: None,
    }
}

fn text(frame: &Frame) -> Message {
    Message::text(serde_json::to_string(frame).unwrap())
}

/// WebSocket daemon stub: needs `Bearer ACCESS`, answers hello and stream snapshot requests.
async fn ws_daemon() -> String {
    use tokio_tungstenite::tungstenite::handshake::server::{
        ErrorResponse, Request as HReq, Response as HRes,
    };
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let (sock, _) = listener.accept().await.unwrap();
            tokio::spawn(async move {
                let cb = |req: &HReq, resp: HRes| -> Result<HRes, ErrorResponse> {
                    let want = format!("Bearer {ACCESS}");
                    let ok = req
                        .headers()
                        .get("authorization")
                        .and_then(|v| v.to_str().ok())
                        == Some(want.as_str());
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
                while let Some(Ok(msg)) = ws.next().await {
                    let Message::Text(t) = msg else { continue };
                    let Frame::Req { id, body } = serde_json::from_str(&t).unwrap() else {
                        continue;
                    };
                    let body = match body {
                        Request::Hello { .. } => Response::Welcome {
                            protocol_version: 1,
                            server_version: "stub".into(),
                            capabilities: vec![],
                            continuum_id: "c1".into(),
                            latest_event_id: None,
                        },
                        Request::StreamSnapshot => Response::StreamSnapshot(snapshot()),
                        _ => continue,
                    };
                    ws.send(text(&Frame::Res { id, body })).await.unwrap();
                }
            });
        }
    });
    format!("ws://{addr}/agd")
}

const FAST: PollTiming = PollTiming {
    slow_down_step: Duration::ZERO,
    min_interval: Duration::ZERO,
};

fn login_args(server: &str) -> LoginArgs {
    LoginArgs {
        server: Some(server.into()),
        name: Some("test box".into()),
        no_browser: true,
        force: false,
    }
}

#[tokio::test]
async fn login_saves_0600_credentials_and_prints_code_never_tokens() {
    let (url, seen) = http_server(vec![
        (
            200,
            r#"{"device_code":"dc-secret","user_code":"BCDF-GHJK","verification_uri":"https://x/device","verification_uri_complete":"https://x/device?c=BCDF-GHJK","expires_in":600,"interval":0}"#.into(),
        ),
        (400, r#"{"error":"authorization_pending"}"#.into()),
        (200, format!(r#"{{"refresh_token":"{REFRESH}","device_id":"dev-42"}}"#)),
    ])
    .await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cfg").join("credentials.json");
    let mut out = Vec::new();
    let opened = Arc::new(Mutex::new(Vec::new()));
    let o2 = opened.clone();
    let opener = move |u: &str| o2.lock().unwrap().push(u.to_string());
    login(
        &login_args(&url),
        None,
        &path,
        FAST,
        &mut out,
        Some(&opener),
    )
    .await
    .unwrap();
    let out = String::from_utf8(out).unwrap();
    assert!(out.contains("BCDF-GHJK"), "{out}");
    assert!(out.contains("https://x/device?c=BCDF-GHJK"), "{out}");
    assert!(out.contains("logged in as device dev-42"), "{out}");
    assert!(
        !out.contains(REFRESH) && !out.contains("dc-secret"),
        "{out}"
    );
    assert_eq!(
        opened.lock().unwrap().as_slice(),
        ["https://x/device?c=BCDF-GHJK"]
    );
    assert!(seen.lock().unwrap()[0].contains("POST /api/device/code"));

    let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
    let creds = Credentials::load_from(&path).unwrap().unwrap();
    assert_eq!(creds.device_id, "dev-42");
    assert_eq!(creds.refresh_token, REFRESH);
    assert_eq!(creds.server_url, url);

    // whoami: server and device, never the token
    let mut w = Vec::new();
    whoami(&path, &mut w).unwrap();
    let w = String::from_utf8(w).unwrap();
    assert!(
        w.contains("dev-42") && w.contains(&url) && !w.contains(REFRESH),
        "{w}"
    );

    // second login without --force does nothing
    let mut again = Vec::new();
    login(&login_args(&url), None, &path, FAST, &mut again, None)
        .await
        .unwrap();
    let again = String::from_utf8(again).unwrap();
    assert!(
        again.contains("--force") && again.contains("dev-42"),
        "{again}"
    );
    assert_eq!(seen.lock().unwrap().len(), 3, "no further requests");

    // logout deletes and mentions the dashboard
    let mut l = Vec::new();
    logout(&path, &mut l).unwrap();
    assert!(String::from_utf8(l).unwrap().contains("dashboard"));
    assert!(!path.exists());
    let mut w = Vec::new();
    whoami(&path, &mut w).unwrap();
    assert_eq!(String::from_utf8(w).unwrap().trim(), "not logged in");
}

#[tokio::test]
async fn login_uses_env_server_when_flag_absent() {
    let (url, seen) = http_server(vec![(500, "{}".into())]).await;
    let dir = tempfile::tempdir().unwrap();
    let mut args = login_args("");
    args.server = None;
    let mut out = Vec::new();
    let err = login(
        &args,
        Some(&url),
        &dir.path().join("c.json"),
        FAST,
        &mut out,
        None,
    )
    .await
    .unwrap_err();
    assert!(matches!(err, GolemError::Hosted(_)));
    assert_eq!(
        seen.lock().unwrap().len(),
        1,
        "the env server was contacted"
    );
}

#[tokio::test]
async fn hosted_once_renders_snapshot_from_websocket_stub() {
    let endpoint = ws_daemon().await;
    let (url, seen) = http_server(vec![(
        200,
        format!(r#"{{"access_token":"{ACCESS}","expires_in":300,"endpoint":"{endpoint}"}}"#),
    )])
    .await;
    let creds = Credentials {
        server_url: url,
        device_id: "dev-42".into(),
        refresh_token: REFRESH.into(),
    };
    let frame = hosted_once_frame(&creds, 100, 30).await.unwrap();
    assert!(frame.contains("hello from the hosted stub"), "{frame}");
    assert!(!frame.contains(ACCESS) && !frame.contains(REFRESH));
    let seen = seen.lock().unwrap();
    assert!(seen[0].contains("POST /api/token"));
}

#[tokio::test]
async fn hosting_unavailable_is_reported_plainly() {
    let (url, _) = http_server(vec![(503, r#"{"error":"hosting_unavailable"}"#.into())]).await;
    let creds = Credentials {
        server_url: url,
        device_id: "d".into(),
        refresh_token: REFRESH.into(),
    };
    let err = hosted_once_frame(&creds, 100, 30).await.unwrap_err();
    assert_eq!(err.to_string(), "hosting is not live yet");
}

#[tokio::test]
async fn no_tenant_and_revoked_messages_come_through() {
    let (url, _) = http_server(vec![(403, r#"{"error":"no_tenant"}"#.into())]).await;
    let creds = Credentials {
        server_url: url.clone(),
        device_id: "d".into(),
        refresh_token: REFRESH.into(),
    };
    let err = hosted_once_frame(&creds, 100, 30).await.unwrap_err();
    assert_eq!(
        err.to_string(),
        format!("no hosted mind on this account yet: redeem an invite at {url}/dashboard")
    );
    let (url, _) = http_server(vec![(401, r#"{"error":"invalid_token"}"#.into())]).await;
    let creds = Credentials {
        server_url: url,
        ..creds
    };
    let err = hosted_once_frame(&creds, 100, 30).await.unwrap_err();
    assert!(err.to_string().contains("run `golem login`"));
    assert!(!err.to_string().contains(REFRESH));
}
