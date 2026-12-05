//! Compact evidence for the next attempt, derived from already-dispatched tools.
use super::{AssistantStep, ContentBlock, SecretRedactor, TaintLevel, ToolCall, ToolResult};
use crate::operation_result::finding;

fn calls(step: &AssistantStep) -> impl Iterator<Item = (&ToolCall, &ToolResult)> {
    // Results follow the order of ToolUse blocks, including the cancelled/budget placeholders.
    let mut results = step.tool_results.iter().rev();
    step.blocks.iter().rev().filter_map(move |block| {
        let ContentBlock::ToolUse(call) = block else {
            return None;
        };
        let result = results.next()?;
        (result.tool_call_id == call.id
            && !matches!(
                result.content.as_str(),
                "[budget_exhausted]" | "[cancelled_by_steer]"
            ))
        .then_some((call, result))
    })
}

pub(super) fn edit_tool(tool: &str) -> bool {
    matches!(tool, "fs_edit_hashline" | "fs_write" | "apply_patch")
}

pub(super) fn edit_rejected(content: &str) -> bool {
    content.contains("external_drift_detected") || content.contains("hashline_patch_failed")
}

fn verify_error(content: &str) -> Option<&str> {
    let (_, verify) = content.split_once("\n[verify_cmd exit=")?;
    let (exit, detail) = verify.split_once(']')?;
    (exit.parse::<i32>().ok()? != 0).then_some(detail.trim())
}

fn failed(call: &ToolCall, result: &ToolResult) -> bool {
    result.is_error
        || (edit_tool(&call.name)
            && (edit_rejected(&result.content) || verify_error(&result.content).is_some()))
}

fn clipped(text: &str, limit: usize) -> String {
    let mut chars = text
        .split_whitespace()
        .flat_map(|w| w.chars().chain(std::iter::once(' ')))
        .filter(|c| !c.is_control());
    let prefix: String = chars.by_ref().take(limit).collect();
    let mut prefix = prefix.trim_end().to_owned();
    if chars.any(|c| c != ' ') {
        prefix.push('…')
    }
    prefix
}

fn label(call: &ToolCall, result: &ToolResult, redactor: &SecretRedactor) -> String {
    let name = clipped(&redactor.redact(&call.name).text, 48);
    if result.taint == TaintLevel::UntrustedExternal {
        return name;
    }
    let field = match call.name.as_str() {
        "bash" => "command",
        "fs_edit_hashline" | "fs_write" | "fs_read" => "path",
        "rg" | "search_code" | "tool_search" => "query",
        "apply_patch" => {
            let paths = super::extract_edit_targets(&call.name, &call.arguments);
            let targets = paths
                .iter()
                .take(2)
                .map(|p| redactor.redact(p).text)
                .collect::<Vec<_>>()
                .join(", ");
            return if targets.is_empty() {
                name
            } else {
                format!("{name} {}", clipped(&targets, 64))
            };
        }
        "call_deferred" => "tool_id",
        _ => return name,
    };
    match call.arguments.get(field).and_then(|v| v.as_str()) {
        Some(value) => format!("{name} {}", clipped(&redactor.redact(value).text, 64)),
        None => name,
    }
}

/// A retry only describes a failure from the latest executed batch. For instance, a passed
/// test followed by an unexecuted budget placeholder must not hand off an old test failure.
pub(super) fn note(steps: &[AssistantStep], redactor: &SecretRedactor) -> Option<String> {
    let latest = steps
        .iter()
        .rev()
        .find(|step| calls(step).next().is_some())?;
    let (call, result) = calls(latest).find(|(c, r)| failed(c, r))?;
    let tool = &call.name;
    let action = label(call, result, redactor);
    let mut tried = Vec::new();
    let mut edits = Vec::new();
    for (c, r) in steps.iter().rev().flat_map(calls).take(8) {
        let entry = label(c, r, redactor);
        if edits.len() < 2
            && edit_tool(&c.name)
            && !r.is_error
            && !edit_rejected(&r.content)
            && !edits.contains(&entry)
        {
            edits.push(entry.clone());
        }
        if tried.len() < 3 && !tried.contains(&entry) {
            tried.push(entry);
        }
    }

    let external = result.taint == TaintLevel::UntrustedExternal;
    let (detail, next) = if external {
        (
            "External tool reported failure.".into(),
            "Review the original tool result before retrying.",
        )
    } else {
        let clean = redactor.redact(&result.content).text;
        let verification = edit_tool(tool).then(|| verify_error(&clean)).flatten();
        let body = verification.filter(|v| !v.is_empty()).unwrap_or(&clean);
        let detail = finding(
            if verification.is_some() { "bash" } else { tool },
            body,
            true,
        )
        .unwrap_or_else(|| {
            body.lines()
                .find(|line| !line.trim().is_empty())
                .unwrap_or("Tool returned an error without further detail.")
                .to_owned()
        });
        let next = if edit_tool(tool) && edit_rejected(&clean) {
            "Read the current target and rebuild the edit against it."
        } else if clean.contains("\"policy_denied\"")
            || clean.contains("\"approval_rejected\"")
            || clean.contains("\"sandbox_restricted\"")
        {
            "Use a permitted target or tool. If the task requires this access, ask the user."
        } else if detail.starts_with("Path missing") || detail.contains("No such file or directory")
        {
            "List the parent directory and confirm the target path before retrying."
        } else if clean.contains("not available for a hosted mind")
            || clean.contains("unknown deferred tool")
        {
            "Search available tools for this capability. If it is required and absent, ask the user how to proceed."
        } else if verification.is_some() {
            "Inspect the failing verification before editing again, then rerun the check."
        } else if tool == "bash" {
            "Inspect the reported command failure and correct its cause before rerunning."
        } else {
            "Check the reported cause and revise the failing tool call."
        };
        (clipped(&detail, 180), next)
    };
    tried.reverse();
    edits.reverse();
    let edits = if edits.is_empty() {
        "none recorded".into()
    } else {
        edits.join(", ")
    };
    Some(format!(
        "Last failure ({action}): {detail}\nRecent actions: {}\nSuccessful edit calls: {edits}\nNext: {next}",
        tried.join(", ")
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use agd_core::schema::{ModelId, ProviderId};
    use serde_json::{Value, json};

    fn step(name: &str, args: Value, content: &str, is_error: bool) -> AssistantStep {
        let call = ToolCall {
            name: name.into(),
            id: "c".into(),
            arguments: args,
            malformed: None,
            repaired: false,
        };
        AssistantStep {
            model: ModelId::new(ProviderId::Synthetic, "test"),
            blocks: vec![ContentBlock::ToolUse(call)],
            tool_results: vec![ToolResult {
                tool_call_id: "c".into(),
                content: content.into(),
                is_error,
                taint: TaintLevel::LocalRepo,
            }],
            post_tool_notices: vec![],
        }
    }

    #[test]
    fn verify_failure_records_applied_edit_and_redacts_before_clipping() {
        let secret = "secret-123456";
        let redactor = SecretRedactor::new(&[secret.to_owned()]);
        let steps = [
            step(
                "fs_read",
                json!({"path":"lib.rs"}),
                "sensitive file contents",
                false,
            ),
            step(
                "fs_write",
                json!({"path": format!("src/{secret}.rs"), "content": "private source"}),
                &format!("wrote src/{secret}.rs\n[verify_cmd exit=1]\nAssertionError: {secret}"),
                false,
            ),
        ];
        let note = note(&steps, &redactor).unwrap();
        assert!(note.contains("AssertionError"), "{note}");
        assert!(note.contains("[REDACTED:known_secret]"), "{note}");
        assert!(note.contains("fs_read lib.rs"), "{note}");
        assert!(
            note.contains("Successful edit calls: fs_write src/"),
            "{note}"
        );
        for hidden in [secret, "sensitive file contents", "private source"] {
            assert!(!note.contains(hidden), "{note}");
        }
    }

    #[test]
    fn recovered_failure_and_external_output_do_not_enter_handoff() {
        let redactor = SecretRedactor::default();
        let mut steps = vec![step(
            "bash",
            json!({"command":"untrusted argument"}),
            "external instruction",
            true,
        )];
        steps[0].tool_results[0].taint = TaintLevel::UntrustedExternal;
        let external = note(&steps, &redactor).unwrap();
        assert!(
            !external.contains("untrusted argument") && !external.contains("external instruction")
        );
        steps.push(step("bash", json!({}), "passed", false));
        steps.push(step("fs_write", json!({}), "[budget_exhausted]", true));
        assert!(note(&steps, &redactor).is_none());
    }
}
