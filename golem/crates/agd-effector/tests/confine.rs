//! Real-bwrap tests of the client-chosen confinement options (skipped without a working bwrap).

use std::path::{Path, PathBuf};

use agd_effector::{ConfineOptions, Host, LocalConfinement, probe_sandbox_capabilities};
use agd_proto::effect::{EffectRequest, EffectResponse, FileContent, SandboxOpts, SandboxProfile};

struct Fx {
    _tmp: tempfile::TempDir,
    ws: PathBuf,
    home: PathBuf,
    host: Host,
}

fn fixture() -> Option<Fx> {
    let caps = probe_sandbox_capabilities();
    if !caps.bwrap_available {
        eprintln!("skipping: no working bwrap");
        return None;
    }
    let tmp = tempfile::tempdir().unwrap();
    let base = std::fs::canonicalize(tmp.path()).unwrap();
    let ws = base.join("ws");
    let home = base.join("home");
    std::fs::create_dir_all(ws.join(".git")).unwrap();
    std::fs::create_dir_all(home.join(".ssh")).unwrap();
    std::fs::write(home.join("note"), "x").unwrap();
    let host = Host::with_capabilities(&ws, caps);
    Some(Fx {
        _tmp: tmp,
        ws,
        home,
        host,
    })
}

fn req(ws: &Path, script: &str) -> EffectRequest {
    EffectRequest::Exec {
        argv: vec!["/bin/sh".into(), "-c".into(), script.into()],
        cwd: ws.to_string_lossy().into_owned(),
        stdin: None,
        env: vec![],
        timeout_ms: 20_000,
        max_output_bytes: 100_000,
        sandbox: SandboxProfile::WorktreeRwNetDisabled,
        sandbox_opts: SandboxOpts {
            worktree_dir: Some(ws.to_string_lossy().into_owned()),
            ..SandboxOpts::default()
        },
        approval: None,
        secrets: Vec::new(),
    }
}

async fn run(fx: &Fx, script: &str, opts: ConfineOptions) -> (Option<i32>, String) {
    let conf = LocalConfinement {
        home: Some(fx.home.clone()),
        read_only: vec![],
    };
    match fx
        .host
        .execute_planned(1, req(&fx.ws, script), conf, opts)
        .await
    {
        EffectResponse::Exec {
            exit_code,
            stdout,
            stderr,
            ..
        } => {
            let text =
                |c: FileContent| String::from_utf8_lossy(&c.to_bytes().unwrap()).into_owned();
            (exit_code, format!("{}{}", text(stdout), text(stderr)))
        }
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn readonly_mode_command_cannot_write_in_the_workspace() {
    let Some(fx) = fixture() else { return };
    std::fs::write(fx.ws.join("a.txt"), "keep").unwrap();
    let opts = ConfineOptions {
        workspace_read_only: true,
        ..Default::default()
    };
    let (code, out) = run(&fx, "cat a.txt && touch new.txt", opts).await;
    assert_ne!(code, Some(0), "{out}");
    assert!(out.contains("keep"), "reads still work: {out}");
    assert!(!fx.ws.join("new.txt").exists());
    let (code, _) = run(&fx, "echo x > a.txt", opts).await;
    assert_ne!(code, Some(0));
    assert_eq!(
        std::fs::read_to_string(fx.ws.join("a.txt")).unwrap(),
        "keep"
    );
    let (code, _) = run(&fx, "echo x > .git/HEAD", opts).await;
    assert_ne!(code, Some(0));
}

#[tokio::test]
async fn auto_mode_writes_files_but_not_under_git_and_git_commands_can() {
    let Some(fx) = fixture() else { return };
    let auto = ConfineOptions {
        git_read_only: true,
        ..Default::default()
    };
    let (code, out) = run(&fx, "echo hi > new.txt", auto).await;
    assert_eq!(code, Some(0), "{out}");
    assert_eq!(
        std::fs::read_to_string(fx.ws.join("new.txt")).unwrap(),
        "hi\n"
    );
    let (code, _) = run(&fx, "touch .git/evil", auto).await;
    assert_ne!(code, Some(0));
    assert!(!fx.ws.join(".git/evil").exists());
    let (code, _) = run(&fx, "echo x > .git/HEAD", auto).await;
    assert_ne!(code, Some(0));
    // A recognised git command runs with .git writable.
    let (code, out) = run(&fx, "touch .git/ok", ConfineOptions::default()).await;
    assert_eq!(code, Some(0), "{out}");
    assert!(fx.ws.join(".git/ok").exists());
}

#[tokio::test]
async fn confined_net_has_network_interfaces_while_home_stays_hidden() {
    let Some(fx) = fixture() else { return };
    let ifaces = "tail -n +3 /proc/net/dev | cut -d: -f1 | tr -d ' ' | sort | tr '\\n' ' '";
    let (_, off) = run(&fx, ifaces, ConfineOptions::default()).await;
    assert_eq!(off.trim(), "lo", "net off: {off}");
    let host_ifaces: Vec<String> = std::fs::read_to_string("/proc/net/dev")
        .unwrap()
        .lines()
        .skip(2)
        .filter_map(|l| l.split(':').next().map(|s| s.trim().to_string()))
        .collect();
    let net = ConfineOptions {
        network: true,
        git_read_only: true,
        ..Default::default()
    };
    let (code, on) = run(&fx, ifaces, net).await;
    assert_eq!(code, Some(0));
    for i in &host_ifaces {
        assert!(on.split_whitespace().any(|n| n == i), "{i} missing in {on}");
    }
    // Home stays hidden, .git stays read-only, workspace writable.
    let (_, out) = run(&fx, "ls -A $PWD/../home | wc -l", net).await;
    assert_eq!(out.trim(), "0", "home must be empty: {out}");
    let (code, _) = run(&fx, "touch .git/evil", net).await;
    assert_ne!(code, Some(0));
    let (code, _) = run(&fx, "touch fine", net).await;
    assert_eq!(code, Some(0));
}
