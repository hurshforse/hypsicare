//! The `hypsicared` command line.

use crate::client::{ClientError, DaemonProbe, RecorderClient, probe_with_timeout};
use crate::config::{CollectorKind, Settings, parse_severity};
use crate::error::RecorderError;
use crate::once::run_once;
use crate::recorder::{Recorder, RecorderOptions, system_is_stopping};
use crate::session::EventSourceSpec;
use crate::signals::SignalWatcher;
use crate::spawn::{SpawnOptions, SpawnOutcome, spawn_detached};
use hypsicare_core::{EndReason, Paths, SysRoot};
use std::ffi::OsString;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::{Duration, Instant};

const HELP: &str = "\
hypsicared - the Hypsicare background recorder

USAGE:
    hypsicared [run] [OPTIONS]    run the recorder in the foreground (default)
    hypsicared status [--json]    show the state of a running recorder
    hypsicared stop               end the session cleanly and stop a running recorder

OPTIONS (run):
        --detach              start in the background (own session, output to the state log) and return
        --config PATH         read settings from this TOML file (default: the [recorder] table of <config dir>/config.toml)
        --interval DUR        sampling interval, 250ms..10s (`500ms`, `2s`, or a number of milliseconds)
        --checkpoint SECS     durable checkpoint period in seconds (default 5)
        --collectors LIST     comma-separated: cpu,memory,hwmon,disk,net,gpu,process
        --event-severity S    record events at least this severe (default notice); tagged events always pass
        --no-events           do not follow journald or the kernel log
        --no-services         do not track service state changes
        --no-inventory        do not take inventory snapshots
        --net-monitor         also run the network monitor (passive unless --net-probes)
        --net-probes          let the network monitor probe the gateway and the DNS resolver
        --no-record           start idle: wait for a StartRecording request
        --once                take one sample batch and one inventory, write a session and exit
        --sysroot PATH        read /proc, /sys, /etc from this directory instead of / (testing)
    -V, --version             print the version
    -h, --help                print this text

Exit codes (run): 0 stopped as asked, 1 failed, 2 usage error, 3 another recorder is running, 4 stopped with problems.

Environment: HYPSICARE_HOME relocates every directory (used by tests); otherwise XDG locations apply.
";

/// Which subcommand.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Command {
    /// Run the recorder.
    Run,
    /// Print the status of a running recorder.
    Status {
        /// Print JSON.
        json: bool,
    },
    /// Stop a running recorder.
    Stop,
    /// Print the version.
    Version,
    /// Print the help text.
    Help,
}

/// A parsed command line.
#[derive(Debug, Clone, PartialEq)]
pub struct Cli {
    /// Subcommand.
    pub command: Command,
    /// `--detach`.
    pub detach: bool,
    /// Internal: set by [`spawn_detached`]; the child calls `setsid` first.
    pub daemonized: bool,
    /// `--once`.
    pub once: bool,
    /// `--no-record`.
    pub no_record: bool,
    /// `--config`.
    pub config: Option<PathBuf>,
    /// `--sysroot`.
    pub sysroot: Option<PathBuf>,
    /// `--no-events`.
    pub no_events: bool,
    /// `--no-services`.
    pub no_services: bool,
    /// `--no-inventory`.
    pub no_inventory: bool,
    /// Overrides applied on top of the file settings.
    pub overrides: Overrides,
    /// Arguments forwarded to the child by `--detach`.
    pub forward: Vec<String>,
}

/// Settings given on the command line.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Overrides {
    /// `--interval`.
    pub interval_ms: Option<u64>,
    /// `--checkpoint`.
    pub checkpoint_secs: Option<u64>,
    /// `--collectors`.
    pub collectors: Option<Vec<CollectorKind>>,
    /// `--event-severity`.
    pub event_severity: Option<hypsicare_core::Severity>,
    /// `--net-monitor`.
    pub net_monitor: bool,
    /// `--net-probes`.
    pub net_probes: bool,
}

/// Parses `500ms`, `2s`, `0.5s` or a bare number of milliseconds.
///
/// # Errors
/// A description of what is wrong with `s`.
pub fn parse_duration_ms(s: &str) -> Result<u64, String> {
    let t = s.trim();
    let (num, mult) = if let Some(v) = t.strip_suffix("ms") {
        (v, 1.0)
    } else if let Some(v) = t.strip_suffix('s') {
        (v, 1000.0)
    } else {
        (t, 1.0)
    };
    let v: f64 = num.trim().parse().map_err(|_| format!("`{s}` is not a duration (use 500ms, 2s or milliseconds)"))?;
    if !v.is_finite() || v < 0.0 || v * mult > 1.0e9 {
        return Err(format!("`{s}` is out of range"));
    }
    Ok((v * mult).round() as u64)
}

impl Cli {
    /// Parses the arguments after the program name.
    ///
    /// # Errors
    /// A message for the user; the caller prints it with the usage hint.
    pub fn parse<I: IntoIterator<Item = String>>(args: I) -> Result<Self, String> {
        let mut it = args.into_iter().peekable();
        let mut cli = Self {
            command: Command::Run,
            detach: false,
            daemonized: false,
            once: false,
            no_record: false,
            config: None,
            sysroot: None,
            no_events: false,
            no_services: false,
            no_inventory: false,
            overrides: Overrides::default(),
            forward: Vec::new(),
        };
        match it.peek().map(String::as_str) {
            Some("run") => {
                it.next();
            }
            Some("status") => {
                it.next();
                cli.command = Command::Status { json: false };
            }
            Some("stop") => {
                it.next();
                cli.command = Command::Stop;
            }
            _ => {}
        }
        while let Some(a) = it.next() {
            let mut value = |name: &str| it.next().ok_or_else(|| format!("{name} needs a value"));
            match a.as_str() {
                "-h" | "--help" => cli.command = Command::Help,
                "-V" | "--version" => cli.command = Command::Version,
                "--json" => match &mut cli.command {
                    Command::Status { json } => *json = true,
                    _ => return Err("--json only applies to `status`".into()),
                },
                "--detach" => cli.detach = true,
                "--daemonized" => cli.daemonized = true,
                "--once" => cli.once = true,
                "--no-record" => {
                    cli.no_record = true;
                    cli.forward.push(a);
                }
                "--no-events" => {
                    cli.no_events = true;
                    cli.forward.push(a);
                }
                "--no-services" => {
                    cli.no_services = true;
                    cli.forward.push(a);
                }
                "--no-inventory" => {
                    cli.no_inventory = true;
                    cli.forward.push(a);
                }
                "--net-monitor" => {
                    cli.overrides.net_monitor = true;
                    cli.forward.push(a);
                }
                "--net-probes" => {
                    cli.overrides.net_monitor = true;
                    cli.overrides.net_probes = true;
                    cli.forward.push(a);
                }
                "--config" => {
                    let v = value("--config")?;
                    cli.config = Some(PathBuf::from(&v));
                    cli.forward.extend([a, v]);
                }
                "--sysroot" => {
                    let v = value("--sysroot")?;
                    cli.sysroot = Some(PathBuf::from(&v));
                    cli.forward.extend([a, v]);
                }
                "--interval" => {
                    let v = value("--interval")?;
                    cli.overrides.interval_ms = Some(parse_duration_ms(&v)?);
                    cli.forward.extend([a, v]);
                }
                "--checkpoint" => {
                    let v = value("--checkpoint")?;
                    cli.overrides.checkpoint_secs =
                        Some(v.parse().map_err(|_| format!("`{v}` is not a number of seconds"))?);
                    cli.forward.extend([a, v]);
                }
                "--collectors" => {
                    let v = value("--collectors")?;
                    let mut list = Vec::new();
                    for n in v.split(',').filter(|s| !s.trim().is_empty()) {
                        list.push(CollectorKind::parse(n).ok_or_else(|| format!("unknown collector `{n}`"))?);
                    }
                    cli.overrides.collectors = Some(list);
                    cli.forward.extend([a, v]);
                }
                "--event-severity" => {
                    let v = value("--event-severity")?;
                    cli.overrides.event_severity =
                        Some(parse_severity(&v).ok_or_else(|| format!("unknown severity `{v}`"))?);
                    cli.forward.extend([a, v]);
                }
                other => return Err(format!("unknown argument `{other}`")),
            }
        }
        Ok(cli)
    }

    /// Settings from the file (if any) with the command-line overrides on top.
    ///
    /// # Errors
    /// [`RecorderError::Config`].
    pub fn settings(&self, paths: &Paths) -> Result<Settings, RecorderError> {
        let mut s = match &self.config {
            Some(p) => Settings::load(p)?,
            None => {
                // The shared `config.toml`: only its `[recorder]` table is ours.
                let default = paths.config_dir().join("config.toml");
                if default.is_file() { Settings::load_shared(&default)? } else { Settings::default() }
            }
        };
        let o = &self.overrides;
        if let Some(v) = o.interval_ms {
            s.recorder.metrics_interval_ms = v;
        }
        if let Some(v) = o.checkpoint_secs {
            s.recorder.checkpoint_interval_secs = v;
        }
        if let Some(v) = &o.collectors {
            s.collectors.clone_from(v);
        }
        if let Some(v) = o.event_severity {
            s.event_min_severity = v;
        }
        s.net_monitor |= o.net_monitor;
        s.net_monitor_probes |= o.net_probes;
        if self.no_events {
            s.recorder.record_events = false;
        }
        if self.no_services {
            s.service_poll_secs = 0;
        }
        if self.no_inventory {
            s.inventory_check_secs = 0;
        }
        s.validate().map_err(RecorderError::Config)?;
        Ok(s)
    }

    fn options(&self, paths: Paths) -> Result<RecorderOptions, RecorderError> {
        let settings = self.settings(&paths)?;
        let mut o = RecorderOptions::new(paths);
        o.settings = settings;
        o.start_recording = !self.no_record;
        if let Some(r) = &self.sysroot {
            o.sys_root = SysRoot::new(r);
        }
        if self.no_events || !o.settings.recorder.record_events {
            o.event_sources = EventSourceSpec::None;
        }
        if self.no_services || o.settings.service_poll_secs == 0 {
            o.services = crate::recorder::ServiceSpec::None;
        }
        if self.no_inventory {
            o.inventory = crate::recorder::InventorySpec::None;
        }
        Ok(o)
    }
}

/// Exit code of `hypsicared run` when it stopped as asked but the session did not close cleanly.
const EXIT_STOPPED_WITH_PROBLEMS: u8 = 4;

fn fail(msg: &str, code: u8) -> ExitCode {
    eprintln!("hypsicared: {msg}");
    ExitCode::from(code)
}

/// Entry point of the binary.
#[must_use]
pub fn main_with_args(args: Vec<OsString>) -> ExitCode {
    let args: Vec<String> = match args.into_iter().map(OsString::into_string).collect() {
        Ok(a) => a,
        Err(_) => return fail("arguments must be valid UTF-8", 2),
    };
    let cli = match Cli::parse(args) {
        Ok(c) => c,
        Err(e) => return fail(&format!("{e}\nTry `hypsicared --help`."), 2),
    };
    match cli.command {
        Command::Version => {
            println!("hypsicared {}", env!("CARGO_PKG_VERSION"));
            ExitCode::SUCCESS
        }
        Command::Help => {
            print!("{HELP}");
            ExitCode::SUCCESS
        }
        Command::Status { json } => cmd_status(json),
        Command::Stop => cmd_stop(),
        Command::Run => cmd_run(&cli),
    }
}

fn paths_or_exit() -> Result<Paths, ExitCode> {
    Paths::from_env().map_err(|e| fail(&e.to_string(), 2))
}

fn cmd_status(json: bool) -> ExitCode {
    let paths = match paths_or_exit() {
        Ok(p) => p,
        Err(c) => return c,
    };
    match probe_with_timeout(&paths, Duration::from_secs(3)) {
        DaemonProbe::Running(s) => {
            if json {
                match serde_json::to_string_pretty(&*s) {
                    Ok(t) => println!("{t}"),
                    Err(e) => return fail(&e.to_string(), 1),
                }
            } else {
                println!("hypsicared {} (pid {}) is {:?}", s.version, s.pid, s.state);
                if let Some(sess) = &s.session {
                    println!(
                        "session {}: {} bytes, {} checkpoint(s), mode {:?}",
                        sess.id.as_str(),
                        sess.session_bytes.value().map_or_else(|| "?".to_string(), |v| v.to_string()),
                        sess.checkpoints.value().map_or_else(|| "?".to_string(), |v| v.to_string()),
                        sess.writer_mode
                    );
                    for d in &sess.degradations {
                        println!("  degraded: {d}");
                    }
                }
                if let Some(p) = &s.previous_session {
                    println!(
                        "previous session {} has no end marker (this alone does not mean the system crashed)",
                        p.id.as_str()
                    );
                }
                println!(
                    "recorder overhead: cpu {:?}, rss {:?}, write {:?} B/s",
                    s.overhead.cpu_percent.value(),
                    s.overhead.rss_bytes.value(),
                    s.overhead.bytes_per_sec.value()
                );
            }
            ExitCode::SUCCESS
        }
        DaemonProbe::NotRunning => {
            println!("hypsicared is not running");
            ExitCode::from(1)
        }
        DaemonProbe::Unresponsive { pid, reason } => {
            println!("hypsicared holds the lock (pid {pid:?}) but does not answer: {reason}");
            ExitCode::from(3)
        }
    }
}

fn cmd_stop() -> ExitCode {
    let paths = match paths_or_exit() {
        Ok(p) => p,
        Err(c) => return c,
    };
    match RecorderClient::connect_paths(&paths) {
        Ok(mut c) => {
            if let Err(e) = c.shutdown() {
                return fail(&e.to_string(), 1);
            }
        }
        Err(ClientError::NotRunning(_)) => {
            println!("hypsicared is not running");
            return ExitCode::SUCCESS;
        }
        Err(e) => return fail(&e.to_string(), 1),
    }
    let deadline = Instant::now() + Duration::from_secs(20);
    while Instant::now() < deadline {
        if matches!(probe_with_timeout(&paths, Duration::from_millis(300)), DaemonProbe::NotRunning) {
            println!("hypsicared stopped");
            return ExitCode::SUCCESS;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    fail("the recorder was asked to stop but is still running", 1)
}

fn cmd_run(cli: &Cli) -> ExitCode {
    let paths = match paths_or_exit() {
        Ok(p) => p,
        Err(c) => return c,
    };
    if cli.detach {
        let opts = SpawnOptions { extra_args: cli.forward.clone(), ..SpawnOptions::default() };
        return match spawn_detached(&paths, &opts) {
            Ok(SpawnOutcome::AlreadyRunning) => {
                println!("hypsicared is already running");
                ExitCode::SUCCESS
            }
            Ok(SpawnOutcome::Started { pid, log }) => {
                println!("hypsicared started (pid {pid}); log: {}", log.display());
                ExitCode::SUCCESS
            }
            Err(e) => fail(&e.to_string(), 1),
        };
    }
    if cli.daemonized {
        // Own session: no controlling terminal, not in the caller's process group. Fails (harmlessly) if
        // this process is already a group leader.
        let _ = rustix::process::setsid();
    }
    // the process table is read through files that stay open
    hypsicare_collect::raise_open_file_limit();
    crate::logging::init(tracing::Level::INFO);
    let opts = match cli.options(paths) {
        Ok(o) => o,
        Err(e) => return fail(&e.to_string(), 2),
    };
    if cli.once {
        return match run_once(&opts) {
            Ok(r) => {
                match serde_json::to_string_pretty(&r) {
                    Ok(t) => println!("{t}"),
                    Err(e) => return fail(&e.to_string(), 1),
                }
                if r.clean_end && !r.collectors.is_empty() { ExitCode::SUCCESS } else { ExitCode::from(1) }
            }
            Err(e) => fail(&e.to_string(), 1),
        };
    }
    let signals = match SignalWatcher::install() {
        Ok(s) => s,
        Err(e) => return fail(&format!("cannot install signal handlers: {e}"), 1),
    };
    let runner = std::sync::Arc::clone(&opts.runner);
    let rec = match Recorder::start(opts) {
        Ok(r) => r,
        Err(e @ RecorderError::AlreadyRunning { .. }) => return fail(&e.to_string(), 3),
        Err(e) => return fail(&e.to_string(), 1),
    };
    tracing::info!(version = env!("CARGO_PKG_VERSION"), pid = std::process::id(), "recorder started");
    let reason = loop {
        if let Some(r) = rec.shutdown_requested() {
            break r;
        }
        if let Some(sig) = signals.received() {
            let r = if system_is_stopping(runner.as_ref()) { EndReason::Shutdown } else { EndReason::Signal };
            tracing::info!(signal = sig, ?r, "termination signal received");
            rec.request_shutdown(r);
            break r;
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let report = rec.stop(reason);
    tracing::info!(?report, "recorder stopped");
    if report.problems.is_empty() {
        ExitCode::SUCCESS
    } else {
        // A distinct code: a supervisor must not restart a recorder that was asked to stop.
        for p in &report.problems {
            eprintln!("hypsicared: {p}");
        }
        ExitCode::from(EXIT_STOPPED_WITH_PROBLEMS)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_default_settings_file_is_the_recorder_table_of_config_toml() {
        let d = tempfile::tempdir().unwrap();
        let paths = Paths::under(d.path());
        paths.ensure_dirs().unwrap();
        std::fs::write(paths.config_dir().join("config.toml"), "theme = \"dark\"\n[recorder]\ninterval_ms = 600\n")
            .unwrap();
        // A stray recorder.toml (the old name) is not read.
        std::fs::write(paths.config_dir().join("recorder.toml"), "interval_ms = 900\n").unwrap();
        let cli = Cli::parse(Vec::<String>::new()).unwrap();
        assert_eq!(cli.settings(&paths).unwrap().recorder.metrics_interval_ms, 600);
    }

    fn parse(a: &[&str]) -> Result<Cli, String> {
        Cli::parse(a.iter().map(|s| (*s).to_string()))
    }

    #[test]
    fn durations() {
        assert_eq!(parse_duration_ms("500ms"), Ok(500));
        assert_eq!(parse_duration_ms("2s"), Ok(2000));
        assert_eq!(parse_duration_ms("0.25s"), Ok(250));
        assert_eq!(parse_duration_ms("750"), Ok(750));
        assert!(parse_duration_ms("fast").is_err());
        assert!(parse_duration_ms("-1s").is_err());
        assert!(parse_duration_ms("1e30s").is_err());
    }

    #[test]
    fn subcommands_and_flags() {
        assert_eq!(parse(&[]).unwrap().command, Command::Run);
        assert_eq!(parse(&["status", "--json"]).unwrap().command, Command::Status { json: true });
        assert_eq!(parse(&["stop"]).unwrap().command, Command::Stop);
        assert_eq!(parse(&["--version"]).unwrap().command, Command::Version);
        let c = parse(&[
            "run",
            "--detach",
            "--interval",
            "500ms",
            "--no-events",
            "--config",
            "/x.toml",
            "--collectors",
            "cpu,memory",
        ])
        .unwrap();
        assert!(c.detach && c.no_events);
        assert_eq!(c.overrides.interval_ms, Some(500));
        assert_eq!(c.overrides.collectors, Some(vec![CollectorKind::Cpu, CollectorKind::Memory]));
        assert_eq!(c.config, Some(PathBuf::from("/x.toml")));
        assert!(!c.forward.iter().any(|a| a == "--detach"), "--detach is not forwarded to the child");
        assert!(c.forward.iter().any(|a| a == "--no-events"));
    }

    #[test]
    fn bad_input_is_an_error_not_a_panic() {
        assert!(parse(&["--interval"]).is_err());
        assert!(parse(&["--interval", "x"]).is_err());
        assert!(parse(&["--collectors", "cpu,gpux"]).is_err());
        assert!(parse(&["--frobnicate"]).is_err());
        assert!(parse(&["run", "--json"]).is_err());
    }

    #[test]
    fn overrides_win_over_the_file() {
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("c.toml");
        std::fs::write(&f, "interval_ms = 2000\ncheckpoint_secs = 9\n").unwrap();
        let c =
            parse(&["--config", f.to_str().unwrap(), "--interval", "500ms", "--no-events", "--no-services"]).unwrap();
        let s = c.settings(&Paths::under(d.path())).unwrap();
        assert_eq!(s.recorder.metrics_interval_ms, 500);
        assert_eq!(s.recorder.checkpoint_interval_secs, 9);
        assert!(!s.recorder.record_events);
        assert_eq!(s.service_poll_secs, 0);
        assert!(parse(&["--config", "/nonexistent/x.toml"]).unwrap().settings(&Paths::under(d.path())).is_err());
        assert!(parse(&["--interval", "10"]).unwrap().settings(&Paths::under(d.path())).is_err());
    }

    #[test]
    fn severity_override() {
        let c = parse(&["--event-severity", "warning"]).unwrap();
        assert_eq!(c.overrides.event_severity, Some(hypsicare_core::Severity::Warning));
    }
}
