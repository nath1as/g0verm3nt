//! Command line surface: `golem [TUI flags]` runs the UI; `login`, `logout` and `whoami`
//! manage the hosted-mind credentials.

use clap::{Args, Parser, Subcommand};

use crate::{Result, TuiArgs, run};

/// golem: terminal UI for agathodaemon.
#[derive(Debug, Parser)]
#[command(name = "golem", version, about = "golem terminal UI for agathodaemon")]
pub struct Cli {
    #[command(subcommand)]
    pub command: Option<Command>,
    #[command(flatten)]
    pub args: TuiArgs,
}

#[derive(Debug, Clone, PartialEq, Eq, Subcommand)]
pub enum Command {
    /// Talk to SynthSapience locally, with persistent concept learning.
    Synth(crate::synth::SynthArgs),
    /// Log this device in to the hosted service (device login in the browser).
    Login(LoginArgs),
    /// Delete the locally stored credentials.
    Logout,
    /// Show the server and device id of the stored login (never the token).
    Whoami,
    /// Manage model-provider API keys held by the daemon (`set` reads the key from stdin).
    Provider(crate::provider_cli::ProviderArgs),
    /// Manage the secrets golem's commands can use (`set` reads the value from stdin).
    Secret(crate::secret_cli::SecretArgs),
}

#[derive(Debug, Clone, PartialEq, Eq, Args)]
pub struct LoginArgs {
    /// Server base URL (default: $GOLEM_SERVER, else the built-in default).
    #[arg(long, value_name = "URL")]
    pub server: Option<String>,
    /// Device name shown on the approval page (default: "golem on <host>").
    #[arg(long, value_name = "NAME")]
    pub name: Option<String>,
    /// Do not try to open the verification page in a browser.
    #[arg(long)]
    pub no_browser: bool,
    /// Replace existing credentials.
    #[arg(long)]
    pub force: bool,
}

/// Execute the parsed command line.
pub async fn dispatch(cli: Cli) -> Result<()> {
    match cli.command {
        None => run(cli.args).await,
        Some(Command::Synth(args)) => crate::synth::run(cli.args, args).await,
        Some(Command::Provider(args)) => crate::provider_cli::run(args).await,
        Some(Command::Secret(args)) => crate::secret_cli::run(args),
        Some(cmd) => dispatch_account(cmd).await,
    }
}

#[cfg(feature = "hosted")]
async fn dispatch_account(cmd: Command) -> Result<()> {
    use crate::hosted;
    match cmd {
        Command::Login(args) => hosted::login_interactive(&args).await,
        Command::Logout => hosted::logout_default(),
        Command::Whoami => hosted::whoami_default(),
        Command::Synth(_) | Command::Provider(_) | Command::Secret(_) => {
            unreachable!("handled in dispatch")
        }
    }
}

#[cfg(not(feature = "hosted"))]
async fn dispatch_account(_cmd: Command) -> Result<()> {
    Err(crate::GolemError::InvalidArgument(
        "this build of golem has no hosted support (rebuild with the `hosted` feature)".into(),
    ))
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    fn parse(args: &[&str]) -> Cli {
        Cli::try_parse_from(std::iter::once("golem").chain(args.iter().copied())).unwrap()
    }

    #[test]
    fn flag_only_invocation_is_the_tui() {
        let cli = parse(&[]);
        assert_eq!(cli.command, None);
        assert!(!cli.args.hosted && !cli.args.once && cli.args.socket.is_none());
        let cli = parse(&[
            "--once", "--width", "80", "--height", "20", "--socket", "/x/s",
        ]);
        assert_eq!(cli.command, None);
        assert!(cli.args.once);
        assert_eq!((cli.args.width, cli.args.height), (80, 20));
        assert_eq!(cli.args.socket, Some(PathBuf::from("/x/s")));
    }

    #[test]
    fn workspace_flag_defaults_to_none_and_takes_a_directory() {
        assert_eq!(parse(&[]).args.workspace, None);
        assert_eq!(
            parse(&["--workspace", "/srv/proj"]).args.workspace,
            Some(PathBuf::from("/srv/proj"))
        );
    }

    #[test]
    fn hosted_flag_and_conflict_with_socket() {
        assert!(parse(&["--hosted"]).args.hosted);
        assert!(parse(&["--hosted", "--once"]).args.once);
        assert!(Cli::try_parse_from(["golem", "--hosted", "--socket", "/s"]).is_err());
    }

    #[test]
    fn login_flags() {
        let Some(Command::Login(a)) = parse(&["login"]).command else {
            panic!()
        };
        assert_eq!(
            a,
            LoginArgs {
                server: None,
                name: None,
                no_browser: false,
                force: false
            }
        );
        let Some(Command::Login(a)) = parse(&[
            "login",
            "--server",
            "http://127.0.0.1:1",
            "--name",
            "box",
            "--no-browser",
            "--force",
        ])
        .command
        else {
            panic!()
        };
        assert_eq!(a.server.as_deref(), Some("http://127.0.0.1:1"));
        assert_eq!(a.name.as_deref(), Some("box"));
        assert!(a.no_browser && a.force);
    }

    #[test]
    fn logout_and_whoami() {
        assert_eq!(parse(&["logout"]).command, Some(Command::Logout));
        assert_eq!(parse(&["whoami"]).command, Some(Command::Whoami));
        assert!(Cli::try_parse_from(["golem", "whoami", "--bogus"]).is_err());
        assert!(Cli::try_parse_from(["golem", "login", "--socket", "/s"]).is_err());
    }

    #[test]
    fn tui_flags_before_subcommand_are_accepted() {
        let cli = parse(&["--once", "logout"]);
        assert_eq!(cli.command, Some(Command::Logout));
        assert!(cli.args.once);
    }

    #[test]
    fn secret_subcommands_parse_and_never_take_a_value_argument() {
        use crate::secret_cli::SecretCommand;
        let Some(Command::Secret(a)) = parse(&[
            "secret",
            "set",
            "GITHUB_TOKEN",
            "--description",
            "GitHub token",
            "--provider",
            "synthetic",
        ])
        .command
        else {
            panic!()
        };
        assert_eq!(
            a.command,
            SecretCommand::Set {
                name: "GITHUB_TOKEN".into(),
                description: Some("GitHub token".into()),
                provider: Some("synthetic".into()),
                prompt: false
            }
        );
        let Some(Command::Secret(a)) = parse(&["secret", "set", "X", "--prompt"]).command else {
            panic!()
        };
        assert!(matches!(a.command, SecretCommand::Set { prompt: true, .. }));
        let Some(Command::Secret(a)) = parse(&["secret", "list"]).command else {
            panic!()
        };
        assert_eq!(a.command, SecretCommand::List);
        let Some(Command::Secret(a)) = parse(&["secret", "remove", "X"]).command else {
            panic!()
        };
        assert_eq!(a.command, SecretCommand::Remove { name: "X".into() });
        // A value as a second positional argument does not parse: it would show in `ps`.
        assert!(Cli::try_parse_from(["golem", "secret", "set", "X", "the-value"]).is_err());
        assert!(Cli::try_parse_from(["golem", "secret"]).is_err());
    }
}
