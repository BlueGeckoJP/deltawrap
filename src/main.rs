mod apply;
mod baseline;
mod bwrap;
mod diff;
mod launch;
mod overlay;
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
    /// List differences between SRC and the sandbox view of a state
    Diff(diff::Args),
    /// Write the changes of a state back to SRC
    Apply(apply::Args),
}

fn main() -> ExitCode {
    let result = match Cli::parse().command {
        Command::Launch(args) => launch::run(args),
        Command::Diff(args) => diff::run(args),
        Command::Apply(args) => apply::run(args),
    };
    result.unwrap_or_else(|e| {
        eprintln!("deltawrap: {e}");
        ExitCode::FAILURE
    })
}
