//! Golem's permission engine: one library that decides every effect on the user's machine, wherever
//! the hands are (golem with a hosted mind, the local daemon's effector). It implements
//! `docs/specs/GOLEM-PERMISSIONS.md`: modes, rules, destructive-action analysis, secrets, the audit
//! log and the undo journal. It is pure library code: no terminal, no network.
//!
//! # Model in one paragraph
//!
//! A *mode* says how much of the machine the agent owns: `readonly` (observes), `auto` (works
//! within the folder, default), `dangerzone` (owns the folder or the system). The mode in force is
//! the nearest configured parent folder of the canonical workspace, else the system mode
//! ([`resolve_mode`]). *Rules* ([`Rule`]) adjust modes. Everything lives in the user's own
//! `$XDG_CONFIG_HOME/golem/` ([`Dirs`]); nothing is ever read from inside a workspace, and a
//! broken file is an error, never a looser fallback. There are no sessions.
//!
//! # Integration guide: what the executor does, in order
//!
//! 1. Open once: `Engine::open(Dirs::from_env()?, host_info)?`. This migrates a `guard.toml`
//!    (once), reads `permissions.toml` and `secrets.toml`, and opens the audit log and journal.
//!    Keep it behind a `Mutex`; every method that changes state takes `&mut self`.
//!    When golem sends `/approve`, call [`Engine::remember_approval`] with the id, category and
//!    the target exactly as displayed.
//! 2. For each `EffectRequest`: `let d = engine.decide_for(op_id, &req)`. (A command that wants
//!    secrets: `engine.decide_op_for(op_id, &Operation::from_request(&req).with_secrets(names))`.)
//!    The call first reloads `permissions.toml` / `secrets.toml` if they changed on disk (a file
//!    that became invalid keeps the last good settings; the one error is in
//!    [`Engine::take_reload_errors`]), consumes the approval or "yes once" an `Allow` relied on
//!    and writes the audit line. An `Ask` is registered in the engine under a question id.
//! 3. Act on the [`Decision`]:
//!    * [`Decision::Deny`]: return `EffectResponse::Error { code: DeniedByGuard, message: reason }`.
//!      Nothing is run, no approval or answer can unlock it.
//!    * [`Decision::Ask`]: show the [`Question`] (`operation`, `subject`, `why`, and
//!      `offered.answers()` with the exact rule each "always"/"never" creates in
//!      `offered.always_here`, `always_everywhere`, `never`). Pass the question's `id` and the
//!      user's [`Answer`] to [`Engine::apply_answer`] (the engine looks the question up: a
//!      forged question cannot be handed in; an unanswered one expires after
//!      [`QUESTION_TTL`] and is dropped by [`Engine::cancel_owner`] when the operation is
//!      cancelled). It returns the config change it made (already persisted; show `summary`)
//!      and the *next* decision: act on that one, which may be another `Ask` (a secret asked
//!      about after the command). With no terminal, treat an `Ask` as `Deny`
//!      ([`Engine::forget_question`]).
//!    * [`Decision::Allow`]: `engine.prepare(&req, &allowed).run(&host, op_id).await` (or
//!      `run_on(&dyn Hands, op_id)` over your own [`Hands`]). For a
//!      command, [`Allowed::plan`] says how it runs ([`ExecPlan`]: confinement, read-only
//!      workspace, `.git` writable or not, home hidden, extras, secrets), and `run` applies the
//!      plan, not the request's own sandbox fields, through `Host::execute_planned`; it injects the
//!      secrets as environment variables, scrubs every stored secret value from stdout and stderr,
//!      and adds an explanatory line to a failed confined command. For `FsWrite` it journals the
//!      previous content first and refuses the write if it cannot. For `Search` it drops hits in
//!      protected files. To cancel, drop the future (the host kills the process group).
//! 4. Status line: `engine.mode_in_force().describe(Some(home))` (`auto · from folder ~/Code/p`),
//!    `host.sandbox.bwrap_available` for `no sandbox`. `/permissions`: [`Engine::config`],
//!    [`Engine::recent_decisions`], and `set_mode` / `add_rule` / `edit_rule` / `delete_rule` /
//!    [`Engine::undo_config`] (each returns the [`ConfigChange`] it persisted). Dangerzone is
//!    deliberate: check [`dangerzone_confirmed`] before `set_mode(.., Mode::Dangerzone)`.
//!    `/undo`: [`Engine::journal`] (`list`, `drift` to ask before restoring a file that changed
//!    since, `restore`, `restore_last`; a restore journals the state it replaces first, so undo
//!    is undoable). `/secret`:
//!    [`Engine::add_secret`], [`Engine::remove_secret`], [`Engine::list_secrets`] (names and
//!    descriptions only; this list may go to the mind). A local daemon asks
//!    [`Engine::provider_key`] for a provider-marked secret.
//! 5. Without the engine's `prepare`/`run` (for example a streaming runner of your own), apply the
//!    plan yourself: `plan.prepare_request(&req)`, `plan.local_confinement()` and
//!    `plan.confine_options()` into `Host::execute_planned` (or `Host::execute` when the plan is
//!    unconfined), the secrets from `engine.secrets().injection(&plan.secrets)`, and
//!    `engine.scrubber().stream()` for chunked output.
//!
//! # Opened folders
//!
//! Besides the workspace the engine knows *opened folders* ([`Engine::opened_folders`]): the
//! `[folders."<path>"]` entries of `permissions.toml` that are existing folders, and the ones
//! opened for this process only. "Inside" for file operations is inside the workspace or any of
//! them; a command is confined to the opened folder that holds its working directory (the plan's
//! `workspace`, writable by that folder's own mode) and the others are visible read-only
//! (`ExecPlan::other_folders`). `EffectRequest::FolderOpen` (the mind's `folder_open`) is
//! decided like any operation: refused for `/`, the home directory, system and credential paths
//! and golem's own directories ([`folders::refusal`]); allowed without a question when the
//! requester claims the user named the path **and** the engine's own record of what the user
//! typed ([`Engine::note_user_text`], fed with the user's typed text only) covers it; otherwise
//! asked (yes once, always = a folder entry with mode `auto`, no, never). [`Engine::open_folder`]
//! / [`Engine::close_folder`] / [`Engine::set_folder_mode`] are the user's own controls.
//!
//! # Rules in force
//!
//! Evaluation order: hard refusals (credential paths, the secrets file, golem's configuration, the
//! journal, browser profiles; in `readonly` and `auto`) -> `deny` rules -> server-chosen
//! environment and a working directory outside the workspace (always asked on their own terms,
//! never unlocked by an approval or an allow rule) -> folder rules (nearest first) -> system rules
//! -> the mode. Within a scope the most specific match wins; `ask` beats `allow` on a tie. An
//! approval golem sent unlocks exactly its own target once. Rules are matched against the whole
//! command text and against every simple command the analyser extracts (wrappers such as `sudo`
//! and `env` removed, `sh -c` opened): a `deny` or `ask` rule matching any of them applies; an
//! `allow` rule counts when it matches the whole text (exactly, or `*`) or every simple command
//! is covered by allow rules; a command that cannot be analysed is never allowed by a rule
//! narrower than `*`. A recognised git write together with other commands asks. Without a working sandbox every command
//! is asked about in `readonly` and `auto`. In `dangerzone` everything is allowed and secrets are
//! automatic, `deny` rules still apply, and golem's own configuration directory, the journal and
//! the secrets file stay out of the mind's reach (writes; reads of the secrets file).
//!
//! # Path rule patterns
//!
//! `match` for `read`, `write` and `delete` is a glob over the resolved absolute path: an absolute
//! pattern (or `~/...`) matches the whole path; a pattern without `/` matches the file name; any
//! other pattern matches the path relative to the workspace, and a `**/...` pattern also matches
//! absolute paths. `*` stops at `/`, `**` does not, `**/` is zero or more directories. For `exec`
//! and `network` the glob is over the command text and `*` matches anything.

pub mod approvals;
pub mod audit;
pub mod config;
pub mod decide;
pub mod destructive;
pub mod engine;
pub mod folders;
pub mod glob;
pub mod journal;
pub mod ops;
pub mod paths;
pub mod plan;
pub mod secrets;
pub mod shell;
mod util;

pub use config::*;
pub use decide::*;
pub use engine::*;
pub use folders::{FolderSource, OpenedFolder, UserNamed};
pub use ops::*;
pub use paths::{Dirs, FsResolver, PathResolver};
pub use plan::*;
pub use util::{atomic_write_private, rfc3339};

pub(crate) fn decide_label(op: &Operation) -> String {
    match op {
        Operation::Exec(e) => paths::sanitize(&paths::display_command(&e.argv)),
        Operation::Stat { path }
        | Operation::Read { path }
        | Operation::Realpath { path }
        | Operation::Write { path, .. }
        | Operation::Delete { path } => paths::sanitize(path),
        Operation::Search { dir } => paths::sanitize(dir),
        Operation::OpenFolder { path, .. } => paths::sanitize(path),
        Operation::Cancel => String::new(),
    }
}
