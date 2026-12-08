//! The hook between the turn engine and the telemetry recorder.
//!
//! The engine reports what happens in a turn through [`TurnObserver`]. Every event carries
//! numbers and names only: sizes, counts, durations, tool names and a stable 64-bit hash of a
//! text where "the same text again" matters (the shadow baseline and the re-read detector). The
//! engine never changes behaviour because of an observer, and an observer never sees content.

use agd_core::resolve::PlanBreakdown;
use agd_core::schema::{ModelId, ToolDef};

/// The size and identity of a text, without the text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sized {
    /// Characters, as the token estimators count them.
    pub chars: usize,
    /// FNV-1a 64 of the UTF-8 bytes. In memory only: never persisted or reported.
    pub hash: u64,
}

impl Sized {
    pub fn of(text: &str) -> Self {
        Self {
            chars: text.chars().count(),
            hash: fnv1a64(text.as_bytes()),
        }
    }

    pub fn new(chars: usize, hash: u64) -> Self {
        Self { chars, hash }
    }

    /// The size and identity of several texts taken as one (their concatenation).
    pub fn of_parts<'a>(parts: impl Iterator<Item = &'a str>) -> Self {
        let mut chars = 0usize;
        let mut hash: u64 = FNV_OFFSET;
        for p in parts {
            chars += p.chars().count();
            hash = fnv1a64_continue(hash, p.as_bytes());
        }
        Self { chars, hash }
    }
}

const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;

/// FNV-1a, 64 bit.
pub fn fnv1a64(bytes: &[u8]) -> u64 {
    fnv1a64_continue(FNV_OFFSET, bytes)
}

fn fnv1a64_continue(mut h: u64, bytes: &[u8]) -> u64 {
    for b in bytes {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

/// A turn of the mind's engine starts: the user message and the context injected before it.
#[derive(Debug, Clone, Copy)]
pub struct TurnStart {
    pub user: Sized,
    pub pre_turn: Option<Sized>,
}

/// Sizes around a mid-turn compaction, reported with the first call that follows it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct MidturnSizes {
    /// Estimated prompt tokens (calibrated ratio) before and after the compaction.
    pub est_before: u64,
    pub est_after: u64,
    /// Real prompt tokens the provider counted for the previous call (0: none yet).
    pub prev_real_prompt: u64,
    pub budget_tokens: u64,
}

/// An LLM call of the mind is about to be made (after materialisation and any rebase).
pub struct CallPlan<'a> {
    pub model: &'a ModelId,
    /// Estimated prompt tokens by part.
    pub breakdown: PlanBreakdown,
    /// Characters of the whole prompt, for the per-model characters-per-token calibration.
    pub prompt_chars: usize,
    pub budget_tokens: usize,
    /// The materializer's characters-per-token estimate.
    pub chars_per_token: f64,
    /// `Some(trigger kind)` on the first call after a rebase.
    pub rebase_trigger: Option<&'a str>,
    /// Sizes of the mid-turn compaction that preceded this call, if one did.
    pub midturn: Option<MidturnSizes>,
    /// True when this call repeats one that failed with a context overflow.
    pub retried: bool,
    /// Every tool an ordinary harness would send (the engine's frozen core tools).
    pub full_tools: &'a [ToolDef],
    /// Tier 0 and tier 1 text, taken together: what an ordinary harness puts in its system text.
    pub system: Sized,
}

/// One part of an assistant message.
#[derive(Debug, Clone)]
pub enum AssistantPart {
    Text(Sized),
    ToolUse {
        id: String,
        name: String,
        /// The JSON arguments as text.
        args: Sized,
    },
}

/// What the model said after a call.
#[derive(Debug, Clone)]
pub struct AssistantMessage {
    pub parts: Vec<AssistantPart>,
}

/// How an edit tool call ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EditResult {
    Applied,
    Drift,
    HashlineMismatch,
    Failed,
}

/// One finished tool call.
#[derive(Debug, Clone)]
pub struct ToolEvent {
    pub tool_call_id: String,
    pub name: String,
    pub is_error: bool,
    pub duration_ms: u64,
    /// The output before elision (after secret redaction).
    pub raw: Sized,
    /// What an ordinary harness would have received for this call when that is not `raw`: the
    /// whole file for a residual "unchanged" answer or a folded view of a file read. The shadow
    /// baseline counts this instead of `raw`; every figure about what really happened (`raw`,
    /// `kept_chars`, elision) is unaffected.
    pub baseline_full: Option<Sized>,
    pub raw_lines: usize,
    /// A repeated command was answered as a delta against its previous run.
    pub delta_answer: bool,
    /// Characters of the output that went into the context.
    pub kept_chars: usize,
    pub omitted_lines: usize,
    /// Identity of the call (tool name and arguments), for re-read detection. In memory only.
    pub call_hash: u64,
    /// `Some` for an edit tool.
    pub edit: Option<EditResult>,
    /// `Some(passed)` when the call ran a `verify_cmd`.
    pub verify_passed: Option<bool>,
    /// What was wrong with the call's arguments, if anything.
    pub args: ArgsIssue,
}

/// State of a tool call's arguments as the model sent them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ArgsIssue {
    /// Valid JSON object as sent.
    #[default]
    None,
    /// Reconstructed by a safe repair.
    Repaired,
    /// Not a JSON object and not repairable; the call was answered, not run.
    Malformed,
}

/// Receives what happens during the mind's turns. Called inline by the engine, so it must be
/// quick, must not block and must not fail the turn.
pub trait TurnObserver: Send + Sync {
    fn turn_started(&self, _e: &TurnStart) {}
    fn call_planned(&self, _e: &CallPlan<'_>) {}
    fn assistant_message(&self, _e: &AssistantMessage) {}
    fn tool_finished(&self, _e: &ToolEvent) {}
    /// Redacted detail for the in-memory worker inspector, separate from persisted metrics.
    fn worker_run_id(&self) -> Option<String> { None }
    fn worker_command(&self, _command: Option<&str>) {}
    fn worker_result(&self, _finding: &str, _changed_files: &[String]) {}
    fn worker_finished(&self, _outcome: &str, _result: &str) {}
    fn overflow_recovered(&self) {}
    /// A model call failed transiently and is being retried (`attempt` of `max`).
    fn transport_retry(&self, _attempt: usize, _max: usize) {}
    /// The observer for a subagent loop run under this one (its calls and tool calls are
    /// recorded with role `subagent`), or `None` to leave subagents unobserved.
    fn for_subagent(&self, _id: &str, _role: &str, _task: &str, _origin: Option<&str>) -> Option<std::sync::Arc<dyn TurnObserver>> {
        None
    }
}
