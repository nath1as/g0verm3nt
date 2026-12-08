//! `agd eval self-test`: no provider calls.
//!
//! 1. Every task of the suite is unsolved at the start and solved after its reference solution
//!    is applied (the reference lives outside the workspace the model sees).
//! 2. The whole pipeline runs offline against a **scripted model** that solves each task the way
//!    its reference does: both arms end to end (a real daemon for arm A, the plain loop for arm B),
//!    the memory arms, the statistics, the result file, the daemon's summary file and the report.

use std::io::Write;
use std::path::Path;
use std::sync::Arc;

use base64::Engine as _;
use serde_json::{Value, json};

use super::scripted::{Reply, ScriptedRequest, ScriptedTransport};
use super::task::{CheckEnv, Task, apply_reference, load_suite, materialize, run_check};
use super::{EvalIo, EvalOptions};

/// Reference files of `task` (path relative to the workspace, content), sorted by path.
pub fn reference_files(task: &Task) -> Vec<(String, String)> {
    let Some(dir) = task.reference_dir() else { return Vec::new() };
    let mut v: Vec<(String, String)> = walkdir::WalkDir::new(&dir)
        .min_depth(1)
        .into_iter()
        .flatten()
        .filter(|e| e.file_type().is_file())
        .map(|e| {
            let rel = e.path().strip_prefix(&dir).expect("under dir").to_string_lossy().into_owned();
            (rel, std::fs::read_to_string(e.path()).unwrap_or_default())
        })
        .collect();
    v.sort();
    v
}

/// The text of the last plain user message of a request (the current prompt) and the number of
/// assistant messages after it (the steps taken so far).
fn current_prompt(req: &ScriptedRequest) -> (String, usize) {
    let msgs = req.body["messages"].as_array().cloned().unwrap_or_default();
    let mut at = None;
    for (i, m) in msgs.iter().enumerate() {
        if m["role"] != "user" {
            continue;
        }
        let Some(blocks) = m["content"].as_array() else { continue };
        let has_result = blocks.iter().any(|b| b["type"] == "tool_result");
        let text: String = blocks.iter().filter_map(|b| b["text"].as_str()).collect::<Vec<_>>().join("\n");
        if !has_result && !text.is_empty() {
            at = Some((i, text));
        }
    }
    match at {
        Some((i, text)) => (text, msgs[i + 1..].iter().filter(|m| m["role"] == "assistant").count()),
        None => (String::new(), 0),
    }
}

/// A scripted model that solves each of `tasks` as its reference does: one harmless command,
/// then one `fs_write` per reference file, then a final answer. It finds the task by its prompt.
pub fn reference_solver(tasks: &[Task]) -> ScriptedTransport {
    let table: Vec<(String, String, Vec<(String, String)>)> =
        tasks.iter().map(|t| (t.name.clone(), t.prompt.clone(), reference_files(t))).collect();
    ScriptedTransport::new(move |req| {
        let (prompt, n) = current_prompt(req);
        let Some((name, _, files)) = table.iter().find(|(_, p, _)| prompt.contains(p.as_str())) else {
            return Reply::Text("I do not know this task.".into());
        };
        if n == 0 {
            return Reply::Tools(vec![(format!("c_{name}_0"), "bash".into(), json!({"command": "ls"}))]);
        }
        // Arm M offers the shell only: write the file through it.
        let shell_only = req.tool_names() == ["bash"];
        match files.get(n - 1) {
            Some((path, content)) if shell_only => {
                let cmd = format!(
                    "mkdir -p \"$(dirname '{path}')\" && printf '%s' '{}' | base64 -d > '{path}'",
                    base64::engine::general_purpose::STANDARD.encode(content)
                );
                Reply::Tools(vec![(format!("c_{name}_{n}"), "bash".into(), json!({"command": cmd}))])
            }
            Some((path, content)) => Reply::Tools(vec![(
                format!("c_{name}_{n}"),
                "fs_write".into(),
                json!({"path": path, "content": content}),
            )]),
            None => Reply::Text("done".into()),
        }
    })
}

/// A scripted model that never changes anything and says it is done.
pub fn lazy_model() -> ScriptedTransport {
    ScriptedTransport::new(|_| Reply::Text("I looked and everything seems fine.".into()))
}

/// Check every task: unsolved at the start, solved with the reference.
pub fn verify_tasks(tasks: &[Task], out: &mut dyn Write) -> Result<(), String> {
    let scratch = tempfile::tempdir().map_err(|e| e.to_string())?;
    let env = CheckEnv { home: scratch.path().join("home") };
    let mut failures = Vec::new();
    for t in tasks {
        let ws = scratch.path().join(format!("ws-{}", t.name));
        materialize(t, &ws).map_err(|e| e.to_string())?;
        let at_start = run_check(t, &ws, &env);
        let has_ref = t.reference_dir().is_some();
        let after = if has_ref {
            apply_reference(t, &ws).map_err(|e| e.to_string())?;
            Some(run_check(t, &ws, &env))
        } else {
            None
        };
        let ok = !at_start.passed && after.as_ref().is_some_and(|a| a.passed);
        let _ = writeln!(
            out,
            "  {:<28} unsolved at start: {:<5} solved with reference: {}",
            t.name,
            if at_start.passed { "NO" } else { "yes" },
            match &after {
                Some(a) if a.passed => "yes".to_string(),
                Some(_) => "NO".to_string(),
                None => "NO (no reference)".to_string(),
            }
        );
        if !ok {
            let mut why = format!("{}: ", t.name);
            if at_start.passed {
                why.push_str("passes at the start; ");
            }
            if !has_ref {
                why.push_str("has no reference/; ");
            } else if let Some(a) = &after
                && !a.passed
            {
                why.push_str(&format!("fails with its reference ({})", a.output_tail.lines().last().unwrap_or("")));
            }
            failures.push(why);
        }
    }
    if failures.is_empty() { Ok(()) } else { Err(failures.join("\n")) }
}

/// The whole self-test. Prints to `out`; `Err` carries what failed.
pub async fn run(tasks_dir: &Path, out: &mut dyn Write) -> Result<(), String> {
    let tasks = load_suite(tasks_dir, &[]).map_err(|e| e.to_string())?;
    let _ = writeln!(out, "agd eval self-test: {} tasks in {}", tasks.len(), tasks_dir.display());
    let _ = writeln!(out, "\n1. reference solutions");
    verify_tasks(&tasks, out)?;

    let _ = writeln!(out, "\n2. pipeline against a scripted model (no provider is called)");
    let scratch = tempfile::tempdir().map_err(|e| e.to_string())?;
    let mut opts = EvalOptions::new(tasks_dir, scratch.path().join("store"), scratch.path().join("results"));
    opts.arms = super::plan::ArmSet { a: true, b: true, minimal: true, memory: true, damaged: true };
    opts.budgets = vec![100];
    opts.repeats = 1;
    opts.yes = true;
    opts.model = Some("anthropic:claude-sonnet-4-5".into());
    opts.resamples = 400;
    opts.max_usd = 100.0;
    let transport: Arc<dyn agd_providers::HttpTransport> = Arc::new(reference_solver(&tasks));
    let mut sink: Vec<u8> = Vec::new();
    let mut confirm = |_: &str| true;
    let outcome = {
        let mut io = EvalIo { out: &mut sink, confirm: &mut confirm };
        super::run(&opts, Some(transport), &mut io).await.map_err(|e| e.to_string())?
    };
    let file = outcome.result.ok_or("the pipeline produced no result")?;
    let unsolved: Vec<String> = file.runs.iter().filter(|r| !r.solved).map(|r| format!("{} {} ({:?}: {})", r.label, r.task, r.outcome, r.detail)).collect();
    let _ = writeln!(out, "  {} runs finished, {} solved, spent ${:.4}", file.runs_finished, file.runs.iter().filter(|r| r.solved).count(), file.spent_usd);
    if !unsolved.is_empty() {
        return Err(format!("runs the scripted solver should have solved:\n  {}", unsolved.join("\n  ")));
    }
    // The files a real run writes exist and read back.
    let rp = outcome.result_path.ok_or("no result file")?;
    let back: Value = serde_json::from_slice(&std::fs::read(&rp).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
    if back["schema"] != json!(super::report::RESULT_SCHEMA) || back["runs"].as_array().is_none_or(|r| r.is_empty()) {
        return Err("the result file does not have the expected shape".into());
    }
    let lp = outcome.latest_path.ok_or("no daemon summary was written")?;
    let v: agd_proto::VerifiedResult = serde_json::from_slice(&std::fs::read(&lp).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
    if v.detail.is_none() || v.tasks == 0 {
        return Err("the daemon summary lacks its detail".into());
    }
    let _ = writeln!(out, "  result file and daemon summary written and read back ({} verdict: {})", file.model, v.detail.map_or(String::new(), |d| d.verdict));
    let _ = writeln!(out, "\nself-test passed");
    Ok(())
}
