//! `golem provider set|list|remove`: provider keys from scripts (docs/specs/PROVIDERS.md
//! section 4). The key for `set` is read from standard input, never from an argument: a key
//! on the command line would sit in the process list and the shell history.

use std::io::{self, BufRead as _, Read as _, Write as _};
use std::path::{Path, PathBuf};

use agd_client::{Client, Transport, UnixClient};
use agd_proto::{CAPABILITY_PROVIDERS, ClientInfo, PROVIDER_IDS, ProviderStatus, Secret};
use clap::{Args, Subcommand};
use zeroize::Zeroize as _;

use crate::tty::{NoEchoGuard, is_stdin_tty};
use crate::{GolemError, Result, Target, default_socket_path, select_target};

/// Longest key read from standard input (a sanity bound).
const MAX_KEY_BYTES: u64 = 8 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Args)]
pub struct ProviderArgs {
    #[command(subcommand)]
    pub command: ProviderCommand,
    /// Path to the `agathodaemond` Unix domain socket.
    #[arg(long, value_name = "PATH", global = true)]
    pub socket: Option<PathBuf>,
    /// Use the hosted mind (credentials stored by `golem login`).
    #[arg(long, global = true, conflicts_with = "socket")]
    pub hosted: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Subcommand)]
pub enum ProviderCommand {
    /// Store a provider's API key, read from standard input.
    Set {
        /// Provider id: anthropic, openai, gemini or synthetic.
        name: String,
        /// Ask for the key on the terminal, without echo (stdin must otherwise be a pipe).
        #[arg(long)]
        prompt: bool,
    },
    /// List the providers and where each key comes from.
    List,
    /// Remove a provider's stored key (a key in config.toml or the environment stays).
    Remove {
        /// Provider id.
        name: String,
    },
}

fn check_name(name: &str) -> Result<()> {
    if PROVIDER_IDS.contains(&name) {
        Ok(())
    } else {
        // The argument is not echoed: it may be a key typed in the wrong place.
        Err(GolemError::InvalidArgument(format!(
            "unknown provider (known: {})",
            PROVIDER_IDS.join(", ")
        )))
    }
}

/// Read the key for `golem provider set`. Refuses a terminal on standard input unless
/// `prompt`, in which case it asks on stderr and reads without echo. `stdin_is_tty` and
/// `reader` are parameters so tests can drive both paths.
pub fn read_key(
    name: &str,
    prompt: bool,
    stdin_is_tty: bool,
    reader: &mut dyn io::BufRead,
    no_echo: impl FnOnce() -> io::Result<Option<NoEchoGuard>>,
) -> Result<Secret> {
    if stdin_is_tty && !prompt {
        return Err(GolemError::InvalidArgument(
            "refusing to read a key from a terminal, where it would be echoed; \
             pipe it in (`... | golem provider set <name>`) or pass --prompt"
                .into(),
        ));
    }
    let mut text = String::new();
    if prompt && stdin_is_tty {
        let guard = no_echo().map_err(GolemError::Io)?;
        eprint!("API key for {name}: ");
        let _ = io::stderr().flush();
        let read = reader.take(MAX_KEY_BYTES).read_line(&mut text);
        drop(guard);
        eprintln!();
        read?;
    } else {
        reader.take(MAX_KEY_BYTES).read_to_string(&mut text)?;
    }
    let trimmed = text.trim().to_string();
    text.zeroize();
    if trimmed.is_empty() {
        return Err(GolemError::InvalidArgument("no key was given".into()));
    }
    Ok(Secret::new(trimmed))
}

fn require_capability(welcome: &agd_client::Welcome) -> Result<()> {
    if welcome
        .capabilities
        .iter()
        .any(|c| c == CAPABILITY_PROVIDERS)
    {
        Ok(())
    } else {
        Err(GolemError::InvalidArgument(format!(
            "this daemon does not support provider keys (missing capability '{CAPABILITY_PROVIDERS}')"
        )))
    }
}

fn format_provider(p: &ProviderStatus) -> String {
    let state = match (&p.source, p.configured) {
        (Some(source), true) => format!("key from {source}"),
        _ => "no key".to_string(),
    };
    match &p.default_model {
        Some(model) => format!("{}: {state} (default model {model})", p.id),
        None => format!("{}: {state}", p.id),
    }
}

/// Run one subcommand over a connected client and write its result lines to `out`.
/// `secret` is the key for `set`.
pub async fn run_command<T: Transport>(
    client: &mut Client<T>,
    command: &ProviderCommand,
    secret: Option<Secret>,
    out: &mut dyn io::Write,
) -> Result<()> {
    match command {
        ProviderCommand::List => {
            let providers = client
                .provider_list()
                .await
                .map_err(crate::map_client_error)?;
            for p in &providers {
                writeln!(out, "{}", format_provider(p))?;
            }
        }
        ProviderCommand::Remove { name } => {
            let detail = client
                .provider_clear(name.clone())
                .await
                .map_err(crate::map_client_error)?;
            writeln!(out, "{name}: {detail}")?;
        }
        ProviderCommand::Set { name, .. } => {
            let secret =
                secret.ok_or_else(|| GolemError::InvalidArgument("no key was given".into()))?;
            let key_text = secret.expose().to_string();
            let result = client.provider_set_credential(name.clone(), secret).await;
            let detail = match result {
                Ok(detail) => detail,
                Err(err) => {
                    let text = crate::remote_text(&err).replace(&key_text, "<redacted>");
                    return Err(GolemError::DaemonReturned(text));
                }
            };
            writeln!(out, "{name}: {}", detail.replace(&key_text, "<redacted>"))?;
        }
    }
    Ok(())
}

/// `golem provider ...` against the local socket or the hosted mind.
pub async fn run(args: ProviderArgs) -> Result<()> {
    match &args.command {
        ProviderCommand::Set { name, .. } | ProviderCommand::Remove { name } => check_name(name)?,
        ProviderCommand::List => {}
    }
    // Read the key before connecting so a refused terminal fails fast and without side effects.
    let secret = match &args.command {
        ProviderCommand::Set { name, prompt } => {
            let stdin = io::stdin();
            let mut lock = stdin.lock();
            Some(read_key(name, *prompt, is_stdin_tty(), &mut lock, || {
                NoEchoGuard::acquire_stdin().map(Some)
            })?)
        }
        _ => None,
    };
    let default_socket = default_socket_path();
    let auto = args.socket.is_none() && !args.hosted;
    let socket_exists = auto && default_socket.exists();
    let has_credentials = auto && !socket_exists && crate::stored_credentials_present()?;
    match select_target(
        args.socket.as_deref(),
        args.hosted,
        &default_socket,
        socket_exists,
        has_credentials,
    ) {
        Target::Local(socket) | Target::NothingAvailable(socket) => {
            run_local(&socket, &args.command, secret).await
        }
        Target::Hosted => run_hosted(&args.command, secret).await,
    }
}

async fn run_local(socket: &Path, command: &ProviderCommand, secret: Option<Secret>) -> Result<()> {
    let (mut client, welcome) =
        UnixClient::connect_unix(socket, ClientInfo::new("golem", env!("CARGO_PKG_VERSION")))
            .await
            .map_err(|e| crate::map_connect_error(socket, e))?;
    require_capability(&welcome)?;
    run_command(&mut client, command, secret, &mut io::stdout()).await
}

#[cfg(feature = "hosted")]
async fn run_hosted(command: &ProviderCommand, secret: Option<Secret>) -> Result<()> {
    crate::hosted::provider_command(command, secret).await
}

#[cfg(not(feature = "hosted"))]
async fn run_hosted(_command: &ProviderCommand, _secret: Option<Secret>) -> Result<()> {
    Err(GolemError::InvalidArgument(
        "this build of golem has no hosted support (rebuild with the `hosted` feature)".into(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use agd_client::MockTransport;
    use agd_proto::{Request, Response};

    const KEY: &str = "zq81-plainkey-not-a-known-prefix-77aa";

    fn no_echo() -> io::Result<Option<NoEchoGuard>> {
        Ok(None)
    }

    #[test]
    fn a_terminal_on_stdin_is_refused_without_prompt_and_the_refusal_names_no_key() {
        let mut empty = io::Cursor::new(Vec::new());
        let err = read_key("synthetic", false, true, &mut empty, no_echo).unwrap_err();
        let text = err.to_string();
        assert!(
            text.contains("--prompt") && text.contains("terminal"),
            "{text}"
        );
    }

    #[test]
    fn piped_stdin_is_read_and_trimmed_and_prompt_reads_one_line() {
        let mut piped = io::Cursor::new(format!("  {KEY}\n").into_bytes());
        let secret = read_key("synthetic", false, false, &mut piped, no_echo).unwrap();
        assert_eq!(secret.expose(), KEY);

        let mut tty = io::Cursor::new(format!("{KEY}\nsecond line ignored\n").into_bytes());
        let secret = read_key("synthetic", true, true, &mut tty, no_echo).unwrap();
        assert_eq!(secret.expose(), KEY);

        let mut empty = io::Cursor::new(b"\n".to_vec());
        assert!(read_key("synthetic", false, false, &mut empty, no_echo).is_err());
    }

    #[test]
    fn unknown_provider_names_are_refused_without_echo() {
        let err = check_name(KEY).unwrap_err().to_string();
        assert!(!err.contains(KEY), "{err}");
        assert!(check_name("synthetic").is_ok());
    }

    #[tokio::test]
    async fn set_list_remove_talk_to_the_daemon_and_print_one_line_each() {
        let mut mock = MockTransport::new();
        mock.push_response(Response::Ack {
            accepted: true,
            detail: Some("key accepted, using synthetic:syn:small:text".into()),
        });
        mock.push_response(Response::ProviderList {
            providers: vec![
                ProviderStatus {
                    id: "synthetic".into(),
                    configured: true,
                    source: Some("vault".into()),
                    default_model: Some("synthetic:syn:small:text".into()),
                },
                ProviderStatus {
                    id: "openai".into(),
                    configured: false,
                    source: None,
                    default_model: None,
                },
            ],
        });
        mock.push_response(Response::Ack {
            accepted: true,
            detail: Some("vault entry removed; no key remains".into()),
        });
        let mut client = Client::new(mock);
        let mut out = Vec::new();
        run_command(
            &mut client,
            &ProviderCommand::Set {
                name: "synthetic".into(),
                prompt: false,
            },
            Some(Secret::new(KEY)),
            &mut out,
        )
        .await
        .unwrap();
        run_command(&mut client, &ProviderCommand::List, None, &mut out)
            .await
            .unwrap();
        run_command(
            &mut client,
            &ProviderCommand::Remove {
                name: "synthetic".into(),
            },
            None,
            &mut out,
        )
        .await
        .unwrap();
        let text = String::from_utf8(out).unwrap();
        assert_eq!(
            text,
            "synthetic: key accepted, using synthetic:syn:small:text\n\
             synthetic: key from vault (default model synthetic:syn:small:text)\n\
             openai: no key\n\
             synthetic: vault entry removed; no key remains\n"
        );
        let sent = client.transport().requests();
        assert!(
            matches!(sent[0], Request::ProviderSetCredential { provider, secret } if provider == "synthetic" && secret.expose() == KEY)
        );
        assert!(!text.contains(KEY));
    }

    #[tokio::test]
    async fn a_refusal_from_the_daemon_is_an_error_that_never_contains_the_key() {
        let mut mock = MockTransport::new();
        mock.push_response(Response::Error {
            code: "invalid_credential".into(),
            message: format!("synthetic rejected the key {KEY}"),
        });
        let mut client = Client::new(mock);
        let err = run_command(
            &mut client,
            &ProviderCommand::Set {
                name: "synthetic".into(),
                prompt: false,
            },
            Some(Secret::new(KEY)),
            &mut Vec::new(),
        )
        .await
        .unwrap_err();
        let text = err.to_string();
        assert!(text.contains("rejected") && !text.contains(KEY), "{text}");
    }
}
