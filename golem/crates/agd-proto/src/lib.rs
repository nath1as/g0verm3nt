#![forbid(unsafe_code)]
#![warn(clippy::all)]

//! Leaf crate holding the `agathodaemon` wire types and frame codec. Depends on no
//! other workspace crate so clients, gateways, and the daemon can share it.

pub mod agatho;
pub mod effect;
pub mod error;
pub mod ipc;
pub mod policy;
pub mod provider;
pub mod scheduler;
pub mod schema;
pub mod usage;

pub use agatho::*;
pub use effect::{SandboxCapabilities, SandboxProfile};
pub use error::ProtoError;
pub use ipc::*;
pub use policy::ActionCategory;
pub use provider::{
    CAPABILITY_MODELS, CAPABILITY_PROVIDERS, ModelInfo, PROVIDER_IDS, ProviderStatus, Secret,
};
pub use scheduler::{ApprovalAnswer, Intention, IntentionSchedule, OfferedAnswer, PendingApproval};
pub use schema::{AttentionLane, ShardId, TaintLevel, TurnOutcome};
pub use usage::UsageReport;
