//! Secrets: the store, the injection plan, the scrubber (spec sections 5 and 6).

mod common;

use std::os::unix::fs::PermissionsExt;

use agd_permissions::secrets::{MIN_SECRET_LEN, Scrubber, SecretStore, SecretValue, valid_name};
use agd_permissions::{Decision, Mode};
use common::*;

const TOKEN: &str = "ghp_Ab3dEf9hIjKlMnOpQrStUvWxYz0123456789";

#[test]
fn the_store_adds_lists_removes_and_writes_0600_atomically() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("golem/secrets.toml");
    let mut s = SecretStore::load(&path).unwrap();
    assert!(s.list().is_empty());
    s.add("GITHUB_TOKEN", TOKEN, "GitHub token for gh", None)
        .unwrap();
    s.add(
        "SYNTHETIC_API_KEY",
        "syn-1234567890",
        "Synthetic API key",
        Some("synthetic"),
    )
    .unwrap();
    assert_eq!(
        std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let names: Vec<_> = std::fs::read_dir(path.parent().unwrap())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(names, vec!["secrets.toml"], "no temp file left");
    // The file format of the spec.
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains("[secrets.GITHUB_TOKEN]") && text.contains("provider = \"synthetic\""));
    // list: names and descriptions only.
    let list = s.list();
    assert_eq!(list.len(), 2);
    assert_eq!(list[0].name, "GITHUB_TOKEN");
    assert_eq!(list[0].description, "GitHub token for gh");
    assert_eq!(list[1].provider.as_deref(), Some("synthetic"));
    let debug = format!("{list:?}{s:?}");
    assert!(!debug.contains(TOKEN) && !debug.contains("syn-1234567890"));
    // reload
    let s2 = SecretStore::load(&path).unwrap();
    assert_eq!(s2.value("GITHUB_TOKEN").unwrap().expose(), TOKEN);
    // replace and remove
    s.add("GITHUB_TOKEN", "replaced-value", "new", None)
        .unwrap();
    assert_eq!(
        SecretStore::load(&path)
            .unwrap()
            .value("GITHUB_TOKEN")
            .unwrap()
            .expose(),
        "replaced-value"
    );
    assert!(s.remove("GITHUB_TOKEN").unwrap());
    assert!(!s.remove("GITHUB_TOKEN").unwrap());
    assert!(!SecretStore::load(&path).unwrap().has("GITHUB_TOKEN"));
}

#[test]
fn names_and_values_are_validated() {
    let mut s = SecretStore::in_memory();
    for bad in ["", "1X", "A-B", "A B", "A.B", "é", "A=B"] {
        assert!(s.add(bad, "value-1234", "", None).is_err(), "{bad:?}");
        assert!(!valid_name(bad));
    }
    assert!(
        s.add("OK_1", "abc", "", None).is_err(),
        "shorter than {MIN_SECRET_LEN}"
    );
    assert!(s.add("OK_1", "ab\0cd", "", None).is_err());
    assert!(s.add("OK_1", "abcd", "", None).is_ok());
}

#[test]
fn a_logins_table_is_preserved_untouched() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("secrets.toml");
    std::fs::write(
        &path,
        "[logins.example]\nusername = \"me\"\npassword = \"hunter2222\"\nnotes = [1, 2]\n\n[secrets.A_KEY]\nvalue = \"value-1234\"\n",
    )
    .unwrap();
    let mut s = SecretStore::load(&path).unwrap();
    s.add("B_KEY", "other-value-1", "b", None).unwrap();
    s.remove("A_KEY").unwrap();
    let raw: toml::Table = toml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    let logins = raw["logins"].as_table().unwrap();
    assert_eq!(logins["example"]["username"].as_str(), Some("me"));
    assert_eq!(logins["example"]["password"].as_str(), Some("hunter2222"));
    assert_eq!(logins["example"]["notes"].as_array().unwrap().len(), 2);
    assert!(s.logins().is_some());
    // An unknown top-level table or secret field is an error.
    std::fs::write(&path, "[extra]\nx = 1\n").unwrap();
    assert!(SecretStore::load(&path).is_err());
    std::fs::write(&path, "[secrets.X_Y]\nvalue = \"abcdef\"\nsurprise = 1\n").unwrap();
    assert!(SecretStore::load(&path).is_err());
}

#[test]
fn the_value_type_redacts_and_the_errors_do_not_quote_it() {
    let v = SecretValue::new(TOKEN);
    assert_eq!(format!("{v:?}"), "SecretValue(***)");
    assert_eq!(format!("{v}"), "***");
    assert_eq!(v.expose(), TOKEN);
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("secrets.toml");
    std::fs::write(
        &path,
        format!("[secrets.A_B]\nvalue = {TOKEN:?}\nbad line = = {TOKEN}\n"),
    )
    .unwrap();
    let err = SecretStore::load(&path).unwrap_err().to_string();
    assert!(!err.contains(TOKEN), "{err}");
}

#[test]
fn provider_marked_secret_lookup() {
    let mut s = SecretStore::in_memory();
    s.add("OTHER", "other-value-1", "", None).unwrap();
    s.add("SYN_KEY", "syn-key-value-1", "", Some("synthetic"))
        .unwrap();
    assert_eq!(
        s.provider_key("synthetic").unwrap().expose(),
        "syn-key-value-1"
    );
    assert!(s.provider_key("openai").is_none());
}

#[test]
fn injection_plan_for_an_allowed_exec() {
    let fx = fixture();
    let mut e = fx.engine(mode_cfg(Mode::Dangerzone));
    e.add_secret("GH_TOKEN", TOKEN, "gh", None).unwrap();
    e.add_secret("UNUSED", "unused-value-1", "", None).unwrap();
    let op = agd_permissions::Operation::from_request(&bash(&fx, "gh api user"))
        .with_secrets(vec!["GH_TOKEN".into(), "GH_TOKEN".into()]);
    let Decision::Allow(a) = e.decide_op(&op) else {
        panic!()
    };
    let plan = a.plan.unwrap();
    assert_eq!(
        plan.secrets,
        vec!["GH_TOKEN".to_string()],
        "deduplicated, only what was asked"
    );
    let inj = e.secrets().injection(&plan.secrets);
    assert_eq!(inj.len(), 1);
    assert_eq!((inj[0].0.as_str(), inj[0].1.expose()), ("GH_TOKEN", TOKEN));
    // No secrets asked, nothing injected.
    let d = e.decide(&bash(&fx, "ls"));
    assert!(e.secrets().injection(&d.plan().unwrap().secrets).is_empty());
}

// ---- scrubber ----------------------------------------------------------------------

fn b64(bytes: &[u8], url: bool, pad: bool) -> String {
    let alpha: &[u8] = if url {
        b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_"
    } else {
        b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/"
    };
    let mut out = String::new();
    for c in bytes.chunks(3) {
        let n = (u32::from(c[0]) << 16)
            | (u32::from(*c.get(1).unwrap_or(&0)) << 8)
            | u32::from(*c.get(2).unwrap_or(&0));
        out.push(alpha[(n >> 18) as usize & 63] as char);
        out.push(alpha[(n >> 12) as usize & 63] as char);
        if c.len() > 1 {
            out.push(alpha[(n >> 6) as usize & 63] as char)
        } else if pad {
            out.push('=')
        }
        if c.len() > 2 {
            out.push(alpha[n as usize & 63] as char)
        } else if pad {
            out.push('=')
        }
    }
    out
}

fn pct(bytes: &[u8]) -> String {
    bytes
        .iter()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b"-._~".contains(b) {
                (*b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

#[test]
fn the_scrubber_replaces_the_value_and_every_listed_encoding() {
    // A value that exercises every alphabet difference and needs padding / percent-encoding.
    let value = "p@ss/w0rd+with~specials?>>>~~~ok";
    let scrub = Scrubber::new([value]);
    let bytes = value.as_bytes();
    let hex_l: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    let hex_u: String = bytes.iter().map(|b| format!("{b:02X}")).collect();
    let forms = vec![
        ("plain", value.to_string()),
        ("b64 std padded", b64(bytes, false, true)),
        ("b64 std unpadded", b64(bytes, false, false)),
        ("b64 url padded", b64(bytes, true, true)),
        ("b64 url unpadded", b64(bytes, true, false)),
        ("hex lower", hex_l),
        ("hex upper", hex_u),
        ("url-encoded", pct(bytes)),
        ("url-encoded lower", pct(bytes).to_lowercase()),
    ];
    // The test value must really differ between alphabets, or the test proves nothing.
    assert_ne!(b64(bytes, false, false), b64(bytes, true, false));
    for (name, form) in forms {
        let out = scrub.scrub(&format!("before {form} after"));
        assert_eq!(out, "before [REDACTED] after", "{name}: {form}");
    }
}

#[test]
fn the_scrubber_finds_a_value_embedded_in_larger_base64_at_every_alignment() {
    let value = "a-longer-secret-value-0123456789";
    let scrub = Scrubber::new([value]);
    for prefix in ["", "u:", "us:", "user:"] {
        for (url, pad) in [(false, true), (false, false), (true, false)] {
            let enc = b64(format!("{prefix}{value}").as_bytes(), url, pad);
            let out = scrub.scrub(&format!("Authorization: Basic {enc}\n"));
            assert!(
                !out.contains(&enc[enc.len().saturating_sub(12)..enc.len().saturating_sub(4)]),
                "prefix {prefix:?} url={url} pad={pad}: {out}"
            );
            assert!(out.contains("[REDACTED]"), "prefix {prefix:?}: {out}");
        }
    }
}

#[test]
fn the_scrubber_leaves_other_text_alone_and_handles_overlaps_and_many_values() {
    let scrub = Scrubber::new(["alpha-secret-1", "beta-secret-22", "short"]);
    let out = scrub.scrub("a alpha-secret-1 b beta-secret-22 c shorts d alpha-secret");
    assert_eq!(
        out,
        "a [REDACTED] b [REDACTED] c [REDACTED]s d alpha-secret"
    );
    assert_eq!(scrub.scrub("nothing to see"), "nothing to see");
    assert_eq!(
        Scrubber::default().scrub("alpha-secret-1"),
        "alpha-secret-1"
    );
    // Two occurrences back to back.
    assert_eq!(
        Scrubber::new(["xyzxyz12"]).scrub("xyzxyz12xyzxyz12"),
        "[REDACTED][REDACTED]"
    );
    // Non-UTF-8 output survives around the match.
    let out = Scrubber::new(["tok-123456"]).scrub_bytes(b"\xff\xfe tok-123456 \x80");
    assert_eq!(out, b"\xff\xfe [REDACTED] \x80");
}

#[test]
fn streamed_scrubbing_finds_values_split_across_chunk_boundaries() {
    let value = "split-secret-value-9876";
    let scrub = Scrubber::new([value]);
    let text = format!(
        "head {value} middle {} tail {value}",
        b64(value.as_bytes(), false, true)
    );
    let whole = scrub.scrub(&text);
    assert!(!whole.contains(value));
    for chunk_size in [1usize, 2, 3, 5, 7, 11, 13, 64] {
        let mut stream = scrub.stream();
        let mut out = Vec::new();
        for chunk in text.as_bytes().chunks(chunk_size) {
            out.extend(stream.push(chunk));
        }
        out.extend(stream.finish());
        assert_eq!(
            String::from_utf8(out).unwrap(),
            whole,
            "chunk size {chunk_size}"
        );
    }
}

#[test]
fn a_command_receives_the_variable_only_when_allowed_and_output_is_scrubbed() {
    // The pure part of "only when allowed": no allow, no injection plan.
    let fx = fixture();
    let mut e = fx.engine(mode_cfg(Mode::Auto));
    e.add_secret("GH_TOKEN", TOKEN, "gh", None).unwrap();
    let op = agd_permissions::Operation::from_request(&bash(&fx, "echo $GH_TOKEN"))
        .with_secrets(vec!["GH_TOKEN".into()]);
    assert!(e.decide_op(&op).is_ask());
    assert_eq!(e.scrub(&format!("x {TOKEN} y")), "x [REDACTED] y");
    e.remove_secret("GH_TOKEN").unwrap();
    assert_eq!(e.scrub(&format!("x {TOKEN} y")), format!("x {TOKEN} y"));
}
