//! `hypsicare-helper` binary entry point: harden, build the real [`Runtime`], run one invocation, print one JSON document.

#![forbid(unsafe_code)]

use std::io::Write;
use std::process::ExitCode;

use hypsicare_helper::args::Class;
use hypsicare_helper::audit::{SyslogAudit, invoking_uid};
use hypsicare_helper::exec::ProcessExecutor;
use hypsicare_helper::harden::harden_process;
use hypsicare_helper::plan::SystemTools;
use hypsicare_helper::probe::HostProbe;
use hypsicare_helper::{Runtime, run};

fn main() -> ExitCode {
    for w in harden_process() {
        eprintln!("hypsicare-helper: warning: {w}");
    }
    // The installed name decides which verbs this executable may run. /proc/self/exe is kernel-provided and
    // cannot be spoofed through argv[0]; an unreadable or unexpected name fails closed.
    let allowed = std::env::current_exe()
        .ok()
        .and_then(|p| p.file_name().and_then(|n| n.to_str().map(str::to_string)))
        .map_or(hypsicare_helper::args::Allowed::Nothing, |n| Class::from_exe_name(&n));
    let probe = HostProbe::system();
    let tools = SystemTools::system();
    let exec = ProcessExecutor;
    let audit = SyslogAudit;
    let rt = Runtime {
        euid: rustix::process::geteuid().as_raw(),
        allowed,
        invoking_uid: invoking_uid(std::env::var_os("PKEXEC_UID").as_deref()),
        probe: &probe,
        tools: &tools,
        exec: &exec,
        audit: &audit,
    };
    let outcome = run(&rt, std::env::args_os().skip(1));
    let mut stdout = std::io::stdout().lock();
    // A closed stdout leaves nothing to report to; the exit code still tells the story.
    let _ = writeln!(stdout, "{}", outcome.json);
    let _ = stdout.flush();
    if let Some(d) = outcome.diagnostic {
        eprintln!("hypsicare-helper: {d}");
    }
    ExitCode::from(outcome.exit_code)
}
