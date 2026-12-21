//! Which event sources may be believed about kernel and hardware facts.
//!
//! Log text is untrusted (ARCHITECTURE section 1, rule 7). Any local process can write a line such as
//! "kernel panic" or "NVRM: Xid 79" to the system journal, to a log file or to the recorder's annotations.
//! Only the kernel ring buffer (including pstore dumps, which sysmgmt reads as kernel records) and the
//! hardware error reporting channels (MCE, EDAC, AER) are attributed to the kernel by the collectors.

use hypsicare_core::{Event, EventSource};

/// `true` if the event was attributed to the kernel or a hardware error channel by its collector.
/// Non-kernel journal lines, plain log-file lines that were not attributed to the kernel, recorder
/// annotations, test and network events are not.
#[must_use]
pub(crate) fn kernel_attributed(e: &Event) -> bool {
    matches!(e.source, EventSource::Kernel | EventSource::Hardware)
}

/// Characters of untrusted text that analysis results keep. This is a cost bound for hostile input, far
/// above any display length: analysis must not cut log text at a display length, because the consumer
/// (GUI, MCP, export) redacts first and cuts afterwards, and a value that straddles an early cut would
/// leak a prefix past every redaction rule. Every consumer cuts to its own length after redacting.
pub(crate) const KEEP_TEXT_CHARS: usize = 32 * 1024;

/// `text` bounded to [`KEEP_TEXT_CHARS`] characters (never split inside a character).
#[must_use]
pub(crate) fn keep(text: &str) -> String {
    text.chars().take(KEEP_TEXT_CHARS).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use hypsicare_core::{EventOrigin, Severity, Timestamp};

    #[test]
    fn only_kernel_and_hardware_are_attributed() {
        for (s, want) in [
            (EventSource::Kernel, true),
            (EventSource::Hardware, true),
            (EventSource::Journal, false),
            (EventSource::File, false),
            (EventSource::Recorder, false),
            (EventSource::Test, false),
            (EventSource::Network, false),
            (EventSource::Service, false),
            (EventSource::Unknown, false),
        ] {
            let e = Event::new(Timestamp::new(1, 1), Severity::Info, s, "x", EventOrigin::new("t", "1"));
            assert_eq!(kernel_attributed(&e), want, "{s:?}");
        }
    }
}
