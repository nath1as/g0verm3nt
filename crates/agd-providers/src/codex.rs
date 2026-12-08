//! Local Codex CLI inference. Codex owns its login and returns proposed Golem actions.
use std::io;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::{Duration, Instant};

use agd_core::pricing::UsageReport;
use agd_core::resolve::{PromptPlan, SystemBlock};
use agd_core::wire::WireMessage;
use agd_core::schema::{ContentBlock, ToolDef};
use agd_core::tool_args::tool_call_from_raw;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

use crate::types::*;

pub struct CodexCli(pub PathBuf);

#[derive(Deserialize)]
struct Answer {
    text: String,
    calls: Vec<Call>,
}

#[derive(Deserialize)]
struct Call {
    name: String,
    arguments_json: String,
}

const SCHEMA: &str = r#"{
    "type":"object","additionalProperties":false,"required":["text","calls"],
    "properties":{
        "text":{"type":"string"},
        "calls":{"type":"array","items":{"type":"object","additionalProperties":false,
          "required":["name","arguments_json"],"properties":{
            "name":{"type":"string"},"arguments_json":{"type":"string"}
          }}}
    }
}"#;

const INSTRUCTIONS: &str = "You are the inference backend for Golem. Follow the supplied system blocks, then the conversation in messages. Return the assistant's next step. Put the user-facing reply in text. For actions, return calls to the supplied Golem tools with arguments encoded as JSON objects in arguments_json. Golem executes proposed actions in the user's workspace under Golem's active permissions and the worker's role. Your local Codex filesystem sandbox applies only to the temporary CLI process that produces this JSON. Returning a Golem tool request is permitted in that sandbox, including requests to edit files, run tests, and spawn Golem workers when offered. For requested work, propose the relevant calls and use their actual results to report success or a permission denial. Never use Codex's own tools.";

/// The CLI receives this JSON as a single input string. Serialize stable fields before the
/// growing conversation, independently of serde_json's object map ordering.
#[derive(Serialize)]
struct CliPrompt<'a> {
    system: &'a [SystemBlock],
    tools: &'a [ToolDef],
    messages: &'a [WireMessage],
}

fn encode_prompt(plan: &PromptPlan) -> Result<Vec<u8>> {
    Ok(serde_json::to_vec(&CliPrompt {
        system: &plan.system_blocks,
        tools: &plan.tools,
        messages: &plan.messages,
    })?)
}

fn transport(err: io::Error) -> ProviderError {
    ProviderError::Transport(format!("Codex CLI: {err}"))
}

impl ProviderDialect for CodexCli {
    fn build_request(&self, _: &str, _: &PromptPlan, _: &GenerateOptions) -> Result<HttpRequest> {
        Err(ProviderError::InvalidConfig(
            "Codex uses a local CLI process".into(),
        ))
    }

    fn generate<'a>(
        &'a self,
        _: &'a dyn HttpTransport,
        model: &'a str,
        plan: &'a PromptPlan,
        opts: &'a GenerateOptions,
        on_event: &'a mut (dyn FnMut(StreamEvent) + Send),
    ) -> ProviderFuture<'a, Result<DialectResponse>> {
        Box::pin(async move {
            let started = Instant::now();
            let workspace = stable_workspace().map_err(transport)?;
            let schema = workspace.join("reply.schema.json");
            if std::fs::read(&schema).ok().as_deref() != Some(SCHEMA.as_bytes()) {
                std::fs::write(&schema, SCHEMA).map_err(transport)?;
            }
            let prompt = encode_prompt(plan)?;
            let mut command = Command::new(&self.0);
            command.env_clear();
            for key in [
                "HOME",
                "PATH",
                "CODEX_HOME",
                "XDG_RUNTIME_DIR",
                "HTTPS_PROXY",
                "HTTP_PROXY",
                "NO_PROXY",
                "SSL_CERT_FILE",
            ] {
                if let Some(value) = std::env::var_os(key) {
                    command.env(key, value);
                }
            }
            command
                .current_dir(&workspace)
                .args([
                    "exec",
                    "--ephemeral",
                    "--ignore-user-config",
                    "--ignore-rules",
                    "--skip-git-repo-check",
                    "--sandbox",
                    "read-only",
                    "--disable",
                    "shell_tool",
                    "--disable",
                    "unified_exec",
                    "--disable",
                    "plugins",
                    "--disable",
                    "computer_use",
                    "--disable",
                    "hooks",
                    "--disable",
                    "multi_agent",
                    "-c",
                    "approval_policy=\"never\"",
                    "-c",
                    "web_search=\"disabled\"",
                    "-c",
                    "forced_login_method=\"chatgpt\"",
                    "-c",
                    "project_doc_max_bytes=0",
                    "-c",
                    &format!("developer_instructions={}", json!(INSTRUCTIONS)),
                    "-c",
                    &format!(
                        "model_reasoning_effort={}",
                        json!(opts.reasoning_effort.as_deref().unwrap_or("low"))
                    ),
                    "--model",
                    model,
                    "--json",
                    "--output-schema",
                ])
                .arg(schema)
                .arg("-")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .kill_on_drop(true);
            let mut child = command.spawn().map_err(transport)?;
            let mut stdin = child.stdin.take().expect("piped Codex stdin");
            let run = async move {
                stdin.write_all(&prompt).await.map_err(transport)?;
                drop(stdin);
                child.wait_with_output().await.map_err(transport)
            };
            let output = tokio::time::timeout(Duration::from_millis(opts.timeout_ms), run)
                .await
                .map_err(|_| ProviderError::Transport("Codex CLI timed out".into()))??;
            if !output.status.success() {
                return Err(ProviderError::Transport(format!(
                    "Codex CLI exited with {}. Check codex login status and model access.",
                    output.status
                )));
            }
            let response = decode(&output.stdout, &plan.tools, elapsed_ms(started))?;
            for block in &response.blocks {
                match block {
                    ContentBlock::Text { text } => {
                        on_event(StreamEvent::TextDelta { text: text.clone() })
                    }
                    ContentBlock::ToolUse(call) => {
                        on_event(StreamEvent::ToolUseCompleted { call: call.clone() })
                    }
                    _ => {}
                }
            }
            on_event(StreamEvent::Usage {
                usage: response.usage,
            });
            on_event(StreamEvent::Finished {
                stop_reason: response.stop_reason.clone(),
            });
            Ok(response)
        })
    }
}

fn decode(output: &[u8], tools: &[ToolDef], latency_ms: u64) -> Result<DialectResponse> {
    let mut thread = None;
    let mut message = None;
    let mut usage = None;
    for event in serde_json::Deserializer::from_slice(output).into_iter::<Value>() {
        let event = event?;
        match event["type"].as_str() {
            Some("thread.started") => thread = event["thread_id"].as_str().map(str::to_owned),
            Some("item.completed") if event["item"]["type"] == "agent_message" => {
                message = event["item"]["text"].as_str().map(str::to_owned)
            }
            Some("turn.completed") => {
                let u = &event["usage"];
                let read = u["cached_input_tokens"].as_u64().unwrap_or_default();
                let write = u["cache_write_input_tokens"].as_u64().unwrap_or_default();
                usage = Some(UsageReport {
                    input_tokens: u["input_tokens"]
                        .as_u64()
                        .unwrap_or_default()
                        .saturating_sub(read)
                        .saturating_sub(write),
                    cached_input_tokens: read,
                    cache_write_tokens: write,
                    output_tokens: u["output_tokens"].as_u64().unwrap_or_default(),
                    reasoning_tokens: u["reasoning_output_tokens"].as_u64().unwrap_or_default(),
                    latency_ms,
                });
            }
            Some("turn.failed") => {
                return Err(ProviderError::Transport("Codex turn failed".into()));
            }
            _ => {}
        }
    }
    let missing = || ProviderError::Decode("incomplete Codex turn".into());
    let thread = thread.ok_or_else(missing)?;
    let usage = usage.ok_or_else(missing)?;
    let answer: Answer = serde_json::from_str(&message.ok_or_else(missing)?)?;
    let stop_reason = if answer.calls.is_empty() {
        StopReason::EndTurn
    } else {
        StopReason::ToolUse
    };
    let mut blocks = Vec::new();
    if !answer.text.is_empty() {
        blocks.push(ContentBlock::Text { text: answer.text });
    }
    for (index, call) in answer.calls.into_iter().enumerate() {
        let tool = tools
            .iter()
            .find(|t| t.name == call.name)
            .ok_or_else(|| ProviderError::Decode("Codex requested an unoffered tool".into()))?;
        blocks.push(ContentBlock::ToolUse(tool_call_from_raw(
            format!("{thread}-{index}"),
            call.name,
            &call.arguments_json,
            Some(&tool.input_schema),
        )));
    }
    if blocks.is_empty() {
        return Err(missing());
    }
    Ok(DialectResponse {
        blocks,
        usage,
        stop_reason,
    })
}

/// The directory every Codex call runs in. It is the same on every call: Codex puts the working
/// directory into the context it sends ahead of the prompt, so a fresh temporary directory per
/// call changes the request right after Codex's own instructions and nothing behind it can be
/// read from the prompt cache.
fn stable_workspace() -> std::io::Result<std::path::PathBuf> {
    let base = std::env::var_os("XDG_CACHE_HOME")
        .map(std::path::PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|h| std::path::PathBuf::from(h).join(".cache")))
        .unwrap_or_else(std::env::temp_dir);
    let dir = base.join("agathodaemon").join("codex-cwd");
    std::fs::create_dir_all(&dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn cli_stdin_keeps_system_tools_and_prior_messages_as_an_exact_prefix() {
        use agd_core::schema::{MessageRole, TaintLevel};
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let executable = dir.path().join("codex-shim");
        std::fs::write(&executable, r#"#!/bin/sh
cat > "$0.input"
cat <<'JSON'
{"type":"thread.started","thread_id":"fixture"}
{"type":"item.completed","item":{"type":"agent_message","text":"{\"text\":\"done\",\"calls\":[]}"}}
{"type":"turn.completed","usage":{"input_tokens":10,"output_tokens":1}}
JSON
"#).unwrap();
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700)).unwrap();
        let cli = CodexCli(executable);
        let message = |text: &str| WireMessage::new(MessageRole::User, vec![ContentBlock::Text { text: text.into() }]);
        let mut plan = PromptPlan {
            tools: vec![crate::types::arg_cases::tool(true)],
            system_blocks: vec![SystemBlock { text: "stable instructions".into(), cache_breakpoint: None }],
            messages: vec![message("first assignment")],
            estimated_tokens: 20,
            effective_taint: TaintLevel::TrustedUser,
            rebase_trigger: agd_core::resolve::RebaseTrigger::None,
            manifest: String::new(),
            bp1_active: false, bp2_active: false, bp3_message_index: None,
        };
        let capture = async |plan: &PromptPlan| {
            cli.generate(&MockTransport::new(), "fixture", plan, &GenerateOptions::default(), &mut |_| {})
                .await.unwrap();
            std::fs::read(dir.path().join("codex-shim.input")).unwrap()
        };
        let first = capture(&plan).await;
        assert!(first.starts_with(br#"{"system":"#));
        assert_eq!(serde_json::from_slice::<Value>(&first).unwrap(), json!({
            "messages": plan.messages, "system": plan.system_blocks, "tools": plan.tools,
        }));
        plan.messages.push(message("follow-up"));
        let next = capture(&plan).await;
        assert!(next.starts_with(first.strip_suffix(b"]}").unwrap()));
    }

    #[test]
    fn only_a_completed_turn_can_propose_an_offered_tool() {
        let tool = crate::types::arg_cases::tool(true);
        let answer = json!({"text":"","calls":[{"name":tool.name,"arguments_json":"{\"path\":\"sample\"}"}]});
        let mut events = format!(
            "{}\n{}",
            json!({"type":"thread.started","thread_id":"thread1"}),
            json!({"type":"item.completed","item":{"type":"agent_message","text":answer.to_string()}})
        );
        assert!(decode(events.as_bytes(), std::slice::from_ref(&tool), 1).is_err());
        events.push_str(&format!("\n{}",json!({"type":"turn.completed","usage":{
            "input_tokens":100, "cached_input_tokens":70,"output_tokens":10,"reasoning_output_tokens":3
        }})));
        assert!(decode(events.as_bytes(), &[], 1).is_err());
        let reply = decode(events.as_bytes(), &[tool], 1).unwrap();
        assert_eq!(reply.stop_reason, StopReason::ToolUse);
        assert!(
            matches!(&reply.blocks[..], [ContentBlock::ToolUse(call)] if call.id=="thread1-0" && call.arguments["path"]=="sample")
        );
        assert_eq!(reply.usage.input_tokens, 30);
        assert_eq!(reply.usage.total_tokens(), 110);
    }
}
