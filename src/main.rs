mod apply;
mod baseline;
mod bwrap;
mod diff;
mod launch;
mod list;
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
    /// List states
    #[command(visible_alias = "ls")]
    List(list::Args),
    /// List differences between SRC and the sandbox view of a state
    Diff(diff::Args),
    /// Write the changes of a state back to SRC
    Apply(apply::Args),
}

fn main() -> ExitCode {
    let result = match Cli::parse().command {
        Command::Launch(args) => launch::run(args),
        Command::List(args) => list::run(args),
        Command::Diff(args) => diff::run(args),
        Command::Apply(args) => apply::run(args),
    };
    result.unwrap_or_else(|e| {
        eprintln!("deltawrap: {e}");
        ExitCode::FAILURE
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_parses_list_alias_flags_and_conflicts() {
        for args in [
            ["deltawrap", "list"].as_slice(),
            ["deltawrap", "ls"].as_slice(),
            ["deltawrap", "list", "--active", "-v", "--src", "/tmp", "--color=always"].as_slice(),
            ["deltawrap", "ls", "--verbose", "--json", "--color"].as_slice(),
            ["deltawrap", "list", "-q", "--active"].as_slice(),
        ] {
            assert!(
                Cli::try_parse_from(args).is_ok(),
                "expected valid args: {args:?}"
            );
        }

        for bad in [
            ["deltawrap", "list", "-q", "-v"].as_slice(),
            ["deltawrap", "list", "-q", "--json"].as_slice(),
        ] {
            assert!(
                Cli::try_parse_from(bad).is_err(),
                "expected conflict error: {bad:?}"
            );
        }
    }
}
