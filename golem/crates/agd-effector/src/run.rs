//! Bounded-output process run loop with timeout, cancellation and process-group kill.
//! Moved from `SandboxedRunner::run_with_receipt_cancellable`; receipts stay in `agd-runtime`.

use std::process::Stdio;
use std::time::Duration;

use agd_proto::effect::SandboxCapabilities;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::sync::watch;

use crate::sandbox::{Result, SandboxCommandSpec, build_sandboxed_command, kill_process_group};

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

/// How a run ended; lets callers derive receipts without re-deriving it from flags.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunStatus {
    /// The process exited (`exit_code` is `None` when killed by a signal).
    Exited {
        exit_code: Option<i32>,
    },
    /// `wait` itself failed; the group was killed.
    WaitError(String),
    TimedOut,
    Cancelled,
}

/// A command to run with bounded capture.
#[derive(Debug, Clone)]
pub struct RunSpec {
    pub command: SandboxCommandSpec,
    pub timeout: Duration,
    pub max_output_bytes: usize,
    pub stdin: Option<Vec<u8>>,
    /// Names of secrets the caller's permission layer injects as environment variables. The
    /// host itself never reads this (it has no secrets); it only travels with the command so an
    /// effector built on the permission engine can see it.
    pub secrets: Vec<String>,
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

/// Spawns `spec` in its own process group under `caps`, calls `on_spawned(pgid)` right after
/// spawn (before awaiting output), then enforces timeout, optional cancel and bounded capture.
/// Dropping the returned future kills the process group.
pub async fn run_command<F>(
    caps: &SandboxCapabilities,
    spec: RunSpec,
    mut cancel: Option<watch::Receiver<bool>>,
    mut on_spawned: F,
) -> Result<(CommandOutput, RunStatus)>
where
    F: FnMut(Option<u32>) + Send,
{
    let built = build_sandboxed_command(&spec.command, caps)?;

    let mut cmd = built.to_tokio_command();
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());
    if spec.stdin.is_some() {
        cmd.stdin(Stdio::piped());
    } else {
        cmd.stdin(Stdio::null());
    }

    let mut child = cmd.spawn()?;
    let pgid = child.id();
    let mut pgid_guard = PgidDropGuard(pgid);

    on_spawned(pgid);

    if let Some(stdin_bytes) = spec.stdin
        && let Some(mut stdin_pipe) = child.stdin.take()
    {
        tokio::spawn(async move {
            let _ = stdin_pipe.write_all(&stdin_bytes).await;
            let _ = stdin_pipe.shutdown().await;
        });
    }

    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let max_bytes = spec.max_output_bytes;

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
        let timeout_fut = tokio::time::sleep(spec.timeout);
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

    let (exit_code, timed_out, cancelled, status) = match outcome {
        Outcome::Exited(Ok(status)) => {
            pgid_guard.0 = None;
            let code = status.code();
            (code, false, false, RunStatus::Exited { exit_code: code })
        }
        Outcome::Exited(Err(err)) => {
            if let Some(id) = pgid_guard.0.take() {
                let _ = kill_process_group(id);
            }
            (None, false, false, RunStatus::WaitError(err.to_string()))
        }
        Outcome::TimedOut => {
            if let Some(id) = pgid_guard.0.take() {
                let _ = kill_process_group(id);
            }
            let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
            (None, true, false, RunStatus::TimedOut)
        }
        Outcome::Cancelled => {
            if let Some(id) = pgid_guard.0.take() {
                let _ = kill_process_group(id);
            }
            let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
            (None, false, true, RunStatus::Cancelled)
        }
    };

    let (stdout, stdout_truncated) = collect_stream_task(stdout_task, timed_out || cancelled).await;
    let (stderr, stderr_truncated) = collect_stream_task(stderr_task, timed_out || cancelled).await;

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
    Ok((output, status))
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
