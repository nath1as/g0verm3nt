use serde_json::{Value, json};
use std::fs;
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::{Child, Command, Output, Stdio};
use std::time::Duration;

struct Gateway(Child);
impl Drop for Gateway {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn tick(root: &Path, origin: &str, body: &Value, execute: bool) -> Output {
    let path = root.join("request.json");
    fs::write(&path, body.to_string()).unwrap();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_xeno-watch"));
    cmd.env("XENOSYNTHESIS_API_KEY", "watch-loopback-test")
        .env("XENOSYNTHESIS_ORIGIN", origin)
        .env_remove("XENOSYNTHESIS_SESSION_KEY")
        .arg(path)
        .arg("--state")
        .arg(root.join("watch"))
        .arg("--report");
    if execute {
        cmd.arg("--execute");
    }
    cmd.output().unwrap()
}

fn successful(out: Output) -> (Value, Value) {
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let event = if out.stdout.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&out.stdout).unwrap()
    };
    (event, serde_json::from_slice(&out.stderr).unwrap())
}

#[test]
#[ignore = "set AGD_GATEWAY_BIN to the compiled gateway"]
fn recurring_release_watch_across_real_gateway_and_restart() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let addr = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    let origin = format!("http://{addr}");
    fs::write(root.join("keys"), "demo:watch-loopback-test\n").unwrap();
    let gateway = Gateway(
        Command::new(std::env::var("AGD_GATEWAY_BIN").unwrap())
            .env("TOKIO_WORKER_THREADS", "1")
            .arg("--listen")
            .arg(addr.to_string())
            .arg("--data-dir")
            .arg(root.join("data"))
            .arg("--uds-dir")
            .arg(root.join("uds"))
            .arg("--api-keys-file")
            .arg(root.join("keys"))
            .arg("--upstream-model")
            .arg("fixture")
            .stdout(Stdio::null())
            .spawn()
            .unwrap(),
    );
    assert!((0..100).any(|_| {
        if TcpStream::connect_timeout(&addr, Duration::from_millis(100)).is_ok() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(30));
        false
    }));
    let mut input = json!({"model":"fixture","scope":"ci","subject":"main",
        "inputs":{"green":false,"approved":false},
        "goals":{"release":"green ? approved : Bool(false)"}});
    let (first, stats) = successful(tick(root, &origin, &input, false));
    assert_eq!(first["changes"]["release"]["current"]["value"], false);
    assert_eq!(stats["provider_calls"], 0);
    // Keep only the blocking ground. Approval can change independently.
    let first_cause = first["changes"]["release"]["current"]["because"].clone();
    assert_eq!(first_cause.as_object().unwrap().len(), 1);
    let unchanged = first_cause.as_object().unwrap().keys().next().unwrap();
    let other = if unchanged == "green" {
        "approved"
    } else {
        "green"
    };
    input["inputs"][other] = json!(true);
    let (silent, stats) = successful(tick(root, &origin, &input, false));
    assert!(silent.is_null());
    assert_eq!(stats["gateway_calls"], 0);
    input["inputs"][unchanged] = json!(true);
    let (changed, stats) = successful(tick(root, &origin, &input, false));
    assert_eq!(stats["gateway_calls"], 1);
    assert_eq!(
        changed["changes"]["release"]["previous"]["because"],
        first_cause
    );
    assert_eq!(
        changed["changes"]["release"]["current"]["because"],
        input["inputs"]
    );
    input["subject"] = json!("next-release");
    let (fresh, stats) = successful(tick(root, &origin, &input, false));
    assert_eq!(stats["gateway_calls"], 1);
    assert!(fresh["changes"]["release"].get("previous").is_none());

    // A provider allowlist in a file never enables paid work by itself.
    input["inputs"]["approved"] =
        json!({"source":"owner","revision":"1","criterion":"approval","text":"private detail"});
    input["allow_provider"] = json!(["approved"]);
    let (open, stats) = successful(tick(root, &origin, &input, false));
    assert_eq!(open["changes"]["release"], json!({"current":null}));
    assert_eq!(stats["provider_calls"], 0);
    let baseline = root.join("watch/last.json");
    let saved = fs::read_to_string(&baseline).unwrap();
    assert!(!saved.contains("private detail"));
    assert!(!saved.contains("watch-loopback-test"));
    let unavailable = tick(root, &origin, &input, true);
    assert!(!unavailable.status.success());
    assert!(unavailable.stdout.is_empty());
    assert_eq!(fs::read_to_string(&baseline).unwrap(), saved);
    input["inputs"]["green"] = json!(false);
    let (blocked, stats) = successful(tick(root, &origin, &input, false));
    assert_eq!(stats["gateway_calls"], 1);
    assert_eq!(blocked["changes"]["release"]["previous"], Value::Null);
    assert_eq!(
        blocked["changes"]["release"]["current"]["because"],
        json!({"green":false})
    );
    for rev in 2..=17 {
        input["inputs"]["approved"]["text"] = json!(format!("review changed while red {rev}"));
        input["inputs"]["approved"]["revision"] = json!(rev.to_string());
        let (silent, stats) = successful(tick(root, &origin, &input, false));
        assert!(silent.is_null());
        assert_eq!(stats["gateway_calls"], 0);
    }
    input["inputs"]["green"] = json!(true);
    let (withdrawn, stats) = successful(tick(root, &origin, &input, false));
    assert_eq!(stats["gateway_calls"], 1);
    assert_eq!(withdrawn["changes"]["release"]["previous"]["value"], false);
    assert!(withdrawn["changes"]["release"]["current"].is_null());
    drop(gateway);
    // Unknown requires a fresh check and cannot be silenced by a network error.
    assert!(!tick(root, &origin, &input, false).status.success());
}
