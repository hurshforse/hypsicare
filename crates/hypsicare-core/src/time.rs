//! Time and identity types: [`Timestamp`], [`BootId`], [`SessionId`], [`TimeRange`].

use crate::availability::{Missing, Reading};
use crate::sysroot::SysRoot;
use serde::{Deserialize, Serialize};
use std::fmt;
use std::hash::{BuildHasher, Hash, Hasher, RandomState};
use std::sync::atomic::{AtomicU64, Ordering};
use time::OffsetDateTime;

/// A point in time recorded on two clocks.
///
/// `wall_ms` is `CLOCK_REALTIME` (unix milliseconds, UTC) and may jump when the clock is
/// stepped. `boot_ns` is `CLOCK_BOOTTIME` (nanoseconds since boot, includes suspend) and
/// is monotonic within one boot. Use `boot_ns` to order and subtract within a boot, and
/// `wall_ms` to align with the journal and to show dates.
///
/// The derived ordering compares `wall_ms` first, then `boot_ns`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Timestamp {
    /// Unix milliseconds, UTC (`CLOCK_REALTIME`).
    pub wall_ms: i64,
    /// `CLOCK_BOOTTIME` in nanoseconds.
    pub boot_ns: u64,
}

impl Timestamp {
    /// Builds a timestamp from explicit parts (for tests and for decoding foreign data).
    #[must_use]
    pub const fn new(wall_ms: i64, boot_ns: u64) -> Self {
        Self { wall_ms, boot_ns }
    }

    /// Reads both clocks now.
    #[must_use]
    pub fn now() -> Self {
        let wall = rustix::time::clock_gettime(rustix::time::ClockId::Realtime);
        let boot = rustix::time::clock_gettime(rustix::time::ClockId::Boottime);
        let wall_ms = wall.tv_sec.saturating_mul(1000).saturating_add(wall.tv_nsec / 1_000_000);
        let boot_ns = u64::try_from(boot.tv_sec)
            .unwrap_or(0)
            .saturating_mul(1_000_000_000)
            .saturating_add(u64::try_from(boot.tv_nsec).unwrap_or(0));
        Self { wall_ms, boot_ns }
    }

    /// Signed wall-clock distance `self - earlier` in milliseconds.
    #[must_use]
    pub fn wall_delta_ms(&self, earlier: &Timestamp) -> i64 {
        self.wall_ms.saturating_sub(earlier.wall_ms)
    }

    /// Boot-clock distance `self - earlier` in nanoseconds; `None` if `earlier` is later.
    /// Only meaningful when both stamps come from the same boot.
    #[must_use]
    pub fn boot_delta_ns(&self, earlier: &Timestamp) -> Option<u64> {
        self.boot_ns.checked_sub(earlier.boot_ns)
    }

    /// Formats the wall time as RFC 3339 UTC with millisecond precision, for example
    /// `2026-12-19T22:29:01.250Z`. Out-of-range values render as a marker string, never panic.
    #[must_use]
    pub fn to_rfc3339(&self) -> String {
        format_rfc3339_ms(self.wall_ms)
    }
}

impl fmt::Display for Timestamp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_rfc3339())
    }
}

/// Formats unix milliseconds as RFC 3339 UTC (`YYYY-MM-DDTHH:MM:SS.mmmZ`).
#[must_use]
pub fn format_rfc3339_ms(wall_ms: i64) -> String {
    match civil(wall_ms) {
        Some(d) => format!(
            "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}Z",
            d.year(),
            u8::from(d.month()),
            d.day(),
            d.hour(),
            d.minute(),
            d.second(),
            d.millisecond()
        ),
        None => format!("<invalid-time {wall_ms}>"),
    }
}

fn civil(wall_ms: i64) -> Option<OffsetDateTime> {
    OffsetDateTime::from_unix_timestamp_nanos(i128::from(wall_ms) * 1_000_000).ok()
}

/// Boot identity: `/proc/sys/kernel/random/boot_id`, normalised to lowercase hex without
/// dashes (the form journald uses for `_BOOT_ID`).
///
/// Deserialization goes through [`BootId::parse`], so a decoded id is always normalised (an upper-case
/// or dashed id from a foreign producer still compares equal to the journald form). Serialization
/// refuses an id that [`BootId::parse`] would refuse, so the store fails at write time instead of
/// writing a frame it can never decode.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Deserialize)]
#[serde(try_from = "String")]
pub struct BootId(pub String);

impl Serialize for BootId {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let norm = Self::parse(&self.0).map_err(serde::ser::Error::custom)?;
        serializer.serialize_str(&norm.0)
    }
}

impl TryFrom<String> for BootId {
    type Error = Missing;
    fn try_from(text: String) -> Result<Self, Missing> {
        Self::parse(&text)
    }
}

impl BootId {
    /// Parses and normalises a boot id (accepts dashes and upper case). Requires 32 hex digits.
    ///
    /// # Errors
    /// Returns a [`Missing`] with kind `Error` when the text is not a 128-bit hex id.
    pub fn parse(text: &str) -> Result<Self, Missing> {
        let norm: String = text.trim().chars().filter(|c| *c != '-').map(|c| c.to_ascii_lowercase()).collect();
        if norm.len() == 32 && norm.bytes().all(|b| b.is_ascii_hexdigit()) {
            Ok(Self(norm))
        } else {
            Err(Missing::error("malformed boot id"))
        }
    }

    /// Reads the current boot id through `root` (`/proc/sys/kernel/random/boot_id`).
    #[must_use]
    pub fn read(root: &SysRoot) -> Reading<BootId> {
        match root.read_trimmed("/proc/sys/kernel/random/boot_id") {
            Reading::Value(s) => Self::parse(&s).into(),
            Reading::Unavailable(m) => Reading::Unavailable(m),
        }
    }

    /// The id as a string slice.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for BootId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Recording session identity: `YYYYMMDDTHHMMSSZ-xxxxxxxx` (UTC start time + 8 lowercase hex
/// random digits). Lexicographic order equals chronological order of the start time.
///
/// Deserialization goes through [`SessionId::parse`]: ids come from untrusted peers (the MCP client)
/// and become directory names, so a decoded id can never contain path separators or `..`.
/// Serialization refuses a malformed id for symmetry (no frame is written that cannot be read back).
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Deserialize)]
#[serde(try_from = "String")]
pub struct SessionId(pub String);

impl Serialize for SessionId {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        Self::try_start_ms(&self.0).map_err(serde::ser::Error::custom)?;
        serializer.serialize_str(&self.0)
    }
}

impl TryFrom<String> for SessionId {
    type Error = Missing;
    fn try_from(text: String) -> Result<Self, Missing> {
        Self::parse(&text).map(|_| Self(text))
    }
}

/// Date part used by [`SessionId::new`] when the clock value is outside the representable range.
const OUT_OF_RANGE_STAMP: &str = "00000101T000000Z";

impl SessionId {
    /// Builds an id from a start time and a random suffix. A start time outside years 0..=9999 gets a
    /// placeholder date part (the id stays unique and well-formed, but [`SessionId::start_ms`] then
    /// returns `None` rather than a made-up start time).
    #[must_use]
    pub fn new(start_wall_ms: i64, suffix: u32) -> Self {
        let stamp = match civil(start_wall_ms) {
            Some(d) if (0..=9999).contains(&d.year()) => format!(
                "{:04}{:02}{:02}T{:02}{:02}{:02}Z",
                d.year(),
                u8::from(d.month()),
                d.day(),
                d.hour(),
                d.minute(),
                d.second()
            ),
            _ => OUT_OF_RANGE_STAMP.to_string(),
        };
        Self(format!("{stamp}-{suffix:08x}"))
    }

    /// Generates a fresh id for "now" with a random suffix.
    #[must_use]
    pub fn generate() -> Self {
        Self::new(Timestamp::now().wall_ms, random_u32())
    }

    /// Validates the textual form.
    ///
    /// # Errors
    /// Returns a [`Missing`] with kind `Error` if `text` is not a well-formed session id.
    pub fn parse(text: &str) -> Result<Self, Missing> {
        Self::try_start_ms(text).map(|_| Self(text.to_string()))
    }

    /// Start time (unix ms) encoded in this id, if the id is well-formed.
    #[must_use]
    pub fn start_ms(&self) -> Option<i64> {
        if self.0.starts_with(OUT_OF_RANGE_STAMP) {
            return None;
        }
        Self::try_start_ms(&self.0).ok()
    }

    /// The id as a string slice (also the session directory name).
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    fn try_start_ms(text: &str) -> Result<i64, Missing> {
        let bad = || Missing::error("malformed session id");
        let b = text.as_bytes();
        if b.len() != 25 || b[8] != b'T' || b[15] != b'Z' || b[16] != b'-' {
            return Err(bad());
        }
        let digits = |r: std::ops::Range<usize>| -> Result<i64, Missing> {
            let s = &b[r];
            if s.iter().all(u8::is_ascii_digit) {
                Ok(s.iter().fold(0_i64, |a, d| a * 10 + i64::from(d - b'0')))
            } else {
                Err(bad())
            }
        };
        if !b[17..].iter().all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f')) {
            return Err(bad());
        }
        let (y, mo, d) = (digits(0..4)?, digits(4..6)?, digits(6..8)?);
        let (h, mi, s) = (digits(9..11)?, digits(11..13)?, digits(13..15)?);
        let month = u8::try_from(mo).ok().and_then(|m| time::Month::try_from(m).ok()).ok_or_else(bad)?;
        let date = time::Date::from_calendar_date(
            i32::try_from(y).map_err(|_| bad())?,
            month,
            u8::try_from(d).map_err(|_| bad())?,
        )
        .map_err(|_| bad())?;
        let t = time::Time::from_hms(
            u8::try_from(h).map_err(|_| bad())?,
            u8::try_from(mi).map_err(|_| bad())?,
            u8::try_from(s).map_err(|_| bad())?,
        )
        .map_err(|_| bad())?;
        Ok(date.with_time(t).assume_utc().unix_timestamp() * 1000)
    }
}

impl fmt::Display for SessionId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Wall-clock interval, inclusive start and exclusive end, in unix milliseconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TimeRange {
    /// Inclusive start.
    pub start_ms: i64,
    /// Exclusive end.
    pub end_ms: i64,
}

impl TimeRange {
    /// Creates a range. A range with `end_ms <= start_ms` is empty.
    #[must_use]
    pub const fn new(start_ms: i64, end_ms: i64) -> Self {
        Self { start_ms, end_ms }
    }

    /// `true` if `ms` lies in `[start, end)`.
    #[must_use]
    pub fn contains(&self, ms: i64) -> bool {
        ms >= self.start_ms && ms < self.end_ms
    }

    /// `true` if the range holds no instants.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.end_ms <= self.start_ms
    }

    /// Length in milliseconds (zero for empty ranges).
    #[must_use]
    pub fn len_ms(&self) -> i64 {
        self.end_ms.saturating_sub(self.start_ms).max(0)
    }

    /// `true` if the two ranges share at least one instant.
    #[must_use]
    pub fn overlaps(&self, other: &TimeRange) -> bool {
        !self.is_empty() && !other.is_empty() && self.start_ms < other.end_ms && other.start_ms < self.end_ms
    }

    /// The overlap of two ranges, or `None` if they are disjoint.
    #[must_use]
    pub fn intersect(&self, other: &TimeRange) -> Option<TimeRange> {
        let r = TimeRange::new(self.start_ms.max(other.start_ms), self.end_ms.min(other.end_ms));
        (!r.is_empty()).then_some(r)
    }
}

static COUNTER: AtomicU64 = AtomicU64::new(0);

/// Cheap non-cryptographic randomness without extra dependencies: `RandomState` is seeded
/// from the OS per instance; mixed with a counter, the clock and the pid.
pub(crate) fn random_u64() -> u64 {
    let mut h = RandomState::new().build_hasher();
    COUNTER.fetch_add(1, Ordering::Relaxed).hash(&mut h);
    Timestamp::now().boot_ns.hash(&mut h);
    std::process::id().hash(&mut h);
    h.finish()
}

fn random_u32() -> u32 {
    let v = random_u64();
    u32::try_from(v & 0xffff_ffff).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn now_is_plausible_and_boot_is_monotonic() {
        let a = Timestamp::now();
        let b = Timestamp::now();
        assert!(a.wall_ms > 1_700_000_000_000);
        assert!(a.boot_ns > 0);
        assert!(b.boot_ns >= a.boot_ns);
        assert!(b.boot_delta_ns(&a).is_some());
    }

    #[test]
    fn rfc3339_formats() {
        assert_eq!(format_rfc3339_ms(0), "1970-01-01T00:00:00.000Z");
        assert_eq!(format_rfc3339_ms(1_766_182_141_250), "2025-12-19T22:09:01.250Z");
        assert!(format_rfc3339_ms(i64::MAX).starts_with("<invalid-time"));
    }

    #[test]
    fn session_id_shape_parse_and_order() {
        let a = SessionId::new(1_766_182_141_250, 0xdead_beef);
        assert_eq!(a.as_str(), "20251219T220901Z-deadbeef");
        assert_eq!(SessionId::parse(a.as_str()).unwrap(), a);
        assert_eq!(a.start_ms(), Some(1_766_182_141_000));
        let b = SessionId::new(1_766_182_142_000, 0);
        assert!(a < b);
        let gen1 = SessionId::generate();
        assert!(SessionId::parse(gen1.as_str()).is_ok());
    }

    #[test]
    fn session_id_rejects_garbage() {
        for bad in [
            "",
            "x",
            "20251219T222901Z-deadbee",
            "20251219T222901Z-DEADBEEF",
            "20251319T222901Z-deadbeef",
            "20251219T252901Z-deadbeef",
            "20251219 222901Z-deadbeef",
            "../../etc/passwd/xxxxxxxxxx",
        ] {
            assert!(SessionId::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn deserializing_a_session_id_validates_it() {
        for bad in ["../../../etc", "/etc/passwd", "20251219T220901Z-deadbeef/../x", ""] {
            let j = serde_json::to_string(bad).unwrap();
            assert!(serde_json::from_str::<SessionId>(&j).is_err(), "{bad}");
        }
        let ok = SessionId::new(1_766_182_141_250, 7);
        let back: SessionId = serde_json::from_str(&serde_json::to_string(&ok).unwrap()).unwrap();
        assert_eq!(back, ok);
        // Wire format is still a bare string.
        assert_eq!(serde_json::to_string(&ok).unwrap(), format!("\"{}\"", ok.as_str()));
    }

    #[test]
    fn serializing_an_invalid_id_fails_at_write_time() {
        assert!(serde_json::to_string(&BootId("unknown".into())).is_err());
        assert!(serde_json::to_string(&SessionId("../../x".into())).is_err());
        // Parseable-but-unnormalised boot ids are written in normalised form.
        let j = serde_json::to_string(&BootId("ABCDEF01-2345-6789-ABCD-EF0123456789".into())).unwrap();
        assert_eq!(j, "\"abcdef0123456789abcdef0123456789\"");
    }

    #[test]
    fn deserializing_a_boot_id_normalises_it() {
        let b: BootId = serde_json::from_str("\"ABCDEF01-2345-6789-ABCD-EF0123456789\"").unwrap();
        assert_eq!(b.as_str(), "abcdef0123456789abcdef0123456789");
        assert!(serde_json::from_str::<BootId>("\"../x\"").is_err());
    }

    #[test]
    fn out_of_range_session_start_is_not_invented() {
        let id = SessionId::new(i64::MAX, 1);
        assert!(SessionId::parse(id.as_str()).is_ok());
        assert_eq!(id.start_ms(), None);
    }

    #[test]
    fn boot_id_parse_normalises() {
        let b = BootId::parse("ABCDEF01-2345-6789-ABCD-EF0123456789\n").unwrap();
        assert_eq!(b.as_str(), "abcdef0123456789abcdef0123456789");
        assert!(BootId::parse("nothex").is_err());
        assert!(BootId::parse("").is_err());
    }

    #[test]
    fn time_range_semantics() {
        let r = TimeRange::new(10, 20);
        assert!(r.contains(10) && r.contains(19) && !r.contains(20) && !r.contains(9));
        assert!(r.overlaps(&TimeRange::new(19, 30)));
        assert!(!r.overlaps(&TimeRange::new(20, 30)));
        assert_eq!(r.intersect(&TimeRange::new(15, 30)), Some(TimeRange::new(15, 20)));
        assert_eq!(r.intersect(&TimeRange::new(20, 30)), None);
        assert!(TimeRange::new(5, 5).is_empty());
        assert_eq!(TimeRange::new(9, 3).len_ms(), 0);
    }

    proptest! {
        #[test]
        fn session_ids_sort_like_time(a in 0_i64..4_000_000_000_000, b in 0_i64..4_000_000_000_000, s in any::<u32>(), t in any::<u32>()) {
            let (ia, ib) = (SessionId::new(a, s), SessionId::new(b, t));
            // Second resolution: ids sort by whole seconds first.
            if a / 1000 < b / 1000 { prop_assert!(ia < ib); }
            if a / 1000 > b / 1000 { prop_assert!(ia > ib); }
            prop_assert!(SessionId::parse(ia.as_str()).is_ok());
            prop_assert_eq!(ia.start_ms(), Some(a / 1000 * 1000));
        }

        #[test]
        fn rfc3339_never_panics(ms in any::<i64>()) {
            let _ = format_rfc3339_ms(ms);
        }
    }
}
