//! Plain log files: `/var/log/{messages,syslog,kern.log,dmesg}` in traditional syslog, ISO-8601 syslog,
//! `dmesg` (`[ 12.345678] ...`) and `dmesg -T` formats, with rotated `.1` / `.N.gz` / `-YYYYMMDD` siblings.
//!
//! Only the tail of a large file is read (default 16 MiB per file), `.gz` files are decompressed with a
//! hard output cap, and every line is treated as untrusted text. File logs carry no boot id and no syslog
//! priority: `Event::boot_id` is `None`, severity starts at `Info` and is raised to the typical severity of
//! the class the classifier recognises. `Timestamp::boot_ns` is the kernel timestamp when the line has one
//! and `0` (unknown) otherwise.

use super::{
    BootSelector, EventBatch, EventQuery, EventSourceReader, class_severity, classify::Classifier, kmsg::BootClock,
};
use crate::common::cap_message;
use hypsicare_core::{CancelToken, Event, EventOrigin, EventSource, Missing, Reading, Severity, SysRoot, Timestamp};
use regex::Regex;
use std::io::{Read, Seek, SeekFrom};
use std::sync::OnceLock;

const MAX_DECOMPRESSED: u64 = 64 * 1024 * 1024;

/// Which line format to expect.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogFormat {
    /// Try every known format per line.
    Auto,
    /// `Mar  5 12:00:01 host proc[123]: msg`
    Syslog,
    /// `2024-03-05T12:00:01.123456+01:00 host proc[123]: msg`
    Iso,
    /// `[   12.345678] msg`
    Dmesg,
    /// `[Tue Mar  5 12:00:01 2024] msg`
    DmesgCtime,
}

/// How to turn timestamps that lack a year, a zone, or an absolute base into wall time.
#[derive(Debug, Clone, Copy)]
pub struct LogTimeConfig {
    /// "Now" in unix milliseconds; supplies the year for year-less syslog stamps.
    pub reference_ms: i64,
    /// Offset of the log's local time from UTC in seconds (syslog stamps carry no zone; default 0).
    pub utc_offset_secs: i32,
    /// Needed to place `[ 12.345]` dmesg lines on the wall clock.
    pub boot_clock: Option<BootClock>,
}

impl LogTimeConfig {
    /// `reference_ms` = the current time, UTC offset 0, no boot clock.
    #[must_use]
    pub fn now() -> Self {
        Self { reference_ms: Timestamp::now().wall_ms, utc_offset_secs: 0, boot_clock: None }
    }
}

/// One parsed line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedLine {
    /// Wall time, unix milliseconds.
    pub wall_ms: i64,
    /// Kernel timestamp in microseconds, when the line carries one.
    pub kernel_usec: Option<u64>,
    /// Process / syslog tag.
    pub process: Option<String>,
    /// Process id from `tag[pid]`.
    pub pid: Option<u32>,
    /// Message text.
    pub message: String,
}

fn re(cell: &'static OnceLock<Regex>, pat: &str) -> &'static Regex {
    cell.get_or_init(|| Regex::new(pat).unwrap_or_else(|e| unreachable!("static regex {pat}: {e}")))
}

const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];

fn month_num(s: &str) -> Option<u8> {
    MONTHS.iter().position(|m| m.eq_ignore_ascii_case(s)).and_then(|i| u8::try_from(i + 1).ok())
}

/// A civil (calendar) date and time of day, as printed in a log line.
#[derive(Debug, Clone, Copy)]
struct Civil {
    year: i32,
    month: u8,
    day: u8,
    h: u8,
    mi: u8,
    s: u8,
}

/// A time zone used to interpret the zone-less local timestamps of traditional syslog files and
/// `dmesg -T`. Daylight saving is honoured per stamp, so a December line read in July is still right.
#[derive(Debug, Clone)]
pub struct LocalZone(jiff::tz::TimeZone);

impl LocalZone {
    /// The system's configured zone (`TZ`, then `/etc/localtime`); falls back to UTC when neither is usable.
    #[must_use]
    pub fn system() -> Self {
        Self(jiff::tz::TimeZone::system())
    }

    /// A zone given as a POSIX `TZ` rule such as `CET-1CEST,M3.5.0,M10.5.0/3`. `None` if it does not parse.
    #[must_use]
    pub fn posix(rule: &str) -> Option<Self> {
        jiff::tz::TimeZone::posix(rule).ok().map(Self)
    }

    /// A fixed offset from UTC in seconds. `None` if out of range.
    #[must_use]
    pub fn fixed(offset_secs: i32) -> Option<Self> {
        jiff::tz::Offset::from_seconds(offset_secs).ok().map(|o| Self(jiff::tz::TimeZone::fixed(o)))
    }

    /// Unix milliseconds of a local civil time; ambiguous times (clocks set back) resolve to the earlier
    /// instant, skipped times (clocks set forward) shift forward, as `mktime` does.
    fn local_to_ms(&self, c: Civil) -> Option<i64> {
        let dt = jiff::civil::DateTime::new(
            i16::try_from(c.year).ok()?,
            i8::try_from(c.month).ok()?,
            i8::try_from(c.day).ok()?,
            i8::try_from(c.h).ok()?,
            i8::try_from(c.mi).ok()?,
            i8::try_from(c.s).ok()?,
            0,
        )
        .ok()?;
        let ts = self.0.to_ambiguous_timestamp(dt).compatible().ok()?;
        Some(ts.as_millisecond())
    }
}

fn civil_to_ms(c: Civil, offset_secs: i32, zone: Option<&LocalZone>) -> Option<i64> {
    if let Some(z) = zone {
        return z.local_to_ms(c);
    }
    let (year, month, day, h, mi, s) = (c.year, c.month, c.day, c.h, c.mi, c.s);
    let m = time::Month::try_from(month).ok()?;
    let date = time::Date::from_calendar_date(year, m, day).ok()?;
    let t = time::Time::from_hms(h, mi, s).ok()?;
    let off = time::UtcOffset::from_whole_seconds(offset_secs).ok()?;
    let odt = time::PrimitiveDateTime::new(date, t).assume_offset(off);
    odt.unix_timestamp().checked_mul(1000)
}

fn year_of(ms: i64) -> i32 {
    time::OffsetDateTime::from_unix_timestamp(ms.div_euclid(1000)).map_or(1970, |d| d.year())
}

fn split_tag(rest: &str) -> (Option<String>, Option<u32>, String) {
    static TAG: OnceLock<Regex> = OnceLock::new();
    let r = re(&TAG, r"^([^\s:\[\]]{1,64})(?:\[(\d{1,10})\])?:\s?(.*)$");
    match r.captures(rest) {
        Some(c) => (
            c.get(1).map(|m| m.as_str().to_string()),
            c.get(2).and_then(|m| m.as_str().parse().ok()),
            c.get(3).map_or_else(String::new, |m| m.as_str().to_string()),
        ),
        None => (None, None, rest.to_string()),
    }
}

fn strip_kernel_stamp(msg: &str) -> (Option<u64>, String) {
    static KS: OnceLock<Regex> = OnceLock::new();
    let r = re(&KS, r"^\[\s*(\d{1,10})\.(\d{6})\]\s?(.*)$");
    if let Some(c) = r.captures(msg) {
        let secs: u64 = c.get(1).and_then(|m| m.as_str().parse().ok()).unwrap_or(0);
        let us: u64 = c.get(2).and_then(|m| m.as_str().parse().ok()).unwrap_or(0);
        let rest = c.get(3).map_or("", |m| m.as_str()).to_string();
        return (Some(secs.saturating_mul(1_000_000).saturating_add(us)), rest);
    }
    (None, msg.to_string())
}

/// Parses one log line. `None` when the line matches no known format (continuation lines, garbage).
/// Zone-less stamps are read with the fixed `cfg.utc_offset_secs`; use [`parse_log_line_in_zone`] for a
/// real local zone.
#[must_use]
pub fn parse_log_line(line: &str, fmt: LogFormat, cfg: &LogTimeConfig) -> Option<ParsedLine> {
    parse_log_line_in_zone(line, fmt, cfg, None)
}

/// Like [`parse_log_line`], but zone-less local stamps (traditional syslog, `dmesg -T`, ISO without a
/// zone) are interpreted in `zone` when given, with daylight saving applied for that stamp's date.
#[must_use]
pub fn parse_log_line_in_zone(
    line: &str,
    fmt: LogFormat,
    cfg: &LogTimeConfig,
    zone: Option<&LocalZone>,
) -> Option<ParsedLine> {
    let try_iso = matches!(fmt, LogFormat::Auto | LogFormat::Iso);
    let try_sys = matches!(fmt, LogFormat::Auto | LogFormat::Syslog);
    let try_ctime = matches!(fmt, LogFormat::Auto | LogFormat::DmesgCtime);
    let try_dmesg = matches!(fmt, LogFormat::Auto | LogFormat::Dmesg);
    if try_iso {
        static ISO: OnceLock<Regex> = OnceLock::new();
        let r =
            re(&ISO, r"^(\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(?:[.,]\d{1,9})?(?:Z|[+-]\d{2}:?\d{2})?)\s+\S+\s+(.*)$");
        if let Some(c) = r.captures(line) {
            let ts = c.get(1)?.as_str().replace(',', ".");
            let ms = parse_rfc3339_ms(&ts, cfg.utc_offset_secs, zone)?;
            let (process, pid, msg) = split_tag(c.get(2)?.as_str());
            let (kernel_usec, message) =
                if process.as_deref() == Some("kernel") { strip_kernel_stamp(&msg) } else { (None, msg) };
            return Some(ParsedLine { wall_ms: ms, kernel_usec, process, pid, message });
        }
    }
    if try_sys {
        static SYS: OnceLock<Regex> = OnceLock::new();
        let r = re(&SYS, r"^([A-Z][a-z]{2}) ([ 0-3]\d) (\d{2}):(\d{2}):(\d{2}) \S+ (.*)$");
        if let Some(c) = r.captures(line) {
            let month = month_num(c.get(1)?.as_str())?;
            let day: u8 = c.get(2)?.as_str().trim().parse().ok()?;
            let (h, mi, s): (u8, u8, u8) =
                (c.get(3)?.as_str().parse().ok()?, c.get(4)?.as_str().parse().ok()?, c.get(5)?.as_str().parse().ok()?);
            let year = year_of(cfg.reference_ms);
            let mut ms = civil_to_ms(Civil { year, month, day, h, mi, s }, cfg.utc_offset_secs, zone);
            // A stamp more than a day in the future belongs to the previous year (Dec lines read in Jan).
            if ms.is_none_or(|v| v > cfg.reference_ms.saturating_add(86_400_000)) {
                ms = civil_to_ms(Civil { year: year - 1, month, day, h, mi, s }, cfg.utc_offset_secs, zone).or(ms);
            }
            let (process, pid, msg) = split_tag(c.get(6)?.as_str());
            let (kernel_usec, message) =
                if process.as_deref() == Some("kernel") { strip_kernel_stamp(&msg) } else { (None, msg) };
            return Some(ParsedLine { wall_ms: ms?, kernel_usec, process, pid, message });
        }
    }
    if try_ctime {
        static CT: OnceLock<Regex> = OnceLock::new();
        let r = re(&CT, r"^\[[A-Z][a-z]{2} ([A-Z][a-z]{2}) ([ 0-3]\d) (\d{2}):(\d{2}):(\d{2}) (\d{4})\] ?(.*)$");
        if let Some(c) = r.captures(line) {
            let month = month_num(c.get(1)?.as_str())?;
            let day: u8 = c.get(2)?.as_str().trim().parse().ok()?;
            let (h, mi, s): (u8, u8, u8) =
                (c.get(3)?.as_str().parse().ok()?, c.get(4)?.as_str().parse().ok()?, c.get(5)?.as_str().parse().ok()?);
            let year: i32 = c.get(6)?.as_str().parse().ok()?;
            let ms = civil_to_ms(Civil { year, month, day, h, mi, s }, cfg.utc_offset_secs, zone)?;
            return Some(ParsedLine {
                wall_ms: ms,
                kernel_usec: None,
                process: Some("kernel".into()),
                pid: None,
                message: c.get(7)?.as_str().to_string(),
            });
        }
    }
    if try_dmesg {
        let (usec, message) = strip_kernel_stamp(line);
        if let (Some(us), Some(clock)) = (usec, cfg.boot_clock) {
            let ms = clock.boot_wall_ms.saturating_add(i64::try_from(us / 1000).unwrap_or(i64::MAX));
            return Some(ParsedLine {
                wall_ms: ms,
                kernel_usec: Some(us),
                process: Some("kernel".into()),
                pid: None,
                message,
            });
        }
    }
    None
}

fn parse_rfc3339_ms(ts: &str, default_offset: i32, zone: Option<&LocalZone>) -> Option<i64> {
    let has_zone = ts.ends_with('Z') || ts[10..].contains(['+', '-']);
    let mut s = ts.to_string();
    if !has_zone && let Some(z) = zone {
        let dt: jiff::civil::DateTime = ts.parse().ok()?;
        let ts = z.0.to_ambiguous_timestamp(dt).compatible().ok()?;
        return Some(ts.as_millisecond());
    }
    if !has_zone {
        let sign = if default_offset < 0 { '-' } else { '+' };
        let a = default_offset.unsigned_abs();
        s.push_str(&format!("{sign}{:02}:{:02}", a / 3600, (a % 3600) / 60));
    } else if let Some(pos) = s.rfind(['+', '-']).filter(|p| *p > 10) {
        // `+0100` -> `+01:00`
        let (head, zone) = s.split_at(pos);
        if zone.len() == 5 && !zone.contains(':') {
            s = format!("{head}{}:{}", &zone[..3], &zone[3..]);
        }
    }
    let odt = time::OffsetDateTime::parse(&s, &time::format_description::well_known::Rfc3339).ok()?;
    i64::try_from(odt.unix_timestamp_nanos() / 1_000_000).ok()
}

/// `true` for the line formats whose timestamp carries no zone: traditional syslog (`Mar  5 ...`),
/// `dmesg -T` (`[Tue Mar ...`) and ISO without `Z`/offset.
fn is_zoneless_stamp(line: &str) -> bool {
    let b = line.as_bytes();
    match b.first() {
        Some(c) if c.is_ascii_uppercase() => true,
        Some(b'[') => b.get(1).is_some_and(u8::is_ascii_uppercase),
        Some(c) if c.is_ascii_digit() => {
            let head: String = line.split_whitespace().next().unwrap_or("").chars().take(40).collect();
            head.len() > 10 && !head.ends_with('Z') && !head[10..].contains(['+', '-'])
        }
        _ => false,
    }
}

/// Reads one log file (and optionally its rotated siblings).
#[derive(Debug, Clone)]
pub struct FileLogReader {
    root: SysRoot,
    path: String,
    format: LogFormat,
    kernel: bool,
    rotated: bool,
    max_bytes: u64,
    time: LogTimeConfig,
    zone: Option<LocalZone>,
    trust_kernel_tag: bool,
}

impl FileLogReader {
    /// A reader for the logical path `path` (for example `/var/log/messages`). `kernel` marks files that
    /// only hold kernel messages (`kern.log`, `dmesg`).
    #[must_use]
    pub fn new(root: &SysRoot, path: impl Into<String>, format: LogFormat, kernel: bool) -> Self {
        Self {
            root: root.clone(),
            path: path.into(),
            format,
            kernel,
            rotated: false,
            max_bytes: 16 * 1024 * 1024,
            time: LogTimeConfig { boot_clock: BootClock::detect(root).into_value(), ..LogTimeConfig::now() },
            // Traditional syslog stamps are local time: read them in the system zone by default.
            zone: Some(LocalZone::system()),
            trust_kernel_tag: false,
        }
    }

    /// Zone used for zone-less local timestamps (`None`: use the fixed `LogTimeConfig::utc_offset_secs`).
    /// The default is [`LocalZone::system`].
    #[must_use]
    pub fn with_local_zone(mut self, zone: Option<LocalZone>) -> Self {
        self.zone = zone;
        self
    }

    /// Treat lines tagged `kernel:` in a general log (`/var/log/messages`, `syslog`) as kernel
    /// messages. Off by default, because any local user can write `logger -t kernel <text>`; enable it
    /// only when the log is fed exclusively by trusted producers. `kern.log` and `dmesg` readers
    /// (`kernel == true` in [`FileLogReader::new`]) are always kernel-only.
    #[must_use]
    pub fn trust_kernel_tag(mut self, yes: bool) -> Self {
        self.trust_kernel_tag = yes;
        self
    }

    /// Also read rotated siblings (`.1`, `.2.gz`, `-20240301`, ...), oldest first.
    #[must_use]
    pub fn with_rotated(mut self, yes: bool) -> Self {
        self.rotated = yes;
        self
    }

    /// Tail size read from each file (default 16 MiB).
    #[must_use]
    pub fn with_max_bytes(mut self, n: u64) -> Self {
        self.max_bytes = n.max(1024);
        self
    }

    /// Time conversion settings. The local zone (see [`FileLogReader::with_local_zone`]) is independent of
    /// this and still applies to zone-less stamps; pass `with_local_zone(None)` to use `utc_offset_secs` instead.
    #[must_use]
    pub fn with_time(mut self, t: LogTimeConfig) -> Self {
        self.time = t;
        self
    }

    fn files(&self) -> Vec<String> {
        let mut out = Vec::new();
        if self.rotated {
            let p = std::path::Path::new(&self.path);
            if let (Some(dir), Some(base)) = (p.parent(), p.file_name().and_then(|b| b.to_str()))
                && let Reading::Value(names) = self.root.list_dir(dir)
            {
                let mut rot: Vec<(i64, String)> = names
                    .into_iter()
                    .filter_map(|n| {
                        let rest = n.strip_prefix(base)?;
                        let rest = rest.strip_suffix(".gz").unwrap_or(rest);
                        let key = if let Some(num) = rest.strip_prefix('.') {
                            -num.parse::<i64>().ok()?
                        } else {
                            let date = rest.strip_prefix('-')?;
                            date.chars().all(|c| c.is_ascii_digit()).then(|| date.parse::<i64>().ok()).flatten()?
                        };
                        Some((key, format!("{}/{n}", dir.display())))
                    })
                    .collect();
                rot.sort();
                out.extend(rot.into_iter().map(|(_, n)| n));
            }
        }
        out.push(self.path.clone());
        out
    }

    fn read_file(
        &self,
        logical: &str,
        batch: &mut EventBatch,
        query: &EventQuery,
        cancel: &CancelToken,
        used_local: &mut bool,
    ) -> Result<(), Missing> {
        let phys = self.root.path(logical);
        let mut f = std::fs::File::open(&phys).map_err(|e| Missing::from_io(&e, logical))?;
        let len = f.metadata().map_err(|e| Missing::from_io(&e, logical))?.len();
        let gz = logical.ends_with(".gz");
        let (data, base_offset) = if gz {
            let mut dec = flate2::read::MultiGzDecoder::new(f).take(MAX_DECOMPRESSED + 1);
            let mut buf = Vec::new();
            dec.read_to_end(&mut buf).map_err(|e| Missing::from_io(&e, logical))?;
            if buf.len() as u64 > MAX_DECOMPRESSED {
                batch.notes.push(format!(
                    "{logical}: decompressed size exceeds the cap; only the first {MAX_DECOMPRESSED} bytes were read"
                ));
                batch.truncated = true;
                buf.truncate(usize::try_from(MAX_DECOMPRESSED).unwrap_or(usize::MAX));
            }
            if buf.len() as u64 > self.max_bytes {
                let start = buf.len() - usize::try_from(self.max_bytes).unwrap_or(buf.len());
                batch.truncated = true;
                (buf.split_off(start), start as u64)
            } else {
                (buf, 0)
            }
        } else {
            let start = len.saturating_sub(self.max_bytes);
            f.seek(SeekFrom::Start(start)).map_err(|e| Missing::from_io(&e, logical))?;
            let mut buf = Vec::new();
            f.take(self.max_bytes).read_to_end(&mut buf).map_err(|e| Missing::from_io(&e, logical))?;
            if start > 0 {
                batch.truncated = true;
            }
            (buf, start)
        };
        let mut data = data;
        let mut offset = base_offset;
        if base_offset > 0 {
            // Started mid-file: drop the partial first line.
            let skip = data.iter().position(|b| *b == b'\n').map_or(data.len(), |p| p + 1);
            data.drain(..skip);
            offset += skip as u64;
        }
        let clf = Classifier::builtin();
        for (i, raw) in data.split(|b| *b == b'\n').enumerate() {
            let line_off = offset;
            offset += raw.len() as u64 + 1;
            if raw.is_empty() {
                continue;
            }
            if i % 4096 == 0 && cancel.is_cancelled() {
                batch.truncated = true;
                batch.notes.push(format!("{logical}: read cancelled; this file is incomplete"));
                break;
            }
            let text = String::from_utf8_lossy(raw);
            let text = text.trim_end_matches('\r');
            let Some(p) = parse_log_line_in_zone(text, self.format, &self.time, self.zone.as_ref()) else {
                batch.malformed += 1;
                continue;
            };
            if self.zone.is_some() && is_zoneless_stamp(text) {
                *used_local = true;
            }
            let kernel = self.kernel || (self.trust_kernel_tag && p.process.as_deref() == Some("kernel"));
            let mut e = Event::new(
                Timestamp::new(p.wall_ms, p.kernel_usec.map_or(0, |u| u.saturating_mul(1000))),
                Severity::Info,
                if kernel { EventSource::Kernel } else { EventSource::File },
                cap_message(p.message),
                EventOrigin::new("file", format!("{logical}:{line_off}")),
            );
            e.pid = p.pid;
            e.component = p.process.clone().or_else(|| kernel.then(|| "kernel".to_string()));
            e.process = p.process.or_else(|| kernel.then(|| "kernel".to_string()));
            if !kernel {
                // Whatever the line calls itself, a general log does not prove kernel provenance.
                e.source = EventSource::File;
            }
            let classes = clf.tag_event(&mut e);
            if let Some(sev) = classes.iter().map(|c| class_severity(c.class)).min_by_key(|s| s.as_syslog()) {
                e.severity = sev;
            }
            if query.accepts(&e) {
                batch.events.push(e);
            }
        }
        Ok(())
    }
}

impl EventSourceReader for FileLogReader {
    fn name(&self) -> &str {
        "file"
    }

    fn read(&self, query: &EventQuery, cancel: &CancelToken) -> Reading<EventBatch> {
        if !matches!(query.boot, BootSelector::Any) {
            return Reading::missing_with(
                hypsicare_core::Unavailable::Unsupported,
                "plain log files carry no boot id; query with BootSelector::Any and a time range",
            );
        }
        let mut batch = EventBatch::default();
        let mut used_local = false;
        let files = self.files();
        let last = files.len().saturating_sub(1);
        for (i, f) in files.iter().enumerate() {
            if cancel.is_cancelled() {
                batch.truncated = true;
                batch.notes.push(format!("read cancelled before {f}: it and later files were not read"));
                break;
            }
            match self.read_file(f, &mut batch, query, cancel, &mut used_local) {
                Ok(()) => {}
                // Only the live file is mandatory; a rotated sibling that vanished is skipped.
                Err(m) if i == last => return Reading::Unavailable(m),
                Err(m) => batch.notes.push(format!("skipped {f}: {m}")),
            }
        }
        if used_local {
            batch.notes.push(
                "timestamps without a time zone (traditional syslog, dmesg -T) were read as local time of this \
                 system's configured zone"
                    .into(),
            );
        }
        batch.events.sort_by_key(|e| e.ts.wall_ms);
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
    use hypsicare_core::EventTag;
    use std::io::Write;

    fn cfg() -> LogTimeConfig {
        // 2024-03-10 00:00:00 UTC
        LogTimeConfig {
            reference_ms: 1_710_028_800_000,
            utc_offset_secs: 0,
            boot_clock: Some(BootClock { boot_wall_ms: 1_710_000_000_000 }),
        }
    }

    #[test]
    fn parses_traditional_syslog_and_kernel_stamp() {
        let p = parse_log_line(
            "Mar  5 12:00:01 myhost kernel: [  123.456789] ata3: hard resetting link",
            LogFormat::Auto,
            &cfg(),
        )
        .expect("parsed");
        assert_eq!(p.process.as_deref(), Some("kernel"));
        assert_eq!(p.kernel_usec, Some(123_456_789));
        assert_eq!(p.message, "ata3: hard resetting link");
        assert_eq!(p.wall_ms, 1_709_640_001_000);
        let p = parse_log_line("Mar 10 00:00:05 h sshd[812]: Failed password for root", LogFormat::Syslog, &cfg())
            .expect("parsed");
        assert_eq!((p.process.as_deref(), p.pid), (Some("sshd"), Some(812)));
    }

    #[test]
    fn december_lines_read_in_january_belong_to_previous_year() {
        let mut c = cfg();
        c.reference_ms = 1_704_067_200_000 + 3_600_000; // 2024-01-01 01:00 UTC
        let p = parse_log_line("Dec 31 23:59:59 h x[1]: y", LogFormat::Syslog, &c).expect("parsed");
        assert_eq!(p.wall_ms, 1_704_067_199_000);
    }

    #[test]
    fn parses_iso_with_zone_forms() {
        let a = parse_log_line("2024-03-05T12:00:01.123456+01:00 h proc[5]: m", LogFormat::Iso, &cfg()).expect("a");
        assert_eq!(a.wall_ms, 1_709_636_401_123);
        let b = parse_log_line("2024-03-05T12:00:01+0100 h proc: m", LogFormat::Auto, &cfg()).expect("b");
        assert_eq!(b.wall_ms, 1_709_636_401_000);
        let c = parse_log_line("2024-03-05T12:00:01Z h proc: m", LogFormat::Auto, &cfg()).expect("c");
        assert_eq!(c.wall_ms, 1_709_640_001_000);
        let d = parse_log_line("2024-03-05T12:00:01 h proc: m", LogFormat::Auto, &cfg()).expect("d");
        assert_eq!(d.wall_ms, 1_709_640_001_000);
    }

    #[test]
    fn parses_dmesg_and_ctime() {
        let p = parse_log_line("[   12.500000] usb 1-2: USB disconnect, device number 3", LogFormat::Dmesg, &cfg())
            .expect("dmesg");
        assert_eq!(p.wall_ms, 1_710_000_012_500);
        assert!(
            parse_log_line("[   12.500000] x", LogFormat::Dmesg, &LogTimeConfig { boot_clock: None, ..cfg() })
                .is_none()
        );
        let p =
            parse_log_line("[Tue Mar  5 12:00:01 2024] nvme nvme0: I/O 1 QID 2 timeout", LogFormat::DmesgCtime, &cfg())
                .expect("ctime");
        assert_eq!(p.wall_ms, 1_709_640_001_000);
    }

    #[test]
    fn rejects_garbage_and_impossible_dates() {
        for l in ["", "random text", "Feb 30 12:00:00 h x: y", "Mar 5 25:00:00 h x: y", "[abc] x", "\u{1b}[31m red"] {
            assert!(parse_log_line(l, LogFormat::Auto, &cfg()).is_none(), "{l:?}");
        }
    }

    fn log_root() -> (tempfile::TempDir, SysRoot) {
        let d = tempfile::tempdir().expect("tmp");
        let root = SysRoot::new(d.path());
        std::fs::create_dir_all(root.path("/var/log")).expect("mkdir");
        std::fs::create_dir_all(root.path("/proc")).expect("mkdir");
        std::fs::write(root.path("/proc/stat"), "btime 1710000000\n").expect("stat");
        (d, root)
    }

    #[test]
    fn reads_live_and_rotated_files_oldest_first_with_offsets() {
        let (_d, root) = log_root();
        std::fs::write(root.path("/var/log/messages"), "Mar  9 10:00:03 h kernel: [    3.000000] Out of memory: Killed process 5 (a) total-vm:1kB\nnot a log line\nMar  9 10:00:04 h app[1]: ok\n").expect("w");
        std::fs::write(root.path("/var/log/messages.1"), "Mar  8 10:00:01 h app[1]: older\n").expect("w");
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        gz.write_all(b"Mar  7 10:00:01 h kernel: [    1.000000] usb 1-2: USB disconnect, device number 3\n")
            .expect("gz");
        std::fs::write(root.path("/var/log/messages.2.gz"), gz.finish().expect("finish")).expect("w");
        let r = FileLogReader::new(&root, "/var/log/messages", LogFormat::Auto, false)
            .with_rotated(true)
            .with_time(cfg())
            .with_local_zone(LocalZone::fixed(0));
        let Reading::Value(b) = r.read(&EventQuery::default(), &CancelToken::new()) else { panic!("unavailable") };
        let msgs: Vec<_> = b.events.iter().map(|e| e.message.as_str()).collect();
        assert_eq!(msgs.len(), 4, "{msgs:?}");
        assert!(msgs[0].starts_with("usb 1-2"));
        assert_eq!(msgs[1], "older");
        assert_eq!(b.malformed, 1);
        let oom = &b.events[2];
        assert_eq!(oom.tags, vec![EventTag::Oom]);
        // A `kernel:` tag in a general log is just text: any local user can write it.
        assert_eq!(oom.source, EventSource::File);
        assert_eq!(oom.severity, Severity::Error);
        assert_eq!(oom.origin.locator, "/var/log/messages:0");
        assert!(b.events[3].origin.locator.starts_with("/var/log/messages:"));
    }

    #[test]
    fn tail_read_skips_partial_first_line_and_flags_truncation() {
        let (_d, root) = log_root();
        let mut content = String::new();
        for i in 0..200 {
            content.push_str(&format!("Mar  9 10:{:02}:{:02} h app[1]: line number {i}\n", i / 60, i % 60));
        }
        std::fs::write(root.path("/var/log/syslog"), &content).expect("w");
        let r = FileLogReader::new(&root, "/var/log/syslog", LogFormat::Syslog, false)
            .with_max_bytes(1500)
            .with_time(cfg())
            .with_local_zone(LocalZone::fixed(0));
        let Reading::Value(b) = r.read(&EventQuery::default(), &CancelToken::new()) else { panic!("unavailable") };
        assert!(b.truncated);
        assert_eq!(b.malformed, 0, "partial first line must be dropped, not counted");
        assert!(b.events.last().expect("last").message.ends_with("199"));
        let off: u64 = b.events[0].origin.locator.rsplit(':').next().expect("off").parse().expect("num");
        assert_eq!(&content.as_bytes()[usize::try_from(off).expect("fit")..][..3], b"Mar");
    }

    #[test]
    fn missing_and_unreadable_files_are_unavailable() {
        let (_d, root) = log_root();
        let r = FileLogReader::new(&root, "/var/log/nothing", LogFormat::Auto, false);
        let Reading::Unavailable(m) = r.read(&EventQuery::default(), &CancelToken::new()) else { panic!("value") };
        assert_eq!(m.kind, hypsicare_core::Unavailable::NotPresent);
        let q = EventQuery { boot: BootSelector::Current, ..EventQuery::default() };
        assert!(r.read(&q, &CancelToken::new()).is_unavailable());
    }

    #[test]
    fn gzip_bomb_is_capped() {
        let (_d, root) = log_root();
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        let chunk = vec![b'a'; 1024 * 1024];
        for _ in 0..70 {
            gz.write_all(&chunk).expect("gz");
        }
        std::fs::write(root.path("/var/log/messages.1.gz"), gz.finish().expect("finish")).expect("w");
        std::fs::write(root.path("/var/log/messages"), "Mar  9 10:00:04 h app[1]: ok\n").expect("w");
        let r = FileLogReader::new(&root, "/var/log/messages", LogFormat::Auto, false)
            .with_rotated(true)
            .with_time(cfg())
            .with_local_zone(LocalZone::fixed(0));
        let Reading::Value(b) = r.read(&EventQuery::default(), &CancelToken::new()) else { panic!("unavailable") };
        assert!(b.truncated);
        assert!(b.notes.iter().any(|n| n.contains("decompressed size exceeds")));
    }

    #[test]
    fn hostile_lines_stay_inert() {
        let (_d, root) = log_root();
        let big = "A".repeat(1_000_000);
        let body = format!(
            "Mar  9 10:00:00 h app[1]: \u{1b}[2J%n%s $(reboot) `id` ; {{\"PRIORITY\":\"0\"}}\nMar  9 10:00:01 h app[1]: {big}\n"
        );
        std::fs::write(root.path("/var/log/messages"), body).expect("w");
        let r = FileLogReader::new(&root, "/var/log/messages", LogFormat::Auto, false)
            .with_time(cfg())
            .with_local_zone(LocalZone::fixed(0));
        let Reading::Value(b) = r.read(&EventQuery::default(), &CancelToken::new()) else { panic!("unavailable") };
        assert_eq!(b.events.len(), 2);
        assert!(b.events[0].message.contains("$(reboot)"));
        assert_eq!(b.events[0].severity, Severity::Info);
        assert!(b.events[1].message.len() < crate::MAX_MESSAGE_BYTES + 64);
    }

    #[test]
    fn local_syslog_stamps_use_the_zone_with_daylight_saving() {
        let cet = LocalZone::posix("CET-1CEST,M3.5.0,M10.5.0/3").expect("zone");
        let c = cfg();
        // 2024-03-05 12:00:01 CET (UTC+1) = 11:00:01 UTC; in summer (CEST, UTC+2) 12:00:01 = 10:00:01 UTC.
        let winter = parse_log_line_in_zone("Mar  5 12:00:01 h x[1]: y", LogFormat::Syslog, &c, Some(&cet)).expect("w");
        assert_eq!(winter.wall_ms, 1_709_636_401_000);
        let mut c2 = c;
        c2.reference_ms = 1_720_000_000_000; // July 2024
        let summer =
            parse_log_line_in_zone("Jul  1 12:00:01 h x[1]: y", LogFormat::Syslog, &c2, Some(&cet)).expect("s");
        assert_eq!(summer.wall_ms, 1_719_828_001_000);
        // Without a zone the stamp is read with the fixed offset (UTC here), as before.
        let utc = parse_log_line("Mar  5 12:00:01 h x[1]: y", LogFormat::Syslog, &c).expect("u");
        assert_eq!(utc.wall_ms - winter.wall_ms, 3_600_000);
        // dmesg -T and zone-less ISO stamps are local time as well; ISO with an explicit zone is not touched.
        let t =
            parse_log_line_in_zone("[Tue Mar  5 12:00:01 2024] x", LogFormat::DmesgCtime, &c, Some(&cet)).expect("t");
        assert_eq!(t.wall_ms, winter.wall_ms);
        let i = parse_log_line_in_zone("2024-03-05T12:00:01 h x: y", LogFormat::Iso, &c, Some(&cet)).expect("i");
        assert_eq!(i.wall_ms, winter.wall_ms);
        let z = parse_log_line_in_zone("2024-03-05T12:00:01Z h x: y", LogFormat::Iso, &c, Some(&cet)).expect("z");
        assert_eq!(z.wall_ms, 1_709_640_001_000);
        assert!(LocalZone::posix("not a zone").is_none());
        assert!(LocalZone::fixed(3600).is_some() && LocalZone::fixed(10_000_000).is_none());
    }

    #[test]
    fn reader_applies_its_zone_and_states_the_assumption() {
        let (_d, root) = log_root();
        std::fs::write(root.path("/var/log/messages"), "Mar  9 10:00:04 h app[1]: ok\n").expect("w");
        let mk = |z: Option<LocalZone>| {
            let mut r = FileLogReader::new(&root, "/var/log/messages", LogFormat::Auto, false).with_local_zone(z);
            r.time.reference_ms = cfg().reference_ms;
            r
        };
        let read = |r: &FileLogReader| match r.read(&EventQuery::default(), &CancelToken::new()) {
            Reading::Value(b) => b,
            Reading::Unavailable(m) => panic!("{m}"),
        };
        let utc = read(&mk(LocalZone::fixed(0)));
        let plus2 = read(&mk(LocalZone::fixed(7200)));
        assert_eq!(utc.events[0].ts.wall_ms - plus2.events[0].ts.wall_ms, 7_200_000);
        assert!(plus2.notes.iter().any(|n| n.contains("local time")), "{:?}", plus2.notes);
        let none = read(&mk(None));
        assert!(none.notes.iter().all(|n| !n.contains("local time")));
    }

    #[test]
    fn kernel_tag_is_only_trusted_when_asked_and_kern_log_is_kernel() {
        let (_d, root) = log_root();
        let line = "Mar  9 10:00:03 h kernel: [    3.000000] BUG: soft lockup - CPU#1 stuck for 22s! [x:1]\n";
        std::fs::write(root.path("/var/log/messages"), line).expect("w");
        std::fs::write(root.path("/var/log/kern.log"), line).expect("w");
        let read = |r: FileLogReader| match r.read(&EventQuery::default(), &CancelToken::new()) {
            Reading::Value(b) => b,
            Reading::Unavailable(m) => panic!("{m}"),
        };
        let general = FileLogReader::new(&root, "/var/log/messages", LogFormat::Auto, false)
            .with_time(cfg())
            .with_local_zone(LocalZone::fixed(0));
        let b = read(general.clone());
        assert_eq!(b.events[0].source, EventSource::File);
        assert!(b.events[0].tags.is_empty(), "`logger -t kernel` must not create a lockup");
        let b = read(general.trust_kernel_tag(true));
        assert_eq!(b.events[0].source, EventSource::Kernel);
        assert_eq!(b.events[0].tags, vec![EventTag::Lockup]);
        let b = read(
            FileLogReader::new(&root, "/var/log/kern.log", LogFormat::Auto, true)
                .with_time(cfg())
                .with_local_zone(LocalZone::fixed(0)),
        );
        assert_eq!(b.events[0].tags, vec![EventTag::Lockup]);
    }

    #[test]
    fn cancelled_read_is_marked_incomplete() {
        let (_d, root) = log_root();
        std::fs::write(root.path("/var/log/messages"), "Mar  9 10:00:04 h app[1]: ok\n").expect("w");
        std::fs::write(root.path("/var/log/messages.1"), "Mar  8 10:00:04 h app[1]: older\n").expect("w");
        let r = FileLogReader::new(&root, "/var/log/messages", LogFormat::Auto, false)
            .with_rotated(true)
            .with_time(cfg())
            .with_local_zone(LocalZone::fixed(0));
        let cancel = CancelToken::new();
        cancel.cancel();
        let Reading::Value(b) = r.read(&EventQuery::default(), &cancel) else { panic!("unavailable") };
        assert!(b.events.is_empty());
        assert!(b.truncated, "a cancelled read must not look like an empty log");
        assert!(b.notes.iter().any(|n| n.contains("cancelled")), "{:?}", b.notes);
    }

    #[test]
    fn with_time_does_not_discard_the_local_zone() {
        let (_d, root) = log_root();
        std::fs::write(root.path("/var/log/messages"), "Mar  9 10:00:04 h app[1]: ok\n").expect("w");
        let at = |r: FileLogReader| match r.read(&EventQuery::default(), &CancelToken::new()) {
            Reading::Value(b) => b.events[0].ts.wall_ms,
            Reading::Unavailable(m) => panic!("{m}"),
        };
        let base = || FileLogReader::new(&root, "/var/log/messages", LogFormat::Auto, false);
        let utc = at(base().with_local_zone(LocalZone::fixed(0)).with_time(cfg()));
        // Zone first, configuration after: the zone must still apply.
        let plus2 = at(base().with_local_zone(LocalZone::fixed(7200)).with_time(cfg()));
        assert_eq!(utc - plus2, 7_200_000);
        // Dropping the zone explicitly falls back to the configuration's fixed offset.
        let fixed = at(base().with_time(LogTimeConfig { utc_offset_secs: 3600, ..cfg() }).with_local_zone(None));
        assert_eq!(utc - fixed, 3_600_000);
    }
}
