//! Read-only smoke run against this machine: the current boot's journal (warnings and worse, at most the
//! newest 200 entries), classified, followed by boot timing, pressure and the stability findings.
//!
//! Output is redacted with the shared `Redactor`. Nothing is written or changed.
//!
//! `cargo run -p hypsicare-sysmgmt --example events`

use hypsicare_core::{CancelToken, Reading, RealCommandRunner, RedactionContext, Redactor, Severity, SysRoot};
use hypsicare_sysmgmt::events::{Classifier, EventQuery, EventSourceReader, JournalReader};
use hypsicare_sysmgmt::stability::{
    StabilityConfig, StabilityInput, analyze_stability, fetch_boot_analysis, read_pressure,
};
use std::sync::Arc;

fn main() {
    let runner = Arc::new(RealCommandRunner::new());
    let root = SysRoot::real();
    let redactor = Redactor::with_context(&RedactionContext::detect(&root));
    let cancel = CancelToken::with_timeout(std::time::Duration::from_secs(20));

    let reader = JournalReader::new(runner.clone());
    let query = EventQuery::current_boot(Severity::Warning, 200);
    let batch = match reader.read(&query, &cancel) {
        Reading::Value(b) => b,
        Reading::Unavailable(m) => {
            println!("journal unavailable: {m}");
            return;
        }
    };
    println!("journal: {} events, truncated={}, malformed={}", batch.events.len(), batch.truncated, batch.malformed);
    let classifier = Classifier::builtin();
    let mut events = batch.events;
    let mut tagged = 0;
    for e in &mut events {
        if !classifier.tag_event(e).is_empty() {
            tagged += 1;
            let msg: String = e.message.chars().take(140).collect();
            println!("  [{}] {:?} tags={:?} {}", e.ts.to_rfc3339(), e.severity, e.tags, redactor.redact(&msg));
        }
    }
    println!("tagged events: {tagged} of {}", events.len());
    for e in events.iter().filter(|e| e.tags.is_empty()).take(3) {
        let msg: String = e.message.chars().take(100).collect();
        println!(
            "  untagged [{:?}/{:?}] {} | {}",
            e.source,
            e.severity,
            e.process.as_deref().unwrap_or("-"),
            redactor.redact(&msg)
        );
    }

    // Kernel messages of every retained boot (a `_TRANSPORT=kernel` match, not `--dmesg`).
    let all_boots =
        EventQuery { kernel_only: true, min_severity: Some(Severity::Warning), limit: 200, ..EventQuery::default() };
    if let Reading::Value(b) = reader.read(&all_boots, &cancel) {
        let boots: std::collections::BTreeSet<_> = b.events.iter().filter_map(|e| e.boot_id.clone()).collect();
        let tagged = b.events.iter().filter(|e| !e.tags.is_empty()).count();
        println!("kernel warnings, all boots: {} events from {} boot(s), {tagged} tagged", b.events.len(), boots.len());
    }

    let boot = fetch_boot_analysis(runner.as_ref());
    match &boot.timing {
        Reading::Value(t) => {
            println!("boot os time: {:?} (source {:?})", t.os_time(), boot.timing_source);
        }
        Reading::Unavailable(m) => println!("boot timing unavailable: {m}"),
    }
    match &boot.critical_chain {
        Reading::Value(c) => println!("critical chain: {} units, first {:?}", c.len(), c.first().map(|e| &e.unit)),
        Reading::Unavailable(m) => println!("critical chain unavailable: {m}"),
    }
    let pressure = read_pressure(&root);
    let mut input = StabilityInput::new(&events);
    input.boot = Some(&boot);
    input.pressure = Some(&pressure);
    let report = analyze_stability(&input, &StabilityConfig::default());
    println!("stability: {} finding(s), {} boot(s) in data", report.findings.len(), report.boots.len());
    for f in &report.findings {
        println!("  {:?} {:?} {} ({} evidence)", f.severity, f.novelty, redactor.redact(&f.title), f.evidence.len());
    }
    for n in &report.notes {
        println!("  note: {}", redactor.redact(n));
    }
}
