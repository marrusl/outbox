//! The `outbox` binary.

use std::io;
use std::process::ExitCode;

use clap::Parser;
use outbox::cli::{Cli, run};

fn main() -> ExitCode {
    ExitCode::from(run(Cli::parse(), &mut io::stdout().lock()))
}
