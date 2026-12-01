//! The decision function: [`decide`] maps an [`Operation`] and an [`Env`] to a [`Decision`].
//!
//! Evaluation order (spec section 4): hard refusals (credential paths, the secrets file, golem's
//! own configuration, the journal, browser profiles; in `readonly` and `auto`) -> `deny` rules
//! -> things asked about on their own terms (server-chosen environment, a working directory
//! outside the workspace) -> folder rules (nearest folder first) -> system rules -> the mode.
//! Within one scope the most specific match wins and `ask` beats `allow` on a tie.
//!
//! The function is pure: it reads nothing but the files it resolves paths against (through the
//! [`PathResolver`]) and changes nothing. The engine applies the consequences (consuming
//! approvals, auditing, persisting).

use std::path::{Path, PathBuf};

use agd_proto::effect::{HostInfo, SandboxProfile};

use crate::approvals::{Approvals, OnceGrant, OnceGrants, Stage};
use crate::config::{
    Action, Config, Found, Mode, ModeInfo, Rule, RuleDecision, SandboxKind, applicable, best,
    command_specificity, first_deny, path_rule_specificity, resolve_mode,
};
use crate::destructive::analyze_command;
use crate::folders::{UserNamed, refusal};
use crate::glob::{self, GlobMode};
use crate::ops::{ExecOp, Operation};
use crate::paths::{
    Dirs, PathResolver, Place, containing_root, display_command, normalize_lexical, place, sanitize,
};
use crate::plan::{Confinement, ExecPlan, read_only_extras};
use crate::secrets::SecretStore;

/// Everything besides the operation that a decision depends on.
#[derive(Clone, Copy)]
pub struct Env<'a> {
    /// Golem's own host description (never anything the server sent).
    pub host: &'a HostInfo,
    pub config: &'a Config,
    pub dirs: &'a Dirs,
    pub secrets: &'a SecretStore,
    pub approvals: &'a Approvals,
    pub once: &'a OnceGrants,
    pub resolver: &'a dyn PathResolver,
    /// Read the profile `host_full` of an `Exec` as "no preference" (it is what the daemon's
    /// `bash` tool sends by default, not a statement that the command needs the whole machine):
    /// the command then runs with the loosest confinement the user's rules allow without asking
    /// (confined unless an `exec` or `network` allow rule says more). Off, `host_full` is asked
    /// about as an unconfined command.
    pub hostfull_means_default: bool,
    /// The mind's context holds untrusted content (the local daemon marks the request). The
    /// decision then asks where it would have allowed on the strength of a mode or an allow
    /// rule: `dangerzone` counts as `auto`; a grant of the network or of no sandbox is ignored;
    /// a write or delete outside the workspace (or in `.git`) asks even with an allow rule; a
    /// secret is asked about even when a rule binds it. `deny` rules and the hard refusals
    /// apply as always. Never makes anything looser.
    pub untrusted: bool,
    /// The folders opened besides the workspace (canonical; see
    /// [`crate::Engine::opened_folders`]). Inside means inside the workspace or any of them.
    pub opened: &'a [PathBuf],
    /// What the user typed to the agent (see [`UserNamed`]); consulted only to open a folder.
    pub named: &'a UserNamed,
}

/// Who decided, for the audit log and `/permissions`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decider {
    /// A built-in refusal (the text is the reason).
    HardRefusal(String),
    Rule(Rule),
    Mode(ModeInfo),
    /// An approval golem sent.
    Approval(String),
    /// A "yes once" the user just gave.
    Answer,
    /// Fixed behaviour (cancel, unknown secret, empty command).
    Policy(String),
}

impl Decider {
    pub fn describe(&self) -> String {
        match self {
            Decider::HardRefusal(r) => format!("refusal: {r}"),
            Decider::Rule(r) => format!("rule: {}", r.describe()),
            Decider::Mode(m) => format!("mode: {}", m.describe(None)),
            Decider::Approval(id) => format!("approval {id}"),
            Decider::Answer => "answer: yes once".to_string(),
            Decider::Policy(p) => format!("policy: {p}"),
        }
    }
}

/// What the engine must consume after an `Allow` is acted on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Consume {
    Approval(String),
    Once(OnceGrant),
}

/// An allowed operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Allowed {
    pub decider: Decider,
    /// How to run an `Exec`; `None` for every other operation.
    pub plan: Option<ExecPlan>,
    pub consume: Vec<Consume>,
    /// An allowed `OpenFolder`: the canonical folder the engine must now count as opened (it
    /// does so when it records the decision).
    pub opens: Option<PathBuf>,
}

/// A refused operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Denied {
    pub reason: String,
    pub decider: Decider,
}

/// The five answers to a question.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Answer {
    YesOnce,
    AlwaysHere,
    AlwaysEverywhere,
    No,
    Never,
}

/// Which answers a question offers and the exact rule each "always"/"never" creates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Offered {
    pub yes_once: bool,
    /// A rule for the current workspace folder.
    pub always_here: Option<Rule>,
    /// The same rule, system-wide.
    pub always_everywhere: Option<Rule>,
    pub no: bool,
    /// A system-wide `deny` rule for the same target.
    pub never: Option<Rule>,
    /// What "always here" does when it is not a rule (opening a folder writes the folder with
    /// mode `auto`): shown in place of the rule's line.
    pub always_text: Option<String>,
}

impl Offered {
    /// The offered answers in display order.
    pub fn answers(&self) -> Vec<Answer> {
        let mut v = Vec::new();
        if self.yes_once {
            v.push(Answer::YesOnce);
        }
        if self.always_here.is_some() {
            v.push(Answer::AlwaysHere);
        }
        if self.always_everywhere.is_some() {
            v.push(Answer::AlwaysEverywhere);
        }
        if self.no {
            v.push(Answer::No);
        }
        if self.never.is_some() {
            v.push(Answer::Never);
        }
        v
    }

    fn once_only() -> Self {
        Self {
            yes_once: true,
            always_here: None,
            always_everywhere: None,
            no: true,
            never: None,
            always_text: None,
        }
    }

    fn for_rule(allow: Rule, deny: Rule, workspace: &str) -> Self {
        Self {
            yes_once: true,
            always_here: Some(allow.clone().in_folder(workspace)),
            always_everywhere: Some(allow),
            no: true,
            never: Some(deny),
            always_text: None,
        }
    }
}

/// The question shown to the user for an `Ask`. All text is sanitised.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Question {
    /// The engine's handle for this question; [`crate::Engine::apply_answer`] takes it. `0` until
    /// the engine has registered the question.
    pub id: u64,
    /// What is being done, for example `write file` or `run command`.
    pub operation: String,
    /// The path or command.
    pub subject: String,
    /// Why golem is asking.
    pub why: String,
    pub offered: Offered,
    /// How a "yes" will run an `Exec` (`None` for other operations).
    pub plan: Option<ExecPlan>,
    pub decided_by: Decider,
    pub(crate) op: Operation,
    pub(crate) stage: Stage,
}

impl Question {
    pub fn operation_under_question(&self) -> &Operation {
        &self.op
    }
}

/// What to do with an operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    Allow(Allowed),
    /// Prompt the user; [`crate::Engine::apply_answer`] turns the answer into the next decision.
    Ask(Question),
    /// Refuse; the reason goes back to the server.
    Deny(Denied),
}

impl Decision {
    pub fn is_allow(&self) -> bool {
        matches!(self, Decision::Allow(_))
    }
    pub fn is_ask(&self) -> bool {
        matches!(self, Decision::Ask(_))
    }
    pub fn is_deny(&self) -> bool {
        matches!(self, Decision::Deny(_))
    }
    pub fn plan(&self) -> Option<&ExecPlan> {
        match self {
            Decision::Allow(a) => a.plan.as_ref(),
            _ => None,
        }
    }
}

fn deny(reason: impl Into<String>, decider: Decider) -> Decision {
    Decision::Deny(Denied {
        reason: reason.into(),
        decider,
    })
}

struct Ctx<'a> {
    env: &'a Env<'a>,
    /// The mode in force for the folder the operation touches.
    mode: ModeInfo,
    /// The folder the operation touches: the workspace, or the opened folder containing its
    /// path (rules, "always here" and the exec plan are scoped to it).
    workspace: PathBuf,
    ws_str: String,
    /// The real workspace and every opened folder, canonical.
    roots: Vec<PathBuf>,
}

/// Decides what to do with `op`.
pub fn decide(op: &Operation, env: &Env<'_>) -> Decision {
    let root = PathBuf::from(&env.host.workspace_root);
    let real_workspace = env.resolver.resolve(&root).unwrap_or(root);
    let mut roots = vec![real_workspace.clone()];
    roots.extend(env.opened.iter().cloned());
    // The folder the operation touches decides the mode, the rules and the sandbox.
    let touched = match op {
        Operation::Stat { path }
        | Operation::Realpath { path }
        | Operation::Read { path }
        | Operation::Write { path, .. }
        | Operation::Delete { path } => Some(path.as_str()),
        Operation::Search { dir } => Some(dir.as_str()),
        Operation::Exec(e) => Some(e.cwd.as_str()),
        Operation::OpenFolder { .. } | Operation::Cancel => None,
    };
    let workspace = touched
        .filter(|raw| Path::new(raw).is_absolute())
        .and_then(|raw| env.resolver.resolve(Path::new(raw)))
        .and_then(|resolved| containing_root(&resolved, &roots).cloned())
        .unwrap_or(real_workspace);
    let mode = resolve_mode(env.config, &workspace, env.resolver);
    let ctx = Ctx {
        env,
        mode,
        ws_str: workspace.to_string_lossy().into_owned(),
        workspace,
        roots,
    };
    match op {
        Operation::Cancel => Decision::Allow(Allowed {
            decider: Decider::Policy("cancel".into()),
            plan: None,
            consume: vec![],
            opens: None,
        }),
        Operation::Stat { path } | Operation::Realpath { path } | Operation::Read { path } => {
            decide_file(op, path, Action::Read, &ctx)
        }
        Operation::Search { dir } => decide_file(op, dir, Action::Read, &ctx),
        Operation::Write { path, .. } => decide_file(op, path, Action::Write, &ctx),
        Operation::Delete { path } => decide_file(op, path, Action::Delete, &ctx),
        Operation::Exec(e) => decide_exec(op, e, &ctx),
        Operation::OpenFolder {
            path,
            user_named,
            implicit,
        } => decide_open(op, path, *user_named, *implicit, &ctx),
    }
}

fn operation_label(op: &Operation) -> &'static str {
    match op {
        Operation::Stat { .. } | Operation::Realpath { .. } => "inspect",
        Operation::Read { .. } => "read file",
        Operation::Search { .. } => "search directory",
        Operation::Write { .. } => "write file",
        Operation::Delete { .. } => "delete file",
        Operation::Exec(_) => "run command",
        Operation::OpenFolder { .. } => "open folder",
        Operation::Cancel => "cancel",
    }
}

// ---- files -------------------------------------------------------------------------------

fn decide_file(op: &Operation, raw: &str, action: Action, ctx: &Ctx<'_>) -> Decision {
    let env = ctx.env;
    let write = action != Action::Read;
    let dz = ctx.mode.mode == Mode::Dangerzone && !env.untrusted;
    let place = match place(raw, &ctx.roots, env.host, env.dirs, env.resolver) {
        Ok(p) => p,
        Err(reason) => return deny(reason.clone(), Decider::HardRefusal(reason)),
    };
    if let Place::Protected(p) = &place
        && p.applies(dz, write)
    {
        return deny(p.reason.clone(), Decider::HardRefusal(p.reason.clone()));
    }
    let resolved = env
        .resolver
        .resolve(Path::new(raw))
        .unwrap_or_else(|| PathBuf::from(raw));
    let home = Path::new(&env.host.home);
    let found = applicable(env.config, &ctx.workspace, env.resolver, action, |r| {
        path_rule_specificity(r, &resolved, &ctx.workspace, home)
    });
    if let Some(rule) = first_deny(&found) {
        return deny(
            format!("denied by a rule: {}", rule.describe()),
            Decider::Rule(rule.clone()),
        );
    }
    let allowed = |decider: Decider| {
        Decision::Allow(Allowed {
            decider,
            plan: None,
            consume: vec![],
            opens: None,
        })
    };
    if dz {
        return allowed(Decider::Mode(ctx.mode.clone()));
    }
    let ask = |why: &str, decider: Decider| -> Decision {
        let pattern = glob::escape(&resolved.to_string_lossy());
        let offered = Offered::for_rule(
            Rule::new(action, pattern.clone(), RuleDecision::Allow),
            Rule::new(action, pattern, RuleDecision::Deny),
            &ctx.ws_str,
        );
        let q = Question {
            id: 0,
            operation: operation_label(op).to_string(),
            subject: sanitize(raw),
            why: sanitize(why),
            offered,
            plan: None,
            decided_by: decider.clone(),
            op: op.clone(),
            stage: Stage::Path,
        };
        match unlock(&q, ctx, true) {
            Some(consume) => Decision::Allow(Allowed {
                decider: consume
                    .iter()
                    .find_map(|c| match c {
                        crate::decide::Consume::Approval(id) => Some(Decider::Approval(id.clone())),
                        _ => None,
                    })
                    .unwrap_or(Decider::Answer),
                plan: None,
                consume,
                opens: None,
            }),
            None => Decision::Ask(q),
        }
    };
    match best(&found) {
        Some(rule)
            if rule.decision == RuleDecision::Allow
                && env.untrusted
                && write
                && !matches!(place, Place::Inside { git: false, .. }) =>
        {
            return ask(
                "untrusted content is in context: a rule alone does not allow this write",
                Decider::Rule(rule.clone()),
            );
        }
        Some(rule) if rule.decision == RuleDecision::Allow => {
            return allowed(Decider::Rule(rule.clone()));
        }
        Some(rule) => return ask("a rule asks about this", Decider::Rule(rule.clone())),
        None => {}
    }
    let mode = Decider::Mode(ctx.mode.clone());
    match (action, &place) {
        (Action::Read, Place::Inside { .. }) => allowed(mode),
        (Action::Read, _) => ask("the path is outside the workspace", mode),
        _ if ctx.mode.mode == Mode::Readonly => deny(
            format!(
                "refused: {} here is in readonly mode ({}); change the mode or add a rule",
                if action == Action::Delete {
                    "deleting"
                } else {
                    "writing"
                },
                ctx.mode.describe(None)
            ),
            mode,
        ),
        (_, Place::Inside { git: false, .. }) => allowed(mode),
        (_, Place::Inside { git: true, .. }) => ask("the path is inside a .git directory", mode),
        _ => ask("the path is outside the workspace", mode),
    }
}

// ---- opening a folder ----------------------------------------------------------------------

/// `folder_open`: may the agent work within `raw`? Allowed without a question when the folder is
/// inside the workspace or an opened folder already, when the folder's own mode is `dangerzone`,
/// or when the user typed the path (`claim`, confirmed by the engine's own record); asked about
/// otherwise (an `implicit` opening is never asked about: refused unless the record covers it); refused for `/`, the home directory, system and credential paths, golem's own
/// directories and any folder that contains the workspace.
fn decide_open(op: &Operation, raw: &str, claim: bool, implicit: bool, ctx: &Ctx<'_>) -> Decision {
    let env = ctx.env;
    let refuse = |reason: String| deny(reason.clone(), Decider::HardRefusal(reason));
    if raw.is_empty() || raw.contains('\0') {
        return refuse("invalid path".to_string());
    }
    let path = Path::new(raw);
    if !path.is_absolute() {
        return refuse(format!("path '{}' is not absolute", sanitize(raw)));
    }
    let Some(resolved) = env.resolver.resolve(path) else {
        return refuse(format!("path '{}' cannot be resolved", sanitize(raw)));
    };
    if !env.resolver.is_dir(&resolved) {
        return deny(
            format!("'{}' is not an existing folder", sanitize(raw)),
            Decider::Policy("not a folder".into()),
        );
    }
    for form in [normalize_lexical(path), resolved.clone()] {
        if let Some(why) = refusal(&form, env.host, env.dirs, env.resolver) {
            return refuse(format!("cannot open {}: {why}", sanitize(raw)));
        }
    }
    let workspace = &ctx.roots[0];
    if workspace.starts_with(&resolved) && *workspace != resolved {
        return refuse(format!(
            "cannot open {}: it contains the workspace folder",
            sanitize(raw)
        ));
    }
    let allowed = |decider: Decider, opens: Option<PathBuf>| {
        Decision::Allow(Allowed {
            decider,
            plan: None,
            consume: vec![],
            opens,
        })
    };
    if resolved.starts_with(workspace) {
        return allowed(Decider::Policy("inside the workspace".into()), None);
    }
    if env.opened.iter().any(|o| resolved.starts_with(o)) {
        return allowed(Decider::Policy("already open".into()), None);
    }
    // A deny rule on files in the folder keeps it closed.
    let home = Path::new(&env.host.home);
    let probe = resolved.join("x");
    let found = applicable(env.config, &resolved, env.resolver, Action::Read, |r| {
        path_rule_specificity(r, &probe, &resolved, home)
            .or_else(|| path_rule_specificity(r, &resolved, &resolved, home))
    });
    if let Some(rule) = first_deny(&found) {
        return deny(
            format!("denied by a rule: {}", rule.describe()),
            Decider::Rule(rule.clone()),
        );
    }
    // An implicit opening (a tool call referred to a path the user typed) is allowed on the
    // engine's own record of the user's typing and on nothing else: no mode, no claim alone,
    // and never a question.
    if implicit {
        if env.named.covers(&resolved) {
            return allowed(
                Decider::Policy("the user named this path".into()),
                Some(resolved),
            );
        }
        return deny(
            "the folder is outside the opened folders and you did not name it".to_string(),
            Decider::Policy("not named by the user".into()),
        );
    }
    let mode = resolve_mode(env.config, &resolved, env.resolver);
    if mode.mode == Mode::Dangerzone && !env.untrusted {
        return allowed(Decider::Mode(mode), Some(resolved));
    }
    if claim && env.named.covers(&resolved) {
        return allowed(
            Decider::Policy("the user named this path".into()),
            Some(resolved),
        );
    }
    let shown = resolved.to_string_lossy().into_owned();
    let pattern = format!("{}/**", glob::escape(&shown));
    let mut offered = Offered::for_rule(
        Rule::new(Action::Read, pattern.clone(), RuleDecision::Allow),
        Rule::new(Action::Read, pattern, RuleDecision::Deny),
        &shown,
    );
    offered.always_everywhere = None;
    offered.always_text = Some(format!(
        "keep {} open, mode {}",
        sanitize(&shown),
        if mode.mode == Mode::Readonly {
            "readonly"
        } else {
            "auto"
        }
    ));
    let q = Question {
        id: 0,
        operation: "open folder".to_string(),
        subject: sanitize(&format!("work within {shown}?")),
        why: sanitize(if claim {
            "this path was not typed by you in this session"
        } else {
            "the folder is outside the opened folders and you did not name it"
        }),
        offered,
        plan: None,
        decided_by: Decider::Mode(mode),
        op: op.clone(),
        stage: Stage::Path,
    };
    match unlock(&q, ctx, false) {
        Some(consume) => Decision::Allow(Allowed {
            decider: Decider::Answer,
            plan: None,
            consume,
            opens: Some(resolved),
        }),
        None => Decision::Ask(q),
    }
}

/// Whether an approval or a "yes once" unlocks the question; the consumption to apply.
fn unlock(
    q: &Question,
    ctx: &Ctx<'_>,
    approvals_count: bool,
) -> Option<Vec<crate::decide::Consume>> {
    let env = ctx.env;
    if approvals_count
        && env.approvals.unlocks(&q.op, env.resolver)
        && let Some(id) = q.op.approval()
    {
        return Some(vec![Consume::Approval(id.to_string())]);
    }
    let fp = q.op.fingerprint();
    env.once.has(&fp, &q.stage).then(|| {
        vec![Consume::Once(OnceGrant {
            op: fp,
            stage: q.stage.clone(),
        })]
    })
}

// ---- commands ----------------------------------------------------------------------------

fn kind_of(k: SandboxKind) -> Confinement {
    match k {
        SandboxKind::Confined => Confinement::Confined,
        SandboxKind::ConfinedNet => Confinement::ConfinedNet,
        SandboxKind::Unconfined => Confinement::Unconfined,
    }
}

fn sandbox_kind(c: Confinement) -> SandboxKind {
    match c {
        Confinement::Confined => SandboxKind::Confined,
        Confinement::ConfinedNet => SandboxKind::ConfinedNet,
        Confinement::Unconfined => SandboxKind::Unconfined,
    }
}

fn decide_exec(op: &Operation, e: &ExecOp, ctx: &Ctx<'_>) -> Decision {
    let env = ctx.env;
    let mode = if env.untrusted && ctx.mode.mode == Mode::Dangerzone {
        Mode::Auto
    } else {
        ctx.mode.mode
    };
    let dz = mode == Mode::Dangerzone;
    if e.argv.is_empty() {
        return deny("empty command", Decider::Policy("empty command".into()));
    }
    // The working directory is judged like any path.
    let cwd_place = match place(&e.cwd, &ctx.roots, env.host, env.dirs, env.resolver) {
        Ok(p) => p,
        Err(reason) => return deny(reason.clone(), Decider::HardRefusal(reason)),
    };
    if let Place::Protected(p) = &cwd_place
        && p.applies(dz, false)
    {
        return deny(p.reason.clone(), Decider::HardRefusal(p.reason.clone()));
    }
    let cmd = display_command(&e.argv);
    let subject = sanitize(&cmd);

    let mut secret_names: Vec<String> = Vec::new();
    for s in &e.secrets {
        if !secret_names.contains(s) {
            secret_names.push(s.clone());
        }
    }
    if let Some(unknown) = secret_names.iter().find(|s| !env.secrets.has(s)) {
        return deny(
            format!("unknown secret {}", sanitize(unknown)),
            Decider::Policy("unknown secret".into()),
        );
    }

    let (want, unusual) = match e.profile {
        SandboxProfile::WorktreeRwNetDisabled => (Confinement::Confined, false),
        SandboxProfile::ReadOnly => (Confinement::ConfinedNet, false),
        SandboxProfile::HostFull => (Confinement::Unconfined, false),
        SandboxProfile::NetDisabled => (Confinement::Confined, true),
    };
    let no_sandbox = !env.host.sandbox.bwrap_available;
    // Without a working sandbox the command would run unconfined: that is what is asked about.
    let want = if no_sandbox {
        Confinement::Unconfined
    } else {
        want
    };

    // The command as analysed: rules look at the whole text and at every simple command in it.
    let analysis = analyze_command(
        crate::paths::shell_command(&e.argv).unwrap_or(&cmd),
        Path::new(&e.cwd),
        env.config,
        env.resolver,
    );
    let cands = Candidates::new(&cmd, &e.argv, &analysis);

    let exec_res = resolve_over(env, &ctx.workspace, Action::Exec, &cands, |r, c| {
        command_specificity(r.pattern.as_deref()?, c)
    });
    if let Some(rule) = exec_res.deny {
        return deny(
            format!("denied by a rule: {}", rule.describe()),
            Decider::Rule(rule.clone()),
        );
    }
    let net_res = resolve_over(env, &ctx.workspace, Action::Network, &cands, |r, c| match r
        .pattern
        .as_deref()
    {
        None => Some(0),
        Some(p) => command_specificity(p, c),
    });
    if want >= Confinement::ConfinedNet
        && let Some(rule) = net_res.deny
    {
        return deny(
            format!("denied by a rule: {}", rule.describe()),
            Decider::Rule(rule.clone()),
        );
    }
    let mut secret_res: Vec<(String, Resolved<'_>)> = Vec::new();
    for name in &secret_names {
        let res = resolve_over(env, &ctx.workspace, Action::Secret, &cands, |r, c| {
            let pat = r.pattern.as_deref()?;
            let s1 = command_specificity_name(pat, name)?;
            match r.command.as_deref() {
                None => Some(s1),
                Some(cp) => Some(s1 + command_specificity(cp, c)?),
            }
        });
        if let Some(rule) = res.deny {
            return deny(
                format!("denied by a rule: {}", rule.describe()),
                Decider::Rule(rule.clone()),
            );
        }
        secret_res.push((name.clone(), res));
    }

    // The sandbox ceiling the user's rules grant without asking.
    let exec_ceiling = exec_res
        .allow
        .iter()
        .map(|r| r.sandbox.map_or(Confinement::Confined, kind_of))
        .min()
        .unwrap_or(Confinement::Confined);
    let net_ceiling = if net_res.allow.is_empty() {
        Confinement::Confined
    } else {
        Confinement::ConfinedNet
    };
    // Untrusted content in context: no grant widens the sandbox.
    let ceiling = if env.untrusted {
        Confinement::Confined
    } else {
        exec_ceiling.max(net_ceiling)
    };
    let approved = e.approval.is_some() && env.approvals.unlocks(op, env.resolver);
    let want = if env.hostfull_means_default
        && e.profile == SandboxProfile::HostFull
        && !no_sandbox
        && !approved
    {
        ceiling
    } else {
        want
    };

    let make_plan = |confinement: Confinement, git_writable: bool| -> ExecPlan {
        let confined = confinement != Confinement::Unconfined;
        ExecPlan {
            confinement,
            workspace_read_only: confined && mode == Mode::Readonly,
            git_writable: confined && git_writable && mode == Mode::Auto,
            hide_home: confined,
            home: (!env.host.home.is_empty()).then(|| PathBuf::from(&env.host.home)),
            read_only_extras: if confined {
                read_only_extras(env.config, env.host, env.dirs, env.resolver)
            } else {
                Vec::new()
            },
            workspace: ctx.workspace.clone(),
            other_folders: if confined {
                ctx.roots
                    .iter()
                    .filter(|r| !r.starts_with(&ctx.workspace))
                    .cloned()
                    .collect()
            } else {
                Vec::new()
            },
            secrets: secret_names.clone(),
        }
    };

    if dz {
        return Decision::Allow(Allowed {
            decider: Decider::Mode(ctx.mode.clone()),
            plan: Some(make_plan(Confinement::Unconfined, false)),
            consume: vec![],
            opens: None,
        });
    }

    let mut consume: Vec<Consume> = Vec::new();
    let mut decider: Option<Decider> = None;

    // Builds the question for a stage; `Some(Decision::Ask)` unless something unlocks it.
    let mut stage_ask = |stage: Stage,
                         why: String,
                         decided_by: Decider,
                         offered: Offered,
                         plan: ExecPlan,
                         approvals: bool,
                         subject: String,
                         operation: &str|
     -> Option<Decision> {
        let q = Question {
            id: 0,
            operation: operation.to_string(),
            subject,
            why: sanitize(&why),
            offered,
            plan: Some(plan),
            decided_by,
            op: op.clone(),
            stage,
        };
        match unlock(&q, ctx, approvals) {
            Some(c) => {
                if decider.is_none()
                    && let Some(Consume::Approval(id)) = c.first()
                {
                    decider = Some(Decider::Approval(id.clone()));
                }
                consume.extend(c);
                None
            }
            None => Some(Decision::Ask(q)),
        }
    };

    // Environment and working directory: asked on their own terms, never unlocked by an
    // approval or an allow rule.
    let yes_plan = make_plan(want, false);
    if !e.env.is_empty() {
        let names: Vec<&str> = e.env.iter().map(|(k, _)| k.as_str()).collect();
        if let Some(d) = stage_ask(
            Stage::Env,
            format!(
                "the request sets environment variables: {}",
                names.join(", ")
            ),
            Decider::Policy("server-chosen environment".into()),
            Offered::once_only(),
            yes_plan.clone(),
            false,
            subject.clone(),
            "run command",
        ) {
            return d;
        }
    }
    if !matches!(cwd_place, Place::Inside { .. }) {
        if let Some(d) = stage_ask(
            Stage::Cwd,
            "the working directory is outside the opened folders".to_string(),
            Decider::Policy("working directory outside the opened folders".into()),
            Offered::once_only(),
            yes_plan.clone(),
            false,
            format!("{subject}  (in {})", sanitize(&e.cwd)),
            "run command",
        ) {
            return d;
        }
    }

    let escaped = glob::escape(&cmd);
    let rule_offer = |kind: Confinement| {
        let deny_rule = Rule::new(Action::Exec, escaped.clone(), RuleDecision::Deny);
        if cands.strict {
            // A command that cannot be analysed is never allowed by a rule narrower than `*`,
            // so an "always" answer would not stick: offer only once, no and never.
            return Offered {
                never: Some(deny_rule),
                ..Offered::once_only()
            };
        }
        Offered::for_rule(
            Rule::new(Action::Exec, escaped.clone(), RuleDecision::Allow)
                .with_sandbox(sandbox_kind(kind)),
            deny_rule,
            &ctx.ws_str,
        )
    };
    let mode_decider = Decider::Mode(ctx.mode.clone());

    // The command itself.
    // A recognised git write together with other commands: the sandbox keeps `.git` read-only
    // unless the user says yes, so it is asked about rather than left to fail.
    let git_w = analysis.git_writable || analysis.mixed_git_write;
    let mixed_why = "this command writes git history together with other commands";
    let command_allow: Option<Rule> = exec_res.allow.first().map(|r| (*r).clone());
    let command_ask: Option<(String, Decider)> = if let Some(r) = exec_res.ask {
        Some((
            "a rule asks about this command".to_string(),
            Decider::Rule(r.clone()),
        ))
    } else if command_allow.is_some() || mode == Mode::Readonly {
        None
    } else {
        let first = analysis
            .unanalysable
            .first()
            .map(|why| format!("the command cannot be analysed: {why}"))
            .or_else(|| {
                analysis
                    .destructive
                    .first()
                    .map(|why| format!("destructive action: {why}"))
            });
        match (first, analysis.mixed_git_write) {
            (Some(why), true) => Some((format!("{why}; also, {mixed_why}"), mode_decider.clone())),
            (Some(why), false) => Some((why, mode_decider.clone())),
            (None, true) => Some((mixed_why.to_string(), mode_decider.clone())),
            (None, false) => None,
        }
    };
    if let Some((why, by)) = command_ask
        && let Some(d) = stage_ask(
            Stage::Command,
            why,
            by,
            rule_offer(want),
            make_plan(want, git_w),
            true,
            subject.clone(),
            "run command",
        )
    {
        return d;
    }

    // The sandbox: no looser than what an allow rule (or a network rule) grants.
    let sandbox_why = if unusual && command_allow.is_none() {
        Some("the sandbox lets the command write anywhere you can".to_string())
    } else if want > ceiling {
        Some(match want {
            _ if no_sandbox => "no sandbox is available on this machine".to_string(),
            Confinement::ConfinedNet => "the command needs the network".to_string(),
            _ => "the command runs without a sandbox".to_string(),
        })
    } else {
        None
    };
    if let Some(why) = sandbox_why {
        let by = match &command_allow {
            Some(r) => Decider::Rule(r.clone()),
            None => mode_decider.clone(),
        };
        let plan_kind = if unusual { Confinement::Confined } else { want };
        if let Some(d) = stage_ask(
            Stage::Sandbox,
            why,
            by,
            rule_offer(plan_kind),
            make_plan(plan_kind, git_w),
            true,
            subject.clone(),
            "run command",
        ) {
            return d;
        }
    }

    // Secrets: ask by default, unless a rule binds the secret to this command.
    for (name, res) in &secret_res {
        if !res.allow.is_empty() && !env.untrusted {
            continue;
        }
        let why = match res.ask {
            Some(_) => format!("a rule asks before using the secret {name}"),
            None => format!("using the secret {name} needs your approval"),
        };
        let allow = Rule::new(Action::Secret, glob::escape(name), RuleDecision::Allow)
            .for_command(escaped.clone());
        let denyr = Rule::new(Action::Secret, glob::escape(name), RuleDecision::Deny)
            .for_command(escaped.clone());
        if let Some(d) = stage_ask(
            Stage::Secret(name.clone()),
            why,
            mode_decider.clone(),
            Offered::for_rule(allow, denyr, &ctx.ws_str),
            make_plan(want, git_w),
            false,
            format!("{} (secret {})", sanitize(&cmd), sanitize(name)),
            "use secret",
        ) {
            return d;
        }
    }

    let decider = decider
        .or_else(|| command_allow.map(Decider::Rule))
        .unwrap_or(mode_decider);
    Decision::Allow(Allowed {
        decider,
        plan: Some(make_plan(want, git_w)),
        consume,
        opens: None,
    })
}

/// The texts rules are matched against: the whole command (and, for a `sh -c` command, the
/// script text) and every simple command the analyser extracted.
struct Candidates {
    whole: Vec<String>,
    simple: Vec<String>,
    /// The command could not be analysed: only rules as wide as `*` may allow it.
    strict: bool,
}

impl Candidates {
    fn new(cmd: &str, argv: &[String], analysis: &crate::shell::Analysis) -> Self {
        let mut whole = vec![cmd.to_string()];
        let inner = crate::paths::shell_command(argv).map(str::to_string);
        let full = crate::paths::argv_text(argv);
        for extra in inner.into_iter().chain(Some(full)) {
            if !whole.contains(&extra) {
                whole.push(extra);
            }
        }
        Self {
            whole,
            simple: analysis.commands.clone(),
            strict: !analysis.unanalysable.is_empty(),
        }
    }
}

/// What the rules of one action say about a command, looking at the whole text and at every
/// simple command inside it.
#[derive(Default)]
struct Resolved<'a> {
    /// A `deny` rule matched the text or any simple command.
    deny: Option<&'a Rule>,
    /// An `ask` rule is the decisive rule for the text or some simple command.
    ask: Option<&'a Rule>,
    /// The allow rules that cover the command: one for the whole text, or one for each simple
    /// command. Empty when an `ask` rule applies or the command is not fully covered.
    allow: Vec<&'a Rule>,
}

/// Whether an allow rule is wide enough to allow a command that cannot be analysed.
fn is_wide(rule: &Rule) -> bool {
    match rule.action {
        Action::Exec => rule.pattern.as_deref() == Some("*"),
        Action::Network => matches!(rule.pattern.as_deref(), None | Some("*")),
        Action::Secret => matches!(rule.command.as_deref(), None | Some("*")),
        _ => true,
    }
}

/// Whether an allow rule may allow a multi-command text as a whole: its pattern is `*`, or it has
/// no wildcard (it names this exact text). A pattern such as `cargo test*` matches
/// `cargo test && rm -rf x` as text, so for such texts it must cover each command instead.
fn names_whole_text(rule: &Rule) -> bool {
    let governing = match rule.action {
        Action::Secret => rule.command.as_deref(),
        _ => rule.pattern.as_deref(),
    };
    match governing {
        None | Some("*") => true,
        Some(p) => glob::specificity(p, GlobMode::Command) % 2 == 1,
    }
}

fn resolve_over<'a>(
    env: &Env<'a>,
    workspace: &Path,
    action: Action,
    cands: &Candidates,
    test: impl Fn(&Rule, &str) -> Option<usize>,
) -> Resolved<'a> {
    let per = |c: &str| -> Vec<Found<'a>> {
        let mut f = applicable(env.config, workspace, env.resolver, action, |r| test(r, c));
        if cands.strict {
            f.retain(|x| x.rule.decision != RuleDecision::Allow || is_wide(x.rule));
        }
        f
    };
    let multi = cands.simple.len() > 1;
    let mut res = Resolved::default();
    let mut whole_allow: Option<&'a Rule> = None;
    for c in &cands.whole {
        let mut f = per(c);
        if multi {
            f.retain(|x| x.rule.decision != RuleDecision::Allow || names_whole_text(x.rule));
        }
        res.deny = res.deny.or_else(|| first_deny(&f));
        match best(&f) {
            Some(r) if r.decision == RuleDecision::Ask => res.ask = res.ask.or(Some(r)),
            Some(r) => whole_allow = whole_allow.or(Some(r)),
            None => {}
        }
    }
    let mut simple_allow: Vec<&'a Rule> = Vec::new();
    let mut covered = !cands.simple.is_empty();
    for c in &cands.simple {
        let f = per(c);
        res.deny = res.deny.or_else(|| first_deny(&f));
        match best(&f) {
            Some(r) if r.decision == RuleDecision::Ask => {
                res.ask = res.ask.or(Some(r));
                covered = false;
            }
            Some(r) => simple_allow.push(r),
            None => covered = false,
        }
    }
    if res.ask.is_none() {
        if let Some(r) = whole_allow {
            res.allow = vec![r];
        } else if covered {
            res.allow = simple_allow;
        }
    }
    res
}

fn command_specificity_name(pattern: &str, name: &str) -> Option<usize> {
    glob::matches(pattern, name, GlobMode::Command)
        .then(|| glob::specificity(pattern, GlobMode::Command) + 1)
}
