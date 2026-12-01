//! Server-side access to the host's hands (see `docs/specs/EFFECTOR.md`, section 4).
//!
//! Every file, search and process effect of the built-in tools goes through [`Effector`]. A local
//! daemon uses [`LocalEffector`], which calls one shared [`agd_effector::Host`] in-process.
//! Typed helpers over [`Effector::call`] live in [`EffectorExt`].

use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use agd_effector::{CommandOutput, Host, RunSpec, RunStatus, SandboxError};
use agd_proto::effect::{
    EffectErrorCode, EffectRequest, EffectResponse, FileContent, FileKind, HostInfo,
    SandboxCapabilities, SandboxOpts, SandboxProfile, SearchHit, WriteExpectation,
};
use tokio::sync::watch;

/// Boxed future returned by [`Effector::call`] (same pattern as `EngineFuture`).
pub type EffectFuture<'a, T = EffectResponse> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// What [`Effector::exec_observed`] reports while a command is starting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Spawn {
    /// The operation id of the request that carries the command (remote effectors report it
    /// as soon as the request is sent).
    Op(u64),
    /// The process-group id of the command (right after spawn locally, with the final response
    /// remotely).
    Pgid(Option<u32>),
}

/// Callback fired with [`Spawn`] events of a command.
pub type SpawnedFn<'a> = Box<dyn FnMut(Spawn) + Send + 'a>;

/// Message of the tool error returned when a tool needs a host and none is attached.
pub const NO_HOST_MESSAGE: &str = "no client is attached to run tools on your machine";

/// Message of the `Io` error a remote effector answers with when the client went away (or was
/// replaced) before answering. [`EffectError::Disconnected`] is made from it: the trait's `call`
/// returns an [`EffectResponse`], which has no variant for it.
pub const DISCONNECTED_MESSAGE: &str =
    "the client disconnected before the operation finished; it may or may not have been carried out";

/// The sandbox the daemon's own internal commands (`git rev-parse`, `git apply`) ask for in
/// `dir`: confined to the workspace with the network off when a guard sits in front of the hands
/// and the host can sandbox, so the guard allows them without bothering its user; otherwise
/// unconfined, as before.
pub fn internal_command_profile(effector: &dyn Effector, dir: &Path) -> (SandboxProfile, SandboxOpts) {
    let sandboxed = effector.is_remote()
        && effector
            .host()
            .is_some_and(|h| h.sandbox.bwrap_available);
    if sandboxed {
        (
            SandboxProfile::WorktreeRwNetDisabled,
            SandboxOpts {
                worktree_dir: Some(dir.to_string_lossy().into_owned()),
                ..SandboxOpts::default()
            },
        )
    } else {
        (SandboxProfile::HostFull, SandboxOpts::default())
    }
}

/// Prefix of the message of the [`SandboxError`] a denied command becomes (the permission layer
/// refused it, or the user declined), so a tool can say it was not run rather than failed.
pub const DENIED_PREFIX: &str = "denied: ";

/// The mind's hands: executes [`EffectRequest`]s on some host.
pub trait Effector: Send + Sync {
    /// Static description of the attached host; `None` when no host is attached.
    fn host(&self) -> Option<HostInfo>;

    /// Runs one operation. Dropping the returned future of a running `Exec` cancels it.
    fn call<'a>(&'a self, req: EffectRequest) -> EffectFuture<'a>;

    /// Whether the operations run behind a guard (golem's, or the local permission engine) that
    /// asks its user about anything unsandboxed. The daemon's own internal commands then ask for
    /// a sandbox instead of for the whole machine (see [`internal_command_profile`]).
    fn is_remote(&self) -> bool {
        false
    }

    /// Runs a command and reports its process-group id right after spawn, which the receipt code
    /// needs for `Planned { pgid }`. The default goes through [`Self::call`] and can only report
    /// the pgid once the command has finished (what a remote host returns); [`LocalEffector`]
    /// overrides it with the typed in-process runner. `cancel` firing stops the command.
    fn exec_observed<'a>(
        &'a self,
        spec: RunSpec,
        cancel: Option<watch::Receiver<bool>>,
        approval: Option<String>,
        mut on_spawned: SpawnedFn<'a>,
    ) -> EffectFuture<'a, Result<(CommandOutput, RunStatus), SandboxError>> {
        Box::pin(async move {
            let req = exec_request(&spec, approval);
            let call = self.call(req);
            let resp = match cancel {
                None => call.await,
                Some(mut rx) => {
                    tokio::select! {
                        resp = call => resp,
                        () = wait_for_cancel(&mut rx) => {
                            // Dropping `call` cancels the running command.
                            let out = CommandOutput {
                                pgid: None,
                                exit_code: None,
                                stdout: Vec::new(),
                                stderr: Vec::new(),
                                stdout_truncated: false,
                                stderr_truncated: false,
                                timed_out: false,
                                cancelled: true,
                            };
                            return Ok((out, RunStatus::Cancelled));
                        }
                    }
                }
            };
            exec_response_into_run(resp, &mut on_spawned)
        })
    }

    /// Resolves symlinks on the nearest existing ancestor of `path` and returns the canonical
    /// form, or `None` when it cannot be resolved. The tools use it to refuse symlinks that lead
    /// to credential paths; [`RemoteEffector`] answers it with `FsRealpath`. The default returns
    /// `None`.
    fn canonicalize_nearest<'a>(&'a self, _path: &'a str) -> EffectFuture<'a, Option<String>> {
        Box::pin(async { None })
    }

    /// The folders open besides the workspace (canonical path and mode), as far as the daemon
    /// knows: the permission engine's list for a local daemon, the list the client sent (and the
    /// answers to `FolderOpen`) for a client effector. Empty by default.
    fn opened_folders(&self) -> Vec<agd_proto::effect::FolderEntry> {
        Vec::new()
    }

    /// Tells the permission engine behind this effector what the user typed to the mind (the
    /// user's own typed text only), so a `folder_open` for a path in it needs no question. A
    /// client effector's engine lives on the client and keeps its own record; the default does
    /// nothing.
    fn note_user_text(&self, _text: &str) {}

    /// The permission mode in force for the workspace (`readonly`, `auto` or `dangerzone`), as
    /// far as the daemon knows: the engine's answer for a local daemon, `None` for a client
    /// effector (its engine lives on the client).
    fn workspace_mode(&self) -> Option<String> {
        None
    }
}

/// Converts the answer to an `Exec` request into what the receipt code works with, reporting
/// the pgid through `on_spawned`.
pub(crate) fn exec_response_into_run(
    resp: EffectResponse,
    on_spawned: &mut SpawnedFn<'_>,
) -> Result<(CommandOutput, RunStatus), SandboxError> {
    match resp {
        EffectResponse::Exec {
            exit_code,
            stdout,
            stderr,
            truncated,
            timed_out,
            cancelled,
            pgid,
        } => {
            on_spawned(Spawn::Pgid(pgid));
            let decode = |c: FileContent| c.to_bytes().unwrap_or_default();
            let out = CommandOutput {
                pgid,
                exit_code,
                stdout: decode(stdout),
                stderr: decode(stderr),
                stdout_truncated: truncated,
                stderr_truncated: false,
                timed_out,
                cancelled,
            };
            let status = if timed_out {
                RunStatus::TimedOut
            } else if cancelled {
                RunStatus::Cancelled
            } else {
                RunStatus::Exited { exit_code }
            };
            Ok((out, status))
        }
        EffectResponse::Error { code, message } => Err(match code {
            EffectErrorCode::SandboxUnavailable | EffectErrorCode::Unsupported => {
                SandboxError::InvalidConfig(message)
            }
            EffectErrorCode::Io if message == DISCONNECTED_MESSAGE => SandboxError::Os(message),
            EffectErrorCode::DeniedByGuard | EffectErrorCode::DeniedByUser => {
                SandboxError::Os(format!("{DENIED_PREFIX}{message}"))
            }
            _ => SandboxError::Io(std::io::Error::other(message)),
        }),
        other => Err(SandboxError::Os(format!(
            "unexpected response to exec: {other:?}"
        ))),
    }
}

impl<E: Effector + ?Sized> Effector for Arc<E> {
    fn host(&self) -> Option<HostInfo> {
        (**self).host()
    }
    fn call<'a>(&'a self, req: EffectRequest) -> EffectFuture<'a> {
        (**self).call(req)
    }
    fn is_remote(&self) -> bool {
        (**self).is_remote()
    }
    fn exec_observed<'a>(
        &'a self,
        spec: RunSpec,
        cancel: Option<watch::Receiver<bool>>,
        approval: Option<String>,
        on_spawned: SpawnedFn<'a>,
    ) -> EffectFuture<'a, Result<(CommandOutput, RunStatus), SandboxError>> {
        (**self).exec_observed(spec, cancel, approval, on_spawned)
    }
    fn canonicalize_nearest<'a>(&'a self, path: &'a str) -> EffectFuture<'a, Option<String>> {
        (**self).canonicalize_nearest(path)
    }
    fn opened_folders(&self) -> Vec<agd_proto::effect::FolderEntry> {
        (**self).opened_folders()
    }
    fn note_user_text(&self, text: &str) {
        (**self).note_user_text(text)
    }
    fn workspace_mode(&self) -> Option<String> {
        (**self).workspace_mode()
    }
}

async fn wait_for_cancel(rx: &mut watch::Receiver<bool>) {
    loop {
        if *rx.borrow() {
            return;
        }
        if rx.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

fn exec_request(spec: &RunSpec, approval: Option<String>) -> EffectRequest {
    let cmd = &spec.command;
    let mut argv = Vec::with_capacity(cmd.args.len() + 1);
    argv.push(cmd.program.clone());
    argv.extend(cmd.args.iter().cloned());
    EffectRequest::Exec {
        argv,
        cwd: cmd.cwd.to_string_lossy().into_owned(),
        stdin: spec.stdin.clone().map(FileContent::from_bytes),
        env: cmd
            .extra_env
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect(),
        timeout_ms: u64::try_from(spec.timeout.as_millis()).unwrap_or(u64::MAX),
        max_output_bytes: spec.max_output_bytes as u64,
        sandbox: cmd.profile,
        sandbox_opts: SandboxOpts {
            worktree_dir: cmd
                .worktree_dir
                .as_ref()
                .map(|p| p.to_string_lossy().into_owned()),
            home_dir: cmd
                .home_dir
                .as_ref()
                .map(|p| p.to_string_lossy().into_owned()),
            exempt_credential_paths: cmd
                .exempt_credential_paths
                .iter()
                .map(|p| p.to_string_lossy().into_owned())
                .collect(),
        },
        approval,
        secrets: spec.secrets.clone(),
    }
}

// ============================================================================
// Errors and typed results
// ============================================================================

/// Failure of an effect, as seen by tool code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EffectError {
    /// The host answered with an error.
    Host {
        code: EffectErrorCode,
        message: String,
    },
    /// No host is attached.
    NoHost,
    /// The client went away (or was replaced) before it answered.
    Disconnected,
    /// The host answered with a response of the wrong kind.
    Unexpected(String),
}

impl EffectError {
    pub fn is_not_found(&self) -> bool {
        matches!(
            self,
            Self::Host {
                code: EffectErrorCode::NotFound,
                ..
            }
        )
    }

    pub fn code(&self) -> Option<&EffectErrorCode> {
        match self {
            Self::Host { code, .. } => Some(code),
            _ => None,
        }
    }

    /// Drops the leading `"<path>: "` the host puts in front of I/O errors, so the text matches
    /// the plain I/O error the tools used to print.
    fn without_path(self, path: &str) -> Self {
        match self {
            Self::Host { code, message } => {
                let prefix = format!("{path}: ");
                let message = message
                    .strip_prefix(&prefix)
                    .map(str::to_string)
                    .unwrap_or(message);
                Self::Host { code, message }
            }
            other => other,
        }
    }
}

impl std::fmt::Display for EffectError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Host { message, .. } => f.write_str(message),
            Self::NoHost => f.write_str(NO_HOST_MESSAGE),
            Self::Disconnected => f.write_str(DISCONNECTED_MESSAGE),
            Self::Unexpected(what) => write!(f, "unexpected effect response: {what}"),
        }
    }
}

impl std::error::Error for EffectError {}

/// Result of [`EffectorExt::fs_stat`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatInfo {
    pub exists: bool,
    pub kind: FileKind,
    pub size: u64,
    pub mtime_ns: i128,
    pub is_symlink: bool,
}

impl StatInfo {
    pub fn is_file(&self) -> bool {
        self.exists && self.kind == FileKind::File
    }
    pub fn is_dir(&self) -> bool {
        self.exists && self.kind == FileKind::Dir
    }
}

/// Result of [`EffectorExt::fs_read`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileRead {
    pub bytes: Vec<u8>,
    /// blake3 hex of the whole file.
    pub hash: String,
    pub size: u64,
    pub mtime_ns: i128,
    pub truncated: bool,
}

/// Result of [`EffectorExt::fs_write`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileWritten {
    pub hash: String,
    pub size: u64,
    pub mtime_ns: i128,
}

/// Result of [`EffectorExt::search`]; hit paths are relative to the searched directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchResult {
    pub matches: Vec<SearchHit>,
    pub truncated: bool,
    pub used_ripgrep: bool,
}

/// Arguments of [`EffectorExt::exec`].
#[derive(Debug, Clone)]
pub struct ExecSpec {
    pub argv: Vec<String>,
    pub cwd: String,
    pub stdin: Option<Vec<u8>>,
    pub env: Vec<(String, String)>,
    pub timeout: Duration,
    pub max_output_bytes: u64,
    pub sandbox: SandboxProfile,
    pub sandbox_opts: SandboxOpts,
    /// Id of the user approval obtained for this command, if one was.
    pub approval: Option<String>,
    /// Names of secrets the command wants as environment variables.
    pub secrets: Vec<String>,
}

impl ExecSpec {
    pub fn new(argv: Vec<String>, cwd: impl Into<String>, sandbox: SandboxProfile) -> Self {
        Self {
            argv,
            cwd: cwd.into(),
            stdin: None,
            env: Vec::new(),
            timeout: Duration::from_secs(60),
            max_output_bytes: 1024 * 1024,
            sandbox,
            sandbox_opts: SandboxOpts::default(),
            approval: None,
            secrets: Vec::new(),
        }
    }
}

/// Result of [`EffectorExt::exec`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecResult {
    pub exit_code: Option<i32>,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub truncated: bool,
    pub timed_out: bool,
    pub cancelled: bool,
    pub pgid: Option<u32>,
}

/// Converts the wire mtime to the `u64` nanoseconds `FileFingerprint` uses (clamped at 0).
pub fn mtime_to_u64(mtime_ns: i128) -> u64 {
    u64::try_from(mtime_ns.max(0)).unwrap_or(u64::MAX)
}

fn into_error(resp: EffectResponse) -> EffectError {
    match resp {
        EffectResponse::Error { message, .. } if message == NO_HOST_MESSAGE => EffectError::NoHost,
        EffectResponse::Error {
            code: EffectErrorCode::Io,
            message,
        } if message == DISCONNECTED_MESSAGE => EffectError::Disconnected,
        EffectResponse::Error { code, message } => EffectError::Host { code, message },
        other => EffectError::Unexpected(format!("{other:?}")),
    }
}

/// Typed helpers over [`Effector::call`].
pub trait EffectorExt: Effector {
    fn fs_stat<'a>(&'a self, path: &'a str) -> EffectFuture<'a, Result<StatInfo, EffectError>> {
        Box::pin(async move {
            match self
                .call(EffectRequest::FsStat {
                    path: path.to_string(),
                })
                .await
            {
                EffectResponse::Stat {
                    exists,
                    kind,
                    size,
                    mtime_ns,
                    is_symlink,
                } => Ok(StatInfo {
                    exists,
                    kind,
                    size,
                    mtime_ns,
                    is_symlink,
                }),
                other => Err(into_error(other).without_path(path)),
            }
        })
    }

    /// Reads the whole file (the host never truncates below `u64::MAX`).
    fn fs_read<'a>(&'a self, path: &'a str) -> EffectFuture<'a, Result<FileRead, EffectError>> {
        Box::pin(async move {
            match self
                .call(EffectRequest::FsRead {
                    path: path.to_string(),
                    max_bytes: u64::MAX,
                    if_hash_differs: None,
                })
                .await
            {
                EffectResponse::Read {
                    content,
                    hash,
                    size,
                    mtime_ns,
                    truncated,
                } => {
                    let bytes = content
                        .to_bytes()
                        .map_err(|e| EffectError::Unexpected(format!("bad file content: {e}")))?;
                    Ok(FileRead {
                        bytes,
                        hash,
                        size,
                        mtime_ns,
                        truncated,
                    })
                }
                other => Err(into_error(other).without_path(path)),
            }
        })
    }

    fn fs_write<'a>(
        &'a self,
        path: &'a str,
        bytes: &'a [u8],
        create_dirs: bool,
        expect: WriteExpectation,
    ) -> EffectFuture<'a, Result<FileWritten, EffectError>> {
        self.fs_write_approved(path, bytes, create_dirs, expect, None)
    }

    /// [`Self::fs_write`] carrying the id of the user approval obtained for it, if any.
    fn fs_write_approved<'a>(
        &'a self,
        path: &'a str,
        bytes: &'a [u8],
        create_dirs: bool,
        expect: WriteExpectation,
        approval: Option<String>,
    ) -> EffectFuture<'a, Result<FileWritten, EffectError>> {
        Box::pin(async move {
            match self
                .call(EffectRequest::FsWrite {
                    path: path.to_string(),
                    content: FileContent::from_bytes(bytes.to_vec()),
                    create_dirs,
                    expect,
                    approval,
                })
                .await
            {
                EffectResponse::Written {
                    hash,
                    size,
                    mtime_ns,
                } => Ok(FileWritten {
                    hash,
                    size,
                    mtime_ns,
                }),
                other => Err(into_error(other).without_path(path)),
            }
        })
    }

    fn search<'a>(
        &'a self,
        dir: &'a str,
        pattern: &'a str,
        max_matches: usize,
    ) -> EffectFuture<'a, Result<SearchResult, EffectError>> {
        Box::pin(async move {
            match self
                .call(EffectRequest::Search {
                    dir: dir.to_string(),
                    pattern: pattern.to_string(),
                    max_matches: max_matches as u64,
                })
                .await
            {
                EffectResponse::Search {
                    matches,
                    truncated,
                    used_ripgrep,
                } => Ok(SearchResult {
                    matches,
                    truncated,
                    used_ripgrep,
                }),
                other => Err(into_error(other)),
            }
        })
    }

    fn exec<'a>(&'a self, spec: ExecSpec) -> EffectFuture<'a, Result<ExecResult, EffectError>> {
        Box::pin(async move {
            let req = EffectRequest::Exec {
                argv: spec.argv,
                cwd: spec.cwd,
                stdin: spec.stdin.map(FileContent::from_bytes),
                env: spec.env,
                timeout_ms: u64::try_from(spec.timeout.as_millis()).unwrap_or(u64::MAX),
                max_output_bytes: spec.max_output_bytes,
                sandbox: spec.sandbox,
                sandbox_opts: spec.sandbox_opts,
                approval: spec.approval,
                secrets: spec.secrets,
            };
            match self.call(req).await {
                EffectResponse::Exec {
                    exit_code,
                    stdout,
                    stderr,
                    truncated,
                    timed_out,
                    cancelled,
                    pgid,
                } => {
                    let decode = |c: FileContent| {
                        c.to_bytes()
                            .map_err(|e| EffectError::Unexpected(format!("bad output: {e}")))
                    };
                    Ok(ExecResult {
                        exit_code,
                        stdout: decode(stdout)?,
                        stderr: decode(stderr)?,
                        truncated,
                        timed_out,
                        cancelled,
                        pgid,
                    })
                }
                other => Err(into_error(other)),
            }
        })
    }

    fn cancel<'a>(&'a self, op_id: u64) -> EffectFuture<'a, Result<(), EffectError>> {
        Box::pin(async move {
            match self.call(EffectRequest::Cancel { op_id }).await {
                EffectResponse::Cancelled => Ok(()),
                other => Err(into_error(other)),
            }
        })
    }
}

impl<E: Effector + ?Sized> EffectorExt for E {}

// ============================================================================
// LocalEffector
// ============================================================================

/// Runs effects in-process through one shared [`Host`].
#[derive(Debug, Clone)]
pub struct LocalEffector {
    host: Arc<Host>,
    next_op: Arc<AtomicU64>,
}

impl LocalEffector {
    pub fn new(host: Arc<Host>) -> Self {
        Self {
            host,
            next_op: Arc::new(AtomicU64::new(1)),
        }
    }

    /// Probes sandbox capabilities once and roots the host at `workspace_root`.
    pub fn probe(workspace_root: impl AsRef<Path>) -> Self {
        Self::new(Arc::new(Host::probe(workspace_root)))
    }

    /// A host rooted at `workspace_root` with caller-supplied capabilities (no probing).
    pub fn with_capabilities(
        workspace_root: impl AsRef<Path>,
        capabilities: SandboxCapabilities,
    ) -> Self {
        Self::new(Arc::new(Host::with_capabilities(
            workspace_root,
            capabilities,
        )))
    }

    /// The shared host.
    pub fn shared_host(&self) -> &Arc<Host> {
        &self.host
    }
}

impl Effector for LocalEffector {
    fn host(&self) -> Option<HostInfo> {
        Some(self.host.info().clone())
    }

    fn call<'a>(&'a self, req: EffectRequest) -> EffectFuture<'a> {
        let op_id = self.next_op.fetch_add(1, Ordering::Relaxed);
        Box::pin(async move { self.host.execute(op_id, req).await })
    }

    fn exec_observed<'a>(
        &'a self,
        spec: RunSpec,
        cancel: Option<watch::Receiver<bool>>,
        _approval: Option<String>,
        mut on_spawned: SpawnedFn<'a>,
    ) -> EffectFuture<'a, Result<(CommandOutput, RunStatus), SandboxError>> {
        // The local host needs no approval id: the daemon's policy already decided.
        Box::pin(async move {
            self.host
                .run(spec, cancel, move |pgid| on_spawned(Spawn::Pgid(pgid)))
                .await
        })
    }

    fn canonicalize_nearest<'a>(&'a self, path: &'a str) -> EffectFuture<'a, Option<String>> {
        Box::pin(async move {
            let mut current = std::path::PathBuf::from(path);
            let mut tail: Vec<std::ffi::OsString> = Vec::new();
            loop {
                match tokio::fs::canonicalize(&current).await {
                    Ok(mut canon) => {
                        for seg in tail.into_iter().rev() {
                            canon.push(seg);
                        }
                        return Some(canon.to_string_lossy().into_owned());
                    }
                    Err(_) => {
                        let name = current.file_name()?.to_os_string();
                        tail.push(name);
                        if !current.pop() {
                            return None;
                        }
                    }
                }
            }
        })
    }
}

mod remote;
pub use remote::RemoteEffector;

mod guarded;
pub use guarded::{GuardedEffector, with_taint};

/// The effector of features that are not routed through a client yet (worktree subagents,
/// `preview_edit`, ...) in client-effector mode: no host, and every operation is refused, so
/// nothing reaches the daemon's own machine or the client by accident.
#[derive(Debug, Clone, Copy, Default)]
pub struct UnroutedEffector;

impl Effector for UnroutedEffector {
    fn host(&self) -> Option<HostInfo> {
        None
    }

    fn call<'a>(&'a self, _req: EffectRequest) -> EffectFuture<'a> {
        Box::pin(async {
            EffectResponse::Error {
                code: EffectErrorCode::Unsupported,
                message: "this feature is not available while tools run on a client machine"
                    .to_string(),
            }
        })
    }
}

#[cfg(test)]
pub(crate) mod testing;

#[cfg(test)]
mod e2e_tests;

#[cfg(test)]
mod guarded_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use agd_effector::SandboxCommandSpec;

    fn host_full_caps() -> SandboxCapabilities {
        SandboxCapabilities {
            bwrap_path: None,
            bwrap_available: false,
            bwrap_error: Some("test".to_string()),
            landlock_lsm_enabled: false,
            landlock_abi: None,
        }
    }

    #[tokio::test]
    async fn local_effector_typed_helpers_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let eff = LocalEffector::with_capabilities(dir.path(), host_full_caps());
        let path = dir.path().join("a/b.txt");
        let path = path.to_str().unwrap();

        let w = eff
            .fs_write(path, b"hello\n", true, WriteExpectation::Absent)
            .await
            .unwrap();
        let r = eff.fs_read(path).await.unwrap();
        assert_eq!(r.bytes, b"hello\n");
        assert_eq!(r.hash, w.hash);
        let missing = dir.path().join("nope");
        let err = eff.fs_read(missing.to_str().unwrap()).await.unwrap_err();
        assert!(err.is_not_found());
        assert!(
            err.to_string().starts_with("No such file"),
            "path prefix stripped: {err}"
        );
        assert!(eff.fs_stat(path).await.unwrap().is_file());
    }

    #[tokio::test]
    async fn dropping_a_running_exec_future_kills_the_process_group() {
        let dir = tempfile::tempdir().unwrap();
        let eff = LocalEffector::with_capabilities(dir.path(), host_full_caps());
        let pid_file = dir.path().join("pid");
        let script = format!("echo $$ > '{}'; sleep 30", pid_file.display());
        let spec = ExecSpec::new(
            vec!["/bin/sh".into(), "-c".into(), script],
            dir.path().to_string_lossy(),
            SandboxProfile::HostFull,
        );
        let fut = eff.exec(spec);
        let handle = tokio::time::timeout(Duration::from_millis(600), fut).await;
        assert!(handle.is_err(), "command should still be running");
        // `fut` was dropped by the timeout; the group must be gone (or a zombie awaiting reap).
        let pid: i32 = std::fs::read_to_string(&pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok();
        let alive = stat.is_some_and(|s| {
            s.rsplit(") ")
                .next()
                .and_then(|r| r.chars().next())
                .is_some_and(|state| state != 'Z')
        });
        assert!(!alive, "process {pid} survived the dropped exec future");
    }

    #[tokio::test]
    async fn default_exec_observed_goes_through_call() {
        let rec = testing::RecordingEffector::new(&[]);
        rec.set_exec_handler(|_, _| EffectResponse::Exec {
            exit_code: Some(0),
            stdout: FileContent::Utf8("out".into()),
            stderr: FileContent::Utf8(String::new()),
            truncated: false,
            timed_out: false,
            cancelled: false,
            pgid: Some(42),
        });
        let mut spec = SandboxCommandSpec::new("/bin/sh", "/ws", SandboxProfile::HostFull);
        spec.args = vec!["-c".into(), "x".into()];
        let run = RunSpec {
            command: spec,
            timeout: Duration::from_secs(1),
            max_output_bytes: 10,
            stdin: None,
            secrets: Vec::new(),
        };
        let mut seen = Vec::new();
        let (out, status) = rec
            .exec_observed(run, None, None, Box::new(|p| seen.push(p)))
            .await
            .unwrap();
        assert_eq!(out.stdout, b"out");
        assert_eq!(status, RunStatus::Exited { exit_code: Some(0) });
        assert_eq!(seen, vec![Spawn::Pgid(Some(42))]);
        assert!(matches!(
            rec.requests().as_slice(),
            [EffectRequest::Exec { argv, .. }] if argv == &["/bin/sh", "-c", "x"]
        ));
    }
}
