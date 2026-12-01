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
use crate::glob::{self, GlobMode};
use crate::ops::{ExecOp, Operation};
use crate::paths::{Dirs, PathResolver, Place, display_command, place, sanitize};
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
        }
    }

    fn for_rule(allow: Rule, deny: Rule, workspace: &str) -> Self {
        Self {
            yes_once: true,
            always_here: Some(allow.clone().in_folder(workspace)),
            always_everywhere: Some(allow),
            no: true,
            never: Some(deny),
        }
    }
}

/// The question shown to the user for an `Ask`. All text is sanitised.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Question {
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
    mode: ModeInfo,
    workspace: PathBuf,
    ws_str: String,
}

/// Decides what to do with `op`.
pub fn decide(op: &Operation, env: &Env<'_>) -> Decision {
    let root = PathBuf::from(&env.host.workspace_root);
    let workspace = env.resolver.resolve(&root).unwrap_or(root);
    let mode = resolve_mode(env.config, &workspace, env.resolver);
    let ctx = Ctx {
        env,
        mode,
        ws_str: workspace.to_string_lossy().into_owned(),
        workspace,
    };
    match op {
        Operation::Cancel => Decision::Allow(Allowed {
            decider: Decider::Policy("cancel".into()),
            plan: None,
            consume: vec![],
        }),
        Operation::Stat { path } | Operation::Realpath { path } | Operation::Read { path } => {
            decide_file(op, path, Action::Read, &ctx)
        }
        Operation::Search { dir } => decide_file(op, dir, Action::Read, &ctx),
        Operation::Write { path, .. } => decide_file(op, path, Action::Write, &ctx),
        Operation::Delete { path } => decide_file(op, path, Action::Delete, &ctx),
        Operation::Exec(e) => decide_exec(op, e, &ctx),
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
        Operation::Cancel => "cancel",
    }
}

// ---- files -------------------------------------------------------------------------------

fn decide_file(op: &Operation, raw: &str, action: Action, ctx: &Ctx<'_>) -> Decision {
    let env = ctx.env;
    let write = action != Action::Read;
    let dz = ctx.mode.mode == Mode::Dangerzone;
    let place = match place(raw, env.host, env.dirs, env.resolver) {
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
            }),
            None => Decision::Ask(q),
        }
    };
    match best(&found) {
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
        (_, Place::Inside { git: false }) => allowed(mode),
        (_, Place::Inside { git: true }) => ask("the path is inside a .git directory", mode),
        _ => ask("the path is outside the workspace", mode),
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
    let mode = ctx.mode.mode;
    let dz = mode == Mode::Dangerzone;
    if e.argv.is_empty() {
        return deny("empty command", Decider::Policy("empty command".into()));
    }
    // The working directory is judged like any path.
    let cwd_place = match place(&e.cwd, env.host, env.dirs, env.resolver) {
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

    // Rules.
    let exec_found = applicable(
        env.config,
        &ctx.workspace,
        env.resolver,
        Action::Exec,
        |r| command_specificity(r.pattern.as_deref()?, &cmd),
    );
    if let Some(rule) = first_deny(&exec_found) {
        return deny(
            format!("denied by a rule: {}", rule.describe()),
            Decider::Rule(rule.clone()),
        );
    }
    let net_found = applicable(
        env.config,
        &ctx.workspace,
        env.resolver,
        Action::Network,
        |r| match r.pattern.as_deref() {
            None => Some(0),
            Some(p) => command_specificity(p, &cmd),
        },
    );
    if want >= Confinement::ConfinedNet
        && let Some(rule) = first_deny(&net_found)
    {
        return deny(
            format!("denied by a rule: {}", rule.describe()),
            Decider::Rule(rule.clone()),
        );
    }
    let mut secret_found: Vec<(String, Vec<Found<'_>>)> = Vec::new();
    for name in &secret_names {
        let found = applicable(
            env.config,
            &ctx.workspace,
            env.resolver,
            Action::Secret,
            |r| {
                let pat = r.pattern.as_deref()?;
                let s1 = command_specificity_name(pat, name)?;
                match r.command.as_deref() {
                    None => Some(s1),
                    Some(c) => Some(s1 + command_specificity(c, &cmd)?),
                }
            },
        );
        if let Some(rule) = first_deny(&found) {
            return deny(
                format!("denied by a rule: {}", rule.describe()),
                Decider::Rule(rule.clone()),
            );
        }
        secret_found.push((name.clone(), found));
    }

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
            secrets: secret_names.clone(),
        }
    };

    if dz {
        return Decision::Allow(Allowed {
            decider: Decider::Mode(ctx.mode.clone()),
            plan: Some(make_plan(Confinement::Unconfined, false)),
            consume: vec![],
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
            "the working directory is outside the workspace".to_string(),
            Decider::Policy("working directory outside the workspace".into()),
            Offered::once_only(),
            yes_plan.clone(),
            false,
            format!("{subject}  (in {})", sanitize(&e.cwd)),
            "run command",
        ) {
            return d;
        }
    }

    let analysis = analyze_command(
        crate::paths::shell_command(&e.argv).unwrap_or(&cmd),
        Path::new(&e.cwd),
        env.config,
        env.resolver,
    );
    let exec_rule = best(&exec_found);
    let escaped = glob::escape(&cmd);
    let rule_offer = |kind: Confinement| {
        Offered::for_rule(
            Rule::new(Action::Exec, escaped.clone(), RuleDecision::Allow)
                .with_sandbox(sandbox_kind(kind)),
            Rule::new(Action::Exec, escaped.clone(), RuleDecision::Deny),
            &ctx.ws_str,
        )
    };
    let mode_decider = Decider::Mode(ctx.mode.clone());

    // The command itself.
    let mut command_allow: Option<Rule> = None;
    let command_ask: Option<(String, Decider)> = match exec_rule {
        Some(r) if r.decision == RuleDecision::Allow => {
            command_allow = Some(r.clone());
            None
        }
        Some(r) => Some((
            "a rule asks about this command".to_string(),
            Decider::Rule(r.clone()),
        )),
        None if mode == Mode::Readonly => None,
        None => analysis
            .unanalysable
            .first()
            .map(|why| {
                (
                    format!("the command cannot be analysed: {why}"),
                    mode_decider.clone(),
                )
            })
            .or_else(|| {
                analysis
                    .destructive
                    .first()
                    .map(|why| (format!("destructive action: {why}"), mode_decider.clone()))
            }),
    };
    if let Some((why, by)) = command_ask
        && let Some(d) = stage_ask(
            Stage::Command,
            why,
            by,
            rule_offer(want),
            make_plan(want, analysis.git_writable),
            true,
            subject.clone(),
            "run command",
        )
    {
        return d;
    }

    // The sandbox: no looser than what an allow rule (or a network rule) grants.
    let exec_ceiling = command_allow
        .as_ref()
        .and_then(|r| r.sandbox)
        .map_or(Confinement::Confined, kind_of);
    let net_ceiling = match best(&net_found) {
        Some(r) if r.decision == RuleDecision::Allow => Confinement::ConfinedNet,
        _ => Confinement::Confined,
    };
    let ceiling = exec_ceiling.max(net_ceiling);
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
        let by = match (&command_allow, best(&net_found)) {
            (Some(r), _) => Decider::Rule(r.clone()),
            _ => mode_decider.clone(),
        };
        let plan_kind = if unusual { Confinement::Confined } else { want };
        if let Some(d) = stage_ask(
            Stage::Sandbox,
            why,
            by,
            rule_offer(plan_kind),
            make_plan(plan_kind, analysis.git_writable),
            true,
            subject.clone(),
            "run command",
        ) {
            return d;
        }
    }

    // Secrets: ask by default, unless a rule binds the secret to this command.
    for (name, found) in &secret_found {
        let allowed = match best(found) {
            Some(r) if r.decision == RuleDecision::Allow => Some(r.clone()),
            _ => None,
        };
        if allowed.is_some() {
            continue;
        }
        let why = match best(found) {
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
            make_plan(want, analysis.git_writable),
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
        plan: Some(make_plan(want, analysis.git_writable)),
        consume,
    })
}

fn command_specificity_name(pattern: &str, name: &str) -> Option<usize> {
    glob::matches(pattern, name, GlobMode::Command)
        .then(|| glob::specificity(pattern, GlobMode::Command) + 1)
}
