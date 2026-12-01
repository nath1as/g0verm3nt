//! Opened folders (spec section 2.1): the agent follows the user to another folder. Decisions
//! for files and commands in an opened folder, `folder_open` and the rule for what the user
//! named, the refusal list, persistence ("once" and "always") and the real sandbox.

mod common;

use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};

use agd_effector::{Host, probe_sandbox_capabilities};
use agd_permissions::{
    Action, Answer, Config, Decision, Engine, FolderConfig, FolderSource, Mode, Rule, RuleDecision,
};
use agd_proto::effect::{EffectRequest, EffectResponse, FileContent};
use common::*;

fn open_req(path: &Path, user_named: bool) -> EffectRequest {
    EffectRequest::FolderOpen {
        path: path.to_string_lossy().into_owned(),
        user_named,
        implicit: false,
    }
}

fn sibling(fx: &Fx, name: &str) -> PathBuf {
    let d = fx.base.join(name);
    std::fs::create_dir_all(d.join("src")).unwrap();
    std::fs::write(d.join("README.md"), "hello from B").unwrap();
    d
}

fn bash_in(fx: &Fx, dir: &Path, command: &str) -> EffectRequest {
    let EffectRequest::Exec {
        argv,
        stdin,
        env,
        timeout_ms,
        max_output_bytes,
        sandbox,
        sandbox_opts,
        approval,
        secrets,
        ..
    } = bash(fx, command)
    else {
        unreachable!()
    };
    EffectRequest::Exec {
        argv,
        cwd: dir.to_string_lossy().into_owned(),
        stdin,
        env,
        timeout_ms,
        max_output_bytes,
        sandbox,
        sandbox_opts,
        approval,
        secrets,
    }
}

fn is_deny(d: &Decision) -> bool {
    matches!(d, Decision::Deny(_))
}

#[test]
fn files_in_an_opened_folder_are_inside_like_the_workspace() {
    let fx = fixture();
    let b = sibling(&fx, "b");
    let mut e = fx.engine(mode_cfg(Mode::Auto));
    let file = b.join("README.md").to_string_lossy().into_owned();
    // Before: reading outside asks, writing outside asks.
    assert!(e.decide(&read(&file)).is_ask());
    assert!(e.decide(&write(&file, None)).is_ask());
    e.open_folder(&b, false).unwrap();
    assert!(e.decide(&read(&file)).is_allow());
    assert!(e.decide(&stat(&file)).is_allow());
    assert!(e.decide(&search(&b.to_string_lossy())).is_allow());
    assert!(e.decide(&write(&file, None)).is_allow());
    // .git inside it is protected like the workspace's.
    let git = b.join(".git/config").to_string_lossy().into_owned();
    assert!(e.decide(&write(&git, None)).is_ask());
    // A sibling that is not opened still asks.
    let other = fx.outside.join("x").to_string_lossy().into_owned();
    assert!(e.decide(&read(&other)).is_ask());
    assert!(e.decide(&write(&other, None)).is_ask());
    // The workspace is unchanged.
    assert!(e.decide(&write(&fx.ws_str("a.txt"), None)).is_allow());
}

#[test]
fn the_mode_comes_from_the_folder_a_file_is_in() {
    let fx = fixture();
    let b = sibling(&fx, "b");
    let mut cfg = mode_cfg(Mode::Auto);
    cfg.folders.insert(
        b.to_string_lossy().into_owned(),
        FolderConfig {
            mode: Mode::Readonly,
        },
    );
    let mut e = fx.engine(cfg);
    // A persisted entry counts as opened.
    let opened = e.opened_folders();
    assert_eq!(opened.len(), 1);
    assert_eq!(opened[0].source, FolderSource::Persisted);
    assert_eq!(opened[0].mode, Mode::Readonly);
    let file = b.join("README.md").to_string_lossy().into_owned();
    assert!(e.decide(&read(&file)).is_allow());
    assert!(is_deny(&e.decide(&write(&file, None))));
    // The workspace keeps its own mode.
    assert!(e.decide(&write(&fx.ws_str("a.txt"), None)).is_allow());
    // A command there runs with the folder read-only.
    let Decision::Allow(a) = e.decide(&bash_in(&fx, &b, "ls")) else {
        panic!()
    };
    assert!(a.plan.unwrap().workspace_read_only);
    // Dangerzone on a sibling folder: files are open there, nowhere else.
    let d = sibling(&fx, "d");
    let mut cfg = mode_cfg(Mode::Auto);
    cfg.folders.insert(
        d.to_string_lossy().into_owned(),
        FolderConfig {
            mode: Mode::Dangerzone,
        },
    );
    let mut e = fx.engine(cfg);
    assert!(
        e.decide(&write(&d.join("new").to_string_lossy(), None))
            .is_allow()
    );
    assert!(
        e.decide(&write(&fx.outside.join("n").to_string_lossy(), None))
            .is_ask()
    );
    let Decision::Allow(a) = e.decide(&bash_in(&fx, &d, "make")) else {
        panic!()
    };
    assert_eq!(
        a.plan.unwrap().confinement,
        agd_permissions::Confinement::Unconfined
    );
}

#[test]
fn a_command_is_confined_to_the_opened_folder_that_holds_its_cwd() {
    let fx = fixture();
    let b = sibling(&fx, "b");
    let c = sibling(&fx, "c");
    let mut e = fx.engine(mode_cfg(Mode::Auto));
    e.open_folder(&b, false).unwrap();
    e.open_folder(&c, false).unwrap();
    // In the workspace: B and C are visible read-only.
    let Decision::Allow(a) = e.decide(&bash(&fx, "ls")) else {
        panic!()
    };
    let plan = a.plan.unwrap();
    assert_eq!(plan.workspace, fx.ws);
    assert_eq!(plan.other_folders, vec![b.clone(), c.clone()]);
    assert_eq!(
        plan.local_confinement().unwrap().read_only,
        [plan.read_only_extras.clone(), vec![b.clone(), c.clone()]].concat()
    );
    // In B: B is the writable folder, the workspace and C are read-only, and the working
    // directory is not "outside the workspace" any more.
    let Decision::Allow(a) = e.decide(&bash_in(&fx, &b.join("src"), "ls")) else {
        panic!("a cwd inside an opened folder must not ask")
    };
    let plan = a.plan.unwrap();
    assert_eq!(plan.workspace, b);
    assert_eq!(plan.other_folders, vec![fx.ws.clone(), c.clone()]);
    assert_eq!(plan.prepare_request(&bash_in(&fx, &b, "ls")).clone(), {
        let mut r = bash_in(&fx, &b, "ls");
        if let EffectRequest::Exec { sandbox_opts, .. } = &mut r {
            sandbox_opts.worktree_dir = Some(b.to_string_lossy().into_owned());
        }
        r
    });
    // A cwd outside every opened folder is still asked about.
    assert!(e.decide(&bash_in(&fx, &fx.outside, "ls")).is_ask());
    // Closing B puts it back.
    assert!(e.close_folder(&b).unwrap());
    assert!(e.decide(&bash_in(&fx, &b, "ls")).is_ask());
}

#[test]
fn folder_open_without_a_typed_path_asks_and_the_answers_work() {
    let fx = fixture();
    let b = sibling(&fx, "b");
    let mut e = fx.engine(mode_cfg(Mode::Auto));
    let Decision::Ask(q) = e.decide(&open_req(&b, false)) else {
        panic!("an unnamed folder must ask")
    };
    assert!(q.subject.starts_with("work within "), "{}", q.subject);
    assert!(q.subject.ends_with('?'), "{}", q.subject);
    assert_eq!(
        q.offered.answers(),
        [
            Answer::YesOnce,
            Answer::AlwaysHere,
            Answer::No,
            Answer::Never
        ]
    );
    assert!(
        q.offered
            .always_text
            .as_deref()
            .unwrap()
            .contains("mode auto")
    );
    // Yes once: opens, for now only.
    let (_, d) = e.apply_answer(q.id, Answer::YesOnce).unwrap();
    let Decision::Allow(a) = d else {
        panic!("{d:?}")
    };
    let resp = futures_block(e.prepare(&open_req(&b, false), &a));
    match resp {
        EffectResponse::Folder {
            entries, opened, ..
        } => {
            assert!(entries.contains(&"README.md".to_string()), "{entries:?}");
            assert!(entries.contains(&"src/".to_string()), "{entries:?}");
            assert_eq!(opened.len(), 1);
            assert_eq!(opened[0].mode, "auto");
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(e.opened_folders()[0].source, FolderSource::ForNow);
    // No: nothing opens. Never: a deny rule keeps the folder closed.
    let c = sibling(&fx, "c");
    let Decision::Ask(q) = e.decide(&open_req(&c, false)) else {
        panic!()
    };
    let (_, d) = e.apply_answer(q.id, Answer::No).unwrap();
    assert!(is_deny(&d));
    assert_eq!(e.opened_folders().len(), 1);
    let Decision::Ask(q) = e.decide(&open_req(&c, false)) else {
        panic!()
    };
    let (change, d) = e.apply_answer(q.id, Answer::Never).unwrap();
    assert!(change.is_some() && is_deny(&d));
    assert!(
        is_deny(&e.decide(&open_req(&c, false))),
        "never stays never"
    );
    assert!(is_deny(
        &e.decide(&read(&c.join("README.md").to_string_lossy()))
    ));
}

fn futures_block(p: agd_permissions::Prepared) -> EffectResponse {
    let host = Host::with_capabilities(std::env::temp_dir(), probe_sandbox_capabilities());
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(p.run(&host, 1))
}

#[test]
fn the_user_naming_a_path_opens_it_without_a_question() {
    let fx = fixture();
    let b = sibling(&fx, "b");
    let mut e = fx.engine(mode_cfg(Mode::Auto));
    // Nothing typed yet: even a claim asks.
    assert!(e.decide(&open_req(&b, true)).is_ask());
    e.note_user_text(&format!(
        "please look at {} and tell me what it does",
        b.display()
    ));
    assert!(e.decide(&open_req(&b, true)).is_allow());
    // A subfolder of what was typed opens too.
    assert!(e.decide(&open_req(&b.join("src"), true)).is_allow());
    // The claim is needed: the record alone is not a request the mind made as the user's.
    let c = sibling(&fx, "c");
    assert!(e.decide(&open_req(&c, true)).is_ask());
    e.note_user_text(&format!("\"{}\".", c.display()));
    assert!(e.decide(&open_req(&c, true)).is_allow());
}

#[test]
fn text_that_did_not_come_from_the_user_names_nothing() {
    let fx = fixture();
    let b = sibling(&fx, "b");
    let mut e = fx.engine(mode_cfg(Mode::Auto));
    // The engine only records what it is handed through note_user_text; tool output, a file's
    // content or a web page never reach it (the callers feed it the typed text only), so a path
    // that appears elsewhere asks, even with the claim set.
    std::fs::write(fx.ws.join("notes.md"), format!("see {}", b.display())).unwrap();
    assert!(e.decide(&open_req(&b, true)).is_ask());
    // A path shaped like a URL or inside other words is not a path.
    e.note_user_text(&format!(
        "https://example.com{} and x{}y",
        b.display(),
        b.display()
    ));
    assert!(e.decide(&open_req(&b, true)).is_ask());
}

#[test]
fn naming_a_child_does_not_open_its_parent() {
    let fx = fixture();
    let proj = sibling(&fx, "proj");
    let child = proj.join("src");
    let mut e = fx.engine(mode_cfg(Mode::Auto));
    e.note_user_text(&format!("check {}", child.display()));
    assert!(e.decide(&open_req(&child, true)).is_allow());
    // The folder above what the user named asks.
    assert!(e.decide(&open_req(&proj, true)).is_ask());
    // The record is bounded.
    for i in 0..200 {
        e.note_user_text(&format!("/data/dir{i}"));
    }
    assert!(e.user_named().len() <= 64);
}

#[test]
fn places_that_may_never_be_opened_are_refused_even_when_typed() {
    let fx = fixture();
    std::fs::create_dir_all(fx.home.join(".ssh")).unwrap();
    std::fs::create_dir_all(fx.home.join(".config/golem")).unwrap();
    std::fs::create_dir_all(fx.home.join(".local/state/golem")).unwrap();
    let mut e = fx.engine(mode_cfg(Mode::Auto));
    let refused: Vec<PathBuf> = vec![
        PathBuf::from("/"),
        fx.home.clone(),
        fx.home.join(".ssh"),
        fx.home.join(".config"),
        fx.home.join(".config/golem"),
        fx.home.join(".local/state/golem"),
        PathBuf::from("/etc"),
        PathBuf::from("/usr/bin"),
        PathBuf::from("/home"),
    ];
    for p in &refused {
        if !p.exists() {
            continue;
        }
        let text = format!("go to {}", p.display());
        e.note_user_text(&text);
        let d = e.decide(&open_req(p, true));
        assert!(is_deny(&d), "{} must be refused, got {d:?}", p.display());
        assert!(e.open_folder(p, false).is_err(), "{}", p.display());
    }
    // A symlink to a refused place is refused (its resolved form is judged).
    let link = fx.base.join("innocent");
    symlink(fx.home.join(".ssh"), &link).unwrap();
    e.note_user_text(&format!("{}", link.display()));
    assert!(is_deny(&e.decide(&open_req(&link, true))));
    assert!(e.open_folder(&link, false).is_err());
    // A folder that contains the workspace cannot be opened; neither can a file.
    assert!(is_deny(&e.decide(&open_req(&fx.base, true))));
    assert!(is_deny(&e.decide(&open_req(&fx.ws.join("nofile"), false))));
    // Nothing above was opened.
    assert!(e.opened_folders().is_empty());
}

#[test]
fn in_readonly_system_mode_an_opened_folder_is_readonly() {
    let fx = fixture();
    let b = sibling(&fx, "b");
    let mut e = fx.engine(mode_cfg(Mode::Readonly));
    e.note_user_text(&format!("{}", b.display()));
    assert!(e.decide(&open_req(&b, true)).is_allow());
    let f = e.opened_folders();
    assert_eq!(f[0].mode, Mode::Readonly);
    let file = b.join("README.md").to_string_lossy().into_owned();
    assert!(e.decide(&read(&file)).is_allow());
    assert!(is_deny(&e.decide(&write(&file, None))));
    let Decision::Allow(a) = e.decide(&bash_in(&fx, &b, "ls")) else {
        panic!()
    };
    assert!(a.plan.unwrap().workspace_read_only);
}

#[test]
fn a_deny_rule_keeps_a_folder_closed() {
    let fx = fixture();
    let b = sibling(&fx, "b");
    let cfg = Config {
        rules: vec![Rule::new(
            Action::Read,
            format!("{}/**", b.display()),
            RuleDecision::Deny,
        )],
        ..Config::default()
    };
    let mut e = fx.engine(cfg);
    e.note_user_text(&format!("{}", b.display()));
    assert!(is_deny(&e.decide(&open_req(&b, true))));
}

#[test]
fn once_does_not_survive_a_restart_and_always_does() {
    let fx = fixture();
    let b = sibling(&fx, "b");
    let c = sibling(&fx, "c");
    let open_engine = || Engine::open(fx.dirs.clone(), fx.host.clone()).unwrap();
    {
        let mut e = open_engine();
        // Once (for now).
        let Decision::Ask(q) = e.decide(&open_req(&b, false)) else {
            panic!()
        };
        e.apply_answer(q.id, Answer::YesOnce).unwrap();
        // Always.
        let Decision::Ask(q) = e.decide(&open_req(&c, false)) else {
            panic!()
        };
        let (change, d) = e.apply_answer(q.id, Answer::AlwaysHere).unwrap();
        assert!(change.unwrap().summary.contains("set to auto"));
        assert!(d.is_allow());
        assert_eq!(e.opened_folders().len(), 2);
    }
    let toml = std::fs::read_to_string(fx.dirs.permissions_path()).unwrap();
    assert!(toml.contains(&c.to_string_lossy().into_owned()) && toml.contains("auto"));
    assert!(!toml.contains(&b.to_string_lossy().into_owned()), "{toml}");
    let mut e = open_engine();
    let opened = e.opened_folders();
    assert_eq!(opened.len(), 1, "{opened:?}");
    assert_eq!(opened[0].path, c);
    assert_eq!(opened[0].source, FolderSource::Persisted);
    assert!(e.decide(&open_req(&b, false)).is_ask());
    // Closing the persisted folder removes its entry; setting the mode of an opened folder
    // writes it.
    assert!(e.set_folder_mode(&c, Mode::Readonly).is_ok());
    assert_eq!(e.opened_folders()[0].mode, Mode::Readonly);
    assert!(e.close_folder(&c).unwrap());
    assert!(e.opened_folders().is_empty());
    assert!(
        !std::fs::read_to_string(fx.dirs.permissions_path())
            .unwrap()
            .contains(&c.to_string_lossy().into_owned())
    );
    assert!(!e.close_folder(&c).unwrap());
}

#[test]
fn a_persisted_folder_above_the_workspace_or_inside_it_is_not_an_opened_folder() {
    let fx = fixture();
    let mut cfg = mode_cfg(Mode::Auto);
    for p in [fx.base.clone(), fx.ws.join("src")] {
        cfg.folders.insert(
            p.to_string_lossy().into_owned(),
            FolderConfig {
                mode: Mode::Readonly,
            },
        );
    }
    let e = fx.engine(cfg);
    assert!(e.opened_folders().is_empty());
}

// ---- the real sandbox -----------------------------------------------------------------------

fn host_for(fx: &Fx) -> Option<Host> {
    let caps = probe_sandbox_capabilities();
    if !caps.bwrap_available {
        eprintln!("skipping: no working bwrap");
        return None;
    }
    Some(Host::with_capabilities(&fx.ws, caps))
}

async fn run(e: &mut Engine, host: &Host, req: &EffectRequest) -> EffectResponse {
    match e.decide(req) {
        Decision::Allow(a) => e.prepare(req, &a).run(host, 1).await,
        other => panic!("expected Allow, got {other:?}"),
    }
}

fn out(resp: &EffectResponse) -> (Option<i32>, String, String) {
    match resp {
        EffectResponse::Exec {
            exit_code,
            stdout,
            stderr,
            ..
        } => {
            let t = |c: &FileContent| String::from_utf8_lossy(&c.to_bytes().unwrap()).into_owned();
            (*exit_code, t(stdout), t(stderr))
        }
        other => panic!("{other:?}"),
    }
}

/// The failure that started this: the daemon ran in workspace A, the user asked about the
/// sibling B, and a confined `ls <parent>` listed only A.
#[tokio::test]
async fn the_sibling_folder_the_user_names_becomes_visible_and_writable_for_real() {
    let fx = fixture();
    let Some(host) = host_for(&fx) else { return };
    let b = sibling(&fx, "projb");
    let git_ok = std::process::Command::new("git")
        .args(["init", "-q"])
        .current_dir(&b)
        .output()
        .is_ok_and(|o| o.status.success());
    let mut e = fx.engine(mode_cfg(Mode::Auto));
    let parent = fx.base.display().to_string();

    // Before: the parent lists only the workspace; B is hidden.
    let (code, listing, _) = out(&run(&mut e, &host, &bash(&fx, &format!("ls {parent}"))).await);
    assert_eq!(code, Some(0));
    assert!(
        listing.contains("ws") && !listing.contains("projb"),
        "{listing}"
    );

    // The user types B's path; the mind opens it, without a question.
    e.note_user_text(&format!("what is in {}?", b.display()));
    let open = open_req(&b, true);
    let Decision::Allow(a) = e.decide(&open) else {
        panic!("a typed path opens without a question")
    };
    let opened = e.prepare(&open, &a).run(&host, 2).await;
    assert!(
        matches!(opened, EffectResponse::Folder { .. }),
        "{opened:?}"
    );

    // Now a command in the workspace sees B read-only; a command in B works there.
    let (code, listing, _) = out(&run(&mut e, &host, &bash(&fx, &format!("ls {parent}"))).await);
    assert_eq!(code, Some(0));
    assert!(listing.contains("projb"), "{listing}");
    let (code, _, err) = out(&run(
        &mut e,
        &host,
        &bash(&fx, &format!("touch {}/nope", b.display())),
    )
    .await);
    assert_ne!(code, Some(0), "B is read-only from the workspace");
    assert!(!b.join("nope").exists(), "{err}");

    let (code, o, err) = out(&run(&mut e, &host, &bash_in(&fx, &b, "ls; cat README.md")).await);
    assert_eq!(code, Some(0), "{err}");
    assert!(o.contains("README.md") && o.contains("hello from B"), "{o}");
    // The workspace is visible read-only from B, home is still hidden.
    std::fs::write(fx.ws.join("w.txt"), "ws").unwrap();
    std::fs::write(fx.home.join("private.txt"), "mine").unwrap();
    let (_, o, _) = out(&run(
        &mut e,
        &host,
        &bash_in(
            &fx,
            &b,
            &format!(
                "cat {}/w.txt; touch {}/w2 2>/dev/null || echo ws-readonly; cat {} 2>&1 | head -1",
                fx.ws.display(),
                fx.ws.display(),
                fx.home.join("private.txt").display()
            ),
        ),
    )
    .await);
    assert!(o.contains("ws") && o.contains("ws-readonly"), "{o}");
    assert!(!o.contains("mine"), "{o}");
    assert!(!fx.ws.join("w2").exists());

    // A write in B lands (auto), through the file tool and through a command.
    assert!(
        e.decide(&write(&b.join("new.txt").to_string_lossy(), None))
            .is_allow()
    );
    let (code, _, err) = out(&run(&mut e, &host, &bash_in(&fx, &b, "echo hi > made.txt")).await);
    assert_eq!(code, Some(0), "{err}");
    assert_eq!(std::fs::read_to_string(b.join("made.txt")).unwrap(), "hi\n");

    // B's .git is protected like the workspace's.
    if git_ok {
        let (code, _, _) = out(&run(&mut e, &host, &bash_in(&fx, &b, "echo x > .git/evil")).await);
        assert_ne!(code, Some(0));
        assert!(!b.join(".git/evil").exists());
    }
}

#[test]
fn what_counts_as_a_typed_path() {
    let fx = fixture();
    let mut e = fx.engine(mode_cfg(Mode::Auto));
    // Words that are not paths, and places nobody could open, record nothing.
    for text in [
        "use / as the separator",
        "see https://example.com/a/b and file:///etc/passwd",
        "my home is ~",
        "a/relative/path and ./here and ../there",
        "the 100% and /usr/bin and /etc/hosts and //double",
        &format!("home {}", fx.home.display()),
    ] {
        e.note_user_text(text);
        assert!(
            e.user_named().is_empty(),
            "{text:?} recorded {:?}",
            e.user_named()
        );
    }
    // `~` expands with the host's home; quotes, brackets and sentence punctuation are not part
    // of the path; `..` is collapsed before the record is made.
    let proj = fx.home.join("Code/proj");
    std::fs::create_dir_all(proj.join("src")).unwrap();
    e.note_user_text("(see ~/Code/proj/src/../src), then \"~/Code/proj\".");
    assert!(e.user_named().covers(&proj));
    assert!(e.user_named().covers(&proj.join("src")));
    assert!(!e.user_named().covers(&fx.home.join("Code")));
    assert!(!e.user_named().covers(&fx.home));
    // At most 16 paths are taken from one message.
    let many: String = (0..40).map(|i| format!("/data/p{i} ")).collect();
    let mut e = fx.engine(mode_cfg(Mode::Auto));
    e.note_user_text(&many);
    assert!(e.user_named().len() <= 16, "{}", e.user_named().len());
}
