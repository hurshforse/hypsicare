//! `/dev/kmsg` reader.
//!
//! The device is opened `O_NONBLOCK` and read until `EAGAIN`, so reading never blocks waiting for new
//! records (a plain `read_to_end` on the device would). `EPIPE` means the ring wrapped past our
//! position: it is noted and reading continues. `EPERM`/`EACCES` (`kernel.dmesg_restrict=1`) is
//! reported as `PermissionDenied`.
//!
//! Record text is kept exactly as the kernel prints it: non-printable bytes arrive as `\xNN` escapes and
//! are *not* decoded, so a hostile message cannot inject terminal control codes through this source.
//! Timestamps are `CLOCK_MONOTONIC` microseconds; wall time is `boot wall time + usec`, which drifts from
//! real time by the time the machine spent suspended.

use super::{BootSelector, EventBatch, EventQuery, EventSourceReader, classify::Classifier};
use crate::common::cap_message;
use hypsicare_core::{
    BootId, CancelToken, Event, EventOrigin, EventSource, Missing, Reading, Severity, SysRoot, Timestamp,
};
use std::io::Read;
use std::os::unix::fs::OpenOptionsExt;

/// Upper bound on bytes read from the ring in one call.
const MAX_READ_BYTES: usize = 32 * 1024 * 1024;

/// Converts kernel monotonic microseconds to wall milliseconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BootClock {
    /// Wall-clock time of boot in unix milliseconds.
    pub boot_wall_ms: i64,
}

impl BootClock {
    /// Reads `btime` from `/proc/stat` through `root`.
    #[must_use]
    pub fn detect(root: &SysRoot) -> Reading<BootClock> {
        root.read_to_string("/proc/stat").and_then(|text| {
            text.lines().find_map(|l| l.strip_prefix("btime ")).and_then(|v| v.trim().parse::<i64>().ok()).map_or_else(
                || Reading::missing_with(hypsicare_core::Unavailable::Error, "/proc/stat has no btime line"),
                |secs| Reading::Value(BootClock { boot_wall_ms: secs.saturating_mul(1000) }),
            )
        })
    }

    fn wall_ms(self, usec: u64) -> i64 {
        self.boot_wall_ms.saturating_add(i64::try_from(usec / 1000).unwrap_or(i64::MAX))
    }
}

/// One raw `/dev/kmsg` record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KmsgRecord {
    /// Syslog facility (`pri >> 3`); 0 is the kernel.
    pub facility: u8,
    /// Severity 0..=7.
    pub level: u8,
    /// Ring sequence number.
    pub seq: u64,
    /// Microseconds since boot (`CLOCK_MONOTONIC`).
    pub usec: u64,
    /// Message text with kernel escapes left as they are.
    pub message: String,
    /// `KEY=VALUE` continuation lines (`SUBSYSTEM=`, `DEVICE=`).
    pub dict: Vec<(String, String)>,
}

/// Parses a stream of `/dev/kmsg` records (one record per line; continuation lines start with a space).
/// Returns the records and the number of malformed ones.
#[must_use]
pub fn parse_kmsg_stream(data: &[u8]) -> (Vec<KmsgRecord>, u64) {
    let mut out: Vec<KmsgRecord> = Vec::new();
    let mut bad = 0_u64;
    for raw in data.split(|b| *b == b'\n') {
        if raw.is_empty() {
            continue;
        }
        if raw[0] == b' ' {
            // Continuation: dictionary entries of the previous record.
            if let Some(last) = out.last_mut() {
                let t = String::from_utf8_lossy(raw);
                if let Some((k, v)) = t.trim_start().split_once('=') {
                    last.dict.push((k.to_string(), v.to_string()));
                }
            }
            continue;
        }
        let text = String::from_utf8_lossy(raw);
        let Some((head, msg)) = text.split_once(';') else {
            bad += 1;
            continue;
        };
        let mut f = head.split(',');
        let parsed = (|| {
            let pri: u32 = f.next()?.trim().parse().ok()?;
            let seq: u64 = f.next()?.trim().parse().ok()?;
            let usec: u64 = f.next()?.trim().parse().ok()?;
            Some((pri, seq, usec))
        })();
        match parsed {
            Some((pri, seq, usec)) => out.push(KmsgRecord {
                facility: u8::try_from((pri >> 3).min(255)).unwrap_or(255),
                level: u8::try_from(pri & 7).unwrap_or(6),
                seq,
                usec,
                message: msg.to_string(),
                dict: Vec::new(),
            }),
            None => bad += 1,
        }
    }
    (out, bad)
}

/// Reads the kernel ring buffer.
#[derive(Debug, Clone)]
pub struct KmsgReader {
    root: SysRoot,
    boot_id: Option<BootId>,
    clock: Reading<BootClock>,
}

impl KmsgReader {
    /// A reader over `root` (`/dev/kmsg`, `/proc/stat`, boot id are all read through it).
    #[must_use]
    pub fn new(root: &SysRoot) -> Self {
        Self { root: root.clone(), boot_id: BootId::read(root).into_value(), clock: BootClock::detect(root) }
    }

    /// Overrides the boot clock (tests).
    #[must_use]
    pub fn with_clock(mut self, clock: BootClock) -> Self {
        self.clock = Reading::Value(clock);
        self
    }

    fn read_ring(&self) -> Result<(Vec<u8>, bool, bool), Missing> {
        let path = self.root.path("/dev/kmsg");
        let mut f = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&path)
            .map_err(|e| Missing::from_io(&e, "/dev/kmsg"))?;
        let mut data = Vec::new();
        let mut buf = vec![0_u8; 16 * 1024];
        let (mut overwritten, mut capped) = (false, false);
        loop {
            match f.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    data.extend_from_slice(&buf[..n]);
                    if data.len() >= MAX_READ_BYTES {
                        capped = true;
                        break;
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => overwritten = true,
                Err(e) => {
                    if data.is_empty() {
                        return Err(Missing::from_io(&e, "/dev/kmsg"));
                    }
                    break;
                }
            }
        }
        Ok((data, overwritten, capped))
    }
}

/// Splits `name[pid]: text` (the prefix user-space loggers put on `/dev/kmsg` records).
fn split_userspace_prefix(msg: &str) -> (Option<String>, Option<u32>, String) {
    let Some((head, rest)) = msg.split_once(": ") else { return (None, None, msg.to_string()) };
    let (name, pid) = match head.split_once('[') {
        Some((n, p)) => match p.strip_suffix(']').and_then(|p| p.parse::<u32>().ok()) {
            Some(pid) => (n, Some(pid)),
            None => return (None, None, msg.to_string()),
        },
        None => (head, None),
    };
    let ok = !name.is_empty() && name.len() <= 64 && name.bytes().all(|b| b.is_ascii_graphic() && b != b':');
    if ok { (Some(name.to_string()), pid, rest.to_string()) } else { (None, None, msg.to_string()) }
}

impl EventSourceReader for KmsgReader {
    fn name(&self) -> &str {
        "kmsg"
    }

    fn read(&self, query: &EventQuery, cancel: &CancelToken) -> Reading<EventBatch> {
        if matches!(query.boot, BootSelector::Previous(_)) {
            return Reading::missing_with(
                hypsicare_core::Unavailable::Unsupported,
                "/dev/kmsg only holds the current boot",
            );
        }
        if let (BootSelector::Id(want), Some(have)) = (&query.boot, &self.boot_id)
            && want != have
        {
            return Reading::missing_with(
                hypsicare_core::Unavailable::Unsupported,
                "/dev/kmsg only holds the current boot",
            );
        }
        let clock = match &self.clock {
            Reading::Value(c) => *c,
            Reading::Unavailable(m) => {
                return Reading::missing_with(m.kind, format!("cannot convert kmsg timestamps to wall time: {m}"));
            }
        };
        let (data, overwritten, capped) = match self.read_ring() {
            Ok(x) => x,
            Err(m) => return Reading::Unavailable(m),
        };
        if cancel.is_cancelled() {
            return Reading::missing_with(hypsicare_core::Unavailable::Error, "cancelled");
        }
        let (records, malformed) = parse_kmsg_stream(&data);
        let mut batch = EventBatch { malformed, ..EventBatch::default() };
        if overwritten {
            batch.notes.push("kernel ring buffer wrapped while reading: some records were overwritten".into());
        }
        if capped {
            batch.truncated = true;
            batch.notes.push("kmsg read stopped at the size cap".into());
        }
        let boot_label = self.boot_id.as_ref().map_or("unknown", BootId::as_str).to_string();
        for r in records {
            let severity = Severity::from_syslog(r.level).unwrap_or(Severity::Info);
            // Only facility 0 is the kernel itself. Anything else was written to /dev/kmsg by a user-space
            // process (systemd's early-boot messages, `echo > /dev/kmsg`) and gets the identity it declares.
            let (source, process, pid, text) = if r.facility == 0 {
                (EventSource::Kernel, Some("kernel".to_string()), None, r.message)
            } else {
                let (name, pid, rest) = split_userspace_prefix(&r.message);
                let source = if name.as_deref() == Some("systemd") && pid == Some(1) {
                    EventSource::Service
                } else {
                    EventSource::Journal
                };
                (source, name, pid, rest)
            };
            let mut e = Event::new(
                Timestamp::new(clock.wall_ms(r.usec), r.usec.saturating_mul(1000)),
                severity,
                source,
                cap_message(text),
                EventOrigin::new("kmsg", format!("{boot_label}:{}", r.seq)),
            );
            e.boot_id = self.boot_id.clone();
            e.pid = pid;
            e.component = if r.facility == 0 {
                r.dict.iter().find(|(k, _)| k == "SUBSYSTEM").map(|(_, v)| v.clone()).or_else(|| Some("kernel".into()))
            } else {
                process.clone()
            };
            e.process = process;
            Classifier::builtin().tag_event(&mut e);
            if query.accepts(&e) {
                batch.events.push(e);
            }
        }
        if query.limit > 0 && batch.events.len() > query.limit {
            let drop = batch.events.len() - query.limit;
            batch.events.drain(..drop);
            batch.truncated = true;
        }
        batch.next_cursor = batch.events.last().map(|e| e.origin.locator.clone());
        Reading::Value(batch)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = "6,1,1000,-;Linux version 6.1.0\n\
        4,2,2500,-;ata3: hard resetting link\n SUBSYSTEM=ata\n DEVICE=+ata:3\n\
        3,3,9000000,c;Out of memory: Killed process 77 (x) total-vm:1kB\n\
        garbage line\n\
        x,y,z;nonsense\n\
        6,4,10,-;msg with ; semicolons ;;\n";

    #[test]
    fn stream_parser_handles_dict_garbage_and_semicolons() {
        let (recs, bad) = parse_kmsg_stream(SAMPLE.as_bytes());
        assert_eq!(recs.len(), 4);
        assert_eq!(bad, 2);
        assert_eq!(recs[1].level, 4);
        assert_eq!(
            recs[1].dict,
            vec![("SUBSYSTEM".to_string(), "ata".to_string()), ("DEVICE".to_string(), "+ata:3".to_string())]
        );
        assert_eq!(recs[3].message, "msg with ; semicolons ;;");
        assert_eq!(recs[2].usec, 9_000_000);
        assert_eq!(recs[0].facility, 0);
    }

    fn fixture(content: &str) -> (tempfile::TempDir, SysRoot) {
        let d = tempfile::tempdir().expect("tmp");
        let root = SysRoot::new(d.path());
        for (p, c) in [
            ("dev/kmsg", content),
            ("proc/stat", "cpu 1 2 3\nbtime 1700000000\n"),
            ("proc/sys/kernel/random/boot_id", "189bff63-5f8a-4670-82e6-b9d112526aff\n"),
        ] {
            let path = root.path(format!("/{p}"));
            std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
            std::fs::write(path, c).expect("write");
        }
        (d, root)
    }

    #[test]
    fn reads_fixture_ring_tags_and_converts_time() {
        let (_d, root) = fixture(SAMPLE);
        let r = KmsgReader::new(&root);
        let Reading::Value(b) = r.read(&EventQuery::default(), &CancelToken::new()) else { panic!("unavailable") };
        assert_eq!(b.events.len(), 4);
        assert_eq!(b.malformed, 2);
        let oom = &b.events[2];
        assert_eq!(oom.ts.wall_ms, 1_700_000_000_000 + 9_000);
        assert_eq!(oom.tags, vec![hypsicare_core::EventTag::Oom]);
        assert_eq!(oom.origin.locator, "189bff635f8a467082e6b9d112526aff:3");
        assert_eq!(b.events[1].component.as_deref(), Some("ata"));
        assert_eq!(b.events[1].tags, vec![hypsicare_core::EventTag::StorageTimeout]);
        // Severity filter applies in-process.
        let q = EventQuery { min_severity: Some(Severity::Error), ..EventQuery::default() };
        let Reading::Value(b) = r.read(&q, &CancelToken::new()) else { panic!("unavailable") };
        assert_eq!(b.events.len(), 1);
    }

    #[test]
    fn previous_boot_is_unsupported_and_missing_device_is_not_present() {
        let (_d, root) = fixture("");
        let r = KmsgReader::new(&root);
        let q = EventQuery { boot: BootSelector::Previous(1), ..EventQuery::default() };
        let Reading::Unavailable(m) = r.read(&q, &CancelToken::new()) else { panic!("value") };
        assert_eq!(m.kind, hypsicare_core::Unavailable::Unsupported);

        let d = tempfile::tempdir().expect("tmp");
        let r = KmsgReader::new(&SysRoot::new(d.path()));
        let Reading::Unavailable(m) = r.read(&EventQuery::default(), &CancelToken::new()) else { panic!("value") };
        // No /proc/stat in the fixture: the clock is what is missing.
        assert_eq!(m.kind, hypsicare_core::Unavailable::NotPresent);
    }

    #[test]
    fn permission_denied_is_reported() {
        use std::os::unix::fs::PermissionsExt;
        let (_d, root) = fixture(SAMPLE);
        let p = root.path("/dev/kmsg");
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o000)).expect("chmod");
        if std::fs::File::open(&p).is_ok() {
            return; // running as root: cannot provoke EACCES
        }
        let Reading::Unavailable(m) = KmsgReader::new(&root).read(&EventQuery::default(), &CancelToken::new()) else {
            panic!("value")
        };
        assert_eq!(m.kind, hypsicare_core::Unavailable::PermissionDenied);
    }

    #[test]
    fn limit_keeps_newest() {
        let (_d, root) = fixture(SAMPLE);
        let q = EventQuery { limit: 2, ..EventQuery::default() };
        let Reading::Value(b) = KmsgReader::new(&root).read(&q, &CancelToken::new()) else { panic!("unavailable") };
        assert_eq!(b.events.len(), 2);
        assert!(b.truncated);
        assert_eq!(b.next_cursor.as_deref(), Some("189bff635f8a467082e6b9d112526aff:4"));
    }

    #[test]
    fn escapes_are_left_inert() {
        let (recs, _) = parse_kmsg_stream(b"6,1,1,-;evil \\x1b[2J \\x5c done\n");
        assert_eq!(recs[0].message, "evil \\x1b[2J \\x5c done");
    }

    #[test]
    fn only_facility_zero_is_the_kernel() {
        let ring = "6,1,1000,-;usb 1-2: USB disconnect, device number 5\n\
            14,2,2000,-;BUG: soft lockup - CPU#1 stuck for 22s! [x:1]\n\
            30,3,3000,-;systemd[1]: foo.service: Failed with result 'exit-code'.\n\
            30,4,4000,-;evil[4242]: foo.service: Failed with result 'exit-code'.\n";
        let (_d, root) = fixture(ring);
        let Reading::Value(b) = KmsgReader::new(&root).read(&EventQuery::default(), &CancelToken::new()) else {
            panic!("unavailable")
        };
        assert_eq!(b.events.len(), 4);
        assert_eq!(b.events[0].source, EventSource::Kernel);
        assert_eq!(b.events[0].process.as_deref(), Some("kernel"));
        // A user-space writer's "BUG: soft lockup" is not a kernel lockup.
        assert_eq!(b.events[1].source, EventSource::Journal);
        assert!(b.events[1].tags.is_empty());
        // systemd[1] keeps service-manager provenance; another name does not borrow it.
        assert_eq!(b.events[2].source, EventSource::Service);
        assert_eq!(b.events[2].tags, vec![hypsicare_core::EventTag::UnitFailed]);
        assert_eq!(b.events[2].message, "foo.service: Failed with result 'exit-code'.");
        assert_eq!((b.events[3].source, b.events[3].pid), (EventSource::Journal, Some(4242)));
        assert!(b.events[3].tags.is_empty());
    }
}
