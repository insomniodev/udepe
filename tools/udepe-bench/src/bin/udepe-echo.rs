//! Compatibility entry point for the UDP echo upstream.

use std::process::ExitCode;

use udepe_bench::cli::{self, EntryPoint};

fn main() -> ExitCode {
    cli::run(EntryPoint::Echo)
}
