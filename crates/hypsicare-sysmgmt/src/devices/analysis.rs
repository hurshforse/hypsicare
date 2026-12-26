//! Findings about devices and drivers, from a [`DeviceSnapshot`], events and package information.

use super::updates::{PackageManager, PackageUpdateInfo, UpdateStatus};
use super::{DeviceRecord, DeviceSnapshot, DriverBinding, ModuleCandidate};
use crate::common::ProposedChange;
use crate::events::{EventClass, classes_of};
use crate::stability::analysis::counted;
use hypsicare_core::{
    Confidence, Event, EventOrigin, Evidence, Finding, Missing, Novelty, Reading, Severity, Unavailable,
};
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::OnceLock;

/// What kind of problem a finding describes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum DeviceIssueKind {
    /// A device has no bound driver.
    NoDriver,
    /// A kernel module failed to load.
    ModuleLoadFailed,
    /// A firmware file failed to load.
    FirmwareLoadFailed,
    /// The kernel is tainted.
    KernelTaint,
    /// Several modules compete for one device.
    SuspectedConflict,
    /// The distribution offers a newer driver package.
    UpdateAvailable,
}

/// A finding plus what can be done about it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DeviceFinding {
    /// Problem type.
    pub kind: DeviceIssueKind,
    /// Device (`bus:name`), module or package the finding is about.
    pub subject: String,
    /// The finding (novelty is `Unknown`: it is assigned by the stability analysis, which has history).
    pub finding: Finding,
    /// Suggested remedies. Never executed by this crate.
    pub proposed: Vec<ProposedChange>,
}

/// Result of a firmware load attempt seen in the logs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum FirmwareOutcome {
    /// The kernel could not load the file.
    Failed {
        /// errno as printed by the kernel (`-2` is "not found"), when the line has one.
        error: Option<i32>,
    },
    /// A line reports a successful load.
    Loaded {
        /// Version or detail printed (`89.fcb6c2d4.0`), when present.
        detail: Option<String>,
    },
}

/// One firmware line from the logs, tied to a device when possible.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FirmwareObservation {
    /// Firmware file name, when the line names one.
    pub file: Option<String>,
    /// What happened.
    pub outcome: FirmwareOutcome,
    /// Device (`bus:name`) the line was attributed to.
    pub device: Option<String>,
    /// Module the line names (`for module i915`), if any.
    pub module: Option<String>,
    /// The log line.
    pub origin: EventOrigin,
    /// Wall time of the line.
    pub wall_ms: i64,
}

/// Everything [`analyze_devices`] produced.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct DeviceAnalysis {
    /// Findings, most severe first.
    pub findings: Vec<DeviceFinding>,
    /// Related event origins per device (`bus:name`), oldest first, capped at 50 each.
    pub device_events: BTreeMap<String, Vec<EventOrigin>>,
    /// Firmware lines found in the events.
    pub firmware: Vec<FirmwareObservation>,
    /// Modules whose package or update state could not be determined, with the reason.
    pub update_gaps: Vec<(String, Missing)>,
    /// Remarks on completeness.
    pub notes: Vec<String>,
}

struct Res {
    fw_direct: Regex,
    fw_failed: Regex,
    fw_unable: Regex,
    fw_fetch: Regex,
    fw_possible: Regex,
    fw_fallback: Regex,
    fw_loaded_ver: Regex,
    fw_finished: Regex,
    fw_direct_loading: Regex,
    mod_insert: Regex,
    mod_failed_insert: Regex,
    mod_prefix: Regex,
    mod_not_found: Regex,
    pci_addr: Regex,
}

fn res() -> &'static Res {
    static R: OnceLock<Res> = OnceLock::new();
    R.get_or_init(|| {
        let c = |p: &str| Regex::new(p).unwrap_or_else(|e| unreachable!("static regex {p}: {e}"));
        Res {
            fw_direct: c(r"Direct firmware load for (\S+) failed with error (-?\d+)"),
            fw_failed: c(r"firmware: failed to load (\S+?) \((-?\d+)\)"),
            fw_unable: c(r"Unable to load firmware (\S+?) \((-?\d+)\)"),
            fw_fetch: c(r"firmware (\S+?): fetch failed with error (-?\d+)"),
            fw_possible: c(r"Possible missing firmware /lib/firmware/(\S+) for module (\S+)"),
            fw_fallback: c(r"Falling back to sysfs fallback for: (\S+)"),
            fw_loaded_ver: c(r"loaded firmware version (\S+)"),
            fw_finished: c(r"Finished loading \w+ firmware (\S+) \(v([\d.]+)\)"),
            fw_direct_loading: c(r"firmware: direct-loading firmware (\S+)"),
            mod_insert: c(r"could not insert '([\w-]+)'"),
            mod_failed_insert: c(r"Failed to insert module '([\w-]+)'"),
            mod_prefix: c(r"^([\w-]+): (?:Unknown symbol|disagrees about version|version magic|module verification failed|Invalid module format)"),
            mod_not_found: c(r"Module ([\w-]+) not found"),
            pci_addr: c(r"^[0-9a-f]{4}:[0-9a-f]{2}:[0-9a-f]{2}\.\d$"),
        }
    })
}

fn key(d: &DeviceRecord) -> String {
    format!("{}:{}", d.bus, d.name)
}

fn tokens(msg: &str) -> impl Iterator<Item = String> + '_ {
    msg.split(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, ':' | '.' | '_' | '-')))
        .map(|t| t.trim_matches([':', '.', '-']))
        .filter(|t| !t.is_empty() && t.len() <= 64)
        .take(64)
        .map(str::to_string)
}

/// Builds `token -> device indexes` from names a log line may use for a device.
fn device_tokens(devices: &[DeviceRecord]) -> HashMap<String, Vec<usize>> {
    let mut m: HashMap<String, Vec<usize>> = HashMap::new();
    let mut add = |t: String, i: usize| {
        if t.len() >= 3 {
            let v = m.entry(t).or_default();
            if !v.contains(&i) {
                v.push(i);
            }
        }
    };
    for (i, d) in devices.iter().enumerate() {
        add(d.name.clone(), i);
        if d.bus == "usb"
            && let Some((dev, _)) = d.name.split_once(':')
        {
            add(dev.to_string(), i);
        }
        if res().pci_addr.is_match(&d.name) {
            add(format!("PCI:{}", &d.name[..d.name.len() - 2]), i);
        }
        for c in &d.class_devices {
            add(c.name.clone(), i);
        }
    }
    m
}

fn event_tokens(msg: &str) -> Vec<String> {
    let mut out = Vec::new();
    for t in tokens(msg) {
        if let Some((a, b)) = t.split_once('.') {
            // `ata3.00` names port ata3.
            if !a.contains(':')
                && !a.is_empty()
                && b.bytes().all(|x| x.is_ascii_digit())
                && a.bytes().any(|x| x.is_ascii_digit())
            {
                out.push(a.to_string());
            }
        }
        out.push(t);
    }
    out
}

fn cap_origins(v: &[&Event], n: usize) -> Vec<EventOrigin> {
    v.iter().take(n).map(|e| e.origin.clone()).collect()
}

fn finding(
    id: String,
    title: String,
    confidence: Confidence,
    severity: Severity,
    summary: String,
    evidence: Vec<Evidence>,
) -> Finding {
    Finding {
        id,
        title,
        confidence,
        severity,
        summary,
        evidence,
        missing: Vec::new(),
        next_tests: Vec::new(),
        novelty: Novelty::Unknown,
    }
}

fn ev(description: impl Into<String>, events: Vec<EventOrigin>) -> Evidence {
    Evidence { description: description.into(), events, metrics: Vec::new(), test: None }
}

fn device_label(d: &DeviceRecord) -> String {
    let ids = match (&d.vendor_id, &d.device_id) {
        (Some(v), Some(p)) => format!(" [{v}:{p}]"),
        _ => String::new(),
    };
    let desc = d.description.as_deref().map(|s| format!(" \"{s}\"")).unwrap_or_default();
    format!("{} device {}{ids}{desc}", d.bus, d.name)
}

fn modprobe_proposal(module: &str) -> ProposedChange {
    ProposedChange::new(
        format!(
            "Load the {module} module now (as root; hypsicare-helper has no verb for this yet, so run it yourself if you decide to)."
        ),
        ["modprobe", module],
        true,
    )
}

fn parse_err(s: &str) -> Option<i32> {
    s.parse().ok()
}

/// Reads firmware observations out of `e` (a failure or a success line).
fn firmware_observation(e: &Event, classes: &[EventClass]) -> Option<FirmwareObservation> {
    let r = res();
    let m = e.message.as_str();
    let mk = |file: Option<String>, outcome, module: Option<String>| FirmwareObservation {
        file,
        outcome,
        device: None,
        module,
        origin: e.origin.clone(),
        wall_ms: e.ts.wall_ms,
    };
    if classes.contains(&EventClass::FirmwareLoadFailure) {
        for re in [&r.fw_direct, &r.fw_failed, &r.fw_unable, &r.fw_fetch] {
            if let Some(c) = re.captures(m) {
                return Some(mk(
                    c.get(1).map(|x| x.as_str().to_string()),
                    FirmwareOutcome::Failed { error: c.get(2).and_then(|x| parse_err(x.as_str())) },
                    None,
                ));
            }
        }
        if let Some(c) = r.fw_possible.captures(m) {
            return Some(mk(
                c.get(1).map(|x| x.as_str().to_string()),
                FirmwareOutcome::Failed { error: Some(-2) },
                c.get(2).map(|x| x.as_str().to_string()),
            ));
        }
        if let Some(c) = r.fw_fallback.captures(m) {
            return Some(mk(
                c.get(1).map(|x| x.as_str().to_string()),
                FirmwareOutcome::Failed { error: Some(-2) },
                None,
            ));
        }
        return Some(mk(None, FirmwareOutcome::Failed { error: None }, None));
    }
    if let Some(c) = r.fw_loaded_ver.captures(m) {
        return Some(mk(None, FirmwareOutcome::Loaded { detail: c.get(1).map(|x| x.as_str().to_string()) }, None));
    }
    if let Some(c) = r.fw_finished.captures(m) {
        return Some(mk(
            c.get(1).map(|x| x.as_str().to_string()),
            FirmwareOutcome::Loaded { detail: c.get(2).map(|x| x.as_str().to_string()) },
            None,
        ));
    }
    if let Some(c) = r.fw_direct_loading.captures(m) {
        return Some(mk(c.get(1).map(|x| x.as_str().to_string()), FirmwareOutcome::Loaded { detail: None }, None));
    }
    None
}

fn module_from_failure(msg: &str) -> Option<String> {
    let r = res();
    [&r.mod_insert, &r.mod_failed_insert, &r.mod_prefix, &r.mod_not_found]
        .iter()
        .find_map(|re| re.captures(msg).and_then(|c| c.get(1)).map(|m| super::normalize_module(m.as_str())))
}

fn severity_rank(s: Severity) -> u8 {
    s.as_syslog()
}

/// Produces findings for `snap`, using `events` (any sources, any boots; the current boot's are the most
/// relevant) and optional `updates` from [`super::DeviceScanner::check_updates`].
#[must_use]
pub fn analyze_devices(snap: &DeviceSnapshot, events: &[Event], updates: &[PackageUpdateInfo]) -> DeviceAnalysis {
    let mut out = DeviceAnalysis { notes: snap.notes.clone(), ..DeviceAnalysis::default() };
    let tokmap = device_tokens(&snap.devices);
    let classes: Vec<Vec<EventClass>> = events.iter().map(classes_of).collect();

    // ---- event <-> device correlation -----------------------------------------------------------------
    let mut per_device: Vec<Vec<usize>> = vec![Vec::new(); snap.devices.len()];
    let mut event_device: Vec<Option<usize>> = vec![None; events.len()];
    let mut order: Vec<usize> = (0..events.len()).collect();
    order.sort_by_key(|i| (events[*i].ts.wall_ms, events[*i].ts.boot_ns));
    for &i in &order {
        let mut hit: Option<usize> = None;
        for t in event_tokens(&events[i].message) {
            if let Some(devs) = tokmap.get(&t) {
                // An ambiguous token (e.g. a shared class name) is not attributed.
                if devs.len() == 1 {
                    hit = Some(devs[0]);
                    break;
                }
            }
        }
        if let Some(d) = hit {
            event_device[i] = Some(d);
            if per_device[d].len() < 50 {
                per_device[d].push(i);
            }
        }
    }
    for (d, idxs) in per_device.iter().enumerate() {
        if !idxs.is_empty() {
            out.device_events.insert(key(&snap.devices[d]), idxs.iter().map(|i| events[*i].origin.clone()).collect());
        }
    }

    // ---- firmware observations ------------------------------------------------------------------------
    for &i in &order {
        if let Some(mut o) = firmware_observation(&events[i], &classes[i]) {
            o.device = event_device[i].map(|d| key(&snap.devices[d]));
            out.firmware.push(o);
        }
    }

    // ---- 1. devices without a driver ----------------------------------------------------------------------
    for (di, d) in snap.devices.iter().enumerate() {
        let DriverBinding::Unbound { candidates, candidates_known } = &d.binding else { continue };
        if !d.judged {
            continue;
        }
        let related: Vec<&Event> =
            per_device[di].iter().map(|i| &events[*i]).filter(|e| e.severity.is_at_least(Severity::Warning)).collect();
        out.findings.push(no_driver_finding(d, candidates, *candidates_known, &related, snap));
    }

    // ---- 2. module load failures --------------------------------------------------------------------------
    let mut by_module: BTreeMap<String, Vec<&Event>> = BTreeMap::new();
    for &i in &order {
        if classes[i].contains(&EventClass::ModuleLoadFailure) {
            let name = module_from_failure(&events[i].message).unwrap_or_else(|| "(unnamed module)".into());
            by_module.entry(name).or_default().push(&events[i]);
        }
    }
    for (module, evs) in by_module {
        // `/sys/module/<name>` exists for every loaded module, bound to a device or not.
        let loaded_now = snap.module_present(&module);
        // The failure itself is only as reliable as its source: modprobe lines come from user space and any
        // local user can write one, so they confirm nothing unless they came from the kernel or PID 1.
        let trusted = evs.iter().all(|e| is_trusted_source(e));
        let (severity, confidence, tail) = if loaded_now {
            (
                Severity::Notice,
                Confidence::Suspected,
                "The module is loaded now, so this was probably an early or retried attempt.",
            )
        } else if trusted {
            (Severity::Error, Confidence::Verified, "The module is not loaded now.")
        } else {
            (
                Severity::Warning,
                Confidence::Suspected,
                "The module is not loaded now. The log lines come from ordinary user-space logging, which any local user can write, so this is not verified.",
            )
        };
        let last = evs.last().map(|e| e.message.chars().take(200).collect::<String>()).unwrap_or_default();
        out.findings.push(DeviceFinding {
            kind: DeviceIssueKind::ModuleLoadFailed,
            subject: module.clone(),
            finding: finding(
                format!("dev-modload:{module}"),
                format!("Kernel module {module} failed to load"),
                confidence,
                severity,
                format!(
                    "{} a failed load of {module}. Last: {last:?}. {tail}",
                    counted(evs.len(), "log line reports", "log lines report")
                ),
                vec![ev(format!("Module load failure lines for {module}"), cap_origins(&evs, 20))],
            ),
            proposed: Vec::new(),
        });
    }

    // ---- 3. firmware load failures ---------------------------------------------------------------------------
    let mut fw_groups: BTreeMap<String, Vec<&FirmwareObservation>> = BTreeMap::new();
    for o in &out.firmware {
        if matches!(o.outcome, FirmwareOutcome::Failed { .. }) {
            let g = o
                .device
                .clone()
                .or_else(|| o.module.clone().map(|m| format!("module:{m}")))
                .unwrap_or_else(|| "unattributed".into());
            fw_groups.entry(g).or_default().push(o);
        }
    }
    let mut fw_findings = Vec::new();
    let by_origin: std::collections::HashMap<&EventOrigin, &Event> = events.iter().map(|e| (&e.origin, e)).collect();
    for (group, fails) in &fw_groups {
        let loaded_after = out.firmware.iter().any(|o| {
            matches!(o.outcome, FirmwareOutcome::Loaded { .. })
                && o.device.as_deref().is_some_and(|d| d == group)
                && fails.iter().any(|f| o.wall_ms >= f.wall_ms)
        });
        let files: BTreeSet<String> = fails.iter().filter_map(|f| f.file.clone()).collect();
        let not_found = fails.iter().any(|f| matches!(f.outcome, FirmwareOutcome::Failed { error: Some(-2) }));
        // Firmware lines logged by user space (not the kernel) can be written by any local user.
        let trusted = fails.iter().all(|f| by_origin.get(&f.origin).is_some_and(|e| is_trusted_source(e)));
        let (severity, confidence) = if loaded_after || !trusted {
            (Severity::Notice, Confidence::Uncertain)
        } else {
            (Severity::Warning, Confidence::Suspected)
        };
        let mut f = finding(
            format!("dev-firmware:{group}"),
            format!("Firmware load failed for {}", group.strip_prefix("module:").unwrap_or(group)),
            confidence,
            severity,
            format!(
                "{}; files: {}.{}{}",
                counted(fails.len(), "firmware load failure line", "firmware load failure lines"),
                if files.is_empty() {
                    "not named".to_string()
                } else {
                    files.iter().cloned().collect::<Vec<_>>().join(", ")
                },
                if not_found { " Error -2 means the file was not found in /lib/firmware." } else { "" },
                if loaded_after {
                    " The same device later reports a successful firmware load, so the driver probably fell back to another file."
                } else {
                    ""
                },
            ),
            vec![ev("Firmware load failure lines", fails.iter().take(20).map(|f| f.origin.clone()).collect())],
        );
        f.missing.push("whether the firmware package (linux-firmware or the vendor's) is installed and current".into());
        if !trusted {
            f.missing.push(
                "some failure lines come from ordinary user-space logging, which any local user can write; only kernel lines are trusted"
                    .into(),
            );
        }
        fw_findings.push(DeviceFinding {
            kind: DeviceIssueKind::FirmwareLoadFailed,
            subject: group.clone(),
            finding: f,
            proposed: Vec::new(),
        });
    }
    out.findings.extend(fw_findings);

    // ---- 4. taint ---------------------------------------------------------------------------------------------
    match &snap.taint {
        hypsicare_core::Reading::Value(t) if !t.is_clean() => {
            let culprits: Vec<String> = snap
                .modules
                .iter()
                .filter(|m| m.taint.value().is_some_and(|x| !x.is_empty()))
                .map(|m| format!("{} ({})", m.name, m.taint.value().map_or("", String::as_str)))
                .collect();
            let flags: Vec<String> = t.flags.iter().map(|f| format!("{}: {}", f.letter, f.meaning)).collect();
            let taint_events: Vec<&Event> =
                order.iter().filter(|i| classes[**i].contains(&EventClass::KernelTaint)).map(|i| &events[*i]).collect();
            let problem = t.has_problem_flags();
            let mut descr = format!("tainted value {} = {}", t.raw, flags.join("; "));
            if !t.unknown_bits.is_empty() {
                descr.push_str(&format!("; bits {:?} are unknown to this version", t.unknown_bits));
            }
            let mut evidence = vec![ev(descr, Vec::new())];
            if !culprits.is_empty() {
                evidence.push(ev(format!("modules with taint letters: {}", culprits.join(", ")), Vec::new()));
            }
            if !taint_events.is_empty() {
                evidence.push(ev("log lines announcing the taint", cap_origins(&taint_events, 10)));
            }
            out.findings.push(DeviceFinding {
                kind: DeviceIssueKind::KernelTaint,
                subject: "kernel".into(),
                finding: finding(
                    "dev-taint".into(),
                    format!("Kernel is tainted ({})", t.letters()),
                    Confidence::Verified,
                    if problem { Severity::Warning } else { Severity::Notice },
                    if problem {
                        "The kernel flagged itself after a problem (oops, warning, machine check, lockup or bad page); later behaviour may be unreliable and upstream developers may ignore bug reports.".into()
                    } else {
                        "The kernel is tainted only by how it was set up (proprietary, out-of-tree or unsigned modules). That is common with vendor GPU drivers and is not a fault by itself.".into()
                    },
                    evidence,
                ),
                proposed: Vec::new(),
            });
        }
        hypsicare_core::Reading::Value(_) => {}
        hypsicare_core::Reading::Unavailable(m) => out.notes.push(format!("kernel taint unavailable: {m}")),
    }

    // ---- 5. suspected conflicts ----------------------------------------------------------------------------------
    type ConflictGroup = (Vec<String>, Vec<ModuleCandidate>, Option<String>, Vec<usize>);
    let mut conflict_groups: BTreeMap<String, ConflictGroup> = BTreeMap::new();
    type BoundConflict = (Option<String>, Vec<ModuleCandidate>, Vec<String>, Vec<usize>);
    let mut bound_conflicts: BTreeMap<String, BoundConflict> = BTreeMap::new();
    for (di, d) in snap.devices.iter().enumerate() {
        let (candidates, bound): (&[ModuleCandidate], Option<&str>) = match &d.binding {
            DriverBinding::Unbound { candidates, .. } => (candidates, None),
            DriverBinding::Bound { module, rivals, .. } => {
                // A bound device whose alias is also claimed by a module that is loaded although a
                // blacklist rule blocks it (typically pulled in by the initramfs).
                let live_blocked: Vec<&ModuleCandidate> =
                    rivals.iter().filter(|c| c.loaded && c.blocked_by.is_some()).collect();
                if !live_blocked.is_empty() {
                    let names: Vec<&str> = live_blocked.iter().map(|c| c.module.as_str()).collect();
                    let g = bound_conflicts
                        .entry(format!("{}+{}", module.as_deref().unwrap_or("?"), names.join("+")))
                        .or_insert_with(|| {
                            (
                                module.clone(),
                                live_blocked.iter().map(|c| (*c).clone()).collect(),
                                Vec::new(),
                                Vec::new(),
                            )
                        });
                    g.2.push(key(d));
                    g.3.push(di);
                }
                continue;
            }
        };
        let loaded: Vec<&ModuleCandidate> = candidates.iter().filter(|c| c.loaded && !c.builtin).collect();
        let blocked_loaded: Vec<&ModuleCandidate> =
            candidates.iter().filter(|c| c.loaded && c.blocked_by.is_some()).collect();
        if loaded.len() >= 2 || (!blocked_loaded.is_empty() && !loaded.is_empty() && candidates.len() >= 2) {
            let names: Vec<String> = candidates.iter().map(|c| c.module.clone()).collect();
            let g = conflict_groups
                .entry(names.join("+"))
                .or_insert_with(|| (Vec::new(), candidates.to_vec(), bound.map(str::to_string), Vec::new()));
            g.0.push(key(d));
            g.3.push(di);
        }
    }
    for (modules, (devs, candidates, _bound, dis)) in conflict_groups {
        let desc: Vec<String> = candidates
            .iter()
            .map(|c| {
                format!(
                    "{} ({}{})",
                    c.module,
                    if c.loaded { "loaded" } else { "not loaded" },
                    c.blocked_by.as_ref().map(|b| format!(", blocked by {}", b.source)).unwrap_or_default()
                )
            })
            .collect();
        let evs: Vec<&Event> = dis.iter().flat_map(|d| per_device[*d].iter().map(|i| &events[*i])).collect();
        out.findings.push(DeviceFinding {
            kind: DeviceIssueKind::SuspectedConflict,
            subject: modules.clone(),
            finding: finding(
                format!("dev-conflict:{modules}"),
                format!("Competing drivers for {}", devs.join(", ")),
                Confidence::Suspected,
                Severity::Warning,
                format!("More than one module claims {}: {}. A blacklisted module that is loaded anyway (for example from the initramfs) or two live candidates can prevent either from binding.", if devs.len() == 1 { "this device and the device has no bound driver" } else { "these devices, which have no bound driver" }, desc.join("; ")),
                vec![ev(format!("candidate modules: {}", desc.join("; ")), Vec::new()), ev("events mentioning the device", cap_origins(&evs, 20))],
            ),
            proposed: Vec::new(),
        });
    }

    for (id, (bound_module, rivals, devs, dis)) in bound_conflicts {
        let desc: Vec<String> = rivals
            .iter()
            .map(|c| {
                format!(
                    "{} (loaded, blocked by {})",
                    c.module,
                    c.blocked_by.as_ref().map_or("a blacklist rule", |b| b.source.as_str())
                )
            })
            .collect();
        let evs: Vec<&Event> = dis.iter().flat_map(|d| per_device[*d].iter().map(|i| &events[*i])).collect();
        let bound_name = bound_module.as_deref().unwrap_or("a built-in driver");
        out.findings.push(DeviceFinding {
            kind: DeviceIssueKind::SuspectedConflict,
            subject: id.clone(),
            finding: finding(
                format!("dev-conflict:{id}"),
                format!("Blacklisted driver loaded next to the bound one for {}", devs.join(", ")),
                Confidence::Suspected,
                Severity::Notice,
                format!("{} bound to {bound_name}, but {} also {} and {} loaded although a blacklist rule blocks {} (for example from the initramfs). Both drivers may probe the hardware, which can cause resets or a lost device.", if devs.len() == 1 { "The device is" } else { "The devices are" }, desc.join("; "), match (desc.len() == 1, devs.len() == 1) { (true, true) => "claims it", (true, false) => "claims them", (false, true) => "claim it", (false, false) => "claim them" }, if desc.len() == 1 { "is" } else { "are" }, if desc.len() == 1 { "it" } else { "them" }),
                vec![ev(format!("bound module {bound_name}; also loaded: {}", desc.join("; ")), Vec::new()), ev("events mentioning the device", cap_origins(&evs, 20))],
            ),
            proposed: Vec::new(),
        });
    }

    // ---- 6. package updates ----------------------------------------------------------------------------------------
    for u in updates {
        match (&u.package, &u.update) {
            (
                hypsicare_core::Reading::Value(pkg),
                hypsicare_core::Reading::Value(UpdateStatus::Available { version }),
            ) => {
                let installed = u.installed.value().map_or("unknown", String::as_str);
                let what = if u.is_kernel_package { "kernel package" } else { "driver package" };
                let argv: Vec<String> = match u.manager {
                    Some(PackageManager::Rpm) => vec!["dnf".into(), "upgrade".into(), pkg.clone()],
                    Some(PackageManager::Dpkg) => {
                        vec!["apt-get".into(), "install".into(), "--only-upgrade".into(), pkg.clone()]
                    }
                    Some(PackageManager::Pacman) => vec!["pacman".into(), "-Syu".into()],
                    None => Vec::new(),
                };
                let proposed = if argv.is_empty() {
                    Vec::new()
                } else {
                    let note = if u.manager == Some(PackageManager::Pacman) {
                        " (Arch does not support partial upgrades, so this is a full system update)"
                    } else {
                        ""
                    };
                    vec![ProposedChange::new(
                        format!(
                            "Update {pkg} from {installed} to {version}{note}. Needs root; run it yourself or through your software centre."
                        ),
                        argv,
                        true,
                    )]
                };
                out.findings.push(DeviceFinding {
                    kind: DeviceIssueKind::UpdateAvailable,
                    subject: pkg.clone(),
                    finding: {
                        let mut f = finding(
                            format!("dev-update:{pkg}"),
                            format!("Update available for {what} {pkg}"),
                            Confidence::Suspected,
                            Severity::Info,
                            format!("{pkg} provides module {} (installed {installed}); the repository metadata cached on this machine lists {version}.", u.module),
                            vec![ev(format!("module file {} is owned by {pkg}", u.file), Vec::new())],
                        );
                        f.missing.push("cached repository metadata may be out of date; refresh it to be certain".into());
                        if u.is_kernel_package {
                            f.summary.push_str(" This package is the kernel itself, so installing it means a new kernel after a reboot.");
                        }
                        f
                    },
                    proposed,
                });
            }
            (_, hypsicare_core::Reading::Unavailable(m)) => out.update_gaps.push((u.module.clone(), m.clone())),
            (hypsicare_core::Reading::Unavailable(m), _) => out.update_gaps.push((u.module.clone(), m.clone())),
            _ => {}
        }
    }

    out.findings.sort_by_key(|f| (severity_rank(f.finding.severity), f.finding.id.clone()));
    out
}

/// Events whose provenance cannot be chosen by an unprivileged user: kernel, PID 1, hardware reporters.
fn is_trusted_source(e: &Event) -> bool {
    matches!(
        e.source,
        hypsicare_core::EventSource::Kernel
            | hypsicare_core::EventSource::Service
            | hypsicare_core::EventSource::Hardware
    )
}

fn no_driver_finding(
    d: &DeviceRecord,
    candidates: &[ModuleCandidate],
    known: bool,
    related: &[&Event],
    snap: &DeviceSnapshot,
) -> DeviceFinding {
    let label = device_label(d);
    let important = matches!(d.class_code.map(|c| c >> 16), Some(0x01..=0x03));
    let mut proposed = Vec::new();
    let mut evidence =
        vec![ev(format!("{label}: no driver is bound ({}/driver does not exist)", d.syspath), Vec::new())];
    if let Some(ma) = d.modalias.value() {
        evidence.push(ev(format!("modalias {ma}"), Vec::new()));
    }
    // without a modalias there is nothing to look up in the alias list, readable or not
    let no_modalias = matches!(&d.modalias, Reading::Unavailable(m) if m.kind == Unavailable::NotPresent);
    let (confidence, severity, summary) = if no_modalias {
        (
            Confidence::Uncertain,
            if important { Severity::Warning } else { Severity::Notice },
            "No driver is bound. The device reports no modalias, so no kernel module can claim it by itself."
                .to_string(),
        )
    } else if !known {
        let what =
            if d.modalias.value().is_some() { "the module alias database" } else { "the modalias of the device" };
        (
            Confidence::Uncertain,
            Severity::Notice,
            format!("No driver is bound, but {what} could not be read, so candidate drivers are unknown."),
        )
    } else if candidates.is_empty() {
        (
            Confidence::Uncertain,
            if important { Severity::Warning } else { Severity::Notice },
            format!(
                "No driver is bound and no kernel module advertises support for this modalias on kernel {}. The device may need a newer kernel, an out-of-tree driver, or it may simply be unused.",
                snap.kernel_release.value().map_or("(unknown)", String::as_str)
            ),
        )
    } else {
        let blocked: Vec<&ModuleCandidate> = candidates.iter().filter(|c| c.blocked_by.is_some()).collect();
        let loaded: Vec<&ModuleCandidate> = candidates.iter().filter(|c| c.loaded).collect();
        evidence.push(ev(
            format!(
                "candidate modules: {}",
                candidates
                    .iter()
                    .map(|c| format!(
                        "{} ({}{})",
                        c.module,
                        if c.builtin {
                            "built in"
                        } else if c.loaded {
                            "loaded"
                        } else {
                            "not loaded"
                        },
                        c.blocked_by.as_ref().map(|b| format!(", blocked by {}", b.source)).unwrap_or_default()
                    ))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            Vec::new(),
        ));
        if blocked.len() == candidates.len() {
            let b = blocked[0].blocked_by.as_ref();
            for c in &blocked {
                if c.blocked_by.as_ref().is_some_and(|b| b.kind == super::BlacklistKind::AliasOnly) && !c.loaded {
                    proposed.push(modprobe_proposal(&c.module));
                }
            }
            (
                Confidence::Suspected,
                if important { Severity::Warning } else { Severity::Notice },
                format!(
                    "Every module that supports this device is blocked ({}). Automatic loading is disabled, so the device stays without a driver.",
                    b.map_or("see evidence".to_string(), |b| b.source.clone())
                ),
            )
        } else if !loaded.is_empty() {
            (
                Confidence::Suspected,
                if important { Severity::Warning } else { Severity::Notice },
                format!(
                    "{} {} {} loaded but did not bind to this device; probing may have failed or another driver claimed it first.",
                    if loaded.len() == 1 { "Module" } else { "Modules" },
                    loaded.iter().map(|c| c.module.as_str()).collect::<Vec<_>>().join(", "),
                    if loaded.len() == 1 { "is" } else { "are" }
                ),
            )
        } else {
            if let Some(c) = candidates.iter().find(|c| c.blocked_by.is_none() && !c.builtin) {
                proposed.push(modprobe_proposal(&c.module));
            }
            (Confidence::Suspected, if important { Severity::Warning } else { Severity::Notice }, "A supporting module exists but is not loaded. Automatic loading normally happens at boot; check the logs for a load or probe failure.".to_string())
        }
    };
    if !related.is_empty() {
        evidence.push(ev(
            "warning-or-worse log lines that mention this device",
            related.iter().take(10).map(|e| e.origin.clone()).collect(),
        ));
    }
    let mut f = finding(
        format!("dev-nodriver:{}:{}", d.bus, d.name),
        format!("No driver bound to {label}"),
        confidence,
        severity,
        summary,
        evidence,
    );
    if !known {
        f.missing.push(if d.modalias.value().is_some() {
            "modules.alias for this kernel".into()
        } else {
            "the modalias of the device".into()
        });
    }
    DeviceFinding { kind: DeviceIssueKind::NoDriver, subject: key(d), finding: f, proposed }
}

#[cfg(test)]
mod tests {
    use super::super::scan::fixture::Fx;
    use super::super::{DeviceScanOptions, DeviceScanner};
    use super::*;
    use hypsicare_core::{CancelToken, CommandRunner, EventSource, ScriptedCommandRunner, Timestamp};
    use std::sync::Arc;

    fn kev(ms: i64, sev: Severity, msg: &str, n: u32) -> Event {
        let mut e = Event::new(
            Timestamp::new(ms, 0),
            sev,
            EventSource::Kernel,
            msg,
            EventOrigin::new("journal", format!("c{n}")),
        );
        e.process = Some("kernel".into());
        e
    }

    fn snapshot(fx: &Fx, r: Arc<ScriptedCommandRunner>) -> DeviceSnapshot {
        let runner: Arc<dyn CommandRunner> = r;
        DeviceScanner::new(&fx.root, runner).scan(&DeviceScanOptions::default(), &CancelToken::new())
    }

    fn base() -> Fx {
        let fx = Fx::new();
        fx.file("/proc/sys/kernel/osrelease", "6.8.0-test\n");
        fx.file("/proc/sys/kernel/tainted", "0\n");
        fx.file("/proc/cmdline", "ro\n");
        fx.file("/lib/modules/6.8.0-test/modules.alias", "alias pci:v000014C3d00007961sv*sd*bc02sc*i* mt7921e\nalias pci:v000010DEd00002684sv*sd*bc03sc*i* nouveau\nalias pci:v000010DEd00002684sv*sd*bc03sc*i* nvidia\nalias pci:v00008086d0000A0F0sv*sd*bc02sc*i* iwlwifi\n");
        fx
    }

    fn analysis(fx: &Fx, events: &[Event]) -> DeviceAnalysis {
        analyze_devices(&snapshot(fx, Arc::new(ScriptedCommandRunner::new())), events, &[])
    }

    #[test]
    fn unloaded_candidate_gets_modprobe_proposal_and_related_events() {
        let fx = base();
        fx.pci("0000:03:00.0", "14c3", "7961", "028000", None);
        let evs = [
            kev(10, Severity::Error, "mt7921e 0000:03:00.0: probe with driver mt7921e failed with error -110", 1),
            kev(11, Severity::Info, "unrelated 0000:09:00.0 text", 2),
        ];
        let a = analysis(&fx, &evs);
        let f = a.findings.iter().find(|f| f.kind == DeviceIssueKind::NoDriver).expect("finding");
        assert_eq!(f.subject, "pci:0000:03:00.0");
        assert_eq!(f.finding.confidence, Confidence::Suspected);
        assert_eq!(f.proposed[0].argv, ["modprobe", "mt7921e"]);
        assert!(f.proposed[0].requires_privilege);
        assert!(f.finding.evidence.iter().any(|e| e.events.iter().any(|o| o.locator == "c1")));
        assert_eq!(a.device_events["pci:0000:03:00.0"].len(), 1);
    }

    #[test]
    fn blacklisted_only_candidates_are_explained() {
        let fx = base();
        fx.pci("0000:03:00.0", "8086", "a0f0", "028000", None);
        fx.file("/etc/modprobe.d/x.conf", "blacklist iwlwifi\n");
        let a = analysis(&fx, &[]);
        let f = &a.findings[0];
        assert!(f.finding.summary.contains("blocked"), "{}", f.finding.summary);
        assert!(f.finding.summary.contains("/etc/modprobe.d/x.conf:1"));
        assert_eq!(
            f.proposed[0].argv,
            ["modprobe", "iwlwifi"],
            "alias-only blacklist does not stop an explicit modprobe"
        );
        // An install override is not bypassed by a plain modprobe, so no proposal.
        fx.file("/etc/modprobe.d/x.conf", "install iwlwifi /bin/false\n");
        let a = analysis(&fx, &[]);
        assert!(a.findings[0].proposed.is_empty());
    }

    #[test]
    fn no_candidates_is_uncertain_and_unjudged_devices_are_silent() {
        let fx = base();
        fx.pci("0000:05:00.0", "1234", "5678", "038000", None);
        fx.pci("0000:00:00.0", "1022", "1480", "060000", None);
        let a = analysis(&fx, &[]);
        assert_eq!(a.findings.len(), 1);
        assert_eq!(a.findings[0].finding.confidence, Confidence::Uncertain);
        assert!(a.findings[0].finding.summary.contains("no kernel module advertises"));
    }

    #[test]
    fn two_loaded_candidates_are_a_suspected_conflict() {
        let fx = base();
        fx.pci("0000:01:00.0", "10de", "2684", "030000", None);
        for m in ["nouveau", "nvidia"] {
            fx.dir(&format!("/sys/module/{m}"));
            fx.file(&format!("/sys/module/{m}/initstate"), "live\n");
        }
        fx.file("/etc/modprobe.d/n.conf", "blacklist nouveau\n");
        let a = analysis(&fx, &[]);
        let c = a.findings.iter().find(|f| f.kind == DeviceIssueKind::SuspectedConflict).expect("conflict");
        assert_eq!(c.finding.confidence, Confidence::Suspected);
        assert!(c.finding.summary.contains("blacklisted module that is loaded anyway"));
        assert!(c.subject.contains("nouveau") && c.subject.contains("nvidia"));
        // The same machine also reports the missing driver itself.
        assert!(a.findings.iter().any(|f| f.kind == DeviceIssueKind::NoDriver));
    }

    #[test]
    fn healthy_nvidia_setup_with_blocked_nouveau_is_not_a_conflict() {
        let fx = base();
        fx.pci("0000:01:00.0", "10de", "2684", "030000", Some("nvidia"));
        fx.driver_module("pci", "nvidia", "nvidia", true);
        fx.file("/etc/modprobe.d/n.conf", "blacklist nouveau\n");
        let a = analysis(&fx, &[]);
        assert!(a.findings.is_empty(), "{:?}", a.findings);
    }

    #[test]
    fn taint_finding_distinguishes_setup_from_problem() {
        let fx = base();
        fx.file("/proc/sys/kernel/tainted", "12289\n");
        fx.dir("/sys/module/nvidia");
        fx.file("/sys/module/nvidia/initstate", "live\n");
        fx.file("/sys/module/nvidia/taint", "PO\n");
        let taint_ev = kev(
            5,
            Severity::Warning,
            "nvidia: module verification failed: signature and/or required key missing - tainting kernel",
            7,
        );
        let a = analysis(&fx, &[taint_ev]);
        let f = a.findings.iter().find(|f| f.kind == DeviceIssueKind::KernelTaint).expect("taint");
        assert_eq!(f.finding.severity, Severity::Notice);
        assert_eq!(f.finding.confidence, Confidence::Verified);
        assert!(f.finding.evidence.iter().any(|e| e.description.contains("nvidia (PO)")));
        assert!(f.finding.evidence.iter().any(|e| e.events.iter().any(|o| o.locator == "c7")));
        fx.file("/proc/sys/kernel/tainted", "640\n"); // D + W
        let a = analysis(&fx, &[]);
        let f = a.findings.iter().find(|f| f.kind == DeviceIssueKind::KernelTaint).expect("taint");
        assert_eq!(f.finding.severity, Severity::Warning);
        fx.file("/proc/sys/kernel/tainted", "0\n");
        assert!(analysis(&fx, &[]).findings.iter().all(|f| f.kind != DeviceIssueKind::KernelTaint));
    }

    #[test]
    fn module_load_failure_is_grouped_and_downgraded_when_module_is_live() {
        let fx = base();
        let evs = [
            kev(1, Severity::Error, "rtl8812au: Unknown symbol cfg80211_get_station (err -2)", 1),
            kev(
                2,
                Severity::Error,
                "modprobe: ERROR: could not insert 'rtl8812au': Unknown symbol in module, or unknown parameter (see dmesg)",
                2,
            ),
            {
                let mut e = kev(3, Severity::Error, "Failed to insert module 'foo_bar': No such file or directory", 3);
                e.source = EventSource::Journal;
                e.process = Some("systemd-modules-load".into());
                e
            },
        ];
        let a = analysis(&fx, &evs);
        let m = a.findings.iter().find(|f| f.subject == "rtl8812au").expect("rtl8812au");
        assert_eq!(m.finding.severity, Severity::Error);
        assert_eq!(m.finding.confidence, Confidence::Verified);
        assert_eq!(m.finding.evidence[0].events.len(), 2);
        assert!(a.findings.iter().any(|f| f.subject == "foo_bar"));
        fx.dir("/sys/module/foo_bar");
        fx.file("/sys/module/foo_bar/initstate", "live\n");
        fx.file("/sys/module/foo_bar/taint", "\n");
        fx.pci("0000:09:00.0", "ffff", "0001", "060000", Some("foo_bar"));
        fx.driver_module("pci", "foo_bar", "foo_bar", true);
        let a = analysis(&fx, &evs);
        let m = a.findings.iter().find(|f| f.subject == "foo_bar").expect("foo_bar");
        assert_eq!(m.finding.severity, Severity::Notice);
    }

    #[test]
    fn firmware_failures_attribute_to_devices_and_detect_fallback() {
        let fx = base();
        fx.pci("0000:03:00.0", "8086", "a0f0", "028000", Some("iwlwifi"));
        fx.driver_module("pci", "iwlwifi", "iwlwifi", true);
        fx.pci("0000:0c:00.0", "10de", "2684", "030000", Some("nvidia"));
        fx.driver_module("pci", "nvidia", "nvidia", true);
        let evs = [
            kev(
                1,
                Severity::Warning,
                "iwlwifi 0000:03:00.0: Direct firmware load for iwlwifi-ty-a0-gf-a0-89.ucode failed with error -2",
                1,
            ),
            kev(
                2,
                Severity::Info,
                "iwlwifi 0000:03:00.0: loaded firmware version 86.fb5c9aeb.0 ty-a0-gf-a0-86.ucode op_mode iwlmvm",
                2,
            ),
            kev(
                3,
                Severity::Warning,
                "nvidia 0000:0c:00.0: Direct firmware load for nvidia/gsp_ga10x.bin failed with error -2",
                3,
            ),
            kev(4, Severity::Warning, "r8169 enp9s0: Unable to load firmware rtl_nic/rtl8168h-2.fw (-2)", 4),
        ];
        let a = analysis(&fx, &evs);
        assert_eq!(a.firmware.len(), 4);
        assert_eq!(a.firmware[0].device.as_deref(), Some("pci:0000:03:00.0"));
        let wifi = a.findings.iter().find(|f| f.subject == "pci:0000:03:00.0").expect("wifi");
        assert_eq!(wifi.finding.severity, Severity::Notice, "fallback load seen");
        assert_eq!(wifi.finding.confidence, Confidence::Uncertain);
        let gpu = a.findings.iter().find(|f| f.subject == "pci:0000:0c:00.0").expect("gpu");
        assert_eq!(gpu.finding.severity, Severity::Warning);
        assert!(gpu.finding.summary.contains("nvidia/gsp_ga10x.bin"));
        assert!(gpu.finding.summary.contains("-2 means the file was not found"));
        assert!(a.findings.iter().any(|f| f.subject == "unattributed"));
    }

    #[test]
    fn updates_become_findings_with_exact_argv_and_gaps_are_listed() {
        use super::super::updates::check_package_update;
        let r = ScriptedCommandRunner::new();
        let f = "/lib/modules/6.8.0/extra/nvidia.ko.xz";
        r.ok("rpm", &["-qf", "--queryformat", "%{NAME}\\t%{VERSION}-%{RELEASE}\\n", "--", f], "kmod-nvidia\t565-1\n");
        r.exit("dnf", &["--quiet", "--cacheonly", "check-update"], 100, "kmod-nvidia.x86_64 570-1 rpmfusion\n", "");
        let up = check_package_update(&r, "nvidia", f);
        let r2 = ScriptedCommandRunner::new();
        for p in ["rpm", "dpkg", "pacman"] {
            r2.absent(p);
        }
        let gap = check_package_update(&r2, "foo", f);
        let fx = base();
        let snap = snapshot(&fx, Arc::new(ScriptedCommandRunner::new()));
        let a = analyze_devices(&snap, &[], &[up, gap]);
        let u = a.findings.iter().find(|f| f.kind == DeviceIssueKind::UpdateAvailable).expect("update");
        assert_eq!(u.proposed[0].argv, ["dnf", "upgrade", "kmod-nvidia"]);
        assert!(u.finding.missing[0].contains("cached repository metadata"));
        assert_eq!(a.update_gaps.len(), 1);
        assert_eq!(a.update_gaps[0].0, "foo");
    }

    #[test]
    fn hostile_event_text_cannot_inject_into_findings_argv_or_ids() {
        let fx = base();
        fx.pci("0000:03:00.0", "14c3", "7961", "028000", None);
        let evil = "0000:03:00.0 modprobe: ERROR: could not insert '$(reboot)': ; rm -rf / `id` \u{1b}[2J";
        let a = analysis(&fx, &[kev(1, Severity::Error, evil, 1)]);
        for f in &a.findings {
            for p in &f.proposed {
                assert!(
                    p.argv.iter().all(|x| !x.contains('$') && !x.contains(';') && !x.contains('`')),
                    "{:?}",
                    p.argv
                );
            }
            assert!(!f.finding.id.contains('$'));
        }
    }

    fn journal_ev(ms: i64, msg: &str, n: u32) -> Event {
        let mut e = kev(ms, Severity::Error, msg, n);
        e.source = EventSource::Journal;
        e.process = Some("modprobe".into());
        e
    }

    #[test]
    fn a_loaded_module_without_a_bound_device_is_not_called_unloaded() {
        let fx = base();
        // vboxdrv is loaded (it is in /sys/module) but no device is bound to it.
        fx.dir("/sys/module/vboxdrv");
        fx.file("/sys/module/vboxdrv/initstate", "live\n");
        let evs = [kev(1, Severity::Error, "modprobe: ERROR: could not insert 'vboxdrv': Exec format error", 1)];
        let a = analysis(&fx, &evs);
        let m = a.findings.iter().find(|f| f.subject == "vboxdrv").expect("finding");
        assert!(m.finding.summary.contains("The module is loaded now"), "{}", m.finding.summary);
        assert!(!m.finding.summary.contains("is not loaded now"));
        assert_eq!(m.finding.severity, Severity::Notice);
        assert_eq!(m.finding.confidence, Confidence::Suspected);
        // Absent from /sys/module the same line is a verified, error-level failure.
        let a = analysis(&base(), &evs);
        let m = a.findings.iter().find(|f| f.subject == "vboxdrv").expect("finding");
        assert!(m.finding.summary.contains("The module is not loaded now"));
        assert_eq!((m.finding.severity, m.finding.confidence), (Severity::Error, Confidence::Verified));
    }

    #[test]
    fn user_space_modprobe_lines_do_not_verify_a_module_failure() {
        let fx = base();
        let evs = [journal_ev(1, "modprobe: ERROR: could not insert 'nvidia': Operation not permitted", 1)];
        let a = analysis(&fx, &evs);
        let m = a.findings.iter().find(|f| f.subject == "nvidia").expect("finding");
        assert_eq!(m.finding.confidence, Confidence::Suspected);
        assert!(m.finding.severity != Severity::Error);
        assert!(m.finding.summary.contains("any local user can write"));
    }

    #[test]
    fn bound_device_with_a_loaded_blacklisted_rival_is_a_suspected_conflict() {
        let fx = base();
        fx.pci("0000:01:00.0", "10de", "2684", "030000", Some("nvidia"));
        fx.driver_module("pci", "nvidia", "nvidia", true);
        fx.file("/etc/modprobe.d/n.conf", "blacklist nouveau\n");
        // nouveau is blacklisted, yet loaded (for example from the initramfs).
        fx.dir("/sys/module/nouveau");
        fx.file("/sys/module/nouveau/initstate", "live\n");
        let a = analysis(&fx, &[]);
        let c = a.findings.iter().find(|f| f.kind == DeviceIssueKind::SuspectedConflict).expect("conflict");
        assert_eq!(c.finding.confidence, Confidence::Suspected);
        assert!(c.finding.summary.contains("nvidia") && c.finding.summary.contains("nouveau"));
        assert!(c.finding.summary.contains("is loaded although a blacklist rule blocks it"));
        assert!(c.subject.contains("nouveau"));
        // Without the loaded rival there is nothing to report.
        std::fs::remove_dir_all(fx.root.path("/sys/module/nouveau")).expect("rm");
        assert!(analysis(&fx, &[]).findings.is_empty());
    }

    #[test]
    fn user_space_firmware_lines_do_not_make_a_confident_finding() {
        let fx = base();
        fx.pci("0000:03:00.0", "8086", "a0f0", "028000", Some("iwlwifi"));
        fx.driver_module("pci", "iwlwifi", "iwlwifi", true);
        let line = "iwlwifi 0000:03:00.0: Direct firmware load for iwlwifi-x.ucode failed with error -2";
        // From the kernel: a real, suspected finding at warning level.
        let a = analysis(&fx, &[kev(1, Severity::Warning, line, 1)]);
        let f = a.findings.iter().find(|f| f.subject == "pci:0000:03:00.0").expect("kernel finding");
        assert_eq!((f.finding.confidence, f.finding.severity), (Confidence::Suspected, Severity::Warning));
        // The same text from a user-space logger: demoted, and the finding says why.
        let mut forged = kev(1, Severity::Warning, line, 2);
        forged.source = EventSource::Journal;
        forged.process = Some("logger".into());
        let a = analysis(&fx, &[forged]);
        let f = a.findings.iter().find(|f| f.subject == "pci:0000:03:00.0").expect("forged finding");
        assert_eq!((f.finding.confidence, f.finding.severity), (Confidence::Uncertain, Severity::Notice));
        assert!(f.finding.missing.iter().any(|m| m.contains("any local user can write")));
    }
}
