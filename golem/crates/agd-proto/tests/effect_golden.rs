//! Golden JSON fixtures pinning the effector wire format. Run with `UPDATE_GOLDEN=1` to regenerate.

use std::fmt::Debug;
use std::path::PathBuf;

use agd_proto::effect::*;
use serde::Serialize;
use serde::de::DeserializeOwned;

fn check<T: Serialize + DeserializeOwned + PartialEq + Debug>(name: &str, value: &T) {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(format!("tests/golden/{name}.json"));
    let mut json = serde_json::to_string_pretty(value).expect("serialize");
    json.push('\n');
    if std::env::var_os("UPDATE_GOLDEN").is_some() {
        std::fs::write(&path, &json).expect("write golden");
    }
    let expected = std::fs::read_to_string(&path).unwrap_or_else(|e| {
        panic!(
            "missing golden {}: {e} (run with UPDATE_GOLDEN=1)",
            path.display()
        )
    });
    assert_eq!(json, expected, "golden mismatch for {name}");
    let back: T = serde_json::from_str(&expected).expect("deserialize golden");
    assert_eq!(&back, value, "golden roundtrip mismatch for {name}");
}

fn caps() -> SandboxCapabilities {
    SandboxCapabilities {
        bwrap_path: Some(PathBuf::from("/usr/bin/bwrap")),
        bwrap_available: true,
        bwrap_error: None,
        landlock_lsm_enabled: true,
        landlock_abi: Some(4),
    }
}

#[test]
fn host_info() {
    check(
        "effect.host_info",
        &HostInfo {
            host_id: "0123456789abcdef0123456789abcdef".into(),
            os: "linux".into(),
            arch: "x86_64".into(),
            home: "/home/u".into(),
            workspace_root: "/home/u/proj".into(),
            temp_dir: "/tmp".into(),
            sandbox: caps(),
            has_git: true,
            has_rg: false,
        },
    );
    check("effect.sandbox_capabilities", &caps());
}

#[test]
fn requests() {
    check(
        "effect_request.fs_stat",
        &EffectRequest::FsStat {
            path: "/w/a.rs".into(),
        },
    );
    check(
        "effect_request.fs_read",
        &EffectRequest::FsRead {
            path: "/w/a.rs".into(),
            max_bytes: 65536,
            if_hash_differs: Some("ab12".into()),
        },
    );
    check(
        "effect_request.fs_write",
        &EffectRequest::FsWrite {
            path: "/w/a.rs".into(),
            content: FileContent::Utf8("fn main() {}\n".into()),
            create_dirs: true,
            expect: WriteExpectation::Hash("ab12".into()),
            approval: Some("appr-1".into()),
        },
    );
    check(
        "effect_request.fs_write_base64_absent",
        &EffectRequest::FsWrite {
            path: "/w/b.bin".into(),
            content: FileContent::Base64("//4AgA==".into()),
            create_dirs: false,
            expect: WriteExpectation::Absent,
            approval: None,
        },
    );
    check(
        "effect_request.search",
        &EffectRequest::Search {
            dir: "/w".into(),
            pattern: "needle".into(),
            max_matches: 50,
        },
    );
    check(
        "effect_request.exec",
        &EffectRequest::Exec {
            argv: vec!["cargo".into(), "test".into()],
            cwd: "/w".into(),
            stdin: Some(FileContent::Utf8("in".into())),
            env: vec![("RUST_LOG".into(), "debug".into())],
            timeout_ms: 60_000,
            max_output_bytes: 1_048_576,
            sandbox: SandboxProfile::WorktreeRwNetDisabled,
            sandbox_opts: SandboxOpts {
                worktree_dir: Some("/w".into()),
                home_dir: Some("/home/u".into()),
                exempt_credential_paths: vec!["/home/u/.kube".into()],
            },
            approval: None,
            secrets: Vec::new(),
        },
    );
    // Additive field: absent when empty (the golden above is unchanged), present when used.
    check(
        "effect_request.exec_secrets",
        &EffectRequest::Exec {
            argv: vec!["/bin/sh".into(), "-c".into(), "gh pr list".into()],
            cwd: "/w".into(),
            stdin: None,
            env: Vec::new(),
            timeout_ms: 30_000,
            max_output_bytes: 1_048_576,
            sandbox: SandboxProfile::ReadOnly,
            sandbox_opts: SandboxOpts::default(),
            approval: None,
            secrets: vec!["GITHUB_TOKEN".into()],
        },
    );
    check(
        "effect_request.cancel",
        &EffectRequest::Cancel { op_id: 42 },
    );
}

#[test]
fn responses() {
    check(
        "effect_response.stat",
        &EffectResponse::Stat {
            exists: true,
            kind: FileKind::File,
            size: 12,
            mtime_ns: 1_700_000_000_123_456_789,
            is_symlink: false,
        },
    );
    check(
        "effect_response.read",
        &EffectResponse::Read {
            content: FileContent::Utf8("hello".into()),
            hash: "ab12".into(),
            size: 5,
            mtime_ns: 1_700_000_000_123_456_789,
            truncated: false,
        },
    );
    check(
        "effect_response.not_modified",
        &EffectResponse::NotModified {
            hash: "ab12".into(),
            mtime_ns: 1_700_000_000_123_456_789,
        },
    );
    check(
        "effect_response.written",
        &EffectResponse::Written {
            hash: "cd34".into(),
            size: 7,
            mtime_ns: 1_700_000_000_123_456_789,
        },
    );
    check(
        "effect_response.search",
        &EffectResponse::Search {
            matches: vec![SearchHit {
                path: "src.rs".into(),
                line_number: 2,
                line: "fn needle() {}".into(),
            }],
            truncated: false,
            used_ripgrep: true,
        },
    );
    check(
        "effect_response.exec",
        &EffectResponse::Exec {
            exit_code: Some(0),
            stdout: FileContent::Utf8("ok\n".into()),
            stderr: FileContent::Base64("//4=".into()),
            truncated: false,
            timed_out: false,
            cancelled: false,
            pgid: Some(4242),
        },
    );
    check("effect_response.cancelled", &EffectResponse::Cancelled);
    check(
        "effect_response.error",
        &EffectResponse::Error {
            code: EffectErrorCode::ExpectationFailed,
            message: "hash mismatch".into(),
        },
    );
}

#[test]
fn sandbox_profile_serde_is_the_snake_case_string() {
    for (p, s) in [
        (SandboxProfile::ReadOnly, "read_only"),
        (
            SandboxProfile::WorktreeRwNetDisabled,
            "worktree_rw_net_disabled",
        ),
        (SandboxProfile::NetDisabled, "net_disabled"),
        (SandboxProfile::HostFull, "host_full"),
    ] {
        assert_eq!(serde_json::to_string(&p).unwrap(), format!("\"{s}\""));
        assert_eq!(
            serde_json::from_str::<SandboxProfile>(&format!("\"{s}\"")).unwrap(),
            p
        );
    }
    assert_eq!(
        serde_json::from_str::<SandboxProfile>("\"host-full\"").unwrap(),
        SandboxProfile::HostFull
    );
    assert!(serde_json::from_str::<SandboxProfile>("\"bogus\"").is_err());
}

#[test]
fn file_content_helpers_round_trip() {
    assert_eq!(
        FileContent::from_bytes(b"hi".to_vec()),
        FileContent::Utf8("hi".into())
    );
    for len in 0..8_u8 {
        let bytes: Vec<u8> = (0..len).map(|i| 0xf0 | i).collect();
        let c = FileContent::from_bytes(bytes.clone());
        assert_eq!(c.to_bytes().unwrap(), bytes);
    }
    assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");
    assert_eq!(base64_encode(b"fooba"), "Zm9vYmE=");
    assert_eq!(base64_decode("Zm9vYg==").unwrap(), b"foob");
    assert!(base64_decode("Zm9v=").is_err());
    assert!(base64_decode("Zm9!").is_err());
}

#[test]
fn realpath_shapes() {
    check(
        "effect_request.fs_realpath",
        &EffectRequest::FsRealpath {
            path: "/home/u/proj/link/new.txt".into(),
        },
    );
    check(
        "effect_response.realpath",
        &EffectResponse::Realpath {
            path: Some("/srv/other/new.txt".into()),
        },
    );
    check(
        "effect_response.realpath_none",
        &EffectResponse::Realpath { path: None },
    );
    check(
        "effect_response.denied_by_guard",
        &EffectResponse::Error {
            code: EffectErrorCode::DeniedByGuard,
            message: "access to .env files is denied".into(),
        },
    );
}
