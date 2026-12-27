//! Slash-command registry. One static table drives parsing, `/help`, the input hint line and
//! tab completion. A command whose `requires` capability is missing from the daemon's
//! `Welcome` is hidden and rejected locally. An unknown `/command` is a local error and is
//! never submitted as a prompt (`//text` sends a literal leading slash).

use crate::app::{App, MenuEntry};
use crate::picker::{Choice, RemoteList};
use crate::tui::UserAction;
use agd_proto::{
    AgathoWindow, CAPABILITY_AGATHO_V1, CAPABILITY_CONTEXT, CAPABILITY_MODELS,
    CAPABILITY_PROVIDERS, PROVIDER_IDS,
};

/// Where the valid values of an argument come from. One source drives both the completion
/// after `/<command> ` and the picker that opens when a command that needs the argument is run
/// without it, so a command only declares its source; the picker is generic over it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Choices {
    /// A fixed list of `(value, description)`.
    Static(&'static [(&'static str, &'static str)]),
    /// Every model the daemon can route to (`ListModels`).
    Models,
    /// The providers and the state of their keys (`ProviderList`).
    Providers,
    /// Pending approvals, with operation and target (already held).
    PendingApprovals,
    PendingQuestions,
    ThreadsWithQuestions,
    RunningThreads,
    /// Scheduled intentions (`IntentionList`).
    Intentions,
    /// Things `/inspect` can show: approvals (already held).
    Inspectables,
    /// Recent journalled file changes, for `/undo list` (read from golem's own journal).
    UndoEntries,
    /// The names of the stored secrets (read from golem's own secrets file).
    Secrets,
    /// The opened folders (read from golem's own engine), for `/folder close`.
    Folders,
}

impl Choices {
    /// The daemon list this source needs, `None` when golem already holds the data.
    pub fn remote(self) -> Option<RemoteList> {
        match self {
            Choices::Models => Some(RemoteList::Models),
            Choices::Providers => Some(RemoteList::Providers),
            Choices::Intentions => Some(RemoteList::Intentions),
            Choices::UndoEntries => Some(RemoteList::Undo),
            Choices::Secrets => Some(RemoteList::Secrets),
            Choices::Folders => Some(RemoteList::Folders),
            _ => None,
        }
    }

    /// Whether the daemon can supply this source (`/model` needs the `models` capability).
    pub fn available(self, caps: Option<&[String]>) -> bool {
        match (self, caps) {
            (Choices::Models, caps) => {
                caps.is_some_and(|c| c.iter().any(|c| c == CAPABILITY_MODELS))
            }
            _ => true,
        }
    }

    /// What the message line says when a source held locally has nothing to offer.
    pub fn empty_text(self) -> &'static str {
        match self {
            Choices::PendingQuestions | Choices::ThreadsWithQuestions => "no pending questions",
            Choices::RunningThreads => "no active threads",
            Choices::PendingApprovals => "no pending approvals",
            Choices::Inspectables => "nothing to inspect",
            _ => "nothing to choose from",
        }
    }

    /// The rows of this source: the held data for a local source, the last list fetched (or,
    /// for providers, the bare ids) for a daemon source.
    pub fn items(self, state: &App) -> Vec<Choice> {
        match self {
            Choices::Static(list) => list.iter().map(|(v, d)| Choice::new(*v, *d)).collect(),
            Choices::PendingQuestions => state
                .ambient
                .pending_questions
                .iter()
                .map(|q| Choice::new(q.id.clone(), q.question.clone()))
                .collect(),
            Choices::ThreadsWithQuestions | Choices::RunningThreads => state.threads.iter()
                .filter(|thread| if self == Choices::ThreadsWithQuestions {
                    thread.pending_question_count > 0
                } else {
                    thread.running
                })
                .map(|thread| Choice::new(thread.id.clone(), thread.title.clone()))
                .collect(),
            Choices::PendingApprovals => state
                .approvals
                .iter()
                .map(|a| {
                    let subject: String =
                        a.subject.split_whitespace().collect::<Vec<_>>().join(" ");
                    Choice::new(a.id.clone(), format!("{}: {subject}", a.operation))
                })
                .collect(),
            Choices::Inspectables => {
                let out: Vec<Choice> = state
                    .approvals
                    .iter()
                    .map(|a| Choice::new(a.id.clone(), format!("approval · {}", a.operation)))
                    .collect();
                out
            }
            Choices::Models
            | Choices::Providers
            | Choices::Intentions
            | Choices::UndoEntries
            | Choices::Secrets
            | Choices::Folders => {
                let remote = self.remote();
                if let Some(cached) = remote.and_then(|r| state.choice_cache.get(&r)) {
                    return cached.clone();
                }
                match self {
                    Choices::Providers => {
                        PROVIDER_IDS.iter().map(|id| Choice::new(*id, "")).collect()
                    }
                    _ => Vec::new(),
                }
            }
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct ArgSpec {
    pub name: &'static str,
    pub required: bool,
    pub choices: Option<Choices>,
    /// Choices of the argument that follows a first argument with a given value
    /// (`/provider add <name>`).
    pub then: &'static [(&'static str, Choices)],
}

const PERM_SUBCOMMANDS: &[(&str, &str)] = &[
    ("mode", "change the mode: readonly, auto or dangerzone"),
    ("allow", "add a rule that allows an action"),
    ("ask", "add a rule that always asks"),
    ("deny", "add a rule that refuses an action"),
];

const SECRET_SUBCOMMANDS: &[(&str, &str)] = &[
    (
        "add",
        "store a secret (masked entry; commands can use it, the mind never sees it)",
    ),
    ("list", "list the secrets (names and descriptions only)"),
    ("remove", "remove a secret"),
];

const FOLDER_SUBCOMMANDS: &[(&str, &str)] = &[
    (
        "open",
        "open a folder for the agent (--always keeps it open across restarts)",
    ),
    ("close", "close an opened folder"),
];

const PROVIDER_SUBCOMMANDS: &[(&str, &str)] = &[
    ("add", "enter an API key for a provider (masked)"),
    ("remove", "remove a provider's stored key"),
    ("list", "list the providers"),
];

const TIER_CHOICES: &[(&str, &str)] = &[
    ("auto", "route turns across fast, standard, and deep tiers automatically"),
];

const ROUTE_CHOICES: &[(&str, &str)] = &[
    ("auto", "adaptive fast/standard routing"),
    ("fast", "prefer fast low-cost tier"),
    ("deep", "pin deeper high-reasoning tier"),
];

/// Purely local effect of a command, applied to the [`App`] after `run` returns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UiEffect {
    Nothing,
    /// Commit these lines to the stream.
    Lines(Vec<String>),
    ToggleInspector,
    CloseInspector,
    ComposeAnswer(String),
    FilterInspector(String),
    /// Switch the input line to masked secret entry for this provider's API key.
    BeginSecretEntry(String),
    /// Masked entry of the value of a named secret (`/secret add NAME`).
    BeginNamedSecret(String),
    /// Open the dangerzone confirmation prompt (`system`: the whole machine, typed twice).
    BeginDangerzone {
        system: bool,
    },
}

/// A picker to open: the command the chosen value is appended to, and where the values come
/// from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PickerSpec {
    pub command: String,
    pub choices: Choices,
}

/// What running a command produced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// Handled entirely inside the UI.
    Local(UiEffect),
    /// An action for the session loop, which turns it into daemon requests (or quits).
    Request(UserAction),
    /// Open a picker (the command needs an argument and was run without one).
    Picker(PickerSpec),
    /// Rejected locally; the message is shown to the user and nothing is sent.
    Error(String),
}

/// Mutable context handed to a command: the view state and the table it was found in.
pub struct Ctx<'a> {
    pub state: &'a mut App,
    pub table: &'a [CommandSpec],
}

/// Everything after the command name, trimmed.
#[derive(Debug, Clone, Copy)]
pub struct ParsedArgs<'a> {
    pub rest: &'a str,
}

pub struct CommandSpec {
    pub name: &'static str,
    pub aliases: &'static [&'static str],
    /// Names that work but are not listed in help, the menu or completion.
    pub hidden_aliases: &'static [&'static str],
    pub summary: &'static str,
    pub usage: &'static str,
    pub args: &'static [ArgSpec],
    /// Capability string from `Welcome` this command needs.
    pub requires: Option<&'static str>,
    pub run: fn(&mut Ctx<'_>, ParsedArgs<'_>) -> Outcome,
}

impl CommandSpec {
    pub fn matches(&self, name: &str) -> bool {
        self.name == name || self.aliases.contains(&name) || self.hidden_aliases.contains(&name)
    }

    /// Visible unless it needs a capability the daemon did not announce. Capabilities are
    /// unknown (`None`) before the handshake result is applied; then everything is visible.
    pub fn is_visible(&self, caps: Option<&[String]>) -> bool {
        match (self.requires, caps) {
            (Some(need), Some(have)) => have.iter().any(|c| c == need),
            _ => true,
        }
    }
}

const fn arg(name: &'static str, required: bool, choices: Option<Choices>) -> ArgSpec {
    ArgSpec {
        name,
        required,
        choices,
        then: &[],
    }
}

pub static COMMANDS: &[CommandSpec] = &[
    CommandSpec {
        name: "/approve",
        aliases: &[],
        hidden_aliases: &[],
        summary: "Approve a pending approval (auto-picks a sole one)",
        usage: "/approve [id]",
        args: &[arg("id", false, Some(Choices::PendingApprovals))],
        requires: Some("approvals"),
        run: run_approve,
    },
    CommandSpec {
        name: "/deny",
        aliases: &[],
        hidden_aliases: &[],
        summary: "Deny a pending approval, with a reason",
        usage: "/deny <id> [reason]",
        args: &[
            arg("id", true, Some(Choices::PendingApprovals)),
            arg("reason", false, None),
        ],
        requires: Some("approvals"),
        run: run_deny,
    },
    CommandSpec {
        name: "/model",
        aliases: &[],
        hidden_aliases: &[],
        summary: "Set active model for turns",
        usage: "/model <name>",
        args: &[arg("model", true, Some(Choices::Models))],
        requires: None,
        run: run_model,
    },
    CommandSpec {
        name: "/tier",
        aliases: &[],
        hidden_aliases: &[],
        summary: "Show active model/tiering or enable auto-tiering",
        usage: "/tier [auto]",
        args: &[arg("mode", false, Some(Choices::Static(TIER_CHOICES)))],
        requires: None,
        run: run_tier,
    },
    CommandSpec {
        name: "/route",
        aliases: &[],
        hidden_aliases: &[],
        summary: "Select routing tier (auto, fast, deep)",
        usage: "/route [auto|fast|deep]",
        args: &[arg("mode", false, Some(Choices::Static(ROUTE_CHOICES)))],
        requires: None,
        run: run_route,
    },
    CommandSpec {
        name: "/zdr",
        aliases: &[],
        hidden_aliases: &[],
        summary: "Show privacy, telemetry, cache, and sandbox status",
        usage: "/zdr",
        args: &[],
        requires: None,
        run: run_zdr,
    },
    CommandSpec {
        name: "/forget-untrusted",
        aliases: &[],
        hidden_aliases: &["/clean"],
        summary: "drop untrusted outside content from the mind's context",
        usage: "/forget-untrusted",
        args: &[],
        requires: None,
        run: run_forget_untrusted,
    },
    CommandSpec {
        name: "/status",
        aliases: &[],
        hidden_aliases: &[],
        summary: "Show daemon status summary",
        usage: "/status",
        args: &[],
        requires: None,
        run: run_status,
    },
    CommandSpec {
        name: "/context",
        aliases: &[],
        hidden_aliases: &[],
        summary: "Show what the mind is holding and how full it is",
        usage: "/context",
        args: &[],
        requires: Some(CAPABILITY_CONTEXT),
        run: run_context,
    },
    CommandSpec {
        name: "/agatho",
        aliases: &[],
        hidden_aliases: &[],
        summary: "Cost, cache, savings and quality figures (window: turn, hour, day, week, all)",
        usage: "/agatho [window]",
        args: &[arg(
            "window",
            false,
            Some(Choices::Static(crate::agatho::WINDOW_CHOICES)),
        )],
        requires: Some(CAPABILITY_AGATHO_V1),
        run: run_agatho,
    },
    CommandSpec {
        name: "/permissions",
        aliases: &[],
        hidden_aliases: &[],
        summary: "What the agent may do here: mode, rules, last decisions",
        usage: "/permissions [mode <m> [--system] | allow|ask|deny <action> <match> [--system]]",
        args: &[ArgSpec {
            name: "subcommand",
            required: false,
            choices: Some(Choices::Static(PERM_SUBCOMMANDS)),
            then: &[
                ("mode", Choices::Static(crate::permissions::MODE_CHOICES)),
                ("allow", Choices::Static(crate::permissions::ACTION_CHOICES)),
                ("ask", Choices::Static(crate::permissions::ACTION_CHOICES)),
                ("deny", Choices::Static(crate::permissions::ACTION_CHOICES)),
            ],
        }],
        requires: None,
        run: run_permissions,
    },
    CommandSpec {
        name: "/undo",
        aliases: &[],
        hidden_aliases: &[],
        summary: "Restore the last file change the agent made (or the n-th; list to choose)",
        usage: "/undo [n | list]",
        args: &[ArgSpec {
            name: "n|list",
            required: false,
            choices: Some(Choices::UndoEntries),
            then: &[("list", Choices::UndoEntries)],
        }],
        requires: None,
        run: run_undo,
    },
    CommandSpec {
        name: "/secret",
        aliases: &[],
        hidden_aliases: &[],
        summary: "Secrets the agent's commands can use but never see",
        usage: "/secret [add <NAME> | list | remove <NAME>]",
        args: &[ArgSpec {
            name: "subcommand",
            required: false,
            choices: Some(Choices::Static(SECRET_SUBCOMMANDS)),
            then: &[("remove", Choices::Secrets)],
        }],
        requires: None,
        run: run_secret,
    },
    CommandSpec {
        name: "/folder",
        aliases: &[],
        hidden_aliases: &[],
        summary: "Open or close another folder for the agent to work in",
        usage: "/folder [open [--always] <path> | close <path>]",
        args: &[ArgSpec {
            name: "subcommand",
            required: false,
            choices: Some(Choices::Static(FOLDER_SUBCOMMANDS)),
            then: &[("close", Choices::Folders)],
        }],
        requires: None,
        run: run_folder,
    },
    CommandSpec {
        name: "/intentions",
        aliases: &[],
        hidden_aliases: &[],
        summary: "List scheduled intentions",
        usage: "/intentions",
        args: &[],
        requires: Some("intentions"),
        run: run_intentions,
    },
    CommandSpec {
        name: "/intention-cancel",
        aliases: &[],
        hidden_aliases: &[],
        summary: "Cancel a scheduled intention",
        usage: "/intention-cancel <id>",
        args: &[arg("id", true, Some(Choices::Intentions))],
        requires: Some("intentions"),
        run: run_intention_cancel,
    },
    CommandSpec {
        name: "/inspect",
        aliases: &[],
        hidden_aliases: &[],
        summary: "Toggle or filter the inspector overlay",
        usage: "/inspect [id|off]",
        args: &[arg("id|off", false, Some(Choices::Inspectables))],
        requires: None,
        run: run_inspect,
    },
    CommandSpec {
        name: "/provider",
        aliases: &[],
        hidden_aliases: &[],
        summary: "List model providers; add or remove a key",
        usage: "/provider [add <name> | remove <name>]",
        args: &[ArgSpec {
            name: "subcommand",
            required: false,
            choices: Some(Choices::Static(PROVIDER_SUBCOMMANDS)),
            then: &[("add", Choices::Providers), ("remove", Choices::Providers)],
        }],
        requires: Some(CAPABILITY_PROVIDERS),
        run: run_provider,
    },
    CommandSpec {
        name: "/login",
        aliases: &[],
        hidden_aliases: &[],
        summary: "Enter an API key for a provider (masked)",
        usage: "/login <name>",
        args: &[arg("name", true, Some(Choices::Providers))],
        requires: Some(CAPABILITY_PROVIDERS),
        run: run_login,
    },
    CommandSpec {
        name: "/logout",
        aliases: &[],
        hidden_aliases: &[],
        summary: "Remove a provider's stored key",
        usage: "/logout <name>",
        args: &[arg("name", true, Some(Choices::Providers))],
        requires: Some(CAPABILITY_PROVIDERS),
        run: run_logout,
    },
    CommandSpec {
        name: "/help",
        aliases: &["/?", "/h"],
        hidden_aliases: &[],
        summary: "Show this help",
        usage: "/help",
        args: &[],
        requires: None,
        run: run_help,
    },
    CommandSpec {
        name: "/answer",
        aliases: &[],
        hidden_aliases: &[],
        summary: "Answer a pending task question",
        usage: "/answer [question-id] [reply]",
        args: &[
            arg("question-id", true, Some(Choices::PendingQuestions)),
            arg("reply", false, None),
        ],
        requires: Some(agd_proto::CAPABILITY_QUESTIONS),
        run: run_answer,
    },
    CommandSpec {
        name: "/refresh",
        aliases: &[],
        hidden_aliases: &[],
        summary: "Reload the Golem frontend and reconnect",
        usage: "/refresh",
        args: &[],
        requires: None,
        run: |_, _| Outcome::Request(UserAction::Refresh),
    },
    CommandSpec {
        name: "/quit",
        aliases: &["/q", "/wq"],
        hidden_aliases: &[],
        summary: "Exit golem",
        usage: "/quit",
        args: &[],
        requires: None,
        run: run_quit,
    },
];

fn run_approve(ctx: &mut Ctx<'_>, args: ParsedArgs<'_>) -> Outcome {
    use crate::app::GuardAnswer;
    let state = &mut *ctx.state;
    // `/approve [id] [once|here|everywhere]`: "here" and "everywhere" create a rule and are only
    // offered for this machine's own questions ("always" is the old word for "here").
    let mut rest = args.rest;
    let mut answer = GuardAnswer::Once;
    let mut worded = false;
    for (word, a) in [
        ("everywhere", GuardAnswer::Everywhere),
        ("here", GuardAnswer::Here),
        ("always", GuardAnswer::Here),
        ("once", GuardAnswer::Once),
    ] {
        if let Some(head) = rest.strip_suffix(word)
            && (head.is_empty() || head.ends_with(char::is_whitespace))
        {
            answer = a;
            worded = true;
            rest = head.trim();
            break;
        }
    }
    let id = if rest.is_empty() {
        if state.approvals.len() > 1 && !worded {
            // Several are waiting: list them. Choosing a row is the same as typing its id.
            return Outcome::Picker(PickerSpec {
                command: "/approve".into(),
                choices: Choices::PendingApprovals,
            });
        }
        if state.approvals.len() != 1 {
            return Outcome::Error(format!(
                "[approve] specify an id ({} pending)",
                state.approvals.len()
            ));
        }
        state.approvals[0].id.clone()
    } else {
        rest.to_string()
    };
    if !state.approvals.iter().any(|a| a.id == id) {
        return Outcome::Error(format!("[approve] no pending approval with id '{id}'"));
    }
    match state.answer_approval(&id, answer) {
        Some(action) => Outcome::Request(action),
        None => Outcome::Error(format!(
            "[approve] '{}' is not offered for this approval",
            answer.label()
        )),
    }
}

fn run_answer(ctx: &mut Ctx<'_>, args: ParsedArgs<'_>) -> Outcome {
    let (id, answer) = args
        .rest
        .split_once(char::is_whitespace)
        .unwrap_or((args.rest, ""));
    if id.is_empty() {
        return Outcome::Picker(PickerSpec {
            command: "/answer".into(),
            choices: Choices::PendingQuestions,
        });
    }
    if !ctx
        .state
        .ambient
        .pending_questions
        .iter()
        .any(|q| q.id == id)
    {
        return Outcome::Error(format!("Question {id} is no longer pending"));
    }
    if answer.trim().is_empty() {
        return Outcome::Local(UiEffect::ComposeAnswer(id.to_string()));
    }
    Outcome::Request(UserAction::AnswerQuestion {
        id: id.into(),
        answer: answer.trim().into(),
    })
}

fn run_deny(ctx: &mut Ctx<'_>, args: ParsedArgs<'_>) -> Outcome {
    use crate::app::GuardAnswer;
    let mut parts = args.rest.splitn(2, char::is_whitespace);
    let Some(id) = parts.next().filter(|s| !s.is_empty()) else {
        return Outcome::Error("[deny] usage: /deny <id> [never | reason]".into());
    };
    let note = parts.next().unwrap_or("denied by user").trim();
    // `/deny <id> never` on a question that offers it (this machine's own, or a local daemon's
    // engine question) refuses and remembers a deny rule.
    if note == "never"
        && ctx
            .state
            .approvals
            .iter()
            .any(|a| a.id == id && a.has_offered_answers())
    {
        return match ctx.state.answer_approval(id, GuardAnswer::Never) {
            Some(action) => Outcome::Request(action),
            None => Outcome::Error("[deny] 'never' is not offered for this approval".into()),
        };
    }
    match ctx.state.deny_now_with_note(id, note) {
        Some(action) => Outcome::Request(action),
        None => Outcome::Error(format!("[deny] no pending approval with id '{id}'")),
    }
}

const PERM_USAGE: &str = "[permissions] usage: /permissions [mode <readonly|auto|dangerzone> [--system] | allow|ask|deny <action> <match> [--system]]";

/// Splits a trailing `--system` off `rest`.
fn system_flag(rest: &str) -> (&str, bool) {
    match rest.strip_suffix("--system") {
        Some(head) if head.is_empty() || head.ends_with(char::is_whitespace) => (head.trim(), true),
        _ => (rest, false),
    }
}

fn run_permissions(ctx: &mut Ctx<'_>, args: ParsedArgs<'_>) -> Outcome {
    use crate::permissions as p;
    use crate::permissions::{parse_action, parse_decision, parse_mode};
    let (sub, rest) = split_command(args.rest);
    match sub {
        "" => Outcome::Request(UserAction::PermOpen),
        "mode" => {
            let (rest, system) = system_flag(rest);
            let mut words = rest.split_whitespace();
            let Some(mode) = words.next().and_then(parse_mode) else {
                return Outcome::Error(
                    "[permissions] usage: /permissions mode <readonly|auto|dangerzone> [--system]"
                        .into(),
                );
            };
            if words.next().is_some() {
                return Outcome::Error(if mode == agd_permissions::Mode::Dangerzone {
                    "[permissions] dangerzone cannot be confirmed by an argument: it asks you to type the word at its own prompt".into()
                } else {
                    PERM_USAGE.into()
                });
            }
            if mode == agd_permissions::Mode::Dangerzone {
                return Outcome::Local(UiEffect::BeginDangerzone { system });
            }
            Outcome::Request(UserAction::PermSetMode {
                mode,
                system,
                typed: Vec::new(),
            })
        }
        verb @ ("allow" | "ask" | "deny") => {
            let (rest, system) = system_flag(rest);
            let (action_word, pattern) = split_command(rest);
            let (Some(action), Some(decision)) = (parse_action(action_word), parse_decision(verb))
            else {
                return Outcome::Error(format!(
                    "[permissions] usage: /permissions {verb} <read|write|delete|exec|network|secret> <match> [--system]"
                ));
            };
            if pattern.is_empty() && action != agd_permissions::Action::Network {
                return Outcome::Error(format!(
                    "[permissions] usage: /permissions {verb} {action_word} <match> [--system]"
                ));
            }
            let mut rule = agd_permissions::Rule {
                action,
                pattern: (!pattern.is_empty()).then(|| pattern.to_string()),
                decision,
                folder: None,
                sandbox: None,
                command: None,
            };
            rule.folder = None;
            Outcome::Request(UserAction::PermAddRule { rule, system })
        }
        // `m` on an opened folder: the mode picker, then the change for that folder.
        "pick-folder-mode" => {
            let Some(mode) = parse_mode(rest.trim()) else {
                return Outcome::Error(PERM_USAGE.into());
            };
            let Some(folder) = ctx.state.perm.as_ref().and_then(|v| v.selected_folder()) else {
                return Outcome::Error("[permissions] select an opened folder first".into());
            };
            if mode == agd_permissions::Mode::Dangerzone {
                return Outcome::Error(
                    "[permissions] dangerzone for a folder is turned on with /permissions mode dangerzone while golem runs in it".into(),
                );
            }
            Outcome::Request(UserAction::PermFolderMode {
                path: folder.path.clone(),
                mode,
            })
        }
        // The steps of the guided flow in the overlay; typed by hand they work too.
        "pick-mode" => {
            let Some(mode) = parse_mode(rest.trim()) else {
                return Outcome::Error(PERM_USAGE.into());
            };
            Outcome::Picker(PickerSpec {
                command: format!("/permissions pick-scope {mode}"),
                choices: Choices::Static(p::SCOPE_CHOICES),
            })
        }
        "pick-scope" => {
            let mut w = rest.split_whitespace();
            let (Some(mode), Some(scope)) = (w.next().and_then(parse_mode), w.next()) else {
                return Outcome::Error(PERM_USAGE.into());
            };
            let system = scope == "system";
            if mode == agd_permissions::Mode::Dangerzone {
                return Outcome::Local(UiEffect::BeginDangerzone { system });
            }
            Outcome::Request(UserAction::PermSetMode {
                mode,
                system,
                typed: Vec::new(),
            })
        }
        "pick-action" => match parse_action(rest.trim()) {
            Some(action) if ctx.state.perm_open_field(action) => Outcome::Local(UiEffect::Nothing),
            _ => Outcome::Error("[permissions] open /permissions and press a to add a rule".into()),
        },
        "pick-decision" => {
            let Some(decision) = parse_decision(rest.trim()) else {
                return Outcome::Error(PERM_USAGE.into());
            };
            let Some(view) = ctx.state.perm.as_mut() else {
                return Outcome::Error("[permissions] no rule is being added".into());
            };
            view.draft.decision = Some(decision);
            if let (Some(index), Some(base)) = (view.draft.edit, view.draft.base.clone()) {
                let mut rule = base;
                rule.pattern = view.draft.pattern.clone();
                rule.decision = decision;
                view.draft = p::RuleDraft::default();
                return Outcome::Request(UserAction::PermEditRule { index, rule });
            }
            Outcome::Picker(PickerSpec {
                command: "/permissions pick-rulescope".into(),
                choices: Choices::Static(p::SCOPE_CHOICES),
            })
        }
        "pick-rulescope" => {
            let Some(view) = ctx.state.perm.as_mut() else {
                return Outcome::Error("[permissions] no rule is being added".into());
            };
            let d = std::mem::take(&mut view.draft);
            let (Some(action), Some(decision)) = (d.action, d.decision) else {
                return Outcome::Error("[permissions] the rule is not complete".into());
            };
            let rule = agd_permissions::Rule {
                action,
                pattern: d.pattern,
                decision,
                folder: None,
                sandbox: None,
                command: None,
            };
            Outcome::Request(UserAction::PermAddRule {
                rule,
                system: rest.trim() == "system",
            })
        }
        _ => Outcome::Error(PERM_USAGE.into()),
    }
}

fn run_undo(_ctx: &mut Ctx<'_>, args: ParsedArgs<'_>) -> Outcome {
    use crate::perms::UndoTarget;
    let rest = args.rest.strip_prefix("list").map_or(args.rest, str::trim);
    let target = if rest.is_empty() {
        UndoTarget::Last
    } else if let Some(id) = rest.strip_prefix('#') {
        match id.parse() {
            Ok(id) => UndoTarget::Id(id),
            Err(_) => return Outcome::Error("[undo] usage: /undo [n | list]".into()),
        }
    } else {
        match rest.parse::<usize>() {
            Ok(n) if n >= 1 => UndoTarget::Nth(n),
            _ => {
                return Outcome::Error(
                    "[undo] usage: /undo [n | list] (1 is the last change)".into(),
                );
            }
        }
    };
    Outcome::Request(UserAction::Undo {
        target,
        force: false,
    })
}

// The secret commands never echo what follows the name: a value typed there by mistake must not
// come back on screen, in the transcript or in an error.

const SECRET_USAGE: &str = "[secret] usage: /secret [add <NAME> | list | remove <NAME>]";

fn secret_name_arg(command: &str, rest: &str) -> Result<String, Outcome> {
    let mut words = rest.split_whitespace();
    let Some(name) = words.next() else {
        return Err(Outcome::Error(format!("[secret] usage: {command} <NAME>")));
    };
    if words.next().is_some() {
        return Err(Outcome::Error(format!(
            "[secret] refused: a secret's value cannot be given as a command argument (it would be shown on screen). Run `{command} <NAME>` and type the value at the masked prompt."
        )));
    }
    if !agd_permissions::secrets::valid_name(name) {
        return Err(Outcome::Error(
            "[secret] a name is letters, digits and _ (not starting with a digit), like an environment variable"
                .into(),
        ));
    }
    Ok(name.to_string())
}

fn run_secret(_ctx: &mut Ctx<'_>, args: ParsedArgs<'_>) -> Outcome {
    let (sub, rest) = split_command(args.rest);
    match sub {
        "" | "list" if rest.is_empty() => Outcome::Request(UserAction::SecretList),
        "add" => match secret_name_arg("/secret add", rest) {
            Ok(name) => Outcome::Local(UiEffect::BeginNamedSecret(name)),
            Err(refusal) => refusal,
        },
        "remove" => match secret_name_arg("/secret remove", rest) {
            Ok(name) => Outcome::Request(UserAction::SecretRemove { name }),
            Err(refusal) => refusal,
        },
        _ => Outcome::Error(SECRET_USAGE.into()),
    }
}

const FOLDER_USAGE: &str = "[folder] usage: /folder [open [--always] <path> | close <path>]";

fn run_folder(_ctx: &mut Ctx<'_>, args: ParsedArgs<'_>) -> Outcome {
    let (sub, rest) = split_command(args.rest);
    match sub {
        "" | "list" if rest.is_empty() => Outcome::Request(UserAction::PermOpen),
        "open" => {
            let (always, path) = match rest.strip_prefix("--always") {
                Some(p) if p.is_empty() || p.starts_with(char::is_whitespace) => (true, p.trim()),
                _ => (false, rest.trim()),
            };
            if path.is_empty() {
                return Outcome::Error(FOLDER_USAGE.into());
            }
            Outcome::Request(UserAction::FolderOpen {
                path: path.to_string(),
                always,
            })
        }
        "close" if !rest.trim().is_empty() => Outcome::Request(UserAction::FolderClose {
            path: rest.trim().to_string(),
        }),
        _ => Outcome::Error(FOLDER_USAGE.into()),
    }
}

fn run_model(ctx: &mut Ctx<'_>, args: ParsedArgs<'_>) -> Outcome {
    if args.rest.is_empty() {
        return Outcome::Error("[model] usage: /model <name>".into());
    }
    let model = args.rest.to_string();
    if ctx.state.has_capability(CAPABILITY_MODELS) {
        // The daemon owns the model: the status line follows its StatusChanged / ModelChanged.
        return Outcome::Request(UserAction::SetModel { model });
    }
    // An older daemon: golem keeps the name and sends it with each prompt.
    ctx.state.ambient.model = Some(model.clone());
    Outcome::Request(UserAction::SwitchModel { model })
}

fn run_tier(ctx: &mut Ctx<'_>, args: ParsedArgs<'_>) -> Outcome {
    if args.rest.is_empty() {
        let line = match ctx.state.ambient.model.as_deref() {
            Some(m) if m.eq_ignore_ascii_case("auto") => {
                "[tier] auto-tiering active (model: auto)".to_string()
            }
            Some(m) => format!(
                "[tier] auto-tiering inactive (active model: {m}; run /tier auto to enable)"
            ),
            None => "[tier] active model unknown (run /tier auto to enable auto-tiering)"
                .to_string(),
        };
        return Outcome::Local(UiEffect::Lines(vec![line]));
    }
    if args.rest.eq_ignore_ascii_case("auto") {
        if ctx
            .state
            .capabilities
            .as_ref()
            .is_some_and(|c| !c.iter().any(|x| x == CAPABILITY_MODELS))
        {
            ctx.state.ambient.model = Some("auto".into());
            return Outcome::Request(UserAction::SwitchModel {
                model: "auto".into(),
            });
        }
        return Outcome::Request(UserAction::SetModel {
            model: "auto".into(),
        });
    }
    Outcome::Error("[tier] usage: /tier [auto]".into())
}

fn run_route(ctx: &mut Ctx<'_>, args: ParsedArgs<'_>) -> Outcome {
    let target = args.rest.trim();
    if target.is_empty() {
        let model = ctx.state.ambient.model.as_deref().unwrap_or("default");
        return Outcome::Local(UiEffect::Lines(vec![format!(
            "[route] active: {model} · usage: /route [auto|fast|deep]"
        )]));
    }
    let lowered = target.to_ascii_lowercase();
    if !matches!(lowered.as_str(), "auto" | "fast" | "deep") {
        return Outcome::Error("[route] usage: /route [auto|fast|deep]".into());
    }
    if ctx.state.has_capability(CAPABILITY_MODELS) {
        return Outcome::Request(UserAction::SetModel { model: lowered });
    }
    ctx.state.ambient.model = Some(lowered.clone());
    Outcome::Request(UserAction::SwitchModel { model: lowered })
}

fn run_zdr(ctx: &mut Ctx<'_>, _args: ParsedArgs<'_>) -> Outcome {
    let model = ctx.state.ambient.model.as_deref().unwrap_or("default");
    let cache = ctx.state.ambient.kv_pct;
    let saved = ctx
        .state
        .ambient
        .savings_pct
        .filter(|p| *p > 0.5)
        .map(|p| format!(" · -{p:.0}% saved"))
        .unwrap_or_default();
    let mode = ctx
        .state
        .perms_status
        .map(|ps| format!("{:?}", ps.mode).to_ascii_lowercase())
        .unwrap_or_else(|| "unknown".to_string());
    Outcome::Local(UiEffect::Lines(vec![format!(
        "[zdr] telemetry: numbers only (no prompts/code) · model: {model} · cache: {cache:.0}%{saved} · perms: {mode}"
    )]))
}

fn run_forget_untrusted(_ctx: &mut Ctx<'_>, _args: ParsedArgs<'_>) -> Outcome {
    Outcome::Request(UserAction::Clean)
}

fn run_context(_ctx: &mut Ctx<'_>, _args: ParsedArgs<'_>) -> Outcome {
    Outcome::Request(UserAction::ContextReport)
}

fn run_agatho(ctx: &mut Ctx<'_>, args: ParsedArgs<'_>) -> Outcome {
    let window = if args.rest.is_empty() {
        AgathoWindow::Day
    } else if args.rest.contains(char::is_whitespace) {
        return Outcome::Error("[agatho] usage: /agatho [turn|hour|day|week|all]".into());
    } else {
        match AgathoWindow::parse(args.rest) {
            Some(w) => w,
            None => {
                return Outcome::Error(format!(
                    "[agatho] unknown window '{}' (turn, hour, day, week, all)",
                    crate::items::scrub(args.rest)
                ));
            }
        }
    };
    ctx.state.open_agatho(window);
    Outcome::Request(UserAction::AgathoReport { window })
}

fn run_status(_ctx: &mut Ctx<'_>, _args: ParsedArgs<'_>) -> Outcome {
    Outcome::Request(UserAction::Status)
}

fn run_intentions(_ctx: &mut Ctx<'_>, _args: ParsedArgs<'_>) -> Outcome {
    Outcome::Request(UserAction::ListIntentions)
}

fn run_intention_cancel(_ctx: &mut Ctx<'_>, args: ParsedArgs<'_>) -> Outcome {
    if args.rest.is_empty() || args.rest.contains(char::is_whitespace) {
        Outcome::Error("[intention-cancel] usage: /intention-cancel <id>".into())
    } else {
        Outcome::Request(UserAction::CancelIntention {
            id: args.rest.to_string(),
        })
    }
}

fn run_inspect(_ctx: &mut Ctx<'_>, args: ParsedArgs<'_>) -> Outcome {
    Outcome::Local(if args.rest.is_empty() {
        UiEffect::ToggleInspector
    } else if args.rest.eq_ignore_ascii_case("off") {
        UiEffect::CloseInspector
    } else {
        UiEffect::FilterInspector(args.rest.to_string())
    })
}

// The provider commands never echo what follows the command name: a key typed there by mistake
// must not come back on screen, in the transcript or in an error.

const PROVIDER_USAGE: &str = "[provider] usage: /provider [add <name> | remove <name>]";

fn key_as_argument_refused(command: &str) -> Outcome {
    Outcome::Error(format!(
        "[provider] refused: an API key cannot be given as a command argument (it would be shown \
         on screen). Run `{command} <name>` and type the key at the masked prompt."
    ))
}

/// The one-argument form shared by `/provider add|remove`, `/login` and `/logout`.
/// `Ok(name)` for a known provider id; otherwise the refusal, which never repeats the argument.
fn provider_name_arg(command: &str, rest: &str) -> Result<&'static str, Outcome> {
    let mut words = rest.split_whitespace();
    let Some(name) = words.next() else {
        return Err(Outcome::Error(format!(
            "[provider] usage: {command} <name>"
        )));
    };
    if words.next().is_some() {
        return Err(key_as_argument_refused(command));
    }
    PROVIDER_IDS
        .iter()
        .copied()
        .find(|id| *id == name)
        .ok_or_else(|| {
            Outcome::Error(format!(
                "[provider] unknown provider (known: {})",
                PROVIDER_IDS.join(", ")
            ))
        })
}

fn begin_secret_entry(command: &str, rest: &str) -> Outcome {
    match provider_name_arg(command, rest) {
        Ok(name) => Outcome::Local(UiEffect::BeginSecretEntry(name.to_string())),
        Err(refusal) => refusal,
    }
}

fn remove_provider(command: &str, rest: &str) -> Outcome {
    match provider_name_arg(command, rest) {
        Ok(name) => Outcome::Request(UserAction::ProviderRemove {
            name: name.to_string(),
        }),
        Err(refusal) => refusal,
    }
}

fn run_provider(_ctx: &mut Ctx<'_>, args: ParsedArgs<'_>) -> Outcome {
    let (sub, rest) = split_command(args.rest);
    match sub {
        "" | "list" if rest.is_empty() => Outcome::Request(UserAction::ProviderList),
        "add" => begin_secret_entry("/provider add", rest),
        "remove" => remove_provider("/provider remove", rest),
        _ => Outcome::Error(PROVIDER_USAGE.into()),
    }
}

fn run_login(_ctx: &mut Ctx<'_>, args: ParsedArgs<'_>) -> Outcome {
    begin_secret_entry("/login", args.rest)
}

fn run_logout(_ctx: &mut Ctx<'_>, args: ParsedArgs<'_>) -> Outcome {
    remove_provider("/logout", args.rest)
}

fn run_help(ctx: &mut Ctx<'_>, _args: ParsedArgs<'_>) -> Outcome {
    Outcome::Local(UiEffect::Lines(help_lines(
        ctx.table,
        ctx.state.capabilities.as_deref(),
    )))
}

fn run_quit(_ctx: &mut Ctx<'_>, _args: ParsedArgs<'_>) -> Outcome {
    Outcome::Request(UserAction::Quit)
}

/// `/help` output, generated from the table (hidden commands omitted).
pub fn help_lines(table: &[CommandSpec], caps: Option<&[String]>) -> Vec<String> {
    let mut lines = vec!["[help] Slash commands (also as :command in NORMAL mode):".to_string()];
    for spec in table.iter().filter(|s| s.is_visible(caps)) {
        let mut left = spec.usage.to_string();
        if !spec.aliases.is_empty() {
            left = format!("{left} (aka {})", spec.aliases.join(", "));
        }
        lines.push(format!("  {left:<34}{}", spec.summary));
    }
    lines.push(
        "  //text                            Send a literal leading slash as a prompt".into(),
    );
    lines.push(
        "  Keys: ? lists them. Esc for NORMAL mode, : for the command line (:model, :help, :q)"
            .into(),
    );
    lines
}

/// Visible primary command names starting with `prefix`, sorted (the input hint line).
pub fn hint_names(
    table: &[CommandSpec],
    caps: Option<&[String]>,
    prefix: &str,
) -> Vec<&'static str> {
    let mut v: Vec<&'static str> = table
        .iter()
        .filter(|s| s.is_visible(caps) && s.name.starts_with(prefix))
        .map(|s| s.name)
        .collect();
    v.sort_unstable();
    v
}

fn split_command(text: &str) -> (&str, &str) {
    let mut parts = text.splitn(2, char::is_whitespace);
    let name = parts.next().unwrap_or("");
    (name, parts.next().unwrap_or("").trim())
}

/// Parse and run one slash-command line against `table`, without applying the outcome.
pub fn run_in(table: &[CommandSpec], state: &mut App, text: &str) -> Outcome {
    let (name, rest) = split_command(text.trim());
    let Some(spec) = table.iter().find(|s| s.matches(name)) else {
        return Outcome::Error(format!("[error] unknown command: {name} (try /help)"));
    };
    if !spec.is_visible(state.capabilities.as_deref()) {
        return Outcome::Error(format!(
            "[error] {} is not supported by this daemon (missing capability '{}')",
            spec.name,
            spec.requires.unwrap_or("")
        ));
    }
    if spec.args.is_empty() && !rest.is_empty() {
        return Outcome::Error(format!(
            "[{}] usage: {}",
            spec.name.trim_start_matches('/'),
            spec.usage
        ));
    }
    if let Some(picker) = picker_for(spec, rest, state) {
        if picker.choices.remote().is_none() && picker.choices.items(state).is_empty() {
            return Outcome::Error(format!(
                "[{}] {}",
                spec.name.trim_start_matches('/'),
                picker.choices.empty_text()
            ));
        }
        return Outcome::Picker(picker);
    }
    (spec.run)(&mut Ctx { state, table }, ParsedArgs { rest })
}

/// The picker a command opens when it is run without its argument: its first argument is
/// required and has a choices source, or `rest` is a lone subcommand whose argument has one
/// (`/provider add`). Free-text arguments without a source get their usage message instead.
fn picker_for(spec: &CommandSpec, rest: &str, state: &App) -> Option<PickerSpec> {
    let first = spec.args.first()?;
    let caps = state.capabilities.as_deref();
    let (command, choices) = if rest.is_empty() {
        if !first.required {
            return None;
        }
        (spec.name.to_string(), first.choices?)
    } else if !rest.contains(char::is_whitespace) {
        let (word, choices) = first.then.iter().find(|(w, _)| *w == rest)?;
        (format!("{} {word}", spec.name), *choices)
    } else {
        return None;
    };
    choices
        .available(caps)
        .then_some(PickerSpec { command, choices })
}

/// Run a slash-command line and apply local effects and errors to `state`. Returns the
/// action for the session loop, if any (opening a picker may ask for a daemon list). Never
/// returns an action for an unknown command.
pub fn dispatch_in(table: &[CommandSpec], state: &mut App, text: &str) -> Option<UserAction> {
    match run_in(table, state, text) {
        Outcome::Request(action) => Some(action),
        Outcome::Picker(spec) => state.open_picker(spec),
        Outcome::Error(msg) => {
            state.flash_error(msg);
            None
        }
        Outcome::Local(effect) => {
            state.apply_effect(effect);
            None
        }
    }
}

pub fn dispatch(state: &mut App, text: &str) -> Option<UserAction> {
    dispatch_in(COMMANDS, state, text)
}

/// Where the argument being typed after `cmd ` is completed from: the choices source, the
/// text typed so far, and what the line is before the value.
fn arg_context<'a>(
    spec: &CommandSpec,
    cmd: &str,
    tail: &'a str,
) -> Option<(Choices, &'a str, String)> {
    let first = spec.args.first()?;
    let tail = tail.trim_start();
    match tail.split_once(char::is_whitespace) {
        None => Some((first.choices?, tail, cmd.to_string())),
        Some((word, rest)) => {
            let (_, choices) = first.then.iter().find(|(w, _)| *w == word)?;
            let partial = rest.trim_start();
            (!partial.contains(char::is_whitespace))
                .then(|| (*choices, partial, format!("{cmd} {word}")))
        }
    }
}

/// The entries of the command menu for `line` (which starts with `/`): matching commands with
/// their summaries, exact matches first, or the completions of the first argument.
pub fn menu(table: &[CommandSpec], state: &App, line: &str) -> Vec<MenuEntry> {
    if !line.starts_with('/') {
        return Vec::new();
    }
    let caps = state.capabilities.as_deref();
    match line.split_once(char::is_whitespace) {
        None => {
            let mut out: Vec<(bool, MenuEntry)> = table
                .iter()
                .filter(|s| s.is_visible(caps))
                .filter_map(|s| {
                    let matched = std::iter::once(s.name)
                        .chain(s.aliases.iter().copied())
                        .find(|n| n.starts_with(line))?;
                    let exact = std::iter::once(s.name)
                        .chain(s.aliases.iter().copied())
                        .any(|n| n == line);
                    let fill = if s.args.is_empty() {
                        s.name.to_string()
                    } else {
                        format!("{} ", s.name)
                    };
                    let name = if exact { line } else { matched };
                    Some((
                        exact,
                        MenuEntry {
                            fill,
                            label: s.name.to_string(),
                            summary: s.summary.to_string(),
                            name: name.to_string(),
                            runs: s.args.is_empty(),
                        },
                    ))
                })
                .collect();
            out.sort_by_key(|(exact, _)| !*exact);
            out.into_iter().map(|(_, e)| e).collect()
        }
        Some((cmd, tail)) => {
            let Some(spec) = table.iter().find(|s| s.matches(cmd) && s.is_visible(caps)) else {
                return Vec::new();
            };
            let Some((choices, partial, before)) = arg_context(spec, cmd, tail) else {
                return Vec::new();
            };
            let arg = spec.args.first().map_or("", |a| a.name);
            choices
                .items(state)
                .into_iter()
                .filter(|c| c.selectable() && c.value.starts_with(partial))
                .map(|c| MenuEntry {
                    fill: format!("{before} {}", c.value),
                    summary: if c.description.is_empty() {
                        arg.to_string()
                    } else {
                        c.description.clone()
                    },
                    label: c.value.clone(),
                    name: c.value,
                    runs: false,
                })
                .collect()
        }
    }
}

fn common_prefix(items: &[String]) -> String {
    let mut prefix = items[0].clone();
    for it in &items[1..] {
        let n = prefix
            .chars()
            .zip(it.chars())
            .take_while(|(a, b)| a == b)
            .count();
        prefix = prefix.chars().take(n).collect();
    }
    prefix
}

/// Tab completion of the command name, or of the first argument when its [`ArgSpec`] has a
/// choices source. Returns the new buffer if completion changes it.
pub fn complete_in(table: &[CommandSpec], state: &App, buf: &str) -> Option<String> {
    if !buf.starts_with('/') {
        return None;
    }
    let caps = state.capabilities.as_deref();
    let new = match buf.split_once(char::is_whitespace) {
        None => {
            let names = hint_names(table, caps, buf);
            let strings: Vec<String> = names.iter().map(|s| (*s).to_string()).collect();
            if strings.is_empty() {
                return None;
            }
            let mut done = common_prefix(&strings);
            if strings.len() == 1 && table.iter().any(|s| s.name == done && !s.args.is_empty()) {
                done.push(' ');
            }
            done
        }
        Some((cmd, tail)) => {
            let spec = table
                .iter()
                .find(|s| s.matches(cmd) && s.is_visible(caps))?;
            let (choices, partial, before) = arg_context(spec, cmd, tail)?;
            let matches: Vec<String> = choices
                .items(state)
                .into_iter()
                .filter(|c| c.selectable() && c.value.starts_with(partial))
                .map(|c| c.value)
                .collect();
            if matches.is_empty() {
                return None;
            }
            format!("{before} {}", common_prefix(&matches))
        }
    };
    (new != buf).then_some(new)
}

pub fn complete(state: &App, buf: &str) -> Option<String> {
    complete_in(COMMANDS, state, buf)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::Approval;
    use agd_proto::TaintLevel;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use std::time::Instant;

    fn approval(id: &str) -> Approval {
        Approval {
            id: id.into(),
            operation: "t".into(),
            subject: "x".into(),
            why: "d".into(),
            taint: TaintLevel::TrustedUser,
            answers: Vec::new(),
            guard: false,
        }
    }

    fn press(app: &mut App, code: KeyCode) -> Vec<crate::app::Action> {
        app.on_key(KeyEvent::new(code, KeyModifiers::NONE), Instant::now())
    }

    fn type_text(app: &mut App, text: &str) {
        // The interface starts in NORMAL mode: `i` goes to the prompt.
        if app.mode == crate::app::Mode::Normal {
            press(app, KeyCode::Char('i'));
        }
        for c in text.chars() {
            press(app, KeyCode::Char(c));
        }
    }

    fn req(a: UserAction) -> Outcome {
        Outcome::Request(a)
    }
    fn err(s: &str) -> Outcome {
        Outcome::Error(s.into())
    }

    fn picker(command: &str, choices: Choices) -> Outcome {
        Outcome::Picker(PickerSpec {
            command: command.into(),
            choices,
        })
    }

    fn run(state: &mut App, line: &str) -> Outcome {
        run_in(COMMANDS, state, line)
    }

    #[test]
    fn every_command_parses_to_its_outcome() {
        let mut s = App::default();
        s.push_approval(approval("a1"));
        // approve: sole item auto-picked
        assert_eq!(
            run(&mut s, "/approve"),
            req(UserAction::ApproveNow { id: "a1".into() })
        );
        assert!(s.approvals.is_empty());
        assert_eq!(
            run(&mut s, "/approve"),
            err("[approve] specify an id (0 pending)")
        );
        assert_eq!(
            run(&mut s, "/approve zz"),
            err("[approve] no pending approval with id 'zz'")
        );
        s.push_approval(approval("a2"));
        assert_eq!(
            run(&mut s, "/approve a2"),
            req(UserAction::ApproveNow { id: "a2".into() })
        );

        // deny
        s.push_approval(approval("d1"));
        // Without an id the pending approvals are listed in a picker.
        assert_eq!(
            run(&mut s, "/deny"),
            picker("/deny", Choices::PendingApprovals)
        );
        assert_eq!(
            run(&mut s, "/deny nope"),
            err("[deny] no pending approval with id 'nope'")
        );
        assert_eq!(
            run(&mut s, "/deny d1 too risky"),
            req(UserAction::DenyNow {
                id: "d1".into(),
                note: "too risky".into()
            })
        );
        s.push_approval(approval("d2"));
        assert_eq!(
            run(&mut s, "/deny d2"),
            req(UserAction::DenyNow {
                id: "d2".into(),
                note: "denied by user".into()
            })
        );

        // model against a daemon that does not announce `models`: the local override
        assert_eq!(run(&mut s, "/model"), err("[model] usage: /model <name>"));
        assert_eq!(
            run(&mut s, "/model opus"),
            req(UserAction::SwitchModel {
                model: "opus".into()
            })
        );
        assert_eq!(s.ambient.model.as_deref(), Some("opus"));
        // ... and against one that does: the daemon owns the model, nothing is kept locally.
        s.ambient.model = Some("from-status".into());
        s.capabilities = Some(vec!["models".into()]);
        assert_eq!(
            run(&mut s, "/model opus"),
            req(UserAction::SetModel {
                model: "opus".into()
            })
        );
        assert_eq!(s.ambient.model.as_deref(), Some("from-status"));
        assert_eq!(run(&mut s, "/model"), picker("/model", Choices::Models));
        s.capabilities = None;

        // tier
        s.ambient.model = None;
        assert_eq!(
            run(&mut s, "/tier"),
            Outcome::Local(UiEffect::Lines(vec![
                "[tier] active model unknown (run /tier auto to enable auto-tiering)".into()
            ]))
        );
        s.ambient.model = Some("sonnet".into());
        assert_eq!(
            run(&mut s, "/tier"),
            Outcome::Local(UiEffect::Lines(vec![
                "[tier] auto-tiering inactive (active model: sonnet; run /tier auto to enable)"
                    .into()
            ]))
        );
        s.ambient.model = Some("auto".into());
        assert_eq!(
            run(&mut s, "/tier"),
            Outcome::Local(UiEffect::Lines(vec![
                "[tier] auto-tiering active (model: auto)".into()
            ]))
        );
        assert_eq!(
            run(&mut s, "/tier auto"),
            req(UserAction::SetModel {
                model: "auto".into()
            })
        );
        s.capabilities = Some(vec!["models".into()]);
        assert_eq!(
            run(&mut s, "/tier AUTO"),
            req(UserAction::SetModel {
                model: "auto".into()
            })
        );
        assert_eq!(
            run(&mut s, "/tier fast"),
            err("[tier] usage: /tier [auto]")
        );
        s.capabilities = None;

        // forget-untrusted (and its unlisted alias) / context / status / intentions / quit
        assert_eq!(run(&mut s, "/forget-untrusted"), req(UserAction::Clean));
        assert_eq!(
            run(&mut s, "/forget-untrusted now"),
            err("[forget-untrusted] usage: /forget-untrusted")
        );
        assert_eq!(run(&mut s, "/clean"), req(UserAction::Clean), "the alias");
        assert_eq!(run(&mut s, "/context"), req(UserAction::ContextReport));
        assert_eq!(
            run(&mut s, "/context now"),
            err("[context] usage: /context")
        );
        assert_eq!(run(&mut s, "/status"), req(UserAction::Status));
        assert_eq!(run(&mut s, "/intentions"), req(UserAction::ListIntentions));
        assert_eq!(
            run(&mut s, "/intention-cancel i-1"),
            req(UserAction::CancelIntention { id: "i-1".into() })
        );
        assert_eq!(
            run(&mut s, "/intention-cancel"),
            picker("/intention-cancel", Choices::Intentions)
        );
        assert_eq!(
            run(&mut s, "/intention-cancel a b"),
            err("[intention-cancel] usage: /intention-cancel <id>")
        );
        assert_eq!(run(&mut s, "/refresh"), req(UserAction::Refresh));
        assert_eq!(run(&mut s, "/quit"), req(UserAction::Quit));
        assert_eq!(run(&mut s, "/q"), req(UserAction::Quit));

        // inspect
        assert_eq!(
            run(&mut s, "/inspect"),
            Outcome::Local(UiEffect::ToggleInspector)
        );
        assert_eq!(
            run(&mut s, "/inspect OFF"),
            Outcome::Local(UiEffect::CloseInspector)
        );
        assert_eq!(
            run(&mut s, "/inspect req-42"),
            Outcome::Local(UiEffect::FilterInspector("req-42".into()))
        );

        // help
        for h in ["/help", "/?"] {
            assert!(matches!(run(&mut s, h), Outcome::Local(UiEffect::Lines(l)) if l.len() > 5));
        }
    }

    #[test]
    fn unknown_command_is_a_local_error_and_sends_nothing() {
        let mut s = App::default();
        assert_eq!(
            run(&mut s, "/nope"),
            err("[error] unknown command: /nope (try /help)")
        );
        type_text(&mut s, "/nope arg");
        assert!(press(&mut s, KeyCode::Enter).is_empty());
        assert!(s.message_text().unwrap().contains("unknown command: /nope"));
        // Alt+Enter must not smuggle it through either.
        type_text(&mut s, "/nope");
        let acts = s.on_key(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT),
            Instant::now(),
        );
        assert!(acts.is_empty());
        assert!(s.input.is_empty());
    }

    #[test]
    fn double_slash_sends_a_literal_slash_prompt() {
        let mut s = App::default();
        type_text(&mut s, "//etc/hosts please");
        assert_eq!(
            press(&mut s, KeyCode::Enter),
            vec![crate::app::Action::User(UserAction::StartTurn(
                "/etc/hosts please".into()
            ))]
        );
    }

    fn gated_table() -> Vec<CommandSpec> {
        vec![
            CommandSpec {
                name: "/open",
                aliases: &[],
                hidden_aliases: &[],
                summary: "always",
                usage: "/open",
                args: &[],
                requires: None,
                run: run_forget_untrusted,
            },
            CommandSpec {
                name: "/gated",
                aliases: &[],
                hidden_aliases: &[],
                summary: "needs cap",
                usage: "/gated",
                args: &[],
                requires: Some("fancy"),
                run: run_forget_untrusted,
            },
        ]
    }

    #[test]
    fn missing_capability_hides_and_rejects() {
        let table = gated_table();
        let mut s = App::default();
        s.capabilities = Some(vec!["subscribe".into()]);
        let help = help_lines(&table, s.capabilities.as_deref()).join("\n");
        assert!(help.contains("/open") && !help.contains("/gated"));
        assert_eq!(
            hint_names(&table, s.capabilities.as_deref(), "/"),
            vec!["/open"]
        );
        assert_eq!(complete_in(&table, &s, "/g"), None);
        assert_eq!(
            run_in(&table, &mut s, "/gated"),
            err("[error] /gated is not supported by this daemon (missing capability 'fancy')")
        );
        s.capabilities = Some(vec!["fancy".into()]);
        assert_eq!(run_in(&table, &mut s, "/gated"), req(UserAction::Clean));
        assert_eq!(complete_in(&table, &s, "/g").as_deref(), Some("/gated"));
    }

    #[test]
    fn real_table_is_gated_by_welcome_capabilities() {
        let mut s = App::default();
        s.capabilities = Some(vec!["subscribe".into()]);
        assert!(
            matches!(run(&mut s, "/agatho"), Outcome::Error(m) if m.contains("missing capability 'agatho.v1'"))
        );
        assert!(
            matches!(run(&mut s, "/context"), Outcome::Error(m) if m.contains("missing capability 'context'"))
        );
        assert!(matches!(run(&mut s, "/intentions"), Outcome::Error(_)));
        assert_eq!(run(&mut s, "/forget-untrusted"), req(UserAction::Clean));
        assert_eq!(run(&mut s, "/clean"), req(UserAction::Clean));
        // With the capabilities they open the overlay / ask for the report.
        s.capabilities = Some(vec!["agatho.v1".into(), "context".into()]);
        assert_eq!(
            run(&mut s, "/agatho"),
            req(UserAction::AgathoReport {
                window: AgathoWindow::Day
            })
        );
        assert_eq!(s.overlay, Some(crate::app::Overlay::Agatho));
        assert_eq!(run(&mut s, "/context"), req(UserAction::ContextReport));
    }

    #[test]
    fn help_and_hint_list_every_visible_command() {
        let s = App::default();
        let help = help_lines(COMMANDS, None).join("\n");
        let hint = hint_names(COMMANDS, None, "/");
        assert_eq!(hint.len(), COMMANDS.len());
        assert!(!help.contains("/clean") && !hint.contains(&"/clean"));
        for spec in COMMANDS {
            assert!(help.contains(spec.usage), "help missing {}", spec.name);
            assert!(help.contains(spec.summary));
            assert!(hint.contains(&spec.name), "hint missing {}", spec.name);
            for a in spec.aliases {
                assert!(help.contains(a));
            }
            for a in spec.hidden_aliases {
                assert!(!help.contains(a), "{a} is unlisted");
            }
        }
        let entries = menu(COMMANDS, &s, "/");
        for spec in COMMANDS {
            assert!(
                entries
                    .iter()
                    .any(|e| e.label == spec.name && e.summary == spec.summary),
                "menu missing {}",
                spec.name
            );
        }
    }

    #[test]
    fn tab_completes_names_and_first_argument() {
        let mut s = App::default();
        // unique prefix completes, with a space when the command takes arguments
        assert_eq!(complete(&s, "/mod").as_deref(), Some("/model "));
        assert_eq!(complete(&s, "/ti").as_deref(), Some("/tier "));
        assert_eq!(complete(&s, "/tier a").as_deref(), Some("/tier auto"));
        assert_eq!(complete(&s, "/for").as_deref(), Some("/forget-untrusted"));
        assert_eq!(complete(&s, "/fol").as_deref(), Some("/folder "));
        assert_eq!(complete(&s, "/co").as_deref(), Some("/context"));
        assert_eq!(complete(&s, "/ag").as_deref(), Some("/agatho "));
        assert_eq!(
            complete(&s, "/cl"),
            None,
            "the /clean alias is not completed"
        );
        assert_eq!(complete(&s, "/inte").as_deref(), Some("/intention"));
        // ambiguous: extends to the common prefix only, then stops
        assert_eq!(complete(&s, "/lo").as_deref(), Some("/log"));
        assert_eq!(complete(&s, "/log"), None);
        assert_eq!(complete(&s, "/zzz"), None);
        assert_eq!(complete(&s, "plain"), None);

        s.push_approval(approval("apr-1"));
        assert_eq!(
            complete(&s, "/approve a").as_deref(),
            Some("/approve apr-1")
        );
        assert_eq!(complete(&s, "/deny ").as_deref(), Some("/deny apr-1"));
        // The agatho windows complete after the command and a space.
        assert_eq!(complete(&s, "/agatho w").as_deref(), Some("/agatho week"));
        assert_eq!(complete(&s, "/agatho t").as_deref(), Some("/agatho turn"));
        assert_eq!(complete(&s, "/agatho x"), None);

        // The menu accepts a partial command by completing it (Enter on a strict prefix).
        let mut s = App::default();
        type_text(&mut s, "/mod");
        assert!(press(&mut s, KeyCode::Enter).is_empty());
        assert_eq!(s.input.text(), "/model ");
    }

    #[test]
    fn menu_lists_matches_arguments_and_respects_capabilities() {
        let mut s = App::default();
        let names = |s: &App, line: &str| -> Vec<String> {
            menu(COMMANDS, s, line)
                .into_iter()
                .map(|e| e.label)
                .collect()
        };
        assert_eq!(names(&s, "/mo"), vec!["/model"]);
        // Aliases match too, exact first.
        assert_eq!(names(&s, "/q"), vec!["/quit"]);
        assert!(menu(COMMANDS, &s, "/q")[0].runs);
        assert!(!menu(COMMANDS, &s, "/model")[0].runs);
        s.push_approval(approval("apr-1"));
        let e = menu(COMMANDS, &s, "/approve a");
        assert_eq!(e.len(), 1);
        assert_eq!(e[0].fill, "/approve apr-1");
        s.capabilities = Some(vec!["subscribe".into()]);
        assert!(
            names(&s, "/ag").is_empty() && names(&s, "/con").is_empty(),
            "gated commands are not listed"
        );
        assert!(names(&s, "/").contains(&"/forget-untrusted".to_string()));
        assert!(
            names(&s, "/cl").is_empty() && !names(&s, "/").contains(&"/clean".to_string()),
            "the alias is not offered"
        );
        s.capabilities = Some(vec!["agatho.v1".into()]);
        let e = menu(COMMANDS, &s, "/agatho ");
        assert_eq!(
            e.iter().map(|e| e.label.as_str()).collect::<Vec<_>>(),
            ["turn", "hour", "day", "week", "all"]
        );
        assert_eq!(e[1].fill, "/agatho hour");
        assert!(menu(COMMANDS, &s, "plain").is_empty());
    }

    #[test]
    fn route_and_zdr_commands_report_status_and_switch_tiers() {
        let mut s = App::default();
        s.ambient.model = Some("gpt-4.1".into());
        s.ambient.kv_pct = 82.0;
        s.ambient.savings_pct = Some(60.2);

        let info = run(&mut s, "/route");
        assert!(matches!(info, Outcome::Local(UiEffect::Lines(lines)) if lines[0].contains("gpt-4.1")));

        let bad = run(&mut s, "/route bogus");
        assert!(matches!(bad, Outcome::Error(m) if m.contains("usage: /route")));

        s.capabilities = Some(vec![CAPABILITY_MODELS.into()]);
        assert_eq!(
            run(&mut s, "/route fast"),
            Outcome::Request(UserAction::SetModel {
                model: "fast".into()
            })
        );

        let zdr = run(&mut s, "/zdr");
        assert!(
            matches!(zdr, Outcome::Local(UiEffect::Lines(lines)) if lines[0].contains("numbers only") && lines[0].contains("82%") && lines[0].contains("-60% saved"))
        );
    }
}
