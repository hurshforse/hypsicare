//! Recognisers for the log lines that classify how a run ended. They read event *fields* (tags, source,
//! severity, origin) and use message text only as a secondary signal; message text is untrusted data and is
//! never executed or interpolated into anything but a report string.

use crate::trust::kernel_attributed;
use hypsicare_core::{Event, EventSource, EventTag};
use serde::{Deserialize, Serialize};

/// What kind of positive crash evidence an event is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum CrashEvidenceKind {
    /// Kernel panic or oops.
    KernelPanicOrOops,
    /// Hard/soft lockup or RCU stall.
    Lockup,
    /// Watchdog expiry.
    Watchdog,
    /// Fatal machine-check exception.
    FatalMachineCheck,
    /// A pstore dump of a previous crash was found after the reboot.
    PstoreDump,
    /// The next boot recovered a filesystem or journal that was not shut down cleanly. Establishes that
    /// the previous shutdown was not orderly; it does not tell a kernel crash from a hard reset or power
    /// loss.
    UncleanFilesystemRecovery,
}

impl CrashEvidenceKind {
    /// Plain-words description.
    #[must_use]
    pub fn describe(self) -> &'static str {
        match self {
            Self::KernelPanicOrOops => "the kernel logged a panic or oops",
            Self::Lockup => "the kernel logged a lockup or stall",
            Self::Watchdog => "a watchdog fired",
            Self::FatalMachineCheck => "the CPU reported a fatal machine-check exception",
            Self::PstoreDump => "the previous kernel left a crash dump in pstore",
            Self::UncleanFilesystemRecovery => {
                "the next boot recovered a filesystem or journal that was not shut down cleanly \
                 (the previous shutdown was not orderly; a kernel crash, a hard reset and a power loss \
                 cannot be told apart from this alone)"
            }
        }
    }
}

fn lower(e: &Event) -> String {
    e.message.to_lowercase()
}

/// `true` for a hung-task report (a blocked process, not a stuck system).
fn is_hung_task(m: &str) -> bool {
    m.contains("blocked for more than") || m.contains("hung_task_timeout_secs") || m.contains("hung_task: blocked")
}

/// `true` for a hard or soft lockup or an RCU stall report.
fn is_cpu_lockup(m: &str) -> bool {
    m.contains("soft lockup")
        || m.contains("hard lockup")
        || (m.contains("rcu") && (m.contains("stall") || m.contains("starved")))
}

/// `true` for a hardware or softdog watchdog expiry that resets the machine. Unit watchdogs
/// ("foo.service: Watchdog timeout") and clocksource watchdogs ("Marking clocksource as unstable") are
/// not system resets.
fn is_reset_watchdog(m: &str) -> bool {
    if m.contains("clocksource") || m.contains("did not stop") {
        return false;
    }
    (m.contains("softdog") && (m.contains("expired") || m.contains("reboot")))
        || (m.contains("itco_wdt") && (m.contains("fired") || m.contains("timeout")))
        || (m.contains("watchdog") && (m.contains("reboot in") || m.contains("reset in")))
}

/// `true` when the message of a machine-check event says the error was fatal. Severity is deliberately not
/// consulted: sysmgmt stamps every MCE-class event (including the corrected "Machine check events logged"
/// line) Critical.
fn is_fatal_mce(m: &str) -> bool {
    m.contains("fatal") || m.contains("processor context corrupt")
}

/// Positive crash evidence carried by one event from the failed boot, if any.
///
/// Only events attributed to the kernel or a hardware error channel count; the same words in a journal
/// line, a recorder annotation or an unattributed log-file line are user-controlled text. Warnings that are
/// not a system failure (unit watchdogs, clocksource watchdogs, hung tasks, corrected machine checks) do
/// not count. pstore records are judged by [`pstore_crash_evidence`], which needs the boot's time range.
#[must_use]
pub fn crash_evidence(e: &Event) -> Option<CrashEvidenceKind> {
    if e.origin.kind == "pstore" || !kernel_attributed(e) {
        return None;
    }
    let m = lower(e);
    if e.tags.contains(&EventTag::Panic)
        || m.contains("kernel panic")
        || m.contains("oops: ")
        || m.starts_with("bug: unable to handle")
    {
        return Some(CrashEvidenceKind::KernelPanicOrOops);
    }
    if is_cpu_lockup(&m) && !is_hung_task(&m) {
        return Some(CrashEvidenceKind::Lockup);
    }
    if e.tags.contains(&EventTag::Watchdog) && is_reset_watchdog(&m) {
        return Some(CrashEvidenceKind::Watchdog);
    }
    if e.tags.contains(&EventTag::Mce) && is_fatal_mce(&m) {
        return Some(CrashEvidenceKind::FatalMachineCheck);
    }
    None
}

/// `true` for the kernel's own panic lines: "Kernel panic - not syncing" and its "end Kernel panic" trailer.
fn is_panic_message(m: &str) -> bool {
    m.contains("kernel panic")
}

/// `true` if the kernel report `e` (of the given `kind`) is a failure the system does not survive: a panic, a
/// reset watchdog, a fatal machine check or a pstore dump. Lockups, RCU stalls and a plain oops are often
/// survived (the kernel keeps running, sometimes for days), so they are *not* fatal evidence on their own.
#[must_use]
pub fn is_fatal_evidence(kind: CrashEvidenceKind, e: &Event) -> bool {
    match kind {
        // Decided from the words, not the tag: the collectors tag every oops, general protection fault, invalid
        // opcode and double fault `Panic`, and the kernel survives most of them.
        CrashEvidenceKind::KernelPanicOrOops => is_panic_message(&lower(e)),
        CrashEvidenceKind::Lockup | CrashEvidenceKind::UncleanFilesystemRecovery => false,
        CrashEvidenceKind::Watchdog | CrashEvidenceKind::FatalMachineCheck | CrashEvidenceKind::PstoreDump => true,
    }
}

/// Crash evidence from a pstore record found after the reboot. Only a record whose reason is Panic, Oops or
/// Emergency counts (Reboot, Poweroff, Halt and Restart records are orderly), and only if its estimated time
/// is not before the analysed boot started: a stale record left by an earlier crash says nothing about this
/// one.
#[must_use]
pub fn pstore_crash_evidence(e: &Event, boot_start_ms: i64) -> Option<CrashEvidenceKind> {
    if e.origin.kind != "pstore" || !kernel_attributed(e) || e.ts.wall_ms < boot_start_ms {
        return None;
    }
    let m = lower(e);
    if ["(panic#", "(emergency#"].iter().any(|r| m.contains(r)) {
        return Some(CrashEvidenceKind::PstoreDump);
    }
    // An oops dump is saved for every oops, including the ones the kernel survives: a report like any other oops.
    m.contains("(oops#").then_some(CrashEvidenceKind::KernelPanicOrOops)
}

const SHUTDOWN_MARKERS: [&str; 11] = [
    "reached target shutdown",
    "reached target reboot",
    "reached target power-off",
    "reached target system shutdown",
    "shutting down.",
    "system is rebooting",
    "system is powering off",
    "system is halting",
    "reboot: power down",
    "reboot: restarting system",
    "reboot: system halted",
];

/// `true` if the event is an orderly-shutdown marker from a source that cannot be forged by an ordinary
/// process: the service manager (PID 1) or the kernel.
#[must_use]
pub fn shutdown_marker(e: &Event) -> bool {
    if !matches!(e.source, EventSource::Service | EventSource::Kernel) {
        return false;
    }
    let m = lower(e);
    SHUTDOWN_MARKERS.iter().any(|s| m.contains(s))
}

const UNCLEAN_MARKERS: [&str; 6] = [
    "was not shut down cleanly",
    "recovering journal",
    "dirty bit is set",
    "uncleanly shut down",
    "unclean shutdown",
    "starting xfs recovery",
];

/// `true` if the event (from the boot *after* the one under analysis) shows that a filesystem or journal
/// was recovered because the previous shutdown was not clean.
#[must_use]
pub fn unclean_recovery_marker(e: &Event) -> bool {
    if matches!(e.source, EventSource::Recorder | EventSource::Test | EventSource::Network) {
        return false;
    }
    let m = lower(e);
    UNCLEAN_MARKERS.iter().any(|s| m.contains(s)) || (m.contains("xfs") && m.contains("starting recovery"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use hypsicare_core::{EventOrigin, Timestamp};

    fn ev(source: EventSource, sev: Severity, msg: &str, tags: &[EventTag]) -> Event {
        let mut e = Event::new(Timestamp::new(1, 1), sev, source, msg, EventOrigin::new("journal", "c"));
        e.tags = tags.to_vec();
        e
    }

    use hypsicare_core::Severity;

    #[test]
    fn crash_evidence_needs_kernel_attribution_and_a_real_failure() {
        let k = |sev, msg: &str, tags: &[EventTag]| crash_evidence(&ev(EventSource::Kernel, sev, msg, tags));
        assert_eq!(
            k(Severity::Emergency, "Kernel panic - not syncing: x", &[]),
            Some(CrashEvidenceKind::KernelPanicOrOops)
        );
        assert_eq!(
            k(Severity::Error, "BUG: soft lockup - CPU#3 stuck for 22s! [x:1]", &[EventTag::Lockup]),
            Some(CrashEvidenceKind::Lockup)
        );
        assert_eq!(
            k(Severity::Error, "rcu: INFO: rcu_sched self-detected stall on CPU", &[EventTag::Lockup]),
            Some(CrashEvidenceKind::Lockup)
        );
        assert_eq!(
            k(Severity::Error, "softdog: Initiating system reboot", &[EventTag::Watchdog]),
            Some(CrashEvidenceKind::Watchdog)
        );
        assert_eq!(
            crash_evidence(&ev(
                EventSource::Hardware,
                Severity::Critical,
                "mce: [Hardware Error]: Fatal machine check",
                &[EventTag::Mce]
            )),
            Some(CrashEvidenceKind::FatalMachineCheck)
        );
        // Regression: a hung task is a blocked process, not a dead system.
        assert_eq!(
            k(Severity::Critical, "INFO: task foo:12 blocked for more than 120 seconds.", &[EventTag::Lockup]),
            None
        );
        // Regression: unit and clocksource watchdogs are not system resets.
        assert_eq!(
            crash_evidence(&ev(
                EventSource::Service,
                Severity::Error,
                "foo.service: Watchdog timeout (limit 3min)!",
                &[EventTag::Watchdog]
            )),
            None
        );
        assert_eq!(
            k(
                Severity::Warning,
                "clocksource: timekeeping watchdog on CPU2: Marking clocksource 'tsc' as unstable",
                &[EventTag::Watchdog]
            ),
            None
        );
        // Regression: sysmgmt stamps every MCE-class event Critical, including the corrected line.
        assert_eq!(
            crash_evidence(&ev(
                EventSource::File,
                Severity::Critical,
                "mce: [Hardware Error]: Machine check events logged",
                &[EventTag::Mce]
            )),
            None
        );
        assert_eq!(
            crash_evidence(&ev(
                EventSource::Kernel,
                Severity::Critical,
                "mce: [Hardware Error]: Machine check events logged",
                &[EventTag::Mce]
            )),
            None
        );
        // A user-space crash is not a Linux crash.
        assert_eq!(
            crash_evidence(&ev(EventSource::Journal, Severity::Error, "app[1]: segfault", &[EventTag::Crash])),
            None
        );
        assert_eq!(crash_evidence(&ev(EventSource::Journal, Severity::Info, "ok", &[])), None);
    }

    #[test]
    fn only_panics_resets_fatal_mces_and_dumps_are_fatal_evidence() {
        let k = |msg: &str, tags: &[EventTag]| ev(EventSource::Kernel, Severity::Error, msg, tags);
        let panic = k("Kernel panic - not syncing: x", &[]);
        assert!(is_fatal_evidence(CrashEvidenceKind::KernelPanicOrOops, &panic));
        // Regression: the collectors tag every oops, general protection fault, invalid opcode and double fault
        // `Panic`; the tag alone must never make one of them fatal evidence.
        for msg in [
            "Oops: 0002 [#1] PREEMPT SMP NOPTI",
            "general protection fault, probably for non-canonical address 0xdead: 0000 [#1] SMP",
            "invalid opcode: 0000 [#1] SMP",
            "double fault: 0000 [#1] SMP",
            "Fatal exception",
        ] {
            let tagged = k(msg, &[EventTag::Panic]);
            assert_eq!(crash_evidence(&tagged), Some(CrashEvidenceKind::KernelPanicOrOops), "{msg}");
            assert!(!is_fatal_evidence(CrashEvidenceKind::KernelPanicOrOops, &tagged), "{msg}");
        }
        let trailer = k("---[ end Kernel panic - not syncing: Fatal exception ]---", &[EventTag::Panic]);
        assert!(is_fatal_evidence(CrashEvidenceKind::KernelPanicOrOops, &trailer));
        // Regression: a plain oops is survivable (the kernel kills the task and goes on).
        let oops = k("Oops: 0002 [#1] SMP", &[]);
        assert_eq!(crash_evidence(&oops), Some(CrashEvidenceKind::KernelPanicOrOops));
        assert!(!is_fatal_evidence(CrashEvidenceKind::KernelPanicOrOops, &oops));
        let stall = k("rcu: INFO: rcu_sched self-detected stall on CPU", &[EventTag::Lockup]);
        assert!(!is_fatal_evidence(CrashEvidenceKind::Lockup, &stall));
        for kind in [CrashEvidenceKind::Watchdog, CrashEvidenceKind::FatalMachineCheck, CrashEvidenceKind::PstoreDump] {
            assert!(is_fatal_evidence(kind, &stall), "{kind:?}");
        }
        assert!(!is_fatal_evidence(CrashEvidenceKind::UncleanFilesystemRecovery, &stall));
    }

    #[test]
    fn user_controlled_sources_never_count_as_crash_evidence() {
        for source in
            [EventSource::Journal, EventSource::File, EventSource::Recorder, EventSource::Test, EventSource::Network]
        {
            for (msg, tags) in [
                ("firefox[42]: search: kernel panic fix", vec![]),
                ("user wrote: Kernel panic - not syncing", vec![EventTag::Panic]),
                ("BUG: soft lockup - CPU#1 stuck for 22s!", vec![EventTag::Lockup]),
                ("softdog: Initiating system reboot", vec![EventTag::Watchdog]),
                ("mce: Fatal machine check", vec![EventTag::Mce]),
            ] {
                assert_eq!(crash_evidence(&ev(source, Severity::Emergency, msg, &tags)), None, "{source:?} {msg}");
            }
        }
    }

    #[test]
    fn pstore_records_count_only_for_fatal_reasons_inside_the_boot() {
        let p = |msg: &str, at: i64| {
            let mut e = ev(EventSource::Kernel, Severity::Alert, msg, &[]);
            e.origin = EventOrigin::new("pstore", "dmesg-efi-1:0");
            e.ts = Timestamp::new(at, 0);
            e
        };
        let panic = "pstore record dmesg-efi-1: previous boot saved a kernel dump (Panic#1 part 1)";
        assert_eq!(pstore_crash_evidence(&p(panic, 5_000), 1_000), Some(CrashEvidenceKind::PstoreDump));
        // Stale record from before the analysed boot.
        assert_eq!(pstore_crash_evidence(&p(panic, 500), 1_000), None);
        // Orderly reasons.
        for reason in ["Reboot", "Poweroff", "Halt", "Restart"] {
            let m = format!("pstore record x: previous boot saved a kernel dump ({reason}#1 part 1)");
            assert_eq!(pstore_crash_evidence(&p(&m, 5_000), 1_000), None, "{reason}");
        }
        // Not a pstore origin, or not kernel attributed.
        let mut j = p(panic, 5_000);
        j.origin = EventOrigin::new("journal", "c");
        assert_eq!(pstore_crash_evidence(&j, 1_000), None);
        let mut f = p(panic, 5_000);
        f.source = EventSource::Journal;
        assert_eq!(pstore_crash_evidence(&f, 1_000), None);
        // The general recogniser leaves pstore records to the time-checked path.
        assert_eq!(crash_evidence(&p(panic, 5_000)), None);
    }

    #[test]
    fn shutdown_markers_need_a_trusted_source() {
        assert!(shutdown_marker(&ev(EventSource::Service, Severity::Info, "Reached target Shutdown.", &[])));
        assert!(shutdown_marker(&ev(EventSource::Kernel, Severity::Info, "reboot: Power down", &[])));
        assert!(
            !shutdown_marker(&ev(EventSource::Journal, Severity::Info, "Reached target Shutdown.", &[])),
            "any process can log this"
        );
        assert!(!shutdown_marker(&ev(EventSource::Service, Severity::Info, "Started foo", &[])));
    }

    #[test]
    fn unclean_recovery_markers() {
        assert!(unclean_recovery_marker(&ev(
            EventSource::Kernel,
            Severity::Warning,
            "EXT4-fs (nvme0n1p2): recovering journal",
            &[]
        )));
        assert!(unclean_recovery_marker(&ev(
            EventSource::Journal,
            Severity::Warning,
            "systemd-fsck: /dev/sda1 was not shut down cleanly",
            &[]
        )));
        assert!(unclean_recovery_marker(&ev(
            EventSource::Kernel,
            Severity::Info,
            "XFS (sda3): Starting recovery (logdev: internal)",
            &[]
        )));
        assert!(!unclean_recovery_marker(&ev(
            EventSource::Kernel,
            Severity::Info,
            "EXT4-fs (sda1): mounted filesystem",
            &[]
        )));
        assert!(!unclean_recovery_marker(&ev(EventSource::Recorder, Severity::Info, "was not shut down cleanly", &[])));
    }
}
