//! pstore (`/sys/fs/pstore`): crash dumps the kernel saved for the *next* boot.
//!
//! Reading usually needs root (`PermissionDenied` for a normal user, which is reported as such). The
//! reader never deletes or modifies anything. Each `dmesg-*` record yields one summary event (its
//! `Panic#N PartM` / `Oops#N` reason line) plus the kernel lines inside it. Their timestamps are boot
//! relative to a boot that no longer exists, so wall times are *estimated* from the file's mtime
//! (`mtime - (last_line - this_line)`); the origin locator `pstore:<file>:<offset>` is exact.

use super::{BootSelector, EventBatch, EventQuery, EventSourceReader, class_severity, classify::Classifier};
use crate::common::cap_message;
use hypsicare_core::{
    CancelToken, Event, EventOrigin, EventSource, EventTag, Missing, Reading, Severity, SysRoot, Timestamp,
};
use regex::Regex;
use std::sync::OnceLock;

const MAX_RECORD_BYTES: u64 = 1024 * 1024;
const MAX_LINES_PER_RECORD: usize = 4000;

/// Parses the first line of a pstore dmesg record (`Panic#1 Part1`, `Oops#2 Part3`, ...).
/// Returns `(reason, count, part)`.
#[must_use]
pub fn parse_pstore_reason(line: &str) -> Option<(String, u32, u32)> {
    static R: OnceLock<Regex> = OnceLock::new();
    let r = R.get_or_init(|| {
        Regex::new(
            r"^(Panic|Oops|Emergency|Restart|Halt|Poweroff|Kexec|Reboot|SoftLockup|Unknown)#(\d{1,6}) Part(\d{1,6})\b",
        )
        .unwrap_or_else(|e| unreachable!("static regex: {e}"))
    });
    let c = r.captures(line)?;
    Some((c.get(1)?.as_str().to_string(), c.get(2)?.as_str().parse().ok()?, c.get(3)?.as_str().parse().ok()?))
}

/// Reads pstore crash records.
#[derive(Debug, Clone)]
pub struct PstoreReader {
    root: SysRoot,
}

impl PstoreReader {
    /// A reader over `root` (`/sys/fs/pstore`).
    #[must_use]
    pub fn new(root: &SysRoot) -> Self {
        Self { root: root.clone() }
    }
}

fn dmesg_usec(line: &str) -> Option<(u64, &str)> {
    static R: OnceLock<Regex> = OnceLock::new();
    let r =
        R.get_or_init(|| Regex::new(r"^\[\s*(\d{1,10})\.(\d{6})\]\s?(.*)$").unwrap_or_else(|e| unreachable!("{e}")));
    let c = r.captures(line)?;
    let s: u64 = c.get(1)?.as_str().parse().ok()?;
    let u: u64 = c.get(2)?.as_str().parse().ok()?;
    Some((s.saturating_mul(1_000_000).saturating_add(u), c.get(3).map_or("", |m| m.as_str())))
}

impl EventSourceReader for PstoreReader {
    fn name(&self) -> &str {
        "pstore"
    }

    fn read(&self, query: &EventQuery, cancel: &CancelToken) -> Reading<EventBatch> {
        if matches!(query.boot, BootSelector::Current) {
            return Reading::missing_with(
                hypsicare_core::Unavailable::Unsupported,
                "pstore holds records of earlier boots only",
            );
        }
        let names = match self.root.list_dir("/sys/fs/pstore") {
            Reading::Value(n) => n,
            Reading::Unavailable(m) => return Reading::Unavailable(m),
        };
        let mut batch = EventBatch::default();
        if names.is_empty() {
            batch.notes.push("pstore is empty: no crash dump was saved by the previous boot".into());
        }
        let clf = Classifier::builtin();
        for name in names.iter().filter(|n| n.starts_with("dmesg-") || n.starts_with("console-")) {
            if cancel.is_cancelled() {
                batch.truncated = true;
                batch.notes.push(format!("read cancelled before {name}: it and later records were not read"));
                break;
            }
            let logical = format!("/sys/fs/pstore/{name}");
            let phys = self.root.path(&logical);
            let meta = match std::fs::metadata(&phys) {
                Ok(m) => m,
                Err(e) => {
                    return Reading::Unavailable(Missing::from_io(&e, &logical));
                }
            };
            let mtime_ms = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .and_then(|d| i64::try_from(d.as_millis()).ok());
            let Some(mtime_ms) = mtime_ms else {
                batch.notes.push(format!("{name}: no usable modification time; record skipped"));
                continue;
            };
            let bytes = match self.root.read_bytes(&logical) {
                Reading::Value(b) => b,
                Reading::Unavailable(m) => return Reading::Unavailable(m),
            };
            let bytes = if bytes.len() as u64 > MAX_RECORD_BYTES {
                batch.truncated = true;
                &bytes[..usize::try_from(MAX_RECORD_BYTES).unwrap_or(usize::MAX)]
            } else {
                &bytes[..]
            };
            let text = String::from_utf8_lossy(bytes);
            let lines: Vec<(usize, &str)> = {
                let mut off = 0;
                text.split('\n')
                    .map(|l| {
                        let r = (off, l);
                        off += l.len() + 1;
                        r
                    })
                    .take(MAX_LINES_PER_RECORD)
                    .collect()
            };
            let last_usec = lines.iter().filter_map(|(_, l)| dmesg_usec(l).map(|(u, _)| u)).max();
            let reason = lines.first().and_then(|(_, l)| parse_pstore_reason(l));
            if let Some((reason, count, part)) = &reason {
                let mut e = Event::new(
                    Timestamp::new(mtime_ms, 0),
                    if matches!(reason.as_str(), "Panic" | "Oops" | "Emergency") {
                        Severity::Alert
                    } else {
                        Severity::Notice
                    },
                    EventSource::Kernel,
                    format!("pstore record {name}: previous boot saved a kernel dump ({reason}#{count} part {part})"),
                    EventOrigin::new("pstore", format!("{name}:0")),
                );
                e.process = Some("kernel".into());
                e.component = Some("pstore".into());
                if matches!(reason.as_str(), "Panic" | "Oops") {
                    e.tags.push(EventTag::Panic);
                }
                if query.accepts(&e) {
                    batch.events.push(e);
                }
            }
            for (off, l) in &lines {
                let Some((usec, msg)) = dmesg_usec(l) else { continue };
                let back_ms = last_usec.map_or(0, |last| i64::try_from(last.saturating_sub(usec) / 1000).unwrap_or(0));
                let mut e = Event::new(
                    Timestamp::new(mtime_ms.saturating_sub(back_ms), usec.saturating_mul(1000)),
                    Severity::Info,
                    EventSource::Kernel,
                    cap_message(msg.to_string()),
                    EventOrigin::new("pstore", format!("{name}:{off}")),
                );
                e.process = Some("kernel".into());
                e.component = Some("pstore".into());
                let classes = clf.tag_event(&mut e);
                if let Some(sev) = classes.iter().map(|c| class_severity(c.class)).min_by_key(|s| s.as_syslog()) {
                    e.severity = sev;
                }
                if query.accepts(&e) {
                    batch.events.push(e);
                }
            }
        }
        batch.events.sort_by_key(|e| (e.ts.wall_ms, e.ts.boot_ns));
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

    #[test]
    fn reason_line_parser() {
        assert_eq!(parse_pstore_reason("Panic#1 Part1"), Some(("Panic".into(), 1, 1)));
        assert_eq!(parse_pstore_reason("Oops#12 Part3 rest"), Some(("Oops".into(), 12, 3)));
        assert_eq!(parse_pstore_reason("Panic#x Part1"), None);
        assert_eq!(parse_pstore_reason("random"), None);
    }

    #[test]
    fn reads_dump_estimates_time_and_tags() {
        let d = tempfile::tempdir().expect("tmp");
        let root = SysRoot::new(d.path());
        std::fs::create_dir_all(root.path("/sys/fs/pstore")).expect("mkdir");
        std::fs::write(
            root.path("/sys/fs/pstore/dmesg-efi-1700000000001"),
            "Panic#1 Part1\n[  100.000000] nvme nvme0: I/O 5 QID 2 timeout, aborting\n[  160.500000] Kernel panic - not syncing: hung_task: blocked tasks\nnot a stamped line $(id)\n",
        )
        .expect("w");
        let Reading::Value(b) = PstoreReader::new(&root).read(&EventQuery::default(), &CancelToken::new()) else {
            panic!("unavailable")
        };
        assert_eq!(b.events.len(), 3);
        assert!(b.events.iter().any(|e| e.message.contains("Panic#1 part 1") && e.tags == vec![EventTag::Panic]));
        let nvme = b.events.iter().find(|e| e.message.starts_with("nvme")).expect("nvme");
        let panic = b.events.iter().find(|e| e.message.starts_with("Kernel panic")).expect("panic");
        assert_eq!(panic.ts.wall_ms - nvme.ts.wall_ms, 60_500);
        assert!(nvme.tags.contains(&EventTag::StorageTimeout));
        assert!(panic.tags.contains(&EventTag::Panic));
        assert!(panic.origin.locator.starts_with("dmesg-efi-1700000000001:"));
    }

    #[test]
    fn empty_missing_and_current_boot() {
        let d = tempfile::tempdir().expect("tmp");
        let root = SysRoot::new(d.path());
        let r = PstoreReader::new(&root);
        let Reading::Unavailable(m) = r.read(&EventQuery::default(), &CancelToken::new()) else { panic!("value") };
        assert_eq!(m.kind, hypsicare_core::Unavailable::NotPresent);
        std::fs::create_dir_all(root.path("/sys/fs/pstore")).expect("mkdir");
        let Reading::Value(b) = r.read(&EventQuery::default(), &CancelToken::new()) else { panic!("unavailable") };
        assert!(b.events.is_empty());
        assert!(b.notes[0].contains("empty"));
        let q = EventQuery { boot: BootSelector::Current, ..EventQuery::default() };
        assert!(r.read(&q, &CancelToken::new()).is_unavailable());
    }

    #[test]
    fn cancelled_read_is_marked_incomplete() {
        let d = tempfile::tempdir().expect("tmp");
        let root = SysRoot::new(d.path());
        std::fs::create_dir_all(root.path("/sys/fs/pstore")).expect("mkdir");
        std::fs::write(
            root.path("/sys/fs/pstore/dmesg-efi-1"),
            "Panic#1 Part1\n[ 1.000000] Kernel panic - not syncing: x\n",
        )
        .expect("w");
        let cancel = CancelToken::new();
        cancel.cancel();
        let Reading::Value(b) = PstoreReader::new(&root).read(&EventQuery::default(), &cancel) else {
            panic!("unavailable")
        };
        assert!(b.events.is_empty() && b.truncated);
        assert!(b.notes.iter().any(|n| n.contains("cancelled")));
    }
}
