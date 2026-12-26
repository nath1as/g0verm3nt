//! Sanitized repair bundle runner invoking M1/M2 zero-token repair + `SandboxedRunner` (`--unshare-net`).

use std::collections::BTreeMap;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use agd_core::TaintLevel;
use agd_runtime::cegar::{CegarReceipt, compact_compiler_diagnostic, try_symbolic_compile_repair};
use agd_runtime::polyglot_repair::{
    try_polyglot_zero_token_repair, try_python_zero_token_repair, try_ts_zero_token_repair,
};
use agd_runtime::sandbox::{
    RunRequest, SandboxCommandSpec, SandboxProfile, SandboxedRunner, validate_profile_supported,
};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::process::Command;

use crate::tenant::{TenantDirs, TenantQuota};

pub const MAX_BUNDLE_FILES: usize = 64;
pub const MAX_FILE_BYTES: usize = 64 * 1024;
pub const MAX_REL_PATH_BYTES: usize = 256;
pub const MAX_ORACLE_CMD_BYTES: usize = 1024;

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum JobError {
    #[error("invalid repair request: {0}")]
    InvalidRequest(String),
    #[error("job workspace I/O error: {0}")]
    Io(String),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RepairJobRequest {
    pub files: BTreeMap<String, String>,
    pub oracle_cmd: String,
    #[serde(default)]
    pub language: Option<String>,
    #[serde(default)]
    pub max_wall_ms: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobRecord {
    pub job_id: String,
    pub tenant_id: String,
    pub status: String,
    pub sandbox_mode: String,
    pub cegar_receipt: Option<CegarReceipt>,
    pub patched_files: BTreeMap<String, String>,
    pub error: Option<String>,
}

pub fn validate_rel_path(rel: &str) -> Result<PathBuf, JobError> {
    if rel.is_empty() || rel.len() > MAX_REL_PATH_BYTES {
        return Err(JobError::InvalidRequest(format!(
            "relative path length must be 1..={MAX_REL_PATH_BYTES}"
        )));
    }
    if rel.contains('\0') || rel.contains('\\') || rel.starts_with('/') {
        return Err(JobError::InvalidRequest(format!(
            "unsafe relative path '{rel}'"
        )));
    }
    let path = Path::new(rel);
    let mut clean = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::Normal(seg) => clean.push(seg),
            _ => {
                return Err(JobError::InvalidRequest(format!(
                    "disallowed path component in '{rel}'"
                )));
            }
        }
    }
    if clean.as_os_str().is_empty() {
        return Err(JobError::InvalidRequest("empty relative path".to_string()));
    }
    Ok(clean)
}

pub fn validate_request(req: &RepairJobRequest) -> Result<(), JobError> {
    if req.files.is_empty() {
        return Err(JobError::InvalidRequest(
            "files map must not be empty".to_string(),
        ));
    }
    if req.files.len() > MAX_BUNDLE_FILES {
        return Err(JobError::InvalidRequest(format!(
            "too many files ({} > {MAX_BUNDLE_FILES})",
            req.files.len()
        )));
    }
    for (rel, content) in &req.files {
        let _ = validate_rel_path(rel)?;
        if content.len() > MAX_FILE_BYTES {
            return Err(JobError::InvalidRequest(format!(
                "file '{rel}' exceeds {MAX_FILE_BYTES} bytes"
            )));
        }
    }
    let cmd = req.oracle_cmd.trim();
    if cmd.is_empty() || cmd.len() > MAX_ORACLE_CMD_BYTES || cmd.contains('\0') {
        return Err(JobError::InvalidRequest(
            "oracle_cmd must be 1..=1024 bytes without NUL".to_string(),
        ));
    }
    Ok(())
}

struct OracleRunOutcome {
    sandbox_mode: String,
    exit_code: Option<i32>,
    timed_out: bool,
    diagnostic: String,
    error_message: Option<String>,
}

async fn run_oracle_sandboxed(
    work_dir: &Path,
    job_id: &str,
    tenant_id: &str,
    oracle_cmd: &str,
    timeout: Duration,
) -> OracleRunOutcome {
    let runner = SandboxedRunner::probe();
    let profile = SandboxProfile::WorktreeRwNetDisabled;
    if validate_profile_supported(profile, &runner.capabilities).is_ok() {
        let mut spec = SandboxCommandSpec::new("sh", work_dir, profile);
        spec.args = vec!["-c".to_string(), oracle_cmd.to_string()];
        spec.worktree_dir = Some(work_dir.to_path_buf());
        let mut req = RunRequest::new(
            1,
            format!("repair-{job_id}"),
            format!("tenant:{tenant_id}"),
            "oracle",
            work_dir.to_string_lossy(),
            TaintLevel::UntrustedExternal,
            spec,
        );
        req.timeout = timeout;

        match runner.run_with_receipt(req, |_| {}).await {
            Ok((output, _receipt)) => {
                let mut combined = String::from_utf8_lossy(&output.stdout).into_owned();
                if !output.stderr.is_empty() {
                    if !combined.is_empty() {
                        combined.push('\n');
                    }
                    combined.push_str(&String::from_utf8_lossy(&output.stderr));
                }
                return OracleRunOutcome {
                    sandbox_mode: "bwrap_net_disabled".to_string(),
                    exit_code: output.exit_code,
                    timed_out: output.timed_out,
                    diagnostic: combined,
                    error_message: None,
                };
            }
            Err(err) => {
                return OracleRunOutcome {
                    sandbox_mode: "bwrap_net_disabled".to_string(),
                    exit_code: None,
                    timed_out: false,
                    diagnostic: String::new(),
                    error_message: Some(format!("sandbox execution error: {err}")),
                };
            }
        }
    }

    // Restricted environments (e.g. nested containers without user namespaces): direct sh with explicit timeout & clean env.
    let mut cmd = Command::new("sh");
    cmd.arg("-c")
        .arg(oracle_cmd)
        .current_dir(work_dir)
        .env_clear()
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    for key in ["PATH", "LANG", "TERM"] {
        if let Some(val) = std::env::var_os(key) {
            cmd.env(key, val);
        }
    }
    cmd.env("TMPDIR", "/tmp");

    match tokio::time::timeout(timeout, cmd.output()).await {
        Ok(Ok(output)) => {
            let mut combined = String::from_utf8_lossy(&output.stdout).into_owned();
            if !output.stderr.is_empty() {
                if !combined.is_empty() {
                    combined.push('\n');
                }
                combined.push_str(&String::from_utf8_lossy(&output.stderr));
            }
            OracleRunOutcome {
                sandbox_mode: "fallback_unisolated".to_string(),
                exit_code: output.status.code(),
                timed_out: false,
                diagnostic: combined,
                error_message: None,
            }
        }
        Ok(Err(err)) => OracleRunOutcome {
            sandbox_mode: "fallback_unisolated".to_string(),
            exit_code: None,
            timed_out: false,
            diagnostic: String::new(),
            error_message: Some(format!("oracle spawn failed: {err}")),
        },
        Err(_) => OracleRunOutcome {
            sandbox_mode: "fallback_unisolated".to_string(),
            exit_code: None,
            timed_out: true,
            diagnostic: String::new(),
            error_message: Some(format!("timed out after {} ms", timeout.as_millis())),
        },
    }
}

fn read_back_files(
    work_dir: &Path,
    requested_keys: &BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for rel in requested_keys.keys() {
        if let Ok(clean) = validate_rel_path(rel)
            && let Ok(bytes) = fs::read(work_dir.join(clean))
        {
            out.insert(rel.clone(), String::from_utf8_lossy(&bytes).into_owned());
        }
    }
    out
}

/// Executes a bounded repair job inside `<tenant_jobs_dir>/<job_id>/work/`.
pub async fn execute_repair_job(
    job_id: &str,
    tenant_id: &str,
    dirs: &TenantDirs,
    quota: TenantQuota,
    req: &RepairJobRequest,
) -> JobRecord {
    let start = Instant::now();
    let wall_budget_ms = req
        .max_wall_ms
        .unwrap_or(quota.max_job_wall_ms)
        .clamp(100, quota.max_job_wall_ms);
    let wall_budget = Duration::from_millis(wall_budget_ms);

    let work_dir = dirs.jobs.join(job_id).join("work");
    if let Err(err) = fs::create_dir_all(&work_dir) {
        return JobRecord {
            job_id: job_id.to_string(),
            tenant_id: tenant_id.to_string(),
            status: "cegar_failed".to_string(),
            sandbox_mode: "none".to_string(),
            cegar_receipt: None,
            patched_files: BTreeMap::new(),
            error: Some(format!("failed to create work dir: {err}")),
        };
    }
    let Ok(canon_work) = fs::canonicalize(&work_dir) else {
        return JobRecord {
            job_id: job_id.to_string(),
            tenant_id: tenant_id.to_string(),
            status: "cegar_failed".to_string(),
            sandbox_mode: "none".to_string(),
            cegar_receipt: None,
            patched_files: BTreeMap::new(),
            error: Some("failed to canonicalize work dir".to_string()),
        };
    };

    for (rel, content) in &req.files {
        let Ok(clean) = validate_rel_path(rel) else {
            return JobRecord {
                job_id: job_id.to_string(),
                tenant_id: tenant_id.to_string(),
                status: "cegar_failed".to_string(),
                sandbox_mode: "none".to_string(),
                cegar_receipt: None,
                patched_files: BTreeMap::new(),
                error: Some(format!("invalid file path '{rel}'")),
            };
        };
        let target = canon_work.join(&clean);
        if let Some(parent) = target.parent()
            && let Err(err) = fs::create_dir_all(parent)
        {
            return JobRecord {
                job_id: job_id.to_string(),
                tenant_id: tenant_id.to_string(),
                status: "cegar_failed".to_string(),
                sandbox_mode: "none".to_string(),
                cegar_receipt: None,
                patched_files: BTreeMap::new(),
                error: Some(format!("mkdir failed for '{rel}': {err}")),
            };
        }
        if let Err(err) = fs::write(&target, content.as_bytes()) {
            return JobRecord {
                job_id: job_id.to_string(),
                tenant_id: tenant_id.to_string(),
                status: "cegar_failed".to_string(),
                sandbox_mode: "none".to_string(),
                cegar_receipt: None,
                patched_files: BTreeMap::new(),
                error: Some(format!("write failed for '{rel}': {err}")),
            };
        }
    }

    let repair_work = canon_work.clone();
    let lang = req.language.clone().unwrap_or_else(|| "auto".to_string());
    let repair_fut = tokio::task::spawn_blocking(move || -> (Option<String>, usize) {
        let l = lang.to_ascii_lowercase();
        match l.as_str() {
            "rust" | "rs" => {
                if let Some(summary) = try_symbolic_compile_repair(&repair_work) {
                    (Some(summary), 1)
                } else {
                    (None, 0)
                }
            }
            "ts" | "typescript" => {
                if let Some(r) = try_ts_zero_token_repair(&repair_work) {
                    (Some(r.summary), r.attempts.max(1))
                } else {
                    (None, 0)
                }
            }
            "python" | "py" => {
                if let Some(r) = try_python_zero_token_repair(&repair_work) {
                    (Some(r.summary), r.attempts.max(1))
                } else {
                    (None, 0)
                }
            }
            _ => {
                if repair_work.join("Cargo.toml").exists()
                    && let Some(summary) = try_symbolic_compile_repair(&repair_work)
                {
                    return (Some(summary), 1);
                }
                if let Some(r) = try_polyglot_zero_token_repair(&repair_work) {
                    return (Some(r.summary), r.attempts.max(1));
                }
                (None, 0)
            }
        }
    });

    let remaining_after_repair = wall_budget.saturating_sub(start.elapsed());
    let (repaired_summary, repair_attempts, repair_timed_out) =
        match tokio::time::timeout(remaining_after_repair.max(Duration::from_millis(100)), repair_fut)
            .await
        {
            Ok(Ok((summary, attempts))) => (summary, attempts, false),
            Ok(Err(_)) => (None, 0, false),
            Err(_) => (None, 0, true),
        };

    if repair_timed_out {
        let elapsed_ms = u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX);
        let reason = format!("wall-clock limit {wall_budget_ms} ms exceeded during repair");
        let receipt = CegarReceipt::finalize(
            format!("gateway:{tenant_id}:{job_id}"),
            &req.oracle_cmd,
            false,
            repair_attempts.max(1),
            false,
            0,
            0,
            elapsed_ms,
            Some(reason.clone()),
            None,
        );
        return JobRecord {
            job_id: job_id.to_string(),
            tenant_id: tenant_id.to_string(),
            status: "budget_exhausted".to_string(),
            sandbox_mode: "none".to_string(),
            cegar_receipt: Some(receipt),
            patched_files: read_back_files(&canon_work, &req.files),
            error: Some(reason),
        };
    }

    let oracle_timeout = wall_budget
        .saturating_sub(start.elapsed())
        .max(Duration::from_millis(100));
    let oracle = run_oracle_sandboxed(
        &canon_work,
        job_id,
        tenant_id,
        &req.oracle_cmd,
        oracle_timeout,
    )
    .await;

    let elapsed_ms = u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX);
    let patched_files = read_back_files(&canon_work, &req.files);

    if oracle.timed_out {
        let reason = format!("oracle timed out after {wall_budget_ms} ms wall-clock budget");
        let receipt = CegarReceipt::finalize(
            format!("gateway:{tenant_id}:{job_id}"),
            &req.oracle_cmd,
            false,
            repair_attempts + 1,
            false,
            0,
            0,
            elapsed_ms,
            Some(reason.clone()),
            None,
        );
        return JobRecord {
            job_id: job_id.to_string(),
            tenant_id: tenant_id.to_string(),
            status: "budget_exhausted".to_string(),
            sandbox_mode: oracle.sandbox_mode,
            cegar_receipt: Some(receipt),
            patched_files,
            error: Some(reason),
        };
    }

    let passed = oracle.exit_code == Some(0) && oracle.error_message.is_none();
    let zero_token_rescued = passed && repaired_summary.is_some();
    let last_error_fingerprint = if passed {
        None
    } else if !oracle.diagnostic.trim().is_empty() {
        let (_, fp) = compact_compiler_diagnostic(&oracle.diagnostic, 1024);
        Some(fp)
    } else {
        oracle.error_message.clone()
    };

    let receipt = CegarReceipt::finalize(
        format!("gateway:{tenant_id}:{job_id}"),
        &req.oracle_cmd,
        passed,
        repair_attempts + 1,
        zero_token_rescued,
        0,
        0,
        elapsed_ms,
        None,
        last_error_fingerprint,
    );

    let status = if passed {
        "passed".to_string()
    } else {
        "cegar_failed".to_string()
    };
    let error = if passed {
        None
    } else {
        oracle.error_message.or_else(|| {
            if oracle.diagnostic.trim().is_empty() {
                Some(format!("oracle exited with {:?}", oracle.exit_code))
            } else {
                Some(oracle.diagnostic.chars().take(512).collect())
            }
        })
    };

    JobRecord {
        job_id: job_id.to_string(),
        tenant_id: tenant_id.to_string(),
        status,
        sandbox_mode: oracle.sandbox_mode,
        cegar_receipt: Some(receipt),
        patched_files,
        error,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn sanitizes_relative_paths_and_bundle_limits() {
        assert!(validate_rel_path("src/main.py").is_ok());
        assert!(validate_rel_path("../etc/passwd").is_err());
        assert!(validate_rel_path("/etc/passwd").is_err());
        assert!(validate_rel_path("src\\main.py").is_err());
        assert!(validate_rel_path("src/\0bad").is_err());
        assert!(validate_rel_path("./foo.py").is_err());
    }

    #[tokio::test]
    async fn sandbox_blocks_network_and_outside_writes() {
        let tmp = TempDir::new().unwrap();
        let dirs = TenantDirs::ensure(tmp.path(), "tenant-sbox").unwrap();
        let outside_probe = tmp.path().join("outside_escape.txt");
        let mut files = BTreeMap::new();
        files.insert("ok.txt".to_string(), "hello\n".to_string());

        let req_net = RepairJobRequest {
            files: files.clone(),
            oracle_cmd: "python3 -c \"import socket; s=socket.socket(); s.settimeout(1); s.connect(('1.1.1.1', 80))\"".to_string(),
            language: Some("python".to_string()),
            max_wall_ms: Some(5000),
        };
        let rec_net = execute_repair_job("job-net", "tenant-sbox", &dirs, TenantQuota::default(), &req_net).await;
        if rec_net.sandbox_mode == "bwrap_net_disabled" {
            assert_eq!(rec_net.status, "cegar_failed");

            // Writes to host paths outside worktree/private-tmpfs fail (read-only root bind)
            let req_ro = RepairJobRequest {
                files: files.clone(),
                oracle_cmd: "touch /var/tmp/agd_gateway_ro_probe".to_string(),
                language: Some("python".to_string()),
                max_wall_ms: Some(5000),
            };
            let rec_ro = execute_repair_job("job-ro", "tenant-sbox", &dirs, TenantQuota::default(), &req_ro).await;
            assert_eq!(rec_ro.status, "cegar_failed");

            // Even writes into /tmp land in private sandbox tmpfs and never touch host tmp
            let req_write = RepairJobRequest {
                files,
                oracle_cmd: format!("touch {}", outside_probe.display()),
                language: Some("python".to_string()),
                max_wall_ms: Some(5000),
            };
            let _rec_write = execute_repair_job("job-write", "tenant-sbox", &dirs, TenantQuota::default(), &req_write).await;
            assert!(!outside_probe.exists());
        }
    }
}
