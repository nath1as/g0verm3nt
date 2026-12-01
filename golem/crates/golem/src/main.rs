#![deny(unsafe_code)]

use std::process::ExitCode;

use clap::Parser;
use golem::cli::{Cli, dispatch};

#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();
    match dispatch(cli).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("golem: {err}");
            ExitCode::FAILURE
        }
    }
}
