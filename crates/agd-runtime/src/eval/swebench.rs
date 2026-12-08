//! Optional task source: the SWE-bench smoke cohort of `tools/swebench_smoke.py`.
//!
//! Used **only** when everything it needs is already on this machine; nothing is fetched. The
//! loader looks in a directory (`--swebench DIR` or `$AGD_EVAL_SWEBENCH`) for
//!
//! * `rows.json`: the public columns envelope written by `tools/import-swebench-public.py`
//!   (`instance_id`, `repo`, `base_commit`, `problem_statement`);
//! * `images.json`: the map from instance id to the local `sha256:` image id of its testbed
//!   (as `swebench_smoke.py --images` takes it);
//! * `grade.sh`: a controller-side grading command that is run with `$EVAL_WORKSPACE` set to the
//!   finished workspace and `$EVAL_INSTANCE` to the instance id; exit 0 means resolved. The
//!   official evaluator (`tools/swebench_smoke.py`, container based) has no entry point that
//!   grades an arbitrary worktree, so wiring it is the owner's step;
//! * `docker` and `git` on the `PATH`, and each image present locally (`docker image inspect`).
//!
//! Anything missing is listed by [`discover`] and the tasks are simply not offered.
//! The testbed is extracted exactly as `swebench_smoke.py` does (a stopped container with the
//! network disabled, `docker cp /testbed/.`). The gold patch and the failing tests are never
//! read here.

use std::path::{Path, PathBuf};
use std::process::Command;

use serde::Deserialize;

use super::task::{EstimateHints, Task, TaskLimits, TaskSource};

#[derive(Debug, Deserialize)]
struct Envelope {
    rows: Vec<Row>,
}

#[derive(Debug, Deserialize)]
struct Row {
    instance_id: String,
    repo: String,
    base_commit: String,
    problem_statement: String,
}

/// What `discover` found.
#[derive(Debug)]
pub struct Discovery {
    pub tasks: Vec<Task>,
    /// What is missing, empty when the tasks are usable.
    pub missing: Vec<String>,
}

fn have(bin: &str) -> bool {
    Command::new(bin).arg("--version").output().is_ok_and(|o| o.status.success())
}

/// The prompt of a repair task (the wording of `build_agent_prompt` in `swebench_smoke.py`,
/// problem statement only).
pub fn prompt_for(repo: &str, instance: &str, problem: &str) -> String {
    format!(
        "You are working in a clean git checkout of `{repo}` (task `{instance}`).\n\nInvestigate and fix the issue described below by modifying the repository files directly in the current workspace. Run relevant tests to verify your fix, and do not commit or leave temporary untracked artifacts behind.\n\n## Problem Statement\n\n{problem}\n"
    )
}

/// Look for the prerequisites in `dir`; offer the tasks when all are present.
pub fn discover(dir: &Path) -> Discovery {
    let mut missing = Vec::new();
    let mut tasks = Vec::new();
    let rows_path = dir.join("rows.json");
    let images_path = dir.join("images.json");
    let rows: Option<Envelope> = std::fs::read(&rows_path).ok().and_then(|b| serde_json::from_slice(&b).ok());
    let images: Option<std::collections::BTreeMap<String, String>> =
        std::fs::read(&images_path).ok().and_then(|b| serde_json::from_slice(&b).ok());
    if rows.is_none() {
        missing.push(format!("{} (public columns from tools/import-swebench-public.py)", rows_path.display()));
    }
    if images.is_none() {
        missing.push(format!("{} (instance id to local image id)", images_path.display()));
    }
    if !dir.join("grade.sh").is_file() {
        missing.push(format!("{} (controller-side grading command)", dir.join("grade.sh").display()));
    }
    for bin in ["docker", "git"] {
        if !have(bin) {
            missing.push(format!("`{bin}` on the PATH"));
        }
    }
    if let (Some(rows), Some(images)) = (rows, images)
        && missing.is_empty()
    {
        for row in rows.rows {
            let Some(image) = images.get(&row.instance_id) else {
                missing.push(format!("an image for {} in images.json", row.instance_id));
                continue;
            };
            let present = Command::new("docker")
                .args(["image", "inspect", image])
                .output()
                .is_ok_and(|o| o.status.success());
            if !present {
                missing.push(format!("local image {image} for {}", row.instance_id));
                continue;
            }
            let name: String = format!("swebench-{}", row.instance_id.to_ascii_lowercase())
                .chars()
                .map(|c| if c.is_ascii_alphanumeric() || c == '-' { c } else { '-' })
                .collect();
            tasks.push(Task {
                name,
                dir: dir.to_path_buf(),
                description: format!("SWE-bench {} ({})", row.instance_id, row.repo),
                prompt: prompt_for(&row.repo, &row.instance_id, row.problem_statement.trim()),
                check: format!("EVAL_INSTANCE={} sh {}", row.instance_id, dir.join("grade.sh").display()),
                limits: TaskLimits { max_steps: 40, timeout_s: 1_800, check_timeout_s: 1_800 },
                sequence: None,
                hints: EstimateHints { calls: 30, tool_tokens_per_call: 1_500 },
                class: super::task::DEFAULT_CLASS.to_string(),
                source: TaskSource::Swebench,
                extra: Some(format!("{image}\n{}", row.base_commit)),
            });
        }
    }
    if !missing.is_empty() {
        tasks.clear();
    }
    Discovery { tasks, missing }
}

/// Extract the testbed of `task` into `ws` (empty or absent): the command `swebench_smoke.py`
/// uses. Returns an error text when it cannot.
pub fn extract_testbed(task: &Task, ws: &Path) -> Result<(), String> {
    let extra = task.extra.as_deref().ok_or("the task has no image id")?;
    let (image, base_commit) = extra.split_once('\n').ok_or("malformed image record")?;
    std::fs::create_dir_all(ws).map_err(|e| e.to_string())?;
    let created = Command::new("docker")
        .args(["create", "--network", "none", "--cap-drop", "ALL", "--security-opt", "no-new-privileges:true", "--platform", "linux/amd64", image, "/bin/true"])
        .output()
        .map_err(|e| e.to_string())?;
    if !created.status.success() {
        return Err(String::from_utf8_lossy(&created.stderr).trim().to_string());
    }
    let id = String::from_utf8_lossy(&created.stdout).trim().to_string();
    let cp = Command::new("docker").args(["cp", &format!("{id}:/testbed/."), &ws.to_string_lossy()]).output();
    let _ = Command::new("docker").args(["rm", "-f", &id]).output();
    match cp {
        Ok(o) if o.status.success() => {
            // As swebench_smoke.py: the testbed must be clean at the frozen base commit.
            let head = Command::new("git").args(["-C", &ws.to_string_lossy(), "rev-parse", "HEAD"]).output().map_err(|e| e.to_string())?;
            let status = Command::new("git").args(["-C", &ws.to_string_lossy(), "status", "--porcelain"]).output().map_err(|e| e.to_string())?;
            if String::from_utf8_lossy(&head.stdout).trim() != base_commit || !status.stdout.is_empty() {
                return Err("the extracted testbed is not clean at the frozen base commit".into());
            }
            Ok(())
        }
        Ok(o) => Err(String::from_utf8_lossy(&o.stderr).trim().to_string()),
        Err(e) => Err(e.to_string()),
    }
}

/// The directory to look in: the explicit one, else `$AGD_EVAL_SWEBENCH`.
pub fn locate(explicit: Option<&Path>) -> Option<PathBuf> {
    explicit.map(Path::to_path_buf).or_else(|| std::env::var_os("AGD_EVAL_SWEBENCH").filter(|v| !v.is_empty()).map(PathBuf::from))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_empty_directory_lists_what_is_missing_and_offers_no_tasks() {
        let d = tempfile::tempdir().unwrap();
        let r = discover(d.path());
        assert!(r.tasks.is_empty());
        assert!(r.missing.iter().any(|m| m.contains("rows.json")));
        assert!(r.missing.iter().any(|m| m.contains("images.json")));
        assert!(r.missing.iter().any(|m| m.contains("grade.sh")));
    }

    #[test]
    fn the_prompt_carries_the_problem_statement_and_nothing_else_of_the_row() {
        let p = prompt_for("org/repo", "org__repo-1", "It crashes.");
        assert!(p.contains("org__repo-1") && p.contains("It crashes."));
    }
}
