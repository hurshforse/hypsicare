//! Number formatting for measured values: units, IEC byte sizes, durations.
//!
//! These functions only format numbers that exist. A missing reading is never passed through here: it is
//! drawn by [`crate::widgets::reading_label`] as a data state.

use hypsicare_core::Unit;

/// Display preferences that change how a value is written.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct UnitPrefs {
    /// Show temperatures in degrees Fahrenheit instead of Celsius.
    pub fahrenheit: bool,
}

/// Formats `v` with `unit`, for example `62.0 °C`, `3.45 GHz`, `1.2 GiB`, `412 MiB/s`.
#[must_use]
pub fn format_value(unit: Unit, v: f64, prefs: UnitPrefs) -> String {
    if !v.is_finite() {
        return "invalid".to_string();
    }
    match unit {
        Unit::Percent => format!("{v:.1} %"),
        Unit::Hertz => scaled(v, &[(1e9, "GHz", 2), (1e6, "MHz", 0), (1e3, "kHz", 0)], "Hz"),
        Unit::Celsius => {
            if prefs.fahrenheit {
                format!("{:.1} \u{b0}F", v * 9.0 / 5.0 + 32.0)
            } else {
                format!("{v:.1} \u{b0}C")
            }
        }
        Unit::Watts => format!("{v:.1} W"),
        Unit::Volts => format!("{v:.3} V"),
        Unit::Amps => format!("{v:.2} A"),
        Unit::Rpm => format!("{v:.0} RPM"),
        Unit::Bytes => format_bytes(v),
        Unit::BytesPerSec => format!("{}/s", format_bytes(v)),
        Unit::BitsPerSec => scaled(v, &[(1e9, "Gbit/s", 2), (1e6, "Mbit/s", 1), (1e3, "kbit/s", 0)], "bit/s"),
        Unit::Count => format_count(v),
        Unit::CountPerSec => format!("{} /s", format_count(v)),
        Unit::Seconds => format_seconds(v),
        Unit::Millis => format!("{v:.1} ms"),
        Unit::Ratio => format!("{v:.2}"),
        Unit::None | Unit::Unknown => format_count(v),
    }
}

fn scaled(v: f64, steps: &[(f64, &str, usize)], base: &str) -> String {
    let a = v.abs();
    for (div, name, dec) in steps {
        if a >= *div {
            return format!("{:.*} {name}", dec, v / div);
        }
    }
    format!("{v:.0} {base}")
}

fn format_count(v: f64) -> String {
    if v.abs() >= 1000.0 || v.fract() == 0.0 { format!("{v:.0}") } else { format!("{v:.2}") }
}

/// Binary (IEC) size, for example `3.2 GiB`.
#[must_use]
pub fn format_bytes(v: f64) -> String {
    const UNITS: [&str; 6] = ["B", "KiB", "MiB", "GiB", "TiB", "PiB"];
    if !v.is_finite() {
        return "invalid".to_string();
    }
    let neg = v < 0.0;
    let mut x = v.abs();
    let mut i = 0;
    while x >= 1024.0 && i < UNITS.len() - 1 {
        x /= 1024.0;
        i += 1;
    }
    let sign = if neg { "-" } else { "" };
    if i == 0 { format!("{sign}{x:.0} B") } else { format!("{sign}{x:.1} {}", UNITS[i]) }
}

/// Seconds as a short text: `850 ms`, `12.5 s`, `3 min 5 s`, `2 h 4 min`.
#[must_use]
pub fn format_seconds(s: f64) -> String {
    if !s.is_finite() {
        return "invalid".to_string();
    }
    if s.abs() < 1.0 {
        return format!("{:.0} ms", s * 1000.0);
    }
    if s < 60.0 {
        return format!("{s:.1} s");
    }
    format_hms_short(s as u64)
}

/// `3 min 5 s` / `2 h 4 min` / `1 d 3 h`.
#[must_use]
pub fn format_hms_short(total: u64) -> String {
    let (d, h, m, s) = (total / 86_400, total % 86_400 / 3600, total % 3600 / 60, total % 60);
    if d > 0 {
        format!("{d} d {h} h")
    } else if h > 0 {
        format!("{h} h {m} min")
    } else {
        format!("{m} min {s} s")
    }
}

/// `01:23:45` for a number of seconds (hours may exceed 24).
#[must_use]
pub fn format_clock(total_secs: u64) -> String {
    format!("{:02}:{:02}:{:02}", total_secs / 3600, total_secs % 3600 / 60, total_secs % 60)
}

/// `3 s ago` / `5 min ago` / `2 h ago` for an age in milliseconds (negative ages read as `just now`).
#[must_use]
pub fn format_age_ms(age_ms: i64) -> String {
    let s = age_ms.max(0) / 1000;
    if s < 1 {
        "just now".to_string()
    } else if s < 60 {
        format!("{s} s ago")
    } else if s < 3600 {
        format!("{} min ago", s / 60)
    } else if s < 86_400 {
        format!("{} h ago", s / 3600)
    } else {
        format!("{} d ago", s / 86_400)
    }
}

/// UTC clock time `HH:MM:SS` of a unix-millisecond timestamp.
#[must_use]
pub fn format_utc_clock(wall_ms: i64) -> String {
    let secs = wall_ms.div_euclid(1000).rem_euclid(86_400);
    format!("{:02}:{:02}:{:02}", secs / 3600, secs % 3600 / 60, secs % 60)
}

/// UTC date and time `YYYY-MM-DD HH:MM:SS`.
#[must_use]
pub fn format_utc_datetime(wall_ms: i64) -> String {
    let t = hypsicare_core::time::format_rfc3339_ms(wall_ms);
    // `2026-01-02T03:04:05.678Z` -> `2026-01-02 03:04:05`
    let t = t.replace('T', " ");
    t.chars().take(19).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const P: UnitPrefs = UnitPrefs { fahrenheit: false };

    #[test]
    fn values_have_units() {
        assert_eq!(format_value(Unit::Percent, 42.34, P), "42.3 %");
        assert_eq!(format_value(Unit::Hertz, 3_450_000_000.0, P), "3.45 GHz");
        assert_eq!(format_value(Unit::Hertz, 800_000_000.0, P), "800 MHz");
        assert_eq!(format_value(Unit::Celsius, 62.0, P), "62.0 \u{b0}C");
        assert_eq!(format_value(Unit::Celsius, 100.0, UnitPrefs { fahrenheit: true }), "212.0 \u{b0}F");
        assert_eq!(format_value(Unit::Bytes, 1024.0 * 1024.0 * 1.5, P), "1.5 MiB");
        assert_eq!(format_value(Unit::BytesPerSec, 2048.0, P), "2.0 KiB/s");
        assert_eq!(format_value(Unit::BitsPerSec, 2.5e9, P), "2.50 Gbit/s");
        assert_eq!(format_value(Unit::Rpm, 1234.4, P), "1234 RPM");
        assert_eq!(format_value(Unit::Watts, 65.0, P), "65.0 W");
        assert_eq!(format_value(Unit::Count, 3.0, P), "3");
    }

    #[test]
    fn non_finite_is_flagged_not_zero() {
        assert_eq!(format_value(Unit::Percent, f64::NAN, P), "invalid");
        assert_eq!(format_bytes(f64::INFINITY), "invalid");
    }

    #[test]
    fn durations_and_ages() {
        assert_eq!(format_clock(5025), "01:23:45");
        assert_eq!(format_age_ms(3000), "3 s ago");
        assert_eq!(format_age_ms(-5), "just now");
        assert_eq!(format_seconds(0.25), "250 ms");
        assert_eq!(format_seconds(185.0), "3 min 5 s");
        assert_eq!(format_hms_short(7440), "2 h 4 min");
        assert_eq!(format_utc_clock(1_700_000_000_000), "22:13:20");
        assert_eq!(format_utc_datetime(1_700_000_000_000), "2023-11-14 22:13:20");
    }
}
