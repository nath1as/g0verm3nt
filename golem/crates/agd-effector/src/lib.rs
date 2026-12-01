//! Host effects for the mind's hands: file primitives, code search and sandboxed commands.
//! One implementation, used in-process by the daemon and by golem on the user's machine.
//! See `docs/specs/EFFECTOR.md`.

mod fs;
mod host;
mod run;
mod sandbox;
mod search;

pub use fs::realpath_nearest;
pub use host::Host;
pub use run::{CommandOutput, RunSpec, RunStatus, run_command};
pub use sandbox::{
    BuiltCommand, ConfineOptions, LocalConfinement, Result, SENSITIVE_HOME_DIRS,
    SENSITIVE_HOME_FILES, SandboxCommandSpec, SandboxError, build_sandboxed_command,
    confined_hides, enable_child_subreaper, kill_process_group, probe_sandbox_capabilities,
    validate_profile_supported,
};
pub use search::{
    SearchError, SearchMatch, SearchOutput, fallback_walkdir_search, find_executable_in_path,
    live_search,
};
