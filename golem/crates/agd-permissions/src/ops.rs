//! The engine's view of a request: [`Operation`], converted from an `EffectRequest`.

use agd_proto::effect::{EffectRequest, SandboxOpts, SandboxProfile};

/// What kind of thing an operation does (the audit log's `kind` column).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpKind {
    Stat,
    Read,
    Search,
    Realpath,
    Write,
    Delete,
    Exec,
    Cancel,
    OpenFolder,
}

impl OpKind {
    pub fn as_str(self) -> &'static str {
        match self {
            OpKind::Stat => "stat",
            OpKind::Read => "read",
            OpKind::Search => "search",
            OpKind::Realpath => "realpath",
            OpKind::Write => "write",
            OpKind::Delete => "delete",
            OpKind::Exec => "exec",
            OpKind::Cancel => "cancel",
            OpKind::OpenFolder => "open_folder",
        }
    }
}

/// A command to run. Every field is untrusted input from the server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecOp {
    pub argv: Vec<String>,
    pub cwd: String,
    /// The sandbox profile the server asked for.
    pub profile: SandboxProfile,
    pub opts: SandboxOpts,
    /// Environment variables the server chose.
    pub env: Vec<(String, String)>,
    /// Names of the secrets the command wants as environment variables.
    pub secrets: Vec<String>,
    pub approval: Option<String>,
}

/// One operation to decide about.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Operation {
    Stat {
        path: String,
    },
    Read {
        path: String,
    },
    Search {
        dir: String,
    },
    Realpath {
        path: String,
    },
    Write {
        path: String,
        approval: Option<String>,
    },
    Delete {
        path: String,
    },
    Exec(ExecOp),
    Cancel,
    /// Open another folder for the agent to work within. `user_named` is the requester's claim
    /// that the user typed the path; the engine confirms it against its own record.
    OpenFolder {
        path: String,
        user_named: bool,
        /// Opened implicitly because a tool call referred to a path the user typed: allowed only
        /// on the engine's own record, never asked about.
        implicit: bool,
    },
}

impl Operation {
    /// Converts a request; an `Exec` carries the secret names it asks for (see also
    /// [`Operation::with_secrets`]).
    pub fn from_request(req: &EffectRequest) -> Self {
        match req {
            EffectRequest::FsStat { path } => Operation::Stat { path: path.clone() },
            EffectRequest::FsRead { path, .. } => Operation::Read { path: path.clone() },
            EffectRequest::Search { dir, .. } => Operation::Search { dir: dir.clone() },
            EffectRequest::FsRealpath { path } => Operation::Realpath { path: path.clone() },
            EffectRequest::FsWrite { path, approval, .. } => Operation::Write {
                path: path.clone(),
                approval: approval.clone(),
            },
            EffectRequest::Exec {
                argv,
                cwd,
                env,
                sandbox,
                sandbox_opts,
                approval,
                secrets,
                ..
            } => Operation::Exec(ExecOp {
                argv: argv.clone(),
                cwd: cwd.clone(),
                profile: *sandbox,
                opts: sandbox_opts.clone(),
                env: env.clone(),
                secrets: secrets.clone(),
                approval: approval.clone(),
            }),
            EffectRequest::Cancel { .. } => Operation::Cancel,
            EffectRequest::FolderOpen {
                path,
                user_named,
                implicit,
            } => Operation::OpenFolder {
                path: path.clone(),
                user_named: *user_named,
                implicit: *implicit,
            },
        }
    }

    /// Adds the secrets a command wants (an `Exec` only; other operations are unchanged).
    pub fn with_secrets(mut self, names: Vec<String>) -> Self {
        if let Operation::Exec(e) = &mut self {
            e.secrets = names;
        }
        self
    }

    pub fn kind(&self) -> OpKind {
        match self {
            Operation::Stat { .. } => OpKind::Stat,
            Operation::Read { .. } => OpKind::Read,
            Operation::Search { .. } => OpKind::Search,
            Operation::Realpath { .. } => OpKind::Realpath,
            Operation::Write { .. } => OpKind::Write,
            Operation::Delete { .. } => OpKind::Delete,
            Operation::Exec(_) => OpKind::Exec,
            Operation::Cancel => OpKind::Cancel,
            Operation::OpenFolder { .. } => OpKind::OpenFolder,
        }
    }

    pub(crate) fn approval(&self) -> Option<&str> {
        match self {
            Operation::Write { approval, .. } => approval.as_deref(),
            Operation::Exec(e) => e.approval.as_deref(),
            _ => None,
        }
    }

    /// A stable text identifying exactly this request (keys "yes once" grants).
    pub(crate) fn fingerprint(&self) -> String {
        format!("{self:?}")
    }
}
