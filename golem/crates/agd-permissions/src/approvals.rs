//! Approvals golem sent to the user with `/approve`, and "yes once" grants.

use std::collections::{HashMap, VecDeque};
use std::path::Path;

use agd_proto::ActionCategory;

use crate::ops::Operation;
use crate::paths::{PathResolver, normalize_lexical, shell_command};

/// One approval golem sent, with what it displayed for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Remembered {
    pub category: ActionCategory,
    /// The target exactly as displayed in the approval prompt.
    pub target: String,
}

/// Approvals golem sent, by id. An id golem never sent unlocks nothing.
///
/// An operation carrying `approval: Some(id)` is unlocked only when golem sent `id` and
///
/// * `Exec`: the category is `host_shell` or `worktree_test` and `argv` is exactly
///   `["/bin/sh", "-c", <target>]` (byte-for-byte equal to the displayed command);
/// * `Write`: the category is `worktree_edit` or `worktree_test`, the displayed target is an
///   absolute path and, after lexical normalisation, equals the request's path, and the request's
///   path resolves to itself (no symlink redirects it elsewhere).
///
/// An approval unlocks an `Ask` only; it never unlocks a `Deny`, never a secret's use, and it is
/// single use (the engine consumes it).
#[derive(Debug, Clone, Default)]
pub struct Approvals {
    sent: HashMap<String, Remembered>,
}

impl Approvals {
    pub fn remember(
        &mut self,
        id: impl Into<String>,
        category: ActionCategory,
        target: impl Into<String>,
    ) {
        self.sent.insert(
            id.into(),
            Remembered {
                category,
                target: target.into(),
            },
        );
    }

    pub fn get(&self, id: &str) -> Option<&Remembered> {
        self.sent.get(id)
    }

    /// Forgets `id` (an approval is single use).
    pub fn consume(&mut self, id: &str) {
        self.sent.remove(id);
    }

    /// Whether the approval carried by `op` unlocks it.
    pub fn unlocks(&self, op: &Operation, resolver: &dyn PathResolver) -> bool {
        let Some(id) = op.approval() else {
            return false;
        };
        let Some(rem) = self.sent.get(id) else {
            return false;
        };
        match op {
            Operation::Exec(e) => {
                matches!(
                    rem.category,
                    ActionCategory::HostShell | ActionCategory::WorktreeTest
                ) && shell_command(&e.argv) == Some(rem.target.as_str())
            }
            Operation::Write { path, .. } => {
                if !matches!(
                    rem.category,
                    ActionCategory::WorktreeEdit | ActionCategory::WorktreeTest
                ) {
                    return false;
                }
                let target = Path::new(&rem.target);
                let op_path = Path::new(path);
                if !target.is_absolute() || !op_path.is_absolute() {
                    return false;
                }
                let op_norm = normalize_lexical(op_path);
                normalize_lexical(target) == op_norm
                    && resolver.resolve(op_path).is_some_and(|r| r == op_norm)
            }
            _ => false,
        }
    }
}

/// Which part of a request an `Ask` is about.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Stage {
    /// A file operation's path.
    Path,
    /// A command: its text, its sandbox, destructiveness.
    Command,
    /// The sandbox a command asks for (network, no sandbox, an unusual profile).
    Sandbox,
    /// Environment variables the server chose.
    Env,
    /// A working directory outside the workspace.
    Cwd,
    /// Use of one secret (by name).
    Secret(String),
}

/// A "yes once" the user gave: unlocks one stage of exactly one request, once.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct OnceGrant {
    pub op: String,
    pub stage: Stage,
}

/// The pending "yes once" grants (bounded; the oldest fall out).
#[derive(Debug, Clone, Default)]
pub struct OnceGrants {
    grants: VecDeque<OnceGrant>,
}

impl OnceGrants {
    const LIMIT: usize = 64;

    pub fn add(&mut self, grant: OnceGrant) {
        if !self.grants.contains(&grant) {
            self.grants.push_back(grant);
        }
        while self.grants.len() > Self::LIMIT {
            self.grants.pop_front();
        }
    }

    pub fn has(&self, op: &str, stage: &Stage) -> bool {
        self.grants.iter().any(|g| g.op == op && &g.stage == stage)
    }

    pub fn remove(&mut self, grant: &OnceGrant) {
        self.grants.retain(|g| g != grant);
    }

    pub fn clear(&mut self) {
        self.grants.clear();
    }

    pub fn len(&self) -> usize {
        self.grants.len()
    }

    pub fn is_empty(&self) -> bool {
        self.grants.is_empty()
    }
}
