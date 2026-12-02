//! Isolation of one run: its own temporary directory with a workspace copy, a store, the
//! permission engine's directories, a socket and a scratch HOME. Nothing is read from or written
//! to the user's configuration, secrets, store or permission files.
//!
//! # Unattended permissions (both arms)
//!
//! The permission engine's own mechanism, scoped to the task folder, decides everything; nobody
//! is asked. `permissions.toml` of the run says:
//!
//! ```toml
//! mode = "readonly"                      # everywhere else: observe only
//! [folders."<task workspace>"]
//! mode = "auto"                          # inside the task folder: work, confined
//! [[rules]]
//! action = "exec"
//! match = "*"
//! decision = "allow"
//! folder = "<task workspace>"
//! sandbox = "confined"                   # commands run in the sandbox, never looser
//! ```
//!
//! What that means in the engine's terms: files inside the task folder are read and written
//! without a question (except `.git/` internals, which stay refused); every command inside it is
//! allowed (the `*` rule removes the question the destructive-pattern list would raise) but only
//! at the **confined** level: writes only inside the folder, home hidden, no network. A command
//! that asks for the network or for no sandbox, a write outside the folder and any secret use
//! are not covered by the rule, so the engine would ask; nobody answers, the approval times out
//! after [`APPROVAL_TIMEOUT`] and the request is **denied**. So no approval can block a run for
//! more than that, and nothing outside the task folder can be touched. The folder is a
//! throwaway copy in a temporary directory, so even a destructive command only destroys the copy.
//! Without a working sandbox on the machine the engine cannot confine commands and refuses them
//! all (the run reports it); [`sandbox_available`] lets the command say so before spending.

use std::path::{Path, PathBuf};
use std::time::Duration;

use agd_permissions::Dirs;

/// How long an unanswered approval waits before it is denied (nobody is there to answer).
pub const APPROVAL_TIMEOUT: Duration = Duration::from_secs(1);

/// The temporary directory of one run and the paths inside it.
#[derive(Debug)]
pub struct RunDir {
    root: tempfile::TempDir,
    pub workspace: PathBuf,
    pub store: PathBuf,
    pub socket: PathBuf,
    pub home: PathBuf,
    pub perm: Dirs,
}

impl RunDir {
    /// A fresh run directory under the system temporary directory (`TMPDIR`).
    pub fn new() -> std::io::Result<Self> {
        Self::new_in(&std::env::temp_dir())
    }

    pub fn new_in(parent: &Path) -> std::io::Result<Self> {
        let root = tempfile::Builder::new().prefix("agd-eval-").tempdir_in(parent)?;
        let base = std::fs::canonicalize(root.path())?;
        let me = Self {
            workspace: base.join("ws"),
            store: base.join("store"),
            socket: base.join("run").join("agd.sock"),
            home: base.join("home"),
            perm: Dirs::new(base.join("perm/config"), base.join("perm/state"), base.join("perm/data")),
            root,
        };
        for d in [&me.store, &me.home, &me.perm.config, &me.perm.state, &me.perm.data] {
            std::fs::create_dir_all(d)?;
        }
        std::fs::create_dir_all(me.socket.parent().expect("socket has a parent"))?;
        Ok(me)
    }

    pub fn path(&self) -> &Path {
        self.root.path()
    }

    /// Write the unattended `permissions.toml` for the workspace (see the module docs). Call it
    /// after the workspace exists: the folder key is its canonical path.
    pub fn write_permissions(&self) -> std::io::Result<()> {
        let ws = std::fs::canonicalize(&self.workspace)?;
        let key = ws.to_string_lossy();
        let toml = permissions_toml(&key);
        std::fs::write(self.perm.permissions_path(), toml)
    }
}

/// The text of the unattended `permissions.toml` for the canonical workspace path `ws`.
pub fn permissions_toml(ws: &str) -> String {
    let q = toml_quote(ws);
    format!(
        "mode = \"readonly\"\n\n[folders.{q}]\nmode = \"auto\"\n\n[[rules]]\naction = \"exec\"\nmatch = \"*\"\ndecision = \"allow\"\nfolder = {q}\nsandbox = \"confined\"\n"
    )
}

fn toml_quote(s: &str) -> String {
    let mut out = String::from("\"");
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Whether this machine can confine commands (bubblewrap works). Without it every command is
/// refused in an unattended run.
pub fn sandbox_available(workspace: &Path) -> bool {
    agd_effector::Host::probe(workspace).info().sandbox.bwrap_available
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_run_directory_holds_everything_under_one_temporary_root() {
        let d = RunDir::new().unwrap();
        for p in [&d.workspace, &d.store, &d.socket, &d.home, &d.perm.config, &d.perm.state, &d.perm.data] {
            assert!(p.starts_with(d.path()) || p.starts_with(std::fs::canonicalize(d.path()).unwrap()), "{p:?}");
        }
        let root = d.path().to_path_buf();
        drop(d);
        assert!(!root.exists(), "removed on drop");
    }

    #[test]
    fn permissions_toml_parses_and_scopes_to_the_folder() {
        let text = permissions_toml("/tmp/a \"b\"/ws");
        let cfg: agd_permissions::Config = toml::from_str(&text).unwrap();
        assert_eq!(cfg.mode, agd_permissions::Mode::Readonly);
        assert_eq!(cfg.folders.len(), 1);
        assert_eq!(cfg.folders.values().next().unwrap().mode, agd_permissions::Mode::Auto);
        assert_eq!(cfg.rules.len(), 1);
        let r = &cfg.rules[0];
        assert_eq!(r.folder.as_deref(), Some("/tmp/a \"b\"/ws"));
        assert_eq!(r.sandbox, Some(agd_permissions::SandboxKind::Confined));
        assert_eq!(r.decision, agd_permissions::RuleDecision::Allow);
    }
}
