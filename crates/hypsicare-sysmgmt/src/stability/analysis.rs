//! OS-stability findings from events across boots, boot timing, failed units and pressure data.
//!
//! The analysis looks at one *focus boot* (by default the boot of the newest event) and compares it with
//! every other boot present in the data, to decide whether what it sees is background noise
//! ([`Novelty::Routine`]), first seen ([`Novelty::New`]), recurring more than before
//! ([`Novelty::Repeated`]) or close to a stated incident time ([`Novelty::NearIncident`]). Without another boot
//! it says neither ([`Novelty::Unknown`]).
//!
//! Rules (`docs/ARCHITECTURE.md` section 7): clock variation alone is never evidence, and an
//! unterminated recording alone is never evidence of a crash. This module therefore only counts logged
//! events and measured values; every finding carries the origins of the events it rests on, a list of what
//! was missing, and targeted next tests. Findings state what the logs *show*, not a root cause.

use super::boot::{BlameEntry, BootAnalysis, BootTiming};
use super::pressure::{PressureSnapshot, PsiLine};
use crate::devices::DeviceFinding;
use crate::events::{Classifier, EventClass, class_severity, subject_of};
use crate::services::{ActiveState, ServiceUnit};
use hypsicare_core::time::format_rfc3339_ms;
use hypsicare_core::{
    BootId, Confidence, Event, EventOrigin, Evidence, Finding, Novelty, Reading, Severity, Timestamp,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::time::Duration;

/// [`Finding::missing`] line of every event finding when the data holds no boot before the analysed one.
pub const NO_EARLIER_BOOTS: &str = "no earlier boots available: novelty cannot be judged against history";
/// [`Finding::missing`] line of every event finding when [`StabilityInput::incident_ms`] is not set.
pub const NO_INCIDENT_TIME: &str = "no incident time given: proximity to an incident was not evaluated";

/// Thresholds of the stability analysis. [`Default`] values are deliberately conservative.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StabilityConfig {
    /// Events up to this long before the incident time count as "near the incident".
    pub near_incident_before: Duration,
    /// Events up to this long after the incident time count as "near the incident".
    pub near_incident_after: Duration,
    /// A process that crashed at least this many times in the focus boot is a "repeated crash".
    pub repeated_crash_threshold: usize,
    /// Current rate may be up to this many times the earlier average rate and still be `Routine`.
    pub routine_rate_factor: f64,
    /// Kernel + initrd + userspace time at or above this is a slow boot.
    pub slow_boot_os_time: Duration,
    /// A unit that took at least this long in `systemd-analyze blame` is listed as a boot delay.
    pub slow_unit: Duration,
    /// A boot is "slower than before" when it exceeds the earlier median by this factor.
    pub boot_regression_factor: f64,
    /// PSI `some` `avg300` at or above this (percent) is reported as pressure.
    pub psi_some_avg300: f64,
    /// PSI `full` `avg300` at or above this (percent) is reported as pressure.
    pub psi_full_avg300: f64,
    /// Maximum number of event origins listed per evidence entry.
    pub max_evidence_events: usize,
    /// Matching log lines closer together than this (measured from the first line of an incident) are one
    /// incident: one OOM kill logs four lines, one `WARN` splat two, one unit failure three. Counts in
    /// titles and novelty rates are incidents, not lines.
    pub incident_window: Duration,
}

impl Default for StabilityConfig {
    fn default() -> Self {
        Self {
            near_incident_before: Duration::from_secs(10 * 60),
            near_incident_after: Duration::from_secs(60),
            repeated_crash_threshold: 3,
            routine_rate_factor: 2.0,
            slow_boot_os_time: Duration::from_secs(60),
            slow_unit: Duration::from_secs(15),
            boot_regression_factor: 1.5,
            psi_some_avg300: 20.0,
            psi_full_avg300: 5.0,
            max_evidence_events: 24,
            incident_window: Duration::from_secs(5),
        }
    }
}

/// What to analyse.
#[derive(Debug, Clone)]
pub struct StabilityInput<'a> {
    /// Events from any number of boots, any order. Events without a boot id cannot be compared across
    /// boots and are only used when no event has one.
    pub events: &'a [Event],
    /// The boot to report on. `None` = the boot of the newest event that has a boot id.
    pub focus_boot: Option<BootId>,
    /// Wall-clock time (unix ms) of an incident (crash, freeze, reboot) to relate events to.
    pub incident_ms: Option<i64>,
    /// Boot timing of the focus boot, if it could be read.
    pub boot: Option<&'a BootAnalysis>,
    /// Kernel + initrd + userspace times of earlier boots (from earlier snapshots), for regression checks.
    pub previous_os_boot_times: Vec<Duration>,
    /// Units currently in the failed state (result of `ServiceManager::failed_units`).
    pub failed_units: Option<&'a Reading<Vec<ServiceUnit>>>,
    /// Current pressure snapshot.
    pub pressure: Option<&'a Reading<PressureSnapshot>>,
    /// Sources that could not be read (for example "kernel ring buffer: permission denied"). They are
    /// copied into the `missing` list of every finding because they bound what the analysis could see.
    pub source_gaps: Vec<String>,
}

impl<'a> StabilityInput<'a> {
    /// An input with only events; everything else unset.
    #[must_use]
    pub fn new(events: &'a [Event]) -> Self {
        Self {
            events,
            focus_boot: None,
            incident_ms: None,
            boot: None,
            previous_os_boot_times: Vec::new(),
            failed_units: None,
            pressure: None,
            source_gaps: Vec::new(),
        }
    }
}

/// Summary of one boot present in the data.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BootSummary {
    /// Boot id, `None` for events without one.
    pub boot_id: Option<BootId>,
    /// Wall time (unix ms) of the first event seen.
    pub first_event_ms: i64,
    /// Wall time (unix ms) of the last event seen.
    pub last_event_ms: i64,
    /// Number of events.
    pub events: usize,
}

/// Output of [`analyze_stability`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StabilityReport {
    /// Boot the findings are about.
    pub focus_boot: Option<BootId>,
    /// Boots present in the data, oldest first.
    pub boots: Vec<BootSummary>,
    /// Findings, most severe first.
    pub findings: Vec<Finding>,
    /// Remarks about the analysis itself (unreadable inputs, missing history).
    pub notes: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct GroupKey {
    group: &'static str,
    subject: Option<String>,
}

fn group_of(c: EventClass) -> Option<&'static str> {
    Some(match c {
        EventClass::StorageTimeout | EventClass::StorageIoError => "storage",
        EventClass::OomKill
        | EventClass::GpuReset
        | EventClass::Thermal
        | EventClass::Mce
        | EventClass::PcieAer
        | EventClass::Edac
        | EventClass::Lockup
        | EventClass::KernelWarn
        | EventClass::KernelOops
        | EventClass::Crash
        | EventClass::UnitFailed
        | EventClass::DriverReset
        | EventClass::FilesystemError
        | EventClass::Watchdog => c.id(),
        // Device-level classes are reported by `devices::analyze_devices`; link flaps are too common to
        // be stability evidence on their own.
        EventClass::NetLinkDown
        | EventClass::NetLinkUp
        | EventClass::FirmwareLoadFailure
        | EventClass::UsbDisconnect
        | EventClass::ModuleLoadFailure
        | EventClass::KernelTaint => return None,
    })
}

fn representative_class(group: &str) -> EventClass {
    match group {
        "storage" => EventClass::StorageTimeout,
        other => EventClass::from_id(other).unwrap_or(EventClass::KernelWarn),
    }
}

/// Replaces control characters and cuts to 64 chars so untrusted names are safe in titles.
fn clean(s: &str) -> String {
    s.chars().take(64).map(|c| if c.is_control() { '?' } else { c }).collect()
}

fn slug(s: &str) -> String {
    s.chars()
        .take(48)
        .map(|c| if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') { c } else { '_' })
        .collect()
}

fn novelty_rank(n: Novelty) -> u8 {
    match n {
        Novelty::NearIncident => 0,
        Novelty::New => 1,
        Novelty::Repeated => 2,
        Novelty::Routine => 3,
        Novelty::Unknown => 4,
    }
}

/// Inputs of the novelty decision for one group of events.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct NoveltyInputs {
    /// Some matching event lies in the incident window.
    pub near_incident: bool,
    /// Earlier boots available for comparison.
    pub earlier_boots: usize,
    /// How many of them contained this kind of event.
    pub earlier_boots_with_event: usize,
    /// Events per hour in the focus boot.
    pub current_rate_per_hour: f64,
    /// Mean events per hour over the earlier boots that contained the event (0 if none).
    pub earlier_mean_rate_per_hour: f64,
    /// Tolerated ratio between current and earlier rate for `Routine`.
    pub rate_factor: f64,
}

/// The novelty decision: near an incident wins; without an earlier boot to compare with it is `Unknown`; never
/// seen before is `New`; seen in at least half of the earlier boots at a rate no more than `rate_factor` times
/// the earlier average is `Routine`; everything else (seen before, but rarer-then or faster-now) is `Repeated`.
#[must_use]
pub fn decide_novelty(i: &NoveltyInputs) -> Novelty {
    if i.near_incident {
        Novelty::NearIncident
    } else if i.earlier_boots == 0 {
        Novelty::Unknown
    } else if i.earlier_boots_with_event == 0 {
        Novelty::New
    } else if i.earlier_boots_with_event * 2 >= i.earlier_boots
        && i.current_rate_per_hour <= i.rate_factor * i.earlier_mean_rate_per_hour
    {
        Novelty::Routine
    } else {
        Novelty::Repeated
    }
}

struct BootAcc {
    first: i64,
    last: i64,
    events: usize,
}

/// The program a crash line is about: named in the message ([`subject_of`]), else the unit for a
/// `code=dumped` line from the service manager, else the declared process of a user-space line. A kernel
/// line never names itself as the crashing program.
fn crash_subject(e: &Event) -> String {
    if let Some(s) = subject_of(EventClass::Crash, &e.message) {
        return s;
    }
    if let Some(u) = &e.unit {
        return u.clone();
    }
    match (e.source, &e.process) {
        (hypsicare_core::EventSource::Journal | hypsicare_core::EventSource::File, Some(p)) => p.clone(),
        _ => "unknown process".into(),
    }
}

fn boot_key(e: &Event) -> Option<String> {
    e.boot_id.as_ref().map(|b| b.0.clone())
}

fn span_hours(first: i64, last: i64) -> f64 {
    (((last - first).max(0)) as f64 / 3_600_000.0).max(1.0)
}

struct Ctx<'a> {
    cfg: &'a StabilityConfig,
    events: &'a [Event],
    incident_ms: Option<i64>,
    focus: Option<String>,
    boots: BTreeMap<Option<String>, BootAcc>,
    /// (boot, group) -> event indexes
    groups: BTreeMap<(Option<String>, GroupKey), Vec<usize>>,
    gaps: Vec<String>,
    /// At least one event carries a boot id (so events without one are "unattributed", not "the boot").
    any_boot_id: bool,
}

impl Ctx<'_> {
    /// Number of incidents among the log lines `idxs`: lines within `incident_window` of the first line
    /// of an incident belong to it.
    fn incident_count(&self, idxs: &[usize]) -> usize {
        let window = i64::try_from(self.cfg.incident_window.as_millis()).unwrap_or(i64::MAX);
        let mut times: Vec<i64> = idxs.iter().map(|&i| self.events[i].ts.wall_ms).collect();
        times.sort_unstable();
        let mut count = 0;
        let mut start = i64::MIN;
        for t in times {
            if count == 0 || t.saturating_sub(start) > window {
                count += 1;
                start = t;
            }
        }
        count
    }

    fn earlier_boots(&self) -> Vec<&Option<String>> {
        self.boots.keys().filter(|k| k.is_some() && **k != self.focus).collect()
    }

    fn near_incident(&self, idxs: &[usize]) -> bool {
        let Some(inc) = self.incident_ms else { return false };
        let before = i64::try_from(self.cfg.near_incident_before.as_millis()).unwrap_or(i64::MAX);
        let after = i64::try_from(self.cfg.near_incident_after.as_millis()).unwrap_or(i64::MAX);
        idxs.iter().any(|&i| {
            let t = self.events[i].ts.wall_ms;
            t >= inc.saturating_sub(before) && t <= inc.saturating_add(after)
        })
    }

    /// (novelty, human description of the history) of the group `key` of `boot`. Without an earlier boot there is no
    /// history to describe: [`NO_EARLIER_BOOTS`] says so.
    fn novelty_of(&self, boot: &Option<String>, key: &GroupKey, idxs: &[usize]) -> (Novelty, Option<String>) {
        if self.any_boot_id && boot.is_none() {
            // Pstore records and plain log files carry no boot id: there is no per-boot history to compare.
            let novelty = if self.near_incident(idxs) { Novelty::NearIncident } else { Novelty::Unknown };
            return (
                novelty,
                Some(
                    "these events carry no boot id (pstore or plain log files), so they cannot be compared with other \
                     boots"
                        .to_string(),
                ),
            );
        }
        let earlier = self.earlier_boots();
        let mut with = 0usize;
        let mut rate_sum = 0.0;
        for b in &earlier {
            let n = self.groups.get(&((*b).clone(), key.clone())).map_or(0, |v| self.incident_count(v));
            if n > 0 {
                with += 1;
                let acc = &self.boots[*b];
                rate_sum += n as f64 / span_hours(acc.first, acc.last);
            }
        }
        let focus_acc = self.boots.get(boot);
        let cur_rate = focus_acc.map_or(0.0, |a| self.incident_count(idxs) as f64 / span_hours(a.first, a.last));
        let mean = if with == 0 { 0.0 } else { rate_sum / with as f64 };
        let novelty = decide_novelty(&NoveltyInputs {
            near_incident: self.near_incident(idxs),
            earlier_boots: earlier.len(),
            earlier_boots_with_event: with,
            current_rate_per_hour: cur_rate,
            earlier_mean_rate_per_hour: mean,
            rate_factor: self.cfg.routine_rate_factor,
        });
        let hist = (!earlier.is_empty()).then(|| {
            format!(
                "seen in {with} of {} (average {mean:.2} per hour there, {cur_rate:.2} per hour now)",
                counted(earlier.len(), "earlier boot", "earlier boots")
            )
        });
        (novelty, hist)
    }

    fn evidence_for(&self, idxs: &[usize], what: &str) -> Evidence {
        let mut sorted: Vec<usize> = idxs.to_vec();
        sorted.sort_by_key(|&i| (self.events[i].ts, i));
        let n = sorted.len();
        let cap = self.cfg.max_evidence_events.max(2);
        let chosen: Vec<usize> = if n <= cap {
            sorted
        } else {
            let head = cap / 2;
            let tail = cap - head;
            sorted[..head].iter().chain(sorted[n - tail..].iter()).copied().collect()
        };
        let first = self.events[*sorted_first(&chosen)].ts;
        let last = self.events[*chosen.last().unwrap_or(&chosen[0])].ts;
        let mut description = format!("{n} {what} {}", time_range(first.wall_ms, last.wall_ms));
        if n > chosen.len() {
            description.push_str(&format!(" (origins of the first and last {} listed)", chosen.len()));
        }
        Evidence {
            description,
            events: chosen.iter().map(|&i| self.events[i].origin.clone()).collect(),
            metrics: Vec::new(),
            test: None,
        }
    }
}

/// `n` with the noun that fits it: `1 incident`, `2 incidents`.
pub(crate) fn counted(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

/// Nothing for something that happened once, ` 3 times` otherwise.
fn times(n: usize) -> String {
    if n == 1 { String::new() } else { format!(" {n} times") }
}

/// `at 2026-01-02 03:04:05 UTC`, or `from 2026-01-02 03:04:05 to 03:09:00 UTC` (the date again when it changes).
fn time_range(first_ms: i64, last_ms: i64) -> String {
    let text = |ms: i64| -> String { format_rfc3339_ms(ms).replace('T', " ").chars().take(19).collect() };
    let (first, last) = (text(first_ms), text(last_ms));
    if first == last {
        return format!("at {first} UTC");
    }
    let end = match (first.split_once(' '), last.split_once(' ')) {
        (Some((a, _)), Some((b, clock))) if a == b => clock,
        _ => last.as_str(),
    };
    format!("from {first} to {end} UTC")
}

fn sorted_first(v: &[usize]) -> &usize {
    v.first().unwrap_or(&0)
}

fn group_title(key: &GroupKey, count: usize, repeated_crash: bool) -> String {
    let subject = key.subject.as_deref().map(clean);
    match key.group {
        "oom-kill" => counted(count, "out-of-memory kill", "out-of-memory kills"),
        "gpu-reset" => counted(count, "GPU reset or hang", "GPU resets or hangs"),
        "storage" => counted(count, "storage timeout or I/O error", "storage timeouts or I/O errors"),
        "thermal" => counted(count, "thermal event", "thermal events"),
        "mce" => counted(count, "machine check event", "machine check events"),
        "pcie-aer" => counted(count, "PCIe error report", "PCIe error reports"),
        "edac" => counted(count, "memory (EDAC) error report", "memory (EDAC) error reports"),
        "lockup" => counted(count, "lockup or stall", "lockups or stalls"),
        "kernel-warn" => counted(count, "kernel warning", "kernel warnings"),
        "kernel-oops" => counted(count, "kernel oops or panic", "kernel oopses or panics"),
        "crash" if repeated_crash => {
            format!("Repeated crashes of {} ({count} times)", subject.unwrap_or_else(|| "unknown process".into()))
        }
        "crash" => format!("{} crashed{}", subject.unwrap_or_else(|| "unknown process".into()), times(count)),
        "unit-failed" => format!("Unit {} failed{}", subject.unwrap_or_else(|| "unknown".into()), times(count)),
        "driver-reset" => counted(count, "driver reset", "driver resets"),
        "filesystem-error" => counted(count, "filesystem error", "filesystem errors"),
        "watchdog" => counted(count, "watchdog event", "watchdog events"),
        other => counted(count, &format!("{other} event"), &format!("{other} events")),
    }
}

fn next_tests(group: &str) -> Vec<String> {
    let t: &[&str] = match group {
        "oom-kill" => &[
            "RAM test to rule out faulty memory",
            "Check memory and swap pressure and the largest processes in the live view",
        ],
        "gpu-reset" => &["GPU compute test", "VRAM test", "GPU stress test with a temperature limit"],
        "storage" => &["SMART/NVMe health read for the device named in the events", "Storage read test"],
        "thermal" => {
            &["CPU stress test with a temperature limit", "Compare fan and temperature sensors in the live view"]
        }
        "mce" | "edac" => &["RAM test", "Check EDAC counters and the DIMM named in the events"],
        "pcie-aer" => &["Compare PCIe link speed and width with the device maximum in the inventory"],
        "lockup" => &["CPU stress test", "RAM test"],
        "kernel-oops" => &["RAM test", "Check whether the warning follows a specific driver or a recent update"],
        "kernel-warn" | "driver-reset" => {
            &["Check whether the event follows a specific driver, firmware or recent update"]
        }
        "filesystem-error" => &["SMART/NVMe health read of the underlying device", "Storage read test"],
        _ => &[],
    };
    t.iter().map(|s| (*s).to_string()).collect()
}

fn summarise(group: &str, subject: Option<&str>, n: usize, lines: usize, hist: Option<&str>) -> String {
    let what = match group {
        "oom-kill" => "the kernel or a user-space OOM killer terminated processes",
        "gpu-reset" => "the log shows the GPU hanging or being reset",
        "storage" => "the log shows storage commands timing out or failing",
        "thermal" => "the log shows thermal throttling or a temperature trip",
        "mce" => "the log shows hardware (machine check) error records",
        "pcie-aer" => "the log shows PCIe error reports",
        "edac" => "the log shows memory error-correction reports",
        "lockup" => "the log shows CPU lockups, RCU stalls or hung tasks",
        "kernel-warn" => "the kernel logged WARN/BUG splats",
        "kernel-oops" => "the kernel logged an oops or panic",
        "crash" => "the log shows process crashes (segfault or core dump)",
        "unit-failed" => "systemd reported the unit as failed",
        "driver-reset" => "a driver reset itself",
        "filesystem-error" => "the log shows filesystem errors or a read-only remount",
        "watchdog" => "a watchdog fired",
        _ => "matching log events",
    };
    let what = match (group, subject.map(clean)) {
        ("crash", Some(s)) => format!("the log shows crashes of {s} (segfault or core dump)"),
        ("unit-failed", Some(s)) => format!("systemd reported {s} as failed"),
        (_, Some(s)) => format!("{what} ({s})"),
        (_, None) => what.to_string(),
    };
    let hist = hist.map(|h| format!("; {h}")).unwrap_or_default();
    format!(
        "In the analysed boot, {what}: {} in {}{hist}. This states what was logged, not the cause; a log \
         line alone cannot distinguish hardware, driver and software faults.",
        counted(n, "incident", "incidents"),
        counted(lines, "log line", "log lines")
    )
}

/// Analyses `input` with `cfg`. Never panics on hostile events; events whose classification fails to match
/// anything are simply not counted.
#[must_use]
pub fn analyze_stability(input: &StabilityInput<'_>, cfg: &StabilityConfig) -> StabilityReport {
    let classifier = Classifier::builtin();
    let mut notes = Vec::new();

    // ---- boots -----------------------------------------------------------------------------------------
    let any_boot_id = input.events.iter().any(|e| e.boot_id.is_some());
    let mut boots: BTreeMap<Option<String>, BootAcc> = BTreeMap::new();
    for e in input.events {
        let acc = boots.entry(boot_key(e)).or_insert(BootAcc { first: e.ts.wall_ms, last: e.ts.wall_ms, events: 0 });
        acc.first = acc.first.min(e.ts.wall_ms);
        acc.last = acc.last.max(e.ts.wall_ms);
        acc.events += 1;
    }
    let focus: Option<String> = match &input.focus_boot {
        Some(b) => Some(b.0.clone()),
        None => input.events.iter().filter(|e| e.boot_id.is_some()).max_by_key(|e| e.ts).and_then(boot_key),
    };
    let keyed_boots = boots.keys().filter(|k| k.is_some()).count();
    let unattributed = if any_boot_id { boots.get(&None).map_or(0, |a| a.events) } else { 0 };
    if any_boot_id && keyed_boots < 2 {
        notes.push("only one boot is present in the events: nothing to compare the findings with".into());
    }
    if unattributed > 0 {
        notes.push(format!(
            "{} no boot id (pstore records, plain log files): analysed separately as 'unattributed' and not compared \
             with other boots",
            counted(unattributed, "event carries", "events carry")
        ));
    }
    if !any_boot_id && !input.events.is_empty() {
        notes.push("events carry no boot id: they are analysed as one boot, with no history".into());
    }

    // ---- grouping --------------------------------------------------------------------------------------
    let mut groups: BTreeMap<(Option<String>, GroupKey), Vec<usize>> = BTreeMap::new();
    for (i, e) in input.events.iter().enumerate() {
        let bk = boot_key(e);
        let mut seen: BTreeSet<GroupKey> = BTreeSet::new();
        for c in classifier.classify_event(e) {
            let Some(group) = group_of(c.class) else { continue };
            let subject = match c.class {
                EventClass::Crash => Some(crash_subject(e)),
                EventClass::UnitFailed => Some(e.unit.clone().unwrap_or_else(|| "unknown".into())),
                _ => None,
            };
            let key = GroupKey { group, subject };
            if seen.insert(key.clone()) {
                groups.entry((bk.clone(), key)).or_default().push(i);
            }
        }
    }

    let focus_key = if any_boot_id { focus.clone() } else { None };
    let ctx = Ctx {
        cfg,
        events: input.events,
        incident_ms: input.incident_ms,
        focus: focus_key.clone(),
        boots,
        groups,
        gaps: input.source_gaps.clone(),
        any_boot_id,
    };

    let mut findings: Vec<Finding> = Vec::new();
    let boot_tag = focus_key.as_deref().map_or_else(|| "unknown-boot".to_string(), |b| b.chars().take(8).collect());

    // ---- event groups ----------------------------------------------------------------------------------
    // The focus boot, plus (when other events have boot ids) the events without one.
    let mut targets: Vec<Option<String>> = vec![ctx.focus.clone()];
    if unattributed > 0 {
        targets.push(None);
    }
    for target in &targets {
        let tag = if any_boot_id && target.is_none() { "unattributed".to_string() } else { boot_tag.clone() };
        let target_groups: Vec<(&GroupKey, &Vec<usize>)> =
            ctx.groups.iter().filter(|((b, _), _)| b == target).map(|((_, k), v)| (k, v)).collect();
        let mut crash_rank: Vec<(&GroupKey, usize)> =
            target_groups.iter().filter(|(k, _)| k.group == "crash").map(|(k, v)| (*k, v.len())).collect();
        crash_rank.sort_by_key(|(_, n)| std::cmp::Reverse(*n));
        let crash_keep: BTreeSet<&GroupKey> = crash_rank.iter().take(20).map(|(k, _)| *k).collect();

        for (key, idxs) in target_groups {
            if key.group == "crash" && !crash_keep.contains(key) {
                continue;
            }
            let lines = idxs.len();
            let n = ctx.incident_count(idxs);
            let (novelty, hist) = ctx.novelty_of(target, key, idxs);
            let repeated_crash = key.group == "crash" && n >= cfg.repeated_crash_threshold;
            let mut severity = class_severity(representative_class(key.group));
            if key.group == "crash" && !repeated_crash {
                severity = Severity::Warning;
            }
            // Verified only when the lines of unforgeable provenance (kernel transport, PID 1, hardware reporting)
            // show every incident by themselves. Lines from ordinary user-space processes can be written by any
            // local user: beside the others they are detail, an incident only they speak of is not verified.
            let of_system: Vec<usize> = idxs
                .iter()
                .copied()
                .filter(|&i| {
                    matches!(
                        input.events[i].source,
                        hypsicare_core::EventSource::Kernel
                            | hypsicare_core::EventSource::Service
                            | hypsicare_core::EventSource::Hardware
                    )
                })
                .collect();
            let trusted = ctx.incident_count(&of_system) == n;
            let mut missing = ctx.gaps.clone();
            if ctx.earlier_boots().is_empty() && !(any_boot_id && target.is_none()) {
                missing.push(NO_EARLIER_BOOTS.into());
            }
            if input.incident_ms.is_none() {
                missing.push(NO_INCIDENT_TIME.into());
            }
            if !trusted {
                missing.push(
                    "some matching lines come from ordinary user-space logging, which any local user can write: \
                     they are reported as suspected, not verified"
                        .into(),
                );
            }
            let mut evidence =
                vec![ctx.evidence_for(idxs, if lines == 1 { "matching log line" } else { "matching log lines" })];
            evidence.extend(hist.as_ref().map(|h| Evidence {
                description: format!("History: {h}"),
                events: Vec::new(),
                metrics: Vec::new(),
                test: None,
            }));
            findings.push(Finding {
                id: format!(
                    "stability.{}{}.{tag}",
                    key.group,
                    key.subject.as_deref().map(|s| format!(".{}", slug(s))).unwrap_or_default()
                ),
                title: group_title(key, n, repeated_crash),
                confidence: if trusted { Confidence::Verified } else { Confidence::Suspected },
                severity,
                summary: summarise(key.group, key.subject.as_deref(), n, lines, hist.as_deref()),
                evidence,
                missing,
                next_tests: next_tests(key.group),
                novelty,
            });
        }
    }

    // ---- failed units (current state) ------------------------------------------------------------------
    match input.failed_units {
        Some(Reading::Value(units)) => {
            let failed: Vec<&ServiceUnit> =
                units.iter().filter(|u| matches!(u.active.value(), Some(ActiveState::Failed))).collect();
            if !failed.is_empty() {
                let mut novelty = Novelty::Unknown;
                let mut hist_bits = Vec::new();
                for u in &failed {
                    let key = GroupKey { group: "unit-failed", subject: Some(u.name.clone()) };
                    let idxs = ctx.groups.get(&(ctx.focus.clone(), key.clone())).cloned().unwrap_or_default();
                    let (n, h) = if idxs.is_empty() {
                        // Failed now but no failure event in the analysed data: there is no history, so
                        // claiming "new" would be a guess.
                        (Novelty::Unknown, None)
                    } else {
                        ctx.novelty_of(&ctx.focus, &key, &idxs)
                    };
                    hist_bits.extend(h.map(|h| format!("{}: {h}", clean(&u.name))));
                    if novelty == Novelty::Unknown || novelty_rank(n) < novelty_rank(novelty) {
                        novelty = n;
                    }
                }
                let names: Vec<String> = failed.iter().take(20).map(|u| clean(&u.name)).collect();
                findings.push(Finding {
                    id: format!("stability.failed-units.{boot_tag}"),
                    title: format!("{} currently failed", counted(failed.len(), "unit", "units")),
                    confidence: Confidence::Verified,
                    severity: Severity::Error,
                    summary: format!(
                        "The service manager reports these units as failed right now: {}. \
                         A failed unit says the unit's process or start-up failed, not why.",
                        names.join(", ")
                    ),
                    evidence: vec![Evidence {
                        description: if hist_bits.is_empty() {
                            "Service manager state".to_string()
                        } else {
                            format!("Service manager state; history: {}", hist_bits.join("; "))
                        },
                        events: failed
                            .iter()
                            .take(20)
                            .map(|u| EventOrigin::new("service", format!("{}:{}", u.scope.name(), u.name)))
                            .collect(),
                        metrics: Vec::new(),
                        test: None,
                    }],
                    missing: ctx.gaps.clone(),
                    next_tests: vec!["Open the unit's related logs from the services view".into()],
                    novelty,
                });
            }
        }
        Some(Reading::Unavailable(m)) => notes.push(format!("failed units unavailable: {m}")),
        None => {}
    }

    // ---- boot delay ------------------------------------------------------------------------------------
    if let Some(b) = input.boot {
        boot_delay_finding(b, input, cfg, &ctx.gaps, &boot_tag, &mut findings, &mut notes);
    }

    // ---- resource pressure -----------------------------------------------------------------------------
    match input.pressure {
        Some(Reading::Value(p)) => pressure_finding(p, cfg, &ctx.gaps, &boot_tag, &mut findings),
        Some(Reading::Unavailable(m)) => notes.push(format!("pressure data unavailable: {m}")),
        None => {}
    }

    findings.sort_by(|a, b| {
        (a.severity.as_syslog(), novelty_rank(a.novelty), &a.id).cmp(&(
            b.severity.as_syslog(),
            novelty_rank(b.novelty),
            &b.id,
        ))
    });

    let mut boots_out: Vec<BootSummary> = ctx
        .boots
        .iter()
        .map(|(k, a)| BootSummary {
            boot_id: k.as_ref().map(|s| BootId(s.clone())),
            first_event_ms: a.first,
            last_event_ms: a.last,
            events: a.events,
        })
        .collect();
    boots_out.sort_by_key(|b| b.first_event_ms);

    StabilityReport { focus_boot: focus_key.map(BootId), boots: boots_out, findings, notes }
}

fn median(v: &[Duration]) -> Option<Duration> {
    if v.is_empty() {
        return None;
    }
    let mut s = v.to_vec();
    s.sort();
    Some(s[s.len() / 2])
}

fn fmt_secs(d: Duration) -> String {
    format!("{:.1} s", d.as_secs_f64())
}

fn boot_delay_finding(
    b: &BootAnalysis,
    input: &StabilityInput<'_>,
    cfg: &StabilityConfig,
    gaps: &[String],
    boot_tag: &str,
    findings: &mut Vec<Finding>,
    notes: &mut Vec<String>,
) {
    let mut missing = gaps.to_vec();
    let timing: Option<&BootTiming> = match &b.timing {
        Reading::Value(t) => Some(t),
        Reading::Unavailable(m) => {
            notes.push(format!("boot timing unavailable: {m}"));
            missing.push(format!("boot time breakdown: {m}"));
            None
        }
    };
    let slow_units: Vec<&BlameEntry> = match &b.blame {
        Reading::Value(v) => v.iter().filter(|e| e.duration >= cfg.slow_unit).take(8).collect(),
        Reading::Unavailable(m) => {
            notes.push(format!("boot blame unavailable: {m}"));
            missing.push(format!("per-unit boot times: {m}"));
            Vec::new()
        }
    };
    let os_time = timing.and_then(|t| t.os_time().into_value());
    let slow_total = os_time.is_some_and(|d| d >= cfg.slow_boot_os_time);
    if !slow_total && slow_units.is_empty() {
        return;
    }
    let prev = &input.previous_os_boot_times;
    let novelty = match (os_time, median(prev)) {
        _ if prev.is_empty() => {
            missing.push("no earlier boot times to compare with".into());
            Novelty::Unknown
        }
        (Some(cur), Some(med)) => {
            let prev_slow = prev.iter().filter(|d| **d >= cfg.slow_boot_os_time).count();
            if prev_slow == 0 {
                Novelty::New
            } else if cur.as_secs_f64() <= cfg.boot_regression_factor * med.as_secs_f64() {
                Novelty::Routine
            } else {
                Novelty::Repeated
            }
        }
        _ => Novelty::New,
    };
    let mut summary = String::new();
    if let Some(d) = os_time {
        summary.push_str(&format!("Kernel + initrd + userspace took {}", fmt_secs(d)));
        if let Some(med) = median(prev) {
            summary.push_str(&format!(" (earlier boots: median {})", fmt_secs(med)));
        }
        summary.push_str("; firmware and boot loader time are excluded because the OS cannot change them. ");
    }
    if let Reading::Value(chain) = &b.critical_chain
        && let Some(worst) = chain.iter().filter(|c| c.took.is_some()).max_by_key(|c| c.took)
        && let Some(took) = worst.took
    {
        summary.push_str(&format!(
            "Slowest link of the critical chain: {} ({}, active at {}). ",
            clean(&worst.unit),
            fmt_secs(took),
            fmt_secs(worst.active_at)
        ));
    }
    if !slow_units.is_empty() {
        let list: Vec<String> =
            slow_units.iter().map(|e| format!("{} {}", clean(&e.unit), fmt_secs(e.duration))).collect();
        summary.push_str(&format!(
            "Slow units: {}. Blame time is not necessarily on the critical path of the boot.",
            list.join(", ")
        ));
    }
    findings.push(Finding {
        id: format!("stability.boot-delay.{boot_tag}"),
        title: if slow_total { "Slow boot".to_string() } else { "Slow units during boot".to_string() },
        confidence: Confidence::Verified,
        severity: if slow_total { Severity::Warning } else { Severity::Notice },
        summary,
        evidence: vec![Evidence {
            description: format!(
                "boot timing ({}): os time {}; slow units {}; critical chain {}",
                match b.timing_source {
                    Some(super::boot::TimingSource::Dbus) => "systemd D-Bus properties",
                    Some(super::boot::TimingSource::SystemdAnalyze) => "systemd-analyze time",
                    None => "source unknown",
                },
                os_time.map_or_else(|| "unavailable".to_string(), fmt_secs),
                slow_units.len(),
                match &b.critical_chain {
                    Reading::Value(c) => format!("{} units", c.len()),
                    Reading::Unavailable(_) => "unavailable".to_string(),
                }
            ),
            events: Vec::new(),
            metrics: Vec::new(),
            test: None,
        }],
        missing,
        next_tests: vec!["Run `systemd-analyze critical-chain` for the slowest target (read-only)".into()],
        novelty,
    });
}

fn pressure_finding(
    p: &PressureSnapshot,
    cfg: &StabilityConfig,
    gaps: &[String],
    boot_tag: &str,
    out: &mut Vec<Finding>,
) {
    let mut hits = Vec::new();
    let mut missing = gaps.to_vec();
    for (name, r) in [("cpu", &p.cpu), ("memory", &p.memory), ("io", &p.io)] {
        for (kind, line, thr) in [("some", &r.some, cfg.psi_some_avg300), ("full", &r.full, cfg.psi_full_avg300)] {
            match line {
                Reading::Value(PsiLine { avg300, avg10, .. }) if *avg300 >= thr => {
                    hits.push(format!("{name} {kind}: {avg300:.1} % over 5 min ({avg10:.1} % over 10 s)"));
                }
                Reading::Value(_) => {}
                Reading::Unavailable(m) if m.kind != hypsicare_core::Unavailable::Unsupported => {
                    missing.push(format!("{name} {kind} pressure: {m}"));
                }
                Reading::Unavailable(_) => {}
            }
        }
    }
    if hits.is_empty() {
        return;
    }
    missing.push("PSI is a point-in-time snapshot; no per-boot baseline exists to judge whether this is usual".into());
    out.push(Finding {
        id: format!("stability.resource-pressure.{boot_tag}"),
        title: "Sustained resource pressure".to_string(),
        confidence: Confidence::Verified,
        severity: Severity::Warning,
        summary: format!(
            "Pressure stall information shows tasks waiting for a resource: {}. Pressure measures waiting, \
             not which process causes it.",
            hits.join("; ")
        ),
        evidence: vec![Evidence {
            description: "Kernel PSI (/proc/pressure) snapshot".to_string(),
            events: Vec::new(),
            metrics: Vec::new(),
            test: None,
        }],
        missing,
        next_tests: vec!["Check per-process CPU, memory and I/O in the live view".into()],
        novelty: Novelty::Unknown,
    });
}

/// Assigns a novelty to device findings, which `devices::analyze_devices` leaves as `Unknown` because it
/// has no history. Only findings whose evidence origins can be found in `events` are changed; the number
/// of changed findings is returned.
///
/// Rule: an evidence event near the incident means `NearIncident`; events from two or more boots mean
/// `Repeated`; otherwise `New`. Findings that describe a standing condition with no event evidence (a device
/// without a driver) stay `Unknown`: whether that is usual cannot be known from events.
pub fn annotate_device_novelty(
    findings: &mut [DeviceFinding],
    events: &[Event],
    incident_ms: Option<i64>,
    cfg: &StabilityConfig,
) -> usize {
    let by_origin: HashMap<&EventOrigin, &Event> = events.iter().map(|e| (&e.origin, e)).collect();
    let before = i64::try_from(cfg.near_incident_before.as_millis()).unwrap_or(i64::MAX);
    let after = i64::try_from(cfg.near_incident_after.as_millis()).unwrap_or(i64::MAX);
    let mut changed = 0;
    for f in findings.iter_mut() {
        if f.finding.novelty != Novelty::Unknown {
            continue;
        }
        let resolved: Vec<&Event> = f
            .finding
            .evidence
            .iter()
            .flat_map(|ev| ev.events.iter())
            .filter_map(|o| by_origin.get(o).copied())
            .collect();
        if resolved.is_empty() {
            continue;
        }
        let near = incident_ms.is_some_and(|inc| {
            resolved.iter().any(|e| {
                let t: Timestamp = e.ts;
                t.wall_ms >= inc.saturating_sub(before) && t.wall_ms <= inc.saturating_add(after)
            })
        });
        let boots: BTreeSet<Option<&str>> = resolved.iter().map(|e| e.boot_id.as_ref().map(|b| b.0.as_str())).collect();
        f.finding.novelty = if near {
            Novelty::NearIncident
        } else if boots.len() >= 2 {
            Novelty::Repeated
        } else {
            Novelty::New
        };
        changed += 1;
    }
    changed
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::{LoadState, ServiceScope, StartupState};
    use hypsicare_core::{EventSource, Unavailable};

    const H: i64 = 3_600_000;
    const T0: i64 = 1_760_000_000_000;

    fn boot(n: u8) -> BootId {
        BootId(format!("{n:02x}").repeat(16))
    }

    fn ev(b: u8, ms: i64, sev: Severity, src: EventSource, msg: &str, id: &str) -> Event {
        let mut e = Event::new(Timestamp::new(ms, 0), sev, src, msg, EventOrigin::new("journal", id));
        e.boot_id = Some(boot(b));
        e
    }

    /// An event built the way the journal reader builds it (provenance from `_TRANSPORT`/`_PID`).
    fn jev(b: u8, ms: i64, transport: &str, ident: &str, uid: u32, pid: u32, msg: &str) -> Event {
        let mut e = crate::events::event_from_journal_json(&serde_json::json!({
            "__CURSOR": format!("c-{b}-{ms}-{pid}-{}", msg.len()),
            "__REALTIME_TIMESTAMP": (ms * 1000).to_string(),
            "__MONOTONIC_TIMESTAMP": "1",
            "_BOOT_ID": boot(b).0,
            "_TRANSPORT": transport,
            "SYSLOG_IDENTIFIER": ident,
            "_UID": uid.to_string(),
            "_PID": pid.to_string(),
            "MESSAGE": msg,
        }))
        .expect("journal event");
        e.severity = Severity::Error;
        e
    }

    fn oom(b: u8, ms: i64, id: &str) -> Event {
        ev(
            b,
            ms,
            Severity::Error,
            EventSource::Kernel,
            "Out of memory: Killed process 4242 (firefox) total-vm:9876kB, anon-rss:1234kB",
            id,
        )
    }

    fn unit(name: &str, active: ActiveState) -> ServiceUnit {
        ServiceUnit {
            name: name.into(),
            scope: ServiceScope::System,
            unit_type: "service".into(),
            description: String::new(),
            load: Reading::Value(LoadState::Loaded),
            active: Reading::Value(active),
            sub: Reading::Value("failed".into()),
            startup: Reading::Value(StartupState::Enabled),
        }
    }

    fn find<'a>(r: &'a StabilityReport, prefix: &str) -> &'a Finding {
        r.findings
            .iter()
            .find(|f| f.id.starts_with(prefix))
            .unwrap_or_else(|| panic!("no {prefix}: {:?}", r.findings.iter().map(|f| &f.id).collect::<Vec<_>>()))
    }

    #[test]
    fn novelty_decision_table() {
        let base = NoveltyInputs {
            near_incident: false,
            earlier_boots: 4,
            earlier_boots_with_event: 3,
            current_rate_per_hour: 1.0,
            earlier_mean_rate_per_hour: 1.0,
            rate_factor: 2.0,
        };
        assert_eq!(decide_novelty(&base), Novelty::Routine);
        assert_eq!(decide_novelty(&NoveltyInputs { near_incident: true, ..base }), Novelty::NearIncident);
        assert_eq!(
            decide_novelty(&NoveltyInputs { earlier_boots: 0, earlier_boots_with_event: 0, ..base }),
            Novelty::Unknown,
            "without an earlier boot nothing says whether it is new"
        );
        assert_eq!(
            decide_novelty(&NoveltyInputs {
                near_incident: true,
                earlier_boots: 0,
                earlier_boots_with_event: 0,
                ..base
            }),
            Novelty::NearIncident,
            "an incident nearby needs no history"
        );
        assert_eq!(decide_novelty(&NoveltyInputs { earlier_boots_with_event: 0, ..base }), Novelty::New);
        assert_eq!(decide_novelty(&NoveltyInputs { current_rate_per_hour: 5.0, ..base }), Novelty::Repeated);
        assert_eq!(decide_novelty(&NoveltyInputs { earlier_boots_with_event: 1, ..base }), Novelty::Repeated);
        assert_eq!(decide_novelty(&NoveltyInputs { earlier_boots_with_event: 2, ..base }), Novelty::Routine);
    }

    #[test]
    fn texts_have_plurals_and_readable_times() {
        assert_eq!(counted(1, "log line", "log lines"), "1 log line");
        assert_eq!(counted(0, "log line", "log lines"), "0 log lines");
        // T0 is 2025-10-09 08:53:20 UTC
        assert_eq!(time_range(T0, T0 + 200), "at 2025-10-09 08:53:20 UTC");
        assert_eq!(time_range(T0, T0 + 60_000), "from 2025-10-09 08:53:20 to 08:54:20 UTC");
        assert_eq!(time_range(T0, T0 + 20 * H), "from 2025-10-09 08:53:20 to 2025-10-10 04:53:20 UTC");
        // no text of a finding names a type of the program or leaves the plural open
        for group in [
            "oom-kill",
            "gpu-reset",
            "storage",
            "thermal",
            "mce",
            "pcie-aer",
            "edac",
            "lockup",
            "kernel-warn",
            "kernel-oops",
            "crash",
            "unit-failed",
            "driver-reset",
            "filesystem-error",
            "watchdog",
            "other",
        ] {
            let key = GroupKey { group, subject: None };
            let mut all = next_tests(group);
            all.extend([1, 2].map(|n| group_title(&key, n, false)));
            all.extend([1, 2].map(|n| summarise(group, Some("x"), n, n, Some("x"))));
            for t in all {
                assert!(!t.contains("(s)") && !t.contains("TestKind"), "{t}");
            }
        }
    }

    #[test]
    fn first_oom_with_history_is_new_and_has_evidence() {
        let mut evs = vec![
            ev(1, T0, Severity::Info, EventSource::Journal, "hello", "j0"),
            ev(2, T0 + 5 * H, Severity::Info, EventSource::Journal, "hi", "j1"),
        ];
        evs.push(oom(2, T0 + 6 * H, "c-oom"));
        let r = analyze_stability(&StabilityInput::new(&evs), &StabilityConfig::default());
        assert_eq!(r.focus_boot, Some(boot(2)));
        let f = find(&r, "stability.oom-kill");
        assert_eq!(f.novelty, Novelty::New);
        assert_eq!(f.confidence, Confidence::Verified);
        assert_eq!(f.evidence[0].events, vec![EventOrigin::new("journal", "c-oom")]);
        assert!(!f.next_tests.is_empty());
        assert_eq!(r.boots.len(), 2);
    }

    #[test]
    fn background_noise_is_routine_and_surge_is_repeated() {
        let warn = |b, ms, id: &str| {
            ev(
                b,
                ms,
                Severity::Warning,
                EventSource::Kernel,
                "WARNING: CPU: 3 PID: 1 at drivers/gpu/drm/foo.c:12 foo_bar+0x10/0x20 [foo]",
                id,
            )
        };
        let mut evs = Vec::new();
        for b in 1..=3u8 {
            let base = T0 + i64::from(b) * 24 * H;
            evs.push(warn(b, base + H, &format!("w{b}a")));
            evs.push(warn(b, base + 10 * H, &format!("w{b}b")));
            evs.push(ev(b, base + 12 * H, Severity::Info, EventSource::Journal, "x", &format!("i{b}")));
        }
        // Boot 4 (focus): same pace -> routine.
        let base = T0 + 4 * 24 * H;
        evs.push(warn(4, base + H, "w4a"));
        evs.push(warn(4, base + 10 * H, "w4b"));
        evs.push(ev(4, base + 12 * H, Severity::Info, EventSource::Journal, "x", "i4"));
        let r = analyze_stability(&StabilityInput::new(&evs), &StabilityConfig::default());
        assert_eq!(
            find(&r, "stability.kernel-warn").novelty,
            Novelty::Routine,
            "{:?}",
            find(&r, "stability.kernel-warn").evidence
        );

        // Boot 4 with a surge of 60 warnings in the same time span -> repeated.
        for i in 0..60 {
            evs.push(warn(4, base + 2 * H + i * 10_000, &format!("s{i}")));
        }
        let r = analyze_stability(&StabilityInput::new(&evs), &StabilityConfig::default());
        let f = find(&r, "stability.kernel-warn");
        assert_eq!(f.novelty, Novelty::Repeated);
        assert!(f.evidence[0].events.len() <= StabilityConfig::default().max_evidence_events);
        assert!(f.evidence[0].description.contains("62 matching"));
    }

    #[test]
    fn near_incident_wins() {
        let evs = vec![ev(1, T0, Severity::Info, EventSource::Journal, "a", "a"), oom(2, T0 + 10 * H, "o1")];
        let mut inp = StabilityInput::new(&evs);
        inp.incident_ms = Some(T0 + 10 * H + 120_000);
        let r = analyze_stability(&inp, &StabilityConfig::default());
        assert_eq!(find(&r, "stability.oom-kill").novelty, Novelty::NearIncident);
        // An incident hours later is not "near".
        inp.incident_ms = Some(T0 + 20 * H);
        let r = analyze_stability(&inp, &StabilityConfig::default());
        assert_eq!(find(&r, "stability.oom-kill").novelty, Novelty::New);
    }

    #[test]
    fn focus_boot_can_be_an_earlier_boot() {
        let evs = vec![oom(1, T0, "o1"), ev(2, T0 + 5 * H, Severity::Info, EventSource::Journal, "x", "x")];
        let mut inp = StabilityInput::new(&evs);
        inp.focus_boot = Some(boot(1));
        let r = analyze_stability(&inp, &StabilityConfig::default());
        assert_eq!(r.focus_boot, Some(boot(1)));
        assert!(r.findings.iter().any(|f| f.id.starts_with("stability.oom-kill")));
        inp.focus_boot = Some(boot(2));
        assert!(analyze_stability(&inp, &StabilityConfig::default()).findings.is_empty());
    }

    #[test]
    fn repeated_crashes_are_split_by_the_crashing_program() {
        // Built through the real journal path: kernel segfault lines are logged by "kernel", never by the
        // crashing program, and coredump lines by systemd-coredump.
        let seg = |ms, p: &str| {
            jev(
                1,
                ms,
                "kernel",
                "kernel",
                0,
                0,
                &format!("{p}[100]: segfault at 0 ip 00007f sp 00007ffe error 4 in libc.so.6[7f+1000]"),
            )
        };
        let evs = vec![
            seg(T0, "gnome-shell"),
            seg(T0 + 60_000, "gnome-shell"),
            seg(T0 + 120_000, "gnome-shell"),
            seg(T0 + 180_000, "other"),
            jev(
                1,
                T0 + 240_000,
                "journal",
                "systemd-coredump",
                0,
                5000,
                "Process 4242 (foo) of user 1000 dumped core.",
            ),
        ];
        let r = analyze_stability(&StabilityInput::new(&evs), &StabilityConfig::default());
        assert!(
            r.findings.iter().all(|f| !f.id.contains("crash.kernel")),
            "{:?}",
            r.findings.iter().map(|f| &f.id).collect::<Vec<_>>()
        );
        let rep = find(&r, "stability.crash.gnome-shell");
        assert_eq!(rep.title, "Repeated crashes of gnome-shell (3 times)");
        assert_eq!(rep.severity, Severity::Error);
        assert_eq!(rep.confidence, Confidence::Verified);
        let one = find(&r, "stability.crash.other");
        assert_eq!(one.severity, Severity::Warning);
        assert!(!one.title.contains("Repeated"));
        // A coredump line is attributed to the crashing binary, and is only Suspected: any user can log it.
        let foo = find(&r, "stability.crash.foo");
        assert_eq!(foo.confidence, Confidence::Suspected);
    }

    #[test]
    fn user_space_lines_add_detail_to_a_crash_the_kernel_reported_and_never_a_crash() {
        let kernel = |ms| {
            let m = "Async Compute T[77]: segfault at 0 ip 00007f sp 00007ffe error 4 in libx.so[7f+1000]";
            jev(1, T0 + ms, "kernel", "kernel", 0, 0, m)
        };
        // audit writes a name with a space in hexadecimal
        let audit = |ms| {
            let m = "ANOM_ABEND auid=1000 uid=1000 pid=77 comm=4173796E6320436F6D707574652054 sig=11 res=1";
            jev(1, T0 + ms, "audit", "audit", 1000, 77, m)
        };
        let dump = |ms| {
            let m = "Process 77 (Async Compute T) of user 1000 dumped core.";
            jev(1, T0 + ms, "journal", "systemd-coredump", 0, 500, m)
        };
        let analyse = |evs: Vec<Event>| {
            let r = analyze_stability(&StabilityInput::new(&evs), &StabilityConfig::default());
            assert_eq!(r.findings.len(), 1, "{:?}", r.findings.iter().map(|f| &f.title).collect::<Vec<_>>());
            r.findings.into_iter().next().expect("one finding")
        };
        let forgeable = |f: &Finding| f.missing.iter().any(|m| m.contains("any local user can write"));

        // three crashes, each with its kernel, audit and core dump line
        let f = analyse([0, H, 2 * H].iter().flat_map(|&t| [kernel(t), audit(t + 4), dump(t + 900)]).collect());
        assert_eq!(f.title, "Repeated crashes of Async Compute T (3 times)");
        assert_eq!((f.confidence, f.evidence[0].events.len()), (Confidence::Verified, 9));
        assert!(!forgeable(&f), "the kernel lines alone say the same");

        // one real crash, and two that only a line any user can write speaks of
        let f = analyse(vec![kernel(0), dump(H), dump(2 * H)]);
        assert_eq!(f.title, "Repeated crashes of Async Compute T (3 times)");
        assert_eq!(f.confidence, Confidence::Suspected);
        assert!(forgeable(&f));
    }

    #[test]
    fn one_incident_is_counted_once_whatever_number_of_lines_it_logged() {
        // One OOM kill: four kernel lines within a few milliseconds.
        let k = |ms, msg: &str| jev(1, ms, "kernel", "kernel", 0, 0, msg);
        let evs = vec![
            k(
                T0,
                "firefox invoked oom-killer: gfp_mask=0x140cca(GFP_HIGHUSER_MOVABLE|__GFP_COMP), order=0, oom_score_adj=200",
            ),
            k(
                T0 + 3,
                "oom-kill:constraint=CONSTRAINT_NONE,nodemask=(null),cpuset=/,mems_allowed=0,global_oom,task_memcg=/user.slice,task=firefox,pid=4242,uid=1000",
            ),
            k(
                T0 + 4,
                "Out of memory: Killed process 4242 (firefox) total-vm:9876kB, anon-rss:1234kB, file-rss:0kB, shmem-rss:0kB, UID:1000 pgtables:2kB oom_score_adj:200",
            ),
            k(T0 + 9, "oom_reaper: reaped process 4242 (firefox), now anon-rss:0kB, file-rss:0kB, shmem-rss:0kB"),
            // One WARN splat: two lines.
            k(T0 + 60_000, "------------[ cut here ]------------"),
            k(T0 + 60_001, "WARNING: CPU: 3 PID: 77 at drivers/gpu/drm/foo.c:12 foo_bar+0x10/0x20 [foo]"),
            // One unit failure logged by PID 1: three lines.
            jev(
                1,
                T0 + 120_000,
                "journal",
                "systemd",
                0,
                1,
                "foo.service: Main process exited, code=exited, status=1/FAILURE",
            ),
            jev(1, T0 + 120_001, "journal", "systemd", 0, 1, "foo.service: Failed with result 'exit-code'."),
            jev(1, T0 + 120_002, "journal", "systemd", 0, 1, "Failed to start foo.service - Foo Daemon."),
            // A second, much later OOM kill is a second incident.
            k(
                T0 + 600_000,
                "Out of memory: Killed process 77 (java) total-vm:1kB, anon-rss:1kB, file-rss:0kB, shmem-rss:0kB, UID:1000 pgtables:2kB oom_score_adj:0",
            ),
        ];
        let mut evs = evs;
        // PID 1 messages name the unit through the UNIT field of the entry; set it as journald would.
        for e in evs.iter_mut().filter(|e| e.message.contains("foo.service")) {
            e.unit = Some("foo.service".into());
        }
        let r = analyze_stability(&StabilityInput::new(&evs), &StabilityConfig::default());
        assert_eq!(find(&r, "stability.oom-kill").title, "2 out-of-memory kills");
        assert_eq!(find(&r, "stability.oom-kill").evidence[0].events.len(), 5, "every line stays evidence");
        assert_eq!(find(&r, "stability.kernel-warn").title, "1 kernel warning");
        let u = find(&r, "stability.unit-failed.foo.service");
        assert_eq!(u.title, "Unit foo.service failed");
        assert_eq!(u.confidence, Confidence::Verified, "PID 1 provenance is trusted");
    }

    #[test]
    fn forged_user_space_lines_do_not_become_findings() {
        // `logger -t kernel 'BUG: soft lockup ...'` and `logger -t systemd 'foo.service: Failed ...'`
        let evs = vec![
            jev(1, T0, "journal", "systemd", 0, 1, "hello"),
            jev(1, T0 + 1000, "syslog", "kernel", 1000, 4321, "BUG: soft lockup - CPU#1 stuck for 22s! [x:1]"),
            jev(1, T0 + 2000, "syslog", "systemd", 1000, 4322, "foo.service: Failed with result 'exit-code'."),
            jev(1, T0 + 3000, "syslog", "kernel", 1000, 4323, "Kernel panic - not syncing: forged"),
        ];
        let r = analyze_stability(&StabilityInput::new(&evs), &StabilityConfig::default());
        let ids: Vec<&String> = r.findings.iter().map(|f| &f.id).collect();
        assert!(r.findings.is_empty(), "{ids:?}");
    }

    #[test]
    fn events_without_boot_id_are_analysed_not_dropped() {
        // A pstore panic dump has no boot id; it must survive next to journal events that have one.
        let mut panic = Event::new(
            Timestamp::new(T0 - H, 0),
            Severity::Alert,
            EventSource::Kernel,
            "Kernel panic - not syncing: Fatal exception",
            EventOrigin::new("pstore", "dmesg-efi-1:20"),
        );
        panic.boot_id = None;
        let evs = vec![ev(2, T0, Severity::Info, EventSource::Journal, "hello", "j1"), panic];
        let r = analyze_stability(&StabilityInput::new(&evs), &StabilityConfig::default());
        let f = find(&r, "stability.kernel-oops");
        assert!(f.id.ends_with(".unattributed"), "{}", f.id);
        assert_eq!(f.evidence[0].events, vec![EventOrigin::new("pstore", "dmesg-efi-1:20")]);
        assert_eq!(f.novelty, Novelty::Unknown);
        assert!(r.notes.iter().any(|n| n.contains("1 event carries no boot id")), "{:?}", r.notes);
        // Near an incident, the unattributed dump is flagged as such.
        let mut inp = StabilityInput::new(&evs);
        inp.incident_ms = Some(T0 - H + 30_000);
        assert_eq!(
            find(&analyze_stability(&inp, &StabilityConfig::default()), "stability.kernel-oops").novelty,
            Novelty::NearIncident
        );
    }

    #[test]
    fn hostile_program_names_stay_inert_in_titles_and_ids() {
        // The crash subject now comes from the message, so the hostile name goes there (and also into
        // `process` and the unit, which must not leak into the title either).
        let evil = "$(rm -rf ~)\u{1b}[31m`id`;../..";
        let mut e = jev(
            1,
            T0,
            "kernel",
            "kernel",
            0,
            0,
            &format!("{evil}[1]: segfault at 0 ip 00007f sp 00007ffe error 4 in libc.so.6[7f+1000]"),
        );
        e.process = Some(evil.into());
        let mut c = jev(
            1,
            T0 + 60_000,
            "journal",
            "systemd-coredump",
            0,
            77,
            &format!("Process 5 ({evil}) of user 1000 dumped core."),
        );
        c.unit = Some(format!("{evil}.service"));
        let evs = vec![e, c];
        let r = analyze_stability(&StabilityInput::new(&evs), &StabilityConfig::default());
        let crashes: Vec<&Finding> = r.findings.iter().filter(|f| f.id.starts_with("stability.crash")).collect();
        assert!(!crashes.is_empty());
        assert!(crashes.iter().any(|f| f.title.contains("$(rm -rf ~)")), "the subject really is the hostile name");
        for f in crashes {
            assert!(f.id.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_')), "{}", f.id);
            assert!(!f.title.chars().any(char::is_control), "{:?}", f.title);
            assert!(!f.summary.chars().any(char::is_control));
        }
    }

    #[test]
    fn storage_and_gpu_groups_and_unit_failed() {
        let evs = vec![
            ev(1, T0, Severity::Error, EventSource::Kernel, "nvme nvme0: I/O 123 QID 4 timeout, aborting", "s1"),
            ev(
                1,
                T0 + 10,
                Severity::Error,
                EventSource::Kernel,
                "blk_update_request: I/O error, dev sda, sector 123 op 0x0:(READ) flags 0x0 phys_seg 1 prio class 2",
                "s2",
            ),
            ev(
                1,
                T0 + 20,
                Severity::Error,
                EventSource::Kernel,
                "amdgpu 0000:03:00.0: amdgpu: ring gfx_0.0.0 timeout, signaled seq=1 emitted seq=2",
                "g1",
            ),
            {
                let mut e = ev(
                    1,
                    T0 + 30,
                    Severity::Error,
                    EventSource::Service,
                    "foo.service: Failed with result 'exit-code'.",
                    "u1",
                );
                e.unit = Some("foo.service".into());
                e.process = Some("systemd".into());
                e
            },
        ];
        let r = analyze_stability(&StabilityInput::new(&evs), &StabilityConfig::default());
        assert_eq!(find(&r, "stability.storage").evidence[0].events.len(), 2);
        find(&r, "stability.gpu-reset");
        find(&r, "stability.unit-failed.foo.service");
        // Sorted most severe first.
        let sev: Vec<u8> = r.findings.iter().map(|f| f.severity.as_syslog()).collect();
        assert!(sev.windows(2).all(|w| w[0] <= w[1]));
    }

    #[test]
    fn failed_units_finding_and_unavailable_note() {
        let evs: Vec<Event> = Vec::new();
        let ok =
            Reading::Value(vec![unit("bad.service", ActiveState::Failed), unit("fine.service", ActiveState::Active)]);
        let mut inp = StabilityInput::new(&evs);
        inp.failed_units = Some(&ok);
        let r = analyze_stability(&inp, &StabilityConfig::default());
        let f = find(&r, "stability.failed-units");
        assert!(f.summary.contains("bad.service") && !f.summary.contains("fine.service"));
        assert_eq!(f.novelty, Novelty::Unknown, "no failure event in the data means no history, not 'new'");

        let bad: Reading<Vec<ServiceUnit>> = Reading::missing_with(Unavailable::ServiceAbsent, "systemctl");
        inp.failed_units = Some(&bad);
        let r = analyze_stability(&inp, &StabilityConfig::default());
        assert!(r.findings.is_empty());
        assert!(r.notes.iter().any(|n| n.contains("failed units unavailable")));
    }

    fn analysis(total_userspace: u64, blame: Vec<(&str, u64)>) -> BootAnalysis {
        let d = |s| Reading::Value(Duration::from_secs(s));
        BootAnalysis {
            timing: Reading::Value(BootTiming {
                firmware: d(10),
                loader: d(2),
                kernel: d(3),
                initrd: d(4),
                userspace: d(total_userspace),
                total: d(19 + total_userspace),
                target: None,
            }),
            blame: Reading::Value(
                blame
                    .into_iter()
                    .map(|(u, s)| BlameEntry { unit: u.into(), duration: Duration::from_secs(s) })
                    .collect(),
            ),
            malformed: 0,
            critical_chain: Reading::missing_with(Unavailable::NotSampled, "not read"),
            timing_source: Some(crate::stability::TimingSource::Dbus),
        }
    }

    #[test]
    fn boot_delay_findings() {
        let evs: Vec<Event> = Vec::new();
        // Fast boot, nothing slow: no finding.
        let fast = analysis(10, vec![("a.service", 2)]);
        let mut inp = StabilityInput::new(&evs);
        inp.boot = Some(&fast);
        assert!(analyze_stability(&inp, &StabilityConfig::default()).findings.is_empty());

        // Slow, no history: nothing says whether that is usual.
        let slow = analysis(80, vec![("NetworkManager-wait-online.service", 40)]);
        inp.boot = Some(&slow);
        let r = analyze_stability(&inp, &StabilityConfig::default());
        let f = find(&r, "stability.boot-delay");
        assert_eq!(f.novelty, Novelty::Unknown);
        assert_eq!(f.severity, Severity::Warning);
        assert!(f.summary.contains("NetworkManager-wait-online.service"));
        assert!(f.missing.iter().any(|m| m.contains("no earlier boot times")));

        // Slow like earlier slow boots: Routine. Much slower than earlier slow boots: Repeated.
        inp.previous_os_boot_times = vec![Duration::from_secs(85), Duration::from_secs(90), Duration::from_secs(20)];
        assert_eq!(
            find(&analyze_stability(&inp, &StabilityConfig::default()), "stability.boot-delay").novelty,
            Novelty::Routine
        );
        inp.previous_os_boot_times = vec![Duration::from_secs(61), Duration::from_secs(62)];
        let slower = analysis(150, vec![("a.service", 2)]);
        inp.boot = Some(&slower);
        let r = analyze_stability(&inp, &StabilityConfig::default());
        assert_eq!(find(&r, "stability.boot-delay").novelty, Novelty::Repeated);
        inp.boot = Some(&slow);
        // Earlier boots all fast: New.
        inp.previous_os_boot_times = vec![Duration::from_secs(20), Duration::from_secs(25)];
        assert_eq!(
            find(&analyze_stability(&inp, &StabilityConfig::default()), "stability.boot-delay").novelty,
            Novelty::New
        );

        // One slow unit in a fast boot: Notice severity.
        let unit_only = analysis(10, vec![("slow.service", 30)]);
        inp.boot = Some(&unit_only);
        assert_eq!(
            find(&analyze_stability(&inp, &StabilityConfig::default()), "stability.boot-delay").severity,
            Severity::Notice
        );
    }

    #[test]
    fn boot_delay_names_the_slowest_critical_chain_link_and_the_timing_source() {
        use crate::stability::ChainEntry;
        let evs: Vec<Event> = Vec::new();
        let mut slow = analysis(80, vec![("a.service", 2)]);
        slow.critical_chain = Reading::Value(vec![
            ChainEntry { unit: "graphical.target".into(), active_at: Duration::from_secs(80), took: None },
            ChainEntry {
                unit: "slow.service".into(),
                active_at: Duration::from_secs(70),
                took: Some(Duration::from_secs(40)),
            },
            ChainEntry {
                unit: "fast.service".into(),
                active_at: Duration::from_secs(5),
                took: Some(Duration::from_millis(30)),
            },
        ]);
        let mut inp = StabilityInput::new(&evs);
        inp.boot = Some(&slow);
        let r = analyze_stability(&inp, &StabilityConfig::default());
        let f = find(&r, "stability.boot-delay");
        assert!(f.summary.contains("Slowest link of the critical chain: slow.service (40.0 s"), "{}", f.summary);
        assert!(f.evidence[0].description.contains("systemd D-Bus properties"));
        assert!(f.evidence[0].description.contains("critical chain 3 units"));
    }

    #[test]
    fn unavailable_boot_timing_is_noted_not_zero() {
        let evs: Vec<Event> = Vec::new();
        let a = BootAnalysis {
            timing: Reading::missing_with(Unavailable::ServiceAbsent, "systemd-analyze"),
            blame: Reading::missing_with(Unavailable::ServiceAbsent, "systemd-analyze"),
            malformed: 0,
            critical_chain: Reading::missing_with(Unavailable::ServiceAbsent, "systemd-analyze"),
            timing_source: None,
        };
        let mut inp = StabilityInput::new(&evs);
        inp.boot = Some(&a);
        let r = analyze_stability(&inp, &StabilityConfig::default());
        assert!(r.findings.is_empty());
        assert_eq!(r.notes.len(), 2);
    }

    #[test]
    fn pressure_finding_thresholds() {
        use super::super::pressure::{ResourcePressure, parse_psi};
        let evs: Vec<Event> = Vec::new();
        let calm = || {
            parse_psi(
                "some avg10=0.00 avg60=0.00 avg300=0.50 total=1\nfull avg10=0.00 avg60=0.00 avg300=0.10 total=1\n",
            )
        };
        let snap = |mem: ResourcePressure| Reading::Value(PressureSnapshot { cpu: calm(), memory: mem, io: calm() });
        let mut inp = StabilityInput::new(&evs);
        let calm_snap = snap(calm());
        inp.pressure = Some(&calm_snap);
        assert!(analyze_stability(&inp, &StabilityConfig::default()).findings.is_empty());
        let hot = snap(parse_psi(
            "some avg10=50.00 avg60=40.00 avg300=30.00 total=1\nfull avg10=20.00 avg60=10.00 avg300=8.00 total=1\n",
        ));
        inp.pressure = Some(&hot);
        let r = analyze_stability(&inp, &StabilityConfig::default());
        let f = find(&r, "stability.resource-pressure");
        assert!(f.summary.contains("memory some") && f.summary.contains("memory full"));
        assert!(f.missing.iter().any(|m| m.contains("baseline")));
        assert_eq!(f.novelty, Novelty::Unknown, "a snapshot has nothing to compare with");
        let none: Reading<PressureSnapshot> = Reading::missing_with(Unavailable::Unsupported, "no PSI");
        inp.pressure = Some(&none);
        assert!(
            analyze_stability(&inp, &StabilityConfig::default())
                .notes
                .iter()
                .any(|n| n.contains("pressure data unavailable"))
        );
    }

    #[test]
    fn events_without_boot_ids_form_one_boot_with_a_note() {
        let mut e = Event::new(
            Timestamp::new(T0, 0),
            Severity::Error,
            EventSource::File,
            "Out of memory: Killed process 1 (x)",
            EventOrigin::new("file", "/var/log/messages:10"),
        );
        e.boot_id = None;
        let evs = vec![e];
        let r = analyze_stability(&StabilityInput::new(&evs), &StabilityConfig::default());
        let f = find(&r, "stability.oom-kill");
        assert_eq!(f.confidence, Confidence::Suspected);
        assert_eq!(f.novelty, Novelty::Unknown);
        assert!(r.notes.iter().any(|n| n.contains("no boot id")));
    }

    #[test]
    fn source_gaps_propagate_into_findings() {
        let evs = vec![oom(1, T0, "o")];
        let mut inp = StabilityInput::new(&evs);
        inp.source_gaps = vec!["kernel ring buffer: permission denied".into()];
        let r = analyze_stability(&inp, &StabilityConfig::default());
        assert!(find(&r, "stability.oom-kill").missing.iter().any(|m| m.contains("permission denied")));
    }

    #[test]
    fn empty_input_is_empty_report() {
        let r = analyze_stability(&StabilityInput::new(&[]), &StabilityConfig::default());
        assert!(r.findings.is_empty() && r.boots.is_empty() && r.focus_boot.is_none());
    }

    #[test]
    fn annotate_device_findings() {
        use crate::devices::DeviceIssueKind;
        let evs = vec![
            ev(1, T0, Severity::Warning, EventSource::Kernel, "x", "e1"),
            ev(2, T0 + 5 * H, Severity::Warning, EventSource::Kernel, "x", "e2"),
        ];
        let mk = |origins: Vec<&str>| DeviceFinding {
            kind: DeviceIssueKind::FirmwareLoadFailed,
            subject: "s".into(),
            finding: Finding {
                id: "d".into(),
                title: "t".into(),
                confidence: Confidence::Verified,
                severity: Severity::Warning,
                summary: String::new(),
                evidence: vec![Evidence {
                    description: String::new(),
                    events: origins.into_iter().map(|o| EventOrigin::new("journal", o)).collect(),
                    metrics: Vec::new(),
                    test: None,
                }],
                missing: Vec::new(),
                next_tests: Vec::new(),
                novelty: Novelty::Unknown,
            },
            proposed: Vec::new(),
        };
        let mut fs = vec![mk(vec!["e2"]), mk(vec!["e1", "e2"]), mk(vec![]), mk(vec!["nope"])];
        let n = annotate_device_novelty(&mut fs, &evs, None, &StabilityConfig::default());
        assert_eq!(n, 2);
        assert_eq!(fs[0].finding.novelty, Novelty::New);
        assert_eq!(fs[1].finding.novelty, Novelty::Repeated);
        assert_eq!(fs[2].finding.novelty, Novelty::Unknown);
        assert_eq!(fs[3].finding.novelty, Novelty::Unknown);
        let mut fs = vec![mk(vec!["e2"])];
        annotate_device_novelty(&mut fs, &evs, Some(T0 + 5 * H + 1000), &StabilityConfig::default());
        assert_eq!(fs[0].finding.novelty, Novelty::NearIncident);
    }

    mod props {
        use super::*;
        use proptest::prelude::*;

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(24))]
            #[test]
            fn never_panics_on_arbitrary_events(
                msgs in proptest::collection::vec("\\PC{0,120}", 0..30),
                boots in proptest::collection::vec(0u8..4, 0..30),
                times in proptest::collection::vec(0i64..10_000_000_000, 0..30),
                inc in proptest::option::of(0i64..10_000_000_000),
            ) {
                let evs: Vec<Event> = msgs.iter().enumerate().map(|(i, m)| {
                    let mut e = Event::new(Timestamp::new(*times.get(i).unwrap_or(&0), 0), Severity::Warning, EventSource::Kernel, m.clone(), EventOrigin::new("k", i.to_string()));
                    if let Some(b) = boots.get(i).filter(|b| **b > 0) { e.boot_id = Some(boot(*b)); }
                    e
                }).collect();
                let mut inp = StabilityInput::new(&evs);
                inp.incident_ms = inc;
                let r = analyze_stability(&inp, &StabilityConfig::default());
                for f in &r.findings {
                    prop_assert!(!f.evidence.is_empty());
                }
            }
        }
    }
}
