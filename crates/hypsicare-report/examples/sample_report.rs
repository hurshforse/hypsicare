//! Builds a synthetic recording through the real store and writes a redacted sample export of it.
//!
//! ```text
//! cargo run -p hypsicare-report --example sample_report -- <dest-dir> [--directory]
//! ```
//!
//! The recording is generated in a temporary directory; the machine's real data is never read. The names,
//! addresses and token in the recording are planted values that the export redacts. Used by the docs and
//! to eyeball readability.
#![allow(clippy::unwrap_used, clippy::print_stdout)]

#[path = "../tests/common/mod.rs"]
mod common;

use common::{Rec, SEC, T0, env, pure_everything, small_session};
use hypsicare_core::{CancelToken, EndReason, EventOrigin, EventSource, RedactionContext, Severity, Unavailable, Unit};
use hypsicare_report::{Layout, export, preview};
use std::path::PathBuf;

fn main() {
    let mut args = std::env::args().skip(1);
    let Some(dest) = args.next().map(PathBuf::from) else {
        println!("usage: sample_report <dest-dir> [--directory]");
        return;
    };
    let directory = args.any(|a| a == "--directory");
    let e = env();
    // Session 1: finished cleanly. Session 2: killed mid-run (no end record) so the previous-run analysis appears.
    small_session(&e.store, 1, "session one");
    let mut r = Rec::start(&e.store, 2, T0 + 3600 * 1000, 'b');
    r.declare(&[("cpu.total.util", Unit::Percent), ("hwmon.nvme.temp1", Unit::Celsius)]);
    let t = T0 + 3600 * 1000;
    for i in 0..20 {
        r.sample_mixed(
            t + 1000 + i * 5 * SEC,
            &[("cpu.total.util", 55.0 + i as f64)],
            &[("hwmon.nvme.temp1", Unavailable::Asleep)],
        );
    }
    r.kernel(
        t + 90 * SEC,
        Severity::Critical,
        "Out of memory: Killed process 4242 (firefox) total-vm:123456kB",
        &[hypsicare_core::EventTag::Oom],
    );
    r.event_at(
        t + 95 * SEC,
        Severity::Warning,
        EventSource::Journal,
        "hostile line: # Heading | [click](javascript:alert(1)) ![x](http://example.invalid/p.png) </details> `` ``` \u{1b}[31mred\u{1b}[0m",
        &[],
        EventOrigin::new("journal", "s=sample;i=7"),
    );
    r.abandon();

    let mut req = pure_everything();
    req.redaction.context = RedactionContext::new().with_username(common::USERNAME).with_serial(common::SERIAL);
    if directory {
        req.options.layout = Layout::Directory;
    }
    let p = preview(&e.store, &req).unwrap();
    println!(
        "preview: {} file(s), {} bytes, {} redaction(s), {} missing-data item(s)",
        p.files.len(),
        p.estimated_bytes,
        p.redactions.total(),
        p.missing.len()
    );
    let r = export(&e.store, &req, &dest, &CancelToken::new(), &mut |_| {}).unwrap();
    for f in &r.files {
        println!("{:>8}  {}", f.bytes, f.path);
    }
    let _ = EndReason::CleanStop;
}
