//! `hypsicared`: the Hypsicare background recorder. See `hypsicared --help`.

use std::process::ExitCode;

fn main() -> ExitCode {
    hypsicare_recorder::cli::main_with_args(std::env::args_os().skip(1).collect())
}
