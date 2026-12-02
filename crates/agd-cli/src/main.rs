#![forbid(unsafe_code)]
#![warn(clippy::all)]

use std::process::ExitCode;

use clap::Parser;
use agd_cli::{Cli, dispatch};

#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();
    match dispatch(cli).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("agd: {err}");
            ExitCode::from(err.exit_status())
        }
    }
}
