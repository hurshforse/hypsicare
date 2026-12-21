//! Synthetic sessions for the tests and for `examples/sample_report.rs`. Every session is written through the
//! real store writer into a temp directory; nothing here reads the machine's real journal or data.
#![allow(dead_code, missing_docs, unreachable_pub, clippy::unwrap_used, clippy::too_many_arguments)]

use hypsicare_core::{
    BootId, Confidence, EndReason, Event, EventOrigin, EventSource, EventTag, HostIdent, MetricDesc, MetricId, Missing,
    Opaque, Reading, Record, RecorderConfig, SessionId, Severity, TestKind, TestMismatch, TestProgress, TestResult,
    TestRunId, TestSpec, Timestamp, Unavailable, Unit, Verdict,
};
use hypsicare_store::{NewSession, SessionWriter, Store, WriterConfig};
use std::collections::BTreeMap;
use std::time::Duration;

/// A request with the pattern-only redaction policy, so that results do not depend on the machine the tests
/// run on (`ExportRequest::new` reads this machine's host and user name).
pub fn pure(scope: hypsicare_report::ExportScope) -> hypsicare_report::ExportRequest {
    hypsicare_report::ExportRequest::with_redaction(scope, hypsicare_report::RedactionPolicy::default())
}

/// [`pure`] over everything.
pub fn pure_everything() -> hypsicare_report::ExportRequest {
    pure(hypsicare_report::ExportScope::Everything)
}

/// 2025-10-09T08:53:20Z.
pub const T0: i64 = 1_760_000_000_000;
pub const MIN: i64 = 60_000;
pub const SEC: i64 = 1000;

/// Values that must never survive redaction.
pub const HOSTNAME: &str = "planted-host-7";
pub const USERNAME: &str = "plantuser";
pub const MAC: &str = "de:ad:be:ef:00:01";
pub const PUBLIC_IP: &str = "52.94.76.10";
pub const SERIAL: &str = "SNX9Y8Z7W6";
pub const TOKEN: &str = "ghp_0123456789abcdefghijklmnopqrstuvwxyzAB";

pub fn ts(ms: i64) -> Timestamp {
    Timestamp::new(ms, u64::try_from((ms - T0).max(0)).unwrap_or(0) * 1_000_000 + 5_000_000_000)
}

pub fn boot(c: char) -> BootId {
    BootId(c.to_string().repeat(32))
}

pub fn sid(n: u32) -> SessionId {
    SessionId::new(T0 + i64::from(n) * 1000, n)
}

pub fn host() -> HostIdent {
    HostIdent {
        hostname: Reading::Value(HOSTNAME.into()),
        kernel_release: Reading::Value("6.0.0-test".into()),
        os_pretty_name: Reading::Value("Test Linux".into()),
        arch: "x86_64".into(),
    }
}

pub struct Env {
    pub tmp: tempfile::TempDir,
    pub store: Store,
}

pub fn env() -> Env {
    let tmp = tempfile::tempdir().unwrap();
    let store = Store::at(tmp.path().join("sessions"));
    Env { tmp, store }
}

pub fn cfg() -> WriterConfig {
    WriterConfig {
        checkpoint_interval: Duration::from_secs(3600),
        limits_check_interval: Duration::from_millis(1),
        ..WriterConfig::default()
    }
}

/// Writes one session.
pub struct Rec {
    pub w: SessionWriter,
    pub id: SessionId,
    pub boot: BootId,
    idx: BTreeMap<String, u32>,
    next_idx: u32,
    run_counter: u32,
    pub last_ms: i64,
}

impl Rec {
    pub fn start(store: &Store, n: u32, start_ms: i64, boot_char: char) -> Rec {
        let id = sid(n);
        let b = boot(boot_char);
        let w = SessionWriter::create(
            store,
            NewSession {
                session: Some(id.clone()),
                boot_id: b.clone(),
                ts: ts(start_ms),
                app_version: "0.0.0-test".into(),
                host: host(),
                recorder_config: RecorderConfig::default(),
            },
            cfg(),
        )
        .unwrap();
        Rec { w, id, boot: b, idx: BTreeMap::new(), next_idx: 0, run_counter: 0, last_ms: start_ms }
    }

    pub fn metric(&mut self, id: &str, unit: Unit) -> u32 {
        if let Some(i) = self.idx.get(id) {
            return *i;
        }
        let i = self.next_idx;
        self.next_idx += 1;
        self.w
            .append(&Record::MetricTable {
                index: i,
                desc: MetricDesc {
                    id: MetricId::new(id),
                    unit,
                    label: id.into(),
                    source: format!("/sys/test/{id}"),
                    mapping_confidence: Confidence::Verified,
                },
            })
            .unwrap();
        self.idx.insert(id.to_string(), i);
        i
    }

    pub fn declare(&mut self, metrics: &[(&str, Unit)]) {
        for (id, unit) in metrics {
            self.metric(id, *unit);
        }
    }

    pub fn sample(&mut self, ms: i64, values: &[(&str, f64)]) {
        self.last_ms = self.last_ms.max(ms);
        let vals = values.iter().map(|(id, v)| (self.idx[*id], Reading::Value(*v))).collect();
        self.w.append(&Record::Metrics { ts: ts(ms), values: vals }).unwrap();
    }

    pub fn sample_missing(&mut self, ms: i64, values: &[(&str, Unavailable)]) {
        self.last_ms = self.last_ms.max(ms);
        let vals = values
            .iter()
            .map(|(id, u)| (self.idx[*id], Reading::Unavailable(Missing::with_detail(*u, "test"))))
            .collect();
        self.w.append(&Record::Metrics { ts: ts(ms), values: vals }).unwrap();
    }

    pub fn sample_mixed(&mut self, ms: i64, values: &[(&str, f64)], missing: &[(&str, Unavailable)]) {
        self.last_ms = self.last_ms.max(ms);
        let mut vals: Vec<(u32, Reading<f64>)> =
            values.iter().map(|(id, v)| (self.idx[*id], Reading::Value(*v))).collect();
        vals.extend(
            missing.iter().map(|(id, u)| (self.idx[*id], Reading::Unavailable(Missing::with_detail(*u, "test")))),
        );
        self.w.append(&Record::Metrics { ts: ts(ms), values: vals }).unwrap();
    }

    pub fn event(&mut self, ms: i64, sev: Severity, source: EventSource, msg: &str, tags: &[EventTag]) -> String {
        self.last_ms = self.last_ms.max(ms);
        let loc = format!("{}-{}", self.id, ms);
        self.event_at(ms, sev, source, msg, tags, EventOrigin::new("journal", loc.clone()));
        loc
    }

    pub fn event_at(
        &mut self,
        ms: i64,
        sev: Severity,
        source: EventSource,
        msg: &str,
        tags: &[EventTag],
        origin: EventOrigin,
    ) {
        self.last_ms = self.last_ms.max(ms);
        let mut e = Event::new(ts(ms), sev, source, msg, origin);
        e.boot_id = Some(self.boot.clone());
        e.component = Some("kernel".into());
        e.tags = tags.to_vec();
        self.w.append(&Record::Event(e)).unwrap();
    }

    pub fn kernel(&mut self, ms: i64, sev: Severity, msg: &str, tags: &[EventTag]) -> String {
        self.event(ms, sev, EventSource::Kernel, msg, tags)
    }

    pub fn info(&mut self, ms: i64, msg: &str) -> String {
        self.event(ms, Severity::Info, EventSource::Journal, msg, &[])
    }

    pub fn service_change(&mut self, ms: i64, unit: &str, from: &str, to: &str) {
        self.last_ms = self.last_ms.max(ms);
        self.w
            .append(&Record::ServiceChange { ts: ts(ms), unit: unit.into(), from: from.into(), to: to.into() })
            .unwrap();
    }

    pub fn gap(&mut self, from: i64, to: i64, reason: &str) {
        self.last_ms = self.last_ms.max(to);
        self.w.append(&Record::Gap { from: ts(from), to: ts(to), reason: reason.into() }).unwrap();
    }

    pub fn inventory(&mut self, taken_ms: i64, json: serde_json::Value) {
        let mut j = json;
        j["taken_at"] = serde_json::to_value(ts(taken_ms)).unwrap();
        self.w.append(&Record::Inventory(Opaque::new("hypsicare.inventory/1", j))).unwrap();
    }

    pub fn next_run(&mut self) -> TestRunId {
        self.run_counter += 1;
        TestRunId(format!("run-{}-{}", self.id.as_str().chars().rev().take(4).collect::<String>(), self.run_counter))
    }

    pub fn test_started(&mut self, run: &TestRunId, kind: TestKind, name: &str, ms: i64) {
        self.last_ms = self.last_ms.max(ms);
        self.w.append(&Record::TestStarted { run: run.clone(), spec: TestSpec::new(kind, name), ts: ts(ms) }).unwrap();
    }

    pub fn test_progress(&mut self, run: &TestRunId, ms: i64, errors: u64) {
        self.last_ms = self.last_ms.max(ms);
        self.w
            .append(&Record::TestProgress(TestProgress {
                run: run.clone(),
                ts: ts(ms),
                fraction: Some(0.5),
                phase: "pass 1".into(),
                errors,
                metrics: vec![],
            }))
            .unwrap();
    }

    pub fn test_mismatch(&mut self, run: &TestRunId, ms: i64, location: &str) {
        self.last_ms = self.last_ms.max(ms);
        self.w
            .append(&Record::TestMismatch {
                run: run.clone(),
                m: TestMismatch {
                    ts: ts(ms),
                    worker: 0,
                    location: location.into(),
                    expected: "0xAA".into(),
                    actual: "0xAB".into(),
                    detail: String::new(),
                },
            })
            .unwrap();
    }

    pub fn test_finished(
        &mut self,
        run: &TestRunId,
        kind: TestKind,
        name: &str,
        start_ms: i64,
        end_ms: i64,
        verdict: Verdict,
    ) {
        self.last_ms = self.last_ms.max(end_ms);
        let r = TestResult::with_verdict(run.clone(), TestSpec::new(kind, name), ts(start_ms), ts(end_ms), verdict);
        self.w.append(&Record::TestFinished(r)).unwrap();
    }

    pub fn test_finished_result(&mut self, r: TestResult) {
        self.last_ms = self.last_ms.max(r.ended.wall_ms);
        self.w.append(&Record::TestFinished(r)).unwrap();
    }

    /// Ends the session cleanly, stamped just after the last record (not "now"), so output is stable.
    pub fn finish(self, reason: EndReason) -> SessionId {
        let at = self.last_ms + 1;
        self.finish_at(at, reason)
    }

    pub fn finish_at(mut self, ms: i64, reason: EndReason) -> SessionId {
        let id = self.id.clone();
        self.w.append(&Record::SessionEnd { ts: ts(ms), reason }).unwrap();
        id
    }

    /// Drops the writer without an end record (kill-like): the session is honestly unterminated.
    pub fn abandon(self) -> SessionId {
        self.id.clone()
    }
}

/// A small, fully deterministic session that touches every section: metrics (with a gap and a sensor that
/// never has a value), events at several severities, a finished and an unfinished test, a service change,
/// a gap and two inventory snapshots. It also plants values that redaction must remove.
pub fn small_session(store: &Store, n: u32, label: &str) -> SessionId {
    let mut r = Rec::start(store, n, T0, 'a');
    r.declare(&[
        ("cpu.total.util", Unit::Percent),
        ("hwmon.coretemp.temp1", Unit::Celsius),
        ("rapl.package.power", Unit::Watts),
    ]);
    for i in 0..30 {
        let ms = T0 + 1000 + i * 10 * SEC;
        if (12..16).contains(&i) {
            continue; // not sampled: the recorder noted a gap below
        }
        r.sample_mixed(
            ms,
            &[("cpu.total.util", 20.0 + (i as f64)), ("hwmon.coretemp.temp1", 40.0 + (i as f64) / 2.0)],
            &[("rapl.package.power", Unavailable::PermissionDenied)],
        );
    }
    r.gap(T0 + 1000 + 12 * 10 * SEC, T0 + 1000 + 16 * 10 * SEC, "recorder was suspended");
    r.inventory(
        T0 + 500,
        serde_json::json!({
            "schema_version": 1,
            "sections": {
                "kernel": { "release": "6.0.0-test", "cmdline": format!("root=UUID=0a1b2c3d-1111-2222-3333-444455556666 user={USERNAME}") },
                "dmi": { "bios_version": "F12", "product_serial": SERIAL }
            }
        }),
    );
    r.kernel(T0 + 2 * SEC, Severity::Info, &format!("{label}: boot complete on {HOSTNAME}"), &[]);
    r.kernel(
        T0 + 30 * SEC,
        Severity::Warning,
        "nvme nvme0: I/O 12 QID 3 timeout, aborting",
        &[EventTag::StorageTimeout],
    );
    r.kernel(
        T0 + 31 * SEC,
        Severity::Error,
        "pcieport 0000:00:1c.0: AER: Corrected error received",
        &[EventTag::PcieAer],
    );
    r.info(T0 + 40 * SEC, &format!("link up eth0 {MAC} gateway {PUBLIC_IP} user={USERNAME} token={TOKEN}"));
    r.service_change(T0 + 45 * SEC, "sshd.service", "active/running", "failed/failed");
    r.inventory(
        T0 + 100 * SEC,
        serde_json::json!({
            "schema_version": 1,
            "sections": {
                "kernel": { "release": "6.0.1-test", "cmdline": format!("root=UUID=0a1b2c3d-1111-2222-3333-444455556666 user={USERNAME}") },
                "dmi": { "bios_version": "F12", "product_serial": SERIAL }
            }
        }),
    );
    let run = r.next_run();
    r.test_started(&run, TestKind::Ram, "RAM known-answer", T0 + 50 * SEC);
    r.test_progress(&run, T0 + 55 * SEC, 1);
    r.test_mismatch(&run, T0 + 56 * SEC, "0x1000");
    let mut res = TestResult::with_verdict(
        run.clone(),
        TestSpec::new(TestKind::Ram, "RAM known-answer"),
        ts(T0 + 50 * SEC),
        ts(T0 + 60 * SEC),
        Verdict::VerifiedErrors { count: 1 },
    );
    res.time_to_first_error = Some(Duration::from_secs(6));
    res.mismatches.push(TestMismatch {
        ts: ts(T0 + 56 * SEC),
        worker: 0,
        location: "0x1000".into(),
        expected: "0xAA".into(),
        actual: "0xAB".into(),
        detail: String::new(),
    });
    res.notes.push("ran with 1 worker".into());
    r.test_finished_result(res);
    let ok = r.next_run();
    r.test_started(&ok, TestKind::CpuStress, "CPU stress", T0 + 70 * SEC);
    r.test_finished(&ok, TestKind::CpuStress, "CPU stress", T0 + 70 * SEC, T0 + 90 * SEC, Verdict::CompletedNoErrors);
    let lost = r.next_run();
    r.test_started(&lost, TestKind::StorageRead, "Storage read", T0 + 95 * SEC);
    r.test_progress(&lost, T0 + 98 * SEC, 0);
    r.finish(EndReason::CleanStop)
}

/// What a Markdown parser sees in a document.
#[derive(Debug, Default)]
pub struct Facts {
    pub headings: Vec<String>,
    pub link_dests: Vec<String>,
    pub link_texts: Vec<String>,
    pub images: usize,
    pub html: usize,
    pub code_blocks: Vec<String>,
    /// `(columns in the header, cells of each body row)`, one entry per table.
    pub tables: Vec<(usize, Vec<usize>)>,
    /// Rendered text of every table cell, in order, per table row.
    pub rows: Vec<Vec<String>>,
    pub metadata_blocks: usize,
    pub block_quotes: usize,
    pub lists: usize,
}

pub fn parse(text: &str) -> Facts {
    use pulldown_cmark::{Event, Options, Parser, Tag, TagEnd};
    let opts = Options::ENABLE_TABLES
        | Options::ENABLE_FOOTNOTES
        | Options::ENABLE_STRIKETHROUGH
        | Options::ENABLE_TASKLISTS
        | Options::ENABLE_HEADING_ATTRIBUTES
        | Options::ENABLE_YAML_STYLE_METADATA_BLOCKS
        | Options::ENABLE_PLUSES_DELIMITED_METADATA_BLOCKS
        | Options::ENABLE_MATH
        | Options::ENABLE_DEFINITION_LIST
        | Options::ENABLE_SUPERSCRIPT
        | Options::ENABLE_SUBSCRIPT
        | Options::ENABLE_WIKILINKS;
    let mut f = Facts::default();
    let mut heading: Option<String> = None;
    let mut link: Option<String> = None;
    let mut code: Option<String> = None;
    let mut table_cols = 0usize;
    let mut in_head = false;
    let mut row_cells = 0usize;
    let mut body_rows: Vec<usize> = Vec::new();
    let mut cell: Option<String> = None;
    let mut row_text: Vec<String> = Vec::new();
    for ev in Parser::new_ext(text, opts) {
        match ev {
            Event::Start(Tag::Heading { .. }) => heading = Some(String::new()),
            Event::End(TagEnd::Heading(_)) => f.headings.push(heading.take().unwrap_or_default()),
            Event::Start(Tag::Link { dest_url, .. }) => {
                f.link_dests.push(dest_url.to_string());
                link = Some(String::new());
            }
            Event::End(TagEnd::Link) => f.link_texts.push(link.take().unwrap_or_default()),
            Event::Start(Tag::Image { .. }) => f.images += 1,
            Event::Html(_) | Event::InlineHtml(_) => f.html += 1,
            Event::Start(Tag::CodeBlock(_)) => code = Some(String::new()),
            Event::End(TagEnd::CodeBlock) => f.code_blocks.push(code.take().unwrap_or_default()),
            Event::Start(Tag::MetadataBlock(_)) => f.metadata_blocks += 1,
            Event::Start(Tag::BlockQuote(_)) => f.block_quotes += 1,
            Event::Start(Tag::List(_)) => f.lists += 1,
            Event::Start(Tag::Table(a)) => {
                table_cols = a.len();
                body_rows.clear();
                f.rows.clear();
            }
            Event::End(TagEnd::Table) => f.tables.push((table_cols, std::mem::take(&mut body_rows))),
            Event::Start(Tag::TableHead) => {
                in_head = true;
                row_cells = 0;
            }
            Event::End(TagEnd::TableHead) => in_head = false,
            Event::Start(Tag::TableRow) => {
                row_cells = 0;
                row_text.clear();
            }
            Event::End(TagEnd::TableRow) => {
                body_rows.push(row_cells);
                f.rows.push(std::mem::take(&mut row_text));
            }
            Event::Start(Tag::TableCell) => {
                cell = Some(String::new());
                if !in_head {
                    row_cells += 1;
                }
            }
            Event::End(TagEnd::TableCell) => {
                if let Some(c) = cell.take() {
                    row_text.push(c);
                }
            }
            Event::Text(t) | Event::Code(t) => {
                if let Some(h) = &mut heading {
                    h.push_str(&t);
                }
                if let Some(l) = &mut link {
                    l.push_str(&t);
                }
                if let Some(c) = &mut code {
                    c.push_str(&t);
                }
                if let Some(c) = &mut cell {
                    c.push_str(&t);
                }
            }
            Event::SoftBreak | Event::HardBreak => {
                if let Some(c) = &mut cell {
                    c.push('\n');
                }
            }
            _ => {}
        }
    }
    f
}

/// Every file under `dir` as `(relative path, text)`, sorted.
pub fn read_tree(dir: &std::path::Path) -> Vec<(String, String)> {
    fn walk(base: &std::path::Path, dir: &std::path::Path, out: &mut Vec<(String, String)>) {
        let mut entries: Vec<_> = std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().path()).collect();
        entries.sort();
        for p in entries {
            if p.is_dir() {
                walk(base, &p, out);
            } else {
                let rel = p.strip_prefix(base).unwrap().to_string_lossy().replace('\\', "/");
                out.push((rel, String::from_utf8_lossy(&std::fs::read(&p).unwrap()).into_owned()));
            }
        }
    }
    let mut out = Vec::new();
    walk(dir, dir, &mut out);
    out
}

/// Raw bytes of every file under `dir`, concatenated, for "never appears anywhere" checks.
pub fn all_bytes(dir: &std::path::Path) -> Vec<u8> {
    let mut v = Vec::new();
    for (p, t) in read_tree(dir) {
        v.extend_from_slice(p.as_bytes());
        v.extend_from_slice(t.as_bytes());
    }
    v
}

pub fn contains(hay: &[u8], needle: &str) -> bool {
    hay.windows(needle.len()).any(|w| w == needle.as_bytes())
}

/// Markdown text with the backslash escapes removed, so a planted value that was escaped (`ghp\_...`)
/// is still found by a leak scan, and an absent-marker check cannot pass just because of escaping.
pub fn unescaped(bytes: &[u8]) -> Vec<u8> {
    bytes.iter().copied().filter(|b| *b != b'\\').collect()
}

/// Asserts that every link of every Markdown file below `dir` points to an existing file and an existing
/// heading; returns the number of links checked.
pub fn assert_links_resolve(dir: &std::path::Path) -> usize {
    use std::collections::{BTreeMap, BTreeSet};
    let files: Vec<(String, String)> = read_tree(dir).into_iter().filter(|(p, _)| !p.starts_with('.')).collect();
    let mut slugs: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for (p, t) in &files {
        slugs.insert(p.clone(), parse(t).headings.iter().map(|h| hypsicare_report::text::slug(h)).collect());
    }
    let mut n = 0;
    for (p, t) in &files {
        for d in parse(t).link_dests {
            let (file, frag) = d.split_once('#').unwrap_or((d.as_str(), ""));
            let target = if file.is_empty() {
                p.clone()
            } else {
                let mut parts: Vec<&str> = p.split('/').collect();
                parts.pop();
                for c in file.split('/') {
                    if c == ".." {
                        parts.pop();
                    } else {
                        parts.push(c);
                    }
                }
                parts.join("/")
            };
            let have = slugs.get(&target).unwrap_or_else(|| panic!("{p}: link to missing file {target} ({d})"));
            assert!(have.contains(frag), "{p}: link {d} points to a heading that does not exist in {target}");
            n += 1;
        }
    }
    n
}
