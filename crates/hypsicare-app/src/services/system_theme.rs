//! The desktop's colour scheme, for the theme preference "System".
//!
//! winit reports nothing useful on Linux, so the desktop portal is asked
//! (`org.freedesktop.portal.Settings`, namespace `org.freedesktop.appearance`, key `color-scheme`) through
//! `busctl` with a short timeout, on the slow job pool. It is only asked while the preference is System: at
//! start, when the window regains focus, when the user picks System, and at most every
//! [`REFRESH_SECS`] while focused; never while a CPU or RAM test runs.

use super::jobs::{Async, Jobs};
use crate::theme::ThemeKind;
use crate::widgets::sanitize_inline;
use hypsicare_core::{CancelToken, CommandRunner, CommandSpec};
use std::sync::Arc;
use std::time::Duration;

/// Seconds between two questions while the window stays focused.
pub const REFRESH_SECS: f64 = 30.0;

const TIMEOUT: Duration = Duration::from_secs(2);
const OUTPUT_CAP: usize = 4096;

/// What is known about the desktop's preference.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum DesktopTheme {
    /// This run never asks (demo, screenshots, tests).
    #[default]
    NotAsked,
    /// Asked (or about to be), no answer yet.
    Pending,
    /// The desktop prefers dark.
    Dark,
    /// The desktop prefers light.
    Light,
    /// The desktop answered that it has no preference.
    NoPreference,
    /// It could not be read; the text says why.
    Unreadable(String),
}

impl DesktopTheme {
    /// The theme the desktop asks for, if it asks for one.
    #[must_use]
    pub fn kind(&self) -> Option<ThemeKind> {
        match self {
            Self::Dark => Some(ThemeKind::Dark),
            Self::Light => Some(ThemeKind::Light),
            _ => None,
        }
    }

    /// What Settings says under the theme choice while the preference is System.
    #[must_use]
    pub fn explanation(&self) -> &'static str {
        match self {
            Self::NotAsked => "Demo mode does not ask the desktop; using dark.",
            Self::Pending => "Asking the desktop; using dark until it answers.",
            Self::Dark => "The desktop prefers dark.",
            Self::Light => "The desktop prefers light.",
            Self::NoPreference | Self::Unreadable(_) => "The desktop does not report a preference; using dark.",
        }
    }
}

/// The `color-scheme` number in a `busctl --json=short` reply. `ReadOne` wraps it in one variant, `Read` in
/// two.
#[must_use]
pub fn parse_scheme(json: &str) -> Option<u32> {
    let mut v: serde_json::Value = serde_json::from_str(json.trim()).ok()?;
    for _ in 0..4 {
        let data = v.get_mut("data")?.take();
        match data {
            serde_json::Value::Number(n) => return n.as_u64().and_then(|n| u32::try_from(n).ok()),
            serde_json::Value::Array(mut a) if a.len() == 1 => v = a.remove(0),
            other @ serde_json::Value::Object(_) => v = other,
            _ => return None,
        }
    }
    None
}

fn call(method: &str) -> CommandSpec {
    CommandSpec::new(
        "busctl",
        [
            "--user",
            "--json=short",
            "call",
            "org.freedesktop.portal.Desktop",
            "/org/freedesktop/portal/desktop",
            "org.freedesktop.portal.Settings",
            method,
            "ss",
            "org.freedesktop.appearance",
            "color-scheme",
        ],
    )
    .timeout(TIMEOUT)
    .output_cap(OUTPUT_CAP)
}

/// Asks the portal once: `ReadOne`, then the older `Read` when the portal does not know `ReadOne`.
#[must_use]
pub fn read_desktop_theme(runner: &dyn CommandRunner, cancel: &CancelToken) -> DesktopTheme {
    let mut why = String::new();
    for method in ["ReadOne", "Read"] {
        let out = match runner.run(&call(method).with_cancel(cancel.clone())) {
            Ok(o) => o,
            Err(m) => return DesktopTheme::Unreadable(sanitize_inline(&m.to_string(), 160)),
        };
        if out.timed_out {
            return DesktopTheme::Unreadable("busctl timed out".into());
        }
        if !out.success() {
            why = sanitize_inline(&out.stderr_lossy(), 160);
            continue;
        }
        return match parse_scheme(&out.stdout_lossy()) {
            Some(0) => DesktopTheme::NoPreference,
            Some(1) => DesktopTheme::Dark,
            Some(2) => DesktopTheme::Light,
            _ => DesktopTheme::Unreadable("the reply was not recognised".into()),
        };
    }
    DesktopTheme::Unreadable(why)
}

/// What decides whether the desktop is asked in this frame.
#[derive(Debug, Clone, Copy)]
pub struct Conditions {
    /// egui time in seconds.
    pub now: f64,
    /// The preference is System.
    pub follow_system: bool,
    /// The window has focus.
    pub focused: bool,
    /// A CPU or RAM test runs.
    pub testing: bool,
}

/// When to ask: remembers the last question and the events that call for a new one.
#[derive(Debug, Default)]
pub struct Schedule {
    last: Option<f64>,
    was_focused: bool,
    was_following: bool,
    pending: bool,
}

impl Schedule {
    /// `true` when a question should be asked now (and counts it as asked).
    pub fn due(&mut self, c: Conditions) -> bool {
        if (c.follow_system && !self.was_following) || (c.focused && !self.was_focused) {
            self.pending = true;
        }
        self.was_following = c.follow_system;
        self.was_focused = c.focused;
        if !c.follow_system {
            self.pending = false;
            return false;
        }
        let stale = c.focused && self.last.is_some_and(|t| c.now - t >= REFRESH_SECS);
        if c.testing || !(self.pending || stale) {
            return false;
        }
        self.pending = false;
        self.last = Some(c.now);
        true
    }
}

/// One failed read after a known preference is ignored, so the window does not flip for a passing failure; a
/// second one in a row is reported.
fn keep_good(good: &mut Option<DesktopTheme>, answer: DesktopTheme) -> Option<DesktopTheme> {
    if matches!(answer, DesktopTheme::Unreadable(_)) && good.take().is_some() {
        return None;
    }
    *good = answer.kind().is_some().then(|| answer.clone());
    Some(answer)
}

/// Runs the questions as jobs.
#[derive(Default)]
pub struct SystemThemeWatcher {
    runner: Option<Arc<dyn CommandRunner>>,
    schedule: Schedule,
    job: Async<DesktopTheme>,
    /// The last answer that was a preference, until a second read in a row fails.
    good: Option<DesktopTheme>,
}

impl std::fmt::Debug for SystemThemeWatcher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SystemThemeWatcher").field("can_ask", &self.can_ask()).finish_non_exhaustive()
    }
}

impl SystemThemeWatcher {
    /// A watcher over `runner`; `None` never asks.
    #[must_use]
    pub fn new(runner: Option<Arc<dyn CommandRunner>>) -> Self {
        Self { runner, ..Self::default() }
    }

    /// Whether this run asks the desktop at all.
    #[must_use]
    pub fn can_ask(&self) -> bool {
        self.runner.is_some()
    }

    /// Call every frame. Starts a question when due; returns an answer when one arrived.
    pub fn tick(&mut self, jobs: &Jobs, c: Conditions) -> Option<DesktopTheme> {
        let runner = self.runner.as_ref()?;
        let mut answer = None;
        if self.job.poll() {
            answer = self.job.value().cloned().and_then(|v| keep_good(&mut self.good, v));
        }
        if !self.job.is_loading() && self.schedule.due(c) {
            let runner = Arc::clone(runner);
            self.job.start(jobs, "desktop-theme", move |cancel| Ok(read_desktop_theme(runner.as_ref(), cancel)));
        }
        answer
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hypsicare_core::ScriptedCommandRunner;

    const ARGS: [&str; 10] = [
        "--user",
        "--json=short",
        "call",
        "org.freedesktop.portal.Desktop",
        "/org/freedesktop/portal/desktop",
        "org.freedesktop.portal.Settings",
        "ReadOne",
        "ss",
        "org.freedesktop.appearance",
        "color-scheme",
    ];

    fn old_args() -> [&'static str; 10] {
        let mut a = ARGS;
        a[6] = "Read";
        a
    }

    /// The replies as the portal of a Linux desktop printed them.
    fn one(n: u32) -> String {
        format!("{{\"type\":\"v\",\"data\":[{{\"type\":\"u\",\"data\":{n}}}]}}\n")
    }

    fn read(f: &ScriptedCommandRunner) -> DesktopTheme {
        read_desktop_theme(f, &CancelToken::new())
    }

    #[test]
    fn dark_light_and_no_preference() {
        for (n, want) in [(0, DesktopTheme::NoPreference), (1, DesktopTheme::Dark), (2, DesktopTheme::Light)] {
            let f = ScriptedCommandRunner::new();
            f.ok("busctl", &ARGS, &one(n));
            assert_eq!(read(&f), want);
        }
    }

    #[test]
    fn an_older_portal_is_asked_with_read_which_nests_twice() {
        let f = ScriptedCommandRunner::new();
        f.exit("busctl", &ARGS, 1, "", "Call failed: No such method");
        f.ok(
            "busctl",
            &old_args(),
            "{\"type\":\"v\",\"data\":[{\"type\":\"v\",\"data\":{\"type\":\"u\",\"data\":2}}]}\n",
        );
        assert_eq!(read(&f), DesktopTheme::Light);
    }

    #[test]
    fn a_missing_busctl_garbage_and_a_timeout_are_unreadable_and_mean_dark() {
        let missing = ScriptedCommandRunner::new();
        let garbage = ScriptedCommandRunner::new();
        garbage.ok("busctl", &ARGS, "not json at all");
        let odd = ScriptedCommandRunner::new();
        odd.ok("busctl", &ARGS, &one(7));
        let slow = ScriptedCommandRunner::new();
        slow.timeout("busctl", &ARGS);
        for f in [missing, garbage, odd, slow] {
            let r = read(&f);
            assert!(matches!(r, DesktopTheme::Unreadable(_)), "{r:?}");
            assert_eq!(r.kind(), None);
            assert_eq!(r.explanation(), "The desktop does not report a preference; using dark.");
        }
        assert_eq!(parse_scheme("{\"data\":{\"data\":{\"data\":{\"data\":{\"data\":1}}}}}"), None, "bounded");
    }

    #[test]
    fn one_failed_read_keeps_the_known_answer_and_a_second_does_not() {
        let fail = || DesktopTheme::Unreadable("x".into());
        let mut good = None;
        assert_eq!(keep_good(&mut good, fail()), Some(fail()), "nothing known yet");
        assert_eq!(keep_good(&mut good, DesktopTheme::Light), Some(DesktopTheme::Light));
        assert_eq!(keep_good(&mut good, fail()), None);
        assert_eq!(keep_good(&mut good, fail()), Some(fail()));
        assert_eq!(keep_good(&mut good, DesktopTheme::Dark), Some(DesktopTheme::Dark));
        assert_eq!(keep_good(&mut good, DesktopTheme::NoPreference), Some(DesktopTheme::NoPreference));
    }

    #[test]
    fn asked_at_start_on_focus_on_choosing_and_every_thirty_seconds_never_during_a_test() {
        let mut s = Schedule::default();
        let c = |now, follow_system, focused, testing| Conditions { now, follow_system, focused, testing };
        assert!(!s.due(c(0.0, false, true, false)), "not while a fixed theme is chosen");
        assert!(s.due(c(1.0, true, true, false)), "picking System");
        assert!(!s.due(c(2.0, true, true, false)));
        assert!(!s.due(c(30.0, true, true, false)));
        assert!(s.due(c(31.0, true, true, false)), "30 s later");
        assert!(!s.due(c(100.0, true, false, false)), "not while unfocused");
        assert!(s.due(c(101.0, true, true, false)), "focus regained");
        assert!(!s.due(c(200.0, true, true, true)), "never during a test");
        assert!(!s.due(c(201.0, true, false, true)));
        assert!(!s.due(c(202.0, true, true, true)));
        assert!(s.due(c(203.0, true, true, false)), "the deferred question is asked afterwards");
    }
}
