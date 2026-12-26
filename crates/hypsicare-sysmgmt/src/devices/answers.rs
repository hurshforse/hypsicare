//! One question to the package manager for everybody who asks.
//!
//! What updates the repositories offer is the same answer for every package and every part of the program, and
//! `dnf check-update` spends more than a second of processor time on it. [`PackageAnswers`] sits in front of a
//! [`CommandRunner`]: it lets everything through, except that such a list is asked for once, handed to everybody
//! who asked meanwhile, and remembered. It is forgotten after [`KEEP_ANSWER`], as soon as the package databases on
//! disk change, and on [`PackageAnswers::forget`] (the Refresh button).

use hypsicare_core::{CancelToken, CommandOutput, CommandRunner, CommandSpec, ExitInfo, Missing};
use parking_lot::{Condvar, Mutex};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

/// How long a list of updates is used: it comes from metadata cached on disk, which is itself hours old.
pub const KEEP_ANSWER: Duration = Duration::from_secs(30 * 60);
/// How long a failure is used: enough that one page with many packages does not repeat it for each of them.
pub const KEEP_FAILURE: Duration = Duration::from_secs(60);
/// How often a caller that waits for somebody else's question looks at its own cancel token.
const WAIT_STEP: Duration = Duration::from_millis(50);

/// What changes on disk when packages are installed and, for apt and pacman, when their metadata is refreshed. A
/// refresh by dnf is only noticed after [`KEEP_ANSWER`].
const PACKAGE_DATABASES: [&str; 6] = [
    "/usr/lib/sysimage/rpm/rpmdb.sqlite",
    "/var/lib/rpm/rpmdb.sqlite",
    "/var/lib/dpkg/status",
    "/var/lib/apt/lists",
    "/var/lib/pacman/local",
    "/var/lib/pacman/sync",
];

type Outcome = Result<CommandOutput, Missing>;

struct Answer {
    outcome: Outcome,
    at: Instant,
    /// Modification times of the watched files before the question was asked.
    databases: Vec<Option<SystemTime>>,
}

#[derive(Default)]
struct State {
    answers: HashMap<Vec<String>, Answer>,
    asking: HashSet<Vec<String>>,
    /// Counts [`PackageAnswers::forget`]: an answer to a question from before it is not kept.
    generation: u64,
}

/// A [`CommandRunner`] that asks for the list of available updates once (see the module text).
pub struct PackageAnswers {
    inner: Arc<dyn CommandRunner>,
    watched: Vec<PathBuf>,
    keep: Duration,
    state: Mutex<State>,
    answered: Condvar,
}

/// Whether `spec` is one of the questions worth remembering. Everything else, such as who owns a file or which
/// version is installed, is cheap and passed on every time.
fn is_update_query(spec: &CommandSpec) -> bool {
    let args: Vec<&str> = spec.args.iter().map(String::as_str).collect();
    matches!(
        (spec.program.as_str(), args.as_slice()),
        ("dnf", ["--quiet", "--cacheonly", "check-update"]) | ("pacman", ["-Qu"]) | ("apt-cache", ["policy", "--", _])
    )
}

/// How long the `outcome` of `program` may be used. `None` when whoever asked gave up: that says nothing to others.
/// A run that was cut off counts as a failure, so that one page does not wait for it again with every package.
fn lifetime(program: &str, outcome: &Outcome, keep: Duration) -> Option<Duration> {
    let answered = match outcome {
        Err(_) => false,
        Ok(o) if o.cancelled => return None,
        Ok(o) if o.timed_out || o.stdout_truncated || o.output_incomplete => false,
        Ok(o) => match (program, o.exit.code) {
            (_, Some(0)) | ("dnf", Some(100)) => true,
            // pacman has nothing to list
            ("pacman", Some(1)) => o.stdout.is_empty() && o.stderr.is_empty(),
            _ => false,
        },
    };
    Some(if answered { keep } else { KEEP_FAILURE.min(keep) })
}

impl PackageAnswers {
    /// Remembers the answers `inner` gives.
    #[must_use]
    pub fn new(inner: Arc<dyn CommandRunner>) -> Self {
        Self::with(inner, KEEP_ANSWER, PACKAGE_DATABASES.iter().map(PathBuf::from).collect())
    }

    fn with(inner: Arc<dyn CommandRunner>, keep: Duration, watched: Vec<PathBuf>) -> Self {
        Self { inner, watched, keep, state: Mutex::new(State::default()), answered: Condvar::new() }
    }

    /// Forgets every answer, so that the next question is really asked. Also covers a question that is being
    /// asked right now: whoever asked it gets its answer, later callers a new one.
    pub fn forget(&self) {
        let mut s = self.state.lock();
        s.generation += 1;
        s.answers.clear();
    }

    fn databases(&self) -> Vec<Option<SystemTime>> {
        self.watched.iter().map(|p| std::fs::metadata(p).and_then(|m| m.modified()).ok()).collect()
    }
}

/// Ends the question also when the runner panics: nobody may wait for an answer that never comes.
struct Asking<'a> {
    owner: &'a PackageAnswers,
    key: Vec<String>,
}

impl Drop for Asking<'_> {
    fn drop(&mut self) {
        self.owner.state.lock().asking.remove(&self.key);
        self.owner.answered.notify_all();
    }
}

impl CommandRunner for PackageAnswers {
    fn run(&self, spec: &CommandSpec) -> Outcome {
        if !is_update_query(spec) {
            return self.inner.run(spec);
        }
        let key = spec.argv();
        let start = Instant::now();
        let databases = self.databases();
        let mut s = self.state.lock();
        loop {
            if let Some(a) = s.answers.get(&key)
                && a.databases == databases
                && lifetime(&spec.program, &a.outcome, self.keep).is_some_and(|l| a.at.elapsed() < l)
            {
                return a.outcome.clone();
            }
            if !s.asking.contains(&key) {
                break;
            }
            let cancelled = spec.cancel.as_ref().is_some_and(CancelToken::is_cancelled);
            if cancelled || start.elapsed() >= spec.timeout {
                return Ok(not_waited_for(cancelled, start.elapsed()));
            }
            self.answered.wait_for(&mut s, WAIT_STEP);
        }
        s.asking.insert(key.clone());
        let generation = s.generation;
        drop(s);
        let asking = Asking { owner: self, key };
        let outcome = self.inner.run(spec);
        if lifetime(&spec.program, &outcome, self.keep).is_some() {
            let mut s = self.state.lock();
            if s.generation == generation {
                let answer = Answer { outcome: outcome.clone(), at: Instant::now(), databases };
                s.answers.insert(asking.key.clone(), answer);
            }
        }
        outcome
    }
}

/// What a caller gets that stopped waiting: the same as if its own command had been killed.
fn not_waited_for(cancelled: bool, duration: Duration) -> CommandOutput {
    CommandOutput {
        exit: ExitInfo { code: None, signal: None },
        stdout: Vec::new(),
        stderr: Vec::new(),
        stdout_truncated: false,
        stderr_truncated: false,
        output_incomplete: true,
        timed_out: !cancelled,
        cancelled,
        duration,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::devices::{PackageManager, UpdateStatus, package_versions};
    use hypsicare_core::ScriptedCommandRunner;
    use std::sync::atomic::{AtomicUsize, Ordering};

    const DNF: [&str; 3] = ["--quiet", "--cacheonly", "check-update"];

    fn dnf() -> CommandSpec {
        CommandSpec::new("dnf", DNF)
    }

    fn output(code: Option<i32>, stdout: &str) -> CommandOutput {
        let base = not_waited_for(false, Duration::ZERO);
        CommandOutput {
            exit: ExitInfo { code, signal: None },
            stdout: stdout.into(),
            output_incomplete: false,
            timed_out: false,
            ..base
        }
    }

    /// Counts its runs, takes `takes` for each and answers with what `answer` makes of the run's number.
    struct Slow<F> {
        runs: AtomicUsize,
        takes: Duration,
        answer: F,
    }

    impl<F: Fn(usize) -> Outcome + Send + Sync> CommandRunner for Slow<F> {
        fn run(&self, spec: &CommandSpec) -> Outcome {
            let n = self.runs.fetch_add(1, Ordering::SeqCst);
            let end = Instant::now() + self.takes;
            while Instant::now() < end {
                if spec.cancel.as_ref().is_some_and(CancelToken::is_cancelled) {
                    return Ok(CommandOutput { cancelled: true, ..output(None, "") });
                }
                std::thread::sleep(Duration::from_millis(2));
            }
            (self.answer)(n)
        }
    }

    fn slow<F: Fn(usize) -> Outcome + Send + Sync + 'static>(ms: u64, answer: F) -> (Arc<Slow<F>>, PackageAnswers) {
        let r = Arc::new(Slow { runs: AtomicUsize::new(0), takes: Duration::from_millis(ms), answer });
        let runner: Arc<dyn CommandRunner> = r.clone();
        (r, PackageAnswers::with(runner, KEEP_ANSWER, Vec::new()))
    }

    #[test]
    fn many_packages_are_one_question() {
        let r = Arc::new(ScriptedCommandRunner::new());
        r.exit("dnf", &DNF, 100, "a.x86_64 2-1 updates\nb.noarch 3-1 updates\n", "");
        for p in ["a", "b", "c"] {
            r.ok("rpm", &["-q", "--queryformat", "%{VERSION}-%{RELEASE}\\n", "--", p], "1-1\n");
        }
        let runner: Arc<dyn CommandRunner> = r.clone();
        let answers = PackageAnswers::with(runner, KEEP_ANSWER, Vec::new());
        let ask = |p: &str| package_versions(&answers, PackageManager::Rpm, p).update.into_value();
        assert_eq!(ask("a"), Some(UpdateStatus::Available { version: "2-1".into() }));
        assert_eq!(ask("b"), Some(UpdateStatus::Available { version: "3-1".into() }));
        assert_eq!(ask("c"), Some(UpdateStatus::UpToDate));
        assert_eq!(ask("a"), Some(UpdateStatus::Available { version: "2-1".into() }));
        let runs = |program: &str| r.calls().iter().filter(|c| c[0] == program).count();
        assert_eq!(runs("dnf"), 1, "one question for all packages");
        assert_eq!(runs("rpm"), 4, "the installed version is read every time");
        answers.forget();
        assert_eq!(ask("a"), Some(UpdateStatus::Available { version: "2-1".into() }));
        assert_eq!(runs("dnf"), 2, "Refresh asks again");
    }

    #[test]
    fn callers_at_the_same_time_share_one_run() {
        let (r, answers) = slow(100, |_| Ok(output(Some(100), "a.x86_64 2-1 updates\n")));
        std::thread::scope(|s| {
            let all: Vec<_> = (0..6).map(|_| s.spawn(|| answers.run(&dnf()))).collect();
            for h in all {
                assert_eq!(h.join().expect("no panic").expect("an answer").exit.code, Some(100));
            }
        });
        assert_eq!(r.runs.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_waiting_caller_keeps_its_own_cancel_token_and_time_limit() {
        let (r, answers) = slow(600, |_| Ok(output(Some(0), "")));
        std::thread::scope(|s| {
            let first = s.spawn(|| answers.run(&dnf()));
            while r.runs.load(Ordering::SeqCst) == 0 {
                std::thread::yield_now();
            }
            let cancel = CancelToken::new();
            cancel.cancel();
            assert!(answers.run(&dnf().with_cancel(cancel)).expect("an outcome").cancelled);
            assert!(answers.run(&dnf().timeout(Duration::from_millis(60))).expect("an outcome").timed_out);
            assert!(!first.is_finished(), "neither waited for the run of the first");
            assert!(first.join().expect("no panic").expect("an answer").success());
        });
        assert_eq!(r.runs.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_cancelled_question_is_asked_again_by_whoever_waits() {
        let (r, answers) = slow(200, |_| Ok(output(Some(0), "")));
        std::thread::scope(|s| {
            let cancel = CancelToken::new();
            let spec = dnf().with_cancel(cancel.clone());
            let answers = &answers;
            let first = s.spawn(move || answers.run(&spec));
            while r.runs.load(Ordering::SeqCst) == 0 {
                std::thread::yield_now();
            }
            let second = s.spawn(move || answers.run(&dnf()));
            std::thread::sleep(Duration::from_millis(30));
            cancel.cancel();
            assert!(first.join().expect("no panic").expect("an outcome").cancelled);
            assert!(second.join().expect("no panic").expect("an answer").success());
        });
        assert_eq!(r.runs.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn answers_are_kept_and_failures_only_for_a_short_time() {
        let kept = |program: &str, o: CommandOutput| lifetime(program, &Ok(o), KEEP_ANSWER);
        for (program, code, text) in
            [("dnf", 0, ""), ("dnf", 100, "a.x86_64 1 r\n"), ("pacman", 1, ""), ("apt-cache", 0, "a:\n")]
        {
            assert_eq!(kept(program, output(Some(code), text)), Some(KEEP_ANSWER), "{program} {code}");
        }
        for failed in [
            CommandOutput { timed_out: true, ..output(None, "") },
            CommandOutput { stdout_truncated: true, ..output(Some(100), "a.x86_64 1 r\n") },
            CommandOutput { output_incomplete: true, ..output(Some(0), "") },
            CommandOutput { stderr: b"no cache".to_vec(), ..output(Some(1), "") },
            output(Some(1), ""),
        ] {
            assert_eq!(kept("dnf", failed.clone()), Some(KEEP_FAILURE), "{failed:?}");
        }
        let failed = CommandOutput { stderr: b"no database".to_vec(), ..output(Some(1), "") };
        assert_eq!(kept("pacman", failed), Some(KEEP_FAILURE));
        assert_eq!(lifetime("dnf", &Err(Missing::service_absent("dnf")), KEEP_ANSWER), Some(KEEP_FAILURE));
        assert_eq!(kept("dnf", CommandOutput { cancelled: true, ..output(None, "") }), None);
    }

    #[test]
    fn a_package_manager_that_hangs_is_waited_for_once_and_never_reads_as_up_to_date() {
        let (r, answers) = slow(0, |_| Ok(CommandOutput { timed_out: true, ..output(None, "") }));
        for p in ["a", "b", "c"] {
            assert!(package_versions(&answers, PackageManager::Rpm, p).update.is_unavailable());
        }
        let rpm_runs = 3;
        assert_eq!(r.runs.load(Ordering::SeqCst) - rpm_runs, 1);
    }

    #[test]
    fn an_answer_ends_with_its_time_and_with_a_change_of_the_databases() {
        let r = Arc::new(ScriptedCommandRunner::new());
        r.exit("dnf", &DNF, 0, "", "");
        let dir = tempfile::tempdir().expect("a directory");
        let db = dir.path().join("rpmdb.sqlite");
        let runner = || -> Arc<dyn CommandRunner> { r.clone() };
        let watching = PackageAnswers::with(runner(), KEEP_ANSWER, vec![db.clone()]);
        let ask = |a: &PackageAnswers| {
            a.run(&dnf()).expect("an answer");
            r.calls().len()
        };
        assert_eq!((ask(&watching), ask(&watching)), (1, 1));
        std::fs::write(&db, "a package was installed").expect("written");
        assert_eq!((ask(&watching), ask(&watching)), (2, 2));
        let brief = PackageAnswers::with(runner(), Duration::ZERO, Vec::new());
        assert_eq!((ask(&brief), ask(&brief)), (3, 4));
    }

    #[test]
    fn an_answer_from_before_a_refresh_is_not_kept() {
        let (r, answers) = slow(100, |n| Ok(output(Some(0), &format!("run {n}"))));
        std::thread::scope(|s| {
            let first = s.spawn(|| answers.run(&dnf()));
            while r.runs.load(Ordering::SeqCst) == 0 {
                std::thread::yield_now();
            }
            answers.forget();
            let second = answers.run(&dnf()).expect("an answer");
            assert_eq!(second.stdout, b"run 1");
            assert_eq!(first.join().expect("no panic").expect("an answer").stdout, b"run 0");
        });
    }

    #[test]
    fn other_commands_pass_through_every_time() {
        let r = Arc::new(ScriptedCommandRunner::new());
        r.ok("dnf", &["--quiet", "--cacheonly", "check-update", "--", "a"], "");
        r.ok("rpm", &["-q", "a"], "a\n");
        let runner: Arc<dyn CommandRunner> = r.clone();
        let answers = PackageAnswers::with(runner, KEEP_ANSWER, Vec::new());
        for _ in 0..2 {
            answers.run(&CommandSpec::new("rpm", ["-q", "a"])).expect("runs");
            answers.run(&CommandSpec::new("dnf", ["--quiet", "--cacheonly", "check-update", "--", "a"])).expect("runs");
        }
        assert_eq!(r.calls().len(), 4);
    }
}
