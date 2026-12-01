//! Core wire-visible enums shared across crates.

use serde::{Deserialize, Serialize};

/// Logical identity of a shard History inside the shared `aexistence` store.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", content = "id", rename_all = "snake_case")]
pub enum ShardId {
    /// Always-live single-writer root Continuum.
    Continuum,
    /// Keyed by canonical git common-dir hash (shared across worktrees).
    Project(String),
    /// Cross-project research, specs, or ongoing personal threads.
    Topic(String),
    /// Quarantined untrusted external input source (MCP, web, desktop).
    External(String),
    /// Isolated subagent execution Present.
    Agent(String),
    /// Coordinated multi-worker swarm Present.
    Swarm(String),
}

impl ShardId {
    /// Canonical string slug used in `continuum`'s `registry/<slug>` table.
    pub fn slug(&self) -> String {
        match self {
            Self::Continuum => "continuum".to_string(),
            Self::Project(id) => format!("project:{id}"),
            Self::Topic(id) => format!("topic:{id}"),
            Self::External(id) => format!("external:{id}"),
            Self::Agent(id) => format!("agent:{id}"),
            Self::Swarm(id) => format!("swarm:{id}"),
        }
    }

    /// Default inherent taint level for data originating from this shard.
    pub fn default_taint(&self) -> TaintLevel {
        match self {
            Self::Continuum | Self::Topic(_) | Self::Agent(_) | Self::Swarm(_) => {
                TaintLevel::TrustedUser
            }
            Self::Project(_) => TaintLevel::LocalRepo,
            Self::External(_) => TaintLevel::UntrustedExternal,
        }
    }
}

/// Monotone data-provenance taint level.
///
/// Ordered from lowest (`TrustedUser`) to highest (`UntrustedExternal`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaintLevel {
    TrustedUser = 0,
    LocalRepo = 1,
    UntrustedExternal = 2,
}

impl TaintLevel {
    #[inline]
    pub fn join(self, other: Self) -> Self {
        self.max(other)
    }
}

/// Human-attention triage lanes (`aperture` pattern) for the TUI and policy engine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttentionLane {
    /// Blocking approvals, escalations, and urgent failures needing human choice right now.
    Now,
    /// Completed subagent/swarm outputs and queued follow-ups.
    Next,
    /// Quiet background awareness telemetry.
    Ambient,
}

/// Terminal outcome of a turn.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TurnOutcome {
    Completed,
    BlockedByStop { reason: String },
    CancelledBySteer,
    InterruptedByCrash,
    BudgetExhausted,
}
