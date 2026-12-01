//! The execution plan: how an allowed command must be run.

use std::path::{Path, PathBuf};

use agd_effector::{ConfineOptions, LocalConfinement};
use agd_proto::effect::{EffectRequest, HostInfo, SandboxOpts, SandboxProfile};

use crate::config::Config;
use crate::paths::{Dirs, PathResolver};

/// How far a command is confined.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Confinement {
    /// Writes only inside the workspace (or nowhere, with `workspace_read_only`), home hidden,
    /// no network.
    Confined,
    /// As `Confined`, with the network left on.
    ConfinedNet,
    /// No sandbox at all.
    Unconfined,
}

impl Confinement {
    pub fn as_str(self) -> &'static str {
        match self {
            Confinement::Confined => "confined",
            Confinement::ConfinedNet => "confined-net",
            Confinement::Unconfined => "unconfined",
        }
    }
}

/// What the executor must do to run an allowed `Exec`. The executor applies the plan, not the
/// request's own sandbox fields: [`ExecPlan::prepare_request`] rewrites them.
///
/// The four shapes of the spec map to fields: *read-only workspace* is `Confined` with
/// `workspace_read_only`; *confined* is `Confined` (workspace writable, `.git` read-only unless
/// `git_writable`); *confined with network* is `ConfinedNet`; *unconfined* is `Unconfined`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecPlan {
    pub confinement: Confinement,
    /// Bind the workspace read-only (`readonly` mode).
    pub workspace_read_only: bool,
    /// Leave `.git` writable (a recognised git command in `auto`); otherwise it is bound
    /// read-only on top of the writable workspace.
    pub git_writable: bool,
    /// The home directory is replaced by an empty tmpfs (every confined plan).
    pub hide_home: bool,
    pub home: Option<PathBuf>,
    /// Paths bound read-only on top of the hidden home (the `sandbox_read` list, minus anything
    /// that contains golem's own state).
    pub read_only_extras: Vec<PathBuf>,
    /// The folder the command works in: the workspace, or the opened folder that contains the
    /// working directory (canonical). It is the one bound writable (per its mode).
    pub workspace: PathBuf,
    /// The other folders the agent has open (the workspace among them when the command runs in
    /// an opened folder): visible to a confined command, read-only.
    pub other_folders: Vec<PathBuf>,
    /// Names of the secrets to inject as environment variables (see
    /// `SecretStore::injection`).
    pub secrets: Vec<String>,
}

impl ExecPlan {
    /// The profile the host must run with.
    pub fn profile(&self) -> SandboxProfile {
        match self.confinement {
            Confinement::Unconfined => SandboxProfile::HostFull,
            _ => SandboxProfile::WorktreeRwNetDisabled,
        }
    }

    /// The home-hiding confinement for `Host::execute_planned`; `None` when unconfined.
    pub fn local_confinement(&self) -> Option<LocalConfinement> {
        (self.confinement != Confinement::Unconfined && self.hide_home).then(|| LocalConfinement {
            home: self.home.clone(),
            read_only: self
                .read_only_extras
                .iter()
                .chain(&self.other_folders)
                .cloned()
                .collect(),
        })
    }

    /// The workspace, `.git` and network options for `Host::execute_planned`.
    pub fn confine_options(&self) -> ConfineOptions {
        ConfineOptions {
            workspace_read_only: self.workspace_read_only,
            git_read_only: !self.git_writable && !self.workspace_read_only,
            network: self.confinement == Confinement::ConfinedNet,
        }
    }

    /// The request with its sandbox fields replaced by the plan's (the server's choice of
    /// profile, writable directory, home and credential exemptions is discarded).
    pub fn prepare_request(&self, req: &EffectRequest) -> EffectRequest {
        let mut req = req.clone();
        if let EffectRequest::Exec {
            sandbox,
            sandbox_opts,
            ..
        } = &mut req
        {
            *sandbox = self.profile();
            *sandbox_opts = match self.confinement {
                Confinement::Unconfined => SandboxOpts::default(),
                _ => SandboxOpts {
                    worktree_dir: Some(self.workspace.to_string_lossy().into_owned()),
                    ..SandboxOpts::default()
                },
            };
        }
        req
    }

    /// One line for prompts and logs.
    pub fn describe(&self) -> String {
        match self.confinement {
            Confinement::Unconfined => "unconfined".to_string(),
            c => {
                let mut s = c.as_str().to_string();
                if self.workspace_read_only {
                    s.push_str(", workspace read-only");
                } else if self.git_writable {
                    s.push_str(", .git writable");
                } else {
                    s.push_str(", .git read-only");
                }
                s
            }
        }
    }
}

/// The `sandbox_read` directories a confined command may read, `~/` expanded, without anything
/// that contains golem's configuration, journal or browser profiles.
pub(crate) fn read_only_extras(
    config: &Config,
    host: &HostInfo,
    dirs: &Dirs,
    resolver: &dyn PathResolver,
) -> Vec<PathBuf> {
    let home = Path::new(&host.home);
    let protected: Vec<PathBuf> = [dirs.config.clone(), dirs.journal_dir(), dirs.browser_dir()]
        .into_iter()
        .flat_map(|d| [Some(resolver.resolve(&d)), Some(Some(d))])
        .flatten()
        .flatten()
        .collect();
    let mut out = Vec::new();
    for raw in config.sandbox_read_list() {
        let path = match raw.strip_prefix("~/") {
            Some(rel) if !host.home.is_empty() => home.join(rel),
            _ => PathBuf::from(&raw),
        };
        if !path.is_absolute() {
            continue;
        }
        let canon = resolver.resolve(&path);
        let hides = protected
            .iter()
            .any(|p| p.starts_with(&path) || canon.as_deref().is_some_and(|c| p.starts_with(c)));
        if !hides {
            out.push(path);
        }
    }
    out
}
