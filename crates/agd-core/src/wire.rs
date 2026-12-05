//! Provider-neutral Wire State Machine projecting [`StreamExchange`]s into valid [`WireMessage`]s.
//!
//! Enforces strict `user`/`assistant` alternation, 1:1 `tool_use` <-> `tool_result` ID pairing,
//! post-tool-result notice folding, blocked-`Stop` draft retention, model-pinned cryptographic
//! reasoning blocks, and multimodal image retention / vision downgrade.

use std::collections::HashSet;

use serde::{Deserialize, Serialize};

use crate::schema::{
    ContentBlock, CoreError, ImageAttachment, MessageRole, ModelId, Result, StreamExchange,
    TaintLevel, ToolResult, TurnOutcome,
};

/// Explicit KV-cache breakpoint tier attached to materialized prompt segments.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CacheBreakpoint {
    Tier0,
    Tier1,
    RollingTier2,
}

/// Provider-neutral message emitted by the Wire State Machine.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WireMessage {
    pub role: MessageRole,
    pub blocks: Vec<ContentBlock>,
    pub cache_breakpoint: Option<CacheBreakpoint>,
}

impl WireMessage {
    /// Construct a message with no cache breakpoint attached.
    pub fn new(role: MessageRole, blocks: Vec<ContentBlock>) -> Self {
        Self {
            role,
            blocks,
            cache_breakpoint: None,
        }
    }
}

/// Projection options governing reasoning compatibility, vision support, and open tool loops.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireOptions {
    pub target_model: ModelId,
    pub supports_vision: bool,
    pub max_recent_image_exchanges: usize,
    pub open_tool_loop_model: Option<ModelId>,
}

impl WireOptions {
    /// Create projection options for `target_model` with vision enabled and a 2-exchange image window.
    pub fn new(target_model: ModelId) -> Self {
        Self {
            target_model,
            supports_vision: true,
            max_recent_image_exchanges: 2,
            open_tool_loop_model: None,
        }
    }
}

/// Project chronological `StreamExchange`s into strictly valid, provider-neutral `WireMessage`s.
pub fn project_exchanges(
    exchanges: &[StreamExchange],
    opts: &WireOptions,
) -> Result<Vec<WireMessage>> {
    if let Some(loop_model) = &opts.open_tool_loop_model
        && loop_model != &opts.target_model
    {
        return Err(CoreError::WireInvariant(format!(
            "cannot switch model mid-tool-loop from {:?}:{} to {:?}:{}",
            loop_model.provider, loop_model.model, opts.target_model.provider, opts.target_model.model
        )));
    }

    let total_exchanges = exchanges.len();
    let recent_image_start = total_exchanges.saturating_sub(opts.max_recent_image_exchanges);
    let mut out: Vec<WireMessage> = Vec::new();

    for (idx, exchange) in exchanges.iter().enumerate() {
        let keep_raw_images = opts.supports_vision && idx >= recent_image_start;

        // 1. Project the user turn boundary (`pre_turn_context`, `user_text`, `images`).
        let mut user_blocks = Vec::new();
        if let Some(pre_turn) = &exchange.pre_turn_context
            && !pre_turn.is_empty()
        {
            user_blocks.push(ContentBlock::Text {
                text: pre_turn.clone(),
            });
        }
        if !exchange.user_text.is_empty() {
            user_blocks.push(ContentBlock::Text {
                text: exchange.user_text.clone(),
            });
        }
        for img in &exchange.images {
            user_blocks.push(render_image(img, keep_raw_images));
        }
        push_user_blocks(&mut out, user_blocks);

        // 2. Project each assistant step and its paired tool results / post-tool notices.
        for step in &exchange.steps {
            let mut assistant_blocks = Vec::new();
            let mut expected_tool_ids: Vec<String> = Vec::new();
            let mut seen_tool_ids: HashSet<String> = HashSet::new();
            let step_matches_target = step.model == opts.target_model;

            for block in &step.blocks {
                match block {
                    ContentBlock::Text { text } => {
                        if !text.is_empty() {
                            assistant_blocks.push(ContentBlock::Text { text: text.clone() });
                        }
                    }
                    ContentBlock::Reasoning(blob) => {
                        if step_matches_target && blob.matches_model(&opts.target_model) {
                            assistant_blocks.push(ContentBlock::Reasoning(blob.clone()));
                        }
                    }
                    ContentBlock::ToolUse(call) => {
                        if !seen_tool_ids.insert(call.id.clone()) {
                            return Err(CoreError::WireInvariant(format!(
                                "duplicate tool_use id '{}' in exchange {}",
                                call.id, exchange.seq
                            )));
                        }
                        expected_tool_ids.push(call.id.clone());
                        assistant_blocks.push(ContentBlock::ToolUse(call.clone()));
                    }
                    ContentBlock::ToolResult(_) => {
                        // Tool results never belong inside an Assistant message; ignore malformed entries.
                    }
                    ContentBlock::Image(img) => {
                        assistant_blocks.push(render_image(img, keep_raw_images));
                    }
                }
            }

            if assistant_blocks.is_empty() {
                // Skip empty assistant steps (e.g. after stripping foreign reasoning),
                // dropping any orphan tool results while preserving post-tool notices.
                fold_notices(&mut out, &step.post_tool_notices);
                continue;
            }

            push_assistant_blocks(&mut out, assistant_blocks);

            let mut closing_user_blocks = Vec::new();
            for tool_call_id in expected_tool_ids {
                let resolved = step
                    .tool_results
                    .iter()
                    .find(|r| r.tool_call_id == tool_call_id)
                    .cloned()
                    .unwrap_or_else(|| {
                        synthesize_missing_tool_result(tool_call_id, &exchange.outcome)
                    });
                closing_user_blocks.push(ContentBlock::ToolResult(resolved));
            }

            for notice in &step.post_tool_notices {
                if !notice.is_empty() {
                    closing_user_blocks.push(ContentBlock::Text {
                        text: notice.clone(),
                    });
                }
            }

            push_user_blocks(&mut out, closing_user_blocks);
        }

        // 3. Keep blocked Stop drafts intact and append the redirect User boundary.
        if let TurnOutcome::BlockedByStop { reason } = &exchange.outcome {
            push_user_blocks(
                &mut out,
                vec![ContentBlock::Text {
                    text: format!("[stop_hook_redirect] {reason}"),
                }],
            );
        }
    }

    validate_wire_messages(&out)?;
    Ok(out)
}

/// Validate strict alternation, non-empty messages, and 1:1 `tool_use` <-> `tool_result` pairing.
pub fn validate_wire_messages(messages: &[WireMessage]) -> Result<()> {
    let mut seen_conversation_role = false;
    let mut prev_role: Option<MessageRole> = None;
    let mut pending_tool_ids: Vec<String> = Vec::new();

    for (idx, msg) in messages.iter().enumerate() {
        if msg.blocks.is_empty() {
            return Err(CoreError::WireInvariant(format!(
                "wire message at index {idx} has empty blocks"
            )));
        }

        match msg.role {
            MessageRole::Tool => {
                return Err(CoreError::WireInvariant(format!(
                    "unexpected MessageRole::Tool at index {idx}"
                )));
            }
            MessageRole::System => {
                if seen_conversation_role {
                    return Err(CoreError::WireInvariant(format!(
                        "system message at index {idx} appears after conversation started"
                    )));
                }
                for block in &msg.blocks {
                    if matches!(
                        block,
                        ContentBlock::ToolUse(_)
                            | ContentBlock::ToolResult(_)
                            | ContentBlock::Reasoning(_)
                    ) {
                        return Err(CoreError::WireInvariant(format!(
                            "invalid tool/reasoning block inside system message at index {idx}"
                        )));
                    }
                }
            }
            MessageRole::User => {
                seen_conversation_role = true;
                if prev_role == Some(MessageRole::User) {
                    return Err(CoreError::WireInvariant(format!(
                        "consecutive User messages at index {idx}"
                    )));
                }

                let mut expected_set: HashSet<&str> =
                    pending_tool_ids.iter().map(String::as_str).collect();

                for block in &msg.blocks {
                    match block {
                        ContentBlock::ToolResult(tr) => {
                            if !expected_set.remove(tr.tool_call_id.as_str()) {
                                return Err(CoreError::WireInvariant(format!(
                                    "orphan or duplicate tool_result '{}' at index {idx}",
                                    tr.tool_call_id
                                )));
                            }
                        }
                        ContentBlock::ToolUse(_) | ContentBlock::Reasoning(_) => {
                            return Err(CoreError::WireInvariant(format!(
                                "invalid assistant block inside User message at index {idx}"
                            )));
                        }
                        ContentBlock::Text { .. } | ContentBlock::Image(_) => {}
                    }
                }

                if !expected_set.is_empty() {
                    return Err(CoreError::WireInvariant(format!(
                        "unfulfilled tool_use IDs at User message index {idx}: {:?}",
                        expected_set
                    )));
                }
                pending_tool_ids.clear();
                prev_role = Some(MessageRole::User);
            }
            MessageRole::Assistant => {
                seen_conversation_role = true;
                if prev_role == Some(MessageRole::Assistant) {
                    return Err(CoreError::WireInvariant(format!(
                        "consecutive Assistant messages at index {idx}"
                    )));
                }
                if !pending_tool_ids.is_empty() {
                    return Err(CoreError::WireInvariant(format!(
                        "unfulfilled tool_use IDs before Assistant message at index {idx}: {:?}",
                        pending_tool_ids
                    )));
                }

                let mut step_ids: HashSet<&str> = HashSet::new();
                for block in &msg.blocks {
                    match block {
                        ContentBlock::ToolUse(call) => {
                            if !step_ids.insert(call.id.as_str()) {
                                return Err(CoreError::WireInvariant(format!(
                                    "duplicate tool_use id '{}' at Assistant message index {idx}",
                                    call.id
                                )));
                            }
                            pending_tool_ids.push(call.id.clone());
                        }
                        ContentBlock::ToolResult(_) => {
                            return Err(CoreError::WireInvariant(format!(
                                "tool_result block inside Assistant message at index {idx}"
                            )));
                        }
                        ContentBlock::Text { .. }
                        | ContentBlock::Reasoning(_)
                        | ContentBlock::Image(_) => {}
                    }
                }

                prev_role = Some(MessageRole::Assistant);
            }
        }
    }

    if !pending_tool_ids.is_empty() {
        return Err(CoreError::WireInvariant(format!(
            "trailing unfulfilled tool_use IDs: {:?}",
            pending_tool_ids
        )));
    }

    Ok(())
}

fn render_image(img: &ImageAttachment, keep_raw: bool) -> ContentBlock {
    if keep_raw {
        ContentBlock::Image(img.clone())
    } else {
        ContentBlock::Text {
            text: format!(
                "[image:{} {}x{} ({}): {}]",
                img.id, img.width, img.height, img.media_type, img.caption
            ),
        }
    }
}

fn synthesize_missing_tool_result(tool_call_id: String, outcome: &TurnOutcome) -> ToolResult {
    let content = match outcome {
        TurnOutcome::CancelledBySteer => "[cancelled_by_steer]",
        TurnOutcome::InterruptedByCrash => "[indeterminate_after_crash]",
        _ => "[missing_tool_result]",
    };
    ToolResult {
        tool_call_id,
        content: content.to_string(),
        is_error: true,
        taint: TaintLevel::TrustedUser,
    }
}

fn fold_notices(out: &mut Vec<WireMessage>, notices: &[String]) {
    let blocks: Vec<ContentBlock> = notices
        .iter()
        .filter(|n| !n.is_empty())
        .map(|n| ContentBlock::Text { text: n.clone() })
        .collect();
    push_user_blocks(out, blocks);
}

fn push_user_blocks(out: &mut Vec<WireMessage>, blocks: Vec<ContentBlock>) {
    if blocks.is_empty() {
        return;
    }
    match out.last_mut() {
        Some(last) if last.role == MessageRole::User => {
            last.blocks.extend(blocks);
        }
        _ => {
            out.push(WireMessage::new(MessageRole::User, blocks));
        }
    }
}

fn push_assistant_blocks(out: &mut Vec<WireMessage>, blocks: Vec<ContentBlock>) {
    if blocks.is_empty() {
        return;
    }
    match out.last_mut() {
        Some(last) if last.role == MessageRole::Assistant => {
            last.blocks.extend(blocks);
        }
        _ => {
            out.push(WireMessage::new(MessageRole::Assistant, blocks));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::{
        AssistantStep, InputSource, ProviderId, ReasoningBlob, ReasoningKind, ToolCall,
    };

    fn anthropic_sonnet() -> ModelId {
        ModelId::new(ProviderId::Anthropic, "claude-sonnet-4-6")
    }

    fn openai_gpt() -> ModelId {
        ModelId::new(ProviderId::OpenAi, "gpt-5")
    }

    fn make_exchange(seq: u64, user_text: &str, steps: Vec<AssistantStep>, outcome: TurnOutcome) -> StreamExchange {
        StreamExchange {
            node: None,
            seq,
            source: InputSource::InteractiveUser,
            user_text: user_text.to_string(),
            pre_turn_context: None,
            images: Vec::new(),
            taint: TaintLevel::TrustedUser,
            steps,
            outcome,
            timestamp_ms: 1_000 + seq,
        }
    }

    fn make_image(id: &str, caption: &str) -> ImageAttachment {
        ImageAttachment {
            id: id.to_string(),
            media_type: "image/png".to_string(),
            width: 800,
            height: 600,
            bytes_len: 1024,
            caption: caption.to_string(),
            data_base64: Some("AAAA".to_string()),
        }
    }

    #[test]
    fn steer_cancellation_synthesizes_cancelled_by_steer_and_coalesces_next_user() {
        let model = anthropic_sonnet();
        let ex1 = make_exchange(
            1,
            "run tools",
            vec![AssistantStep {
                model: model.clone(),
                blocks: vec![
                    ContentBlock::ToolUse(ToolCall {
                        id: "c1".into(),
                        name: "bash".into(),
                        arguments: serde_json::json!({"cmd": "ls"}),
                        malformed: None,
                        repaired: false,
                    }),
                    ContentBlock::ToolUse(ToolCall {
                        id: "c2".into(),
                        name: "bash".into(),
                        arguments: serde_json::json!({"cmd": "pwd"}),
                        malformed: None,
                        repaired: false,
                    }),
                ],
                tool_results: vec![ToolResult {
                    tool_call_id: "c1".into(),
                    content: "ok".into(),
                    is_error: false,
                    taint: TaintLevel::LocalRepo,
                }],
                post_tool_notices: vec!["[turn_diff] edited a.rs".into()],
            }],
            TurnOutcome::CancelledBySteer,
        );
        let ex2 = make_exchange(2, "stop and do tests", vec![], TurnOutcome::Completed);

        let msgs = project_exchanges(&[ex1, ex2], &WireOptions::new(model)).unwrap();
        validate_wire_messages(&msgs).unwrap();

        assert_eq!(msgs.len(), 3);
        assert_eq!(msgs[0].role, MessageRole::User);
        assert_eq!(msgs[1].role, MessageRole::Assistant);
        assert_eq!(msgs[2].role, MessageRole::User);

        assert_eq!(
            msgs[2].blocks,
            vec![
                ContentBlock::ToolResult(ToolResult {
                    tool_call_id: "c1".into(),
                    content: "ok".into(),
                    is_error: false,
                    taint: TaintLevel::LocalRepo,
                }),
                ContentBlock::ToolResult(ToolResult {
                    tool_call_id: "c2".into(),
                    content: "[cancelled_by_steer]".into(),
                    is_error: true,
                    taint: TaintLevel::TrustedUser,
                }),
                ContentBlock::Text {
                    text: "[turn_diff] edited a.rs".into(),
                },
                ContentBlock::Text {
                    text: "stop and do tests".into(),
                },
            ]
        );
    }

    #[test]
    fn crash_recovery_synthesizes_indeterminate_after_crash() {
        let model = anthropic_sonnet();
        let ex = make_exchange(
            1,
            "run build",
            vec![AssistantStep {
                model: model.clone(),
                blocks: vec![ContentBlock::ToolUse(ToolCall {
                    id: "t1".into(),
                    name: "bash".into(),
                    arguments: serde_json::json!({}),
                    malformed: None,
                    repaired: false,
                })],
                tool_results: vec![],
                post_tool_notices: vec![],
            }],
            TurnOutcome::InterruptedByCrash,
        );

        let msgs = project_exchanges(&[ex], &WireOptions::new(model)).unwrap();
        assert_eq!(msgs.len(), 3);
        assert_eq!(
            msgs[2].blocks,
            vec![ContentBlock::ToolResult(ToolResult {
                tool_call_id: "t1".into(),
                content: "[indeterminate_after_crash]".into(),
                is_error: true,
                taint: TaintLevel::TrustedUser,
            })]
        );
    }

    #[test]
    fn missing_tool_result_on_completed_turn_and_orphan_results_are_handled() {
        let model = anthropic_sonnet();
        let ex = make_exchange(
            1,
            "check",
            vec![AssistantStep {
                model: model.clone(),
                blocks: vec![ContentBlock::ToolUse(ToolCall {
                    id: "valid_id".into(),
                    name: "read".into(),
                    arguments: serde_json::json!({}),
                    malformed: None,
                    repaired: false,
                })],
                tool_results: vec![ToolResult {
                    tool_call_id: "orphan_id".into(),
                    content: "should drop".into(),
                    is_error: false,
                    taint: TaintLevel::UntrustedExternal,
                }],
                post_tool_notices: vec!["notice after".into()],
            }],
            TurnOutcome::Completed,
        );

        let msgs = project_exchanges(&[ex], &WireOptions::new(model)).unwrap();
        assert_eq!(msgs.len(), 3);
        assert_eq!(
            msgs[2].blocks,
            vec![
                ContentBlock::ToolResult(ToolResult {
                    tool_call_id: "valid_id".into(),
                    content: "[missing_tool_result]".into(),
                    is_error: true,
                    taint: TaintLevel::TrustedUser,
                }),
                ContentBlock::Text {
                    text: "notice after".into(),
                },
            ]
        );
    }

    #[test]
    fn cross_model_reasoning_is_stripped_and_empty_assistant_steps_are_skipped() {
        let model_a = anthropic_sonnet();
        let model_b = openai_gpt();

        let ex1 = make_exchange(
            1,
            "first prompt",
            vec![
                AssistantStep {
                    model: model_a.clone(),
                    blocks: vec![ContentBlock::Reasoning(ReasoningBlob {
                        provider: model_a.provider,
                        model: model_a.model.clone(),
                        kind: ReasoningKind::AnthropicThinking,
                        payload: "secret thoughts".into(),
                        signature: Some("sig1".into()),
                    })],
                    tool_results: vec![],
                    post_tool_notices: vec![],
                },
                AssistantStep {
                    model: model_a.clone(),
                    blocks: vec![
                        ContentBlock::Reasoning(ReasoningBlob {
                            provider: model_a.provider,
                            model: model_a.model.clone(),
                            kind: ReasoningKind::AnthropicThinking,
                            payload: "more thoughts".into(),
                            signature: Some("sig2".into()),
                        }),
                        ContentBlock::Text {
                            text: "answer from A".into(),
                        },
                    ],
                    tool_results: vec![],
                    post_tool_notices: vec![],
                },
            ],
            TurnOutcome::Completed,
        );

        let ex2 = make_exchange(
            2,
            "second prompt",
            vec![AssistantStep {
                model: model_b.clone(),
                blocks: vec![
                    ContentBlock::Reasoning(ReasoningBlob {
                        provider: model_b.provider,
                        model: model_b.model.clone(),
                        kind: ReasoningKind::OpenAiEncrypted,
                        payload: "enc_b".into(),
                        signature: None,
                    }),
                    ContentBlock::Text {
                        text: "answer from B".into(),
                    },
                ],
                tool_results: vec![],
                post_tool_notices: vec![],
            }],
            TurnOutcome::Completed,
        );

        let msgs = project_exchanges(&[ex1, ex2], &WireOptions::new(model_b)).unwrap();
        assert_eq!(msgs.len(), 4);
        assert_eq!(
            msgs[1].blocks,
            vec![ContentBlock::Text {
                text: "answer from A".into(),
            }]
        );
        assert_eq!(msgs[3].blocks.len(), 2);
        assert!(matches!(msgs[3].blocks[0], ContentBlock::Reasoning(_)));
    }

    #[test]
    fn open_tool_loop_rejects_model_switch() {
        let model_a = anthropic_sonnet();
        let model_b = openai_gpt();
        let ex = make_exchange(
            1,
            "working",
            vec![AssistantStep {
                model: model_a.clone(),
                blocks: vec![ContentBlock::ToolUse(ToolCall {
                    id: "call_1".into(),
                    name: "read".into(),
                    arguments: serde_json::json!({}),
                    malformed: None,
                    repaired: false,
                })],
                tool_results: vec![ToolResult {
                    tool_call_id: "call_1".into(),
                    content: "file".into(),
                    is_error: false,
                    taint: TaintLevel::LocalRepo,
                }],
                post_tool_notices: vec![],
            }],
            TurnOutcome::Completed,
        );

        let mut opts = WireOptions::new(model_b);
        opts.open_tool_loop_model = Some(model_a);

        let err = project_exchanges(&[ex], &opts).unwrap_err();
        assert!(matches!(err, CoreError::WireInvariant(_)));
    }

    #[test]
    fn blocked_stop_retains_draft_and_appends_redirect_user_message() {
        let model = anthropic_sonnet();
        let ex = make_exchange(
            1,
            "solve issue",
            vec![AssistantStep {
                model: model.clone(),
                blocks: vec![ContentBlock::Text {
                    text: "draft response".into(),
                }],
                tool_results: vec![],
                post_tool_notices: vec![],
            }],
            TurnOutcome::BlockedByStop {
                reason: "cargo test failed".into(),
            },
        );

        let msgs = project_exchanges(&[ex], &WireOptions::new(model)).unwrap();
        assert_eq!(msgs.len(), 3);
        assert_eq!(msgs[1].role, MessageRole::Assistant);
        assert_eq!(
            msgs[1].blocks,
            vec![ContentBlock::Text {
                text: "draft response".into(),
            }]
        );
        assert_eq!(msgs[2].role, MessageRole::User);
        assert_eq!(
            msgs[2].blocks,
            vec![ContentBlock::Text {
                text: "[stop_hook_redirect] cargo test failed".into(),
            }]
        );
    }

    #[test]
    fn multimodal_retention_keeps_last_n_and_downgrades_when_older_or_no_vision() {
        let model = anthropic_sonnet();
        let mut ex1 = make_exchange(1, "img 1", vec![], TurnOutcome::Completed);
        ex1.images = vec![make_image("img1", "old desktop")];
        ex1.steps.push(AssistantStep {
            model: model.clone(),
            blocks: vec![ContentBlock::Text { text: "ok1".into() }],
            tool_results: vec![],
            post_tool_notices: vec![],
        });

        let mut ex2 = make_exchange(2, "img 2", vec![], TurnOutcome::Completed);
        ex2.images = vec![make_image("img2", "recent 1")];
        ex2.steps.push(AssistantStep {
            model: model.clone(),
            blocks: vec![ContentBlock::Text { text: "ok2".into() }],
            tool_results: vec![],
            post_tool_notices: vec![],
        });

        let mut ex3 = make_exchange(3, "img 3", vec![], TurnOutcome::Completed);
        ex3.images = vec![make_image("img3", "recent 2")];

        let opts_vision = WireOptions::new(model.clone());
        let msgs = project_exchanges(&[ex1.clone(), ex2.clone(), ex3.clone()], &opts_vision).unwrap();
        assert_eq!(
            msgs[0].blocks[1],
            ContentBlock::Text {
                text: "[image:img1 800x600 (image/png): old desktop]".into(),
            }
        );
        assert!(matches!(msgs[2].blocks[1], ContentBlock::Image(_)));
        assert!(matches!(msgs[4].blocks[1], ContentBlock::Image(_)));

        let mut opts_no_vision = WireOptions::new(model);
        opts_no_vision.supports_vision = false;
        let msgs_no_vision = project_exchanges(&[ex1, ex2, ex3], &opts_no_vision).unwrap();
        assert_eq!(
            msgs_no_vision[2].blocks[1],
            ContentBlock::Text {
                text: "[image:img2 800x600 (image/png): recent 1]".into(),
            }
        );
        assert_eq!(
            msgs_no_vision[4].blocks[1],
            ContentBlock::Text {
                text: "[image:img3 800x600 (image/png): recent 2]".into(),
            }
        );
    }

    #[test]
    fn consecutive_user_exchanges_coalesce_and_never_emit_empty_messages() {
        let model = anthropic_sonnet();
        let ex1 = make_exchange(1, "", vec![], TurnOutcome::Completed);
        let ex2 = make_exchange(2, "hello", vec![], TurnOutcome::Completed);
        let ex3 = make_exchange(3, "follow up", vec![], TurnOutcome::Completed);

        let msgs = project_exchanges(&[ex1, ex2, ex3], &WireOptions::new(model)).unwrap();
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].role, MessageRole::User);
        assert_eq!(
            msgs[0].blocks,
            vec![
                ContentBlock::Text {
                    text: "hello".into(),
                },
                ContentBlock::Text {
                    text: "follow up".into(),
                },
            ]
        );
    }

    #[test]
    fn validate_wire_messages_rejects_broken_invariants() {
        // Consecutive user messages
        let bad_alt = vec![
            WireMessage::new(MessageRole::User, vec![ContentBlock::Text { text: "a".into() }]),
            WireMessage::new(MessageRole::User, vec![ContentBlock::Text { text: "b".into() }]),
        ];
        assert!(validate_wire_messages(&bad_alt).is_err());

        // Mismatched tool_use / tool_result IDs
        let bad_pair = vec![
            WireMessage::new(
                MessageRole::Assistant,
                vec![ContentBlock::ToolUse(ToolCall {
                    id: "expected".into(),
                    name: "bash".into(),
                    arguments: serde_json::json!({}),
                    malformed: None,
                    repaired: false,
                })],
            ),
            WireMessage::new(
                MessageRole::User,
                vec![ContentBlock::ToolResult(ToolResult {
                    tool_call_id: "wrong".into(),
                    content: "x".into(),
                    is_error: false,
                    taint: TaintLevel::TrustedUser,
                })],
            ),
        ];
        assert!(validate_wire_messages(&bad_pair).is_err());

        // Trailing unfulfilled tool_use
        let trailing = vec![WireMessage::new(
            MessageRole::Assistant,
            vec![ContentBlock::ToolUse(ToolCall {
                id: "open".into(),
                name: "bash".into(),
                arguments: serde_json::json!({}),
                malformed: None,
                repaired: false,
            })],
        )];
        assert!(validate_wire_messages(&trailing).is_err());

        // Empty message blocks
        let empty = vec![WireMessage::new(MessageRole::User, vec![])];
        assert!(validate_wire_messages(&empty).is_err());

        // MessageRole::Tool disallowed
        let tool_role = vec![WireMessage::new(
            MessageRole::Tool,
            vec![ContentBlock::Text { text: "x".into() }],
        )];
        assert!(validate_wire_messages(&tool_role).is_err());

        // System message mid-conversation disallowed
        let late_sys = vec![
            WireMessage::new(MessageRole::User, vec![ContentBlock::Text { text: "hi".into() }]),
            WireMessage::new(
                MessageRole::System,
                vec![ContentBlock::Text { text: "late".into() }],
            ),
        ];
        assert!(validate_wire_messages(&late_sys).is_err());
    }

    #[test]
    fn pre_turn_context_attaches_to_user_boundary() {
        let model = anthropic_sonnet();
        let mut ex = make_exchange(1, "do work", vec![], TurnOutcome::Completed);
        ex.pre_turn_context = Some("epoch context delta".into());

        let msgs = project_exchanges(&[ex], &WireOptions::new(model)).unwrap();
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].role, MessageRole::User);
        assert_eq!(
            msgs[0].blocks,
            vec![
                ContentBlock::Text {
                    text: "epoch context delta".into(),
                },
                ContentBlock::Text {
                    text: "do work".into(),
                },
            ]
        );
    }
}
