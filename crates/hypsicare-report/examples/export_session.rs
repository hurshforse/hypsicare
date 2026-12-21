//! Exports one recorded session (or everything) from this user's data folder, redacted for this machine.
//!
//! ```text
//! HYPSICARE_HOME=<dir> cargo run --release -p hypsicare-report --example export_session -- <dest-dir> [<session-id>]
//! ```
//!
//! Without a session id every retained session is exported. The redaction policy is the one the application
//! uses (`ExportRequest::new`): this machine's host name, user name, home directory and readable serial
//! numbers are removed on top of the pattern rules. `<dest-dir>` is created if it is missing.
#![allow(clippy::print_stdout, clippy::print_stderr)]

use hypsicare_analyze::Scope;
use hypsicare_core::{CancelToken, Paths, SessionId};
use hypsicare_report::{ExportRequest, ExportScope, export, preview};
use hypsicare_store::Store;
use std::path::PathBuf;
use std::process::ExitCode;

fn main() -> ExitCode {
    let mut args = std::env::args().skip(1);
    let Some(dest) = args.next().map(PathBuf::from) else {
        eprintln!("usage: export_session <dest-dir> [<session-id>]");
        return ExitCode::from(2);
    };
    let scope = match args.next() {
        Some(id) => match SessionId::try_from(id.clone()) {
            Ok(id) => ExportScope::of(Scope::Session { id }),
            Err(e) => {
                eprintln!("`{id}` is not a session id: {e}");
                return ExitCode::from(2);
            }
        },
        None => ExportScope::Everything,
    };
    let paths = match Paths::from_env() {
        Ok(p) => p,
        Err(e) => {
            eprintln!("cannot resolve the data folder: {e}");
            return ExitCode::FAILURE;
        }
    };
    let store = Store::at(paths.sessions_dir());
    let request = ExportRequest::new(scope);
    match preview(&store, &request) {
        Ok(p) => println!(
            "preview: {} file(s), {} bytes, {} redaction(s), {} missing-data item(s)",
            p.files.len(),
            p.estimated_bytes,
            p.redactions.total(),
            p.missing.len()
        ),
        Err(e) => {
            eprintln!("preview failed: {e}");
            return ExitCode::FAILURE;
        }
    }
    match export(&store, &request, &dest, &CancelToken::new(), &mut |_| {}) {
        Ok(r) => {
            for f in &r.files {
                println!("{:>9}  {}", f.bytes, f.path);
            }
            println!("exported {} file(s), {} bytes, to {}", r.files.len(), r.total_bytes, r.dest.display());
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("export failed: {e}");
            ExitCode::FAILURE
        }
    }
}
