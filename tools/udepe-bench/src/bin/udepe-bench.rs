//! UDP echo upstream and load generator.

use std::process::ExitCode;

use udepe_bench::cli::{self, EntryPoint};

fn main() -> ExitCode {
    cli::run(EntryPoint::Bench)
}
