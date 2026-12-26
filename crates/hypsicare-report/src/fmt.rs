//! Number and time formatting shared by every renderer. Deterministic: no locale, no clock.

use hypsicare_core::{Confidence, Novelty, Severity, Timestamp, Unavailable};

/// Marker for a value that does not exist. Never `0`.
pub(crate) const NA: &str = "\u{2014}";

/// A finite number with up to three decimals and no trailing zeros; non-finite values give `n/a`.
#[must_use]
pub fn format_number(v: f64) -> String {
    if !v.is_finite() {
        return "n/a".to_string();
    }
    let s = format!("{v:.3}");
    let s = s.trim_end_matches('0').trim_end_matches('.');
    if s == "-0" || s.is_empty() { "0".to_string() } else { s.to_string() }
}

/// RFC 3339 UTC with milliseconds.
pub(crate) fn iso(ms: i64) -> String {
    hypsicare_core::time::format_rfc3339_ms(ms)
}

/// Time since boot as `up HH:MM:SS.mmm`, or `n/a` when the stamp carries no boot clock.
pub(crate) fn uptime(ts: &Timestamp) -> String {
    uptime_ns(ts.boot_ns)
}

/// As [`uptime`] for raw nanoseconds; zero means "no boot clock" (a clipped or foreign stamp).
pub(crate) fn uptime_ns(boot_ns: u64) -> String {
    if boot_ns == 0 {
        return "n/a".to_string();
    }
    let total_ms = boot_ns / 1_000_000;
    let (h, rem) = (total_ms / 3_600_000, total_ms % 3_600_000);
    let (m, rem) = (rem / 60_000, rem % 60_000);
    format!("up {h:02}:{m:02}:{:02}.{:03}", rem / 1000, rem % 1000)
}

/// `1 gap`, `3 gaps`: a number with the words that fit it.
pub(crate) fn counted<N: std::fmt::Display + PartialEq + From<u8>>(n: N, one: &str, many: &str) -> String {
    format!("{n} {}", if n == N::from(1) { one } else { many })
}

/// `1h 02m 03.456s` style duration; negative durations keep their sign.
pub(crate) fn duration_ms(ms: i64) -> String {
    let sign = if ms < 0 { "-" } else { "" };
    let ms = ms.unsigned_abs();
    let (h, rem) = (ms / 3_600_000, ms % 3_600_000);
    let (m, rem) = (rem / 60_000, rem % 60_000);
    let (s, milli) = (rem / 1000, rem % 1000);
    if h > 0 {
        format!("{sign}{h}h {m:02}m {s:02}.{milli:03}s")
    } else if m > 0 {
        format!("{sign}{m}m {s:02}.{milli:03}s")
    } else {
        format!("{sign}{s}.{milli:03}s")
    }
}

/// Binary size with one decimal.
pub(crate) fn bytes(n: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    if n < 1024 {
        return format!("{n} B");
    }
    let mut v = n as f64;
    let mut u = 0;
    while v >= 1024.0 && u < UNITS.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    format!("{v:.1} {}", UNITS[u])
}

/// The data-state wording (`docs/UI_DESIGN.md` section 3) for an unavailable reading.
pub(crate) fn unavailable_label(u: Unavailable) -> &'static str {
    match u {
        Unavailable::NotPresent => "not present",
        Unavailable::Unsupported => "unsupported",
        Unavailable::PermissionDenied => "needs permission",
        Unavailable::ServiceAbsent => "service absent",
        Unavailable::NotSampled => "not sampled",
        Unavailable::Asleep => "asleep",
        Unavailable::Error => "read failed",
        _ => "unknown reason",
    }
}

/// Confidence chip wording.
pub(crate) fn confidence_label(c: Confidence) -> &'static str {
    match c {
        Confidence::Verified => "Verified",
        Confidence::Suspected => "Suspected",
        Confidence::Uncertain => "Uncertain",
        _ => "Unknown confidence",
    }
}

/// Novelty wording.
pub(crate) fn novelty_label(n: Novelty) -> &'static str {
    match n {
        Novelty::Routine => "routine",
        Novelty::New => "new",
        Novelty::Repeated => "repeated",
        Novelty::NearIncident => "near the incident",
        _ => "unknown",
    }
}

/// Severity wording (syslog names).
pub(crate) fn severity_label(s: Severity) -> &'static str {
    s.name()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_never_print_scientific_or_negative_zero() {
        assert_eq!(format_number(1.0), "1");
        assert_eq!(format_number(1.2346), "1.235");
        assert_eq!(format_number(-0.0001), "0");
        assert_eq!(format_number(f64::NAN), "n/a");
        assert_eq!(format_number(1_234_567_890.5), "1234567890.5");
    }

    #[test]
    fn times() {
        assert_eq!(uptime_ns(0), "n/a");
        assert_eq!(uptime_ns(3_723_456_000_000), "up 01:02:03.456");
        assert_eq!(duration_ms(3_723_456), "1h 02m 03.456s");
        assert_eq!(duration_ms(-1500), "-1.500s");
        assert_eq!(bytes(1536), "1.5 KiB");
    }
}
