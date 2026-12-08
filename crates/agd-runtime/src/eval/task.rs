//! Tasks of `agd eval`: a directory with starting files, a prompt, a check and limits.
//!
//! ```text
//! eval/tasks/<name>/
//!   task.toml      name, prompt, check command, limits, optional sequence membership
//!   start/         the files the model starts with (copied into a fresh git repository)
//!   overlay/       optional: files copied over the workspace just before the check (hidden
//!                  tests, so a model cannot pass by editing the tests)
//!   reference/     a reference solution: files copied over `start/` by the self-test only.
//!                  Never copied into a workspace the model can see.
//! ```
//!
//! A task is **solved** when its check command, run in the workspace after the model finished,
//! exits 0. The self-test proves every task is unsolved at the start and solved with its
//! reference solution applied.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

/// Limits applied to both arms of a task.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskLimits {
    /// LLM calls the model may make for the task (one turn).
    #[serde(default = "default_max_steps")]
    pub max_steps: usize,
    /// Wall-clock seconds for the whole run of one arm on the task.
    #[serde(default = "default_timeout_s")]
    pub timeout_s: u64,
    /// Wall-clock seconds for the check command.
    #[serde(default = "default_check_timeout_s")]
    pub check_timeout_s: u64,
}

fn default_max_steps() -> usize {
    16
}
fn default_timeout_s() -> u64 {
    600
}
fn default_check_timeout_s() -> u64 {
    120
}

impl Default for TaskLimits {
    fn default() -> Self {
        Self { max_steps: 16, timeout_s: 600, check_timeout_s: 120 }
    }
}

/// Membership of an ordered sequence of related tasks on one project.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SequenceInfo {
    pub group: String,
    /// 1-based position in the group.
    pub step: usize,
}

/// Rough hints for the cost estimate of `--dry-run` (never used for anything else).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EstimateHints {
    /// LLM calls a typical solving run makes.
    #[serde(default = "default_calls")]
    pub calls: u32,
    /// Tokens of tool output entering the context per call, on average.
    #[serde(default = "default_tool_tokens")]
    pub tool_tokens_per_call: u32,
}

fn default_calls() -> u32 {
    8
}
fn default_tool_tokens() -> u32 {
    700
}

impl Default for EstimateHints {
    fn default() -> Self {
        Self { calls: 8, tool_tokens_per_call: 700 }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct TaskFile {
    name: Option<String>,
    prompt: String,
    check: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    limits: TaskLimits,
    #[serde(default)]
    sequence: Option<SequenceInfo>,
    #[serde(default)]
    estimate: EstimateHints,
    /// Free-form task class (`short`, `long`, ...); `short` when absent.
    #[serde(default = "default_class")]
    class: String,
}

/// The class of a task that names none.
pub const DEFAULT_CLASS: &str = "short";

fn default_class() -> String {
    DEFAULT_CLASS.to_string()
}

/// Where a task came from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskSource {
    Local,
    Swebench,
}

#[derive(Debug, Clone)]
pub struct Task {
    pub name: String,
    pub dir: PathBuf,
    pub description: String,
    pub prompt: String,
    pub check: String,
    pub limits: TaskLimits,
    pub sequence: Option<SequenceInfo>,
    pub hints: EstimateHints,
    /// `task.toml`'s `class`, `short` when absent.
    pub class: String,
    pub source: TaskSource,
    /// Source-specific extra (the local image id of a SWE-bench testbed).
    pub extra: Option<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum TaskError {
    #[error("task {0}: {1}")]
    Invalid(String, String),
    #[error("{0}")]
    Io(String),
}

fn io_err(what: &str, path: &Path, e: std::io::Error) -> TaskError {
    TaskError::Io(format!("{what} {}: {e}", path.display()))
}

impl Task {
    /// Load one task directory.
    pub fn load(dir: &Path) -> Result<Task, TaskError> {
        let dir_name = dir.file_name().and_then(|n| n.to_str()).unwrap_or("?").to_string();
        let raw = std::fs::read_to_string(dir.join("task.toml")).map_err(|e| io_err("reading", &dir.join("task.toml"), e))?;
        let f: TaskFile = toml::from_str(&raw).map_err(|e| TaskError::Invalid(dir_name.clone(), e.to_string()))?;
        let name = f.name.unwrap_or(dir_name.clone());
        if name.is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
            return Err(TaskError::Invalid(dir_name, "name must be letters, digits, '-' or '_'".into()));
        }
        if !dir.join("start").is_dir() {
            return Err(TaskError::Invalid(name, "missing start/ directory".into()));
        }
        if f.prompt.trim().is_empty() || f.check.trim().is_empty() {
            return Err(TaskError::Invalid(name, "prompt and check must not be empty".into()));
        }
        if f.limits.max_steps == 0 || f.limits.timeout_s == 0 {
            return Err(TaskError::Invalid(name, "limits must be positive".into()));
        }
        Ok(Task {
            name,
            dir: dir.to_path_buf(),
            description: f.description,
            prompt: f.prompt.trim().to_string(),
            check: f.check,
            limits: f.limits,
            sequence: f.sequence,
            hints: f.estimate,
            class: f.class,
            source: TaskSource::Local,
            extra: None,
        })
    }

    /// The reference solution directory, when the task has one.
    pub fn reference_dir(&self) -> Option<PathBuf> {
        let d = self.dir.join("reference");
        d.is_dir().then_some(d)
    }

    fn overlay_dir(&self) -> Option<PathBuf> {
        let d = self.dir.join("overlay");
        d.is_dir().then_some(d)
    }

    /// Whether the task belongs to a sequence (a project with several related tasks).
    pub fn is_sequence(&self) -> bool {
        self.sequence.is_some()
    }
}

/// Load every task directory under `dir` (those with a `task.toml`), sorted by name; sequence
/// members are ordered by step inside their group. `only` filters by task name.
pub fn load_suite(dir: &Path, only: &[String]) -> Result<Vec<Task>, TaskError> {
    let mut tasks = Vec::new();
    let rd = std::fs::read_dir(dir).map_err(|e| io_err("reading", dir, e))?;
    let mut dirs: Vec<PathBuf> = rd.flatten().map(|e| e.path()).filter(|p| p.join("task.toml").is_file()).collect();
    dirs.sort();
    for d in dirs {
        tasks.push(Task::load(&d)?);
    }
    let mut seen = BTreeMap::new();
    for t in &tasks {
        if seen.insert(t.name.clone(), ()).is_some() {
            return Err(TaskError::Invalid(t.name.clone(), "duplicate task name".into()));
        }
    }
    if !only.is_empty() {
        for want in only {
            if !tasks.iter().any(|t| &t.name == want) {
                return Err(TaskError::Invalid(want.clone(), format!("no such task in {}", dir.display())));
            }
        }
        tasks.retain(|t| only.contains(&t.name));
    }
    tasks.sort_by(|a, b| {
        let key = |t: &Task| match &t.sequence {
            Some(s) => (s.group.clone(), s.step, t.name.clone()),
            None => (t.name.clone(), 0, t.name.clone()),
        };
        key(a).cmp(&key(b))
    });
    Ok(tasks)
}

/// Sequences in `tasks`: group name to the member tasks in step order.
pub fn sequences(tasks: &[Task]) -> BTreeMap<String, Vec<&Task>> {
    let mut m: BTreeMap<String, Vec<&Task>> = BTreeMap::new();
    for t in tasks {
        if let Some(s) = &t.sequence {
            m.entry(s.group.clone()).or_default().push(t);
        }
    }
    for v in m.values_mut() {
        v.sort_by_key(|t| t.sequence.as_ref().map_or(0, |s| s.step));
    }
    m
}

/// Copy the tree `src` into `dst` (created), files and directories only.
pub fn copy_tree(src: &Path, dst: &Path) -> Result<(), TaskError> {
    std::fs::create_dir_all(dst).map_err(|e| io_err("creating", dst, e))?;
    for entry in walkdir::WalkDir::new(src).min_depth(1) {
        let entry = entry.map_err(|e| TaskError::Io(e.to_string()))?;
        let rel = entry.path().strip_prefix(src).expect("under src");
        let target = dst.join(rel);
        if entry.file_type().is_dir() {
            std::fs::create_dir_all(&target).map_err(|e| io_err("creating", &target, e))?;
        } else if entry.file_type().is_file() {
            if let Some(parent) = target.parent() {
                std::fs::create_dir_all(parent).map_err(|e| io_err("creating", parent, e))?;
            }
            std::fs::copy(entry.path(), &target).map_err(|e| io_err("copying", entry.path(), e))?;
        }
    }
    Ok(())
}

/// The environment of git commands the harness itself runs: nothing of the user's git config.
fn git(ws: &Path, args: &[&str]) -> Result<(), TaskError> {
    let out = Command::new("git")
        .args(args)
        .current_dir(ws)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .output()
        .map_err(|e| TaskError::Io(format!("git {}: {e}", args.join(" "))))?;
    if out.status.success() {
        Ok(())
    } else {
        Err(TaskError::Io(format!("git {} failed: {}", args.join(" "), String::from_utf8_lossy(&out.stderr).trim())))
    }
}

/// Make `ws` (empty or absent) hold the starting files of `task` as a fresh git repository
/// with one commit.
pub fn materialize(task: &Task, ws: &Path) -> Result<(), TaskError> {
    if task.source == TaskSource::Swebench {
        if ws.exists() {
            std::fs::remove_dir_all(ws).map_err(|e| io_err("clearing", ws, e))?;
        }
        return super::swebench::extract_testbed(task, ws).map_err(TaskError::Io);
    }
    if ws.exists() {
        std::fs::remove_dir_all(ws).map_err(|e| io_err("clearing", ws, e))?;
    }
    copy_tree(&task.dir.join("start"), ws)?;
    git(ws, &["init", "-q", "-b", "main"])?;
    git(ws, &["config", "user.name", "eval"])?;
    git(ws, &["config", "user.email", "eval@localhost"])?;
    git(ws, &["config", "commit.gpgsign", "false"])?;
    git(ws, &["add", "-A"])?;
    git(ws, &["commit", "-q", "-m", "start"])?;
    Ok(())
}

/// Apply the task's reference solution over `ws` (self-test only).
pub fn apply_reference(task: &Task, ws: &Path) -> Result<(), TaskError> {
    let r = task
        .reference_dir()
        .ok_or_else(|| TaskError::Invalid(task.name.clone(), "no reference/ directory".into()))?;
    copy_tree(&r, ws)
}

/// Result of a check command.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckResult {
    pub passed: bool,
    pub timed_out: bool,
    pub exit_code: Option<i32>,
    /// The last lines of the output (at most 1,500 characters).
    pub output_tail: String,
}

/// Where the harness' own check commands keep their scratch state (never the user's).
#[derive(Debug, Clone)]
pub struct CheckEnv {
    pub home: PathBuf,
}

fn tail(s: &str, max: usize) -> String {
    let n = s.chars().count();
    if n <= max { s.to_string() } else { s.chars().skip(n - max).collect() }
}

/// Run the check of `task` in `ws`: first the hidden overlay is copied over the workspace, then
/// the command runs through `sh -c` with a cleared environment (PATH, a scratch HOME, the
/// toolchain locations) and a wall-clock limit. Exit 0 is a pass.
pub fn run_check(task: &Task, ws: &Path, env: &CheckEnv) -> CheckResult {
    if let Some(o) = task.overlay_dir()
        && let Err(e) = copy_tree(&o, ws)
    {
        return CheckResult { passed: false, timed_out: false, exit_code: None, output_tail: e.to_string() };
    }
    run_command(&task.check, ws, env, Duration::from_secs(task.limits.check_timeout_s))
}

/// Where the installed toolchains live, resolved the way rustup itself does:
/// `RUSTUP_HOME`, else `$HOME/.rustup`, else the passwd entry for our uid.
///
/// Checks are spawned with `env_clear()` and `HOME` pointed at the scratch dir
/// (see [`run_command`]), so the child cannot resolve this for itself. A parent
/// running with `HOME` unset *or empty* (sandboxes, some CI) used to leave
/// rustup with a relative `RUSTUP_HOME` and no toolchain at all, which made
/// every `cargo` task look unsolvable: `agd eval self-test` reported
/// rs-fix-failing-test, rs-implement-function and rs-refactor-two-files as
/// "fails with its reference" while all three pass when run by hand.
fn rustup_home() -> Option<PathBuf> {
    let non_empty = |k: &str| std::env::var_os(k).filter(|v| !v.is_empty()).map(PathBuf::from);
    pick_rustup_home(non_empty("RUSTUP_HOME"), non_empty("HOME"), passwd_home)
}

fn pick_rustup_home(
    rustup_env: Option<PathBuf>,
    home_env: Option<PathBuf>,
    passwd_home: impl FnOnce() -> Option<PathBuf>,
) -> Option<PathBuf> {
    rustup_env
        .or_else(|| home_env.map(|h| h.join(".rustup")))
        .or_else(|| passwd_home().map(|h| h.join(".rustup")))
}

#[cfg(unix)]
fn passwd_home() -> Option<PathBuf> {
    // Safe equivalent of getpwuid, since the crate denies unsafe: read our real
    // uid from /proc, then look that uid up in /etc/passwd. On a platform
    // without either file this degrades to None, which just means no fallback.
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    let uid = status
        .lines()
        .find_map(|l| l.strip_prefix("Uid:"))?
        .split_whitespace()
        .next()?
        .to_owned();
    let passwd = std::fs::read_to_string("/etc/passwd").ok()?;
    passwd.lines().find_map(|line| {
        let mut f = line.split(':');
        f.next()?;
        f.next()?;
        let this_uid = f.next()?;
        f.next()?;
        f.next()?;
        let home = f.next()?;
        (this_uid == uid && !home.is_empty()).then(|| PathBuf::from(home))
    })
}

#[cfg(not(unix))]
fn passwd_home() -> Option<PathBuf> {
    None
}

#[cfg(test)]
mod rustup_home_tests {
    use super::pick_rustup_home;
    use std::path::PathBuf;

    #[test]
    fn falls_back_to_passwd_when_home_is_missing_or_empty() {
        // The bug: an empty HOME produced a relative ".rustup", which rustup
        // then resolved against the scratch dir and found no toolchain in.
        let got = pick_rustup_home(None, None, || Some(PathBuf::from("/home/n")));
        assert_eq!(got, Some(PathBuf::from("/home/n/.rustup")));
    }

    #[test]
    fn rustup_home_env_wins() {
        let got = pick_rustup_home(Some(PathBuf::from("/opt/rustup")), Some(PathBuf::from("/home/n")), || None);
        assert_eq!(got, Some(PathBuf::from("/opt/rustup")));
    }

    #[test]
    fn home_beats_passwd() {
        let got = pick_rustup_home(None, Some(PathBuf::from("/home/other")), || Some(PathBuf::from("/home/n")));
        assert_eq!(got, Some(PathBuf::from("/home/other/.rustup")));
    }

    #[test]
    fn none_when_nothing_resolves() {
        assert_eq!(pick_rustup_home(None, None, || None), None);
    }
}
pub fn run_command(cmd: &str, ws: &Path, env: &CheckEnv, limit: Duration) -> CheckResult {
    let _ = std::fs::create_dir_all(&env.home);
    let mut c = Command::new("sh");
    c.arg("-c").arg(format!("{cmd} 2>&1"));
    c.current_dir(ws).env_clear();
    c.env("PATH", std::env::var_os("PATH").unwrap_or_default());
    c.env("HOME", &env.home);
    c.env("CARGO_HOME", env.home.join("cargo"));
    c.env("CARGO_NET_OFFLINE", "true");
    c.env("PYTHONDONTWRITEBYTECODE", "1");
    c.env("LANG", "C.UTF-8");
    // Toolchains are read from where they are installed; nothing is written there.
    if let Some(r) = rustup_home() {
        c.env("RUSTUP_HOME", r);
    }
    c.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null());
    {
        use std::os::unix::process::CommandExt;
        c.process_group(0);
    }
    let mut child = match c.spawn() {
        Ok(ch) => ch,
        Err(e) => return CheckResult { passed: false, timed_out: false, exit_code: None, output_tail: format!("spawn failed: {e}") },
    };
    let pgid = child.id() as i32;
    let mut stdout = child.stdout.take();
    let reader = std::thread::spawn(move || {
        use std::io::Read;
        let mut buf = Vec::new();
        if let Some(s) = stdout.as_mut() {
            let _ = s.read_to_end(&mut buf);
        }
        buf
    });
    let start = Instant::now();
    let (status, timed_out) = loop {
        match child.try_wait() {
            Ok(Some(st)) => break (Some(st), false),
            Ok(None) if start.elapsed() >= limit => {
                // SAFETY-free: kill(2) on the whole group through the shell.
                let _ = Command::new("kill").args(["-KILL", &format!("-{pgid}")]).status();
                let _ = child.kill();
                let st = child.wait().ok();
                break (st, true);
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(20)),
            Err(_) => break (None, false),
        }
    };
    let out = reader.join().unwrap_or_default();
    let code = status.and_then(|s| s.code());
    CheckResult {
        passed: !timed_out && code == Some(0),
        timed_out,
        exit_code: code,
        output_tail: tail(&String::from_utf8_lossy(&out), 1_500),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(crate) fn write(p: &Path, text: &str) {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
    }

    /// A tiny task: `answer.txt` must contain `42`.
    pub(crate) fn tiny_task(root: &Path, name: &str) -> PathBuf {
        let d = root.join(name);
        write(
            &d.join("task.toml"),
            "prompt = \"Put 42 into answer.txt\"\ncheck = \"grep -qx 42 answer.txt\"\n[limits]\nmax_steps = 4\ntimeout_s = 30\n",
        );
        write(&d.join("start/answer.txt"), "0\n");
        write(&d.join("reference/answer.txt"), "42\n");
        d
    }

    fn env() -> (tempfile::TempDir, CheckEnv) {
        let t = tempfile::tempdir().unwrap();
        let e = CheckEnv { home: t.path().join("home") };
        (t, e)
    }

    #[test]
    fn a_task_loads_materialises_fails_then_passes_with_the_reference() {
        let root = tempfile::tempdir().unwrap();
        tiny_task(root.path(), "tiny");
        let tasks = load_suite(root.path(), &[]).unwrap();
        assert_eq!(tasks.len(), 1);
        let (_t, cenv) = env();
        let ws = root.path().join("ws");
        materialize(&tasks[0], &ws).unwrap();
        assert!(ws.join(".git").is_dir());
        assert!(!run_check(&tasks[0], &ws, &cenv).passed, "unsolved at the start");
        apply_reference(&tasks[0], &ws).unwrap();
        assert!(run_check(&tasks[0], &ws, &cenv).passed, "solved with the reference");
    }

    #[test]
    fn the_reference_is_never_inside_the_workspace() {
        let root = tempfile::tempdir().unwrap();
        tiny_task(root.path(), "tiny");
        let t = Task::load(&root.path().join("tiny")).unwrap();
        let ws = root.path().join("ws");
        materialize(&t, &ws).unwrap();
        assert!(!ws.join("reference").exists());
        assert_eq!(std::fs::read_to_string(ws.join("answer.txt")).unwrap(), "0\n");
    }

    #[test]
    fn the_overlay_is_copied_in_just_before_the_check() {
        let root = tempfile::tempdir().unwrap();
        let d = tiny_task(root.path(), "tiny");
        write(&d.join("overlay/hidden.txt"), "x");
        let t = Task::load(&d).unwrap();
        let ws = root.path().join("ws");
        materialize(&t, &ws).unwrap();
        assert!(!ws.join("hidden.txt").exists());
        let (_t, cenv) = env();
        let _ = run_check(&t, &ws, &cenv);
        assert!(ws.join("hidden.txt").exists());
    }

    #[test]
    fn a_check_that_hangs_is_killed_and_reported_as_timed_out() {
        let (_t, cenv) = env();
        let ws = tempfile::tempdir().unwrap();
        let r = run_command("sleep 30", ws.path(), &cenv, Duration::from_millis(300));
        assert!(r.timed_out && !r.passed);
    }

    #[test]
    fn check_commands_do_not_see_the_users_environment() {
        let (_t, cenv) = env();
        let ws = tempfile::tempdir().unwrap();
        let r = run_command("test -z \"$ANTHROPIC_API_KEY$SYNTHETIC_API_KEY$OPENAI_API_KEY\" && echo ok", ws.path(), &cenv, Duration::from_secs(10));
        assert!(r.passed, "{r:?}");
        let r = run_command("echo $HOME", ws.path(), &cenv, Duration::from_secs(10));
        assert!(r.output_tail.trim().ends_with("home"), "{r:?}");
    }

    #[test]
    fn invalid_tasks_are_refused_with_the_reason() {
        let root = tempfile::tempdir().unwrap();
        let d = root.path().join("bad");
        write(&d.join("task.toml"), "prompt = \"x\"\ncheck = \"true\"\nbogus = 1\n");
        std::fs::create_dir_all(d.join("start")).unwrap();
        assert!(Task::load(&d).unwrap_err().to_string().contains("bogus"));
        let d2 = root.path().join("nostart");
        write(&d2.join("task.toml"), "prompt = \"x\"\ncheck = \"true\"\n");
        assert!(Task::load(&d2).unwrap_err().to_string().contains("start/"));
    }

    #[test]
    fn sequences_are_grouped_and_ordered_by_step() {
        let root = tempfile::tempdir().unwrap();
        for (n, step) in [("b-two", 2), ("a-one", 1), ("c-three", 3)] {
            let d = root.path().join(n);
            write(
                &d.join("task.toml"),
                &format!("prompt = \"p\"\ncheck = \"true\"\n[sequence]\ngroup = \"g\"\nstep = {step}\n"),
            );
            std::fs::create_dir_all(d.join("start")).unwrap();
        }
        let tasks = load_suite(root.path(), &[]).unwrap();
        let seq = sequences(&tasks);
        let names: Vec<&str> = seq["g"].iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, ["a-one", "b-two", "c-three"]);
        assert!(load_suite(root.path(), &["nope".into()]).is_err());
    }
}
