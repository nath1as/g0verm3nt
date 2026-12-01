//! `Host`: the single implementation of host effects.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use agd_proto::effect::{
    EffectErrorCode, EffectRequest, EffectResponse, FileContent, HostInfo, SandboxCapabilities,
    SearchHit,
};
use tokio::sync::watch;

use crate::fs;
use crate::run::{CommandOutput, RunSpec, RunStatus, run_command};
use crate::sandbox::{
    ConfineOptions, LocalConfinement, SandboxCommandSpec, SandboxError, probe_sandbox_capabilities,
};
use crate::search::{SearchError, find_executable_in_path, live_search};

/// Executes [`EffectRequest`]s on this machine.
#[derive(Debug)]
pub struct Host {
    info: HostInfo,
    ops: Mutex<HashMap<u64, watch::Sender<bool>>>,
}

/// Removes an op from the registry when its `execute` future finishes or is dropped.
struct OpGuard<'a> {
    host: &'a Host,
    op_id: u64,
}

impl Drop for OpGuard<'_> {
    fn drop(&mut self) {
        self.host
            .ops
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.op_id);
    }
}

impl Host {
    /// Probes sandbox capabilities and tools; `workspace_root` is canonicalized when possible.
    pub fn probe(workspace_root: impl AsRef<Path>) -> Self {
        Self::with_capabilities(workspace_root, probe_sandbox_capabilities())
    }

    /// Like [`Self::probe`] with caller-supplied capabilities (no probing).
    pub fn with_capabilities(
        workspace_root: impl AsRef<Path>,
        sandbox: SandboxCapabilities,
    ) -> Self {
        let root = workspace_root.as_ref();
        let root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
        let info = HostInfo {
            host_id: random_host_id(),
            os: std::env::consts::OS.to_string(),
            arch: std::env::consts::ARCH.to_string(),
            home: std::env::var("HOME").unwrap_or_default(),
            workspace_root: root.to_string_lossy().into_owned(),
            temp_dir: std::env::temp_dir().to_string_lossy().into_owned(),
            sandbox,
            has_git: find_executable_in_path("git").is_some(),
            has_rg: find_executable_in_path("rg").is_some(),
        };
        Self {
            info,
            ops: Mutex::new(HashMap::new()),
        }
    }

    /// Replaces the generated host id with a stable one stored by the client.
    pub fn with_host_id(mut self, host_id: impl Into<String>) -> Self {
        self.info.host_id = host_id.into();
        self
    }

    pub fn info(&self) -> &HostInfo {
        &self.info
    }

    /// Runs a command with the host's sandbox capabilities. Typed layer under
    /// [`EffectRequest::Exec`], also used by `agd-runtime` for receipt-wrapped runs:
    /// `on_spawned(pgid)` fires right after spawn, `cancel` stops the run, and dropping the
    /// future kills the process group.
    pub async fn run<F>(
        &self,
        spec: RunSpec,
        cancel: Option<watch::Receiver<bool>>,
        on_spawned: F,
    ) -> Result<(CommandOutput, RunStatus), SandboxError>
    where
        F: FnMut(Option<u32>) + Send,
    {
        run_command(&self.info.sandbox, spec, cancel, on_spawned).await
    }

    /// Executes one operation. `op_id` names the op for [`EffectRequest::Cancel`].
    pub async fn execute(&self, op_id: u64, req: EffectRequest) -> EffectResponse {
        self.execute_inner(op_id, req, None, ConfineOptions::default())
            .await
    }

    /// Like [`Self::execute`], but an `Exec` runs with the client-chosen `confinement` (home
    /// hidden). The confinement never comes from the request; other operations ignore it.
    pub async fn execute_with(
        &self,
        op_id: u64,
        req: EffectRequest,
        mut confinement: LocalConfinement,
    ) -> EffectResponse {
        if confinement.home.is_none() && !self.info.home.is_empty() {
            confinement.home = Some(PathBuf::from(&self.info.home));
        }
        self.execute_inner(op_id, req, Some(confinement), ConfineOptions::default())
            .await
    }

    /// Like [`Self::execute_with`], with the extra [`ConfineOptions`] (workspace read-only,
    /// `.git` read-only, network left on). Like the confinement, the options never come from
    /// the request.
    pub async fn execute_planned(
        &self,
        op_id: u64,
        req: EffectRequest,
        mut confinement: LocalConfinement,
        options: ConfineOptions,
    ) -> EffectResponse {
        if confinement.home.is_none() && !self.info.home.is_empty() {
            confinement.home = Some(PathBuf::from(&self.info.home));
        }
        self.execute_inner(op_id, req, Some(confinement), options)
            .await
    }

    /// Executes `req` like [`Self::execute_planned`] (or [`Self::execute`] when `confinement` is
    /// `None`), reporting the process-group id of an `Exec` through `on_spawned` right after
    /// spawn. The local daemon's receipts need it to record `Planned { pgid }` before the
    /// command finishes.
    pub async fn execute_observed(
        &self,
        op_id: u64,
        req: EffectRequest,
        confinement: Option<(LocalConfinement, ConfineOptions)>,
        on_spawned: &(dyn Fn(Option<u32>) + Send + Sync),
    ) -> EffectResponse {
        match confinement {
            Some((mut conf, options)) => {
                if conf.home.is_none() && !self.info.home.is_empty() {
                    conf.home = Some(PathBuf::from(&self.info.home));
                }
                self.execute_inner_observed(op_id, req, Some(conf), options, Some(on_spawned))
                    .await
            }
            None => {
                self.execute_inner_observed(
                    op_id,
                    req,
                    None,
                    ConfineOptions::default(),
                    Some(on_spawned),
                )
                .await
            }
        }
    }

    async fn execute_inner(
        &self,
        op_id: u64,
        req: EffectRequest,
        confinement: Option<LocalConfinement>,
        confine_options: ConfineOptions,
    ) -> EffectResponse {
        self.execute_inner_observed(op_id, req, confinement, confine_options, None)
            .await
    }

    async fn execute_inner_observed(
        &self,
        op_id: u64,
        req: EffectRequest,
        confinement: Option<LocalConfinement>,
        confine_options: ConfineOptions,
        on_spawned: Option<&(dyn Fn(Option<u32>) + Send + Sync)>,
    ) -> EffectResponse {
        match req {
            EffectRequest::FsStat { path } => blocking(move || fs::stat(Path::new(&path))).await,
            EffectRequest::FolderOpen { .. } => EffectResponse::Error {
                code: EffectErrorCode::Unsupported,
                message:
                    "opening a folder is a decision of the permission engine, not of the hands"
                        .to_string(),
            },
            EffectRequest::FsRealpath { path } => {
                blocking(move || EffectResponse::Realpath {
                    path: fs::realpath_nearest(Path::new(&path))
                        .map(|p| p.to_string_lossy().into_owned()),
                })
                .await
            }
            EffectRequest::FsRead {
                path,
                max_bytes,
                if_hash_differs,
            } => {
                blocking(move || fs::read(Path::new(&path), max_bytes, if_hash_differs.as_deref()))
                    .await
            }
            EffectRequest::FsWrite {
                path,
                content,
                create_dirs,
                expect,
                approval: _,
            } => {
                blocking(move || fs::write(Path::new(&path), &content, create_dirs, &expect)).await
            }
            EffectRequest::Search {
                dir,
                pattern,
                max_matches,
            } => {
                let max = usize::try_from(max_matches).unwrap_or(usize::MAX);
                match live_search(Path::new(&dir), &pattern, max).await {
                    Ok(out) => EffectResponse::Search {
                        matches: out
                            .matches
                            .into_iter()
                            .map(|m| SearchHit {
                                path: m.path.to_string_lossy().into_owned(),
                                line_number: m.line_number as u64,
                                line: m.line,
                            })
                            .collect(),
                        truncated: out.truncated,
                        used_ripgrep: out.used_ripgrep,
                    },
                    Err(err) => fs::error(search_failure(&err)),
                }
            }
            EffectRequest::Exec {
                argv,
                cwd,
                stdin,
                env,
                timeout_ms,
                max_output_bytes,
                sandbox,
                sandbox_opts,
                approval: _,
                secrets: _,
            } => {
                let Some((program, args)) = argv.split_first() else {
                    return EffectResponse::Error {
                        code: EffectErrorCode::SpawnFailed,
                        message: "argv must not be empty".to_string(),
                    };
                };
                let stdin = match stdin.as_ref().map(FileContent::to_bytes).transpose() {
                    Ok(s) => s,
                    Err(msg) => {
                        return EffectResponse::Error {
                            code: EffectErrorCode::Io,
                            message: format!("invalid stdin content: {msg}"),
                        };
                    }
                };
                let mut command = SandboxCommandSpec::new(program.clone(), cwd, sandbox);
                command.args = args.to_vec();
                command.confinement = confinement;
                command.confine_options = confine_options;
                command.extra_env = env.into_iter().collect::<BTreeMap<_, _>>();
                command.worktree_dir = sandbox_opts.worktree_dir.map(PathBuf::from);
                command.home_dir = sandbox_opts.home_dir.map(PathBuf::from);
                command.exempt_credential_paths = sandbox_opts
                    .exempt_credential_paths
                    .into_iter()
                    .map(PathBuf::from)
                    .collect();
                let spec = RunSpec {
                    command,
                    timeout: Duration::from_millis(timeout_ms),
                    max_output_bytes: usize::try_from(max_output_bytes).unwrap_or(usize::MAX),
                    stdin,
                    secrets: Vec::new(),
                };

                let (tx, rx) = watch::channel(false);
                self.ops
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(op_id, tx);
                let _guard = OpGuard { host: self, op_id };

                match self
                    .run(spec, Some(rx), |pgid| {
                        if let Some(observer) = on_spawned {
                            observer(pgid);
                        }
                    })
                    .await
                {
                    Ok((out, _status)) => EffectResponse::Exec {
                        exit_code: out.exit_code,
                        stdout: FileContent::from_bytes(out.stdout),
                        stderr: FileContent::from_bytes(out.stderr),
                        truncated: out.stdout_truncated || out.stderr_truncated,
                        timed_out: out.timed_out,
                        cancelled: out.cancelled,
                        pgid: out.pgid,
                    },
                    Err(err) => EffectResponse::Error {
                        code: match &err {
                            SandboxError::UnsupportedSandbox { .. } => {
                                EffectErrorCode::SandboxUnavailable
                            }
                            SandboxError::InvalidConfig(_) => EffectErrorCode::Unsupported,
                            SandboxError::Io(_) => EffectErrorCode::SpawnFailed,
                            SandboxError::Os(_) => EffectErrorCode::Io,
                        },
                        message: err.to_string(),
                    },
                }
            }
            EffectRequest::Cancel { op_id: target } => {
                if let Some(tx) = self
                    .ops
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get(&target)
                {
                    let _ = tx.send(true);
                }
                EffectResponse::Cancelled
            }
        }
    }
}

async fn blocking<F: FnOnce() -> EffectResponse + Send + 'static>(f: F) -> EffectResponse {
    match tokio::task::spawn_blocking(f).await {
        Ok(resp) => resp,
        Err(err) => EffectResponse::Error {
            code: EffectErrorCode::Io,
            message: format!("task failed: {err}"),
        },
    }
}

fn search_failure(err: &SearchError) -> (EffectErrorCode, String) {
    let code = match err {
        SearchError::Io(e) if e.kind() == std::io::ErrorKind::NotFound => EffectErrorCode::NotFound,
        SearchError::Io(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
            EffectErrorCode::PermissionDenied
        }
        SearchError::InvalidInput(_) => EffectErrorCode::Unsupported,
        _ => EffectErrorCode::Io,
    };
    (code, err.to_string())
}

/// 128 random bits as hex (from `/dev/urandom`; falls back to time and pid).
fn random_host_id() -> String {
    use std::io::Read;
    let mut buf = [0_u8; 16];
    let ok = std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut buf))
        .is_ok();
    if !ok {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let seed = format!("{nanos}-{}", std::process::id());
        buf.copy_from_slice(&blake3::hash(seed.as_bytes()).as_bytes()[..16]);
    }
    buf.iter().map(|b| format!("{b:02x}")).collect()
}
