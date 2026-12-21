//! A minimal `tracing` subscriber that writes one sanitised line per event to standard error.
//!
//! The daemon's standard error is the state log when it runs detached. Control characters in field
//! values are escaped so that text that came from the system cannot forge log lines.

use hypsicare_core::Timestamp;
use hypsicare_core::time::format_rfc3339_ms;
use std::fmt::Write as _;
use std::io::Write as _;
use std::sync::atomic::{AtomicU64, Ordering};
use tracing::field::{Field, Visit};
use tracing::{Event, Level, Metadata, span};

struct StderrSubscriber {
    max: Level,
    next: AtomicU64,
}

fn sanitize(s: &str) -> String {
    s.chars().flat_map(|c| if c.is_control() { c.escape_default().collect::<Vec<_>>() } else { vec![c] }).collect()
}

struct Line(String);

impl Visit for Line {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        let v = sanitize(&format!("{value:?}"));
        if field.name() == "message" {
            let _ = write!(self.0, " {v}");
        } else {
            let _ = write!(self.0, " {}={v}", field.name());
        }
    }
}

impl tracing::Subscriber for StderrSubscriber {
    fn enabled(&self, m: &Metadata<'_>) -> bool {
        *m.level() <= self.max
    }
    fn new_span(&self, _: &span::Attributes<'_>) -> span::Id {
        span::Id::from_u64(self.next.fetch_add(1, Ordering::Relaxed))
    }
    fn record(&self, _: &span::Id, _: &span::Record<'_>) {}
    fn record_follows_from(&self, _: &span::Id, _: &span::Id) {}
    fn event(&self, e: &Event<'_>) {
        let m = e.metadata();
        let mut line = Line(format!("{} {:5} {}:", format_rfc3339_ms(Timestamp::now().wall_ms), m.level(), m.target()));
        e.record(&mut line);
        let _ = writeln!(std::io::stderr().lock(), "{}", line.0);
    }
    fn enter(&self, _: &span::Id) {}
    fn exit(&self, _: &span::Id) {}
}

/// Installs the subscriber for the whole process (ignored if one is already installed).
pub(crate) fn init(max: Level) {
    let _ = tracing::subscriber::set_global_default(StderrSubscriber { max, next: AtomicU64::new(1) });
}

#[cfg(test)]
mod tests {
    use super::sanitize;

    #[test]
    fn control_characters_cannot_forge_lines() {
        assert_eq!(sanitize("a\nb\u{1b}[31m"), "a\\nb\\u{1b}[31m");
        assert_eq!(sanitize("plain ü"), "plain ü");
    }
}
