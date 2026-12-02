#![forbid(unsafe_code)]
#![warn(clippy::all)]

use std::process::ExitCode;

use clap::Parser;
use agd_cli::{DaemonArgs, run_daemon};

#[derive(Debug, Parser)]
#[command(
    name = "agathodaemond",
    version,
    about = "agathodaemon Continuum daemon host"
)]
struct DaemonCli {
    #[command(flatten)]
    args: DaemonArgs,
}

#[tokio::main]
async fn main() -> ExitCode {
    let cli = DaemonCli::parse();
    match run_daemon(cli.args).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("agathodaemond: {err}");
            ExitCode::from(err.exit_status())
        }
    }
}
