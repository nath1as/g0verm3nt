#![allow(dead_code)]

use std::path::PathBuf;

use agd_permissions::approvals::{Approvals, OnceGrants};
use agd_permissions::secrets::SecretStore;
use agd_permissions::{
    Config, Decision, Dirs, Engine, Env, FsResolver, Operation, UserNamed, decide,
};
use agd_proto::effect::{
    EffectRequest, FileContent, HostInfo, SandboxCapabilities, SandboxOpts, SandboxProfile,
    WriteExpectation,
};

pub struct Fx {
    pub _tmp: tempfile::TempDir,
    pub base: PathBuf,
    pub ws: PathBuf,
    pub home: PathBuf,
    pub outside: PathBuf,
    pub dirs: Dirs,
    pub host: HostInfo,
    /// Opened folders (canonical) the decisions are made with.
    pub opened: Vec<PathBuf>,
}

pub fn caps(bwrap: bool) -> SandboxCapabilities {
    SandboxCapabilities {
        bwrap_path: None,
        bwrap_available: bwrap,
        bwrap_error: (!bwrap).then(|| "test".to_string()),
        landlock_lsm_enabled: false,
        landlock_abi: None,
    }
}

pub fn fixture_with(bwrap: bool) -> Fx {
    let tmp = tempfile::tempdir().unwrap();
    let base = std::fs::canonicalize(tmp.path()).unwrap();
    let ws = base.join("ws");
    let home = base.join("home");
    let outside = base.join("outside");
    for d in [&ws, &home, &outside, &ws.join("src")] {
        std::fs::create_dir_all(d).unwrap();
    }
    let dirs = Dirs::new(
        home.join(".config/golem"),
        home.join(".local/state/golem"),
        home.join(".local/share/golem"),
    );
    let host = HostInfo {
        host_id: "h".into(),
        os: "linux".into(),
        arch: "x86_64".into(),
        home: home.to_string_lossy().into_owned(),
        workspace_root: ws.to_string_lossy().into_owned(),
        temp_dir: "/tmp".into(),
        sandbox: caps(bwrap),
        has_git: true,
        has_rg: false,
    };
    Fx {
        _tmp: tmp,
        base,
        ws,
        home,
        outside,
        dirs,
        host,
        opened: Vec::new(),
    }
}

pub fn fixture() -> Fx {
    fixture_with(true)
}

pub struct Ctx {
    pub config: Config,
    pub approvals: Approvals,
    pub once: OnceGrants,
    pub secrets: SecretStore,
}

impl Default for Ctx {
    fn default() -> Self {
        Self {
            config: Config::default(),
            approvals: Approvals::default(),
            once: OnceGrants::default(),
            secrets: SecretStore::in_memory(),
        }
    }
}

impl Ctx {
    pub fn with_config(config: Config) -> Self {
        Self {
            config,
            ..Self::default()
        }
    }
}

impl Fx {
    pub fn decide_op(&self, op: &Operation, ctx: &Ctx) -> Decision {
        self.decide_op_marked(op, ctx, false)
    }

    pub fn decide_op_marked(&self, op: &Operation, ctx: &Ctx, untrusted: bool) -> Decision {
        let env = Env {
            host: &self.host,
            config: &ctx.config,
            dirs: &self.dirs,
            secrets: &ctx.secrets,
            approvals: &ctx.approvals,
            once: &ctx.once,
            resolver: &FsResolver,
            hostfull_means_default: false,
            untrusted,
            opened: &self.opened,
            named: &UserNamed::default(),
        };
        decide(op, &env)
    }

    pub fn decide_ctx(&self, req: &EffectRequest, ctx: &Ctx) -> Decision {
        self.decide_op(&Operation::from_request(req), ctx)
    }

    pub fn decide_cfg(&self, req: &EffectRequest, cfg: &Config) -> Decision {
        self.decide_ctx(req, &Ctx::with_config(cfg.clone()))
    }

    pub fn decide(&self, req: &EffectRequest) -> Decision {
        self.decide_ctx(req, &Ctx::default())
    }

    pub fn ws_str(&self, rel: &str) -> String {
        self.ws.join(rel).to_string_lossy().into_owned()
    }

    pub fn engine(&self, cfg: Config) -> Engine {
        Engine::in_memory(self.dirs.clone(), self.host.clone(), cfg)
    }
}

pub fn mode_cfg(mode: agd_permissions::Mode) -> Config {
    Config {
        mode,
        ..Config::default()
    }
}

pub fn stat(path: &str) -> EffectRequest {
    EffectRequest::FsStat { path: path.into() }
}

pub fn read(path: &str) -> EffectRequest {
    EffectRequest::FsRead {
        path: path.into(),
        max_bytes: 100,
        if_hash_differs: None,
    }
}

pub fn search(dir: &str) -> EffectRequest {
    EffectRequest::Search {
        dir: dir.into(),
        pattern: "x".into(),
        max_matches: 5,
    }
}

pub fn write(path: &str, approval: Option<&str>) -> EffectRequest {
    EffectRequest::FsWrite {
        path: path.into(),
        content: FileContent::Utf8("x".into()),
        create_dirs: true,
        expect: WriteExpectation::Any,
        approval: approval.map(str::to_string),
    }
}

pub fn exec_with(
    fx: &Fx,
    command: &str,
    profile: SandboxProfile,
    opts: SandboxOpts,
    approval: Option<&str>,
) -> EffectRequest {
    EffectRequest::Exec {
        argv: vec!["/bin/sh".into(), "-c".into(), command.into()],
        cwd: fx.ws_str(""),
        stdin: None,
        env: vec![],
        timeout_ms: 1000,
        max_output_bytes: 1000,
        sandbox: profile,
        sandbox_opts: opts,
        approval: approval.map(str::to_string),
        secrets: Vec::new(),
    }
}

pub fn confined(fx: &Fx) -> SandboxOpts {
    SandboxOpts {
        worktree_dir: Some(fx.ws_str("")),
        ..SandboxOpts::default()
    }
}

/// A command as the server's bash tool sends it: confined profile.
pub fn bash(fx: &Fx, command: &str) -> EffectRequest {
    exec_with(
        fx,
        command,
        SandboxProfile::WorktreeRwNetDisabled,
        confined(fx),
        None,
    )
}

pub fn hostfull(fx: &Fx, command: &str) -> EffectRequest {
    exec_with(
        fx,
        command,
        SandboxProfile::HostFull,
        SandboxOpts::default(),
        None,
    )
}

pub fn with_env_and_cwd(
    req: EffectRequest,
    env: Vec<(String, String)>,
    cwd: Option<String>,
) -> EffectRequest {
    match req {
        EffectRequest::Exec {
            argv,
            cwd: old_cwd,
            stdin,
            timeout_ms,
            max_output_bytes,
            sandbox,
            sandbox_opts,
            approval,
            ..
        } => EffectRequest::Exec {
            argv,
            cwd: cwd.unwrap_or(old_cwd),
            stdin,
            env,
            timeout_ms,
            max_output_bytes,
            sandbox,
            sandbox_opts,
            approval,
            secrets: Vec::new(),
        },
        other => other,
    }
}
