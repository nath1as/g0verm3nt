//! One-line activity derived from the same transcript and worker snapshot as the process tray.
use agd_proto::{ToolStatus, TranscriptItem};
use serde_json::Value;

use crate::app::App;
use crate::items;
use crate::transcript::Item;

fn with_detail(label: &str, detail: &str) -> String {
    if detail.trim().is_empty() {
        return label.to_owned();
    }
    let flat = detail.split_whitespace().collect::<Vec<_>>().join(" ");
    format!("{label} · {}", items::scrub(&flat))
}

// The daemon sometimes cuts a long argument string before its closing quote.
// Read only the field that describes this action, even when other fields contain file contents.
fn arguments(preview: Option<&str>) -> Value {
    let Some(s) = preview else { return Value::Null };
    match serde_json::from_str(s) {
        Ok(args) => args,
        Err(_) if s.ends_with('…') => {
            serde_json::from_str(&format!("{s}\"}}")).unwrap_or_default()
        }
        Err(_) => Value::Null,
    }
}

fn tool_label(
    name: &str,
    preview: Option<&str>,
    status: ToolStatus,
    summary: Option<&str>,
) -> String {
    if let Some(finding) = summary.and_then(items::operation_finding) {
        return items::scrub(finding);
    }
    let args = arguments(preview);
    let mut command = args["command"]
        .as_str()
        .unwrap_or_default()
        .split_whitespace();
    let (active, done, field) = match name {
        "fs_read" => ("Reading file", "Read file", "path"),
        "fs_write" => ("Writing file", "Wrote file", "path"),
        "fs_edit_hashline" => ("Editing file", "Edited file", "path"),
        "apply_patch" => ("Applying patch", "Applied patch", "cwd"),
        "search_code" => ("Searching code", "Searched code", "pattern"),
        "tool_search" => ("Looking for tools", "Searched tools", "query"),
        "bash"
            if matches!(
                (command.next(), command.next()),
                (Some("cargo" | "go" | "npm"), Some("test")) | (Some("pytest"), _)
            ) =>
        {
            ("Running tests", "Ran tests", "command")
        }
        "bash" => ("Running command", "Ran command", "command"),
        "folder_open" => ("Opening folder", "Opened folder", "path"),
        "subagent_spawn" => ("Delegating", "Worker finished", "prompt"),
        "swarm_run" => ("Delegating swarm", "Workers finished", "goal"),
        "ask_user" => ("Posting question", "Posted question", "question"),
        "call_deferred" => ("Calling tool", "Called tool", "tool_id"),
        _ => {
            return with_detail(
                match status {
                    ToolStatus::Running => "Calling tool",
                    ToolStatus::Ok => "Called tool",
                    ToolStatus::Error => "Tool error",
                },
                name,
            );
        }
    };
    let mut detail = args[field].as_str().unwrap_or("");
    if field == "path" && std::path::Path::new(detail).is_absolute() {
        detail = std::path::Path::new(detail)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(detail);
    }
    if status == ToolStatus::Error {
        return with_detail(&format!("Tool error · {name}"), detail);
    }
    if status == ToolStatus::Ok
        && matches!(name, "subagent_spawn" | "swarm_run")
        && let Some(s) = summary
    {
        return with_detail("Worker report", &items::worker_finding(s));
    }
    if status == ToolStatus::Ok
        && name == "tool_search"
        && let Some(result) = summary.and_then(|s| serde_json::from_str::<Value>(s).ok())
        && result["admitted"].as_array().is_some_and(Vec::is_empty)
        && result["blocked"].as_array().is_some_and(Vec::is_empty)
    {
        return with_detail("No matching tools", detail);
    }
    with_detail(
        if status == ToolStatus::Running {
            active
        } else {
            done
        },
        detail,
    )
}

pub(crate) fn worker_name(worker: &agd_proto::WorkerActivity) -> &str {
    worker.id.trim_end_matches('/').rsplit('/').next().filter(|s| !s.is_empty()).unwrap_or("worker")
}

pub(crate) fn worker_phase(worker: &agd_proto::WorkerActivity) -> String {
    if let Some(outcome) = &worker.outcome {
        return outcome.clone();
    }
    if let Some(command) = &worker.running_command {
        return with_detail("Running command", command);
    }
    if !worker.tools.is_empty() {
        worker
            .tools
            .iter()
            .map(|name| tool_label(name, None, ToolStatus::Running, None))
            .collect::<Vec<_>>()
            .join(", ")
    } else if worker.step == 0 {
        "starting".into()
    } else {
        "awaiting model response".into()
    }
}

pub(crate) fn worker_row(worker: &agd_proto::WorkerActivity) -> String {
    format!(
        "{} {} · step {} · {} · {}",
        worker.role, worker_name(worker), worker.step, worker_phase(worker), worker.task
    )
}

/// The thread may still have active commands from before the latest steer.
pub(crate) fn running_processes(app: &App) -> Vec<String> {
    let mut processes = Vec::new();
    for entry in &app.transcript.entries {
        if let Item::Daemon(TranscriptItem::Tool { name, args_preview, status: ToolStatus::Running, .. }) = &entry.item
            && name == "bash" {
            processes.push(tool_label(name, args_preview.as_deref(), ToolStatus::Running, None));
        }
    }
    processes.extend(app.ambient.worker_activity.iter().map(worker_row));
    processes.extend(app.ambient.tasks.iter().filter(|task| task.status == "in_progress")
        .map(|task| with_detail("In progress", &task.title)));
    processes
}

pub(crate) fn current(app: &App) -> (String, Vec<String>) {
    if app.reconnecting {
        return ("Reconnecting".into(), Vec::new());
    }
    let workers = &app.ambient.worker_activity;
    let mut processes: Vec<_> = workers.iter().map(worker_row).collect();
    if !app.running {
        return (String::new(), processes);
    }

    let mut running = None;
    let mut recent: Option<(u64, String)> = None;
    let mut assignment = None;
    for entry in app.transcript.entries.iter().rev() {
        match &entry.item {
            Item::Daemon(TranscriptItem::TurnEnd { .. } | TranscriptItem::User { .. }) => break,
            Item::Daemon(TranscriptItem::Tool {
                name,
                args_preview,
                status,
                summary,
                ..
            }) => {
                if *status == ToolStatus::Running {
                    let label = tool_label(name, args_preview.as_deref(), *status, None);
                    if matches!(name.as_str(), "subagent_spawn" | "swarm_run") {
                        if workers.is_empty() {
                            processes.push(label.clone());
                        }
                        assignment.get_or_insert(label);
                    } else {
                        if name == "bash" {
                            processes.push(label.clone());
                        }
                        running.get_or_insert(label);
                    }
                } else if recent
                    .as_ref()
                    .is_none_or(|(version, ..)| entry.version() > *version)
                {
                    recent = Some((
                        entry.version(),
                        tool_label(name, args_preview.as_deref(), *status, summary.as_deref()),
                    ));
                }
            }
            _ => {}
        }
    }

    let label = if let Some(approval) = app.current_approval() {
        with_detail("Waiting for approval", &approval.operation)
    } else if let Some(label) = running {
        label
    } else if let [worker] = workers.as_slice() {
        with_detail("1 worker", &worker.task)
    } else if !workers.is_empty() {
        format!("{} workers active", workers.len())
    } else if let Some(label) = assignment {
        label
    } else if !app.transcript.live.text.is_empty() {
        "Receiving reply".into()
    } else if !app.transcript.live.reasoning.is_empty() {
        "Receiving model update".into()
    } else if let Some((_, label)) = recent {
        label
    } else {
        "Awaiting update".into()
    };
    (label, processes)
}
