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
    Interval {
        interval_ms: u64,
        next_fire_ms: u64,
    },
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

/// Snapshot of a pending `AttentionLane::Now` approval escalation waiting on human input.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingApproval {
    pub id: String,
    pub category: ActionCategory,
    pub target: String,
    pub reason: String,
    pub taint: TaintLevel,
    pub requested_ms: u64,
}

