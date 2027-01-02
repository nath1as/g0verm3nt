//! Hosted mode: `golem login` / `logout` / `whoami` and the TUI session over a WebSocket.
//!
//! Tokens never reach any output: [`HostedError`] and [`Credentials`] are secret-free in
//! `Display`/`Debug`, and nothing here prints a token field.

use std::io::Write;
use std::path::Path;

use agd_client::hosted::{
    Credentials, HostedError, PollTiming, connect_hosted, poll_device_login_with,
    resolve_server_url, start_device_login, validate_server_url,
};
use agd_proto::ClientInfo;

use crate::cli::LoginArgs;
use crate::{
    ConnectFailure, GolemError, Result, TuiArgs, conn_info, drive, frame_size, one_shot,
    render_once_with, write_text_to_stdout,
};

/// One-line, human text for a hosted-access failure. `server` is the base URL in use.
pub fn hosted_error_message(err: &HostedError, server: &str) -> String {
    match err {
        HostedError::NoTenant => {
            format!("no hosted mind on this account yet: redeem an invite at {server}/dashboard")
        }
        HostedError::HostingUnavailable => "hosting is not live yet".into(),
        HostedError::TenantSuspended => "your hosted mind is suspended".into(),
        HostedError::InvalidToken => {
            "this device was revoked or the login expired: run `golem login`".into()
        }
        other => other.to_string(),
    }
}

/// Whether the session loop should keep retrying (with backoff) after `err`.
/// Permanent conditions (`InvalidToken`, `NoTenant`, `TenantSuspended`, bad URLs or
/// credentials) stop; `HostingUnavailable` and network-ish failures keep retrying.
pub fn hosted_error_retryable(err: &HostedError) -> bool {
    match err {
        HostedError::HostingUnavailable
        | HostedError::Http(_)
        | HostedError::WebSocket(_)
        | HostedError::WsRejected(_)
        | HostedError::Io(_)
        | HostedError::Client(_) => true,
        HostedError::Unexpected { status, .. } => *status >= 500 || *status == 429,
        _ => false,
    }
}

/// A failed hosted reconnect, as seen by the session loop.
#[derive(Debug)]
pub struct HostedFailure {
    pub error: HostedError,
    pub server: String,
}

impl ConnectFailure for HostedFailure {
    fn retryable(&self) -> bool {
        hosted_error_retryable(&self.error)
    }
    fn message(&self) -> Option<String> {
        Some(hosted_error_message(&self.error, &self.server))
    }
}

fn to_golem(err: &HostedError, server: &str) -> GolemError {
    GolemError::Hosted(hosted_error_message(err, server))
}

fn info() -> ClientInfo {
    ClientInfo::new("golem", env!("CARGO_PKG_VERSION"))
}

fn default_path() -> Result<std::path::PathBuf> {
    Credentials::default_path().map_err(|e| to_golem(&e, ""))
}

/// Whether credentials are stored (and readable) at the default path.
pub fn credentials_present() -> Result<bool> {
    Ok(Credentials::load_from(&default_path()?)
        .map_err(|e| to_golem(&e, ""))?
        .is_some())
}

// ------------------------------------------------------------------------- session

/// Run the TUI against the hosted mind (credentials from the default path).
pub async fn run_hosted(args: &TuiArgs) -> Result<()> {
    let creds = Credentials::load_from(&default_path()?)
        .map_err(|e| to_golem(&e, ""))?
        .ok_or_else(|| GolemError::Hosted("not logged in: run `golem login`".into()))?;
    run_hosted_with(args, creds).await
}

/// Render one frame from the hosted mind and return it (the `--once` path).
pub async fn hosted_once_frame(creds: &Credentials, width: u16, height: u16) -> Result<String> {
    let (mut client, welcome) = connect_hosted(creds, info())
        .await
        .map_err(|e| to_golem(&e, &creds.server_url))?;
    render_once_with(
        &mut client,
        Some(welcome.capabilities),
        conn_info("hosted".into(), "hosted", None),
        width,
        height,
    )
    .await
}

pub async fn run_hosted_with(args: &TuiArgs, creds: Credentials) -> Result<()> {
    if one_shot(args) {
        let (width, height) = frame_size(args);
        let frame = hosted_once_frame(&creds, width, height).await?;
        return write_text_to_stdout(&frame);
    }
    let (client, welcome) = connect_hosted(&creds, info())
        .await
        .map_err(|e| to_golem(&e, &creds.server_url))?;
    let reconnect_creds = creds.clone();
    drive(
        client,
        welcome,
        args,
        conn_info("hosted".into(), "hosted", Some(args)),
        true,
        move || {
            let creds = reconnect_creds.clone();
            async move {
                connect_hosted(&creds, info())
                    .await
                    .map(|(client, _welcome)| client)
                    .map_err(|error| HostedFailure {
                        error,
                        server: creds.server_url.clone(),
                    })
            }
        },
    )
    .await
}

/// `golem provider ...` against the hosted mind.
pub async fn provider_command(
    command: &crate::provider_cli::ProviderCommand,
    secret: Option<agd_proto::Secret>,
) -> Result<()> {
    let creds = Credentials::load_from(&default_path()?)
        .map_err(|e| to_golem(&e, ""))?
        .ok_or_else(|| GolemError::Hosted("not logged in: run `golem login`".into()))?;
    let (mut client, welcome) = connect_hosted(&creds, info())
        .await
        .map_err(|e| to_golem(&e, &creds.server_url))?;
    if !welcome
        .capabilities
        .iter()
        .any(|c| c == agd_proto::CAPABILITY_PROVIDERS)
    {
        return Err(GolemError::InvalidArgument(
            "this daemon does not support provider keys (missing capability 'providers')".into(),
        ));
    }
    crate::provider_cli::run_command(&mut client, command, secret, &mut std::io::stdout()).await
}

// ------------------------------------------------------------------------- account commands

/// Strip control characters from server-supplied text before printing it.
fn plain(s: &str) -> String {
    s.chars().filter(|c| !c.is_control()).collect()
}

fn default_device_name() -> String {
    let host = std::fs::read_to_string("/proc/sys/kernel/hostname")
        .ok()
        .map(|h| plain(h.trim()))
        .filter(|h| !h.is_empty())
        .unwrap_or_else(|| "unknown host".into());
    format!("golem on {host}")
}

/// Try to open `url` with `xdg-open`; failures are ignored and it never blocks.
fn xdg_open(url: &str) {
    // Only ever hand a well-formed https (or loopback http) URL to the opener.
    if validate_server_url(url).is_err() {
        return;
    }
    if let Ok(mut child) = std::process::Command::new("xdg-open")
        .arg(url)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
    {
        std::thread::spawn(move || {
            let _ = child.wait();
        });
    }
}

/// The device login flow. `open_browser` is called with the verification URL when given.
pub async fn login(
    args: &LoginArgs,
    env_server: Option<&str>,
    creds_path: &Path,
    timing: PollTiming,
    out: &mut dyn Write,
    open_browser: Option<&dyn Fn(&str)>,
) -> Result<()> {
    let existing = Credentials::load_from(creds_path);
    if !args.force {
        match &existing {
            Ok(Some(c)) => {
                writeln!(
                    out,
                    "already logged in as device {} on {}; run `golem login --force` to replace it",
                    plain(&c.device_id),
                    plain(&c.server_url)
                )?;
                return Ok(());
            }
            Err(e) => return Err(to_golem(e, "")),
            Ok(None) => {}
        }
    }
    let server =
        resolve_server_url(args.server.as_deref().or(env_server)).map_err(|e| to_golem(&e, ""))?;
    let name = args.name.clone().unwrap_or_else(default_device_name);
    let auth = start_device_login(&server, &name)
        .await
        .map_err(|e| to_golem(&e, &server))?;

    let complete = plain(&auth.verification_uri_complete);
    writeln!(
        out,
        "To log in, open this page in a browser:\n\n    {complete}\n"
    )?;
    writeln!(
        out,
        "and confirm that it shows the code:\n\n    {}\n",
        plain(&auth.user_code)
    )?;
    writeln!(
        out,
        "(or go to {} and enter the code). Waiting for approval, Ctrl-C to cancel...",
        plain(&auth.verification_uri)
    )?;
    out.flush()?;
    if let Some(open) = open_browser {
        open(&complete);
    }

    let grant = poll_device_login_with(&server, &auth, timing)
        .await
        .map_err(|e| to_golem(&e, &server))?;
    let creds = Credentials::new(server, grant);
    creds.save_to(creds_path).map_err(|e| to_golem(&e, ""))?;
    writeln!(out, "logged in as device {}", plain(&creds.device_id))?;
    Ok(())
}

/// `golem login`: default paths, `$GOLEM_SERVER`, browser, Ctrl-C.
pub async fn login_interactive(args: &LoginArgs) -> Result<()> {
    let path = default_path()?;
    let env_server = std::env::var("GOLEM_SERVER").ok();
    let mut out = std::io::stdout();
    let opener: &dyn Fn(&str) = &xdg_open;
    let flow = login(
        args,
        env_server.as_deref(),
        &path,
        PollTiming::default(),
        &mut out,
        (!args.no_browser).then_some(opener),
    );
    tokio::select! {
        r = flow => r,
        _ = tokio::signal::ctrl_c() => {
            println!("\nlogin cancelled");
            Ok(())
        }
    }
}

pub fn logout(path: &Path, out: &mut dyn Write) -> Result<()> {
    if Credentials::delete_at(path).map_err(|e| to_golem(&e, ""))? {
        writeln!(out, "logged out: local credentials deleted")?;
    } else {
        writeln!(out, "not logged in: no local credentials found")?;
    }
    writeln!(
        out,
        "note: this only removes the credentials on this machine; to revoke the device, use the dashboard"
    )?;
    Ok(())
}

pub fn logout_default() -> Result<()> {
    logout(&default_path()?, &mut std::io::stdout())
}

pub fn whoami(path: &Path, out: &mut dyn Write) -> Result<()> {
    match Credentials::load_from(path).map_err(|e| to_golem(&e, ""))? {
        Some(c) => writeln!(
            out,
            "server: {}\ndevice: {}",
            plain(&c.server_url),
            plain(&c.device_id)
        )?,
        None => writeln!(out, "not logged in")?,
    }
    Ok(())
}

pub fn whoami_default() -> Result<()> {
    whoami(&default_path()?, &mut std::io::stdout())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn messages() {
        let m = |e: HostedError| hosted_error_message(&e, "https://s.example");
        assert_eq!(
            m(HostedError::NoTenant),
            "no hosted mind on this account yet: redeem an invite at https://s.example/dashboard"
        );
        assert_eq!(
            m(HostedError::HostingUnavailable),
            "hosting is not live yet"
        );
        assert_eq!(
            m(HostedError::TenantSuspended),
            "your hosted mind is suspended"
        );
        assert_eq!(
            m(HostedError::InvalidToken),
            "this device was revoked or the login expired: run `golem login`"
        );
        assert!(m(HostedError::Http("boom".into())).contains("boom"));
    }

    #[test]
    fn retry_decisions() {
        use HostedError as H;
        for stop in [
            H::InvalidToken,
            H::NoTenant,
            H::TenantSuspended,
            H::InsecureUrl("x".into()),
            H::Unexpected {
                status: 400,
                error: None,
            },
        ] {
            assert!(!hosted_error_retryable(&stop), "{stop:?}");
        }
        for keep in [
            H::HostingUnavailable,
            H::Http("x".into()),
            H::WebSocket("x".into()),
            H::WsRejected(502),
            H::Unexpected {
                status: 500,
                error: None,
            },
        ] {
            assert!(hosted_error_retryable(&keep), "{keep:?}");
        }
    }
}
