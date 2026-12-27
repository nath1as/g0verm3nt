#![deny(unsafe_code)]
#![warn(clippy::all)]

//! Storage-agnostic runtime modules for the `agathodaemond` Continuum daemon:
//! - [`hooks`] — Generic lifecycle hook runner (`Wake`, `PreTurn`, pure `Stop`, `PostYield`, `Sleep`)
//!   + synchronized epoch-rotated JSONL exchange mirror.
//! - [`ipc`] — `daemon.lock`, Unix domain socket IPC (`0600` + `SO_PEERCRED` UID check), lock-free
//!   `agd infer --no-hooks`, two-queue `steer`/`followUp`, and `ClientDetach` vs `Sleep` gating.
//! - [`sandbox`] — Fail-closed Linux `bwrap` / Landlock probe, `env_clear()`, credential hiding,
//!   `PR_SET_CHILD_SUBREAPER` + PGID process-group runner, and durable action receipts.
//! - [`worktree`] — Live `rg` + `git` search, dirty-aware git worktrees (`git diff --binary HEAD`),
//!   CoW `target/` pre-seeding, and serialized 3-way merge gate.

pub mod aessence_tools;
pub mod apperception;
pub mod bench;
pub mod cegar;
pub mod concept_bridge;
pub mod config;
pub mod daemon;
pub mod desktop;
pub mod effector;
pub mod engine;
pub mod epistemology_prehydrate;
mod node_reply;
mod questions;
pub mod eval;
pub mod gbnf_patch;
pub mod hooks;
pub mod ipc;
pub mod jepa_planner;
pub mod lessons;
pub mod m5;
pub mod mcp;
pub mod model_state;
pub(crate) mod operation_result;
pub mod orchestration_tools;
pub mod plan_exec;
pub mod polyglot_repair;
pub mod prices;
pub mod providers;
pub mod refactor;
pub mod sandbox;
pub mod folder_index;
pub mod secret_index;
pub mod scheduler;
pub mod store_file;
pub mod store_home;
pub mod symbolic_repair;
pub mod telemetry;
pub(crate) mod tasks;
pub(crate) mod threads;
pub mod tools;
pub mod vault;
pub mod worktree;

#[cfg(test)]
mod stale_notes_tests;
