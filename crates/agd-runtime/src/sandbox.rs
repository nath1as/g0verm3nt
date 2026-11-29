//! Fail-closed Linux sandboxing (`bwrap` / Landlock), clean child environments,
//! `PR_SET_CHILD_SUBREAPER` + PGID process-group tracking, and durable action receipts.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use agd_core::policy::SandboxProfile;
use agd_core::schema::{ActionReceipt, ReceiptStatus, TaintLevel};
use thiserror::Error;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;
use tokio::sync::watch;

/// Maximum bytes captured per stream when callers use [`SandboxedRunner::DEFAULT_MAX_OUTPUT_BYTES`].
const DEFAULT_MAX_OUTPUT_BYTES: usize = 1024 * 1024;

/// `LANDLOCK_CREATE_RULESET_VERSION` flag from `<linux/landlock.h>`.
const LANDLOCK_CREATE_RULESET_VERSION: libc::c_uint = 1;

/// Sensitive home-relative directories hidden via `--tmpfs` inside sandboxes.
const SENSITIVE_HOME_DIRS: &[&str] = &[
    ".ssh",
    ".gnupg",
    ".aws",
    ".kube",
    ".docker",
    ".config/gcloud",
    ".mozilla",
    ".config/chromium",
    ".config/google-chrome",
];

/// Sensitive home-relative files hidden via `--ro-bind /dev/null` inside sandboxes.
const SENSITIVE_HOME_FILES: &[&str] = &[".netrc", ".git-credentials"];

/// Allowlisted environment variables inherited from the parent process when present.
const ENV_ALLOWLIST: &[&str] = &["PATH", "LANG", "TERM"];

/// Unified error type for `agd-runtime::sandbox`.
#[derive(Debug, Error)]
pub enum SandboxError {
    #[error("sandbox profile '{profile}' unsupported on this host: {reason}")]
    UnsupportedSandbox {
        profile: SandboxProfile,
        reason: String,
    },
    #[error("invalid sandbox configuration: {0}")]
    InvalidConfig(String),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("os error: {0}")]
    Os(String),
}

pub type Result<T> = std::result::Result<T, SandboxError>;

/// Host Linux sandboxing capabilities discovered at daemon startup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SandboxCapabilities {
    pub bwrap_path: Option<PathBuf>,
    pub bwrap_available: bool,
    pub bwrap_error: Option<String>,
    pub landlock_lsm_enabled: bool,
    pub landlock_abi: Option<u32>,
}

/// Probes `bwrap` (including an unprivileged namespace smoke test) and Landlock ABI support.
pub fn probe_sandbox_capabilities() -> SandboxCapabilities {
    let bwrap_path = find_executable_in_path("bwrap");
    let (bwrap_available, bwrap_error) = match &bwrap_path {
        Some(path) => probe_bwrap_smoke(path),
        None => (
            false,
            Some("bubblewrap ('bwrap') binary not found on PATH".to_string()),
        ),
    };

    let landlock_lsm_enabled = check_landlock_lsm_active();
    let landlock_abi = if landlock_lsm_enabled {
        probe_landlock_abi()
    } else {
        None
    };

    SandboxCapabilities {
        bwrap_path,
        bwrap_available,
        bwrap_error,
        landlock_lsm_enabled,
        landlock_abi,
    }
}

fn probe_bwrap_smoke(bwrap_path: &Path) -> (bool, Option<String>) {
    let mut cmd = std::process::Command::new(bwrap_path);
    cmd.env_clear();
    if let Some(path) = std::env::var_os("PATH") {
        cmd.env("PATH", path);
    }
    cmd.args(["--ro-bind", "/", "/", "--", "true"]);

    match cmd.output() {
        Ok(out) if out.status.success() => (true, None),
        Ok(out) => {
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
            let detail = if stderr.is_empty() {
                format!("bwrap smoke test exited with status {}", out.status)
            } else {
                format!(
                    "bwrap smoke test failed (status {}): {stderr}",
                    out.status
                )
            };
            (false, Some(detail))
        }
        Err(err) => (
            false,
            Some(format!("failed to execute bwrap smoke test: {err}")),
        ),
    }
}

fn check_landlock_lsm_active() -> bool {
    match std::fs::read_to_string("/sys/kernel/security/lsm") {
        Ok(contents) => contents
            .split(',')
            .map(str::trim)
            .any(|lsm| lsm == "landlock"),
        // If securityfs is unreadable inside a container, fall back to querying the syscall.
        Err(_) => probe_landlock_abi().is_some(),
    }
}

#[allow(unsafe_code)]
fn probe_landlock_abi() -> Option<u32> {
    // SAFETY: Calling `landlock_create_ruleset(NULL, 0, LANDLOCK_CREATE_RULESET_VERSION)`
    // queries the kernel's Landlock ABI version without dereferencing any pointer.
    let rc = unsafe {
        libc::syscall(
            libc::SYS_landlock_create_ruleset,
            std::ptr::null::<libc::c_void>(),
            0_usize,
            LANDLOCK_CREATE_RULESET_VERSION,
        )
    };
    if rc > 0 {
        u32::try_from(rc).ok()
    } else {
        None
    }
}

/// Fail-closed enforcement: non-`HostFull` profiles MUST be rejected when `bwrap` is unavailable.
pub fn validate_profile_supported(
    profile: SandboxProfile,
    caps: &SandboxCapabilities,
) -> Result<()> {
    match profile {
        SandboxProfile::HostFull => Ok(()),
        SandboxProfile::ReadOnly
        | SandboxProfile::WorktreeRwNetDisabled
        | SandboxProfile::NetDisabled => {
            if caps.bwrap_available {
                Ok(())
            } else {
                let reason = caps.bwrap_error.clone().unwrap_or_else(|| {
                    "bubblewrap (bwrap) unavailable or user namespaces restricted".to_string()
                });
                Err(SandboxError::UnsupportedSandbox { profile, reason })
            }
        }
    }
}

/// Specification for building a sanitized, optionally sandboxed child command.
#[derive(Debug, Clone)]
pub struct SandboxCommandSpec {
    pub program: String,
    pub args: Vec<String>,
    pub cwd: PathBuf,
    pub profile: SandboxProfile,
    /// Writable directory bound into the sandbox for [`SandboxProfile::WorktreeRwNetDisabled`].
    pub worktree_dir: Option<PathBuf>,
    /// Explicit environment variables injected on top of the allowlisted clean environment.
    pub extra_env: BTreeMap<String, String>,
    /// Home-relative or absolute credential paths explicitly exempted from hiding.
    pub exempt_credential_paths: Vec<PathBuf>,
    /// Optional override for `HOME` when resolving sensitive credential paths.
    pub home_dir: Option<PathBuf>,
    /// Optional override for the `bwrap` binary path.
    pub bwrap_path: Option<PathBuf>,
}

impl SandboxCommandSpec {
    pub fn new(
        program: impl Into<String>,
        cwd: impl Into<PathBuf>,
        profile: SandboxProfile,
    ) -> Self {
        Self {
            program: program.into(),
            args: Vec::new(),
            cwd: cwd.into(),
            profile,
            worktree_dir: None,
            extra_env: BTreeMap::new(),
            exempt_credential_paths: Vec::new(),
            home_dir: None,
            bwrap_path: None,
        }
    }
}

/// Fully resolved command + sanitized environment ready to spawn with `env_clear()` and `process_group(0)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuiltCommand {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub cwd: PathBuf,
    pub env: BTreeMap<String, String>,
    pub profile: SandboxProfile,
}

impl BuiltCommand {
    /// Materializes a [`tokio::process::Command`] with `env_clear()`, strict allowlisted env,
    /// and a dedicated process group (`process_group(0)`).
    pub fn to_tokio_command(&self) -> Command {
        let mut cmd = Command::new(&self.program);
        cmd.args(&self.args);
        cmd.current_dir(&self.cwd);
        cmd.env_clear();
        cmd.envs(&self.env);
        cmd.process_group(0);
        cmd
    }
}

/// Builds a sanitized [`BuiltCommand`], enforcing fail-closed capability checks and credential hiding.
pub fn build_sandboxed_command(
    spec: &SandboxCommandSpec,
    caps: &SandboxCapabilities,
) -> Result<BuiltCommand> {
    if spec.program.trim().is_empty() {
        return Err(SandboxError::InvalidConfig(
            "program name must not be empty".to_string(),
        ));
    }

    validate_profile_supported(spec.profile, caps)?;

    let env = build_clean_env(&spec.extra_env, spec.profile != SandboxProfile::HostFull);

    if spec.profile == SandboxProfile::HostFull {
        return Ok(BuiltCommand {
            program: PathBuf::from(&spec.program),
            args: spec.args.clone(),
            cwd: spec.cwd.clone(),
            env,
            profile: spec.profile,
        });
    }

    let bwrap_program = spec
        .bwrap_path
        .clone()
        .or_else(|| caps.bwrap_path.clone())
        .unwrap_or_else(|| PathBuf::from("bwrap"));

    let mut args = vec![
        "--die-with-parent".to_string(),
        "--new-session".to_string(),
        "--ro-bind".to_string(),
        "/".to_string(),
        "/".to_string(),
        "--dev".to_string(),
        "/dev".to_string(),
        "--proc".to_string(),
        "/proc".to_string(),
        "--tmpfs".to_string(),
        "/tmp".to_string(),
    ];

    let home = spec
        .home_dir
        .clone()
        .or_else(|| std::env::var_os("HOME").map(PathBuf::from));

    if let Some(home_dir) = home {
        append_credential_hiding_args(&mut args, &home_dir, &spec.exempt_credential_paths);
    }

    match spec.profile {
        SandboxProfile::ReadOnly => {}
        SandboxProfile::NetDisabled => {
            args.push("--unshare-net".to_string());
        }
        SandboxProfile::WorktreeRwNetDisabled => {
            let rw_dir = spec.worktree_dir.as_deref().ok_or_else(|| {
                SandboxError::InvalidConfig(
                    "worktree_rw_net_disabled profile requires worktree_dir".to_string(),
                )
            })?;
            let rw_str = rw_dir.to_string_lossy().into_owned();
            args.push("--bind".to_string());
            args.push(rw_str.clone());
            args.push(rw_str);
            args.push("--unshare-net".to_string());
        }
        SandboxProfile::HostFull => unreachable!("handled above"),
    }

    args.push("--chdir".to_string());
    args.push(spec.cwd.to_string_lossy().into_owned());
    args.push("--".to_string());
    args.push(spec.program.clone());
    args.extend(spec.args.iter().cloned());

    Ok(BuiltCommand {
        program: bwrap_program,
        args,
        cwd: spec.cwd.clone(),
        env,
        profile: spec.profile,
    })
}

fn build_clean_env(
    extra_env: &BTreeMap<String, String>,
    isolated: bool,
) -> BTreeMap<String, String> {
    let parent_vars = ENV_ALLOWLIST
        .iter()
        .filter_map(|&key| std::env::var_os(key).map(|val| (key.to_string(), val.to_string_lossy().into_owned())));
    build_clean_env_from(parent_vars, extra_env, isolated)
}

fn build_clean_env_from<I>(
    parent_vars: I,
    extra_env: &BTreeMap<String, String>,
    isolated: bool,
) -> BTreeMap<String, String>
where
    I: IntoIterator<Item = (String, String)>,
{
    let mut env = BTreeMap::new();
    for (key, val) in parent_vars {
        if ENV_ALLOWLIST.contains(&key.as_str()) {
            env.insert(key, val);
        }
    }
    for (k, v) in extra_env {
        env.insert(k.clone(), v.clone());
    }
    if isolated {
        env.insert("TMPDIR".to_string(), "/tmp".to_string());
    }
    env
}

fn append_credential_hiding_args(
    args: &mut Vec<String>,
    home_dir: &Path,
    exempt_paths: &[PathBuf],
) {
    for rel in SENSITIVE_HOME_DIRS {
        let candidate = home_dir.join(rel);
        if is_exempt(&candidate, exempt_paths) || !path_exists_no_follow(&candidate) {
            continue;
        }
        let target = candidate.to_string_lossy().into_owned();
        if candidate.is_dir() {
            args.push("--tmpfs".to_string());
            args.push(target);
        } else {
            args.push("--ro-bind".to_string());
            args.push("/dev/null".to_string());
            args.push(target);
        }
    }

    for rel in SENSITIVE_HOME_FILES {
        let candidate = home_dir.join(rel);
        if is_exempt(&candidate, exempt_paths) || !path_exists_no_follow(&candidate) {
            continue;
        }
        let target = candidate.to_string_lossy().into_owned();
        if candidate.is_dir() {
            args.push("--tmpfs".to_string());
            args.push(target);
        } else {
            args.push("--ro-bind".to_string());
            args.push("/dev/null".to_string());
            args.push(target);
        }
    }
}

fn path_exists_no_follow(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok()
}

fn is_exempt(candidate: &Path, exempt_paths: &[PathBuf]) -> bool {
    let canon_candidate = std::fs::canonicalize(candidate).ok();
    exempt_paths.iter().any(|exempt| {
        if candidate == exempt || candidate.starts_with(exempt) {
            return true;
        }
        match (&canon_candidate, std::fs::canonicalize(exempt).ok()) {
            (Some(c), Some(e)) => c == &e || c.starts_with(&e),
            _ => false,
        }
    })
}

/// Marks the calling process (e.g. `agathodaemond`) as a child subreaper so orphaned
/// descendant processes reparent here instead of PID 1.
#[allow(unsafe_code)]
pub fn enable_child_subreaper() -> Result<()> {
    // SAFETY: `PR_SET_CHILD_SUBREAPER` takes a scalar integer flag (`1`) and
    // zeroed trailing arguments; no pointers are passed or dereferenced.
    let rc = unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) };
    if rc == 0 {
        Ok(())
    } else {
        Err(SandboxError::Io(std::io::Error::last_os_error()))
    }
}

/// Sends `SIGKILL` to an entire process group (`-pgid`).
///
/// Treats `ESRCH` (group already exited) as `Ok(())` so timeout/cancellation races stay idempotent.
#[allow(unsafe_code)]
pub fn kill_process_group(pgid: u32) -> Result<()> {
    if pgid == 0 {
        return Err(SandboxError::InvalidConfig(
            "refusing to signal process group 0 (caller's own group)".to_string(),
        ));
    }
    let pid_t = libc::pid_t::try_from(pgid)
        .map_err(|_| SandboxError::InvalidConfig(format!("invalid pgid {pgid}")))?;

    // SAFETY: Sending `SIGKILL` to a validated positive PGID negated (`-pid_t`)
    // has no memory safety preconditions.
    let rc = unsafe { libc::kill(-pid_t, libc::SIGKILL) };
    if rc == 0 {
        return Ok(());
    }
    let err = std::io::Error::last_os_error();
    if err.raw_os_error() == Some(libc::ESRCH) {
        return Ok(());
    }
    Err(SandboxError::Io(err))
}

/// Input request for [`SandboxedRunner::run_with_receipt`].
#[derive(Debug, Clone)]
pub struct RunRequest {
    pub receipt_seq: u64,
    pub tool_call_id: String,
    pub principal: String,
    pub tool: String,
    pub target: String,
    pub taint: TaintLevel,
    pub command: SandboxCommandSpec,
    pub timeout: Duration,
    pub max_output_bytes: usize,
    pub stdin: Option<Vec<u8>>,
}

impl RunRequest {
    pub fn new(
        receipt_seq: u64,
        tool_call_id: impl Into<String>,
        principal: impl Into<String>,
        tool: impl Into<String>,
        target: impl Into<String>,
        taint: TaintLevel,
        command: SandboxCommandSpec,
    ) -> Self {
        Self {
            receipt_seq,
            tool_call_id: tool_call_id.into(),
            principal: principal.into(),
            tool: tool.into(),
            target: target.into(),
            taint,
            command,
            timeout: Duration::from_secs(60),
            max_output_bytes: DEFAULT_MAX_OUTPUT_BYTES,
            stdin: None,
        }
    }
}

/// Captured bounded output and execution status from a sandboxed process run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandOutput {
    pub pgid: Option<u32>,
    pub exit_code: Option<i32>,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub stdout_truncated: bool,
    pub stderr_truncated: bool,
    pub timed_out: bool,
    pub cancelled: bool,
}

/// Guard ensuring a spawned child process group is killed if the awaiting future is dropped.
struct PgidDropGuard(Option<u32>);

impl Drop for PgidDropGuard {
    fn drop(&mut self) {
        if let Some(pgid) = self.0.take() {
            let _ = kill_process_group(pgid);
        }
    }
}

/// Executes commands under validated sandbox profiles with PGID tracking and durable receipts.
#[derive(Debug, Clone)]
pub struct SandboxedRunner {
    pub capabilities: SandboxCapabilities,
}

impl SandboxedRunner {
    pub const DEFAULT_MAX_OUTPUT_BYTES: usize = DEFAULT_MAX_OUTPUT_BYTES;

    pub fn new(capabilities: SandboxCapabilities) -> Self {
        Self { capabilities }
    }

    pub fn probe() -> Self {
        Self::new(probe_sandbox_capabilities())
    }

    /// Spawns the command in its own PGID, emits a `Planned { pgid }` [`ActionReceipt`]
    /// before awaiting completion, enforces timeout + bounded output capture, and returns
    /// the final `(CommandOutput, ActionReceipt)`.
    pub async fn run_with_receipt<F>(
        &self,
        req: RunRequest,
        on_planned: F,
    ) -> Result<(CommandOutput, ActionReceipt)>
    where
        F: FnMut(ActionReceipt) + Send,
    {
        self.run_with_receipt_cancellable(req, None, on_planned)
            .await
    }

    /// Like [`Self::run_with_receipt`], also accepting an optional `cancel` watch channel
    /// (firing when `*cancel.borrow()` becomes `true`).
    pub async fn run_with_receipt_cancellable<F>(
        &self,
        req: RunRequest,
        mut cancel: Option<watch::Receiver<bool>>,
        mut on_planned: F,
    ) -> Result<(CommandOutput, ActionReceipt)>
    where
        F: FnMut(ActionReceipt) + Send,
    {
        let built = build_sandboxed_command(&req.command, &self.capabilities)?;

        let mut cmd = built.to_tokio_command();
        cmd.stdout(Stdio::piped());
        cmd.stderr(Stdio::piped());
        if req.stdin.is_some() {
            cmd.stdin(Stdio::piped());
        } else {
            cmd.stdin(Stdio::null());
        }

        let mut child = cmd.spawn()?;
        let pgid = child.id();
        let mut pgid_guard = PgidDropGuard(pgid);

        // Persist/emit Planned receipt immediately upon spawn, before awaiting any output.
        let planned_receipt = ActionReceipt {
            seq: req.receipt_seq,
            tool_call_id: req.tool_call_id.clone(),
            principal: req.principal.clone(),
            tool: req.tool.clone(),
            target: req.target.clone(),
            taint: req.taint,
            status: ReceiptStatus::Planned { pgid },
            timestamp_ms: now_millis(),
        };
        on_planned(planned_receipt);

        if let Some(stdin_bytes) = req.stdin
            && let Some(mut stdin_pipe) = child.stdin.take()
        {
            tokio::spawn(async move {
                let _ = stdin_pipe.write_all(&stdin_bytes).await;
                let _ = stdin_pipe.shutdown().await;
            });
        }

        let stdout_pipe = child.stdout.take();
        let stderr_pipe = child.stderr.take();
        let max_bytes = req.max_output_bytes;

        let stdout_task = tokio::spawn(async move {
            match stdout_pipe {
                Some(pipe) => read_bounded(pipe, max_bytes).await,
                None => Ok((Vec::new(), false)),
            }
        });
        let stderr_task = tokio::spawn(async move {
            match stderr_pipe {
                Some(pipe) => read_bounded(pipe, max_bytes).await,
                None => Ok((Vec::new(), false)),
            }
        });

        enum Outcome {
            Exited(std::io::Result<std::process::ExitStatus>),
            TimedOut,
            Cancelled,
        }

        let outcome = {
            let wait_fut = child.wait();
            let timeout_fut = tokio::time::sleep(req.timeout);
            tokio::pin!(wait_fut);
            tokio::pin!(timeout_fut);

            if let Some(rx) = cancel.as_mut() {
                if *rx.borrow() {
                    Outcome::Cancelled
                } else {
                    tokio::select! {
                        res = &mut wait_fut => Outcome::Exited(res),
                        _ = &mut timeout_fut => Outcome::TimedOut,
                        _ = wait_for_cancel(rx) => Outcome::Cancelled,
                    }
                }
            } else {
                tokio::select! {
                    res = &mut wait_fut => Outcome::Exited(res),
                    _ = &mut timeout_fut => Outcome::TimedOut,
                }
            }
        };

        let (exit_code, timed_out, cancelled, final_status) = match outcome {
            Outcome::Exited(Ok(status)) => {
                pgid_guard.0 = None;
                let code = status.code();
                (code, false, false, ReceiptStatus::Observed { exit_code: code })
            }
            Outcome::Exited(Err(err)) => {
                if let Some(id) = pgid_guard.0.take() {
                    let _ = kill_process_group(id);
                }
                (
                    None,
                    false,
                    false,
                    ReceiptStatus::Indeterminate {
                        reason: format!("wait error: {err}"),
                    },
                )
            }
            Outcome::TimedOut => {
                if let Some(id) = pgid_guard.0.take() {
                    let _ = kill_process_group(id);
                }
                let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
                (
                    None,
                    true,
                    false,
                    ReceiptStatus::Indeterminate {
                        reason: format!("timed out after {} ms", req.timeout.as_millis()),
                    },
                )
            }
            Outcome::Cancelled => {
                if let Some(id) = pgid_guard.0.take() {
                    let _ = kill_process_group(id);
                }
                let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
                (
                    None,
                    false,
                    true,
                    ReceiptStatus::Indeterminate {
                        reason: "cancelled".to_string(),
                    },
                )
            }
        };

        let (stdout, stdout_truncated) =
            collect_stream_task(stdout_task, timed_out || cancelled).await;
        let (stderr, stderr_truncated) =
            collect_stream_task(stderr_task, timed_out || cancelled).await;

        let output = CommandOutput {
            pgid,
            exit_code,
            stdout,
            stderr,
            stdout_truncated,
            stderr_truncated,
            timed_out,
            cancelled,
        };

        let final_receipt = ActionReceipt {
            seq: req.receipt_seq,
            tool_call_id: req.tool_call_id,
            principal: req.principal,
            tool: req.tool,
            target: req.target,
            taint: req.taint,
            status: final_status,
            timestamp_ms: now_millis(),
        };

        Ok((output, final_receipt))
    }
}

async fn wait_for_cancel(rx: &mut watch::Receiver<bool>) {
    loop {
        if *rx.borrow() {
            return;
        }
        if rx.changed().await.is_err() {
            // Sender dropped without cancelling; pend indefinitely until child or timeout finishes.
            std::future::pending::<()>().await;
        }
    }
}

async fn collect_stream_task(
    mut handle: tokio::task::JoinHandle<std::io::Result<(Vec<u8>, bool)>>,
    killed: bool,
) -> (Vec<u8>, bool) {
    if killed {
        match tokio::time::timeout(Duration::from_millis(250), &mut handle).await {
            Ok(Ok(Ok(res))) => return res,
            Ok(_) => return (Vec::new(), false),
            Err(_) => {
                handle.abort();
                return (Vec::new(), false);
            }
        }
    }

    match handle.await {
        Ok(Ok(res)) => res,
        _ => (Vec::new(), false),
    }
}

async fn read_bounded<R: AsyncRead + Unpin>(
    mut reader: R,
    max_bytes: usize,
) -> std::io::Result<(Vec<u8>, bool)> {
    let mut buf = Vec::new();
    let mut truncated = false;
    let mut chunk = [0_u8; 8192];

    loop {
        let n = reader.read(&mut chunk).await?;
        if n == 0 {
            break;
        }
        if buf.len() < max_bytes {
            let remaining = max_bytes - buf.len();
            let take = remaining.min(n);
            buf.extend_from_slice(&chunk[..take]);
            if take < n {
                truncated = true;
            }
        } else {
            truncated = true;
        }
    }

    Ok((buf, truncated))
}

fn find_executable_in_path(binary: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(binary);
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
    }
    None
}

fn is_executable_file(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    match std::fs::metadata(path) {
        Ok(meta) => meta.is_file() && (meta.permissions().mode() & 0o111 != 0),
        Err(_) => false,
    }
}

fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    fn mock_caps(bwrap_available: bool) -> SandboxCapabilities {
        SandboxCapabilities {
            bwrap_path: Some(PathBuf::from("/usr/bin/bwrap")),
            bwrap_available,
            bwrap_error: if bwrap_available {
                None
            } else {
                Some("userns disabled by AppArmor".to_string())
            },
            landlock_lsm_enabled: false,
            landlock_abi: None,
        }
    }

    #[tokio::test]
    async fn env_clear_strips_sensitive_parent_vars() {
        let mut extra = BTreeMap::new();
        extra.insert("AGD_ALLOWED_TEST".to_string(), "ok".to_string());
        let cleaned = build_clean_env_from(
            [
                ("PATH".to_string(), "/usr/bin".to_string()),
                ("ANTHROPIC_API_KEY".to_string(), "sk-ant-fake-secret".to_string()),
                ("OPENAI_API_KEY".to_string(), "sk-fake-secret".to_string()),
                ("HOME".to_string(), "/home/tester".to_string()),
            ],
            &extra,
            false,
        );
        assert!(!cleaned.contains_key("ANTHROPIC_API_KEY"));
        assert!(!cleaned.contains_key("OPENAI_API_KEY"));
        assert!(!cleaned.contains_key("HOME"));
        assert_eq!(cleaned.get("PATH").map(String::as_str), Some("/usr/bin"));
        assert_eq!(
            cleaned.get("AGD_ALLOWED_TEST").map(String::as_str),
            Some("ok")
        );

        let runner = SandboxedRunner::new(mock_caps(false));
        let cwd = std::env::current_dir().unwrap();
        let mut env_spec = SandboxCommandSpec::new("env", &cwd, SandboxProfile::HostFull);
        env_spec
            .extra_env
            .insert("AGD_ALLOWED_TEST".to_string(), "ok".to_string());
        let req = RunRequest::new(
            1,
            "tc-env",
            "continuum",
            "bash",
            "env",
            TaintLevel::TrustedUser,
            env_spec,
        );
        let (out, receipt) = runner.run_with_receipt(req, |_| {}).await.unwrap();
        assert_eq!(
            receipt.status,
            ReceiptStatus::Observed { exit_code: Some(0) }
        );
        let stdout_str = String::from_utf8_lossy(&out.stdout);
        let keys: Vec<&str> = stdout_str
            .lines()
            .filter_map(|l| l.split_once('=').map(|(k, _)| k))
            .collect();
        assert!(keys.contains(&"AGD_ALLOWED_TEST"));
        for k in keys {
            assert!(
                matches!(k, "PATH" | "LANG" | "TERM" | "AGD_ALLOWED_TEST"),
                "unexpected env key leaked to child: {k}"
            );
        }
    }

    #[test]
    fn fail_closed_rejects_worktree_rw_when_bwrap_unavailable() {
        let caps = mock_caps(false);
        assert!(validate_profile_supported(SandboxProfile::HostFull, &caps).is_ok());

        for profile in [
            SandboxProfile::ReadOnly,
            SandboxProfile::WorktreeRwNetDisabled,
            SandboxProfile::NetDisabled,
        ] {
            let err = validate_profile_supported(profile, &caps).unwrap_err();
            assert!(
                matches!(err, SandboxError::UnsupportedSandbox { profile: p, .. } if p == profile),
                "expected UnsupportedSandbox for {profile:?}, got {err:?}"
            );
        }

        let mut spec =
            SandboxCommandSpec::new("echo", "/tmp", SandboxProfile::WorktreeRwNetDisabled);
        spec.worktree_dir = Some(PathBuf::from("/tmp"));
        let err = build_sandboxed_command(&spec, &caps).unwrap_err();
        assert!(matches!(
            err,
            SandboxError::UnsupportedSandbox {
                profile: SandboxProfile::WorktreeRwNetDisabled,
                ..
            }
        ));
    }

    #[test]
    fn bwrap_argv_construction_includes_unshare_net_rw_bind_and_credential_hiding() {
        let tmp_home = tempfile::tempdir().unwrap();
        let ssh_dir = tmp_home.path().join(".ssh");
        let aws_dir = tmp_home.path().join(".aws");
        let kube_dir = tmp_home.path().join(".kube");
        let netrc_file = tmp_home.path().join(".netrc");
        let worktree = tempfile::tempdir().unwrap();

        std::fs::create_dir_all(&ssh_dir).unwrap();
        std::fs::create_dir_all(&aws_dir).unwrap();
        std::fs::create_dir_all(&kube_dir).unwrap();
        std::fs::write(&netrc_file, "machine example.com").unwrap();

        let caps = mock_caps(true);
        let mut spec = SandboxCommandSpec::new(
            "cargo",
            worktree.path(),
            SandboxProfile::WorktreeRwNetDisabled,
        );
        spec.args = vec!["test".to_string()];
        spec.worktree_dir = Some(worktree.path().to_path_buf());
        spec.home_dir = Some(tmp_home.path().to_path_buf());
        spec.exempt_credential_paths = vec![kube_dir.clone()];
        spec.extra_env
            .insert("TMPDIR".to_string(), "/host/unsafe/tmp".to_string());

        let built = build_sandboxed_command(&spec, &caps).unwrap();
        assert_eq!(built.program, PathBuf::from("/usr/bin/bwrap"));
        assert_eq!(built.env.get("TMPDIR").map(String::as_str), Some("/tmp"));

        let args = &built.args;
        assert!(args.contains(&"--die-with-parent".to_string()));
        assert!(args.contains(&"--new-session".to_string()));
        assert!(args.contains(&"--unshare-net".to_string()));

        // Verify RW worktree bind pair.
        let wt_str = worktree.path().to_string_lossy().into_owned();
        let has_rw_bind = args
            .windows(3)
            .any(|w| w[0] == "--bind" && w[1] == wt_str && w[2] == wt_str);
        assert!(has_rw_bind, "missing --bind for worktree in {args:?}");

        // Verify `.ssh` and `.aws` directories hidden via `--tmpfs`.
        let ssh_str = ssh_dir.to_string_lossy().into_owned();
        let aws_str = aws_dir.to_string_lossy().into_owned();
        assert!(args.windows(2).any(|w| w[0] == "--tmpfs" && w[1] == ssh_str));
        assert!(args.windows(2).any(|w| w[0] == "--tmpfs" && w[1] == aws_str));

        // Verify `.netrc` file hidden via `--ro-bind /dev/null`.
        let netrc_str = netrc_file.to_string_lossy().into_owned();
        assert!(
            args.windows(3)
                .any(|w| w[0] == "--ro-bind" && w[1] == "/dev/null" && w[2] == netrc_str)
        );

        // Verify exempted `.kube` is NOT hidden.
        let kube_str = kube_dir.to_string_lossy().into_owned();
        assert!(!args.contains(&kube_str));

        // Verify `-- cargo test` tail.
        let sep_idx = args.iter().position(|a| a == "--").unwrap();
        assert_eq!(&args[sep_idx + 1..], &["cargo", "test"]);
    }

    #[tokio::test]
    async fn timeout_kills_entire_pgid_process_tree_and_emits_planned_then_indeterminate() {
        let _ = enable_child_subreaper();
        let runner = SandboxedRunner::new(mock_caps(false));
        let cwd = std::env::current_dir().unwrap();
        let pid_file = tempfile::NamedTempFile::new().unwrap();
        let pid_path = pid_file.path().to_path_buf();

        let mut spec = SandboxCommandSpec::new("sh", &cwd, SandboxProfile::HostFull);
        spec.args = vec![
            "-c".to_string(),
            format!(
                "sleep 30 & child=$!; echo $child > '{}'; wait",
                pid_path.display()
            ),
        ];

        let mut req = RunRequest::new(
            7,
            "tc-timeout",
            "continuum",
            "bash",
            "sleep-tree",
            TaintLevel::TrustedUser,
            spec,
        );
        req.timeout = Duration::from_millis(250);

        let mut planned_events = Vec::new();
        let start = Instant::now();
        let (out, final_receipt) = runner
            .run_with_receipt(req, |r| planned_events.push(r))
            .await
            .unwrap();
        let elapsed = start.elapsed();

        assert!(
            elapsed < Duration::from_secs(5),
            "timeout kill took too long: {elapsed:?}"
        );
        assert!(out.timed_out);
        assert!(!out.cancelled);
        assert_eq!(out.exit_code, None);
        assert!(out.pgid.is_some());

        assert_eq!(planned_events.len(), 1);
        assert_eq!(
            planned_events[0].status,
            ReceiptStatus::Planned { pgid: out.pgid }
        );
        assert!(matches!(
            final_receipt.status,
            ReceiptStatus::Indeterminate { ref reason } if reason.contains("timed out")
        ));

        // Verify background `sleep 30` descendant is also gone (reaped via PGID kill).
        if let Ok(raw_pid) = std::fs::read_to_string(&pid_path)
            && let Ok(bg_pid) = raw_pid.trim().parse::<i32>()
        {
            tokio::time::sleep(Duration::from_millis(50)).await;
            let proc_stat = PathBuf::from(format!("/proc/{bg_pid}/stat"));
            if let Ok(stat) = std::fs::read_to_string(&proc_stat) {
                // If not yet reaped by PID 1/subreaper, state must at least be zombie ('Z').
                let state = stat.rsplit(") ").next().and_then(|s| s.chars().next());
                assert_eq!(
                    state,
                    Some('Z'),
                    "background child {bg_pid} still alive after PGID kill: {stat}"
                );
            }
        }
    }

    #[tokio::test]
    async fn planned_to_observed_receipt_lifecycle_and_bounded_capture() {
        let runner = SandboxedRunner::new(mock_caps(false));
        let cwd = std::env::current_dir().unwrap();

        let mut spec = SandboxCommandSpec::new("sh", &cwd, SandboxProfile::HostFull);
        spec.args = vec![
            "-c".to_string(),
            "printf 'hello-world-1234567890'; exit 3".to_string(),
        ];

        let mut req = RunRequest::new(
            42,
            "tc-obs",
            "subagent:coder",
            "bash",
            "echo",
            TaintLevel::LocalRepo,
            spec,
        );
        req.max_output_bytes = 5;

        let mut planned = Vec::new();
        let (out, final_receipt) = runner
            .run_with_receipt(req, |r| planned.push(r))
            .await
            .unwrap();

        assert_eq!(planned.len(), 1);
        assert_eq!(planned[0].seq, 42);
        assert!(matches!(
            planned[0].status,
            ReceiptStatus::Planned { pgid: Some(_) }
        ));

        assert_eq!(out.exit_code, Some(3));
        assert_eq!(out.stdout, b"hello");
        assert!(out.stdout_truncated);
        assert!(!out.timed_out);
        assert_eq!(
            final_receipt.status,
            ReceiptStatus::Observed { exit_code: Some(3) }
        );
    }

    #[test]
    fn probe_sandbox_capabilities_runs_cleanly() {
        let caps = probe_sandbox_capabilities();
        if !caps.bwrap_available {
            assert!(caps.bwrap_error.is_some());
        }
    }
}
