//! Boot time breakdown: the service manager's timestamp properties over D-Bus (through `busctl`), with
//! `systemd-analyze time` as fallback, plus `systemd-analyze blame` and `critical-chain`.
//!
//! The text output of `systemd-analyze` is parsed defensively: anything that does not look like a
//! timespan or a unit name is counted as malformed and skipped, never turned into a zero.

use crate::events::missing_from_tool;
use crate::services::{parse_show_blocks, valid_unit_name};
use hypsicare_core::{CommandRunner, CommandSpec, Missing, Reading, Unavailable};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::time::Duration;

const TOOL: &str = "systemd-analyze";
const TIMEOUT: Duration = Duration::from_secs(15);
const OUTPUT_CAP: usize = 1024 * 1024;
/// Largest timespan accepted (about 100 years); anything beyond is treated as garbage.
const MAX_SECS: f64 = 3.2e9;

/// Boot phases reported by `systemd-analyze time`. A phase the platform does not report (no firmware
/// timing on non-EFI machines, no initrd) is `Unavailable`, not zero.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BootTiming {
    /// Time spent in firmware before the boot loader.
    pub firmware: Reading<Duration>,
    /// Time spent in the boot loader.
    pub loader: Reading<Duration>,
    /// Kernel start to initrd (or to userspace without an initrd).
    pub kernel: Reading<Duration>,
    /// Time in the initial ramdisk.
    pub initrd: Reading<Duration>,
    /// systemd userspace until the default target was reached.
    pub userspace: Reading<Duration>,
    /// Total as printed by systemd (sum of the phases above).
    pub total: Reading<Duration>,
    /// Default target and time at which it was reached, when printed.
    pub target: Option<(String, Duration)>,
}

impl BootTiming {
    /// Time the operating system itself is responsible for: kernel + initrd + userspace. Firmware and
    /// boot loader are excluded because the OS cannot influence them. `Unavailable` when neither the
    /// kernel nor the userspace phase is known.
    #[must_use]
    pub fn os_time(&self) -> Reading<Duration> {
        let parts = [&self.kernel, &self.initrd, &self.userspace];
        if self.kernel.is_unavailable() && self.userspace.is_unavailable() {
            return Reading::missing_with(Unavailable::NotSampled, "no kernel or userspace timing");
        }
        Reading::Value(parts.iter().filter_map(|r| r.value().copied()).fold(Duration::ZERO, Duration::saturating_add))
    }
}

/// One line of `systemd-analyze blame`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlameEntry {
    /// Unit name (validated).
    pub unit: String,
    /// Time the unit took to initialise.
    pub duration: Duration,
}

/// One unit on the critical chain of the boot (`systemd-analyze critical-chain`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChainEntry {
    /// Unit name (validated for display; run it through `valid_unit_name` before using it as an argument).
    pub unit: String,
    /// Time since boot at which the unit became active (the `@` value).
    pub active_at: Duration,
    /// Time the unit took to start (the `+` value); absent for targets and sockets that take none.
    pub took: Option<Duration>,
}

/// Where the phase breakdown came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TimingSource {
    /// The `*TimestampMonotonic` properties of `org.freedesktop.systemd1.Manager`, read over D-Bus.
    Dbus,
    /// The text output of `systemd-analyze time`.
    SystemdAnalyze,
}

/// Everything learned about the last boot's timing.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BootAnalysis {
    /// Phase breakdown.
    pub timing: Reading<BootTiming>,
    /// The units that were started during the boot, slowest first (see [`fetch_boot_analysis`]).
    pub blame: Reading<Vec<BlameEntry>>,
    /// Lines of tool output that could not be understood.
    pub malformed: u64,
    /// The chain of units that determined when the default target was reached, from the target down to
    /// the first unit. Empty-but-present means the tool printed no chain.
    pub critical_chain: Reading<Vec<ChainEntry>>,
    /// Where `timing` came from (`None` when it is unavailable).
    pub timing_source: Option<TimingSource>,
}

/// Parses a systemd timespan such as `1h 2min 3.456s`, `250ms`, `12us` or `1month 2d`.
///
/// Returns `None` for anything else (empty, negative, unknown unit, NaN, absurdly large).
#[must_use]
pub fn parse_timespan(s: &str) -> Option<Duration> {
    let mut total = 0.0_f64;
    let mut any = false;
    for tok in s.split_whitespace() {
        let split = tok.find(|c: char| !(c.is_ascii_digit() || c == '.'))?;
        let (num, unit) = tok.split_at(split);
        if num.is_empty() {
            return None;
        }
        let n: f64 = num.parse().ok()?;
        let mult = match unit {
            "us" | "\u{b5}s" | "\u{3bc}s" | "usec" => 1e-6,
            "ms" | "msec" => 1e-3,
            "s" | "sec" | "second" | "seconds" => 1.0,
            "min" | "minute" | "minutes" | "m" => 60.0,
            "h" | "hr" | "hour" | "hours" => 3600.0,
            "d" | "day" | "days" => 86_400.0,
            "w" | "week" | "weeks" => 604_800.0,
            "month" | "months" => 2_629_800.0,
            "y" | "year" | "years" => 31_557_600.0,
            _ => return None,
        };
        total += n * mult;
        if !total.is_finite() || total > MAX_SECS {
            return None;
        }
        any = true;
    }
    any.then(|| Duration::from_secs_f64(total))
}

/// Parses the output of `systemd-analyze time`.
///
/// Understands `Startup finished in 7.2s (firmware) + 3.1s (loader) + 1.9s (kernel) + 4.2s (initrd) +
/// 14.8s (userspace) = 31.3s`, the variants with fewer phases, the `graphical.target reached after ...`
/// line, and the "not yet finished" message (reported as `NotSampled`).
#[must_use]
pub fn parse_analyze_time(text: &str) -> Reading<BootTiming> {
    let mut timing = BootTiming {
        firmware: Reading::missing_with(Unavailable::Unsupported, "phase not reported"),
        loader: Reading::missing_with(Unavailable::Unsupported, "phase not reported"),
        kernel: Reading::missing_with(Unavailable::Unsupported, "phase not reported"),
        initrd: Reading::missing_with(Unavailable::Unsupported, "phase not reported"),
        userspace: Reading::missing_with(Unavailable::Unsupported, "phase not reported"),
        total: Reading::missing_with(Unavailable::Unsupported, "total not reported"),
        target: None,
    };
    let mut found = false;
    for line in text.lines() {
        let line = line.trim();
        if line.contains("Bootup is not yet finished") {
            return Reading::missing_with(Unavailable::NotSampled, "systemd reports boot is not finished yet");
        }
        if let Some(rest) = line.strip_prefix("Startup finished in ") {
            let (phases, total) = match rest.rsplit_once(" = ") {
                Some((p, t)) => (p, parse_timespan(t)),
                None => (rest, None),
            };
            let mut phase_count = 0;
            for part in phases.split(" + ") {
                let Some((span, name)) = part.rsplit_once(" (") else { continue };
                let name = name.trim_end_matches(')');
                let Some(d) = parse_timespan(span) else { continue };
                let slot = match name {
                    "firmware" => &mut timing.firmware,
                    "loader" => &mut timing.loader,
                    "kernel" => &mut timing.kernel,
                    "initrd" => &mut timing.initrd,
                    "userspace" => &mut timing.userspace,
                    _ => continue,
                };
                *slot = Reading::Value(d);
                phase_count += 1;
            }
            if let Some(t) = total {
                timing.total = Reading::Value(t);
            }
            found |= phase_count > 0 || total.is_some();
        } else if let Some((target, rest)) = line.split_once(" reached after ")
            && let Some((span, _)) = rest.split_once(" in userspace")
            && let Some(d) = parse_timespan(span)
            && valid_unit_name(target, false)
        {
            timing.target = Some((target.to_string(), d));
        }
    }
    if found {
        Reading::Value(timing)
    } else {
        Reading::missing_with(Unavailable::Error, "systemd-analyze time output not recognised")
    }
}

/// Parses `systemd-analyze blame` output. Returns the entries (longest first, as printed) and the number
/// of malformed lines.
#[must_use]
pub fn parse_analyze_blame(text: &str) -> (Vec<BlameEntry>, u64) {
    let mut out = Vec::new();
    let mut malformed = 0;
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Some((span, unit)) = line.rsplit_once(char::is_whitespace) else {
            malformed += 1;
            continue;
        };
        match (parse_timespan(span), valid_unit_name(unit, false)) {
            (Some(duration), true) => out.push(BlameEntry { unit: unit.to_string(), duration }),
            _ => malformed += 1,
        }
    }
    out.sort_by_key(|e| std::cmp::Reverse(e.duration));
    (out, malformed)
}

fn run_tool(runner: &dyn CommandRunner, sub: &str) -> Result<String, Missing> {
    let spec = CommandSpec::new(TOOL, [sub, "--no-pager"]).timeout(TIMEOUT).output_cap(OUTPUT_CAP);
    let out = runner.run(&spec)?;
    if out.timed_out {
        return Err(Missing::error(format!("{TOOL} {sub} timed out")));
    }
    if !out.success() {
        let err = out.stderr_lossy();
        let low = err.to_ascii_lowercase();
        if low.contains("not been booted with systemd") || low.contains("failed to connect to bus") {
            return Err(Missing::service_absent(format!("{TOOL}: systemd is not running")));
        }
        return Err(missing_from_tool(TOOL, &err));
    }
    Ok(out.stdout_lossy())
}

/// The Manager properties read for the breakdown, in the order `busctl get-property` prints them.
const TIMING_PROPERTIES: [&str; 6] = [
    "FirmwareTimestampMonotonic",
    "LoaderTimestampMonotonic",
    "KernelTimestampMonotonic",
    "InitRDTimestampMonotonic",
    "UserspaceTimestampMonotonic",
    "FinishTimestampMonotonic",
];

/// Builds a [`BootTiming`] from the six Manager timestamps, microseconds, in `TIMING_PROPERTIES` order.
///
/// The firmware and loader values are how long before the kernel started those stages began; the others are
/// monotonic times since kernel start. A zero means "not recorded" (no EFI timing, no initrd) and becomes
/// `Unavailable`, never a zero duration. `finish == 0` means the boot has not finished.
#[must_use]
pub fn timing_from_timestamps(us: [u64; 6]) -> Reading<BootTiming> {
    let [firmware, loader, _kernel, initrd, userspace, finish] = us;
    if finish == 0 || userspace == 0 {
        return Reading::missing_with(Unavailable::NotSampled, "systemd reports boot is not finished yet");
    }
    let d = Duration::from_micros;
    let absent = |why: &str| Reading::missing_with(Unavailable::Unsupported, why.to_string());
    let (fw, ld) = match (firmware > 0, loader > 0) {
        (true, true) if firmware >= loader => (Reading::Value(d(firmware - loader)), Reading::Value(d(loader))),
        (true, false) => (Reading::Value(d(firmware)), absent("boot loader time not reported")),
        (false, true) => (absent("firmware time not reported"), Reading::Value(d(loader))),
        _ => (absent("firmware time not reported"), absent("boot loader time not reported")),
    };
    // With an initrd the kernel phase ends where the initrd starts; without one, where userspace starts.
    let (kernel, initrd_phase) = if initrd > 0 && initrd <= userspace {
        (Reading::Value(d(initrd)), Reading::Value(d(userspace - initrd)))
    } else {
        (Reading::Value(d(userspace)), absent("no initrd"))
    };
    let Some(userspace_phase) = finish.checked_sub(userspace) else {
        return Reading::missing_with(Unavailable::Error, "inconsistent boot timestamps (finish before userspace)");
    };
    let total = firmware.max(loader).saturating_add(finish);
    Reading::Value(BootTiming {
        firmware: fw,
        loader: ld,
        kernel,
        initrd: initrd_phase,
        userspace: Reading::Value(d(userspace_phase)),
        total: Reading::Value(d(total)),
        target: None,
    })
}

/// Parses `busctl --json=short get-property ... <six properties>` output: one `{"type":"t","data":N}`
/// per line, in request order. `None` unless there are exactly six well-formed unsigned values.
#[must_use]
pub fn parse_busctl_timestamps(text: &str) -> Option<[u64; 6]> {
    let vals: Vec<u64> = text
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| {
            let v: serde_json::Value = serde_json::from_str(l.trim()).ok()?;
            (v.get("type")?.as_str()? == "t").then(|| v.get("data")?.as_u64()).flatten()
        })
        .collect::<Option<Vec<u64>>>()?;
    vals.try_into().ok()
}

/// Reads the boot phase breakdown from the service manager's D-Bus properties through `busctl`
/// (read-only `get-property`, argv only). Needs no `systemd-analyze` and no text parsing of prose.
#[must_use]
pub fn fetch_boot_timing_dbus(runner: &dyn CommandRunner) -> Reading<BootTiming> {
    let mut args: Vec<String> = [
        "--system",
        "--no-pager",
        "--json=short",
        "get-property",
        "org.freedesktop.systemd1",
        "/org/freedesktop/systemd1",
        "org.freedesktop.systemd1.Manager",
    ]
    .iter()
    .map(|s| (*s).to_string())
    .collect();
    args.extend(TIMING_PROPERTIES.iter().map(|s| (*s).to_string()));
    let spec = CommandSpec::new("busctl", args).timeout(TIMEOUT).output_cap(OUTPUT_CAP);
    let out = match runner.run(&spec) {
        Ok(o) => o,
        Err(m) => return Reading::Unavailable(m),
    };
    if out.timed_out {
        return Reading::missing_with(Unavailable::Error, "busctl timed out");
    }
    if !out.success() {
        return Reading::Unavailable(missing_from_tool("busctl", &out.stderr_lossy()));
    }
    match parse_busctl_timestamps(&out.stdout_lossy()) {
        Some(us) => timing_from_timestamps(us),
        None => Reading::missing_with(Unavailable::Error, "busctl output for the boot timestamps not recognised"),
    }
}

/// Parses `systemd-analyze critical-chain` output: the tree of `unit @active +took` lines, target first.
/// Returns the entries and the number of lines that looked like chain lines but could not be parsed.
/// Explanatory header lines and the tree-drawing characters are ignored.
#[must_use]
pub fn parse_critical_chain(text: &str) -> (Vec<ChainEntry>, u64) {
    let mut out = Vec::new();
    let mut malformed = 0;
    for line in text.lines() {
        // Tree decoration: spaces and the box-drawing glyphs, or their ASCII fallbacks. The ASCII glyphs
        // are removed as whole tokens because `-` may also begin a unit name (`-.mount`).
        let mut body = line;
        loop {
            let t = body.trim_start();
            let stripped = ["\u{2514}\u{2500}", "\u{251c}\u{2500}", "\u{2502}", "`-", "|-", "|"]
                .iter()
                .find_map(|p| t.strip_prefix(p));
            match stripped {
                Some(rest) => body = rest,
                None => {
                    body = t;
                    break;
                }
            }
        }
        let Some((unit, rest)) = body.split_once(" @") else { continue };
        // `-.mount` and `-.slice` (the root mount and slice) are the only valid names with a leading `-`.
        if !(matches!(unit, "-.mount" | "-.slice") || valid_unit_name(unit, false)) {
            malformed += 1;
            continue;
        }
        let (at, took) = match rest.split_once(" +") {
            Some((a, t)) => (a, Some(t)),
            None => (rest, None),
        };
        let took = match took.map(parse_timespan) {
            Some(None) => {
                malformed += 1;
                continue;
            }
            Some(Some(d)) => Some(d),
            None => None,
        };
        match parse_timespan(at) {
            Some(active_at) => out.push(ChainEntry { unit: unit.to_string(), active_at, took }),
            None => malformed += 1,
        }
    }
    (out, malformed)
}

/// Reads the boot timing (D-Bus first, `systemd-analyze time` as fallback), the per-unit blame list and
/// the critical chain. All calls are read-only and argv-only.
///
/// `systemd-analyze blame` lists the last start of every unit, also of a job that a timer runs every night. Units
/// known to have been started after the boot had finished are left out; when that cannot be found out, all are listed.
#[must_use]
pub fn fetch_boot_analysis(runner: &dyn CommandRunner) -> BootAnalysis {
    let (mut a, _) = fetch_boot_times(runner);
    fetch_critical_chain(runner, &mut a);
    a
}

/// The boot timing and the blame list: all that decides whether the boot was slow. The critical chain, which only
/// words the explanation, costs the service manager as much again and is `NotSampled`. Also says whether the answer is
/// final: complete, and only about the boot.
fn fetch_boot_times(runner: &dyn CommandRunner) -> (BootAnalysis, bool) {
    let (timing, timing_source) = match fetch_boot_timing_dbus(runner) {
        Reading::Value(t) => (Reading::Value(t), Some(TimingSource::Dbus)),
        // A finished-boot question the bus answered ("not finished") is final; do not ask again.
        Reading::Unavailable(m) if m.kind == Unavailable::NotSampled => (Reading::Unavailable(m), None),
        Reading::Unavailable(_) => match run_tool(runner, "time") {
            Ok(t) => {
                let r = parse_analyze_time(&t);
                let src = r.is_value().then_some(TimingSource::SystemdAnalyze);
                (r, src)
            }
            Err(m) => (Reading::Unavailable(m), None),
        },
    };
    let mut malformed = 0;
    let mut is_final = false;
    let blame = match run_tool(runner, "blame") {
        Ok(t) => {
            let (mut entries, bad) = parse_analyze_blame(&t);
            malformed += bad;
            if entries.is_empty() && bad > 0 {
                Reading::missing_with(Unavailable::Error, "systemd-analyze blame output not recognised")
            } else {
                is_final = drop_later_units(runner, &timing, &mut entries);
                Reading::Value(entries)
            }
        }
        Err(m) => Reading::Unavailable(m),
    };
    let critical_chain = Reading::missing(Unavailable::NotSampled);
    (BootAnalysis { timing, blame, malformed, critical_chain, timing_source }, is_final)
}

/// Drops the units that were started after the boot had finished. `false` when that could not be found out; the list
/// is then as it was.
fn drop_later_units(runner: &dyn CommandRunner, timing: &Reading<BootTiming>, blame: &mut Vec<BlameEntry>) -> bool {
    // the phases of the operating system follow each other from the start of the clock the units are timed with
    let finished = match timing {
        Reading::Value(t) if t.kernel.is_value() && t.userspace.is_value() => t.os_time().into_value(),
        _ => None,
    };
    let Some(finished) = finished else { return false };
    if blame.is_empty() {
        return true;
    }
    let mut args: Vec<&str> = vec!["--no-pager", "show", "--property=Id,InactiveExitTimestampMonotonic", "--"];
    args.extend(blame.iter().map(|e| e.unit.as_str()));
    let spec = CommandSpec::new("systemctl", args).timeout(TIMEOUT).output_cap(OUTPUT_CAP);
    let Ok(out) = runner.run(&spec) else { return false };
    if !out.success() || out.stdout_truncated || out.output_incomplete {
        return false;
    }
    let blocks = parse_show_blocks(&out.stdout_lossy());
    let later: HashSet<&str> = blocks
        .iter()
        .filter(|b| {
            let started = b.get("InactiveExitTimestampMonotonic").and_then(|us| us.parse().ok());
            started.is_some_and(|us| Duration::from_micros(us) > finished)
        })
        .filter_map(|b| b.get("Id").map(String::as_str))
        .collect();
    blame.retain(|e| !later.contains(e.unit.as_str()));
    true
}

fn fetch_critical_chain(runner: &dyn CommandRunner, a: &mut BootAnalysis) {
    a.critical_chain = match run_tool(runner, "critical-chain") {
        Ok(t) => {
            let (entries, bad) = parse_critical_chain(&t);
            a.malformed += bad;
            if entries.is_empty() && bad > 0 {
                Reading::missing_with(Unavailable::Error, "systemd-analyze critical-chain output not recognised")
            } else {
                Reading::Value(entries)
            }
        }
        Err(m) => Reading::Unavailable(m),
    };
}

/// The boot analysis of this boot, asked for once: a finished boot does not change, and `systemd-analyze` makes the
/// service manager itself work for more than a second per question. Only final answers are remembered: what could not
/// be read (a boot that has not finished), and a blame list that may name units started since, is asked for again next
/// time.
#[derive(Debug, Default)]
pub struct BootMemory {
    known: Mutex<Option<BootAnalysis>>,
}

impl BootMemory {
    /// Boot timing and blame list, enough to tell whether the boot was slow; the critical chain only if [`Self::full`]
    /// has read it.
    #[must_use]
    pub fn times(&self, runner: &dyn CommandRunner) -> BootAnalysis {
        Self::times_in(&mut self.known.lock(), runner)
    }

    /// Everything [`fetch_boot_analysis`] reads.
    #[must_use]
    pub fn full(&self, runner: &dyn CommandRunner) -> BootAnalysis {
        // held while asking: a second caller waits for the answer instead of asking the same
        let mut known = self.known.lock();
        let mut a = Self::times_in(&mut known, runner);
        if a.critical_chain.is_unavailable() {
            fetch_critical_chain(runner, &mut a);
            if known.is_some() && a.critical_chain.is_value() {
                *known = Some(a.clone());
            }
        }
        a
    }

    /// Asks again next time (the Refresh button). Waits for a question that is being asked: call it from a job.
    pub fn forget(&self) {
        *self.known.lock() = None;
    }

    fn times_in(known: &mut Option<BootAnalysis>, runner: &dyn CommandRunner) -> BootAnalysis {
        if let Some(a) = known {
            return a.clone();
        }
        let (a, is_final) = fetch_boot_times(runner);
        if is_final {
            *known = Some(a.clone());
        }
        a
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hypsicare_core::ScriptedCommandRunner;
    use proptest::prelude::*;

    const FULL: &str = "Startup finished in 7.215s (firmware) + 3.101s (loader) + 1.912s (kernel) + 4.2s (initrd) + 14.8s (userspace) = 31.228s \ngraphical.target reached after 14.7s in userspace.\n";

    #[test]
    fn timespans() {
        assert_eq!(parse_timespan("250ms"), Some(Duration::from_millis(250)));
        assert_eq!(parse_timespan("1min 2.5s"), Some(Duration::from_millis(62_500)));
        assert_eq!(parse_timespan("1h 2min 3s"), Some(Duration::from_secs(3723)));
        assert_eq!(parse_timespan("12us"), Some(Duration::from_micros(12)));
        assert_eq!(parse_timespan("2d"), Some(Duration::from_secs(172_800)));
        for bad in ["", "abc", "5", "5parsecs", "-3s", "s", "1e9s", "99999999999999s", ".s", "1..2s"] {
            assert_eq!(parse_timespan(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn full_time_line() {
        let t = parse_analyze_time(FULL).into_value().unwrap();
        assert_eq!(t.firmware.value(), Some(&Duration::from_micros(7_215_000)));
        assert_eq!(t.userspace.value(), Some(&Duration::from_millis(14_800)));
        assert_eq!(t.total.value(), Some(&Duration::from_millis(31_228)));
        assert_eq!(t.target, Some(("graphical.target".into(), Duration::from_millis(14_700))));
        assert_eq!(t.os_time().value(), Some(&Duration::from_micros(1_912_000 + 4_200_000 + 14_800_000)));
    }

    #[test]
    fn no_firmware_no_initrd() {
        let t =
            parse_analyze_time("Startup finished in 2.0s (kernel) + 5.1s (userspace) = 7.1s\n").into_value().unwrap();
        assert!(t.firmware.is_unavailable());
        assert!(t.initrd.is_unavailable());
        assert_eq!(t.kernel.value(), Some(&Duration::from_secs(2)));
    }

    #[test]
    fn not_finished_and_garbage_are_unavailable() {
        let r = parse_analyze_time(
            "Bootup is not yet finished (org.freedesktop.systemd1.Manager.FinishTimestampMonotonic=0).\n",
        );
        assert_eq!(r.missing_reason().unwrap().kind, Unavailable::NotSampled);
        assert_eq!(parse_analyze_time("hello").missing_reason().unwrap().kind, Unavailable::Error);
        assert!(parse_analyze_time("").is_unavailable());
    }

    #[test]
    fn blame_sorted_and_hostile_lines_counted() {
        let text = "  1.2s a.service\n 1min 3.4s NetworkManager-wait-online.service\n 120ms b.mount\nnot a line\n 3s $(rm -rf).service\n 4s ../x.service\n";
        let (e, bad) = parse_analyze_blame(text);
        assert_eq!(e.len(), 3);
        assert_eq!(e[0].unit, "NetworkManager-wait-online.service");
        assert_eq!(e[0].duration, Duration::from_millis(63_400));
        assert_eq!(bad, 3);
    }

    #[test]
    fn fetch_via_scripted_runner() {
        let r = ScriptedCommandRunner::new();
        r.ok("systemd-analyze", &["time", "--no-pager"], FULL);
        r.ok("systemd-analyze", &["blame", "--no-pager"], "5s x.service\n1s y.service\n");
        let a = fetch_boot_analysis(&r);
        assert!(a.timing.is_value());
        assert_eq!(a.blame.value().unwrap().len(), 2);
        assert_eq!(a.malformed, 0);
    }

    #[test]
    fn a_finished_boot_is_asked_about_once() {
        let r = ScriptedCommandRunner::new();
        r.ok("systemd-analyze", &["time", "--no-pager"], FULL);
        r.ok("systemd-analyze", &["blame", "--no-pager"], "5s x.service\n");
        r.ok("systemd-analyze", &["critical-chain", "--no-pager"], "x.service @5s +1s\n");
        r.ok("systemctl", &show_args(&["x.service"]), "Id=x.service\nInactiveExitTimestampMonotonic=9000000\n");
        let asked = |verb: &str| r.calls().iter().filter(|c| c[0] == "systemd-analyze" && c[1] == verb).count();
        let m = BootMemory::default();
        let quick = m.times(&r);
        assert!(quick.timing.is_value() && quick.blame.is_value());
        assert_eq!(quick.critical_chain.missing_reason().unwrap().kind, Unavailable::NotSampled);
        assert_eq!((asked("blame"), asked("critical-chain")), (1, 0), "the chain is not needed for the verdict");
        let full = m.full(&r);
        assert_eq!(full, fetch_boot_analysis(&r), "the same as asking for everything at once");
        assert_eq!((asked("blame"), asked("critical-chain")), (2, 2), "one of each is the comparison above");
        assert_eq!((m.full(&r), m.times(&r)), (full.clone(), full));
        assert_eq!((asked("blame"), asked("critical-chain")), (2, 2));
        m.forget();
        let _ = m.full(&r);
        assert_eq!((asked("blame"), asked("critical-chain")), (3, 3), "Refresh asks again");
    }

    #[test]
    fn a_unit_started_after_the_boot_did_not_slow_it_down() {
        let r = ScriptedCommandRunner::new();
        r.ok("systemd-analyze", &["time", "--no-pager"], FULL);
        let blame = "1min 20s plocate-updatedb.service\n5s x.service\n2s odd.service\n1s lost.service\n";
        r.ok("systemd-analyze", &["blame", "--no-pager"], blame);
        let units = ["plocate-updatedb.service", "x.service", "odd.service", "lost.service"];
        // the boot took 20.912 s without firmware and loader; the job of the night ran 32 hours later
        let started = "Id=plocate-updatedb.service\nInactiveExitTimestampMonotonic=116121272780\n\nId=x.service\nInactiveExitTimestampMonotonic=9000000\n\nId=odd.service\nInactiveExitTimestampMonotonic=0\n";
        r.ok("systemctl", &show_args(&units), started);
        let m = BootMemory::default();
        for a in [fetch_boot_analysis(&r), m.times(&r), m.full(&r)] {
            let left: Vec<&str> = a.blame.value().unwrap().iter().map(|e| e.unit.as_str()).collect();
            assert_eq!(left, ["x.service", "odd.service", "lost.service"], "only what is known to be later goes");
        }
        let asked = |program: &str| r.calls().iter().filter(|c| c[0] == program).count();
        assert_eq!(asked("systemctl"), 2, "remembered with the rest");

        // without the start times the list may name units that did not take part: shown, but not remembered
        let r = ScriptedCommandRunner::new();
        r.ok("systemd-analyze", &["time", "--no-pager"], FULL);
        r.ok("systemd-analyze", &["blame", "--no-pager"], blame);
        let m = BootMemory::default();
        assert_eq!(m.times(&r).blame.value().map(Vec::len), Some(4));
        r.ok("systemctl", &show_args(&units), started);
        assert_eq!(m.times(&r).blame.value().map(Vec::len), Some(3));
    }

    fn show_args<'a>(units: &[&'a str]) -> Vec<&'a str> {
        let mut a = vec!["--no-pager", "show", "--property=Id,InactiveExitTimestampMonotonic", "--"];
        a.extend(units);
        a
    }

    #[test]
    fn a_boot_that_could_not_be_read_is_asked_about_again() {
        let m = BootMemory::default();
        let r = ScriptedCommandRunner::new();
        r.exit("systemd-analyze", &["time", "--no-pager"], 1, "", "Bootup is not yet finished.\n");
        r.exit("systemd-analyze", &["blame", "--no-pager"], 1, "", "Bootup is not yet finished.\n");
        assert!(m.times(&r).blame.is_unavailable() && m.full(&r).blame.is_unavailable());
        let r = ScriptedCommandRunner::new();
        r.ok("systemd-analyze", &["time", "--no-pager"], FULL);
        r.ok("systemd-analyze", &["blame", "--no-pager"], "5s x.service\n");
        let a = m.full(&r);
        assert!(a.blame.is_value() && a.critical_chain.is_unavailable());
        r.ok("systemd-analyze", &["critical-chain", "--no-pager"], "x.service @5s +1s\n");
        assert!(m.full(&r).critical_chain.is_value(), "a missing part is asked for again");
    }

    #[test]
    fn fetch_when_absent_or_not_systemd() {
        let r = ScriptedCommandRunner::new();
        r.absent("systemd-analyze");
        let a = fetch_boot_analysis(&r);
        assert_eq!(a.timing.missing_reason().unwrap().kind, Unavailable::ServiceAbsent);
        assert_eq!(a.blame.missing_reason().unwrap().kind, Unavailable::ServiceAbsent);

        let r = ScriptedCommandRunner::new();
        r.exit(
            "systemd-analyze",
            &["time", "--no-pager"],
            1,
            "",
            "System has not been booted with systemd as init system (PID 1). Can't operate.\n",
        );
        r.exit("systemd-analyze", &["blame", "--no-pager"], 1, "", "Permission denied\n");
        let a = fetch_boot_analysis(&r);
        assert_eq!(a.timing.missing_reason().unwrap().kind, Unavailable::ServiceAbsent);
        assert_eq!(a.blame.missing_reason().unwrap().kind, Unavailable::PermissionDenied);
    }

    const BUSCTL: &str = "{\"type\":\"t\",\"data\":21592628}\n{\"type\":\"t\",\"data\":5613170}\n{\"type\":\"t\",\"data\":0}\n{\"type\":\"t\",\"data\":8384724}\n{\"type\":\"t\",\"data\":10224486}\n{\"type\":\"t\",\"data\":25309360}\n";

    const CHAIN: &str = "The time when unit became active or started is printed after the \"@\" character.\nThe time the unit took to start is printed after the \"+\" character.\n\ngraphical.target @15.081s\n\u{2514}\u{2500}power-profiles-daemon.service @15.048s +32ms\n  \u{2514}\u{2500}multi-user.target @15.045s\n    \u{2514}\u{2500}flatpak-add-fedora-repos.service @4.515s +2.396s\n      \u{2514}\u{2500}basic.target @4.493s\n        \u{251c}\u{2500}dbus.socket @4.451s +28us\n        \u{2502} \u{2514}\u{2500}-.mount @879ms\n        \u{2514}\u{2500}slow.service @1min 2.5s +1min 1.25s\n";

    #[test]
    fn dbus_timestamps_reproduce_systemd_analyze_time() {
        // Real values from `busctl get-property ... Manager`; systemd-analyze printed
        // 15.979s (firmware) + 5.613s (loader) + 8.384s (kernel) + 1.839s (initrd) + 15.084s (userspace) = 46.901s.
        let us = parse_busctl_timestamps(BUSCTL).expect("six values");
        let t = timing_from_timestamps(us).into_value().expect("timing");
        let ms = |r: &Reading<Duration>| r.value().map(|d| d.as_millis());
        assert_eq!(ms(&t.firmware), Some(15_979));
        assert_eq!(ms(&t.loader), Some(5_613));
        assert_eq!(ms(&t.kernel), Some(8_384));
        assert_eq!(ms(&t.initrd), Some(1_839));
        assert_eq!(ms(&t.userspace), Some(15_084));
        assert_eq!(ms(&t.total), Some(46_901));
    }

    #[test]
    fn dbus_timestamps_without_initrd_firmware_or_finish() {
        // No initrd, no EFI timing: those phases are unavailable, not zero.
        let t = timing_from_timestamps([0, 0, 0, 0, 3_000_000, 10_000_000]).into_value().expect("timing");
        assert!(t.firmware.is_unavailable() && t.loader.is_unavailable() && t.initrd.is_unavailable());
        assert_eq!(t.kernel.value(), Some(&Duration::from_secs(3)));
        assert_eq!(t.userspace.value(), Some(&Duration::from_secs(7)));
        assert_eq!(t.total.value(), Some(&Duration::from_secs(10)));
        // Boot not finished.
        let r = timing_from_timestamps([0, 0, 0, 0, 3_000_000, 0]);
        assert_eq!(r.missing_reason().map(|m| m.kind), Some(Unavailable::NotSampled));
        // Nonsense (finish before userspace) is an error, never a wrapped huge duration.
        assert_eq!(
            timing_from_timestamps([0, 0, 0, 0, 9_000_000, 1_000_000]).missing_reason().map(|m| m.kind),
            Some(Unavailable::Error)
        );
        // Wrong shape of busctl output.
        assert!(parse_busctl_timestamps("{\"type\":\"t\",\"data\":1}\n").is_none());
        assert!(parse_busctl_timestamps("{\"type\":\"s\",\"data\":\"x\"}\n".repeat(6).as_str()).is_none());
        assert!(parse_busctl_timestamps("garbage").is_none());
    }

    fn busctl_args() -> Vec<&'static str> {
        let mut a = vec![
            "--system",
            "--no-pager",
            "--json=short",
            "get-property",
            "org.freedesktop.systemd1",
            "/org/freedesktop/systemd1",
            "org.freedesktop.systemd1.Manager",
        ];
        a.extend(TIMING_PROPERTIES);
        a
    }

    #[test]
    fn fetch_prefers_dbus_and_falls_back_to_systemd_analyze() {
        let r = ScriptedCommandRunner::new();
        r.ok("busctl", &busctl_args(), BUSCTL);
        r.ok("systemd-analyze", &["blame", "--no-pager"], "5s x.service\n");
        r.ok("systemd-analyze", &["critical-chain", "--no-pager"], CHAIN);
        let a = fetch_boot_analysis(&r);
        assert_eq!(a.timing_source, Some(TimingSource::Dbus));
        assert!(
            !r.calls()
                .iter()
                .any(|c| c.first().is_some_and(|p| p == "systemd-analyze") && c.get(1).is_some_and(|s| s == "time"))
        );
        let chain = a.critical_chain.value().expect("chain");
        assert_eq!(chain.len(), 8);

        // busctl missing: the text path is used and says so.
        let r = ScriptedCommandRunner::new();
        r.absent("busctl");
        r.ok("systemd-analyze", &["time", "--no-pager"], FULL);
        let a = fetch_boot_analysis(&r);
        assert_eq!(a.timing_source, Some(TimingSource::SystemdAnalyze));
        assert!(a.timing.is_value());
        assert!(a.critical_chain.is_unavailable());

        // D-Bus says "not finished": that answer is final, no second opinion from the text tool.
        let r = ScriptedCommandRunner::new();
        r.ok("busctl", &busctl_args(), &BUSCTL.replace("25309360", "0"));
        let a = fetch_boot_analysis(&r);
        assert_eq!(a.timing.missing_reason().map(|m| m.kind), Some(Unavailable::NotSampled));
        assert_eq!(a.timing_source, None);
    }

    #[test]
    fn critical_chain_parses_tree_timespans_and_odd_unit_names() {
        let (c, bad) = parse_critical_chain(CHAIN);
        assert_eq!(bad, 0);
        assert_eq!(c.len(), 8);
        assert_eq!(c[0].unit, "graphical.target");
        assert_eq!((c[0].active_at, c[0].took), (Duration::from_millis(15_081), None));
        assert_eq!(c[1].took, Some(Duration::from_millis(32)));
        assert_eq!(c[6].unit, "-.mount", "a unit name starting with '-' survives the tree decoration");
        assert_eq!(c[6].active_at, Duration::from_millis(879));
        assert_eq!(c[7].active_at, Duration::from_millis(62_500));
        assert_eq!(c[7].took, Some(Duration::from_millis(61_250)));
        // ASCII fallback glyphs.
        let (c, bad) = parse_critical_chain("graphical.target @5s\n`-a.service @4s +1s\n  |-b.mount @3s\n");
        assert_eq!((c.len(), bad), (3, 0));
        // Hostile lines are counted, never turned into entries.
        let (c, bad) =
            parse_critical_chain("$(reboot) @1s\nok.service @oops\nok.service @1s +nonsense\n../x.service @2s\n");
        assert!(c.is_empty());
        assert_eq!(bad, 4);
    }

    proptest! {
        #[test]
        fn parsers_never_panic(s in "\\PC{0,300}") {
            let _ = parse_timespan(&s);
            let _ = parse_analyze_time(&s);
            let _ = parse_analyze_blame(&s);
            let _ = parse_critical_chain(&s);
            let _ = parse_busctl_timestamps(&s);
        }

        #[test]
        fn timing_from_any_timestamps_never_panics_or_goes_negative(a in any::<u64>(), b in any::<u64>(), c in any::<u64>(), d in any::<u64>(), e in any::<u64>(), f in any::<u64>()) {
            if let Reading::Value(t) = timing_from_timestamps([a, b, c, d, e, f]) {
                prop_assert!(t.userspace.is_value());
            }
        }

        #[test]
        fn timespan_round_trip(ms in 0u64..10_000_000) {
            let s = format!("{}.{:03}s", ms / 1000, ms % 1000);
            prop_assert_eq!(parse_timespan(&s), Some(Duration::from_millis(ms)));
        }
    }
}
