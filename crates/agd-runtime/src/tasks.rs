//! Task history belongs to the thread's Continuum backend. Each task has one current record.
use std::collections::HashSet;

use agd_core::backend::ContinuumBackend;
use agd_core::policy::Principal;
use agd_core::redact::SecretRedactor;
use agd_core::schema::{Prop, ShardId, TaintLevel, ToolDef};
use agd_proto::TaskActivity;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::engine::{RawToolOutput, Result, ToolExecutionContext};

const PREFIX: &str = "harness/tasks/";

#[derive(Serialize, Deserialize)]
struct Record {
    #[serde(default)]
    provenance: Option<TaintLevel>,
    created: u64,
    task: TaskActivity,
}

pub(crate) fn definition() -> ToolDef {
    ToolDef {
        name: "task_update".into(),
        description: "Track a named task across steps or turns. Reuse its id and mark completed with a concise result when finished.".into(),
        input_schema: json!({"type":"object", "properties":{
            "id":{"type":"string","description":"Stable short ID for this task in this conversation."},
            "title":{"type":"string","description":"Task title, required on first update."},
            "parent_id":{"type":"string","description":"Existing task ID in this conversation. Set on creation for a subtask; omit for a root task or later updates."},
            "status":{"type":"string","enum":["in_progress","completed","blocked","failed"]},
            "result":{"type":"string","description":"What happened, or what is blocking progress."}
        }, "required":["id","status"]}),
    }
}

pub(crate) fn list<B: ContinuumBackend>(
    backend: &B,
) -> agd_core::schema::Result<Vec<TaskActivity>> {
    let mut records: Vec<Record> = backend
        .list_prefix(&ShardId::Continuum, PREFIX, usize::MAX)?
        .into_iter()
        .filter(|fact| fact.prop == Prop::Json)
        .map(|fact| serde_json::from_slice(&fact.value))
        .collect::<std::result::Result<_, _>>()?;
    records.sort_by_key(|r| r.created);
    Ok(records.into_iter().map(|r| r.task).collect())
}

pub(crate) fn for_reply(
    backend: &impl ContinuumBackend,
    id: &str,
) -> agd_core::schema::Result<Option<(TaskActivity, TaintLevel)>> {
    let Some(fact) = backend.get(&ShardId::Continuum, &format!("{PREFIX}{id}"), &Prop::Json)? else {
        return Ok(None);
    };
    let record: Record = serde_json::from_slice(&fact.value)?;
    Ok(Some((record.task, record.provenance.unwrap_or(TaintLevel::UntrustedExternal))))
}

fn valid_id(id: &str, redactor: &SecretRedactor) -> bool {
    !id.is_empty()
        && id.len() <= 80
        && !matches!(id, "." | "..")
        && id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-' | b'.'))
        && redactor.redact(id).count == 0
}

pub(crate) fn update<B: ContinuumBackend>(
    backend: &mut B,
    redactor: &SecretRedactor,
    args: Value,
    ctx: &ToolExecutionContext,
) -> Result<RawToolOutput> {
    if ctx.principal != Principal::Continuum {
        return Ok(RawToolOutput::err(
            "Task history belongs to the parent conversation.",
        ));
    }
    let id = args["id"].as_str().unwrap_or("").trim();
    if !valid_id(id, redactor) {
        return Ok(RawToolOutput::err(
            "Choose a short task ID using letters, numbers, dashes, underscores or dots.",
        ));
    }
    let status = args["status"].as_str().unwrap_or("");
    if !matches!(status, "in_progress" | "completed" | "blocked" | "failed") {
        return Ok(RawToolOutput::err(
            "Choose a task status of in_progress, completed, blocked or failed.",
        ));
    }
    let clean = |key: &str, max: usize| {
        args[key]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|text| {
                redactor
                    .redact(text)
                    .text
                    .chars()
                    .take(max)
                    .collect::<String>()
            })
    };
    let title = clean("title", 256);
    let result = clean("result", 2048);
    let key = format!("{PREFIX}{id}");
    let shard = ShardId::Continuum;
    let previous = backend.get(&shard, &key, &Prop::Json)?;
    let stored: Option<Record> = previous
        .as_ref()
        .map(|fact| serde_json::from_slice(&fact.value))
        .transpose()?;
    let stored_parent = stored.as_ref().and_then(|r| r.task.parent_id.as_deref());
    let parent_id = match args.get("parent_id") {
        None => stored_parent,
        Some(Value::Null) => None,
        Some(Value::String(value)) if valid_id(value.trim(), redactor) => Some(value.trim()),
        Some(_) => {
            return Ok(RawToolOutput::err(
                "Supply an existing task ID as parent_id, or omit it.",
            ));
        }
    };

    let mut ancestors = Vec::new();
    let mut cursor = parent_id.map(str::to_owned);
    let mut visited = HashSet::from([id.to_owned()]);
    while let Some(parent) = cursor {
        if !visited.insert(parent.clone()) {
            return Ok(RawToolOutput::err("A task cannot be its own ancestor."));
        }
        let parent_key = format!("{PREFIX}{parent}");
        let Some(fact) = backend.get(&shard, &parent_key, &Prop::Json)? else {
            return Ok(RawToolOutput::err(
                "Create the parent task in this conversation before adding its subtask.",
            ));
        };
        let record: Record = serde_json::from_slice(&fact.value)?;
        cursor = record.task.parent_id.clone();
        ancestors.push((parent_key, record));
    }
    if stored.is_some() && stored_parent != parent_id {
        return Ok(RawToolOutput::err(
            "This task already has a fixed position in the tree. Reuse its original parent.",
        ));
    }
    if status == "completed"
        && let Some(child) = list(backend)?
            .into_iter()
            .find(|t| t.parent_id.as_deref() == Some(id) && t.status != "completed")
    {
        return Ok(RawToolOutput::err(format!(
            "Subtask {} is {}. Finish it before marking {} completed.",
            child.id, child.status, id
        )));
    }
    let parent_id = parent_id.map(str::to_owned);
    let record = if let Some(mut record) = stored {
        record.provenance = Some(record.provenance.unwrap_or(TaintLevel::UntrustedExternal).join(ctx.taint));
        if let Some(title) = title {
            record.task.title = title;
        }
        if result.is_some() || status != record.task.status {
            record.task.result = result;
        }
        record.task.status = status.to_owned();
        record
    } else {
        let Some(title) = title else {
            return Ok(RawToolOutput::err("Supply a title when creating a task."));
        };
        Record {
            provenance: Some(ctx.taint),
            created: backend.head_time(&shard)?,
            task: TaskActivity {
                id: id.into(),
                parent_id,
                title,
                status: status.into(),
                result,
                origin_tool_call_id: redactor.redact(&ctx.tool_call_id).text,
            },
        }
    };
    // Reopening or adding unfinished work reopens previously completed ancestors. Keep
    // blocked/failed decisions until their owner updates them. Ancestors are updated first
    // so an interrupted backend write never leaves an open child below a completed task.
    if status != "completed" {
        for (parent_key, mut ancestor) in ancestors.into_iter().rev() {
            if ancestor.task.status == "completed" {
                ancestor.task.status = "in_progress".into();
                ancestor.task.result = None;
                backend.put_in_place(
                    &shard,
                    &parent_key,
                    Prop::Json,
                    &serde_json::to_vec(&ancestor)?,
                )?;
            }
        }
    }
    let bytes = serde_json::to_vec(&record)?;
    if !previous.is_some_and(|fact| fact.value == bytes) {
        backend.put_in_place(&shard, &key, Prop::Json, &bytes)?;
    }
    Ok(RawToolOutput::ok(serde_json::to_string(&record.task)?).with_taint(ctx.taint))
}

#[cfg(test)]
mod tests {
    use super::*;
    use agd_core::backend::InMemoryBackend;

    #[test]
    fn updates_keep_origin_and_order_redact_and_survive_replay() {
        let mut backend = InMemoryBackend::new();
        let redactor = SecretRedactor::new(&["test-secret-value".into()]);
        let mut ctx = ToolExecutionContext {
            principal: Principal::Continuum,
            taint: TaintLevel::TrustedUser,
            sandbox: None,
            tool_call_id: "first".into(),
            approval: None,
        };
        let start = json!({"id":"review","title":"Review","status":"in_progress"});
        assert!(
            !update(&mut backend, &redactor, start, &ctx)
                .unwrap()
                .is_error
        );
        ctx.tool_call_id = "second".into();
        ctx.taint = TaintLevel::LocalRepo;
        let finish = json!({"id":"review","status":"completed","result":"Fixed test-secret-value"});
        let out = update(&mut backend, &redactor, finish.clone(), &ctx).unwrap();
        assert!(!out.content.contains("test-secret-value"));
        assert_eq!(for_reply(&backend, "review").unwrap().unwrap().1, TaintLevel::LocalRepo);
        let head = backend.head_time(&ShardId::Continuum).unwrap();
        update(&mut backend, &redactor, finish, &ctx).unwrap();
        assert_eq!(backend.head_time(&ShardId::Continuum).unwrap(), head);
        let tasks = list(&backend).unwrap();
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].origin_tool_call_id, "first");
        assert_eq!(tasks[0].title, "Review");
        assert_eq!(tasks[0].status, "completed");
        assert!(
            tasks[0]
                .result
                .as_ref()
                .unwrap()
                .contains("[REDACTED:known_secret]")
        );
        let mut other = InMemoryBackend::new();
        assert!(list(&other).unwrap().is_empty());
        ctx.principal = Principal::Subagent("explore".into());
        assert!(
            update(&mut other, &redactor, json!({}), &ctx)
                .unwrap()
                .is_error
        );
    }
    #[test]
    fn stable_tree_blocks_premature_completion_and_reopens_completed_ancestors() {
        let mut backend = InMemoryBackend::new();
        let ctx = ToolExecutionContext {
            principal: Principal::Continuum,
            taint: TaintLevel::TrustedUser,
            sandbox: None,
            tool_call_id: "origin".into(),
            approval: None,
        };
        let redactor = SecretRedactor::default();
        let mut apply = |args| update(&mut backend, &redactor, args, &ctx).unwrap();
        assert!(
            apply(json!({"id":"root","parent_id":"root","title":"Self","status":"in_progress"}))
                .is_error
        );
        assert!(
            apply(
                json!({"id":"orphan","parent_id":"unknown","title":"Orphan","status":"in_progress"})
            )
            .is_error
        );
        for (id, parent) in [
            ("root", None),
            ("section", Some("root")),
            ("file", Some("section")),
        ] {
            assert!(
                !apply(json!({"id":id,"parent_id":parent,"title":id,"status":"in_progress"}))
                    .is_error
            );
        }
        assert!(apply(json!({"id":"root","parent_id":"file","status":"in_progress"})).is_error);
        assert!(apply(json!({"id":"file","parent_id":"root","status":"in_progress"})).is_error);
        assert!(!apply(json!({"id":"root","status":"blocked","result":"needs review"})).is_error);
        let refused = apply(json!({"id":"root","status":"completed"}));
        assert!(
            refused.is_error && refused.content.contains("section"),
            "{}",
            refused.content
        );
        let root = apply(json!({"id":"root","status":"blocked"}));
        assert_eq!(
            serde_json::from_str::<TaskActivity>(&root.content)
                .unwrap()
                .result
                .as_deref(),
            Some("needs review")
        );
        for id in ["file", "section", "root"] {
            assert!(!apply(json!({"id":id,"status":"completed","result":"checked"})).is_error);
        }
        assert!(!apply(json!({"id":"file","status":"in_progress"})).is_error);
        let tasks = list(&backend).unwrap();
        assert!(
            tasks
                .iter()
                .all(|t| t.status == "in_progress" && t.result.is_none())
        );
        assert_eq!(tasks[1].parent_id.as_deref(), Some("root"));
        assert_eq!(tasks[2].parent_id.as_deref(), Some("section"));
    }

    #[test]
    fn existing_flat_tasks_decode_as_roots_and_can_gain_subtasks() {
        let mut backend = InMemoryBackend::new();
        backend.put_in_place(&ShardId::Continuum,"harness/tasks/old",Prop::Json,
            br#"{"created":1,"task":{"id":"old","title":"Existing work","status":"completed","origin_tool_call_id":"legacy"}}"#).unwrap();
        let ctx = ToolExecutionContext {
            principal: Principal::Continuum,
            taint: TaintLevel::TrustedUser,
            sandbox: None,
            tool_call_id: "new".into(),
            approval: None,
        };
        let result = update(
            &mut backend,
            &SecretRedactor::default(),
            json!({"id":"add","parent_id":"old","title":"New check","status":"in_progress"}),
            &ctx,
        )
        .unwrap();
        assert!(!result.is_error);
        let tasks = list(&backend).unwrap();
        let old = tasks.iter().find(|t| t.id == "old").unwrap();
        assert_eq!(
            (
                old.parent_id.as_deref(),
                old.status.as_str(),
                old.origin_tool_call_id.as_str()
            ),
            (None, "in_progress", "legacy")
        );
    }
}
