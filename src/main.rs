mod bwrap;
mod launch;
mod paths;
mod state;

use std::process::ExitCode;

use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(
    version,
    about = "Run an AI harness in bubblewrap with a directory mounted as an overlay"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Run COMMAND in a bwrap sandbox with SRC mounted as an overlay
    Launch(launch::Args),
}

fn main() -> ExitCode {
    let result = match Cli::parse().command {
        Command::Launch(args) => launch::run(args),
    };
    result.unwrap_or_else(|e| {
        eprintln!("deltawrap: {e}");
        ExitCode::FAILURE
    })
}
