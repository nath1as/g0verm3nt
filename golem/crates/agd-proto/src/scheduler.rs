//! Durable intention and pending-approval wire types.

use serde::{Deserialize, Serialize};

use crate::policy::ActionCategory;
use crate::schema::TaintLevel;

fn default_intention_source() -> String {
    "intention".to_string()
}

fn default_true() -> bool {
    true
}

/// Schedule specification for a durable [`Intention`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum IntentionSchedule {
    /// Fires once at or after `fire_at_ms`, then is ejected from active `Present`.
    Once { fire_at_ms: u64 },
    /// Fires repeatedly every `interval_ms` starting at `next_fire_ms`.
    Interval { interval_ms: u64, next_fire_ms: u64 },
}

impl IntentionSchedule {
    /// Returns the next scheduled fire timestamp in epoch milliseconds.
    pub fn next_fire_ms(&self) -> u64 {
        match self {
            Self::Once { fire_at_ms } => *fire_at_ms,
            Self::Interval { next_fire_ms, .. } => *next_fire_ms,
        }
    }
}

/// Durable scheduled prompt stored in `ShardId::Continuum` under `intentions/<id>`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Intention {
    pub id: String,
    pub prompt: String,
    #[serde(default = "default_intention_source")]
    pub source: String,
    pub schedule: IntentionSchedule,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub created_ms: u64,
    #[serde(default)]
    pub fired_count: u64,
}

impl Intention {
    /// Constructs a one-shot [`Intention`] with default source `"intention"`.
    pub fn once(
        id: impl Into<String>,
        prompt: impl Into<String>,
        fire_at_ms: u64,
        created_ms: u64,
    ) -> Self {
        Self {
            id: id.into(),
            prompt: prompt.into(),
            source: default_intention_source(),
            schedule: IntentionSchedule::Once { fire_at_ms },
            enabled: true,
            created_ms,
            fired_count: 0,
        }
    }

    /// Constructs a recurring interval [`Intention`] with default source `"intention"`.
    pub fn interval(
        id: impl Into<String>,
        prompt: impl Into<String>,
        interval_ms: u64,
        next_fire_ms: u64,
        created_ms: u64,
    ) -> Self {
        Self {
            id: id.into(),
            prompt: prompt.into(),
            source: default_intention_source(),
            schedule: IntentionSchedule::Interval {
                interval_ms,
                next_fire_ms,
            },
            enabled: true,
            created_ms,
            fired_count: 0,
        }
    }
}

/// The five answers to a question of the permission engine. On the wire: `once`, `here`,
/// `everywhere`, `no`, `never`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalAnswer {
    /// Yes, this once.
    Once,
    /// Yes, and always here (a rule for the workspace folder).
    Here,
    /// Yes, and always everywhere (a system rule).
    Everywhere,
    No,
    /// No, and never (a deny rule).
    Never,
}

/// One answer a [`PendingApproval`] offers, with the rule it would create in
/// `permissions.toml` (in words; `None` for "once" and "no").
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OfferedAnswer {
    pub answer: ApprovalAnswer,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rule: Option<String>,
}

/// Snapshot of a pending `AttentionLane::Now` approval escalation waiting on human input.
///
/// `why`, `offered` and `operation` are set when the question comes from the permission engine
/// (a local daemon's effector) and are omitted otherwise; an old client ignores them and answers
/// `approve` or deny.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingApproval {
    pub id: String,
    pub category: ActionCategory,
    pub target: String,
    pub reason: String,
    pub taint: TaintLevel,
    pub requested_ms: u64,
    /// What is being done, for example `run command` (the engine's wording).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operation: Option<String>,
    /// Why the engine is asking.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub why: Option<String>,
    /// The answers the engine offers, in display order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub offered: Vec<OfferedAnswer>,
}

impl PendingApproval {
    /// An approval from the daemon's own policy: no engine question attached.
    pub fn new(
        id: impl Into<String>,
        category: ActionCategory,
        target: impl Into<String>,
        reason: impl Into<String>,
        taint: TaintLevel,
        requested_ms: u64,
    ) -> Self {
        Self {
            id: id.into(),
            category,
            target: target.into(),
            reason: reason.into(),
            taint,
            requested_ms,
            operation: None,
            why: None,
            offered: Vec::new(),
        }
    }
}
