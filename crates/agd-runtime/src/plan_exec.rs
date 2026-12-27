//! Transactional executor for compact conditional multi-step `aessence::plan_ir` plans.
//!
//! Lets a model emit a single compact conditional plan (`read` / `replace` / `check` /
//! `if_err` / `stop`) executed atomically inside `workspace_root` with canonical path
//! containment and byte-for-byte rollback if any `replace` misses or the final check fails.

use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use aessence::code_epistemology::{extract_minimal_ground_slice, verify_completion_syntax};
use aessence::plan_ir::{PlanStep, parse_plan_ir, validate_plan_ir};
use agd_core::schema::{TaintLevel, ToolDef};
use agd_proto::ActionCategory;
use serde_json::{Value, json};

use crate::engine::{
    DeferredToolSpec, EngineFuture, RawToolOutput, ToolExecutionContext, ToolExecutor,
};

struct SnapshotGuard {
    originals: BTreeMap<PathBuf, Option<Vec<u8>>>,
    committed: bool,
}

impl SnapshotGuard {
    fn new() -> Self {
        Self {
            originals: BTreeMap::new(),
            committed: false,
        }
    }

    fn record(&mut self, path: &Path) -> Result<(), String> {
        if self.originals.contains_key(path) {
            return Ok(());
        }
        let prev = if path.exists() {
            Some(std::fs::read(path).map_err(|e| format!("snapshot '{}': {e}", path.display()))?)
        } else {
            None
        };
        self.originals.insert(path.to_path_buf(), prev);
        Ok(())
    }

    fn commit(&mut self) {
        self.committed = true;
    }

    fn rollback(&mut self) {
        for (path, prev) in &self.originals {
            match prev {
                Some(bytes) => {
                    let _ = std::fs::write(path, bytes);
                }
                None => {
                    let _ = std::fs::remove_file(path);
                }
            }
        }
        self.committed = true;
    }
}

impl Drop for SnapshotGuard {
    fn drop(&mut self) {
        if !self.committed {
            self.rollback();
        }
    }
}

fn contain_rel_path(workspace_root: &Path, rel: &str) -> Result<PathBuf, String> {
    let p = Path::new(rel);
    if p.is_absolute() {
        return Err(format!("absolute path forbidden: `{rel}`"));
    }
    for comp in p.components() {
        match comp {
            Component::Normal(_) | Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(format!("path escapes workspace: `{rel}`"));
            }
        }
    }
    let root_canon = workspace_root
        .canonicalize()
        .map_err(|e| format!("workspace root canonicalize failed: {e}"))?;
    let joined = root_canon.join(p);
    if joined.exists() {
        let canon = joined
            .canonicalize()
            .map_err(|e| format!("path canonicalize failed: {e}"))?;
        if !canon.starts_with(&root_canon) {
            return Err(format!("symlink escapes workspace: `{rel}`"));
        }
        Ok(canon)
    } else {
        Ok(joined)
    }
}

struct ExecState {
    last_check_ok: bool,
    last_check_output: String,
    ran_check: bool,
    stopped: bool,
    log: Vec<String>,
}

fn execute_steps(
    workspace_root: &Path,
    steps: &[PlanStep],
    guard: &mut SnapshotGuard,
    st: &mut ExecState,
) -> Result<(), String> {
    for step in steps {
        if st.stopped {
            return Ok(());
        }
        match step {
            PlanStep::Read { path, symbol } => {
                let target = contain_rel_path(workspace_root, path)?;
                let content = std::fs::read_to_string(&target)
                    .map_err(|e| format!("read `{path}` failed: {e}"))?;
                if let Some(sym) = symbol {
                    let slice = extract_minimal_ground_slice(&[(path.as_str(), &content)], sym, None, 1_800)
                        .map(|s| s.block)
                        .unwrap_or_else(|| content.chars().take(1_200).collect());
                    st.log.push(format!("read {path} sym:{sym}:\n{slice}"));
                } else {
                    let preview: String = content.chars().take(1_200).collect();
                    st.log.push(format!("read {path}:\n{preview}"));
                }
            }
            PlanStep::Replace { path, old, new } => {
                let target = contain_rel_path(workspace_root, path)?;
                let content = std::fs::read_to_string(&target)
                    .map_err(|e| format!("read `{path}` for replace failed: {e}"))?;
                let matches = content.matches(old.as_str()).count();
                if matches != 1 {
                    return Err(format!(
                        "replace `{path}` failed: expected exactly 1 match for `old`, found {matches}"
                    ));
                }
                let updated = content.replacen(old.as_str(), new.as_str(), 1);
                let ext = target.extension().and_then(|e| e.to_str()).unwrap_or("rs");
                let fenced = format!("```{ext}\n{updated}\n```");
                if !verify_completion_syntax(&fenced).ok {
                    return Err(format!("replace `{path}` produced invalid syntax"));
                }
                guard.record(&target)?;
                std::fs::write(&target, updated.as_bytes())
                    .map_err(|e| format!("write `{path}` failed: {e}"))?;
                st.log.push(format!("replace {path}: ok"));
            }
            PlanStep::Check { cmd } => {
                let output = Command::new("sh")
                    .arg("-c")
                    .arg(cmd)
                    .current_dir(workspace_root)
                    .output()
                    .map_err(|e| format!("check `{cmd}` spawn failed: {e}"))?;
                let combined = format!(
                    "{}{}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr)
                );
                st.ran_check = true;
                st.last_check_ok = output.status.success();
                st.last_check_output = combined;
                st.log.push(format!(
                    "check `{cmd}`: exit={}",
                    output.status.code().unwrap_or(-1)
                ));
            }
            PlanStep::IfErr {
                pattern,
                then_steps,
                else_steps,
            } => {
                if !st.last_check_ok && st.last_check_output.contains(pattern.as_str()) {
                    st.log.push(format!("if_err `{pattern}`: matched"));
                    execute_steps(workspace_root, then_steps, guard, st)?;
                } else {
                    st.log.push(format!("if_err `{pattern}`: skipped"));
                    execute_steps(workspace_root, else_steps, guard, st)?;
                }
            }
            PlanStep::Stop => {
                st.stopped = true;
                st.log.push("stop".to_string());
                return Ok(());
            }
        }
    }
    Ok(())
}

/// Execute a validated conditional Plan IR text transactionally inside `workspace_root`.
pub fn execute_plan_ir(workspace_root: &Path, plan_src: &str) -> Result<Value, String> {
    let plan = parse_plan_ir(plan_src).map_err(|e| e.to_string())?;
    validate_plan_ir(&plan).map_err(|e| e.to_string())?;

    let mut guard = SnapshotGuard::new();
    let mut st = ExecState {
        last_check_ok: true,
        last_check_output: String::new(),
        ran_check: false,
        stopped: false,
        log: Vec::new(),
    };

    if let Err(err) = execute_steps(workspace_root, &plan.steps, &mut guard, &mut st) {
        guard.rollback();
        return Err(format!("{err} (rolled back)"));
    }

    if st.ran_check && !st.last_check_ok {
        guard.rollback();
        return Err(format!(
            "final check failed (rolled back):\n{}",
            st.last_check_output.chars().take(1_200).collect::<String>()
        ));
    }

    let touched: Vec<String> = guard
        .originals
        .keys()
        .map(|p| {
            p.strip_prefix(workspace_root)
                .unwrap_or(p)
                .to_string_lossy()
                .to_string()
        })
        .collect();
    guard.commit();

    Ok(json!({
        "ok": true,
        "touched_files": touched,
        "log": st.log,
        "last_check_output": st.last_check_output.chars().take(1_200).collect::<String>()
    }))
}

/// Deferred runtime tool executing compact conditional multi-step Plan IR in 1 LLM turn.
pub struct AessPlanTool {
    workspace_root: PathBuf,
}

impl AessPlanTool {
    pub fn new(workspace_root: PathBuf) -> Self {
        Self { workspace_root }
    }

    pub fn deferred_tool_spec(self: Arc<Self>) -> DeferredToolSpec {
        let def = ToolDef {
            name: "aess_plan".to_string(),
            description: "Execute a compact conditional multi-step read/replace/check/if_err/stop plan transactionally with rollback on failure.".to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "plan": {
                        "type": "string",
                        "description": "Line-based conditional plan (read, replace, check, if_err { ... } else { ... }, stop)."
                    }
                },
                "required": ["plan"],
                "additionalProperties": false
            }),
        };
        let executor: Arc<dyn ToolExecutor> = self;
        DeferredToolSpec::new("plan_exec", def, ActionCategory::WorktreeEdit, executor)
            .with_default_taint(TaintLevel::LocalRepo)
    }
}

impl ToolExecutor for AessPlanTool {
    fn execute<'a>(
        &'a self,
        _tool_name: &'a str,
        args: Value,
        _ctx: &'a ToolExecutionContext,
    ) -> EngineFuture<'a, crate::engine::Result<RawToolOutput>> {
        let root = self.workspace_root.clone();
        Box::pin(async move {
            let Some(plan_src) = args.get("plan").and_then(Value::as_str) else {
                return Ok(RawToolOutput::err(
                    "invalid_args: missing required string field `plan`",
                ));
            };
            match execute_plan_ir(&root, plan_src) {
                Ok(val) => Ok(RawToolOutput::ok(val.to_string())),
                Err(e) => Ok(RawToolOutput::err(e)),
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn executes_conditional_recovery_plan_in_one_call() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("app.txt");
        std::fs::write(&file, "VALUE=1\n").unwrap();

        let plan = r#"
replace "app.txt" "VALUE=1" "VALUE=BAD"
check "grep -q 'VALUE=GOOD' app.txt || { echo 'ERR_BAD_VAL'; exit 1; }"
if_err "ERR_BAD_VAL" {
    replace "app.txt" "VALUE=BAD" "VALUE=GOOD"
    check "grep -q 'VALUE=GOOD' app.txt"
} else {
    stop
}
"#;
        let res = execute_plan_ir(dir.path(), plan).expect("recovery plan should succeed");
        assert_eq!(res["ok"], true);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "VALUE=GOOD\n");
    }

    #[test]
    fn rolls_back_on_unrecovered_check_failure() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("app.txt");
        std::fs::write(&file, "ORIG=1\n").unwrap();

        let plan = r#"
replace "app.txt" "ORIG=1" "MUTATED=2"
check "exit 1"
"#;
        let err = execute_plan_ir(dir.path(), plan).expect_err("should fail and rollback");
        assert!(err.contains("rolled back"), "{err}");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "ORIG=1\n");
    }

    #[test]
    fn rejects_path_traversal_outside_workspace() {
        let dir = tempfile::tempdir().unwrap();
        let err = execute_plan_ir(dir.path(), "read ../escape.rs\n")
            .expect_err("traversal must be rejected");
        assert!(err.contains("traversal") || err.contains("escape"), "{err}");
    }
}
