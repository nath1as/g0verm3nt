//! Capability probing, fail-closed sandbox command construction, clean environments and
//! credential hiding. Moved from `agd-runtime::sandbox`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use agd_proto::effect::{SandboxCapabilities, SandboxProfile};
use thiserror::Error;
use tokio::process::Command;

use crate::search::find_executable_in_path;

/// `LANDLOCK_CREATE_RULESET_VERSION` flag from `<linux/landlock.h>`.
const LANDLOCK_CREATE_RULESET_VERSION: libc::c_uint = 1;

/// Sensitive home-relative directories hidden via `--tmpfs` inside sandboxes.
pub const SENSITIVE_HOME_DIRS: &[&str] = &[
    ".ssh",
    ".gnupg",
    ".aws",
    ".kube",
    ".docker",
    ".config/gcloud",
    ".mozilla",
    ".config/chromium",
    ".config/google-chrome",
    ".config/gh",
    ".config/op",
    ".config/doctl",
    ".config/rclone",
    ".azure",
    ".terraform.d",
    ".password-store",
    ".local/share/keyrings",
];

/// Sensitive home-relative files hidden via `--ro-bind /dev/null` inside sandboxes.
pub const SENSITIVE_HOME_FILES: &[&str] = &[
    ".netrc",
    ".git-credentials",
    ".config/git/credentials",
    ".cargo/credentials.toml",
    ".cargo/credentials",
    ".npmrc",
    ".pypirc",
    ".vault-token",
];

/// Allowlisted environment variables inherited from the parent process when present.
const ENV_ALLOWLIST: &[&str] = &["PATH", "LANG", "TERM"];

/// Unified error type for sandbox construction and command execution.
#[derive(Debug, Error)]
pub enum SandboxError {
    #[error("sandbox profile '{profile}' unsupported on this host: {reason}")]
    UnsupportedSandbox {
        profile: SandboxProfile,
        reason: String,
    },
    #[error("invalid sandbox configuration: {0}")]
    InvalidConfig(String),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("os error: {0}")]
    Os(String),
}

pub type Result<T> = std::result::Result<T, SandboxError>;

/// Probes `bwrap` (including an unprivileged namespace smoke test) and Landlock ABI support.
pub fn probe_sandbox_capabilities() -> SandboxCapabilities {
    let bwrap_path = find_executable_in_path("bwrap");
    let (bwrap_available, bwrap_error) = match &bwrap_path {
        Some(path) => probe_bwrap_smoke(path),
        None => (
            false,
            Some("bubblewrap ('bwrap') binary not found on PATH".to_string()),
        ),
    };

    let landlock_lsm_enabled = check_landlock_lsm_active();
    let landlock_abi = if landlock_lsm_enabled {
        probe_landlock_abi()
    } else {
        None
    };

    SandboxCapabilities {
        bwrap_path,
        bwrap_available,
        bwrap_error,
        landlock_lsm_enabled,
        landlock_abi,
    }
}

fn probe_bwrap_smoke(bwrap_path: &Path) -> (bool, Option<String>) {
    let mut cmd = std::process::Command::new(bwrap_path);
    cmd.env_clear();
    if let Some(path) = std::env::var_os("PATH") {
        cmd.env("PATH", path);
    }
    cmd.args(["--ro-bind", "/", "/", "--", "true"]);

    match cmd.output() {
        Ok(out) if out.status.success() => (true, None),
        Ok(out) => {
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
            let detail = if stderr.is_empty() {
                format!("bwrap smoke test exited with status {}", out.status)
            } else {
                format!("bwrap smoke test failed (status {}): {stderr}", out.status)
            };
            (false, Some(detail))
        }
        Err(err) => (
            false,
            Some(format!("failed to execute bwrap smoke test: {err}")),
        ),
    }
}

fn check_landlock_lsm_active() -> bool {
    match std::fs::read_to_string("/sys/kernel/security/lsm") {
        Ok(contents) => contents
            .split(',')
            .map(str::trim)
            .any(|lsm| lsm == "landlock"),
        // If securityfs is unreadable inside a container, fall back to querying the syscall.
        Err(_) => probe_landlock_abi().is_some(),
    }
}

#[allow(unsafe_code)]
fn probe_landlock_abi() -> Option<u32> {
    // SAFETY: Calling `landlock_create_ruleset(NULL, 0, LANDLOCK_CREATE_RULESET_VERSION)`
    // queries the kernel's Landlock ABI version without dereferencing any pointer.
    let rc = unsafe {
        libc::syscall(
            libc::SYS_landlock_create_ruleset,
            std::ptr::null::<libc::c_void>(),
            0_usize,
            LANDLOCK_CREATE_RULESET_VERSION,
        )
    };
    if rc > 0 { u32::try_from(rc).ok() } else { None }
}

/// Fail-closed enforcement: non-`HostFull` profiles MUST be rejected when `bwrap` is unavailable.
pub fn validate_profile_supported(
    profile: SandboxProfile,
    caps: &SandboxCapabilities,
) -> Result<()> {
    match profile {
        SandboxProfile::HostFull => Ok(()),
        SandboxProfile::ReadOnly
        | SandboxProfile::WorktreeRwNetDisabled
        | SandboxProfile::NetDisabled => {
            if caps.bwrap_available {
                Ok(())
            } else {
                let reason = caps.bwrap_error.clone().unwrap_or_else(|| {
                    "bubblewrap (bwrap) unavailable or user namespaces restricted".to_string()
                });
                Err(SandboxError::UnsupportedSandbox { profile, reason })
            }
        }
    }
}

/// A stricter, client-chosen confinement for one run: the sandboxed command sees the user's home
/// directory as an empty tmpfs, with only the worktree (read-write) and `read_only` paths bound
/// back in. It is a local type on purpose: it is never part of an `EffectRequest`, so a server
/// cannot select or loosen it. Only valid with [`SandboxProfile::WorktreeRwNetDisabled`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LocalConfinement {
    /// Home directory to hide; `$HOME` when `None`.
    pub home: Option<PathBuf>,
    /// Extra paths bound read-only on top of the empty home (each only if it exists; symlinks
    /// are resolved; a path that resolves into a credential path is skipped).
    pub read_only: Vec<PathBuf>,
}

/// Further client-chosen confinement for one run, on top of [`LocalConfinement`] (which it
/// requires). Like `LocalConfinement` it is never part of an `EffectRequest`. The default is
/// today's shape: workspace read-write, `.git` writable, network off.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ConfineOptions {
    /// Do not bind the workspace read-write: it stays read-only like the rest of the file
    /// system (`readonly` mode). Writes only land in the private `/tmp`.
    pub workspace_read_only: bool,
    /// Bind `<workspace>/.git` read-only on top of the writable workspace (`auto` mode).
    pub git_read_only: bool,
    /// Leave the network namespace alone (`confined-net`); everything else stays confined.
    pub network: bool,
}

impl ConfineOptions {
    /// Whether any option departs from the default shape.
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

/// Specification for building a sanitized, optionally sandboxed child command.
#[derive(Debug, Clone)]
pub struct SandboxCommandSpec {
    pub program: String,
    pub args: Vec<String>,
    pub cwd: PathBuf,
    pub profile: SandboxProfile,
    /// Writable directory bound into the sandbox for [`SandboxProfile::WorktreeRwNetDisabled`].
    pub worktree_dir: Option<PathBuf>,
    /// Explicit environment variables injected on top of the allowlisted clean environment.
    pub extra_env: BTreeMap<String, String>,
    /// Home-relative or absolute credential paths explicitly exempted from hiding.
    pub exempt_credential_paths: Vec<PathBuf>,
    /// Optional override for `HOME` when resolving sensitive credential paths.
    pub home_dir: Option<PathBuf>,
    /// Optional override for the `bwrap` binary path.
    pub bwrap_path: Option<PathBuf>,
    /// Client-chosen home hiding (see [`LocalConfinement`]); `None` keeps the profile as is.
    pub confinement: Option<LocalConfinement>,
    /// Extra client-chosen confinement; non-default values require `confinement`.
    pub confine_options: ConfineOptions,
}

impl SandboxCommandSpec {
    pub fn new(
        program: impl Into<String>,
        cwd: impl Into<PathBuf>,
        profile: SandboxProfile,
    ) -> Self {
        Self {
            program: program.into(),
            args: Vec::new(),
            cwd: cwd.into(),
            profile,
            worktree_dir: None,
            extra_env: BTreeMap::new(),
            exempt_credential_paths: Vec::new(),
            home_dir: None,
            bwrap_path: None,
            confinement: None,
            confine_options: ConfineOptions::default(),
        }
    }
}

/// Fully resolved command + sanitized environment ready to spawn with `env_clear()` and `process_group(0)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuiltCommand {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub cwd: PathBuf,
    pub env: BTreeMap<String, String>,
    pub profile: SandboxProfile,
}

impl BuiltCommand {
    /// Materializes a [`tokio::process::Command`] with `env_clear()`, strict allowlisted env,
    /// and a dedicated process group (`process_group(0)`).
    pub fn to_tokio_command(&self) -> Command {
        let mut cmd = Command::new(&self.program);
        cmd.args(&self.args);
        cmd.current_dir(&self.cwd);
        cmd.env_clear();
        cmd.envs(&self.env);
        cmd.process_group(0);
        cmd
    }
}

/// Builds a sanitized [`BuiltCommand`], enforcing fail-closed capability checks and credential hiding.
pub fn build_sandboxed_command(
    spec: &SandboxCommandSpec,
    caps: &SandboxCapabilities,
) -> Result<BuiltCommand> {
    if spec.program.trim().is_empty() {
        return Err(SandboxError::InvalidConfig(
            "program name must not be empty".to_string(),
        ));
    }

    validate_profile_supported(spec.profile, caps)?;

    let env = build_clean_env(&spec.extra_env, spec.profile != SandboxProfile::HostFull);

    if spec.profile == SandboxProfile::HostFull {
        return Ok(BuiltCommand {
            program: PathBuf::from(&spec.program),
            args: spec.args.clone(),
            cwd: spec.cwd.clone(),
            env,
            profile: spec.profile,
        });
    }

    let bwrap_program = spec
        .bwrap_path
        .clone()
        .or_else(|| caps.bwrap_path.clone())
        .unwrap_or_else(|| PathBuf::from("bwrap"));

    let mut args = vec![
        "--die-with-parent".to_string(),
        "--new-session".to_string(),
        "--ro-bind".to_string(),
        "/".to_string(),
        "/".to_string(),
        "--dev".to_string(),
        "/dev".to_string(),
        "--proc".to_string(),
        "/proc".to_string(),
        "--tmpfs".to_string(),
        "/tmp".to_string(),
    ];

    let home = spec
        .home_dir
        .clone()
        .or_else(|| std::env::var_os("HOME").map(PathBuf::from));

    if let Some(conf) = &spec.confinement {
        if spec.profile != SandboxProfile::WorktreeRwNetDisabled {
            return Err(SandboxError::InvalidConfig(
                "home confinement requires the worktree_rw_net_disabled profile".to_string(),
            ));
        }
        let home_dir = conf.home.clone().or(home).ok_or_else(|| {
            SandboxError::InvalidConfig("home confinement needs a home directory".to_string())
        })?;
        args.extend(confinement_args(&home_dir, conf, &spec.confine_options)?);
    } else if !spec.confine_options.is_default() {
        return Err(SandboxError::InvalidConfig(
            "confinement options require a home confinement".to_string(),
        ));
    } else if let Some(home_dir) = home {
        append_credential_hiding_args(&mut args, &home_dir, &spec.exempt_credential_paths, None);
    }

    match spec.profile {
        SandboxProfile::ReadOnly => {}
        SandboxProfile::NetDisabled => {
            args.push("--unshare-net".to_string());
        }
        SandboxProfile::WorktreeRwNetDisabled => {
            let rw_dir = spec.worktree_dir.as_deref().ok_or_else(|| {
                SandboxError::InvalidConfig(
                    "worktree_rw_net_disabled profile requires worktree_dir".to_string(),
                )
            })?;
            let opts = &spec.confine_options;
            // Read-only mode still re-binds the workspace (it may live under the hidden home),
            // just not writable.
            let rw_str = rw_dir.to_string_lossy().into_owned();
            args.push(if opts.workspace_read_only {
                "--ro-bind".to_string()
            } else {
                "--bind".to_string()
            });
            args.push(rw_str.clone());
            args.push(rw_str);
            if opts.git_read_only
                && !opts.workspace_read_only
                && let Ok(git) = std::fs::canonicalize(rw_dir.join(".git"))
            {
                let git = git.to_string_lossy().into_owned();
                args.push("--ro-bind".to_string());
                args.push(git.clone());
                args.push(git);
            }
            if !opts.network {
                args.push("--unshare-net".to_string());
            }
        }
        SandboxProfile::HostFull => unreachable!("handled above"),
    }

    args.push("--chdir".to_string());
    args.push(spec.cwd.to_string_lossy().into_owned());
    args.push("--".to_string());
    args.push(spec.program.clone());
    args.extend(spec.args.iter().cloned());

    Ok(BuiltCommand {
        program: bwrap_program,
        args,
        cwd: spec.cwd.clone(),
        env,
        profile: spec.profile,
    })
}

fn build_clean_env(
    extra_env: &BTreeMap<String, String>,
    isolated: bool,
) -> BTreeMap<String, String> {
    let parent_vars = ENV_ALLOWLIST.iter().filter_map(|&key| {
        std::env::var_os(key).map(|val| (key.to_string(), val.to_string_lossy().into_owned()))
    });
    build_clean_env_from(parent_vars, extra_env, isolated)
}

fn build_clean_env_from<I>(
    parent_vars: I,
    extra_env: &BTreeMap<String, String>,
    isolated: bool,
) -> BTreeMap<String, String>
where
    I: IntoIterator<Item = (String, String)>,
{
    let mut env = BTreeMap::new();
    for (key, val) in parent_vars {
        if ENV_ALLOWLIST.contains(&key.as_str()) {
            env.insert(key, val);
        }
    }
    for (k, v) in extra_env {
        env.insert(k.clone(), v.clone());
    }
    if isolated {
        env.insert("TMPDIR".to_string(), "/tmp".to_string());
    }
    env
}

/// bwrap arguments for [`LocalConfinement`]: hide other homes and secret stores, make the home
/// an empty tmpfs, bind the read-only extras, then re-hide credential paths below them.
fn confinement_args(
    home_dir: &Path,
    conf: &LocalConfinement,
    opts: &ConfineOptions,
) -> Result<Vec<String>> {
    if !home_dir.is_absolute() || home_dir.parent().is_none() {
        return Err(SandboxError::InvalidConfig(format!(
            "cannot hide home directory '{}'",
            home_dir.display()
        )));
    }
    let canon_home = std::fs::canonicalize(home_dir).unwrap_or_else(|_| home_dir.to_path_buf());
    // Own process and IPC namespaces: the command cannot see or signal host processes.
    let mut args = vec!["--unshare-pid".to_string(), "--unshare-ipc".to_string()];
    // Other users' homes, root's home, runtime sockets, removable and data mounts and a few
    // world-readable system stores go away. The workspace is bound afterwards, so a workspace
    // that lives under one of these still appears.
    for top in CONFINED_HIDDEN_DIRS {
        if let Ok(canon) = std::fs::canonicalize(top)
            && canon.is_dir()
            && canon.parent().is_some()
        {
            args.push("--tmpfs".to_string());
            args.push(canon.to_string_lossy().into_owned());
        }
    }
    if opts.network {
        // `/run` is hidden above; keep the resolver configuration that usually lives there.
        let resolve = Path::new("/run/systemd/resolve");
        if resolve.is_dir() {
            args.push("--ro-bind".to_string());
            args.push("/run/systemd/resolve".to_string());
            args.push("/run/systemd/resolve".to_string());
        }
    }
    args.push("--tmpfs".to_string());
    args.push(canon_home.to_string_lossy().into_owned());

    let mut bound = Vec::new();
    for path in &conf.read_only {
        if !path.is_absolute() {
            continue;
        }
        let Ok(canon) = std::fs::canonicalize(path) else {
            continue;
        };
        if resolves_into_credential(path, &canon, home_dir, &canon_home) {
            continue;
        }
        let dest = match path.strip_prefix(home_dir) {
            Ok(rel) => canon_home.join(rel),
            Err(_) => path.clone(),
        };
        args.push("--ro-bind".to_string());
        args.push(canon.to_string_lossy().into_owned());
        args.push(dest.to_string_lossy().into_owned());
        bound.push(dest);
    }
    // A bound directory may contain credential paths (`~/.config` holds `gcloud`): hide them.
    if !bound.is_empty() {
        append_credential_hiding_args(&mut args, &canon_home, &[], Some(&bound));
    }
    Ok(args)
}

/// Directories hidden with an empty tmpfs under home confinement, when present.
const CONFINED_HIDDEN_DIRS: &[&str] = &[
    "/home",
    "/root",
    // Runtime sockets (the Docker socket, agent sockets) and other mounted volumes.
    "/run",
    "/mnt",
    "/media",
    "/srv",
    "/var/tmp",
    "/var/log",
    "/var/backups",
    "/var/spool",
    "/var/mail",
];

/// Whether a confined command (home hidden, see [`LocalConfinement`]) cannot see `path` unless
/// the path is inside a folder bound back in: it lies under `home` or under one of the directories
/// emptied for the run (`/home`, `/root`, `/run`, `/mnt`, ...). Lexical: the caller passes the
/// canonical form when it has one.
pub fn confined_hides(path: &Path, home: &Path) -> bool {
    if !home.as_os_str().is_empty() && home.parent().is_some() && path.starts_with(home) {
        return true;
    }
    CONFINED_HIDDEN_DIRS.iter().any(|d| path.starts_with(d))
}

fn resolves_into_credential(path: &Path, canon: &Path, home: &Path, canon_home: &Path) -> bool {
    for form in [path, canon] {
        if form
            .file_name()
            .is_some_and(|n| n.as_encoded_bytes().starts_with(b".env"))
        {
            return true;
        }
        for base in [home, canon_home] {
            for rel in SENSITIVE_HOME_DIRS.iter().chain(SENSITIVE_HOME_FILES) {
                if form.starts_with(base.join(rel)) {
                    return true;
                }
            }
        }
    }
    false
}

fn append_credential_hiding_args(
    args: &mut Vec<String>,
    home_dir: &Path,
    exempt_paths: &[PathBuf],
    only_under: Option<&[PathBuf]>,
) {
    for rel in SENSITIVE_HOME_DIRS {
        let candidate = home_dir.join(rel);
        if is_exempt(&candidate, exempt_paths)
            || !path_exists_no_follow(&candidate)
            || only_under.is_some_and(|b| !b.iter().any(|d| candidate.starts_with(d)))
        {
            continue;
        }
        let target = candidate.to_string_lossy().into_owned();
        if candidate.is_dir() {
            args.push("--tmpfs".to_string());
            args.push(target);
        } else {
            args.push("--ro-bind".to_string());
            args.push("/dev/null".to_string());
            args.push(target);
        }
    }

    for rel in SENSITIVE_HOME_FILES {
        let candidate = home_dir.join(rel);
        if is_exempt(&candidate, exempt_paths)
            || !path_exists_no_follow(&candidate)
            || only_under.is_some_and(|b| !b.iter().any(|d| candidate.starts_with(d)))
        {
            continue;
        }
        let target = candidate.to_string_lossy().into_owned();
        if candidate.is_dir() {
            args.push("--tmpfs".to_string());
            args.push(target);
        } else {
            args.push("--ro-bind".to_string());
            args.push("/dev/null".to_string());
            args.push(target);
        }
    }
}

fn path_exists_no_follow(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok()
}

fn is_exempt(candidate: &Path, exempt_paths: &[PathBuf]) -> bool {
    let canon_candidate = std::fs::canonicalize(candidate).ok();
    exempt_paths.iter().any(|exempt| {
        if candidate == exempt || candidate.starts_with(exempt) {
            return true;
        }
        match (&canon_candidate, std::fs::canonicalize(exempt).ok()) {
            (Some(c), Some(e)) => c == &e || c.starts_with(&e),
            _ => false,
        }
    })
}
/// Marks the calling process (e.g. `agathodaemond`) as a child subreaper so orphaned
/// descendant processes reparent here instead of PID 1.
#[allow(unsafe_code)]
pub fn enable_child_subreaper() -> Result<()> {
    // SAFETY: `PR_SET_CHILD_SUBREAPER` takes a scalar integer flag (`1`) and
    // zeroed trailing arguments; no pointers are passed or dereferenced.
    let rc = unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) };
    if rc == 0 {
        Ok(())
    } else {
        Err(SandboxError::Io(std::io::Error::last_os_error()))
    }
}

/// Sends `SIGKILL` to an entire process group (`-pgid`).
///
/// Treats `ESRCH` (group already exited) as `Ok(())` so timeout/cancellation races stay idempotent.
#[allow(unsafe_code)]
pub fn kill_process_group(pgid: u32) -> Result<()> {
    if pgid == 0 {
        return Err(SandboxError::InvalidConfig(
            "refusing to signal process group 0 (caller's own group)".to_string(),
        ));
    }
    let pid_t = libc::pid_t::try_from(pgid)
        .map_err(|_| SandboxError::InvalidConfig(format!("invalid pgid {pgid}")))?;

    // SAFETY: Sending `SIGKILL` to a validated positive PGID negated (`-pid_t`)
    // has no memory safety preconditions.
    let rc = unsafe { libc::kill(-pid_t, libc::SIGKILL) };
    if rc == 0 {
        return Ok(());
    }
    let err = std::io::Error::last_os_error();
    if err.raw_os_error() == Some(libc::ESRCH) {
        return Ok(());
    }
    Err(SandboxError::Io(err))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn mock_caps(bwrap_available: bool) -> SandboxCapabilities {
        SandboxCapabilities {
            bwrap_path: Some(PathBuf::from("/usr/bin/bwrap")),
            bwrap_available,
            bwrap_error: if bwrap_available {
                None
            } else {
                Some("userns disabled by AppArmor".to_string())
            },
            landlock_lsm_enabled: false,
            landlock_abi: None,
        }
    }

    #[test]
    fn env_clear_strips_sensitive_parent_vars() {
        let mut extra = BTreeMap::new();
        extra.insert("AGD_ALLOWED_TEST".to_string(), "ok".to_string());
        let cleaned = build_clean_env_from(
            [
                ("PATH".to_string(), "/usr/bin".to_string()),
                (
                    "ANTHROPIC_API_KEY".to_string(),
                    "sk-ant-fake-secret".to_string(),
                ),
                ("OPENAI_API_KEY".to_string(), "sk-fake-secret".to_string()),
                ("HOME".to_string(), "/home/tester".to_string()),
            ],
            &extra,
            false,
        );
        assert!(!cleaned.contains_key("ANTHROPIC_API_KEY"));
        assert!(!cleaned.contains_key("OPENAI_API_KEY"));
        assert!(!cleaned.contains_key("HOME"));
        assert_eq!(cleaned.get("PATH").map(String::as_str), Some("/usr/bin"));
        assert_eq!(
            cleaned.get("AGD_ALLOWED_TEST").map(String::as_str),
            Some("ok")
        );
    }

    #[test]
    fn fail_closed_rejects_worktree_rw_when_bwrap_unavailable() {
        let caps = mock_caps(false);
        assert!(validate_profile_supported(SandboxProfile::HostFull, &caps).is_ok());

        for profile in [
            SandboxProfile::ReadOnly,
            SandboxProfile::WorktreeRwNetDisabled,
            SandboxProfile::NetDisabled,
        ] {
            let err = validate_profile_supported(profile, &caps).unwrap_err();
            assert!(
                matches!(err, SandboxError::UnsupportedSandbox { profile: p, .. } if p == profile),
                "expected UnsupportedSandbox for {profile:?}, got {err:?}"
            );
        }

        let mut spec =
            SandboxCommandSpec::new("echo", "/tmp", SandboxProfile::WorktreeRwNetDisabled);
        spec.worktree_dir = Some(PathBuf::from("/tmp"));
        let err = build_sandboxed_command(&spec, &caps).unwrap_err();
        assert!(matches!(
            err,
            SandboxError::UnsupportedSandbox {
                profile: SandboxProfile::WorktreeRwNetDisabled,
                ..
            }
        ));
    }

    #[test]
    fn bwrap_argv_construction_includes_unshare_net_rw_bind_and_credential_hiding() {
        let tmp_home = tempfile::tempdir().unwrap();
        let ssh_dir = tmp_home.path().join(".ssh");
        let aws_dir = tmp_home.path().join(".aws");
        let kube_dir = tmp_home.path().join(".kube");
        let netrc_file = tmp_home.path().join(".netrc");
        let worktree = tempfile::tempdir().unwrap();

        std::fs::create_dir_all(&ssh_dir).unwrap();
        std::fs::create_dir_all(&aws_dir).unwrap();
        std::fs::create_dir_all(&kube_dir).unwrap();
        std::fs::write(&netrc_file, "machine example.com").unwrap();

        let caps = mock_caps(true);
        let mut spec = SandboxCommandSpec::new(
            "cargo",
            worktree.path(),
            SandboxProfile::WorktreeRwNetDisabled,
        );
        spec.args = vec!["test".to_string()];
        spec.worktree_dir = Some(worktree.path().to_path_buf());
        spec.home_dir = Some(tmp_home.path().to_path_buf());
        spec.exempt_credential_paths = vec![kube_dir.clone()];
        spec.extra_env
            .insert("TMPDIR".to_string(), "/host/unsafe/tmp".to_string());

        let built = build_sandboxed_command(&spec, &caps).unwrap();
        assert_eq!(built.program, PathBuf::from("/usr/bin/bwrap"));
        assert_eq!(built.env.get("TMPDIR").map(String::as_str), Some("/tmp"));

        let args = &built.args;
        assert!(args.contains(&"--die-with-parent".to_string()));
        assert!(args.contains(&"--new-session".to_string()));
        assert!(args.contains(&"--unshare-net".to_string()));

        // Verify RW worktree bind pair.
        let wt_str = worktree.path().to_string_lossy().into_owned();
        let has_rw_bind = args
            .windows(3)
            .any(|w| w[0] == "--bind" && w[1] == wt_str && w[2] == wt_str);
        assert!(has_rw_bind, "missing --bind for worktree in {args:?}");

        // Verify `.ssh` and `.aws` directories hidden via `--tmpfs`.
        let ssh_str = ssh_dir.to_string_lossy().into_owned();
        let aws_str = aws_dir.to_string_lossy().into_owned();
        assert!(
            args.windows(2)
                .any(|w| w[0] == "--tmpfs" && w[1] == ssh_str)
        );
        assert!(
            args.windows(2)
                .any(|w| w[0] == "--tmpfs" && w[1] == aws_str)
        );

        // Verify `.netrc` file hidden via `--ro-bind /dev/null`.
        let netrc_str = netrc_file.to_string_lossy().into_owned();
        assert!(
            args.windows(3)
                .any(|w| w[0] == "--ro-bind" && w[1] == "/dev/null" && w[2] == netrc_str)
        );

        // Verify exempted `.kube` is NOT hidden.
        let kube_str = kube_dir.to_string_lossy().into_owned();
        assert!(!args.contains(&kube_str));

        // Verify `-- cargo test` tail.
        let sep_idx = args.iter().position(|a| a == "--").unwrap();
        assert_eq!(&args[sep_idx + 1..], &["cargo", "test"]);
    }

    #[test]
    fn confined_argv_hides_home_binds_extras_read_only_then_worktree_read_write() {
        let tmp = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(tmp.path()).unwrap();
        let home = base.join("home");
        let wt = base.join("wt");
        for d in [".cargo", ".ssh", ".config/gcloud", "wt-link-target"] {
            std::fs::create_dir_all(home.join(d)).unwrap();
        }
        std::fs::create_dir_all(&wt).unwrap();
        std::os::unix::fs::symlink(home.join(".ssh"), home.join("sneaky")).unwrap();
        let mut spec = SandboxCommandSpec::new("ls", &wt, SandboxProfile::WorktreeRwNetDisabled);
        spec.worktree_dir = Some(wt.clone());
        spec.confinement = Some(LocalConfinement {
            home: Some(home.clone()),
            read_only: vec![
                home.join(".cargo"),
                home.join(".ssh"),
                home.join("sneaky"),
                home.join("missing"),
                home.join(".config"),
            ],
        });
        let args = build_sandboxed_command(&spec, &mock_caps(true))
            .unwrap()
            .args;
        let h = home.to_string_lossy().into_owned();
        let w = wt.to_string_lossy().into_owned();
        let pos = |pat: &[&str]| {
            args.windows(pat.len())
                .position(|win| win.iter().zip(pat).all(|(a, b)| a == b))
        };
        let tmpfs_home = pos(&["--tmpfs", &h]).expect("home tmpfs");
        let cargo = pos(&["--ro-bind", &format!("{h}/.cargo"), &format!("{h}/.cargo")]).unwrap();
        let config = pos(&[
            "--ro-bind",
            &format!("{h}/.config"),
            &format!("{h}/.config"),
        ])
        .unwrap();
        let hide_gcloud = pos(&["--tmpfs", &format!("{h}/.config/gcloud")]).unwrap();
        let rw = pos(&["--bind", &w, &w]).unwrap();
        let net = pos(&["--unshare-net"]).unwrap();
        assert!(tmpfs_home < cargo && cargo < config && config < hide_gcloud);
        assert!(hide_gcloud < rw && rw < net);
        assert!(pos(&["--ro-bind", "/", "/"]).unwrap() < tmpfs_home);
        // Credential paths (directly or through a symlink) and missing paths are never bound.
        assert!(
            !args
                .iter()
                .any(|a| a.ends_with("/.ssh") || a.ends_with("/sneaky"))
        );
        assert!(!args.iter().any(|a| a.ends_with("/missing")));
        // Not allowed without the worktree profile.
        spec.profile = SandboxProfile::NetDisabled;
        assert!(matches!(
            build_sandboxed_command(&spec, &mock_caps(true)),
            Err(SandboxError::InvalidConfig(_))
        ));
    }

    #[test]
    fn several_folders_are_bound_one_read_write_and_the_others_read_only() {
        let tmp = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(tmp.path()).unwrap();
        let home = base.join("home");
        let (a, b, c) = (
            home.join("Code/a"),
            home.join("Code/b"),
            base.join("srv-like/c"),
        );
        for d in [&a, &b, &c] {
            std::fs::create_dir_all(d).unwrap();
        }
        // The command works in `a`; `b` and `c` (one outside the home directory) are visible
        // read-only, bound before the writable one.
        let mut spec = SandboxCommandSpec::new("ls", &a, SandboxProfile::WorktreeRwNetDisabled);
        spec.worktree_dir = Some(a.clone());
        spec.confinement = Some(LocalConfinement {
            home: Some(home.clone()),
            read_only: vec![b.clone(), c.clone()],
        });
        let args = build_sandboxed_command(&spec, &mock_caps(true))
            .unwrap()
            .args;
        let pos = |pat: &[&str]| {
            args.windows(pat.len())
                .position(|w| w.iter().zip(pat).all(|(x, y)| x == y))
        };
        let s = |p: &Path| p.to_string_lossy().into_owned();
        let tmpfs_home = pos(&["--tmpfs", &s(&home)]).expect("home hidden");
        let ro_b = pos(&["--ro-bind", &s(&b), &s(&b)]).expect("b read-only");
        let ro_c = pos(&["--ro-bind", &s(&c), &s(&c)]).expect("c read-only");
        let rw_a = pos(&["--bind", &s(&a), &s(&a)]).expect("a writable");
        assert!(tmpfs_home < ro_b && ro_b < rw_a && ro_c < rw_a);
        assert!(pos(&["--bind", &s(&b), &s(&b)]).is_none());
        assert!(pos(&["--bind", &s(&c), &s(&c)]).is_none());
        // The same rule decides what a confined command cannot see.
        assert!(confined_hides(&home.join("Code/other"), &home));
        assert!(confined_hides(
            Path::new("/home/x/y"),
            Path::new("/nonexistent")
        ));
        assert!(!confined_hides(Path::new("/usr/bin"), &home));
        assert!(!confined_hides(&home, Path::new("")));
    }

    fn shape_args(opts: ConfineOptions) -> (Vec<String>, String, String) {
        let tmp = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(tmp.path()).unwrap();
        let home = base.join("home");
        let wt = base.join("wt");
        std::fs::create_dir_all(home.join(".cargo")).unwrap();
        std::fs::create_dir_all(wt.join(".git")).unwrap();
        let mut spec = SandboxCommandSpec::new("ls", &wt, SandboxProfile::WorktreeRwNetDisabled);
        spec.worktree_dir = Some(wt.clone());
        spec.confinement = Some(LocalConfinement {
            home: Some(home.clone()),
            read_only: vec![home.join(".cargo")],
        });
        spec.confine_options = opts;
        let args = build_sandboxed_command(&spec, &mock_caps(true))
            .unwrap()
            .args;
        // Keep the temp dir alive only for the build; the strings are what we inspect.
        (
            args,
            wt.to_string_lossy().into_owned(),
            home.to_string_lossy().into_owned(),
        )
    }

    fn has(args: &[String], pat: &[&str]) -> bool {
        args.windows(pat.len())
            .any(|w| w.iter().zip(pat).all(|(a, b)| a == b))
    }

    #[test]
    fn confine_options_shape_the_workspace_git_and_network_arguments() {
        // Default: rw workspace, no ro .git, network unshared.
        let (a, wt, _) = shape_args(ConfineOptions::default());
        assert!(has(&a, &["--bind", &wt, &wt]));
        assert!(!has(&a, &["--ro-bind", &format!("{wt}/.git")]));
        assert!(a.contains(&"--unshare-net".to_string()));

        // Read-only workspace: re-bound read-only, never read-write.
        let (a, wt, _) = shape_args(ConfineOptions {
            workspace_read_only: true,
            ..Default::default()
        });
        assert!(has(&a, &["--ro-bind", &wt, &wt]));
        assert!(!a.contains(&"--bind".to_string()));
        assert!(a.contains(&"--unshare-net".to_string()));

        // Auto: .git read-only after the read-write bind.
        let (a, wt, _) = shape_args(ConfineOptions {
            git_read_only: true,
            ..Default::default()
        });
        let git = format!("{wt}/.git");
        let rw = a
            .windows(3)
            .position(|w| w == ["--bind", &wt, &wt])
            .unwrap();
        let ro = a
            .windows(3)
            .position(|w| w == ["--ro-bind", &git, &git])
            .unwrap();
        assert!(rw < ro);

        // confined-net: no --unshare-net, still pid/ipc isolated and home hidden.
        let (a, _, home) = shape_args(ConfineOptions {
            network: true,
            ..Default::default()
        });
        assert!(!a.contains(&"--unshare-net".to_string()));
        assert!(a.contains(&"--unshare-pid".to_string()));
        assert!(has(&a, &["--tmpfs", &home]));
    }

    #[test]
    fn confine_options_require_a_home_confinement() {
        let mut spec = SandboxCommandSpec::new("ls", "/tmp", SandboxProfile::WorktreeRwNetDisabled);
        spec.worktree_dir = Some(PathBuf::from("/tmp"));
        spec.confine_options.network = true;
        assert!(matches!(
            build_sandboxed_command(&spec, &mock_caps(true)),
            Err(SandboxError::InvalidConfig(_))
        ));
    }

    #[test]
    fn probe_sandbox_capabilities_runs_cleanly() {
        let caps = probe_sandbox_capabilities();
        if !caps.bwrap_available {
            assert!(caps.bwrap_error.is_some());
        }
    }
}
