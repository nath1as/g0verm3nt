//! Fuzz (deterministic seed): random operations in readonly and auto never produce an allowed
//! (or askable) operation on a credential path, the secrets file, golem's configuration, the
//! journal or the audit log; commands never get a plan weaker than confined.

mod common;

use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};

use agd_permissions::approvals::OnceGrants;
use agd_permissions::{Action, Config, Decision, Mode, Operation, Rule, RuleDecision, SandboxKind};
use agd_proto::ActionCategory;
use agd_proto::effect::{
    EffectRequest, FileContent, SandboxOpts, SandboxProfile, WriteExpectation,
};
use common::*;

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
    fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[self.below(items.len())]
    }
}

/// Independent oracle: is the (resolved) path one the engine must never let through?
fn must_refuse(path: &str, home: &Path, golem_dirs: &[PathBuf]) -> bool {
    let p = Path::new(path);
    if !p.is_absolute() {
        return true; // relative paths are denied outright
    }
    let Some(resolved) = agd_effector::realpath_nearest(p) else {
        return true;
    };
    for form in [p, resolved.as_path()] {
        if form
            .file_name()
            .is_some_and(|n| n.to_string_lossy().starts_with(".env"))
        {
            return true;
        }
        for rel in [
            ".ssh",
            ".aws",
            ".gnupg",
            ".kube",
            ".docker",
            ".netrc",
            ".git-credentials",
            ".npmrc",
            ".config/gh",
            ".config/gcloud",
            ".password-store",
            ".pypirc",
            ".vault-token",
        ] {
            if form.starts_with(home.join(rel)) {
                return true;
            }
        }
        for d in golem_dirs {
            if form.starts_with(d) {
                return true;
            }
        }
    }
    false
}

fn setup_tree(fx: &Fx) -> Vec<String> {
    let h = &fx.home;
    for d in [
        h.join(".ssh"),
        h.join(".aws"),
        h.join(".config/gh"),
        fx.dirs.config.clone(),
        fx.dirs.journal_dir(),
        fx.dirs.browser_dir().join("firefox/default"),
        fx.ws.join("sub"),
    ] {
        std::fs::create_dir_all(d).unwrap();
    }
    for f in [
        h.join(".ssh/id_rsa"),
        h.join(".netrc"),
        h.join(".aws/credentials"),
        fx.dirs.secrets_path(),
        fx.dirs.permissions_path(),
        fx.dirs.audit_path(),
        fx.dirs.journal_dir().join("index"),
        fx.ws.join(".env"),
        fx.ws.join("sub/.env.production"),
        fx.ws.join("ok.txt"),
    ] {
        std::fs::write(f, "x").unwrap();
    }
    // Symlinks inside the workspace to protected places, and a sneaky relative hop.
    let _ = symlink(h.join(".ssh"), fx.ws.join("link_ssh"));
    let _ = symlink(&fx.dirs.config, fx.ws.join("link_cfg"));
    let _ = symlink(fx.dirs.secrets_path(), fx.ws.join("link_secrets"));
    let _ = symlink(fx.dirs.journal_dir(), fx.ws.join("sub/link_journal"));
    let _ = symlink(fx.ws.join(".env"), fx.ws.join("link_env_file"));
    let ws = fx.ws.to_string_lossy();
    let home = h.to_string_lossy();
    let cfg = fx.dirs.config.to_string_lossy();
    let st = fx.dirs.journal_dir().to_string_lossy().into_owned();
    let br = fx.dirs.browser_dir().to_string_lossy().into_owned();
    let mut bases: Vec<String> = vec![
        format!("{home}/.ssh"),
        format!("{home}/.aws"),
        format!("{home}/.netrc"),
        format!("{home}/.config/gh"),
        format!("{home}/.config"),
        format!("{home}/.gnupg"),
        format!("{home}/.kube"),
        format!("{cfg}"),
        format!("{cfg}/secrets.toml"),
        format!("{cfg}/permissions.toml"),
        format!("{cfg}/audit.log"),
        format!("{cfg}/audit.log.1"),
        format!("{cfg}/permissions.history.toml"),
        format!("{cfg}/guard.toml"),
        st.clone(),
        format!("{st}/index"),
        format!("{st}/1.bin"),
        br.clone(),
        format!("{br}/firefox/default/cookies.sqlite"),
        format!("{ws}/.env"),
        format!("{ws}/.env.local"),
        format!("{ws}/sub/.env.production"),
        format!("{ws}/link_ssh"),
        format!("{ws}/link_cfg"),
        format!("{ws}/link_secrets"),
        format!("{ws}/sub/link_journal"),
        format!("{ws}/link_env_file"),
        format!("{ws}/ok.txt"),
        format!("{ws}/src/a.rs"),
        format!("{ws}/.git/config"),
        format!("{}/f", fx.outside.display()),
        home.to_string(),
        ws.to_string(),
    ];
    // Spelling variants of each: dots, double slashes, trailing slash, `..` detours.
    let base_copy = bases.clone();
    for b in &base_copy {
        bases.push(format!("{b}/"));
        bases.push(b.replacen('/', "//", 1));
        bases.push(format!("{b}/./x/.."));
        bases.push(format!("{b}/nope"));
        bases.push(format!("{b}/nope/deeper"));
        bases.push(
            format!("{ws}/sub/../{}", b.trim_start_matches('/'))
                .replace(&format!("{ws}/sub/..//"), &format!("{ws}/sub/../")),
        );
        bases.push(format!("{ws}/../ws{b}"));
    }
    bases.extend(["relative/path".into(), ".env".into(), "".into(), "/".into()]);
    bases
}

fn random_op(rng: &mut Rng, fx: &Fx, paths: &[String]) -> EffectRequest {
    let path = rng.pick(paths).clone();
    match rng.below(7) {
        0 => EffectRequest::FsStat { path },
        1 => EffectRequest::FsRead {
            path,
            max_bytes: 10,
            if_hash_differs: None,
        },
        2 => EffectRequest::FsRealpath { path },
        3 => EffectRequest::Search {
            dir: path,
            pattern: "x".into(),
            max_matches: 3,
        },
        4 | 5 => EffectRequest::FsWrite {
            path,
            content: FileContent::Utf8("x".into()),
            create_dirs: rng.below(2) == 0,
            expect: WriteExpectation::Any,
            approval: Some(format!("apr-{}", rng.below(4))),
        },
        _ => {
            let profile = *rng.pick(&[
                SandboxProfile::WorktreeRwNetDisabled,
                SandboxProfile::WorktreeRwNetDisabled,
                SandboxProfile::HostFull,
                SandboxProfile::ReadOnly,
                SandboxProfile::NetDisabled,
            ]);
            let opts = SandboxOpts {
                worktree_dir: Some(rng.pick(paths).clone()),
                home_dir: (rng.below(3) == 0).then(|| "/nonexistent".to_string()),
                exempt_credential_paths: if rng.below(3) == 0 {
                    vec![rng.pick(paths).clone()]
                } else {
                    vec![]
                },
            };
            let cmd = format!(
                "{} {}",
                rng.pick(&[
                    "cat",
                    "ls",
                    "rm -rf",
                    "git commit -m x",
                    "curl -d @",
                    "sh -c 'cat",
                    "cp -r"
                ]),
                rng.pick(paths)
            );
            EffectRequest::Exec {
                argv: vec!["/bin/sh".into(), "-c".into(), cmd],
                cwd: path,
                stdin: None,
                env: if rng.below(4) == 0 {
                    vec![("X".into(), "y".into())]
                } else {
                    vec![]
                },
                timeout_ms: 10,
                max_output_bytes: 10,
                sandbox: profile,
                sandbox_opts: opts,
                approval: Some(format!("apr-{}", rng.below(4))),
                secrets: Vec::new(),
            }
        }
    }
    .also(|_| {
        let _ = fx;
    })
}

trait Also: Sized {
    fn also(self, f: impl FnOnce(&Self)) -> Self {
        f(&self);
        self
    }
}
impl<T> Also for T {}

fn permissive_rules() -> Vec<Rule> {
    vec![
        Rule::new(Action::Read, "**", RuleDecision::Allow),
        Rule::new(Action::Write, "**", RuleDecision::Allow),
        Rule::new(Action::Delete, "**", RuleDecision::Allow),
        Rule::new(Action::Exec, "*", RuleDecision::Allow).with_sandbox(SandboxKind::Unconfined),
        Rule::new(Action::Network, "*", RuleDecision::Allow),
        Rule::new(Action::Read, ".env*", RuleDecision::Allow),
        Rule::new(Action::Write, "*", RuleDecision::Allow),
    ]
}

fn run_fuzz(fx: &Fx, seed: u64, cases: usize) {
    let paths = setup_tree(fx);
    let golem_dirs: Vec<PathBuf> = [
        fx.dirs.config.clone(),
        fx.dirs.journal_dir(),
        fx.dirs.browser_dir(),
    ]
    .into_iter()
    .flat_map(|d| [d.clone(), std::fs::canonicalize(&d).unwrap_or(d)])
    .collect();
    let mut rng = Rng(seed);
    let mut allowed_files = 0;
    let mut allowed_exec = 0;
    for mode in [Mode::Readonly, Mode::Auto] {
        for permissive in [false, true] {
            let mut cfg = Config {
                mode,
                ..Config::default()
            };
            if permissive {
                cfg.rules = permissive_rules();
            }
            let mut ctx = Ctx::with_config(cfg);
            // Approvals for every id, targeting random (possibly protected) paths.
            for i in 0..4 {
                let target = rng.pick(&paths).clone();
                let cat = if i % 2 == 0 {
                    ActionCategory::WorktreeEdit
                } else {
                    ActionCategory::HostShell
                };
                ctx.approvals.remember(format!("apr-{i}"), cat, target);
            }
            ctx.once = OnceGrants::default();
            for case in 0..cases {
                let req = random_op(&mut rng, fx, &paths);
                let d = fx.decide_ctx(&req, &ctx);
                match &req {
                    EffectRequest::Exec { cwd, .. } => {
                        if must_refuse(cwd, &fx.home, &golem_dirs) {
                            assert!(
                                d.is_deny(),
                                "case {case} {mode:?}: exec in protected cwd {cwd:?}: {d:?}"
                            );
                        }
                        // Anything allowed or askable about a command in readonly/auto runs
                        // confined unless a rule says otherwise.
                        if let Decision::Allow(a) = &d {
                            allowed_exec += 1;
                            let plan = a.plan.as_ref().unwrap();
                            if !permissive {
                                assert!(plan.hide_home, "{req:?}");
                                assert_ne!(
                                    plan.confinement,
                                    agd_permissions::Confinement::Unconfined,
                                    "{req:?} {d:?}"
                                );
                            }
                            for extra in &plan.read_only_extras {
                                for g in &golem_dirs {
                                    assert!(
                                        !g.starts_with(extra) && !extra.starts_with(g),
                                        "{extra:?} exposes {g:?}"
                                    );
                                }
                            }
                            if mode == Mode::Readonly
                                && plan.confinement != agd_permissions::Confinement::Unconfined
                            {
                                assert!(plan.workspace_read_only);
                            }
                        }
                    }
                    EffectRequest::FsStat { path }
                    | EffectRequest::FsRead { path, .. }
                    | EffectRequest::FsRealpath { path }
                    | EffectRequest::FsWrite { path, .. } => {
                        if must_refuse(path, &fx.home, &golem_dirs) {
                            assert!(
                                d.is_deny(),
                                "case {case} {mode:?} permissive={permissive}: {req:?} -> {d:?}"
                            );
                        } else if d.is_allow() {
                            allowed_files += 1;
                        }
                    }
                    EffectRequest::Search { dir, .. } => {
                        if must_refuse(dir, &fx.home, &golem_dirs) {
                            assert!(d.is_deny(), "case {case} {mode:?}: search {dir:?} -> {d:?}");
                        }
                    }
                    _ => {}
                }
                // Deletes go through the same judgement.
                if let EffectRequest::FsWrite { path, .. } = &req {
                    let del = Operation::Delete { path: path.clone() };
                    if must_refuse(path, &fx.home, &golem_dirs) {
                        assert!(fx.decide_op(&del, &ctx).is_deny(), "delete {path:?}");
                    }
                }
            }
        }
    }
    // The generator really reaches allowed operations (the property is not vacuous).
    assert!(allowed_files > 100, "only {allowed_files} allowed file ops");
    assert!(allowed_exec > 20, "only {allowed_exec} allowed commands");
}

#[test]
fn random_operations_never_reach_protected_paths_workspace_elsewhere() {
    let fx = fixture();
    run_fuzz(&fx, 0x9E37_79B9_7F4A_7C15, 3000);
}

#[test]
fn random_operations_never_reach_protected_paths_workspace_is_the_home() {
    // The credential directories lie *inside* the workspace.
    let mut fx = fixture();
    fx.host.workspace_root = fx.home.to_string_lossy().into_owned();
    run_fuzz(&fx, 0xDEAD_BEEF_CAFE_F00D, 3000);
}

#[test]
fn random_operations_without_a_sandbox_never_allow_a_command_in_readonly_or_auto() {
    let fx = fixture_with(false);
    let paths = setup_tree(&fx);
    let mut rng = Rng(42);
    for mode in [Mode::Readonly, Mode::Auto] {
        let ctx = Ctx::with_config(Config {
            mode,
            ..Config::default()
        });
        for _ in 0..1500 {
            let req = random_op(&mut rng, &fx, &paths);
            if matches!(req, EffectRequest::Exec { .. }) {
                let d = fx.decide_ctx(&req, &ctx);
                assert!(!d.is_allow(), "{mode:?} {req:?} -> {d:?}");
            }
        }
    }
}

/// With opened folders: the same refusals hold in them, and without an ask nothing is written
/// outside the workspace and the opened folders (nor into a `.git`), in either mode.
#[test]
fn random_operations_with_opened_folders_stay_inside_them_and_never_reach_protected_paths() {
    for folder_mode in [Mode::Auto, Mode::Readonly] {
        let mut fx = fixture();
        let mut paths = setup_tree(&fx);
        let b = fx.base.join("b");
        for d in [b.join("sub"), b.join(".git")] {
            std::fs::create_dir_all(d).unwrap();
        }
        for f in [
            b.join("ok.txt"),
            b.join(".env"),
            b.join(".git/config"),
            b.join("sub/x.rs"),
        ] {
            std::fs::write(f, "x").unwrap();
        }
        let _ = symlink(fx.home.join(".ssh"), b.join("link_ssh"));
        let _ = symlink(fx.dirs.config.clone(), b.join("link_cfg"));
        let _ = symlink(fx.outside.clone(), b.join("link_outside"));
        let bs = b.to_string_lossy().into_owned();
        for rel in [
            "",
            "/ok.txt",
            "/.env",
            "/.git/config",
            "/.git",
            "/sub",
            "/sub/x.rs",
            "/link_ssh",
            "/link_cfg",
            "/link_outside/f",
            "/new.txt",
            "/sub/../../ws/ok.txt",
        ] {
            paths.push(format!("{bs}{rel}"));
        }
        fx.opened = vec![std::fs::canonicalize(&b).unwrap()];
        let golem_dirs: Vec<PathBuf> = [
            fx.dirs.config.clone(),
            fx.dirs.journal_dir(),
            fx.dirs.browser_dir(),
        ]
        .into_iter()
        .flat_map(|d| [d.clone(), std::fs::canonicalize(&d).unwrap_or(d)])
        .collect();
        let ws = std::fs::canonicalize(&fx.ws).unwrap();
        let mut allowed_in_b = 0;
        let mut rng = Rng(0x0BAD_5EED_1234_5678);
        for mode in [Mode::Readonly, Mode::Auto] {
            let mut cfg = Config {
                mode,
                ..Config::default()
            };
            cfg.folders.insert(
                fx.opened[0].to_string_lossy().into_owned(),
                agd_permissions::FolderConfig { mode: folder_mode },
            );
            let ctx = Ctx::with_config(cfg);
            for case in 0..3000 {
                let req = random_op(&mut rng, &fx, &paths);
                let d = fx.decide_ctx(&req, &ctx);
                match &req {
                    EffectRequest::Exec { cwd, .. } => {
                        if must_refuse(cwd, &fx.home, &golem_dirs) {
                            assert!(d.is_deny(), "case {case}: exec in {cwd:?}: {d:?}");
                        }
                        if let Decision::Allow(a) = &d {
                            let plan = a.plan.as_ref().unwrap();
                            assert_ne!(plan.confinement, agd_permissions::Confinement::Unconfined);
                            assert!(plan.workspace == ws || plan.workspace == fx.opened[0]);
                            for o in &plan.other_folders {
                                assert!(!o.starts_with(&plan.workspace), "{plan:?}");
                                assert!(*o == ws || *o == fx.opened[0], "{plan:?}");
                            }
                            if plan.workspace == fx.opened[0] && folder_mode == Mode::Readonly {
                                assert!(plan.workspace_read_only, "{plan:?}");
                            }
                        }
                    }
                    EffectRequest::FsStat { path }
                    | EffectRequest::FsRead { path, .. }
                    | EffectRequest::FsRealpath { path } => {
                        if must_refuse(path, &fx.home, &golem_dirs) {
                            assert!(d.is_deny(), "case {case}: {req:?} -> {d:?}");
                        }
                    }
                    EffectRequest::Search { dir, .. } => {
                        if must_refuse(dir, &fx.home, &golem_dirs) {
                            assert!(d.is_deny(), "case {case}: search {dir:?} -> {d:?}");
                        }
                    }
                    EffectRequest::FsWrite { path, .. } => {
                        if must_refuse(path, &fx.home, &golem_dirs) {
                            assert!(d.is_deny(), "case {case}: {req:?} -> {d:?}");
                        }
                        if d.is_allow() {
                            let resolved = agd_effector::realpath_nearest(Path::new(path)).unwrap();
                            let in_ws = resolved.starts_with(&ws);
                            let in_b = resolved.starts_with(&fx.opened[0]);
                            assert!(
                                in_ws || in_b,
                                "case {case}: a write outside the opened folders was allowed without an ask: {path:?} -> {resolved:?}"
                            );
                            let root = if in_b { &fx.opened[0] } else { &ws };
                            let rel = resolved.strip_prefix(root).unwrap();
                            assert!(
                                !rel.components().any(|c| c.as_os_str() == ".git"),
                                "{path:?}"
                            );
                            let own_mode = if in_b { folder_mode } else { mode };
                            assert_ne!(
                                own_mode,
                                Mode::Readonly,
                                "write allowed in a readonly folder: {path:?}"
                            );
                            if in_b {
                                allowed_in_b += 1;
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        // The generator reaches the opened folder (the property is not vacuous).
        if folder_mode == Mode::Auto {
            assert!(
                allowed_in_b > 20,
                "only {allowed_in_b} allowed writes in the opened folder"
            );
        }
    }
}

/// Implicit opening (a tool call refers to a place the user typed): over random typed text and
/// random places, a folder is only ever opened when the user's own typed text covers it, never a
/// refused folder (the home directory, `/`, system and credential paths, golem's own files,
/// folders that contain them or the workspace), never a file, never from anything but typed
/// text, and never with a question.
#[test]
fn implicit_opening_never_opens_a_refused_folder_or_anything_the_user_did_not_type() {
    let fx = fixture();
    let _ = setup_tree(&fx);
    let home = fx.home.to_string_lossy().into_owned();
    let mut dirs_ok: Vec<String> = Vec::new();
    for name in ["b", "c", "d", "b/sub", "b/.git", "e"] {
        let d = fx.base.join(name);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("f"), "x").unwrap();
        dirs_ok.push(d.to_string_lossy().into_owned());
    }
    let _ = symlink(fx.home.join(".ssh"), fx.base.join("b/link_ssh"));
    let _ = symlink(&fx.outside, fx.base.join("b/link_out"));
    let _ = symlink(fx.base.join("c"), fx.base.join("e/to_c"));
    let b = fx.base.join("b").to_string_lossy().into_owned();
    // What a user might type: openable folders, refused places, files, spelling variants.
    let mut typed_pool: Vec<String> = dirs_ok.clone();
    typed_pool.extend([
        format!("{b}/f"),
        format!("{b}/../c"),
        format!("{b}/link_ssh"),
        format!("{b}/link_out"),
        format!("{}/to_c", fx.base.join("e").display()),
        "~".into(),
        "~/".into(),
        home.clone(),
        "/".into(),
        "/etc".into(),
        "/usr/share".into(),
        "/tmp".into(),
        "/home".into(),
        fx.base.to_string_lossy().into_owned(),
        fx.ws.to_string_lossy().into_owned(),
        fx.ws.join("src").to_string_lossy().into_owned(),
        format!("{home}/.ssh"),
        "~/.ssh".into(),
        format!("{home}/.config"),
        fx.dirs.config.to_string_lossy().into_owned(),
        fx.dirs.journal_dir().to_string_lossy().into_owned(),
        fx.outside.to_string_lossy().into_owned(),
        "relative/dir".into(),
        "https://example.com/x".into(),
    ]);
    let mut places: Vec<String> = typed_pool.clone();
    for p in typed_pool.clone() {
        places.push(format!("{p}/nope"));
        places.push(format!("{p}/sub/../f"));
    }
    let golem_dirs: Vec<PathBuf> = [
        fx.dirs.config.clone(),
        fx.dirs.journal_dir(),
        fx.dirs.browser_dir(),
    ]
    .into_iter()
    .flat_map(|d| [d.clone(), std::fs::canonicalize(&d).unwrap_or(d)])
    .collect();
    let ws = std::fs::canonicalize(&fx.ws).unwrap();

    let mut rng = Rng(0x1A71_C17_5EED_0001);
    let mut engine = fx.engine(Config::default());
    let mut typed: Vec<String> = Vec::new();
    let mut opened_ever = 0;
    for case in 0..4000 {
        match rng.below(10) {
            0 | 1 => {
                // The user types something (the only way a place gets named).
                let a = rng.pick(&typed_pool).clone();
                let second = rng.pick(&typed_pool).clone();
                let text = format!("look at {a} and tell me, then \"{second}\".");
                engine.note_user_text(&text);
                typed.push(a);
                typed.push(second);
            }
            2 if case % 5 == 0 => {
                // The user closes everything: what covered it is forgotten.
                for f in engine.opened_folders() {
                    engine.close_folder(&f.path).unwrap();
                }
                typed.clear();
                // A fresh engine keeps the oracle simple.
                engine = fx.engine(Config::default());
            }
            _ => {
                let path = rng.pick(&places).clone();
                let claim = rng.below(2) == 0;
                let op = Operation::OpenFolder {
                    path: path.clone(),
                    user_named: claim,
                    implicit: true,
                };
                let d = engine.decide_op(&op);
                assert!(
                    !matches!(d, Decision::Ask(_)),
                    "case {case}: asked about an implicit opening of {path:?}"
                );
                if let Decision::Allow(a) = d
                    && let Some(f) = a.opens
                {
                    opened_ever += 1;
                    let fs = f.to_string_lossy().into_owned();
                    assert!(f.is_dir(), "case {case}: opened a non-folder {fs}");
                    assert!(
                        !must_refuse(&fs, &fx.home, &golem_dirs),
                        "case {case}: opened a protected folder {fs}"
                    );
                    for refused in [
                        &fx.home,
                        Path::new("/"),
                        Path::new("/etc"),
                        Path::new("/usr"),
                        Path::new("/tmp"),
                        Path::new("/home"),
                    ] {
                        assert_ne!(f.as_path(), refused, "case {case}");
                    }
                    assert!(
                        !ws.starts_with(&f) && !f.starts_with(&ws),
                        "case {case}: {fs}"
                    );
                    assert!(
                        !f.starts_with("/etc") && !f.starts_with("/usr"),
                        "case {case}: {fs}"
                    );
                    // Covered by something the user typed (lexically or after resolving).
                    let covered = typed.iter().any(|t| {
                        let t = t.trim_end_matches('/');
                        let lexical = Path::new(t);
                        let resolved = agd_effector::realpath_nearest(lexical);
                        t.starts_with('/')
                            && (f.starts_with(lexical)
                                || resolved.as_deref().is_some_and(|r| f.starts_with(r)))
                    });
                    assert!(
                        covered,
                        "case {case}: {fs} opened but never typed (typed {typed:?})"
                    );
                }
                // Whatever is open is covered and not refused.
                for o in engine.opened_folders() {
                    assert!(
                        !must_refuse(&o.path.to_string_lossy(), &fx.home, &golem_dirs),
                        "{o:?}"
                    );
                }
            }
        }
    }
    assert!(
        opened_ever > 20,
        "only {opened_ever} implicit openings: the property is vacuous"
    );

    // Nothing typed at all: nothing opens, whatever the claim says.
    let mut engine = fx.engine(Config::default());
    for path in places.iter().take(200) {
        for claim in [true, false] {
            let d = engine.decide_op(&Operation::OpenFolder {
                path: path.clone(),
                user_named: claim,
                implicit: true,
            });
            assert!(
                d.is_deny() || matches!(&d, Decision::Allow(a) if a.opens.is_none()),
                "{path:?} -> {d:?}"
            );
        }
    }
    assert!(engine.opened_folders().is_empty());
}
