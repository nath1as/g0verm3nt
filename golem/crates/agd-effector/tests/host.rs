use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use agd_effector::Host;
use agd_proto::effect::{
    EffectErrorCode, EffectRequest, EffectResponse, FileContent, FileKind, SandboxCapabilities,
    SandboxOpts, SandboxProfile, WriteExpectation,
};

fn no_sandbox() -> SandboxCapabilities {
    SandboxCapabilities {
        bwrap_path: None,
        bwrap_available: false,
        bwrap_error: Some("not available in tests".to_string()),
        landlock_lsm_enabled: false,
        landlock_abi: None,
    }
}

fn host(root: &Path) -> Host {
    Host::with_capabilities(root, no_sandbox())
}

fn p(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn write_req(path: &Path, text: &str, expect: WriteExpectation) -> EffectRequest {
    EffectRequest::FsWrite {
        path: p(path),
        content: FileContent::Utf8(text.to_string()),
        create_dirs: false,
        expect,
        approval: None,
    }
}

fn hash_of(bytes: &[u8]) -> String {
    blake3::hash(bytes).to_hex().to_string()
}

fn assert_error(resp: &EffectResponse, want: EffectErrorCode) {
    match resp {
        EffectResponse::Error { code, .. } => assert_eq!(*code, want, "{resp:?}"),
        other => panic!("expected error {want:?}, got {other:?}"),
    }
}

fn exec_req(argv: &[&str], timeout_ms: u64, max_output_bytes: u64) -> EffectRequest {
    EffectRequest::Exec {
        argv: argv.iter().map(|s| s.to_string()).collect(),
        cwd: p(&std::env::current_dir().unwrap()),
        stdin: None,
        env: vec![],
        timeout_ms,
        max_output_bytes,
        sandbox: SandboxProfile::HostFull,
        sandbox_opts: SandboxOpts::default(),
        approval: None,
        secrets: Vec::new(),
    }
}

fn dir_names(dir: &Path) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    v.sort();
    v
}

#[tokio::test]
async fn atomic_write_leaves_no_temp_file_and_replaces_content() {
    let tmp = tempfile::tempdir().unwrap();
    let h = host(tmp.path());
    let file = tmp.path().join("a.txt");

    let r = h
        .execute(1, write_req(&file, "one", WriteExpectation::Absent))
        .await;
    let EffectResponse::Written { hash, size, .. } = r else {
        panic!("{r:?}")
    };
    assert_eq!(hash, hash_of(b"one"));
    assert_eq!(size, 3);

    let r = h
        .execute(2, write_req(&file, "two two", WriteExpectation::Any))
        .await;
    assert!(
        matches!(r, EffectResponse::Written { size: 7, .. }),
        "{r:?}"
    );
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "two two");
    assert_eq!(
        dir_names(tmp.path()),
        vec!["a.txt"],
        "no temp file may remain"
    );
}

#[tokio::test]
async fn write_is_never_partial_while_readers_poll() {
    let tmp = tempfile::tempdir().unwrap();
    let h = Arc::new(host(tmp.path()));
    let file = tmp.path().join("big.txt");
    let a = "a".repeat(2 * 1024 * 1024);
    let b = "b".repeat(2 * 1024 * 1024);
    std::fs::write(&file, &a).unwrap();

    let reader = {
        let file = file.clone();
        let (a, b) = (a.clone(), b.clone());
        std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_millis(1500);
            let mut reads = 0;
            while Instant::now() < deadline {
                let got = std::fs::read_to_string(&file).unwrap();
                assert!(
                    got == a || got == b,
                    "partial file observed ({} bytes)",
                    got.len()
                );
                reads += 1;
            }
            reads
        })
    };
    for i in 0..20 {
        let text = if i % 2 == 0 { &b } else { &a };
        let r = h
            .execute(i, write_req(&file, text, WriteExpectation::Any))
            .await;
        assert!(matches!(r, EffectResponse::Written { .. }), "{r:?}");
    }
    assert!(reader.join().unwrap() > 0);
    assert_eq!(dir_names(tmp.path()), vec!["big.txt"]);
}

#[tokio::test]
async fn failed_write_removes_temp_file() {
    let tmp = tempfile::tempdir().unwrap();
    let h = host(tmp.path());
    let file = tmp.path().join("f.txt");
    std::fs::write(&file, "orig").unwrap();
    let r = h
        .execute(1, write_req(&file, "new", WriteExpectation::Absent))
        .await;
    assert_error(&r, EffectErrorCode::ExpectationFailed);
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "orig");
    assert_eq!(dir_names(tmp.path()), vec!["f.txt"]);
}

#[tokio::test]
async fn write_expectations_hash_mismatch_and_absent_on_existing_fail() {
    let tmp = tempfile::tempdir().unwrap();
    let h = host(tmp.path());
    let file = tmp.path().join("f.txt");
    std::fs::write(&file, "orig").unwrap();

    let r = h
        .execute(
            1,
            write_req(&file, "x", WriteExpectation::Hash(hash_of(b"other"))),
        )
        .await;
    assert_error(&r, EffectErrorCode::ExpectationFailed);
    let r = h
        .execute(2, write_req(&file, "x", WriteExpectation::Absent))
        .await;
    assert_error(&r, EffectErrorCode::ExpectationFailed);
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "orig");

    // Hash expectation on a missing file also fails; a matching hash succeeds.
    let missing = tmp.path().join("missing.txt");
    let r = h
        .execute(
            3,
            write_req(&missing, "x", WriteExpectation::Hash(hash_of(b"orig"))),
        )
        .await;
    assert_error(&r, EffectErrorCode::ExpectationFailed);
    assert!(!missing.exists());
    let r = h
        .execute(
            4,
            write_req(&file, "new", WriteExpectation::Hash(hash_of(b"orig"))),
        )
        .await;
    assert!(matches!(r, EffectResponse::Written { .. }), "{r:?}");
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "new");
}

#[tokio::test]
async fn write_create_dirs_and_missing_parent() {
    let tmp = tempfile::tempdir().unwrap();
    let h = host(tmp.path());
    let file = tmp.path().join("x/y/z.txt");
    let r = h
        .execute(1, write_req(&file, "hi", WriteExpectation::Any))
        .await;
    assert_error(&r, EffectErrorCode::NotFound);
    let r = h
        .execute(
            2,
            EffectRequest::FsWrite {
                path: p(&file),
                content: FileContent::Utf8("hi".into()),
                create_dirs: true,
                expect: WriteExpectation::Absent,
                approval: None,
            },
        )
        .await;
    assert!(matches!(r, EffectResponse::Written { .. }), "{r:?}");
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "hi");
}

#[tokio::test]
async fn read_if_hash_differs_returns_not_modified() {
    let tmp = tempfile::tempdir().unwrap();
    let h = host(tmp.path());
    let file = tmp.path().join("r.txt");
    std::fs::write(&file, "hello").unwrap();
    let read = |hash: Option<String>| EffectRequest::FsRead {
        path: p(&file),
        max_bytes: 1024,
        if_hash_differs: hash,
    };

    let r = h.execute(1, read(None)).await;
    let EffectResponse::Read {
        content,
        hash,
        size,
        truncated,
        ..
    } = r
    else {
        panic!("{r:?}")
    };
    assert_eq!(content, FileContent::Utf8("hello".into()));
    assert_eq!(hash, hash_of(b"hello"));
    assert_eq!((size, truncated), (5, false));

    let r = h.execute(2, read(Some(hash.clone()))).await;
    assert!(
        matches!(&r, EffectResponse::NotModified { hash: h2, .. } if *h2 == hash),
        "{r:?}"
    );

    let r = h.execute(3, read(Some(hash_of(b"stale")))).await;
    assert!(matches!(r, EffectResponse::Read { .. }), "{r:?}");
}

#[tokio::test]
async fn read_truncates_at_max_bytes_on_char_boundary() {
    let tmp = tempfile::tempdir().unwrap();
    let h = host(tmp.path());
    let file = tmp.path().join("u.txt");
    std::fs::write(&file, "aé€b").unwrap(); // 1 + 2 + 3 + 1 bytes
    let r = h
        .execute(
            1,
            EffectRequest::FsRead {
                path: p(&file),
                max_bytes: 2,
                if_hash_differs: None,
            },
        )
        .await;
    let EffectResponse::Read {
        content,
        hash,
        size,
        truncated,
        ..
    } = r
    else {
        panic!("{r:?}")
    };
    assert_eq!(content, FileContent::Utf8("a".into()));
    assert!(truncated);
    assert_eq!(size, 7);
    assert_eq!(
        hash,
        hash_of("aé€b".as_bytes()),
        "hash covers the full content"
    );
}

#[tokio::test]
async fn non_utf8_round_trips_as_base64() {
    let tmp = tempfile::tempdir().unwrap();
    let h = host(tmp.path());
    let file = tmp.path().join("bin");
    let bytes: Vec<u8> = vec![0xff, 0xfe, 0x00, 0x80, b'a', 0xc3];
    let content = FileContent::from_bytes(bytes.clone());
    assert!(matches!(content, FileContent::Base64(_)));

    let r = h
        .execute(
            1,
            EffectRequest::FsWrite {
                path: p(&file),
                content,
                create_dirs: false,
                expect: WriteExpectation::Any,
                approval: None,
            },
        )
        .await;
    assert!(matches!(r, EffectResponse::Written { .. }), "{r:?}");
    assert_eq!(std::fs::read(&file).unwrap(), bytes);

    let r = h
        .execute(
            2,
            EffectRequest::FsRead {
                path: p(&file),
                max_bytes: 1024,
                if_hash_differs: None,
            },
        )
        .await;
    let EffectResponse::Read { content, hash, .. } = r else {
        panic!("{r:?}")
    };
    assert!(matches!(content, FileContent::Base64(_)), "{content:?}");
    assert_eq!(content.to_bytes().unwrap(), bytes);
    assert_eq!(hash, hash_of(&bytes));
}

#[tokio::test]
async fn stat_and_error_codes() {
    let tmp = tempfile::tempdir().unwrap();
    let h = host(tmp.path());
    let file = tmp.path().join("s.txt");
    std::fs::write(&file, "abc").unwrap();
    std::os::unix::fs::symlink(&file, tmp.path().join("link")).unwrap();

    let r = h.execute(1, EffectRequest::FsStat { path: p(&file) }).await;
    assert!(
        matches!(
            r,
            EffectResponse::Stat {
                exists: true,
                kind: FileKind::File,
                size: 3,
                is_symlink: false,
                ..
            }
        ),
        "{r:?}"
    );
    let r = h
        .execute(
            2,
            EffectRequest::FsStat {
                path: p(&tmp.path().join("link")),
            },
        )
        .await;
    assert!(
        matches!(
            r,
            EffectResponse::Stat {
                exists: true,
                is_symlink: true,
                ..
            }
        ),
        "{r:?}"
    );
    let r = h
        .execute(
            3,
            EffectRequest::FsStat {
                path: p(tmp.path()),
            },
        )
        .await;
    assert!(
        matches!(
            r,
            EffectResponse::Stat {
                kind: FileKind::Dir,
                ..
            }
        ),
        "{r:?}"
    );
    let r = h
        .execute(
            4,
            EffectRequest::FsStat {
                path: p(&tmp.path().join("nope")),
            },
        )
        .await;
    assert!(
        matches!(r, EffectResponse::Stat { exists: false, .. }),
        "{r:?}"
    );

    let read = |path: &Path| EffectRequest::FsRead {
        path: p(path),
        max_bytes: 10,
        if_hash_differs: None,
    };
    assert_error(
        &h.execute(5, read(&tmp.path().join("nope"))).await,
        EffectErrorCode::NotFound,
    );
    assert_error(
        &h.execute(6, read(tmp.path())).await,
        EffectErrorCode::IsDirectory,
    );
    assert_error(
        &h.execute(7, write_req(tmp.path(), "x", WriteExpectation::Any))
            .await,
        EffectErrorCode::IsDirectory,
    );
}

#[tokio::test]
async fn write_preserves_mode_and_follows_symlink() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir().unwrap();
    let h = host(tmp.path());
    let file = tmp.path().join("run.sh");
    std::fs::write(&file, "#!/bin/sh\n").unwrap();
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).unwrap();
    let link = tmp.path().join("link.sh");
    std::os::unix::fs::symlink(&file, &link).unwrap();

    let r = h
        .execute(
            1,
            write_req(&link, "#!/bin/sh\necho hi\n", WriteExpectation::Any),
        )
        .await;
    assert!(matches!(r, EffectResponse::Written { .. }), "{r:?}");
    assert!(
        std::fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(
        std::fs::read_to_string(&file).unwrap(),
        "#!/bin/sh\necho hi\n"
    );
    assert_eq!(
        std::fs::metadata(&file).unwrap().permissions().mode() & 0o777,
        0o755
    );
}

#[tokio::test]
async fn search_finds_matches() {
    let tmp = tempfile::tempdir().unwrap();
    let h = host(tmp.path());
    std::fs::write(tmp.path().join("src.rs"), "fn a() {}\nfn needle() {}\n").unwrap();
    let r = h
        .execute(
            1,
            EffectRequest::Search {
                dir: p(tmp.path()),
                pattern: "needle".into(),
                max_matches: 10,
            },
        )
        .await;
    let EffectResponse::Search {
        matches, truncated, ..
    } = r
    else {
        panic!("{r:?}")
    };
    assert!(!truncated);
    assert_eq!(matches.len(), 1);
    assert_eq!(
        (matches[0].path.as_str(), matches[0].line_number),
        ("src.rs", 2)
    );
}

#[tokio::test]
async fn exec_runs_with_stdin_env_and_exit_code() {
    let tmp = tempfile::tempdir().unwrap();
    let h = host(tmp.path());
    let mut req = exec_req(
        &["sh", "-c", "cat; printf '%s' \"$FOO\" >&2; exit 3"],
        5000,
        1 << 20,
    );
    if let EffectRequest::Exec { stdin, env, .. } = &mut req {
        *stdin = Some(FileContent::Utf8("piped".into()));
        env.push(("FOO".into(), "bar".into()));
    }
    let r = h.execute(1, req).await;
    let EffectResponse::Exec {
        exit_code,
        stdout,
        stderr,
        timed_out,
        cancelled,
        pgid,
        ..
    } = r
    else {
        panic!("{r:?}")
    };
    assert_eq!(exit_code, Some(3));
    assert_eq!(stdout, FileContent::Utf8("piped".into()));
    assert_eq!(stderr, FileContent::Utf8("bar".into()));
    assert!(!timed_out && !cancelled);
    assert!(pgid.is_some());
}

#[tokio::test]
async fn exec_fails_closed_without_sandbox_and_on_bad_spawn() {
    let tmp = tempfile::tempdir().unwrap();
    let h = host(tmp.path());
    let mut req = exec_req(&["true"], 1000, 1000);
    if let EffectRequest::Exec { sandbox, .. } = &mut req {
        *sandbox = SandboxProfile::NetDisabled;
    }
    assert_error(
        &h.execute(1, req).await,
        EffectErrorCode::SandboxUnavailable,
    );
    assert_error(
        &h.execute(2, exec_req(&["/definitely/not/a/program"], 1000, 1000))
            .await,
        EffectErrorCode::SpawnFailed,
    );
    assert_error(
        &h.execute(3, exec_req(&[], 1000, 1000)).await,
        EffectErrorCode::SpawnFailed,
    );
}

#[tokio::test]
async fn exec_output_is_bounded() {
    let tmp = tempfile::tempdir().unwrap();
    let h = host(tmp.path());
    let r = h
        .execute(
            1,
            exec_req(
                &["sh", "-c", "head -c 200000 /dev/zero | tr '\\0' x"],
                10_000,
                1000,
            ),
        )
        .await;
    let EffectResponse::Exec {
        stdout,
        truncated,
        exit_code,
        ..
    } = r
    else {
        panic!("{r:?}")
    };
    assert_eq!(stdout, FileContent::Utf8("x".repeat(1000)));
    assert!(truncated);
    assert_eq!(exit_code, Some(0));
}

fn pid_gone(pid: i32) -> bool {
    match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        Err(_) => true,
        Ok(stat) => stat.rsplit(") ").next().and_then(|s| s.chars().next()) == Some('Z'),
    }
}

async fn wait_gone(pid: i32) -> bool {
    for _ in 0..40 {
        if pid_gone(pid) {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    false
}

#[tokio::test]
async fn exec_timeout_kills_whole_process_group() {
    let tmp = tempfile::tempdir().unwrap();
    let h = host(tmp.path());
    let pid_file = tmp.path().join("grandchild.pid");
    let script = format!("sleep 30 & echo $! > '{}'; wait", pid_file.display());

    let start = Instant::now();
    let r = h
        .execute(1, exec_req(&["sh", "-c", &script], 300, 1000))
        .await;
    assert!(start.elapsed() < Duration::from_secs(5));
    let EffectResponse::Exec {
        timed_out,
        cancelled,
        exit_code,
        ..
    } = r
    else {
        panic!("{r:?}")
    };
    assert!(timed_out && !cancelled);
    assert_eq!(exit_code, None);

    let pid: i32 = std::fs::read_to_string(&pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(
        wait_gone(pid).await,
        "grandchild {pid} survived the group kill"
    );
}

#[tokio::test]
async fn cancel_stops_a_running_command() {
    let tmp = tempfile::tempdir().unwrap();
    let h = Arc::new(host(tmp.path()));
    let pid_file = tmp.path().join("grandchild.pid");
    let script = format!("sleep 30 & echo $! > '{}'; wait", pid_file.display());

    let runner = {
        let h = h.clone();
        tokio::spawn(async move {
            h.execute(77, exec_req(&["sh", "-c", &script], 60_000, 1000))
                .await
        })
    };
    // Wait for the grandchild to exist so we cancel a really running command.
    for _ in 0..100 {
        if pid_file.exists()
            && !std::fs::read_to_string(&pid_file)
                .unwrap()
                .trim()
                .is_empty()
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let start = Instant::now();
    assert_eq!(
        h.execute(78, EffectRequest::Cancel { op_id: 77 }).await,
        EffectResponse::Cancelled
    );
    let r = runner.await.unwrap();
    assert!(start.elapsed() < Duration::from_secs(5));
    let EffectResponse::Exec {
        cancelled,
        timed_out,
        ..
    } = r
    else {
        panic!("{r:?}")
    };
    assert!(cancelled && !timed_out);

    let pid: i32 = std::fs::read_to_string(&pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(wait_gone(pid).await, "grandchild {pid} survived cancel");

    // Cancelling an unknown or finished op is harmless.
    assert_eq!(
        h.execute(79, EffectRequest::Cancel { op_id: 77 }).await,
        EffectResponse::Cancelled
    );
}

#[tokio::test]
async fn dropping_execute_future_kills_the_process_group() {
    let tmp = tempfile::tempdir().unwrap();
    let h = host(tmp.path());
    let pid_file = tmp.path().join("grandchild.pid");
    let script = format!("sleep 30 & echo $! > '{}'; wait", pid_file.display());
    let fut = h.execute(1, exec_req(&["sh", "-c", &script], 60_000, 1000));
    let _ = tokio::time::timeout(Duration::from_millis(500), fut).await; // drops the future
    let pid: i32 = std::fs::read_to_string(&pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(
        wait_gone(pid).await,
        "grandchild {pid} survived future drop"
    );
}

#[test]
fn probe_reports_host_info() {
    let tmp = tempfile::tempdir().unwrap();
    let h = Host::probe(tmp.path()).with_host_id("fixed-id");
    let info = h.info();
    assert_eq!(info.host_id, "fixed-id");
    assert_eq!(
        info.workspace_root,
        p(&std::fs::canonicalize(tmp.path()).unwrap())
    );
    assert_eq!(info.os, std::env::consts::OS);
    assert!(Host::probe(tmp.path()).info().host_id.len() == 32);
}

#[tokio::test]
async fn fs_realpath_resolves_symlinks_on_the_nearest_existing_ancestor() {
    let dir = tempfile::tempdir().unwrap();
    let base = std::fs::canonicalize(dir.path()).unwrap();
    let real = base.join("real");
    std::fs::create_dir_all(&real).unwrap();
    std::os::unix::fs::symlink(&real, base.join("link")).unwrap();
    let h = host(&base);

    let resolved = |path: String| async {
        match h.execute(1, EffectRequest::FsRealpath { path }).await {
            EffectResponse::Realpath { path } => path,
            other => panic!("{other:?}"),
        }
    };
    // Existing file through a link, and a not-yet-existing file under a linked directory.
    std::fs::write(real.join("f.txt"), "x").unwrap();
    assert_eq!(
        resolved(p(&base.join("link/f.txt"))).await,
        Some(p(&real.join("f.txt")))
    );
    assert_eq!(
        resolved(p(&base.join("link/new/x.txt"))).await,
        Some(p(&real.join("new/x.txt")))
    );
    // `..` after the last existing component cannot be resolved.
    assert_eq!(
        resolved(format!("{}/nope/../x", base.display())).await,
        None
    );
}
