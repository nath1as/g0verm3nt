//! Durable action receipts around sandboxed command runs. The process machinery
//! (capability probing, `bwrap`/Landlock, clean environments, process groups, bounded
//! capture) lives in `agd-effector`; this module re-exports it and wraps runs in
//! `Planned`/`Observed`/`Indeterminate` receipts.

use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use agd_core::schema::{ActionReceipt, ReceiptStatus, TaintLevel};
use tokio::sync::watch;

pub use agd_core::policy::SandboxProfile;
pub use agd_effector::{
    BuiltCommand, CommandOutput, Result, SandboxCommandSpec, SandboxError,
    build_sandboxed_command, enable_child_subreaper, kill_process_group,
    probe_sandbox_capabilities, validate_profile_supported,
};
pub use agd_proto::effect::SandboxCapabilities;
use agd_effector::{Host, RunSpec, RunStatus};

use crate::effector::{Effector, LocalEffector, Spawn};

/// Maximum bytes captured per stream when callers use [`SandboxedRunner::DEFAULT_MAX_OUTPUT_BYTES`].
const DEFAULT_MAX_OUTPUT_BYTES: usize = 1024 * 1024;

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
    /// Id of the user approval obtained for this command, passed on to the host.
    pub approval: Option<String>,
    /// Names of secrets the command wants as environment variables (the host's permission
    /// engine decides and injects them).
    pub secrets: Vec<String>,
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
            approval: None,
            secrets: Vec::new(),
        }
    }
}

/// Executes commands under validated sandbox profiles with PGID tracking and durable receipts.
///
/// Holds one shared [`Host`] (built once, never per command).
#[derive(Debug, Clone)]
pub struct SandboxedRunner {
    pub capabilities: SandboxCapabilities,
    effector: Arc<dyn Effector>,
    host: Option<Arc<Host>>,
}

impl SandboxedRunner {
    pub const DEFAULT_MAX_OUTPUT_BYTES: usize = DEFAULT_MAX_OUTPUT_BYTES;

    pub fn new(capabilities: SandboxCapabilities) -> Self {
        let host = Arc::new(Host::with_capabilities(".", capabilities.clone()));
        Self::from_host_with(capabilities, host)
    }

    fn from_host_with(capabilities: SandboxCapabilities, host: Arc<Host>) -> Self {
        Self {
            capabilities,
            effector: Arc::new(LocalEffector::new(Arc::clone(&host))),
            host: Some(host),
        }
    }

    /// A runner that cannot run anything (no host, every sandbox unavailable): what features
    /// that are not routed through a client effector get in client-effector mode. Builds no
    /// [`Host`].
    pub fn unrouted() -> Self {
        Self {
            capabilities: SandboxCapabilities {
                bwrap_path: None,
                bwrap_available: false,
                bwrap_error: Some("no local host in client-effector mode".to_string()),
                landlock_lsm_enabled: false,
                landlock_abi: None,
            },
            effector: Arc::new(crate::effector::UnroutedEffector),
            host: None,
        }
    }

    pub fn probe() -> Self {
        Self::from_host(Arc::new(Host::probe(".")))
    }

    /// Reuses an existing shared [`Host`] (and its probed capabilities).
    pub fn from_host(host: Arc<Host>) -> Self {
        Self::from_host_with(host.info().sandbox.clone(), host)
    }

    /// The shared host commands run on (`None` for an [`Self::unrouted`] runner).
    pub fn host(&self) -> Option<&Arc<Host>> {
        self.host.as_ref()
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
        cancel: Option<watch::Receiver<bool>>,
        on_planned: F,
    ) -> Result<(CommandOutput, ActionReceipt)>
    where
        F: FnMut(ActionReceipt) + Send,
    {
        run_with_receipt_on(&*self.effector, req, cancel, on_planned).await
    }
}

/// Runs `req` through `effector` and wraps it in `Planned` / `Observed` / `Indeterminate`
/// receipts. `on_planned` fires with the `Planned { pgid }` receipt right after spawn when the
/// effector reports the pgid at spawn ([`LocalEffector`]); other effectors report it when the
/// command finishes.
pub async fn run_with_receipt_on<F>(
    effector: &dyn Effector,
    req: RunRequest,
    cancel: Option<watch::Receiver<bool>>,
    mut on_planned: F,
) -> Result<(CommandOutput, ActionReceipt)>
where
    F: FnMut(ActionReceipt) + Send,
{
    let timeout = req.timeout;
    let run = RunSpec {
        command: req.command,
        timeout,
        max_output_bytes: req.max_output_bytes,
        stdin: req.stdin,
        secrets: req.secrets,
    };

    // Persist/emit Planned receipt immediately upon spawn, before awaiting any output.
    let (seq, tool_call_id, principal, tool, target, taint) = (
        req.receipt_seq,
        req.tool_call_id,
        req.principal,
        req.tool,
        req.target,
        req.taint,
    );
    let receipt = move |status: ReceiptStatus| ActionReceipt {
        seq,
        tool_call_id: tool_call_id.clone(),
        principal: principal.clone(),
        tool: tool.clone(),
        target: target.clone(),
        taint,
        status,
        timestamp_ms: now_millis(),
    };

    // A remote effector reports the op id when it sends the request and the pgid with the
    // response; a local one reports the pgid right after spawn.
    let mut op_id: Option<u64> = None;
    let (output, status) = effector
        .exec_observed(
            run,
            cancel,
            req.approval,
            Box::new(|event| match event {
                Spawn::Op(id) => {
                    op_id = Some(id);
                    on_planned(receipt(ReceiptStatus::Planned { pgid: None, op_id }));
                }
                Spawn::Pgid(pgid) => on_planned(receipt(ReceiptStatus::Planned { pgid, op_id })),
            }),
        )
        .await?;

    let final_status = match status {
        RunStatus::Exited { exit_code } => ReceiptStatus::Observed { exit_code },
        RunStatus::WaitError(err) => ReceiptStatus::Indeterminate {
            reason: format!("wait error: {err}"),
        },
        RunStatus::TimedOut => ReceiptStatus::Indeterminate {
            reason: format!("timed out after {} ms", timeout.as_millis()),
        },
        RunStatus::Cancelled => ReceiptStatus::Indeterminate {
            reason: "cancelled".to_string(),
        },
    };
    Ok((output, receipt(final_status)))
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
    use std::path::PathBuf;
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
            ReceiptStatus::Planned { pgid: out.pgid, op_id: None }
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
            ReceiptStatus::Planned { pgid: Some(_), .. }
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
}
