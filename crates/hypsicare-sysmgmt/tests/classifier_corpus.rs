//! Classifier corpus: real-looking kernel and journal lines per class, plus benign lookalikes that must
//! not match. The corpus lives in `tests/corpus/*.tsv` so it can grow without touching code.
//!
//! In the corpus the process column states the provenance the reader would have established: `kernel`
//! means "arrived with `_TRANSPORT=kernel`", `systemd` means "logged by PID 1"; anything else is a
//! user-space process. Scoped patterns trust provenance only, never the name a sender gives itself.

use hypsicare_sysmgmt::events::{
    Classification, Classifier, ClassifyInput, EventClass, PatternSpec, Scope, builtin_specs, event_from_journal_json,
};
use serde_json::json;
use std::collections::BTreeSet;

fn rows(text: &str) -> Vec<Vec<&str>> {
    text.lines().filter(|l| !l.trim().is_empty() && !l.starts_with('#')).map(|l| l.split('\t').collect()).collect()
}

fn classify(process: &str, message: &str) -> Vec<EventClass> {
    Classifier::builtin()
        .classify(ClassifyInput {
            message,
            process: Some(process),
            kernel: process == "kernel",
            systemd: process == "systemd",
        })
        .into_iter()
        .map(|c| c.class)
        .collect()
}

#[test]
fn every_positive_line_gets_its_class() {
    let text = include_str!("corpus/positive.tsv");
    let rows = rows(text);
    assert!(rows.len() >= 120, "corpus too small: {}", rows.len());
    let mut seen = BTreeSet::new();
    let mut failures = Vec::new();
    for r in &rows {
        assert_eq!(r.len(), 3, "bad corpus row {r:?}");
        // The first column lists every class the line must get, comma separated: the set must match
        // exactly, so a pattern that over-matches (one incident reported as two classes) is caught.
        let mut want: Vec<EventClass> = r[0]
            .split(',')
            .map(|id| EventClass::from_id(id).unwrap_or_else(|| panic!("unknown class id {id}")))
            .collect();
        want.sort();
        seen.extend(want.iter().copied());
        let got = classify(r[1], r[2]);
        if got != want {
            failures.push(format!("{} <- [{}] {}  (got {got:?})", r[0], r[1], r[2]));
        }
    }
    assert!(failures.is_empty(), "{} misclassified:\n{}", failures.len(), failures.join("\n"));
    for c in EventClass::ALL {
        assert!(seen.contains(&c), "corpus has no line for {c:?}");
    }
}

#[test]
fn per_class_corpus_depth() {
    let text = include_str!("corpus/positive.tsv");
    for c in EventClass::ALL {
        let n = rows(text).iter().filter(|r| r[0].split(',').any(|id| id == c.id())).count();
        assert!(n >= 3, "{c:?} has only {n} corpus lines");
    }
}

#[test]
fn benign_lookalikes_do_not_match() {
    let text = include_str!("corpus/benign.tsv");
    let rows = rows(text);
    assert!(rows.len() >= 40, "benign corpus too small: {}", rows.len());
    let mut failures = Vec::new();
    for r in &rows {
        assert_eq!(r.len(), 2, "bad corpus row {r:?}");
        let got = classify(r[0], r[1]);
        if !got.is_empty() {
            failures.push(format!("[{}] {}  (matched {got:?})", r[0], r[1]));
        }
    }
    assert!(failures.is_empty(), "{} false positives:\n{}", failures.len(), failures.join("\n"));
}

fn journal_line(transport: &str, ident: &str, uid: u32, pid: u32, comm: &str, message: &str) -> hypsicare_core::Event {
    event_from_journal_json(&json!({
        "__CURSOR": "s=1;i=1",
        "__REALTIME_TIMESTAMP": "1797735093352842",
        "__MONOTONIC_TIMESTAMP": "5",
        "_BOOT_ID": "189bff635f8a467082e6b9d112526aff",
        "_TRANSPORT": transport,
        "SYSLOG_IDENTIFIER": ident,
        "_UID": uid.to_string(),
        "_PID": pid.to_string(),
        "_COMM": comm,
        "MESSAGE": message,
    }))
    .expect("event")
}

fn any_scope_only() -> Classifier {
    Classifier::new(builtin_specs().into_iter().filter(|s| s.scope == Scope::Any).collect()).expect("compiles")
}

/// An unprivileged user can write any `SYSLOG_IDENTIFIER` (`logger -t kernel`). Every scoped corpus line,
/// sent as such a spoof, must classify exactly like unscoped text: only `Scope::Any` patterns may fire.
#[test]
fn spoofed_kernel_and_systemd_identifiers_do_not_gain_scope() {
    let any = any_scope_only();
    let text = include_str!("corpus/positive.tsv");
    let mut checked = 0;
    for r in rows(text).iter().filter(|r| r[1] == "kernel" || r[1] == "systemd") {
        for (transport, ident, comm, pid) in [
            ("syslog", r[1], "logger", 4242),
            ("journal", r[1], r[1], 4243),
            ("syslog", "systemd", "systemd", 4244),
            ("syslog", "kernel", "kernel", 4245),
            ("stdout", "kernel", "sh", 4246),
        ] {
            let e = journal_line(transport, ident, 1000, pid, comm, r[2]);
            let got: Vec<EventClass> = Classifier::builtin().classify_event(&e).into_iter().map(|c| c.class).collect();
            let want: Vec<EventClass> = any
                .classify(ClassifyInput { message: r[2], process: None, kernel: false, systemd: false })
                .into_iter()
                .map(|c| c.class)
                .collect();
            assert_eq!(got, want, "spoof as {ident}/{transport} gained scope: {}", r[2]);
            assert_ne!(e.source, hypsicare_core::EventSource::Kernel);
            assert_ne!(e.source, hypsicare_core::EventSource::Service);
            checked += 1;
        }
    }
    assert!(checked > 500, "spoof corpus too small: {checked}");
}

/// The same text with genuine provenance still classifies, so the test above cannot pass by classifying nothing.
#[test]
fn genuine_provenance_keeps_scope() {
    let e = journal_line("kernel", "kernel", 0, 0, "swapper", "BUG: soft lockup - CPU#1 stuck for 22s! [x:1]");
    assert_eq!(e.source, hypsicare_core::EventSource::Kernel);
    assert!(e.tags.contains(&hypsicare_core::EventTag::Lockup));
    let e = journal_line("journal", "systemd", 0, 1, "systemd", "foo.service: Failed with result 'exit-code'.");
    assert_eq!(e.source, hypsicare_core::EventSource::Service);
    assert!(e.tags.contains(&hypsicare_core::EventTag::UnitFailed));
}

/// The matcher this crate used before: one `RegexSet` over the whole table, and the rules applied to its hits.
/// Slow on real logs, and by construction the meaning the table has: the oracle of the tests below.
struct SetMatcher {
    /// The matcher under test, over the same table.
    new: Classifier,
    specs: Vec<PatternSpec>,
    set: regex::RegexSet,
    unless: Vec<Option<regex::Regex>>,
}

impl SetMatcher {
    fn over(specs: Vec<PatternSpec>) -> Self {
        let set = regex::RegexSetBuilder::new(specs.iter().map(|s| s.regex.as_str()))
            .size_limit(32 * 1024 * 1024)
            .build()
            .expect("the table compiles as a set");
        let unless =
            specs.iter().map(|s| s.unless.as_deref().map(|u| regex::Regex::new(u).expect("compiles"))).collect();
        Self { new: Classifier::new(specs.clone()).expect("the table compiles"), specs, set, unless }
    }

    /// The answers for the three provenances: kernel, service manager, anything else.
    fn classify(&self, message: &str) -> [Vec<Classification>; 3] {
        let mut end = message.len().min(hypsicare_sysmgmt::MAX_MESSAGE_BYTES);
        while !message.is_char_boundary(end) {
            end -= 1;
        }
        let text = &message[..end];
        let hits: Vec<usize> = self.set.matches(text).into_iter().collect();
        PROVENANCES.map(|(kernel, systemd)| {
            let mut found: Vec<Classification> = Vec::new();
            for &i in &hits {
                let s = &self.specs[i];
                let in_scope = match s.scope {
                    Scope::Any => true,
                    Scope::Kernel => kernel,
                    Scope::Systemd => systemd,
                };
                if in_scope
                    && !self.unless[i].as_ref().is_some_and(|u| u.is_match(text))
                    && !found.iter().any(|c| c.class == s.class)
                {
                    found.push(Classification { class: s.class, pattern: s.id.clone() });
                }
            }
            found.sort_by_key(|c| c.class);
            found
        })
    }
}

/// `(kernel, systemd)` of the three provenances a line can have.
const PROVENANCES: [(bool, bool); 3] = [(true, false), (false, true), (false, false)];

/// Compares every answer (classes, their order and the pattern ids) and returns how many were not empty.
fn compare(oracle: &SetMatcher, message: &str) -> usize {
    let want = oracle.classify(message);
    let mut hits = 0;
    for ((kernel, systemd), want) in PROVENANCES.into_iter().zip(want) {
        let got = oracle.new.classify(ClassifyInput { message, process: None, kernel, systemd });
        let shown: String = message.chars().take(300).collect();
        assert_eq!(got, want, "kernel {kernel}, systemd {systemd}: {shown:?}");
        hits += usize::from(!got.is_empty());
    }
    hits
}

/// A small fixed-seed generator: the corpus below is the same on every run.
struct Rng(u64);

impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 = self.0.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
        usize::try_from((self.0 >> 33) % (n.max(1) as u64)).unwrap_or(0)
    }
}

fn insert_at(s: &str, chars: usize, what: &str) -> String {
    let at = s.char_indices().nth(chars).map_or(s.len(), |(i, _)| i);
    format!("{}{what}{}", &s[..at], &s[at..])
}

/// Lines close to `line` on which a shortcut in the matcher would show: other letter cases (also the two
/// non-ASCII letters that fold to `k` and `s`), Unicode letters, digits and spaces where the patterns have
/// `\b`, `\w`, `\d` and `\S`, line breaks, cut ends and two messages in one.
fn variants(line: &str, other: &str, rng: &mut Rng) -> Vec<String> {
    let chars = line.chars().count();
    let mut v = vec![
        line.to_string(),
        line.to_uppercase(),
        line.to_lowercase(),
        line.replace('s', "\u{17f}").replace('k', "\u{212a}"),
        line.replace(' ', "\u{a0}"),
        line.replace(' ', "  "),
        line.chars().map(|c| c.to_digit(10).and_then(|d| char::from_u32(0x660 + d)).unwrap_or(c)).collect(),
        format!("{line}\n{other}"),
        format!("{other} \u{2013} {line}"),
        format!("{line}{other}"),
    ];
    for edge in ["\u{e9}", "\u{b7}", "\u{663}", "\u{4e2d}", "_", "x", " ", "\n", "\u{301}"] {
        v.push(format!("{edge}{line}"));
        v.push(format!("{line}{edge}"));
        v.push(insert_at(line, rng.below(chars), edge));
        v.push(insert_at(line, rng.below(chars), edge));
    }
    for _ in 0..3 {
        let (a, b) = (rng.below(chars), rng.below(chars));
        v.push(line.chars().skip(a.min(b)).take(a.max(b) - a.min(b)).collect());
        v.push(line.chars().take(a).collect());
        v.push(line.chars().skip(b).collect());
    }
    v
}

#[test]
fn every_answer_is_the_one_the_regex_set_gave() {
    let oracle = SetMatcher::over(builtin_specs());
    let mut lines: Vec<&str> =
        rows(include_str!("corpus/positive.tsv")).into_iter().filter_map(|r| r.last().copied()).collect();
    lines.extend(rows(include_str!("corpus/benign.tsv")).into_iter().filter_map(|r| r.last().copied()));
    // the old matcher is slow in a debug build: every thread takes its share of the lines
    let threads = std::thread::available_parallelism().map_or(1, usize::from).min(8);
    let shares: Vec<(usize, usize)> = std::thread::scope(|s| {
        let running: Vec<_> = (0..threads)
            .map(|t| {
                let (oracle, lines) = (&oracle, &lines);
                s.spawn(move || {
                    let (mut checked, mut hits) = (0, 0);
                    for (i, line) in lines.iter().enumerate().skip(t).step_by(threads) {
                        let mut rng = Rng(20_261_224 + i as u64);
                        let other = lines[rng.below(lines.len())];
                        for v in variants(line, other, &mut rng) {
                            hits += compare(oracle, &v);
                            checked += 1;
                        }
                    }
                    (checked, hits)
                })
            })
            .collect();
        running.into_iter().map(|h| h.join().expect("a wrong answer (see above)")).collect()
    });
    let (checked, hits) = shares.iter().fold((0, 0), |a, b| (a.0 + b.0, a.1 + b.1));
    assert!(checked > 8_000 && hits > 5_000, "too little compared: {checked} lines, {hits} answers with a class");
    for junk in ["", " ", "\n", "\u{0}\u{1b}[31m", "\u{fffd}\u{fffd}", "\u{1f600} \u{e9}t\u{e9}", "((((", "%s%n"] {
        assert_eq!(compare(&oracle, junk), 0);
    }
}

#[test]
fn answers_at_the_length_cap_are_the_ones_the_regex_set_gave() {
    // these lines are long and the old matcher is slow: only the patterns the line is for
    let oracle = SetMatcher::over(builtin_specs().into_iter().filter(|s| s.class == EventClass::OomKill).collect());
    let cap = hypsicare_sysmgmt::MAX_MESSAGE_BYTES;
    let line = "Out of memory: Killed process 4242 (chrome) total-vm:1kB";
    let mut hits = 0;
    for pad in [" ", "\u{e9} "] {
        // wholly inside, cut in the middle of the match, one byte short of it, wholly outside
        for room in [line.len(), 41, 40, 20, 0] {
            let mut m = pad.repeat((cap - room) / pad.len());
            m.push_str(&" ".repeat(cap - room - m.len()));
            m.push_str(line);
            hits += compare(&oracle, &m);
        }
    }
    assert!(hits > 0 && hits < 30, "the cap must hide some of the matches and not all: {hits}");
}
