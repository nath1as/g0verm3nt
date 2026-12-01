//! `golem secret set|list|remove`: the secrets golem's commands may use but the mind never
//! sees (docs/specs/GOLEM-PERMISSIONS.md section 5), from scripts. The value for `set` is read
//! from standard input, never from an argument: a value on the command line would sit in the
//! process list and the shell history. Nothing here prints a value.

use std::io::{self, BufRead as _, Read as _, Write as _};

use agd_permissions::Dirs;
use agd_permissions::secrets::{SecretStore, valid_name};
use agd_proto::{PROVIDER_IDS, Secret};
use clap::{Args, Subcommand};
use zeroize::Zeroize as _;

use crate::tty::{NoEchoGuard, is_stdin_tty};
use crate::{GolemError, Result};

/// Longest value read from standard input (a sanity bound).
const MAX_VALUE_BYTES: u64 = 64 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Args)]
pub struct SecretArgs {
    #[command(subcommand)]
    pub command: SecretCommand,
}

#[derive(Debug, Clone, PartialEq, Eq, Subcommand)]
pub enum SecretCommand {
    /// Store a secret, its value read from standard input.
    Set {
        /// The secret's name (an environment-variable name, for example GITHUB_TOKEN).
        name: String,
        /// What it is for (shown by `golem secret list` and offered to the mind).
        #[arg(long, value_name = "TEXT")]
        description: Option<String>,
        /// Also offer it to a local daemon as this provider's API key.
        #[arg(long, value_name = "ID")]
        provider: Option<String>,
        /// Ask for the value on the terminal, without echo (stdin must otherwise be a pipe).
        #[arg(long)]
        prompt: bool,
    },
    /// List the secrets: names and descriptions only.
    List,
    /// Remove a secret.
    Remove {
        /// The secret's name.
        name: String,
    },
}

/// A name is checked without echoing it: the argument may be a value typed in the wrong place.
fn check_name(name: &str) -> Result<()> {
    if valid_name(name) {
        Ok(())
    } else {
        Err(GolemError::InvalidArgument(
            "a secret's name is letters, digits and _, not starting with a digit (like an \
             environment variable)"
                .into(),
        ))
    }
}

/// Reads the value for `golem secret set`. Refuses a terminal on standard input unless
/// `prompt`, in which case it asks on stderr and reads without echo.
pub fn read_value(
    name: &str,
    prompt: bool,
    stdin_is_tty: bool,
    reader: &mut dyn io::BufRead,
    no_echo: impl FnOnce() -> io::Result<Option<NoEchoGuard>>,
) -> Result<Secret> {
    if stdin_is_tty && !prompt {
        return Err(GolemError::InvalidArgument(
            "refusing to read a secret from a terminal, where it would be echoed; \
             pipe it in (`... | golem secret set <NAME>`) or pass --prompt"
                .into(),
        ));
    }
    let mut text = String::new();
    if prompt && stdin_is_tty {
        let guard = no_echo().map_err(GolemError::Io)?;
        eprint!("Value of {name}: ");
        let _ = io::stderr().flush();
        let read = reader.take(MAX_VALUE_BYTES).read_line(&mut text);
        drop(guard);
        eprintln!();
        read?;
    } else {
        reader.take(MAX_VALUE_BYTES).read_to_string(&mut text)?;
    }
    let trimmed = text.trim().to_string();
    text.zeroize();
    if trimmed.is_empty() {
        return Err(GolemError::InvalidArgument("no value was given".into()));
    }
    Ok(Secret::new(trimmed))
}

/// Runs one subcommand against the secrets file under `dirs`, writing result lines to `out`.
/// `value` is the secret for `set`.
pub fn run_command(
    dirs: &Dirs,
    command: &SecretCommand,
    value: Option<Secret>,
    out: &mut dyn io::Write,
) -> Result<()> {
    let mut store = SecretStore::load(&dirs.secrets_path())
        .map_err(|e| GolemError::InvalidArgument(e.to_string()))?;
    match command {
        SecretCommand::List => {
            let list = store.list();
            if list.is_empty() {
                writeln!(out, "no secrets stored (golem secret set NAME)")?;
            }
            for s in list {
                let mut line = s.name.clone();
                if !s.description.is_empty() {
                    line.push_str(&format!("  {}", s.description));
                }
                if let Some(p) = &s.provider {
                    line.push_str(&format!("  [key for {p}]"));
                }
                writeln!(out, "{line}")?;
            }
        }
        SecretCommand::Remove { name } => {
            check_name(name)?;
            if store
                .remove(name)
                .map_err(|e| GolemError::InvalidArgument(e.to_string()))?
            {
                writeln!(out, "{name}: removed")?;
            } else {
                return Err(GolemError::InvalidArgument(format!(
                    "no secret named {name}"
                )));
            }
        }
        SecretCommand::Set {
            name,
            description,
            provider,
            ..
        } => {
            check_name(name)?;
            if let Some(p) = provider
                && !PROVIDER_IDS.contains(&p.as_str())
            {
                return Err(GolemError::InvalidArgument(format!(
                    "unknown provider (known: {})",
                    PROVIDER_IDS.join(", ")
                )));
            }
            let value =
                value.ok_or_else(|| GolemError::InvalidArgument("no value was given".into()))?;
            store
                .add(
                    name,
                    value.expose(),
                    description.as_deref().unwrap_or("").trim(),
                    provider.as_deref(),
                )
                .map_err(|e| {
                    GolemError::InvalidArgument(e.to_string().replace(value.expose(), "<redacted>"))
                })?;
            writeln!(out, "{name}: stored")?;
        }
    }
    Ok(())
}

/// `golem secret ...`.
pub fn run(args: SecretArgs) -> Result<()> {
    let dirs = Dirs::from_env().ok_or_else(|| {
        GolemError::InvalidArgument("cannot determine golem's directories (no HOME)".into())
    })?;
    // Read the value before touching anything so a refused terminal fails fast.
    let value = match &args.command {
        SecretCommand::Set { name, prompt, .. } => {
            check_name(name)?;
            let stdin = io::stdin();
            let mut lock = stdin.lock();
            Some(read_value(
                name,
                *prompt,
                is_stdin_tty(),
                &mut lock,
                || NoEchoGuard::acquire_stdin().map(Some),
            )?)
        }
        _ => None,
    };
    run_command(&dirs, &args.command, value, &mut io::stdout())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt as _;

    const VALUE: &str = "zq81-plainkey-not-a-known-prefix-77aa";

    fn no_echo() -> io::Result<Option<NoEchoGuard>> {
        Ok(None)
    }

    fn dirs() -> (tempfile::TempDir, Dirs) {
        let tmp = tempfile::tempdir().unwrap();
        let dirs = Dirs::new(
            tmp.path().join("config/golem"),
            tmp.path().join("state/golem"),
            tmp.path().join("data/golem"),
        );
        (tmp, dirs)
    }

    #[test]
    fn a_terminal_on_stdin_is_refused_without_prompt() {
        let mut empty = io::Cursor::new(Vec::new());
        let err = read_value("TOKEN", false, true, &mut empty, no_echo)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("--prompt") && err.contains("terminal"),
            "{err}"
        );
    }

    #[test]
    fn piped_stdin_is_read_and_trimmed_and_prompt_reads_one_line() {
        let mut piped = io::Cursor::new(format!("  {VALUE}\n").into_bytes());
        assert_eq!(
            read_value("T", false, false, &mut piped, no_echo)
                .unwrap()
                .expose(),
            VALUE
        );
        let mut tty = io::Cursor::new(format!("{VALUE}\nsecond\n").into_bytes());
        assert_eq!(
            read_value("T", true, true, &mut tty, no_echo)
                .unwrap()
                .expose(),
            VALUE
        );
        let mut empty = io::Cursor::new(b"\n".to_vec());
        assert!(read_value("T", false, false, &mut empty, no_echo).is_err());
    }

    #[test]
    fn set_list_remove_and_nothing_prints_the_value() {
        let (_tmp, dirs) = dirs();
        let mut out = Vec::new();
        run_command(
            &dirs,
            &SecretCommand::Set {
                name: "GITHUB_TOKEN".into(),
                description: Some("GitHub token for gh".into()),
                provider: None,
                prompt: false,
            },
            Some(Secret::new(VALUE)),
            &mut out,
        )
        .unwrap();
        run_command(
            &dirs,
            &SecretCommand::Set {
                name: "SYN".into(),
                description: None,
                provider: Some("synthetic".into()),
                prompt: false,
            },
            Some(Secret::new("syn-1234567890")),
            &mut out,
        )
        .unwrap();
        run_command(&dirs, &SecretCommand::List, None, &mut out).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("GITHUB_TOKEN: stored"), "{text}");
        assert!(text.contains("GITHUB_TOKEN  GitHub token for gh"), "{text}");
        assert!(text.contains("SYN  [key for synthetic]"), "{text}");
        assert!(!text.contains(VALUE) && !text.contains("syn-1234567890"));
        // The file is private and holds the value (it is the secrets file).
        let path = dirs.secrets_path();
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert!(std::fs::read_to_string(&path).unwrap().contains(VALUE));
        // The engine sees it (same file): a local daemon would get the provider key.
        let store = SecretStore::load(&path).unwrap();
        assert_eq!(
            store.provider_key("synthetic").unwrap().expose(),
            "syn-1234567890"
        );
        let mut out = Vec::new();
        run_command(
            &dirs,
            &SecretCommand::Remove {
                name: "GITHUB_TOKEN".into(),
            },
            None,
            &mut out,
        )
        .unwrap();
        assert_eq!(String::from_utf8(out).unwrap(), "GITHUB_TOKEN: removed\n");
        let err = run_command(
            &dirs,
            &SecretCommand::Remove {
                name: "GITHUB_TOKEN".into(),
            },
            None,
            &mut Vec::new(),
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("no secret named"), "{err}");
    }

    #[test]
    fn bad_names_and_providers_are_refused_without_echo() {
        let (_tmp, dirs) = dirs();
        for name in [
            VALUE.to_string(),
            "9X".to_string(),
            "A-B".to_string(),
            String::new(),
        ] {
            let err = run_command(
                &dirs,
                &SecretCommand::Set {
                    name: name.clone(),
                    description: None,
                    provider: None,
                    prompt: false,
                },
                Some(Secret::new(VALUE)),
                &mut Vec::new(),
            )
            .unwrap_err()
            .to_string();
            assert!(!err.contains(VALUE) || name.is_empty(), "{err}");
        }
        let err = run_command(
            &dirs,
            &SecretCommand::Set {
                name: "OK_NAME".into(),
                description: None,
                provider: Some(VALUE.into()),
                prompt: false,
            },
            Some(Secret::new(VALUE)),
            &mut Vec::new(),
        )
        .unwrap_err()
        .to_string();
        assert!(
            !err.contains(VALUE) && err.contains("unknown provider"),
            "{err}"
        );
        // A value that is too short to scrub is refused, without repeating it.
        let err = run_command(
            &dirs,
            &SecretCommand::Set {
                name: "SHORT".into(),
                description: None,
                provider: None,
                prompt: false,
            },
            Some(Secret::new("ab")),
            &mut Vec::new(),
        )
        .unwrap_err()
        .to_string();
        assert!(!err.contains("\"ab\""), "{err}");
        assert!(!dirs.secrets_path().exists());
    }

    #[test]
    fn a_broken_secrets_file_is_an_error_never_an_empty_store() {
        let (_tmp, dirs) = dirs();
        std::fs::create_dir_all(&dirs.config).unwrap();
        std::fs::write(dirs.secrets_path(), "secrets = [broken").unwrap();
        let err = run_command(&dirs, &SecretCommand::List, None, &mut Vec::new()).unwrap_err();
        assert!(err.to_string().contains("secrets.toml") || !err.to_string().is_empty());
    }
}
