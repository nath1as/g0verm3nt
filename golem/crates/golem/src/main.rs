#![deny(unsafe_code)]

use std::process::ExitCode;

use clap::Parser;
use golem::{TuiArgs, run};

/// golem: terminal UI for agathodaemon.
#[derive(Debug, Parser)]
#[command(name = "golem", version, about = "golem terminal UI for agathodaemon")]
struct Cli {
    #[command(flatten)]
    args: TuiArgs,
}

#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();
    match run(cli.args).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("golem: {err}");
            ExitCode::FAILURE
        }
    }
}
