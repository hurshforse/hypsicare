//! A deterministic synthetic event stream for `--demo` and the tests: six boots, 120 000 events of every
//! severity and source, the events the other demo views cite (so every evidence link resolves), a source gap
//! and one recorded session that cannot be read.

use super::provider::{BootChoice, ChoiceKind, Density, EventsProvider, Page, PageRequest};
use crate::views::{devices, os_stability};
use hypsicare_core::{
    BootId, CancelToken, Event, EventOrigin, EventSource, EventTag, Missing, Reading, Severity, Timestamp,
};
use hypsicare_store::Order;

/// Events of the full demo.
pub(crate) const DEMO_LEN: usize = 120_000;
/// Boots of the demo.
const BOOTS: usize = 6;
/// Length of the synthetic history.
const SPAN_MS: i64 = 6 * 86_400_000;

struct Tpl {
    sev: Severity,
    src: EventSource,
    comp: Option<&'static str>,
    unit: Option<&'static str>,
    process: Option<&'static str>,
    msg: &'static str,
    tags: &'static [EventTag],
    weight: u32,
}

#[allow(clippy::too_many_arguments)]
const fn tpl(
    sev: Severity,
    src: EventSource,
    comp: Option<&'static str>,
    unit: Option<&'static str>,
    process: Option<&'static str>,
    msg: &'static str,
    tags: &'static [EventTag],
    weight: u32,
) -> Tpl {
    Tpl { sev, src, comp, unit, process, msg, tags, weight }
}

const TEMPLATES: &[Tpl] = &[
    tpl(
        Severity::Info,
        EventSource::Journal,
        None,
        Some("demo-indexer.service"),
        Some("demo-indexer"),
        "indexed {n} files in the demo library",
        &[],
        30,
    ),
    tpl(
        Severity::Info,
        EventSource::Journal,
        None,
        Some("demo-sync.service"),
        Some("demo-sync"),
        "sync cycle {n} finished without changes",
        &[],
        24,
    ),
    tpl(
        Severity::Debug,
        EventSource::Journal,
        None,
        Some("demo-sync.service"),
        Some("demo-sync"),
        "polling remote, attempt {n}",
        &[],
        16,
    ),
    tpl(
        Severity::Notice,
        EventSource::Service,
        None,
        Some("demo-timer.service"),
        Some("systemd"),
        "Started demo-timer.service run {n}",
        &[],
        10,
    ),
    tpl(
        Severity::Info,
        EventSource::Kernel,
        Some("usb"),
        None,
        None,
        "usb 1-{n}: new full-speed USB device (synthetic)",
        &[],
        5,
    ),
    tpl(
        Severity::Info,
        EventSource::Network,
        Some("NetworkManager"),
        None,
        Some("NetworkManager"),
        "enp5s0: DHCP lease renewed, {n} s remaining",
        &[],
        5,
    ),
    tpl(
        Severity::Notice,
        EventSource::Journal,
        None,
        Some("demo-browser.service"),
        Some("demo-browser"),
        "renderer {n} started",
        &[],
        4,
    ),
    tpl(
        Severity::Warning,
        EventSource::Journal,
        None,
        Some("demo-browser.service"),
        Some("demo-browser"),
        "slow frame: {n} ms",
        &[],
        3,
    ),
    tpl(
        Severity::Warning,
        EventSource::Kernel,
        Some("pcieport"),
        None,
        None,
        "pcieport 0000:00:01.{n}: AER: Corrected error received (synthetic)",
        &[EventTag::PcieAer],
        2,
    ),
    tpl(
        Severity::Warning,
        EventSource::Hardware,
        Some("EDAC"),
        None,
        None,
        "EDAC MC0: {n} CE memory read error on DIMM_A1 (synthetic)",
        &[EventTag::Edac],
        1,
    ),
    tpl(
        Severity::Warning,
        EventSource::Kernel,
        Some("thermal"),
        None,
        None,
        "CPU{n}: Core temperature above threshold, cpu clock throttled",
        &[EventTag::Thermal],
        1,
    ),
    tpl(
        Severity::Error,
        EventSource::Journal,
        None,
        Some("demo-indexer.service"),
        Some("demo-indexer"),
        "database error {n}: disk image is malformed (synthetic)",
        &[],
        2,
    ),
    tpl(
        Severity::Error,
        EventSource::Service,
        None,
        Some("demo-indexer.service"),
        Some("systemd"),
        "demo-indexer.service: Failed with result 'exit-code' ({n})",
        &[EventTag::UnitFailed],
        1,
    ),
    tpl(
        Severity::Error,
        EventSource::Kernel,
        Some("nvme"),
        None,
        None,
        "nvme nvme0: I/O {n} QID 3 timeout, aborting (synthetic)",
        &[EventTag::StorageTimeout],
        1,
    ),
    tpl(
        Severity::Error,
        EventSource::Journal,
        None,
        None,
        Some("demo-render"),
        "demo-render[{n}]: segfault at 0 ip 00007f in libdemo.so (synthetic)",
        &[EventTag::Crash],
        1,
    ),
    tpl(
        Severity::Critical,
        EventSource::Kernel,
        Some("oom"),
        None,
        None,
        "Out of memory: Killed process {n} (demo-render) (synthetic)",
        &[EventTag::Oom],
        1,
    ),
    tpl(
        Severity::Info,
        EventSource::Recorder,
        Some("recorder"),
        None,
        Some("hypsicare-recorder"),
        "annotation {n}: marked by the user (synthetic)",
        &[],
        1,
    ),
    tpl(
        Severity::Info,
        EventSource::Test,
        Some("tests"),
        None,
        None,
        "RAM test pass {n} finished, no errors (synthetic)",
        &[],
        1,
    ),
];

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        self.0 >> 33
    }
}

/// The boot id of demo boot `i` (0 is the oldest).
pub(crate) fn boot_id(i: usize) -> BootId {
    BootId(format!("demo-boot-{i:02}-0000000000000000000000"))
}

/// The synthetic provider.
pub(crate) struct DemoEvents {
    events: Vec<Event>,
}

impl DemoEvents {
    /// The full demo (120 000 events).
    pub(crate) fn new(now_ms: i64) -> Self {
        Self::with_len(now_ms, DEMO_LEN)
    }

    /// A demo of `len` generated events (plus the ones other views cite).
    pub(crate) fn with_len(now_ms: i64, len: usize) -> Self {
        let total_weight: u32 = TEMPLATES.iter().map(|t| t.weight).sum();
        let mut rng = Rng(0x00C0_FFEE_D1A6);
        let mut events: Vec<Event> = Vec::with_capacity(len + 32);
        let step = (SPAN_MS / len.max(1) as i64).max(1);
        for i in 0..len {
            // a burst of trouble about 62 % into the history (so the strip has something to show)
            let burst = len > 0 && i * 100 / len == 62 && rng.next() % 5 < 3;
            let tp = if burst {
                let bad: Vec<&Tpl> = TEMPLATES.iter().filter(|t| t.sev.is_at_least(Severity::Warning)).collect();
                bad[(rng.next() % bad.len() as u64) as usize]
            } else {
                let mut pick = (rng.next() % u64::from(total_weight)) as u32;
                TEMPLATES
                    .iter()
                    .find(|t| {
                        if pick < t.weight {
                            true
                        } else {
                            pick -= t.weight;
                            false
                        }
                    })
                    .unwrap_or(&TEMPLATES[0])
            };
            let ago = (len - i) as i64 * step + 4 * 60_000;
            let boot = i * BOOTS / len.max(1);
            let n = rng.next() % 9_000 + 100;
            let wall = now_ms - ago;
            let msg = format!("[demo] {}", tp.msg.replace("{n}", &n.to_string()));
            let mut e = Event::new(
                Timestamp::new(wall, (i as u64 % 1_000_000) * 1_000_000),
                tp.sev,
                tp.src,
                msg,
                EventOrigin::new("demo", format!("demo:gen:{i}")),
            );
            e.boot_id = Some(boot_id(boot));
            e.component = tp.comp.map(str::to_string);
            e.unit = tp.unit.map(str::to_string);
            e.process = tp.process.map(str::to_string);
            e.pid = tp.process.map(|_| (n + 300) as u32);
            e.tags = tp.tags.to_vec();
            events.push(e);
        }
        events.extend(overview_events(now_ms));
        events.extend(devices::demo::data(now_ms).events);
        events.extend(os_stability::demo::data(now_ms).events);
        let last = Some(boot_id(BOOTS - 1));
        for e in &mut events {
            if e.boot_id.is_none() {
                e.boot_id.clone_from(&last);
            }
        }
        events.sort_by_key(|e| e.ts.wall_ms);
        Self { events }
    }

    fn matching(&self, req: &PageRequest) -> Result<Vec<&Event>, Missing> {
        let boot = match req.choice.kind {
            ChoiceKind::DemoAll => None,
            ChoiceKind::CurrentBoot => Some(boot_id(BOOTS - 1)),
            ChoiceKind::PreviousBoot => Some(boot_id(BOOTS - 2)),
            ChoiceKind::DemoUnreadable => {
                return Err(Missing::error(
                    "the recording could not be read: checksum mismatch in segment 3 (synthetic)",
                ));
            }
            ChoiceKind::Session(_) => return Err(Missing::not_present("no such recorded session")),
        };
        Ok(self
            .events
            .iter()
            .filter(|e| boot.as_ref().is_none_or(|b| e.boot_id.as_ref() == Some(b)))
            .filter(|e| req.filter.matches(e))
            .collect())
    }
}

/// The six events the Overview shows, with the same origins.
fn overview_events(now_ms: i64) -> Vec<Event> {
    let mk = |ago_s: i64, sev: Severity, src: EventSource, msg: &str, unit: Option<&str>, loc: &str| {
        let mut e = Event::new(Timestamp::new(now_ms - ago_s * 1000, 0), sev, src, msg, EventOrigin::new("demo", loc));
        e.unit = unit.map(str::to_string);
        e
    };
    vec![
        mk(
            95,
            Severity::Warning,
            EventSource::Kernel,
            "[demo] PCIe link retrain on 0000:08:00.0 (synthetic event)",
            None,
            "demo:1",
        ),
        mk(
            610,
            Severity::Error,
            EventSource::Service,
            "[demo] demo-indexer.service entered failed state (synthetic event)",
            Some("demo-indexer.service"),
            "demo:2",
        ),
        mk(
            1_900,
            Severity::Warning,
            EventSource::Hardware,
            "[demo] corrected memory error reported by EDAC (synthetic event)",
            None,
            "demo:3",
        ),
        mk(
            3_400,
            Severity::Notice,
            EventSource::Network,
            "[demo] link enp5s0 renegotiated to 2.5 Gbit/s (synthetic event)",
            None,
            "demo:4",
        ),
        mk(
            7_200,
            Severity::Warning,
            EventSource::Journal,
            "[demo] demo-browser: GPU process crashed, restarting (synthetic event)",
            None,
            "demo:5",
        ),
        mk(
            9_800,
            Severity::Warning,
            EventSource::Kernel,
            "[demo] nvme0: I/O timeout, resetting controller (synthetic event)",
            None,
            "demo:6",
        ),
    ]
}

impl EventsProvider for DemoEvents {
    fn choices(&self, _cancel: &CancelToken) -> (Vec<BootChoice>, Vec<String>) {
        let c = |id: &str, label: &str, kind| BootChoice { id: id.into(), label: label.into(), kind };
        (
            vec![
                c("demo-all", "All retained boots (demo)", ChoiceKind::DemoAll),
                c("demo-current", "Current boot (demo)", ChoiceKind::CurrentBoot),
                c("demo-previous", "Previous boot (demo)", ChoiceKind::PreviousBoot),
                c("demo-broken", "Recorded session 2026-12-01 (demo, unreadable)", ChoiceKind::DemoUnreadable),
            ],
            Vec::new(),
        )
    }

    fn page(&self, req: &PageRequest, _cancel: &CancelToken) -> Result<Page, Missing> {
        let m = self.matching(req)?;
        let total = m.len();
        let start = req.cursor.as_deref().and_then(|c| c.parse().ok()).unwrap_or(0_usize).min(total);
        let end = (start + req.limit).min(total);
        let events: Vec<Event> = match req.order {
            Order::Newest => m.iter().rev().skip(start).take(end - start).map(|e| (*e).clone()).collect(),
            _ => m.iter().skip(start).take(end - start).map(|e| (*e).clone()).collect(),
        };
        Ok(Page {
            events,
            next: (end < total).then(|| end.to_string()),
            total: Some(total as u64),
            total_is_lower_bound: false,
            notes: vec!["kernel ring buffer: permission denied for part of the history (synthetic gap)".into()],
            limit: None,
        })
    }

    fn density(&self, req: &PageRequest, _cancel: &CancelToken) -> Result<Density, Missing> {
        let m = self.matching(req)?;
        Ok(Density::of(m.into_iter(), None))
    }

    fn locate(&self, origin: &EventOrigin, _cancel: &CancelToken) -> Reading<Event> {
        match self.events.iter().find(|e| &e.origin == origin) {
            Some(e) => Reading::Value(e.clone()),
            None => Reading::Unavailable(Missing::not_present("no such event in the demo")),
        }
    }
}
