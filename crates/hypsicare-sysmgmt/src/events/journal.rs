//! journald reader: `journalctl --output=json` through a [`CommandRunner`], argv only.
//!
//! * `--all` is always passed, otherwise fields over 4 KiB come back as `null`.
//! * Only the fields an [`Event`] is made of are asked for (`JOURNAL_FIELDS`): a whole entry is more than twice as
//!   long, which costs time on both sides of the pipe and fills the capture cap with text nobody reads.
//! * A read without a cursor asks for the newest entries first (`--reverse`): the capture cap keeps the
//!   beginning of the output, which in journal order would drop the most recent events.
//! * Time ranges use `--since=@<unix seconds>` so locale and time zone never matter.
//! * Field values may be strings, arrays of byte values (binary / invalid UTF-8) or arrays of those
//!   (repeated fields); every shape is decoded without panicking.
//! * Follow mode is a cancellable poll loop on `--after-cursor`, because [`CommandRunner`] does not stream.

use super::{
    BootSelector, EventBatch, EventQuery, EventSourceReader, FollowSummary, classify::Classifier, missing_from_tool,
};
use crate::common::cap_message;
use hypsicare_core::{
    BootId, CancelToken, CommandRunner, CommandSpec, Event, EventOrigin, EventSource, Missing, Reading, Severity,
    Timestamp, Unavailable,
};
use serde_json::Value;
use std::sync::Arc;
use std::time::Duration;

/// `MESSAGE_ID` systemd logs when it schedules an automatic restart of a unit
/// (see `/usr/lib/systemd/catalog/systemd.catalog`).
pub const MESSAGE_ID_RESTART_SCHEDULED: &str = "5eb03494b6584870a536b337290809b3";
/// `MESSAGE_ID` of "Unit failed".
pub const MESSAGE_ID_UNIT_FAILED: &str = "d9b373ed55a64feb8242e02dbe79a49c";
/// `MESSAGE_ID` of "A start job for unit has failed".
pub const MESSAGE_ID_START_JOB_FAILED: &str = "be02cf6855d2428ba40df7e9d022f03d";

/// The fields [`event_from_journal_json`] reads, besides the ones journalctl always prints (`__CURSOR`, the two
/// time stamps and `_BOOT_ID`).
const JOURNAL_FIELDS: [&str; 11] = [
    "MESSAGE",
    "PRIORITY",
    "SYSLOG_IDENTIFIER",
    "_COMM",
    "_PID",
    "_TRANSPORT",
    "_SYSTEMD_UNIT",
    "_SYSTEMD_USER_UNIT",
    "UNIT",
    "USER_UNIT",
    "_KERNEL_SUBSYSTEM",
];

/// Reads events from the systemd journal.
pub struct JournalReader {
    runner: Arc<dyn CommandRunner>,
    program: String,
    timeout: Duration,
    output_cap: usize,
    user_scope: bool,
}

impl std::fmt::Debug for JournalReader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("JournalReader").field("program", &self.program).finish_non_exhaustive()
    }
}

impl JournalReader {
    /// A reader that runs `journalctl` through `runner`.
    #[must_use]
    pub fn new(runner: Arc<dyn CommandRunner>) -> Self {
        Self {
            runner,
            program: "journalctl".to_string(),
            timeout: Duration::from_secs(20),
            output_cap: 16 * 1024 * 1024,
            user_scope: false,
        }
    }

    /// Per-invocation timeout (default 20 s).
    #[must_use]
    pub fn with_timeout(mut self, t: Duration) -> Self {
        self.timeout = t;
        self
    }

    /// Maximum stdout kept per invocation (default 16 MiB).
    #[must_use]
    pub fn with_output_cap(mut self, bytes: usize) -> Self {
        self.output_cap = bytes;
        self
    }

    /// Query the user journal (`--user`) instead of the system journal.
    #[must_use]
    pub fn user_scope(mut self, user: bool) -> Self {
        self.user_scope = user;
        self
    }

    fn run_once(&self, q: &EventQuery, cancel: &CancelToken) -> Reading<EventBatch> {
        let args = match journal_args(q, self.user_scope) {
            Ok(a) => a,
            Err(m) => return Reading::Unavailable(m),
        };
        let spec = CommandSpec::new(self.program.clone(), args)
            .timeout(self.timeout)
            .output_cap(self.output_cap)
            .with_cancel(cancel.clone());
        let out = match self.runner.run(&spec) {
            Ok(o) => o,
            Err(m) => return Reading::Unavailable(m),
        };
        if out.cancelled {
            return Reading::Unavailable(Missing::error("journalctl cancelled"));
        }
        if out.timed_out {
            return Reading::Unavailable(Missing::error("journalctl timed out"));
        }
        if !out.exit.success() {
            return Reading::Unavailable(missing_from_tool("journalctl", &out.stderr_lossy()));
        }
        let cut = out.stdout_truncated || out.output_incomplete;
        let mut batch = parse_journal_output(&out.stdout, cut, q.limit, newest_first(q));
        // journalctl widens `--since/--until` to whole seconds and matches `--unit` against subject fields
        // (`COREDUMP_UNIT`, `OBJECT_SYSTEMD_UNIT`); re-apply the exact window, severity, boot and kernel
        // filters here but leave unit matching to journalctl.
        let recheck = EventQuery { units: Vec::new(), ..q.clone() };
        // `next_cursor` deliberately stays at the last entry journalctl returned, so resuming never repeats.
        batch.events.retain(|e| recheck.accepts(e));
        Reading::Value(batch)
    }
}

/// Builds the `journalctl` argument vector for `q` (program excluded). Every value that originates
/// outside this crate is validated; a cursor or unit that fails validation is an error, never an argument.
///
/// # Errors
/// `Error` when the query holds an invalid unit name or cursor.
pub fn journal_args(q: &EventQuery, user: bool) -> Result<Vec<String>, Missing> {
    let mut a: Vec<String> =
        ["--no-pager", "--quiet", "--output=json", "--all"].iter().map(|s| (*s).to_string()).collect();
    a.push(format!("--output-fields={}", JOURNAL_FIELDS.join(",")));
    if user {
        a.push("--user".into());
    }
    match &q.boot {
        BootSelector::Any => {}
        BootSelector::Current => a.push("--boot=0".into()),
        BootSelector::Previous(n) => a.push(format!("--boot=-{n}")),
        BootSelector::Id(id) => a.push(format!("--boot={}", id.as_str())),
    }
    if let Some(r) = &q.range {
        a.push(format!("--since=@{}", r.start_ms.div_euclid(1000)));
        a.push(format!("--until=@{}", (r.end_ms + 999).div_euclid(1000)));
    }
    if let Some(sev) = q.min_severity {
        a.push(format!("--priority={}", sev.as_syslog()));
    }
    for u in &q.units {
        if !valid_unit_arg(u) {
            return Err(Missing::error(format!("invalid unit name in query: {u:.60?}")));
        }
        a.push(format!("--unit={u}"));
    }
    match &q.after_cursor {
        Some(c) => {
            if !valid_cursor(c) {
                return Err(Missing::error("invalid journal cursor"));
            }
            a.push(format!("--after-cursor={c}"));
        }
        None => {
            if newest_first(q) {
                a.push(format!("--lines={}", q.limit));
                a.push("--reverse".into());
            }
        }
    }
    if q.kernel_only {
        // A field match, not `--dmesg`: `--dmesg` implies `--boot=0` and would silently hide earlier boots.
        a.push("_TRANSPORT=kernel".into());
    }
    Ok(a)
}

/// Whether journalctl is asked for the newest entries first: a read of "the newest `limit`". A read that
/// resumes after a cursor keeps journal order, so that a cut answer is continued where it stopped.
fn newest_first(q: &EventQuery) -> bool {
    q.after_cursor.is_none() && q.limit > 0
}

fn valid_unit_arg(u: &str) -> bool {
    !u.is_empty()
        && u.len() <= 256
        && !u.starts_with('-')
        && u.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b':' | b'_' | b'.' | b'\\' | b'@' | b'-'))
}

fn valid_cursor(c: &str) -> bool {
    !c.is_empty()
        && c.len() <= 512
        && !c.starts_with('-')
        && c.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'=' | b';' | b'_' | b'-' | b'.'))
}

/// The entries of `stdout`, oldest first; `newest_first` says which way round journalctl printed them.
fn parse_journal_output(stdout: &[u8], truncated_by_cap: bool, limit: usize, newest_first: bool) -> EventBatch {
    let mut batch = EventBatch::default();
    let mut lines: Vec<&[u8]> = stdout.split(|b| *b == b'\n').collect();
    if truncated_by_cap {
        // The last line may be cut in the middle: never parse it.
        lines.pop();
        batch.truncated = true;
        let which = if newest_first { "oldest" } else { "newest" };
        batch.notes.push(format!("journalctl output exceeded the capture cap; the {which} entries are missing"));
    }
    for raw in lines {
        let raw = raw.strip_suffix(b"\r").unwrap_or(raw);
        if raw.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        if raw.first() != Some(&b'{') {
            // "-- No entries --", hints and the like are not records.
            continue;
        }
        let text = String::from_utf8_lossy(raw);
        match serde_json::from_str::<Value>(&text).ok().and_then(|v| event_from_journal_json(&v)) {
            Some(e) => batch.events.push(e),
            None => batch.malformed += 1,
        }
    }
    if newest_first {
        batch.events.reverse();
    }
    if limit > 0 && batch.events.len() > limit {
        let drop = batch.events.len() - limit;
        batch.events.drain(..drop);
        batch.truncated = true;
    }
    batch.next_cursor = batch.events.last().map(|e| e.origin.locator.clone()).filter(|l| valid_cursor(l));
    batch
}

/// Decodes one journald JSON field value to text: string, byte array, array of strings/byte arrays
/// (joined with `\n`), number or bool. `null` and objects yield `None`.
fn field_text(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        Value::Array(items) => {
            if items.is_empty() {
                return Some(String::new());
            }
            if items.iter().all(|i| i.as_u64().is_some_and(|n| n <= 255)) {
                let bytes: Vec<u8> =
                    items.iter().filter_map(|i| i.as_u64().and_then(|n| u8::try_from(n).ok())).collect();
                return Some(String::from_utf8_lossy(&bytes).into_owned());
            }
            let parts: Vec<String> = items.iter().filter_map(field_text).collect();
            if parts.is_empty() { None } else { Some(parts.join("\n")) }
        }
        Value::Null | Value::Object(_) => None,
    }
}

fn get(obj: &serde_json::Map<String, Value>, key: &str) -> Option<String> {
    obj.get(key).and_then(field_text)
}

/// Converts one parsed journald JSON entry to an [`Event`]. `None` when the entry has no usable
/// realtime timestamp or is not an object. The event is classified and tagged. A field read here must be in
/// `JOURNAL_FIELDS`, or journalctl does not print it.
#[must_use]
pub fn event_from_journal_json(v: &Value) -> Option<Event> {
    let obj = v.as_object()?;
    let realtime_us: i64 = get(obj, "__REALTIME_TIMESTAMP")?.trim().parse().ok()?;
    let mono_us: u64 = get(obj, "__MONOTONIC_TIMESTAMP").and_then(|s| s.trim().parse().ok()).unwrap_or(0);
    let boot_id = get(obj, "_BOOT_ID").and_then(|b| BootId::parse(&b).ok());
    let transport = get(obj, "_TRANSPORT");
    let ident = get(obj, "SYSLOG_IDENTIFIER").or_else(|| get(obj, "_COMM"));
    let pid: Option<u32> = get(obj, "_PID").and_then(|p| p.trim().parse().ok());
    let sys_unit = get(obj, "_SYSTEMD_UNIT").or_else(|| get(obj, "_SYSTEMD_USER_UNIT"));
    let subject_unit = get(obj, "UNIT").or_else(|| get(obj, "USER_UNIT"));
    let unit = match (&sys_unit, subject_unit) {
        (Some(u), subject) if u == "init.scope" || u.starts_with("user@") => subject.or(sys_unit),
        (Some(u), _) => Some(u.clone()),
        (None, subject) => subject,
    };
    let severity = get(obj, "PRIORITY")
        .and_then(|p| p.trim().parse::<u8>().ok())
        .and_then(Severity::from_syslog)
        .unwrap_or(Severity::Info);
    // Provenance comes only from fields the sender cannot choose: `_TRANSPORT` and `_PID` are stamped by
    // journald from the socket credentials. `SYSLOG_IDENTIFIER`/`_COMM` are free text any user may set
    // (`logger -t kernel`), so they never decide trust. User-manager (`systemd --user`) messages are
    // not trusted as the service manager for the same reason: their `_COMM` is forgeable.
    let kernel = transport.as_deref() == Some("kernel");
    let source = if kernel {
        EventSource::Kernel
    } else if pid == Some(1) {
        EventSource::Service
    } else {
        EventSource::Journal
    };
    let message = get(obj, "MESSAGE").unwrap_or_default();
    let locator = get(obj, "__CURSOR")
        .unwrap_or_else(|| format!("t={realtime_us};b={}", boot_id.as_ref().map_or("unknown", BootId::as_str)));
    let process = if kernel { Some("kernel".to_string()) } else { ident.clone() };
    let mut e = Event::new(
        Timestamp::new(realtime_us.div_euclid(1000), mono_us.saturating_mul(1000)),
        severity,
        source,
        cap_message(message),
        EventOrigin::new("journal", locator),
    );
    e.boot_id = boot_id;
    e.component = if kernel { get(obj, "_KERNEL_SUBSYSTEM").or(ident) } else { ident };
    e.unit = unit;
    e.pid = pid;
    e.process = process;
    Classifier::builtin().tag_event(&mut e);
    Some(e)
}

impl EventSourceReader for JournalReader {
    fn name(&self) -> &str {
        "journal"
    }

    fn read(&self, query: &EventQuery, cancel: &CancelToken) -> Reading<EventBatch> {
        self.run_once(query, cancel)
    }

    fn follow(
        &self,
        query: &EventQuery,
        cancel: &CancelToken,
        poll_interval: Duration,
        sink: &mut dyn FnMut(Event) -> bool,
    ) -> Reading<FollowSummary> {
        let poll_interval = poll_interval.max(Duration::from_millis(50));
        let mut summary = FollowSummary {
            delivered: 0,
            polls: 0,
            last_cursor: query.after_cursor.clone(),
            cancelled: false,
            malformed: 0,
        };
        // Without a starting cursor, follow from "now": find the newest entry's cursor first.
        if summary.last_cursor.is_none() {
            let probe = EventQuery { after_cursor: None, limit: 1, range: None, min_severity: None, ..query.clone() };
            match self.run_once(&probe, cancel) {
                Reading::Value(b) => summary.last_cursor = b.next_cursor,
                Reading::Unavailable(m) => return Reading::Unavailable(m),
            }
            summary.polls += 1;
        }
        let mut failures = 0_u32;
        loop {
            if cancel.is_cancelled() {
                summary.cancelled = true;
                return Reading::Value(summary);
            }
            let mut q = query.clone();
            q.after_cursor = summary.last_cursor.clone();
            // Never truncate client-side while following: `limit` would drop the oldest entries of a burst
            // and the cursor would move past them. A burst larger than the capture cap is drained by
            // successive polls, each resuming after the last entry it returned.
            q.limit = 0;
            if q.after_cursor.is_none() {
                // Empty journal at start: anchor at the current wall time.
                let now = Timestamp::now().wall_ms;
                q.range = Some(hypsicare_core::TimeRange::new(now, i64::MAX / 4));
            }
            let mut more_pending = false;
            match self.run_once(&q, cancel) {
                Reading::Value(batch) => {
                    failures = 0;
                    summary.polls += 1;
                    summary.malformed += batch.malformed;
                    more_pending =
                        batch.truncated && batch.next_cursor.is_some() && batch.next_cursor != summary.last_cursor;
                    if let Some(c) = batch.next_cursor {
                        summary.last_cursor = Some(c);
                    }
                    for e in batch.events {
                        summary.delivered += 1;
                        if !sink(e) {
                            return Reading::Value(summary);
                        }
                    }
                }
                Reading::Unavailable(m) => {
                    if cancel.is_cancelled() {
                        summary.cancelled = true;
                        return Reading::Value(summary);
                    }
                    failures += 1;
                    if failures >= 3 || m.kind == Unavailable::ServiceAbsent || m.kind == Unavailable::PermissionDenied
                    {
                        return Reading::Unavailable(m);
                    }
                }
            }
            if more_pending {
                // The capture cap cut this poll short: fetch the rest straight away.
                continue;
            }
            if cancel.sleep(poll_interval) {
                summary.cancelled = true;
                return Reading::Value(summary);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hypsicare_core::{EventTag, ScriptedCommandRunner};
    use serde_json::json;

    fn entry(msg: Value, extra: Value) -> Value {
        let mut v = json!({
            "__CURSOR": "s=abc;i=1;b=189bff635f8a467082e6b9d112526aff;m=10;t=5;x=9",
            "__REALTIME_TIMESTAMP": "1797735093352842",
            "__MONOTONIC_TIMESTAMP": "123456789",
            "_BOOT_ID": "189bff635f8a467082e6b9d112526aff",
            "PRIORITY": "4",
            "SYSLOG_IDENTIFIER": "foo",
            "_PID": "42",
            "MESSAGE": msg,
        });
        if let (Some(a), Some(b)) = (v.as_object_mut(), extra.as_object()) {
            for (k, x) in b {
                a.insert(k.clone(), x.clone());
            }
        }
        v
    }

    #[test]
    fn plain_entry_maps_all_fields() {
        let e =
            event_from_journal_json(&entry(json!("hello"), json!({"_SYSTEMD_UNIT": "foo.service"}))).expect("event");
        assert_eq!(e.message, "hello");
        assert_eq!(e.severity, Severity::Warning);
        assert_eq!(e.ts.wall_ms, 1_797_735_093_352);
        assert_eq!(e.ts.boot_ns, 123_456_789_000);
        assert_eq!(e.unit.as_deref(), Some("foo.service"));
        assert_eq!(e.pid, Some(42));
        assert_eq!(e.source, EventSource::Journal);
        assert_eq!(e.origin.kind, "journal");
        assert!(e.origin.locator.starts_with("s=abc;"));
        assert_eq!(e.boot_id.as_ref().map(BootId::as_str), Some("189bff635f8a467082e6b9d112526aff"));
    }

    /// What journalctl prints with `--output-fields`: the listed fields and the four it always prints.
    fn as_printed(v: &Value) -> Value {
        const ALWAYS: [&str; 4] = ["__CURSOR", "__REALTIME_TIMESTAMP", "__MONOTONIC_TIMESTAMP", "_BOOT_ID"];
        let obj = v.as_object().expect("an entry");
        obj.iter()
            .filter(|(k, _)| ALWAYS.contains(&k.as_str()) || JOURNAL_FIELDS.contains(&k.as_str()))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect::<serde_json::Map<_, _>>()
            .into()
    }

    #[test]
    fn the_fields_asked_for_are_all_an_event_is_made_of() {
        let noise = json!({"_CMDLINE": "/usr/bin/foo --secret", "_EXE": "/usr/bin/foo", "CODE_FILE": "x.c", "_UID": "0",
            "MESSAGE_ID": MESSAGE_ID_UNIT_FAILED, "SYSLOG_PID": "7", "_KERNEL_DEVICE": "+pci:0000:08:00.0"});
        let shapes = [
            json!({"_SYSTEMD_UNIT": "foo.service"}),
            json!({"_SYSTEMD_USER_UNIT": "bar.service", "SYSLOG_IDENTIFIER": null, "_COMM": "bar"}),
            json!({"_SYSTEMD_UNIT": "init.scope", "UNIT": "baz.service", "_PID": "1"}),
            json!({"_SYSTEMD_UNIT": "user@1000.service", "USER_UNIT": "app.scope"}),
            json!({"_TRANSPORT": "kernel", "_KERNEL_SUBSYSTEM": "pci", "PRIORITY": "3"}),
        ];
        for shape in shapes {
            let mut full = entry(json!("foo.service: Failed with result 'exit-code'."), shape);
            for (k, x) in noise.as_object().expect("an object") {
                full.as_object_mut().expect("an object").insert(k.clone(), x.clone());
            }
            let e = event_from_journal_json(&full).expect("an event");
            assert_eq!(event_from_journal_json(&as_printed(&full)), Some(e), "{full}");
        }
    }

    #[test]
    fn message_shapes_binary_array_null_and_invalid_utf8() {
        let bytes: Vec<u8> = b"bin\xff\xfeary\x1b[31m".to_vec();
        let e = event_from_journal_json(&entry(json!(bytes), json!({}))).expect("binary");
        assert!(e.message.starts_with("bin\u{fffd}\u{fffd}ary"));
        assert!(e.message.contains('\u{1b}'));
        let e = event_from_journal_json(&entry(json!(["a", "b"]), json!({}))).expect("array of strings");
        assert_eq!(e.message, "a\nb");
        let e = event_from_journal_json(&entry(json!([[104, 105], "x"]), json!({}))).expect("mixed");
        assert_eq!(e.message, "hi\nx");
        let e = event_from_journal_json(&entry(Value::Null, json!({}))).expect("null message");
        assert_eq!(e.message, "");
        let e = event_from_journal_json(&entry(json!([]), json!({}))).expect("empty array");
        assert_eq!(e.message, "");
        let e = event_from_journal_json(&entry(json!(12), json!({}))).expect("number");
        assert_eq!(e.message, "12");
    }

    #[test]
    fn malformed_entries_are_rejected_not_panicked() {
        assert!(event_from_journal_json(&json!([1, 2])).is_none());
        assert!(event_from_journal_json(&json!({"MESSAGE": "x"})).is_none());
        assert!(event_from_journal_json(&json!({"__REALTIME_TIMESTAMP": "abc"})).is_none());
        assert!(event_from_journal_json(&json!({"__REALTIME_TIMESTAMP": {"a": 1}})).is_none());
    }

    #[test]
    fn kernel_entries_are_tagged_and_scoped() {
        let e = event_from_journal_json(&entry(
            json!("Out of memory: Killed process 99 (java) total-vm:1kB"),
            json!({"_TRANSPORT": "kernel", "SYSLOG_IDENTIFIER": "kernel", "PRIORITY": "3"}),
        ))
        .expect("event");
        assert_eq!(e.source, EventSource::Kernel);
        assert_eq!(e.process.as_deref(), Some("kernel"));
        assert_eq!(e.tags, vec![EventTag::Oom]);
        // The same text from a user-space process is not a kernel OOM kill.
        let e = event_from_journal_json(&entry(
            json!("BUG: soft lockup - CPU#1 stuck for 22s!"),
            json!({"SYSLOG_IDENTIFIER": "evil"}),
        ))
        .expect("event");
        assert!(e.tags.is_empty());
    }

    #[test]
    fn pid1_messages_use_the_subject_unit() {
        let e = event_from_journal_json(&entry(
            json!("foo.service: Failed with result 'exit-code'."),
            json!({"SYSLOG_IDENTIFIER": "systemd", "_PID": "1", "_SYSTEMD_UNIT": "init.scope", "UNIT": "foo.service", "_TRANSPORT": "journal"}),
        ))
        .expect("event");
        assert_eq!(e.unit.as_deref(), Some("foo.service"));
        assert_eq!(e.source, EventSource::Service);
        assert_eq!(e.tags, vec![EventTag::UnitFailed]);
    }

    #[test]
    fn missing_cursor_gets_synthetic_locator() {
        let mut v = entry(json!("x"), json!({}));
        v.as_object_mut().map(|o| o.remove("__CURSOR"));
        let e = event_from_journal_json(&v).expect("event");
        assert!(e.origin.locator.starts_with("t=1797735093352842;b=189bff"));
    }

    #[test]
    fn args_are_built_safely() {
        let q = EventQuery {
            boot: BootSelector::Previous(2),
            range: Some(hypsicare_core::TimeRange::new(1_500, 9_001)),
            min_severity: Some(Severity::Warning),
            units: vec!["foo.service".into()],
            kernel_only: true,
            after_cursor: None,
            limit: 200,
        };
        let a = journal_args(&q, false).expect("args");
        for want in [
            "--output=json",
            "--all",
            &format!("--output-fields={}", JOURNAL_FIELDS.join(",")),
            "--boot=-2",
            "--since=@1",
            "--until=@10",
            "--priority=4",
            "--unit=foo.service",
            "_TRANSPORT=kernel",
            "--lines=200",
        ] {
            assert!(a.iter().any(|x| x == want), "missing {want} in {a:?}");
        }
        let bad = EventQuery { units: vec!["--output=evil".into()], ..EventQuery::default() };
        assert!(journal_args(&bad, false).is_err());
        let bad = EventQuery { units: vec!["a b".into()], ..EventQuery::default() };
        assert!(journal_args(&bad, false).is_err());
        let bad = EventQuery { after_cursor: Some("--x".into()), ..EventQuery::default() };
        assert!(journal_args(&bad, false).is_err());
        let bad = EventQuery { after_cursor: Some("s=a;$(id)".into()), ..EventQuery::default() };
        assert!(journal_args(&bad, false).is_err());
        let id = BootId::parse("189bff63-5f8a-4670-82e6-b9d112526aff").expect("id");
        let q = EventQuery { boot: BootSelector::Id(id), ..EventQuery::default() };
        assert!(journal_args(&q, true).expect("args").contains(&"--boot=189bff635f8a467082e6b9d112526aff".to_string()));
    }

    /// `stdout` is in journal order; asked with `--reverse`, it is printed the other way round, as journalctl does.
    fn reader_with(stdout: &str, args: &[&str]) -> (Arc<ScriptedCommandRunner>, JournalReader) {
        let r = Arc::new(ScriptedCommandRunner::new());
        let printed = if args.contains(&"--reverse") {
            stdout.lines().rev().map(|l| format!("{l}\n")).collect()
        } else {
            stdout.to_string()
        };
        r.ok("journalctl", args, &printed);
        let runner: Arc<dyn CommandRunner> = r.clone();
        (r, JournalReader::new(runner))
    }

    #[test]
    fn read_parses_lines_counts_malformed_and_ignores_banners() {
        let good = entry(json!("one"), json!({})).to_string();
        let good2 = entry(json!("two"), json!({"__CURSOR": "s=z;i=2"})).to_string();
        let stdout = format!("-- No entries --\n{good}\n{{\"broken\": \n{{\"MESSAGE\":\"no ts\"}}\n\n{good2}\n");
        let q = EventQuery { limit: 100, ..EventQuery::default() };
        let args = journal_args(&q, false).expect("args");
        let argv: Vec<&str> = args.iter().map(String::as_str).collect();
        let (_r, reader) = reader_with(&stdout, &argv);
        let b = match reader.read(&q, &CancelToken::new()) {
            Reading::Value(b) => b,
            Reading::Unavailable(m) => panic!("{m}"),
        };
        assert_eq!(b.events.len(), 2);
        assert_eq!(b.malformed, 2);
        assert_eq!(b.next_cursor.as_deref(), Some("s=z;i=2"));
        assert!(!b.truncated);
    }

    #[test]
    fn limit_keeps_newest_and_flags_truncation() {
        let lines: Vec<String> = (0..5)
            .map(|i| entry(json!(format!("m{i}")), json!({"__CURSOR": format!("s=a;i={i}")})).to_string())
            .collect();
        let q = EventQuery { limit: 3, ..EventQuery::default() };
        let args = journal_args(&q, false).expect("args");
        let argv: Vec<&str> = args.iter().map(String::as_str).collect();
        let (_r, reader) = reader_with(&lines.join("\n"), &argv);
        let Reading::Value(b) = reader.read(&q, &CancelToken::new()) else { panic!("unavailable") };
        assert_eq!(b.events.iter().map(|e| e.message.as_str()).collect::<Vec<_>>(), ["m2", "m3", "m4"]);
        assert!(b.truncated);
    }

    #[test]
    fn capture_cap_drops_partial_last_line() {
        let good = entry(json!("one"), json!({})).to_string();
        let partial = &good[..good.len() / 2];
        let out = parse_journal_output(format!("{good}\n{partial}").as_bytes(), true, 0, false);
        assert_eq!(out.events.len(), 1);
        assert_eq!(out.malformed, 0);
        assert!(out.truncated);
    }

    #[test]
    fn failures_map_to_unavailable() {
        let q = EventQuery::default();
        let args = journal_args(&q, false).expect("args");
        let argv: Vec<&str> = args.iter().map(String::as_str).collect();
        let r = Arc::new(ScriptedCommandRunner::new());
        r.exit("journalctl", &argv, 1, "", "Failed to open journal: Permission denied\n");
        let runner: Arc<dyn CommandRunner> = r;
        let Reading::Unavailable(m) = JournalReader::new(runner).read(&q, &CancelToken::new()) else { panic!("value") };
        assert_eq!(m.kind, Unavailable::PermissionDenied);

        let r = Arc::new(ScriptedCommandRunner::new());
        r.absent("journalctl");
        let runner: Arc<dyn CommandRunner> = r;
        let Reading::Unavailable(m) = JournalReader::new(runner).read(&q, &CancelToken::new()) else { panic!("value") };
        assert_eq!(m.kind, Unavailable::ServiceAbsent);

        let r = Arc::new(ScriptedCommandRunner::new());
        r.timeout("journalctl", &argv);
        let runner: Arc<dyn CommandRunner> = r;
        assert!(JournalReader::new(runner).read(&q, &CancelToken::new()).is_unavailable());
    }

    #[test]
    fn hostile_content_is_inert_data() {
        let nasty =
            "\u{1b}[2J\u{1b}]0;pwned\u{7}%s%n%x ; rm -rf / `id` $(id) {\"MESSAGE\":\"fake\",\"PRIORITY\":\"0\"}";
        let e = event_from_journal_json(&entry(json!(nasty), json!({}))).expect("event");
        assert_eq!(e.message, nasty);
        assert_eq!(e.severity, Severity::Warning, "message text cannot change metadata");
        let big = "x".repeat(2 * 1024 * 1024);
        let e = event_from_journal_json(&entry(json!(big), json!({}))).expect("event");
        assert!(e.message.len() < crate::MAX_MESSAGE_BYTES + 64);
        assert!(e.message.ends_with("bytes truncated]"));
    }

    #[test]
    fn follow_polls_after_cursor_and_stops_on_cancel() {
        let first = entry(json!("anchor"), json!({"__CURSOR": "s=a;i=1"})).to_string();
        let next = entry(json!("fresh"), json!({"__CURSOR": "s=a;i=2"})).to_string();
        let r = Arc::new(ScriptedCommandRunner::new());
        // Anchor probe (no cursor): newest entry only.
        let probe = EventQuery { limit: 1, ..EventQuery::default() };
        let pa = journal_args(&probe, false).expect("args");
        r.ok("journalctl", &pa.iter().map(String::as_str).collect::<Vec<_>>(), &first);
        let follow_q = EventQuery { after_cursor: Some("s=a;i=1".into()), limit: 10, ..EventQuery::default() };
        let fa = journal_args(&follow_q, false).expect("args");
        r.ok("journalctl", &fa.iter().map(String::as_str).collect::<Vec<_>>(), &next);
        let after2 = EventQuery { after_cursor: Some("s=a;i=2".into()), limit: 10, ..EventQuery::default() };
        let a2 = journal_args(&after2, false).expect("args");
        r.ok("journalctl", &a2.iter().map(String::as_str).collect::<Vec<_>>(), "");
        let runner: Arc<dyn CommandRunner> = r.clone();
        let reader = JournalReader::new(runner);
        let cancel = CancelToken::new();
        let c2 = cancel.clone();
        let mut got = Vec::new();
        let q = EventQuery { limit: 10, ..EventQuery::default() };
        let res = reader.follow(&q, &cancel, Duration::from_millis(50), &mut |e| {
            got.push(e.message.clone());
            c2.cancel();
            true
        });
        let Reading::Value(s) = res else { panic!("follow failed") };
        assert_eq!(got, ["fresh"]);
        assert!(s.cancelled);
        assert_eq!(s.last_cursor.as_deref(), Some("s=a;i=2"));
        assert_eq!(s.delivered, 1);
    }

    #[test]
    fn follow_gives_up_after_repeated_failures() {
        let r = Arc::new(ScriptedCommandRunner::new());
        let q = EventQuery { after_cursor: Some("s=a;i=1".into()), limit: 10, ..EventQuery::default() };
        let args = journal_args(&q, false).expect("args");
        r.exit("journalctl", &args.iter().map(String::as_str).collect::<Vec<_>>(), 1, "", "boom");
        let runner: Arc<dyn CommandRunner> = r.clone();
        let t = std::time::Instant::now();
        let res = JournalReader::new(runner).follow(&q, &CancelToken::new(), Duration::from_millis(50), &mut |_| true);
        assert!(res.is_unavailable());
        assert!(t.elapsed() < Duration::from_secs(2));
        assert_eq!(r.calls().len(), 3);
    }

    #[test]
    fn spoofed_identifiers_never_gain_provenance() {
        let kernel_text = "BUG: soft lockup - CPU#1 stuck for 22s! [x:1]";
        let spoof = event_from_journal_json(&entry(
            json!(kernel_text),
            json!({"_TRANSPORT": "syslog", "SYSLOG_IDENTIFIER": "kernel", "_UID": "1000", "_COMM": "logger", "_PID": "4321"}),
        ))
        .expect("event");
        assert_eq!(spoof.source, EventSource::Journal);
        assert!(spoof.tags.is_empty(), "forged lockup must not be tagged: {:?}", spoof.tags);
        let spoof = event_from_journal_json(&entry(
            json!("foo.service: Failed with result 'exit-code'."),
            json!({"_TRANSPORT": "syslog", "SYSLOG_IDENTIFIER": "systemd", "_UID": "1000", "_COMM": "systemd", "_PID": "4321", "_SYSTEMD_UNIT": "user@1000.service"}),
        ))
        .expect("event");
        assert_eq!(spoof.source, EventSource::Journal);
        assert!(spoof.tags.is_empty());
        // The same, genuinely from the kernel transport and from PID 1.
        let real = event_from_journal_json(&entry(json!(kernel_text), json!({"_TRANSPORT": "kernel", "_PID": "0"})))
            .expect("event");
        assert_eq!(real.source, EventSource::Kernel);
        assert_eq!(real.tags, vec![EventTag::Lockup]);
    }

    #[test]
    fn kernel_only_uses_a_transport_match_and_keeps_all_boots() {
        let q = EventQuery { kernel_only: true, boot: BootSelector::Any, limit: 50, ..EventQuery::default() };
        let a = journal_args(&q, false).expect("args");
        assert!(!a.iter().any(|x| x == "--dmesg" || x.starts_with("--boot")), "{a:?}");
        assert_eq!(a.last().map(String::as_str), Some("_TRANSPORT=kernel"));
    }

    #[test]
    fn requested_window_is_applied_exactly() {
        // journalctl only takes whole seconds; entries from the widened part of the window are dropped here.
        let at = |us: i64, id: &str| {
            entry(json!(id), json!({"__REALTIME_TIMESTAMP": us.to_string(), "__CURSOR": format!("s=a;i={id}")}))
                .to_string()
        };
        let lines = [
            at(1_000_500_000, "early"),
            at(1_500_000_000, "inside"),
            at(1_999_999_000, "late-in"),
            at(2_000_400_000, "late"),
        ];
        let q = EventQuery {
            range: Some(hypsicare_core::TimeRange::new(1_001_000, 2_000_000)),
            limit: 100,
            ..EventQuery::default()
        };
        let args = journal_args(&q, false).expect("args");
        let argv: Vec<&str> = args.iter().map(String::as_str).collect();
        let (_r, reader) = reader_with(&lines.join("\n"), &argv);
        let Reading::Value(b) = reader.read(&q, &CancelToken::new()) else { panic!("unavailable") };
        let msgs: Vec<&str> = b.events.iter().map(|e| e.message.as_str()).collect();
        assert_eq!(msgs, ["inside", "late-in"]);
        // Resume position stays at the last entry journalctl returned.
        assert_eq!(b.next_cursor.as_deref(), Some("s=a;i=late"));
    }

    #[test]
    fn follow_never_drops_a_burst_larger_than_the_query_limit() {
        let lines: Vec<String> = (1..=5)
            .map(|i| entry(json!(format!("m{i}")), json!({"__CURSOR": format!("s=a;i={i}")})).to_string())
            .collect();
        let r = Arc::new(ScriptedCommandRunner::new());
        let q = EventQuery { after_cursor: Some("s=a;i=0".into()), limit: 2, ..EventQuery::default() };
        let args = journal_args(&q, false).expect("args");
        r.ok("journalctl", &args.iter().map(String::as_str).collect::<Vec<_>>(), &lines.join("\n"));
        let runner: Arc<dyn CommandRunner> = r;
        let cancel = CancelToken::new();
        let c2 = cancel.clone();
        let mut got = Vec::new();
        let res = JournalReader::new(runner).follow(&q, &cancel, Duration::from_millis(50), &mut |e| {
            got.push(e.message);
            if got.len() == 5 {
                c2.cancel();
            }
            true
        });
        let Reading::Value(s) = res else { panic!("follow failed") };
        assert_eq!(got, ["m1", "m2", "m3", "m4", "m5"]);
        assert_eq!(s.delivered, 5);
        assert_eq!(s.last_cursor.as_deref(), Some("s=a;i=5"));
        assert_eq!(s.malformed, 0);
    }

    #[test]
    fn follow_counts_records_it_could_not_parse() {
        let good = entry(json!("ok"), json!({"__CURSOR": "s=a;i=1"})).to_string();
        let r = Arc::new(ScriptedCommandRunner::new());
        let q = EventQuery { after_cursor: Some("s=a;i=0".into()), ..EventQuery::default() };
        let args = journal_args(&q, false).expect("args");
        r.ok("journalctl", &args.iter().map(String::as_str).collect::<Vec<_>>(), &format!("{{\"broken\n{good}\n"));
        let runner: Arc<dyn CommandRunner> = r;
        let cancel = CancelToken::new();
        let c2 = cancel.clone();
        let res = JournalReader::new(runner).follow(&q, &cancel, Duration::from_millis(50), &mut |_| {
            c2.cancel();
            true
        });
        let Reading::Value(s) = res else { panic!("follow failed") };
        assert_eq!((s.delivered, s.malformed), (1, 1));
    }

    /// A busy journal prints more than the capture keeps. The newest entries must be the ones that survive.
    #[test]
    fn output_above_the_cap_keeps_the_newest_entries() {
        use hypsicare_core::{CommandOutput, ExitInfo};
        const CAP: usize = 4096;
        const TOTAL: u64 = 100;
        let q = EventQuery { limit: 50, ..EventQuery::default() };
        let args = journal_args(&q, false).expect("args");
        let argv: Vec<&str> = args.iter().map(String::as_str).collect();
        let runner = ScriptedCommandRunner::new();
        runner.callback("journalctl", &argv, |spec| {
            // what journalctl does with these arguments, and the runner with its cap
            let reverse = spec.argv().iter().any(|a| a == "--reverse");
            let mut newest: Vec<u64> = (TOTAL - 50..TOTAL).collect();
            if reverse {
                newest.reverse();
            }
            let mut stdout: Vec<u8> = newest
                .iter()
                .map(|n| {
                    let v = entry(
                        json!(format!("event {n}")),
                        json!({"__CURSOR": format!("s=abc;i={n}"), "__REALTIME_TIMESTAMP": format!("{}", 1_000_000 + n * 1000)}),
                    );
                    format!("{v}\n")
                })
                .collect::<String>()
                .into_bytes();
            let cut = stdout.len() > CAP;
            stdout.truncate(CAP);
            Ok(CommandOutput {
                exit: ExitInfo { code: Some(0), signal: None },
                stdout,
                stderr: Vec::new(),
                stdout_truncated: cut,
                stderr_truncated: false,
                output_incomplete: false,
                timed_out: false,
                cancelled: false,
                duration: Duration::ZERO,
            })
        });
        let reader = JournalReader::new(Arc::new(runner)).with_output_cap(CAP);
        let Reading::Value(batch) = reader.read(&q, &CancelToken::new()) else { panic!("unavailable") };
        assert!(batch.truncated);
        let messages: Vec<&str> = batch.events.iter().map(|e| e.message.as_str()).collect();
        assert_eq!(messages.last(), Some(&"event 99"), "{messages:?}");
        assert!(messages.len() > 1 && messages.len() < 50);
        assert!(batch.events.windows(2).all(|w| w[0].ts.wall_ms < w[1].ts.wall_ms), "oldest first");
        assert_eq!(batch.next_cursor.as_deref(), Some("s=abc;i=99"), "a follow resumes after the newest");
        assert!(batch.notes.iter().any(|n| n.contains("oldest entries are missing")), "{:?}", batch.notes);
    }
}
