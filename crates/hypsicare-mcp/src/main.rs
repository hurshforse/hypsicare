//! `hypsicare-mcp` binary entry point. See [`hypsicare_mcp::cli`] for the commands.

#![forbid(unsafe_code)]

use hypsicare_mcp::cli::{CliError, Io, run};

fn main() -> Result<(), CliError> {
    let io = Io {
        stdin: Box::new(std::io::BufReader::new(std::io::stdin())),
        stdout: Box::new(std::io::stdout()),
        stderr: Box::new(std::io::stderr()),
    };
    run(std::env::args().skip(1).collect(), io)
}
