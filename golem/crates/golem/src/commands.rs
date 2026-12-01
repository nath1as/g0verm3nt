//! Slash-command registry. One static table drives parsing, `/help`, the input hint line and
//! tab completion. A command whose `requires` capability is missing from the daemon's
//! `Welcome` is hidden and rejected locally. An unknown `/command` is a local error and is
//! never submitted as a prompt (`//text` sends a literal leading slash).

use crate::tui::{TuiState, UserAction};
use agd_proto::{CAPABILITY_PROVIDERS, PROVIDER_IDS};

/// Where the completions for an argument come from (data golem already holds).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Completer {
    /// Names of the currently mounted shards.
    MountedShards,
    /// Ids of pending approvals in the `Now` lane.
    PendingApprovals,
    /// The provider ids (`anthropic`, `openai`, ...).
    ProviderNames,
}

#[derive(Debug, Clone, Copy)]
pub struct ArgSpec {
    pub name: &'static str,
    pub required: bool,
    pub completer: Option<Completer>,
}

/// Purely local effect of a command, applied to the [`TuiState`] after `run` returns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UiEffect {
    Nothing,
    /// Commit these lines to the stream.
    Lines(Vec<String>),
    ToggleInspector,
    CloseInspector,
    FilterInspector(String),
    /// Switch the input line to masked secret entry for this provider's API key.
    BeginSecretEntry(String),
}

/// What running a command produced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// Handled entirely inside the UI.
    Local(UiEffect),
    /// An action for the session loop, which turns it into daemon requests (or quits).
    Request(UserAction),
    /// Rejected locally; the message is shown to the user and nothing is sent.
    Error(String),
}

/// Mutable context handed to a command: the view state and the table it was found in.
pub struct Ctx<'a> {
    pub state: &'a mut TuiState,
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
    pub summary: &'static str,
    pub usage: &'static str,
    pub args: &'static [ArgSpec],
    /// Capability string from `Welcome` this command needs.
    pub requires: Option<&'static str>,
    pub run: fn(&mut Ctx<'_>, ParsedArgs<'_>) -> Outcome,
}

impl CommandSpec {
    pub fn matches(&self, name: &str) -> bool {
        self.name == name || self.aliases.contains(&name)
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

const fn arg(name: &'static str, required: bool, completer: Option<Completer>) -> ArgSpec {
    ArgSpec {
        name,
        required,
        completer,
    }
}

pub static COMMANDS: &[CommandSpec] = &[
    CommandSpec {
        name: "/approve",
        aliases: &[],
        summary: "Approve Now item (auto-picks sole item)",
        usage: "/approve [id]",
        args: &[arg("id", false, Some(Completer::PendingApprovals))],
        requires: Some("approvals"),
        run: run_approve,
    },
    CommandSpec {
        name: "/deny",
        aliases: &[],
        summary: "Deny Now item with reason",
        usage: "/deny <id> [reason]",
        args: &[
            arg("id", true, Some(Completer::PendingApprovals)),
            arg("reason", false, None),
        ],
        requires: Some("approvals"),
        run: run_deny,
    },
    CommandSpec {
        name: "/mount",
        aliases: &[],
        summary: "Mount context shard",
        usage: "/mount <shard> [--pin] [--name a]",
        args: &[arg("shard", true, None)],
        requires: Some("shards"),
        run: run_mount,
    },
    CommandSpec {
        name: "/unmount",
        aliases: &[],
        summary: "Unmount shard by name or slug",
        usage: "/unmount <target>",
        args: &[arg("target", true, Some(Completer::MountedShards))],
        requires: Some("shards"),
        run: run_unmount,
    },
    CommandSpec {
        name: "/refresh",
        aliases: &[],
        summary: "Refresh stale shard(s)",
        usage: "/refresh [target]",
        args: &[arg("target", false, Some(Completer::MountedShards))],
        requires: Some("shards"),
        run: run_refresh,
    },
    CommandSpec {
        name: "/shards",
        aliases: &[],
        summary: "List mounted shards",
        usage: "/shards",
        args: &[],
        requires: Some("shards"),
        run: run_shards,
    },
    CommandSpec {
        name: "/model",
        aliases: &[],
        summary: "Set active model for turns",
        usage: "/model <alias>",
        args: &[arg("alias", true, None)],
        requires: None,
        run: run_model,
    },
    CommandSpec {
        name: "/clean",
        aliases: &[],
        summary: "Unmount external shards & clear taint",
        usage: "/clean",
        args: &[],
        requires: None,
        run: run_clean,
    },
    CommandSpec {
        name: "/status",
        aliases: &[],
        summary: "Show daemon status summary",
        usage: "/status",
        args: &[],
        requires: None,
        run: run_status,
    },
    CommandSpec {
        name: "/intentions",
        aliases: &[],
        summary: "List scheduled intentions",
        usage: "/intentions",
        args: &[],
        requires: Some("intentions"),
        run: run_intentions,
    },
    CommandSpec {
        name: "/intention-cancel",
        aliases: &[],
        summary: "Cancel a scheduled intention",
        usage: "/intention-cancel <id>",
        args: &[arg("id", true, None)],
        requires: Some("intentions"),
        run: run_intention_cancel,
    },
    CommandSpec {
        name: "/inspect",
        aliases: &[],
        summary: "Toggle or filter inspector drawer",
        usage: "/inspect [id|off]",
        args: &[arg("id|off", false, None)],
        requires: None,
        run: run_inspect,
    },
    CommandSpec {
        name: "/provider",
        aliases: &[],
        summary: "List model providers; add or remove a key",
        usage: "/provider [add <name> | remove <name>]",
        args: &[arg("subcommand", false, None)],
        requires: Some(CAPABILITY_PROVIDERS),
        run: run_provider,
    },
    CommandSpec {
        name: "/login",
        aliases: &[],
        summary: "Enter an API key for a provider (masked)",
        usage: "/login <name>",
        args: &[arg("name", true, Some(Completer::ProviderNames))],
        requires: Some(CAPABILITY_PROVIDERS),
        run: run_login,
    },
    CommandSpec {
        name: "/logout",
        aliases: &[],
        summary: "Remove a provider's stored key",
        usage: "/logout <name>",
        args: &[arg("name", true, Some(Completer::ProviderNames))],
        requires: Some(CAPABILITY_PROVIDERS),
        run: run_logout,
    },
    CommandSpec {
        name: "/help",
        aliases: &["/?"],
        summary: "Show this help",
        usage: "/help",
        args: &[],
        requires: None,
        run: run_help,
    },
    CommandSpec {
        name: "/quit",
        aliases: &["/q"],
        summary: "Exit TUI",
        usage: "/quit",
        args: &[],
        requires: None,
        run: run_quit,
    },
];

fn run_approve(ctx: &mut Ctx<'_>, args: ParsedArgs<'_>) -> Outcome {
    let state = &mut *ctx.state;
    // `/approve [id] [always]`: "always" is only meaningful for guard questions.
    let mut rest = args.rest;
    let mut always = false;
    if let Some(head) = rest.strip_suffix("always")
        && (head.is_empty() || head.ends_with(char::is_whitespace))
    {
        always = true;
        rest = head.trim();
    }
    let id = if rest.is_empty() {
        if state.now_lane.len() != 1 {
            return Outcome::Error(format!(
                "[approve] specify an id ({} pending in Now lane)",
                state.now_lane.len()
            ));
        }
        state.now_lane[0].id.clone()
    } else {
        rest.to_string()
    };
    match state.approve_now(&id) {
        Some(UserAction::ApproveNow { id }) if always => {
            Outcome::Request(UserAction::ApproveAlways { id })
        }
        Some(action) => Outcome::Request(action),
        None => Outcome::Error(format!("[approve] no pending Now item with id '{id}'")),
    }
}

fn run_deny(ctx: &mut Ctx<'_>, args: ParsedArgs<'_>) -> Outcome {
    let mut parts = args.rest.splitn(2, char::is_whitespace);
    let Some(id) = parts.next().filter(|s| !s.is_empty()) else {
        return Outcome::Error("[deny] usage: /deny <id> [reason]".into());
    };
    let note = parts.next().unwrap_or("denied by user").trim();
    match ctx.state.deny_now_with_note(id, note) {
        Some(action) => Outcome::Request(action),
        None => Outcome::Error(format!("[deny] no pending Now item with id '{id}'")),
    }
}

fn run_mount(_ctx: &mut Ctx<'_>, args: ParsedArgs<'_>) -> Outcome {
    const USAGE: &str = "[mount] usage: /mount <shard> [--pin] [--name <alias>]";
    let mut shard: Option<String> = None;
    let mut name: Option<String> = None;
    let mut pin = false;
    let mut iter = args.rest.split_whitespace();
    while let Some(tok) = iter.next() {
        if tok == "--pin" {
            pin = true;
        } else if tok == "--name" {
            let Some(alias) = iter.next() else {
                return Outcome::Error("[mount] --name requires an alias".into());
            };
            name = Some(alias.to_string());
        } else if let Some(alias) = tok.strip_prefix("--name=") {
            if alias.is_empty() {
                return Outcome::Error("[mount] --name= requires an alias".into());
            }
            name = Some(alias.to_string());
        } else if tok.starts_with("--") {
            return Outcome::Error(format!("[mount] unknown flag: {tok}"));
        } else if shard.is_none() {
            shard = Some(tok.to_string());
        } else {
            return Outcome::Error(USAGE.into());
        }
    }
    match shard {
        Some(shard) => Outcome::Request(UserAction::MountShard { shard, name, pin }),
        None => Outcome::Error(USAGE.into()),
    }
}

fn run_unmount(_ctx: &mut Ctx<'_>, args: ParsedArgs<'_>) -> Outcome {
    if args.rest.is_empty() {
        Outcome::Error("[unmount] usage: /unmount <target>".into())
    } else {
        Outcome::Request(UserAction::UnmountShard {
            target: args.rest.to_string(),
        })
    }
}

fn run_refresh(_ctx: &mut Ctx<'_>, args: ParsedArgs<'_>) -> Outcome {
    let target = (!args.rest.is_empty()).then(|| args.rest.to_string());
    Outcome::Request(UserAction::RefreshShard { target })
}

fn run_shards(_ctx: &mut Ctx<'_>, _args: ParsedArgs<'_>) -> Outcome {
    Outcome::Request(UserAction::ListShards)
}

fn run_model(ctx: &mut Ctx<'_>, args: ParsedArgs<'_>) -> Outcome {
    if args.rest.is_empty() {
        return Outcome::Error("[model] usage: /model <alias>".into());
    }
    let alias = args.rest.to_string();
    ctx.state.ambient.active_model = Some(alias.clone());
    Outcome::Request(UserAction::SwitchModel { model: alias })
}

fn run_clean(_ctx: &mut Ctx<'_>, _args: ParsedArgs<'_>) -> Outcome {
    Outcome::Request(UserAction::Clean)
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
    let mut lines = vec!["[help] Slash commands:".to_string()];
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
        "  Keys: Enter=steer, Alt+Enter=follow-up, Tab=complete, Up/Down/PgUp/PgDn=scroll, Esc=clear"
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
pub fn run_in(table: &[CommandSpec], state: &mut TuiState, text: &str) -> Outcome {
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
    (spec.run)(&mut Ctx { state, table }, ParsedArgs { rest })
}

/// Run a slash-command line and apply local effects and errors to `state`. Returns the
/// action for the session loop, if any. Never returns an action for an unknown command.
pub fn dispatch_in(table: &[CommandSpec], state: &mut TuiState, text: &str) -> Option<UserAction> {
    match run_in(table, state, text) {
        Outcome::Request(action) => Some(action),
        Outcome::Error(msg) => {
            state.commit_line(msg);
            None
        }
        Outcome::Local(effect) => {
            state.apply_effect(effect);
            None
        }
    }
}

pub fn dispatch(state: &mut TuiState, text: &str) -> Option<UserAction> {
    dispatch_in(COMMANDS, state, text)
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
/// completer. Returns the new buffer if completion changes it.
pub fn complete_in(table: &[CommandSpec], state: &TuiState, buf: &str) -> Option<String> {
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
            let partial = tail.trim_start();
            if partial.contains(char::is_whitespace) {
                return None;
            }
            let completer = spec.args.first()?.completer?;
            let pool: Vec<String> = match completer {
                Completer::MountedShards => state
                    .ambient
                    .mounted_shards
                    .iter()
                    .map(|b| b.name.clone())
                    .collect(),
                Completer::PendingApprovals => {
                    state.now_lane.iter().map(|i| i.id.clone()).collect()
                }
                Completer::ProviderNames => PROVIDER_IDS.iter().map(|s| (*s).to_string()).collect(),
            };
            let matches: Vec<String> = pool
                .into_iter()
                .filter(|p| p.starts_with(partial))
                .collect();
            if matches.is_empty() {
                return None;
            }
            format!("{cmd} {}", common_prefix(&matches))
        }
    };
    (new != buf).then_some(new)
}

pub fn complete(state: &TuiState, buf: &str) -> Option<String> {
    complete_in(COMMANDS, state, buf)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::{MountedShardBadge, NowItem, NowKind};
    use agd_proto::TaintLevel;

    fn approval(id: &str) -> NowItem {
        NowItem {
            id: id.into(),
            title: "t".into(),
            detail: "d".into(),
            kind: NowKind::PolicyApproval {
                principal: "p".into(),
                tool: "t".into(),
                target: "x".into(),
                taint: TaintLevel::TrustedUser,
            },
        }
    }

    fn req(a: UserAction) -> Outcome {
        Outcome::Request(a)
    }
    fn err(s: &str) -> Outcome {
        Outcome::Error(s.into())
    }

    fn run(state: &mut TuiState, line: &str) -> Outcome {
        run_in(COMMANDS, state, line)
    }

    #[test]
    fn every_command_parses_to_its_outcome() {
        let mut s = TuiState::new();
        s.push_now(approval("a1"));
        // approve: sole item auto-picked
        assert_eq!(
            run(&mut s, "/approve"),
            req(UserAction::ApproveNow { id: "a1".into() })
        );
        assert!(s.now_lane.is_empty());
        assert_eq!(
            run(&mut s, "/approve"),
            err("[approve] specify an id (0 pending in Now lane)")
        );
        assert_eq!(
            run(&mut s, "/approve zz"),
            err("[approve] no pending Now item with id 'zz'")
        );
        s.push_now(approval("a2"));
        assert_eq!(
            run(&mut s, "/approve a2"),
            req(UserAction::ApproveNow { id: "a2".into() })
        );

        // deny
        s.push_now(approval("d1"));
        assert_eq!(
            run(&mut s, "/deny"),
            err("[deny] usage: /deny <id> [reason]")
        );
        assert_eq!(
            run(&mut s, "/deny nope"),
            err("[deny] no pending Now item with id 'nope'")
        );
        assert_eq!(
            run(&mut s, "/deny d1 too risky"),
            req(UserAction::DenyNow {
                id: "d1".into(),
                note: "too risky".into()
            })
        );
        s.push_now(approval("d2"));
        assert_eq!(
            run(&mut s, "/deny d2"),
            req(UserAction::DenyNow {
                id: "d2".into(),
                note: "denied by user".into()
            })
        );

        // mount
        assert_eq!(
            run(&mut s, "/mount project:repo1 --pin --name core"),
            req(UserAction::MountShard {
                shard: "project:repo1".into(),
                name: Some("core".into()),
                pin: true
            })
        );
        assert_eq!(
            run(&mut s, "/mount r --name=x"),
            req(UserAction::MountShard {
                shard: "r".into(),
                name: Some("x".into()),
                pin: false
            })
        );
        assert_eq!(
            run(&mut s, "/mount"),
            err("[mount] usage: /mount <shard> [--pin] [--name <alias>]")
        );
        assert_eq!(
            run(&mut s, "/mount a b"),
            err("[mount] usage: /mount <shard> [--pin] [--name <alias>]")
        );
        assert_eq!(
            run(&mut s, "/mount a --name"),
            err("[mount] --name requires an alias")
        );
        assert_eq!(
            run(&mut s, "/mount a --name="),
            err("[mount] --name= requires an alias")
        );
        assert_eq!(
            run(&mut s, "/mount a --bogus"),
            err("[mount] unknown flag: --bogus")
        );

        // unmount / refresh / shards
        assert_eq!(
            run(&mut s, "/unmount core"),
            req(UserAction::UnmountShard {
                target: "core".into()
            })
        );
        assert_eq!(
            run(&mut s, "/unmount"),
            err("[unmount] usage: /unmount <target>")
        );
        assert_eq!(
            run(&mut s, "/refresh"),
            req(UserAction::RefreshShard { target: None })
        );
        assert_eq!(
            run(&mut s, "/refresh core"),
            req(UserAction::RefreshShard {
                target: Some("core".into())
            })
        );
        assert_eq!(run(&mut s, "/shards"), req(UserAction::ListShards));
        assert_eq!(run(&mut s, "/shards x"), err("[shards] usage: /shards"));

        // model (also records the alias locally)
        assert_eq!(run(&mut s, "/model"), err("[model] usage: /model <alias>"));
        assert_eq!(
            run(&mut s, "/model opus"),
            req(UserAction::SwitchModel {
                model: "opus".into()
            })
        );
        assert_eq!(s.ambient.active_model.as_deref(), Some("opus"));

        // clean / status / intentions / quit
        assert_eq!(run(&mut s, "/clean"), req(UserAction::Clean));
        assert_eq!(run(&mut s, "/clean now"), err("[clean] usage: /clean"));
        assert_eq!(run(&mut s, "/status"), req(UserAction::Status));
        assert_eq!(run(&mut s, "/intentions"), req(UserAction::ListIntentions));
        assert_eq!(
            run(&mut s, "/intention-cancel i-1"),
            req(UserAction::CancelIntention { id: "i-1".into() })
        );
        assert_eq!(
            run(&mut s, "/intention-cancel"),
            err("[intention-cancel] usage: /intention-cancel <id>")
        );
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
        let mut s = TuiState::new();
        assert_eq!(
            run(&mut s, "/nope"),
            err("[error] unknown command: /nope (try /help)")
        );
        s.input_buffer = "/nope arg".into();
        assert_eq!(s.handle_key_submit(crate::tui::SubmitMode::Steer), None);
        assert!(
            s.stream_lines
                .last()
                .unwrap()
                .contains("unknown command: /nope")
        );
        // Alt+Enter must not smuggle it through either.
        s.input_buffer = "/nope".into();
        assert_eq!(s.handle_key_submit(crate::tui::SubmitMode::FollowUp), None);
    }

    #[test]
    fn double_slash_sends_a_literal_slash_prompt() {
        let mut s = TuiState::new();
        s.input_buffer = "//etc/hosts please".into();
        assert_eq!(
            s.handle_key_submit(crate::tui::SubmitMode::Steer),
            Some(UserAction::StartTurn("/etc/hosts please".into()))
        );
    }

    fn gated_table() -> Vec<CommandSpec> {
        vec![
            CommandSpec {
                name: "/open",
                aliases: &[],
                summary: "always",
                usage: "/open",
                args: &[],
                requires: None,
                run: run_clean,
            },
            CommandSpec {
                name: "/gated",
                aliases: &[],
                summary: "needs cap",
                usage: "/gated",
                args: &[],
                requires: Some("fancy"),
                run: run_clean,
            },
        ]
    }

    #[test]
    fn missing_capability_hides_and_rejects() {
        let table = gated_table();
        let mut s = TuiState::new();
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
        let mut s = TuiState::new();
        s.capabilities = Some(vec!["subscribe".into()]);
        assert!(
            matches!(run(&mut s, "/mount x"), Outcome::Error(m) if m.contains("missing capability 'shards'"))
        );
        assert!(matches!(run(&mut s, "/intentions"), Outcome::Error(_)));
        assert_eq!(run(&mut s, "/clean"), req(UserAction::Clean));
    }

    #[test]
    fn help_and_hint_list_every_visible_command() {
        let s = TuiState::new();
        let help = help_lines(COMMANDS, None).join("\n");
        let hint = hint_names(COMMANDS, None, "/");
        assert_eq!(hint.len(), COMMANDS.len());
        for spec in COMMANDS {
            assert!(help.contains(spec.usage), "help missing {}", spec.name);
            assert!(help.contains(spec.summary));
            assert!(hint.contains(&spec.name), "hint missing {}", spec.name);
            for a in spec.aliases {
                assert!(help.contains(a));
            }
        }
        let rendered = crate::tui::DiffRenderer::new().render(
            &{
                let mut s = s.clone();
                s.input_buffer = "/".into();
                s
            },
            400,
            12,
        );
        for spec in COMMANDS {
            assert!(
                rendered.contains(spec.name),
                "hint line missing {}",
                spec.name
            );
        }
    }

    #[test]
    fn tab_completes_names_and_first_argument() {
        let mut s = TuiState::new();
        // unique prefix completes, with a space when the command takes arguments
        assert_eq!(complete(&s, "/mou").as_deref(), Some("/mount "));
        assert_eq!(complete(&s, "/cl").as_deref(), Some("/clean"));
        assert_eq!(complete(&s, "/inte").as_deref(), Some("/intention"));
        // ambiguous: extends to the common prefix only, then stops
        assert_eq!(complete(&s, "/m").as_deref(), Some("/mo"));
        assert_eq!(complete(&s, "/mo"), None);
        assert_eq!(complete(&s, "/zzz"), None);
        assert_eq!(complete(&s, "plain"), None);

        s.ambient.mounted_shards = vec![MountedShardBadge {
            name: "core".into(),
            pinned: false,
            stale: false,
            taint: TaintLevel::TrustedUser,
        }];
        s.push_now(approval("apr-1"));
        assert_eq!(complete(&s, "/unmount c").as_deref(), Some("/unmount core"));
        assert_eq!(complete(&s, "/refresh ").as_deref(), Some("/refresh core"));
        assert_eq!(
            complete(&s, "/approve a").as_deref(),
            Some("/approve apr-1")
        );
        assert_eq!(complete(&s, "/deny ").as_deref(), Some("/deny apr-1"));
        assert_eq!(complete(&s, "/unmount x"), None);
        assert_eq!(
            complete(&s, "/mount c"),
            None,
            "no completer for shard slugs"
        );

        // wired to the Tab key
        s.input_buffer = "/unm".into();
        assert_eq!(
            s.handle_key(crate::tui::KeyEvent::Tab),
            crate::tui::InputAction::Redraw
        );
        assert_eq!(s.input_buffer, "/unmount ");
    }
}
