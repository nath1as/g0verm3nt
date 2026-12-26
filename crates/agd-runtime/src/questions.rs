//! Durable deferred questions. The issuing tool call supplies provenance and its owning
//! conversation node. Older text-only records get the same information from the saved turn.
use std::collections::HashMap;

use agd_core::backend::{ContinuumBackend, StoredFact};
use agd_core::schema::{
    ActionReceipt, ContentBlock, InputSource, Prop, ReceiptStatus, Result, ShardId, StreamExchange,
    TaintLevel,
};
use agd_proto::{ConversationNodeRef, PendingQuestion};
use serde::{Deserialize, Serialize};

pub(crate) const PREFIX: &str = "harness/questions/";

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Question {
    pub view: PendingQuestion,
    pub asked_seq: Option<u64>,
    #[serde(default)]
    pub asked_at_ms: Option<u64>,
    pub taint: TaintLevel,
}

tokio::task_local! {
    pub(crate) static ISSUING: (Option<u64>, HashMap<String, ConversationNodeRef>);
}

fn prompt_id(ex: &StreamExchange) -> String {
    ex.node
        .as_ref()
        .map(|n| n.id.clone())
        .unwrap_or_else(|| format!("legacy-{}", ex.seq))
}

/// Assign the same zero-based response ordinals used for streamed and recovered transcript
/// items. Standalone questions belong to their prompt, or the branch it explicitly addresses.
pub(crate) fn owners(
    ex: &StreamExchange,
    extra: &[ContentBlock],
) -> HashMap<String, ConversationNodeRef> {
    let prompt_id = prompt_id(ex);
    let branch = ex
        .node
        .as_ref()
        .and_then(|n| n.reply_to.clone())
        .unwrap_or_else(|| ConversationNodeRef::Prompt {
            id: prompt_id.clone(),
        });
    let mut result = HashMap::new();
    let mut next_index = 0;
    let mut text_open = false;
    for blocks in ex.steps.iter().map(|s| s.blocks.as_slice()).chain([extra]) {
        let mut response = None;
        for block in blocks {
            match block {
                ContentBlock::Text { text } if !text.is_empty() => {
                    if !text_open {
                        next_index += 1;
                        text_open = true;
                    }
                    response = Some(ConversationNodeRef::Response {
                        prompt_id: prompt_id.clone(),
                        index: next_index - 1,
                    });
                }
                ContentBlock::ToolUse(call) => {
                    text_open = false;
                    if call.name == "ask_user" {
                        result.insert(
                            call.id.clone(),
                            response.as_ref().unwrap_or(&branch).clone(),
                        );
                    }
                }
                _ => {}
            }
        }
    }
    result
}

fn receipt_matches(ex: &StreamExchange, call_id: &str, question_id: &str) -> bool {
    ex.steps
        .iter()
        .flat_map(|step| &step.tool_results)
        .any(|r| {
            r.tool_call_id == call_id
                && !r.is_error
                && r.content
                    .split_whitespace()
                    .take(3)
                    .eq(["Question", question_id, "is"])
        })
}

pub(crate) fn new(call_id: &str, question: String, taint: TaintLevel, now_ms: u64) -> Question {
    let (asked_seq, owner) = ISSUING
        .try_with(|(seq, calls)| (*seq, calls.get(call_id).cloned()))
        .unwrap_or_default();
    // Providers can reuse a call ID in a later prompt. Keep those decisions independent
    // while keeping retries of the same issuing call idempotent.
    let identity = serde_json::to_vec(&(asked_seq, &owner, call_id, &question))
        .expect("serializing question identity");
    let id = format!("q-{}", &blake3::hash(&identity).to_hex()[..10]);
    Question {
        view: PendingQuestion {
            id,
            question,
            owner,
            origin_tool_call_id: Some(call_id.into()),
        },
        asked_seq,
        asked_at_ms: Some(now_ms),
        taint,
    }
}

fn decode(
    fact: StoredFact,
    history: &[StreamExchange],
    receipts: &[ActionReceipt],
) -> Result<Question> {
    if fact.prop == Prop::Json {
        return Ok(serde_json::from_slice(&fact.value)?);
    }
    let id = fact.key[PREFIX.len()..].to_string();
    let mut record = Question {
        view: PendingQuestion {
            id,
            question: String::from_utf8_lossy(&fact.value).into_owned(),
            owner: None,
            origin_tool_call_id: None,
        },
        asked_seq: None,
        asked_at_ms: None,
        taint: TaintLevel::UntrustedExternal,
    };
    for ex in history.iter().rev() {
        for (call_id, owner) in owners(ex, &[]) {
            if receipt_matches(ex, &call_id, &record.view.id) {
                if let Some(receipt) = receipts
                    .iter()
                    .find(|r| r.tool_call_id == call_id && r.timestamp_ms == ex.timestamp_ms)
                {
                    record.taint = receipt.taint;
                }
                record.view.origin_tool_call_id = Some(call_id);
                record.view.owner = Some(owner);
                record.asked_seq = Some(ex.seq);
                return Ok(record);
            }
        }
    }
    Ok(record)
}

pub(crate) fn list(backend: &impl ContinuumBackend) -> Result<Vec<Question>> {
    let facts = backend.list_prefix(&ShardId::Continuum, PREFIX, usize::MAX)?;
    let (history, receipts) = if facts.iter().any(|f| f.prop == Prop::Text) {
        let receipts: Vec<ActionReceipt> = backend
            .list_prefix(&ShardId::Continuum, "receipts/", usize::MAX)?
            .into_iter()
            .filter(|fact| fact.prop == Prop::Json)
            .filter_map(|fact| serde_json::from_slice::<ActionReceipt>(&fact.value).ok())
            .filter(|r| {
                r.tool == "ask_user"
                    && r.principal == "continuum"
                    && matches!(r.status, ReceiptStatus::Observed { .. })
            })
            .collect();
        (crate::node_reply::exchanges(backend)?, receipts)
    } else {
        (Vec::new(), Vec::new())
    };
    facts
        .into_iter()
        .filter(|f| matches!(f.prop, Prop::Text | Prop::Json))
        .map(|f| decode(f, &history, &receipts))
        .collect()
}

pub(crate) fn already_answered(
    record: &Question,
    history: &[StreamExchange],
    answer: &str,
) -> bool {
    let Some(owner) = record.view.owner.as_ref() else {
        return false;
    };
    let parents: HashMap<_, _> = history
        .iter()
        .filter_map(|ex| {
            let node = ex.node.as_ref()?;
            Some((node.id.as_str(), node.reply_to.as_ref()?))
        })
        .collect();
    history.iter().any(|ex| {
        let after = record.asked_seq.map_or_else(
            || record.asked_at_ms.is_some_and(|t| ex.timestamp_ms > t),
            |seq| ex.seq > seq,
        );
        if !after || ex.source != InputSource::InteractiveUser || ex.user_text != answer {
            return false;
        }
        let Some(mut target) = ex.node.as_ref().and_then(|n| n.reply_to.as_ref()) else {
            // Historical clients could only send an unaddressed ordinary reply.
            return true;
        };
        // Nested replies can point to an intervening response or prompt on the branch.
        // Bound the walk even for malformed imported histories.
        for _ in 0..=parents.len() {
            if target == owner {
                return true;
            }
            let prompt_id = match target {
                ConversationNodeRef::Prompt { id } => id,
                ConversationNodeRef::Response { prompt_id, .. } => {
                    if matches!(owner, ConversationNodeRef::Prompt { id } if id == prompt_id) {
                        return true;
                    }
                    prompt_id
                }
                _ => return false,
            };
            let Some(parent) = parents.get(prompt_id.as_str()) else {
                return false;
            };
            target = parent;
        }
        false
    })
}

pub(crate) fn remove(backend: &mut impl ContinuumBackend, id: &str) -> Result<()> {
    let key = format!("{PREFIX}{id}");
    for prop in [Prop::Json, Prop::Text] {
        if backend.get(&ShardId::Continuum, &key, &prop)?.is_some() {
            backend.eject(&ShardId::Continuum, &key, &prop)?;
        }
    }
    Ok(())
}

/// Compute the exact minimax cheapest clarifying question using Aessence's `clarify::plan`.
pub fn plan_minimax_question(
    candidates: &[agd_core::aessence_engine::ClarificationCandidate],
    questions: &[agd_core::aessence_engine::ClarificationOption],
) -> Result<agd_core::aessence_engine::ClarificationPlan> {
    agd_core::aessence_engine::plan_clarification(candidates, questions)
        .map_err(agd_core::schema::CoreError::Backend)
}

#[cfg(test)]
mod tests {
    use super::*;
    use agd_core::schema::{AssistantStep, ModelId, ProviderId, ToolCall, TurnOutcome};
    use agd_proto::PromptNode;

    fn exchange(seq: u64, parent: Option<ConversationNodeRef>) -> StreamExchange {
        StreamExchange {
            node: Some(PromptNode {
                id: format!("p-{seq}"),
                reply_to: parent,
                queue_mode: None,
            }),
            seq,
            source: InputSource::InteractiveUser,
            user_text: "aessence".into(),
            pre_turn_context: None,
            images: vec![],
            taint: TaintLevel::TrustedUser,
            steps: vec![],
            outcome: TurnOutcome::Completed,
            timestamp_ms: seq * 100,
        }
    }

    fn call(id: &str, name: &str) -> ContentBlock {
        ContentBlock::ToolUse(ToolCall {
            id: id.into(),
            name: name.into(),
            arguments: serde_json::json!({}),
            malformed: None,
            repaired: false,
        })
    }

    #[test]
    fn question_owner_follows_the_visible_response_ordinal_or_its_explicit_branch() {
        let task = ConversationNodeRef::Task {
            id: "survey".into(),
        };
        let mut ex = exchange(7, Some(task.clone()));
        let mut blocks = vec![
            ContentBlock::Text {
                text: "part one ".into(),
            },
            ContentBlock::Text {
                text: "and two".into(),
            },
            call("read", "fs_read"),
            ContentBlock::Text {
                text: "part three".into(),
            },
            call("ask", "ask_user"),
        ];
        let response = ConversationNodeRef::Response {
            prompt_id: "p-7".into(),
            index: 1,
        };
        assert_eq!(owners(&ex, &blocks)["ask"], response);
        ex.steps.push(AssistantStep {
            model: ModelId::new(ProviderId::Local, "test"),
            blocks: std::mem::take(&mut blocks),
            tool_results: vec![],
            post_tool_notices: vec![],
        });
        let result = owners(&ex, &[call("ask-next", "ask_user")]);
        assert_eq!(result["ask"], response);
        assert_eq!(result["ask-next"], task);
    }

    #[test]
    fn matching_answer_requires_exact_user_text_after_the_question_and_on_its_branch() {
        let owner = ConversationNodeRef::Prompt { id: "p-3".into() };
        let question = Question {
            view: PendingQuestion {
                id: "q".into(),
                question: "Which?".into(),
                origin_tool_call_id: Some("ask".into()),
                owner: Some(owner.clone()),
            },
            asked_seq: Some(3),
            asked_at_ms: None,
            taint: TaintLevel::LocalRepo,
        };
        let same = exchange(5, Some(owner.clone()));
        let other = exchange(
            5,
            Some(ConversationNodeRef::Task {
                id: "separate".into(),
            }),
        );
        let earlier = exchange(2, Some(owner));
        let mut cron = same.clone();
        cron.source = InputSource::ExternalEvent { tag: "cron".into() };
        assert!(!already_answered(
            &question,
            &[other, earlier, cron],
            "aessence"
        ));
        assert!(!already_answered(
            &question,
            std::slice::from_ref(&same),
            "Aessence"
        ));
        assert!(already_answered(&question, &[same], "aessence"));
        let mut intervening = exchange(4, question.view.owner.clone());
        intervening.user_text = "Tell me more".into();
        let nested = exchange(
            7,
            Some(ConversationNodeRef::Response {
                prompt_id: "p-4".into(),
                index: 0,
            }),
        );
        assert!(already_answered(
            &question,
            &[intervening, nested],
            "aessence"
        ));
        let mut legacy = exchange(6, None);
        legacy.node = None;
        assert!(already_answered(&question, &[legacy], "aessence"));
    }

    #[test]
    fn plan_minimax_question_selects_optimal_distinguishing_prompt() {
        use agd_core::aessence_engine::{
            ClarificationCandidate, ClarificationOption, ClarifyAnswer,
        };
        let questions = vec![
            ClarificationOption {
                question: "Expensive?".into(),
                cost: 5,
            },
            ClarificationOption {
                question: "Cheap tie A?".into(),
                cost: 1,
            },
            ClarificationOption {
                question: "Cheap tie B?".into(),
                cost: 1,
            },
        ];
        let candidates = vec![
            ClarificationCandidate {
                label: "c1".into(),
                answers: vec![ClarifyAnswer::Yes, ClarifyAnswer::Yes, ClarifyAnswer::No],
            },
            ClarificationCandidate {
                label: "c2".into(),
                answers: vec![ClarifyAnswer::No, ClarifyAnswer::No, ClarifyAnswer::Yes],
            },
            ClarificationCandidate {
                label: "c3".into(),
                answers: vec![ClarifyAnswer::Yes, ClarifyAnswer::Outstanding, ClarifyAnswer::Outstanding],
            },
        ];
        let plan = plan_minimax_question(&candidates, &questions).unwrap();
        assert_eq!(plan.worst_cost, 1);
        assert_eq!(plan.optimal_first_indices, vec![1, 2]);
        assert_eq!(plan.optimal_first_questions, vec!["Cheap tie A?", "Cheap tie B?"]);
    }
}
