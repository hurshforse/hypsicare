//! Availability of measurements: [`Reading`], [`Unavailable`] and [`Missing`].
//!
//! Contract rule 2: missing data is never a zero and never a pass. A measurement is
//! either a real value or a typed reason why there is none. There is deliberately **no**
//! `Default`, **no** `unwrap_or`, and **no** conversion from `Reading<f64>` to `f64`.
//! Callers must look at the [`Reading`] and decide how to present each state.

use serde::{Deserialize, Serialize};
use std::fmt;

/// Why a value is not available. Persisted, so it carries a forward-compatible `Unknown`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(remote = "Self")]
pub enum Unavailable {
    /// Hardware/sensor does not exist on this machine.
    NotPresent,
    /// Exists, but the kernel/driver/tool exposes no interface.
    Unsupported,
    /// Interface exists, the current user may not read it.
    PermissionDenied,
    /// Needs a daemon/tool that is not installed or not running (name goes in the detail).
    ServiceAbsent,
    /// A collector has not produced a value yet, or the sample is missing in a recording.
    NotSampled,
    /// The device or controller is in runtime suspend or standby; reading it would wake it, so it was
    /// deliberately not read.
    Asleep,
    /// The read failed unexpectedly.
    Error,
    /// A reason written by a newer version of Hypsicare that this build does not know.
    #[serde(other)]
    Unknown,
}
crate::compat::lenient_unit_enum!(Unavailable);

impl Unavailable {
    /// Short lowercase human label (also used by the GUI for the distinct data states).
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::NotPresent => "not present",
            Self::Unsupported => "unsupported",
            Self::PermissionDenied => "permission denied",
            Self::ServiceAbsent => "service absent",
            Self::NotSampled => "not sampled yet",
            Self::Asleep => "asleep",
            Self::Error => "read error",
            Self::Unknown => "unavailable (unknown reason)",
        }
    }

    /// Every variant, in presentation order. Handy for exhaustive UI/legend code and tests.
    pub const ALL: [Unavailable; 8] = [
        Self::NotPresent,
        Self::Unsupported,
        Self::PermissionDenied,
        Self::ServiceAbsent,
        Self::NotSampled,
        Self::Asleep,
        Self::Error,
        Self::Unknown,
    ];
}

impl fmt::Display for Unavailable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

/// A typed "no value" with optional human-readable detail.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Missing {
    /// The machine-readable reason.
    pub kind: Unavailable,
    /// Human text (a path, a tool name, an OS error). May be empty. May contain untrusted text.
    pub detail: String,
}

/// Linux errno values (stable ABI) used by [`Missing::from_io`].
const ENODATA: i32 = 61;
const EOPNOTSUPP: i32 = 95;

impl Missing {
    /// A missing marker with no detail.
    #[must_use]
    pub fn new(kind: Unavailable) -> Self {
        Self { kind, detail: String::new() }
    }

    /// A missing marker with detail text.
    #[must_use]
    pub fn with_detail(kind: Unavailable, detail: impl Into<String>) -> Self {
        Self { kind, detail: detail.into() }
    }

    /// `NotPresent`, naming what is absent.
    #[must_use]
    pub fn not_present(detail: impl Into<String>) -> Self {
        Self::with_detail(Unavailable::NotPresent, detail)
    }

    /// `Unsupported`, naming what is unsupported.
    #[must_use]
    pub fn unsupported(detail: impl Into<String>) -> Self {
        Self::with_detail(Unavailable::Unsupported, detail)
    }

    /// `PermissionDenied`, naming the resource.
    #[must_use]
    pub fn permission_denied(detail: impl Into<String>) -> Self {
        Self::with_detail(Unavailable::PermissionDenied, detail)
    }

    /// `ServiceAbsent`, naming the daemon or tool.
    #[must_use]
    pub fn service_absent(detail: impl Into<String>) -> Self {
        Self::with_detail(Unavailable::ServiceAbsent, detail)
    }

    /// `NotSampled`.
    #[must_use]
    pub fn not_sampled() -> Self {
        Self::new(Unavailable::NotSampled)
    }

    /// `Asleep`, naming the device or controller that is suspended or in standby.
    #[must_use]
    pub fn asleep(detail: impl Into<String>) -> Self {
        Self::with_detail(Unavailable::Asleep, detail)
    }

    /// `Error`, with a description of what failed.
    #[must_use]
    pub fn error(detail: impl Into<String>) -> Self {
        Self::with_detail(Unavailable::Error, detail)
    }

    /// Maps an I/O error to a `Missing` using the contract rule: `NotFound` becomes
    /// `NotPresent`, `PermissionDenied` becomes `PermissionDenied`, `ENODATA`/`EOPNOTSUPP` become
    /// `Unsupported`, anything else becomes `Error` with the error text. `what` names the resource (usually a path).
    #[must_use]
    pub fn from_io(err: &std::io::Error, what: &str) -> Self {
        use std::io::ErrorKind;
        match err.kind() {
            ErrorKind::NotFound => Self::with_detail(Unavailable::NotPresent, what),
            ErrorKind::PermissionDenied => Self::with_detail(Unavailable::PermissionDenied, what),
            // sysfs/hwmon attributes of a faulted or feature-less device answer ENODATA/EOPNOTSUPP:
            // the interface exists but gives no value, which is "unsupported", not a read failure.
            _ if matches!(err.raw_os_error(), Some(ENODATA | EOPNOTSUPP)) => {
                Self::with_detail(Unavailable::Unsupported, what)
            }
            _ => Self::with_detail(Unavailable::Error, format!("{what}: {err}")),
        }
    }
}

impl fmt::Display for Missing {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.detail.is_empty() { write!(f, "{}", self.kind) } else { write!(f, "{} ({})", self.kind, self.detail) }
    }
}

impl std::error::Error for Missing {}

/// A measurement that is either a real value or a typed reason for its absence.
///
/// There is intentionally no `Default` implementation and no way to turn a missing
/// reading into a number. To show a value, match on it.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub enum Reading<T> {
    /// A real value.
    Value(T),
    /// No value, and why.
    Unavailable(Missing),
}

/// Serialization keeps the derived externally-tagged wire format, with one guarantee added: a value
/// that contains a non-finite float (`NaN`, `+-inf`) is written as `Unavailable(Error, "non-finite
/// value")`. `serde_json` would otherwise write `null`, which cannot be decoded back into a float and
/// would make the whole enclosing record unreadable.
impl<T: Serialize> Serialize for Reading<T> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Value(v) if probe::has_non_finite(v) => {
                serializer.serialize_newtype_variant("Reading", 1, "Unavailable", &Missing::error("non-finite value"))
            }
            Self::Value(v) => serializer.serialize_newtype_variant("Reading", 0, "Value", v),
            Self::Unavailable(m) => serializer.serialize_newtype_variant("Reading", 1, "Unavailable", m),
        }
    }
}

impl<T> Reading<T> {
    /// Wraps a real value.
    #[must_use]
    pub fn new(value: T) -> Self {
        Self::Value(value)
    }

    /// A missing reading of the given kind with no detail.
    #[must_use]
    pub fn missing(kind: Unavailable) -> Self {
        Self::Unavailable(Missing::new(kind))
    }

    /// A missing reading of the given kind with detail.
    #[must_use]
    pub fn missing_with(kind: Unavailable, detail: impl Into<String>) -> Self {
        Self::Unavailable(Missing::with_detail(kind, detail))
    }

    /// The reading that a collector reports before its first sample.
    #[must_use]
    pub fn not_sampled() -> Self {
        Self::missing(Unavailable::NotSampled)
    }

    /// Borrows the value if present. Returns `None` for any unavailable reading; the caller
    /// must then handle absence explicitly (there is no fallback number).
    #[must_use]
    pub fn value(&self) -> Option<&T> {
        match self {
            Self::Value(v) => Some(v),
            Self::Unavailable(_) => None,
        }
    }

    /// Consumes the reading, yielding the value if present.
    #[must_use]
    pub fn into_value(self) -> Option<T> {
        match self {
            Self::Value(v) => Some(v),
            Self::Unavailable(_) => None,
        }
    }

    /// Returns the reason when unavailable.
    #[must_use]
    pub fn missing_reason(&self) -> Option<&Missing> {
        match self {
            Self::Value(_) => None,
            Self::Unavailable(m) => Some(m),
        }
    }

    /// `true` when a real value is present.
    #[must_use]
    pub fn is_value(&self) -> bool {
        matches!(self, Self::Value(_))
    }

    /// `true` when no value is present.
    #[must_use]
    pub fn is_unavailable(&self) -> bool {
        !self.is_value()
    }

    /// Maps the value, preserving unavailability unchanged.
    #[must_use]
    pub fn map<U>(self, f: impl FnOnce(T) -> U) -> Reading<U> {
        match self {
            Self::Value(v) => Reading::Value(f(v)),
            Self::Unavailable(m) => Reading::Unavailable(m),
        }
    }

    /// Chains a fallible-by-absence computation.
    #[must_use]
    pub fn and_then<U>(self, f: impl FnOnce(T) -> Reading<U>) -> Reading<U> {
        match self {
            Self::Value(v) => f(v),
            Self::Unavailable(m) => Reading::Unavailable(m),
        }
    }

    /// Borrowing view: `Reading<&T>`.
    #[must_use]
    pub fn as_ref(&self) -> Reading<&T> {
        match self {
            Self::Value(v) => Reading::Value(v),
            Self::Unavailable(m) => Reading::Unavailable(m.clone()),
        }
    }

    /// Short state label: `"value"` or the [`Unavailable::label`] of the reason.
    #[must_use]
    pub fn label(&self) -> &'static str {
        match self {
            Self::Value(_) => "value",
            Self::Unavailable(m) => m.kind.label(),
        }
    }

    /// Combines two readings; if either is unavailable, the first unavailable reason wins.
    #[must_use]
    pub fn zip<U>(self, other: Reading<U>) -> Reading<(T, U)> {
        match (self, other) {
            (Self::Value(a), Reading::Value(b)) => Reading::Value((a, b)),
            (Self::Unavailable(m), _) | (_, Reading::Unavailable(m)) => Reading::Unavailable(m),
        }
    }
}

impl Reading<f64> {
    /// Builds a reading from a float. Non-finite values (`NaN`, infinities) cannot be
    /// stored or serialized faithfully, so they become `Unavailable(Error)` instead of
    /// being passed on as numbers.
    #[must_use]
    pub fn finite(v: f64) -> Self {
        if v.is_finite() { Self::Value(v) } else { Self::Unavailable(Missing::error("non-finite value")) }
    }
}

impl<T> From<Missing> for Reading<T> {
    fn from(m: Missing) -> Self {
        Self::Unavailable(m)
    }
}

impl<T> From<Result<T, Missing>> for Reading<T> {
    fn from(r: Result<T, Missing>) -> Self {
        match r {
            Ok(v) => Self::Value(v),
            Err(m) => Self::Unavailable(m),
        }
    }
}

impl<T> From<Reading<T>> for Result<T, Missing> {
    fn from(r: Reading<T>) -> Self {
        match r {
            Reading::Value(v) => Ok(v),
            Reading::Unavailable(m) => Err(m),
        }
    }
}

impl<T: fmt::Display> fmt::Display for Reading<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Value(v) => v.fmt(f),
            Self::Unavailable(m) => m.fmt(f),
        }
    }
}

/// A serializer that serializes nothing and only reports whether a non-finite float was seen.
mod probe {
    use serde::Serialize;
    use serde::ser;
    use std::fmt;

    #[derive(Debug)]
    pub(super) enum ProbeError {
        NonFinite,
        Other(String),
    }

    impl fmt::Display for ProbeError {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            match self {
                Self::NonFinite => f.write_str("non-finite float"),
                Self::Other(s) => f.write_str(s),
            }
        }
    }

    impl std::error::Error for ProbeError {}

    impl ser::Error for ProbeError {
        fn custom<T: fmt::Display>(msg: T) -> Self {
            Self::Other(msg.to_string())
        }
    }

    /// `true` if serializing `v` would emit a NaN or infinite float.
    pub(super) fn has_non_finite<T: Serialize + ?Sized>(v: &T) -> bool {
        matches!(v.serialize(Probe), Err(ProbeError::NonFinite))
    }

    struct Probe;

    type R = Result<(), ProbeError>;

    impl ser::Serializer for Probe {
        type Ok = ();
        type Error = ProbeError;
        type SerializeSeq = Probe;
        type SerializeTuple = Probe;
        type SerializeTupleStruct = Probe;
        type SerializeTupleVariant = Probe;
        type SerializeMap = Probe;
        type SerializeStruct = Probe;
        type SerializeStructVariant = Probe;

        fn serialize_bool(self, _: bool) -> R {
            Ok(())
        }
        fn serialize_i8(self, _: i8) -> R {
            Ok(())
        }
        fn serialize_i16(self, _: i16) -> R {
            Ok(())
        }
        fn serialize_i32(self, _: i32) -> R {
            Ok(())
        }
        fn serialize_i64(self, _: i64) -> R {
            Ok(())
        }
        fn serialize_u8(self, _: u8) -> R {
            Ok(())
        }
        fn serialize_u16(self, _: u16) -> R {
            Ok(())
        }
        fn serialize_u32(self, _: u32) -> R {
            Ok(())
        }
        fn serialize_u64(self, _: u64) -> R {
            Ok(())
        }
        fn serialize_f32(self, v: f32) -> R {
            if v.is_finite() { Ok(()) } else { Err(ProbeError::NonFinite) }
        }
        fn serialize_f64(self, v: f64) -> R {
            if v.is_finite() { Ok(()) } else { Err(ProbeError::NonFinite) }
        }
        fn serialize_char(self, _: char) -> R {
            Ok(())
        }
        fn serialize_str(self, _: &str) -> R {
            Ok(())
        }
        fn serialize_bytes(self, _: &[u8]) -> R {
            Ok(())
        }
        fn serialize_none(self) -> R {
            Ok(())
        }
        fn serialize_some<T: Serialize + ?Sized>(self, v: &T) -> R {
            v.serialize(Probe)
        }
        fn serialize_unit(self) -> R {
            Ok(())
        }
        fn serialize_unit_struct(self, _: &'static str) -> R {
            Ok(())
        }
        fn serialize_unit_variant(self, _: &'static str, _: u32, _: &'static str) -> R {
            Ok(())
        }
        fn serialize_newtype_struct<T: Serialize + ?Sized>(self, _: &'static str, v: &T) -> R {
            v.serialize(Probe)
        }
        fn serialize_newtype_variant<T: Serialize + ?Sized>(
            self,
            _: &'static str,
            _: u32,
            _: &'static str,
            v: &T,
        ) -> R {
            v.serialize(Probe)
        }
        fn serialize_seq(self, _: Option<usize>) -> Result<Probe, ProbeError> {
            Ok(Probe)
        }
        fn serialize_tuple(self, _: usize) -> Result<Probe, ProbeError> {
            Ok(Probe)
        }
        fn serialize_tuple_struct(self, _: &'static str, _: usize) -> Result<Probe, ProbeError> {
            Ok(Probe)
        }
        fn serialize_tuple_variant(
            self,
            _: &'static str,
            _: u32,
            _: &'static str,
            _: usize,
        ) -> Result<Probe, ProbeError> {
            Ok(Probe)
        }
        fn serialize_map(self, _: Option<usize>) -> Result<Probe, ProbeError> {
            Ok(Probe)
        }
        fn serialize_struct(self, _: &'static str, _: usize) -> Result<Probe, ProbeError> {
            Ok(Probe)
        }
        fn serialize_struct_variant(
            self,
            _: &'static str,
            _: u32,
            _: &'static str,
            _: usize,
        ) -> Result<Probe, ProbeError> {
            Ok(Probe)
        }
    }

    impl ser::SerializeSeq for Probe {
        type Ok = ();
        type Error = ProbeError;
        fn serialize_element<T: Serialize + ?Sized>(&mut self, v: &T) -> R {
            v.serialize(Probe)
        }
        fn end(self) -> R {
            Ok(())
        }
    }
    impl ser::SerializeTuple for Probe {
        type Ok = ();
        type Error = ProbeError;
        fn serialize_element<T: Serialize + ?Sized>(&mut self, v: &T) -> R {
            v.serialize(Probe)
        }
        fn end(self) -> R {
            Ok(())
        }
    }
    impl ser::SerializeTupleStruct for Probe {
        type Ok = ();
        type Error = ProbeError;
        fn serialize_field<T: Serialize + ?Sized>(&mut self, v: &T) -> R {
            v.serialize(Probe)
        }
        fn end(self) -> R {
            Ok(())
        }
    }
    impl ser::SerializeTupleVariant for Probe {
        type Ok = ();
        type Error = ProbeError;
        fn serialize_field<T: Serialize + ?Sized>(&mut self, v: &T) -> R {
            v.serialize(Probe)
        }
        fn end(self) -> R {
            Ok(())
        }
    }
    impl ser::SerializeMap for Probe {
        type Ok = ();
        type Error = ProbeError;
        fn serialize_key<T: Serialize + ?Sized>(&mut self, k: &T) -> R {
            k.serialize(Probe)
        }
        fn serialize_value<T: Serialize + ?Sized>(&mut self, v: &T) -> R {
            v.serialize(Probe)
        }
        fn end(self) -> R {
            Ok(())
        }
    }
    impl ser::SerializeStruct for Probe {
        type Ok = ();
        type Error = ProbeError;
        fn serialize_field<T: Serialize + ?Sized>(&mut self, _: &'static str, v: &T) -> R {
            v.serialize(Probe)
        }
        fn end(self) -> R {
            Ok(())
        }
    }
    impl ser::SerializeStructVariant for Probe {
        type Ok = ();
        type Error = ProbeError;
        fn serialize_field<T: Serialize + ?Sized>(&mut self, _: &'static str, v: &T) -> R {
            v.serialize(Probe)
        }
        fn end(self) -> R {
            Ok(())
        }
    }
}

/// Lossless wire encoding for plain float fields that are not [`Reading`]s (scores, progress metrics,
/// limits, statistics). Finite values are ordinary JSON numbers; `NaN`/`+-inf` are written as the strings
/// `"NaN"`, `"inf"`, `"-inf"` instead of `null`, so a record containing one still decodes. A `null`
/// (written by older builds) decodes as `NaN`. The encoding relies on a self-describing format.
pub(crate) mod wire_float {
    use serde::de::{self, Deserializer, Visitor};
    use serde::ser::Serializer;
    use std::fmt;

    struct F64Visitor;

    impl Visitor<'_> for F64Visitor {
        type Value = f64;
        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("a number or one of \"NaN\", \"inf\", \"-inf\"")
        }
        fn visit_f64<E: de::Error>(self, v: f64) -> Result<f64, E> {
            Ok(v)
        }
        fn visit_i64<E: de::Error>(self, v: i64) -> Result<f64, E> {
            Ok(v as f64)
        }
        fn visit_u64<E: de::Error>(self, v: u64) -> Result<f64, E> {
            Ok(v as f64)
        }
        fn visit_unit<E: de::Error>(self) -> Result<f64, E> {
            Ok(f64::NAN)
        }
        fn visit_str<E: de::Error>(self, v: &str) -> Result<f64, E> {
            match v {
                "NaN" => Ok(f64::NAN),
                "inf" => Ok(f64::INFINITY),
                "-inf" => Ok(f64::NEG_INFINITY),
                _ => Err(E::invalid_value(de::Unexpected::Str(v), &self)),
            }
        }
    }

    pub(crate) fn ser_f64<S: Serializer>(v: f64, s: S) -> Result<S::Ok, S::Error> {
        if v.is_finite() {
            s.serialize_f64(v)
        } else if v.is_nan() {
            s.serialize_str("NaN")
        } else if v > 0.0 {
            s.serialize_str("inf")
        } else {
            s.serialize_str("-inf")
        }
    }

    pub(crate) fn de_f64<'de, D: Deserializer<'de>>(d: D) -> Result<f64, D::Error> {
        d.deserialize_any(F64Visitor)
    }

    /// `f64` fields.
    pub(crate) mod float64 {
        use super::*;
        pub(crate) fn serialize<S: Serializer>(v: &f64, s: S) -> Result<S::Ok, S::Error> {
            ser_f64(*v, s)
        }
        pub(crate) fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<f64, D::Error> {
            de_f64(d)
        }
    }

    /// `f32` fields.
    pub(crate) mod float32 {
        use super::*;
        pub(crate) fn serialize<S: Serializer>(v: &f32, s: S) -> Result<S::Ok, S::Error> {
            ser_f64(f64::from(*v), s)
        }
        pub(crate) fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<f32, D::Error> {
            de_f64(d).map(|v| v as f32)
        }
    }

    /// `Option<f64>` fields (`None` stays `null`).
    pub(crate) mod opt_float64 {
        use super::*;
        use serde::{Deserialize, Serialize};

        #[derive(Serialize, Deserialize)]
        struct W(#[serde(with = "super::float64")] f64);

        pub(crate) fn serialize<S: Serializer>(v: &Option<f64>, s: S) -> Result<S::Ok, S::Error> {
            Serialize::serialize(&v.map(W), s)
        }
        pub(crate) fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Option<f64>, D::Error> {
            Ok(<Option<W> as Deserialize>::deserialize(d)?.map(|w| w.0))
        }
    }

    /// `Option<f32>` fields (`None` stays `null`).
    pub(crate) mod opt_float32 {
        use super::*;
        use serde::{Deserialize, Serialize};

        #[derive(Serialize, Deserialize)]
        struct W(#[serde(with = "super::float32")] f32);

        pub(crate) fn serialize<S: Serializer>(v: &Option<f32>, s: S) -> Result<S::Ok, S::Error> {
            Serialize::serialize(&v.map(W), s)
        }
        pub(crate) fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Option<f32>, D::Error> {
            Ok(<Option<W> as Deserialize>::deserialize(d)?.map(|w| w.0))
        }
    }

    /// `Vec<(String, f64)>` fields.
    pub(crate) mod named_floats {
        use super::*;
        use serde::{Deserialize, Serialize};

        #[derive(Serialize, Deserialize)]
        struct W(String, #[serde(with = "super::float64")] f64);

        pub(crate) fn serialize<S: Serializer>(v: &[(String, f64)], s: S) -> Result<S::Ok, S::Error> {
            let tmp: Vec<W> = v.iter().map(|(k, x)| W(k.clone(), *x)).collect();
            Serialize::serialize(&tmp, s)
        }
        pub(crate) fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<(String, f64)>, D::Error> {
            Ok(<Vec<W> as Deserialize>::deserialize(d)?.into_iter().map(|w| (w.0, w.1)).collect())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn value_and_missing_are_distinct() {
        let v = Reading::new(0.0_f64);
        let m: Reading<f64> = Reading::missing(Unavailable::NotPresent);
        assert!(v.is_value());
        assert!(m.is_unavailable());
        assert_ne!(v, m);
        assert_eq!(v.value(), Some(&0.0));
        assert_eq!(m.value(), None);
    }

    #[test]
    fn map_preserves_reason() {
        let m: Reading<u32> = Reading::missing_with(Unavailable::PermissionDenied, "/sys/x");
        let mapped = m.map(|x| x * 2);
        assert_eq!(mapped.missing_reason(), Some(&Missing::with_detail(Unavailable::PermissionDenied, "/sys/x")));
        assert_eq!(Reading::new(4_u32).map(|x| x + 1), Reading::Value(5));
    }

    #[test]
    fn finite_rejects_nan_and_inf() {
        for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let r = Reading::finite(bad);
            assert_eq!(r.missing_reason().map(|m| m.kind), Some(Unavailable::Error));
        }
        assert_eq!(Reading::finite(1.5), Reading::Value(1.5));
    }

    #[test]
    fn labels_cover_every_kind() {
        let mut labels: Vec<_> = Unavailable::ALL.iter().map(|k| k.label()).collect();
        labels.sort_unstable();
        labels.dedup();
        assert_eq!(labels.len(), Unavailable::ALL.len());
        assert_eq!(Reading::new(1).label(), "value");
        assert_eq!(Reading::<u8>::not_sampled().label(), "not sampled yet");
    }

    #[test]
    fn zip_takes_first_reason() {
        let a: Reading<u8> = Reading::missing(Unavailable::NotPresent);
        let b: Reading<u8> = Reading::missing(Unavailable::Error);
        assert_eq!(a.zip(b).missing_reason().map(|m| m.kind), Some(Unavailable::NotPresent));
        assert_eq!(Reading::new(1).zip(Reading::new(2)), Reading::Value((1, 2)));
    }

    #[test]
    fn serde_round_trip_and_unknown_kind() {
        let r: Reading<f64> = Reading::missing_with(Unavailable::ServiceAbsent, "smartctl");
        let j = serde_json::to_string(&r).unwrap();
        assert_eq!(serde_json::from_str::<Reading<f64>>(&j).unwrap(), r);
        let v: Reading<f64> = Reading::Value(2.5);
        let j = serde_json::to_string(&v).unwrap();
        assert_eq!(serde_json::from_str::<Reading<f64>>(&j).unwrap(), v);
        let future = r#"{"Unavailable":{"kind":"FromTheFuture","detail":"x"}}"#;
        let parsed: Reading<f64> = serde_json::from_str(future).unwrap();
        assert_eq!(parsed.missing_reason().map(|m| m.kind), Some(Unavailable::Unknown));
    }

    #[test]
    fn non_finite_value_serializes_as_unavailable_and_round_trips() {
        for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let batch = vec![(0_u32, Reading::Value(bad)), (1, Reading::Value(3.0))];
            let j = serde_json::to_string(&batch).unwrap();
            assert!(!j.contains("null"), "{j}");
            let back: Vec<(u32, Reading<f64>)> = serde_json::from_str(&j).unwrap();
            assert_eq!(back[0].1.missing_reason().map(|m| m.kind), Some(Unavailable::Error));
            assert_eq!(back[1].1, Reading::Value(3.0));
        }
        // Nested containers are checked too, and finite values keep the original wire format.
        let nested: Reading<Vec<f64>> = Reading::Value(vec![1.0, f64::NAN]);
        let back: Reading<Vec<f64>> = serde_json::from_str(&serde_json::to_string(&nested).unwrap()).unwrap();
        assert!(back.is_unavailable());
        assert_eq!(serde_json::to_string(&Reading::Value(1.5_f64)).unwrap(), r#"{"Value":1.5}"#);
        assert_eq!(
            serde_json::to_string(&Reading::<f64>::not_sampled()).unwrap(),
            r#"{"Unavailable":{"kind":"NotSampled","detail":""}}"#
        );
    }

    #[test]
    fn result_conversions_round_trip() {
        let ok: Reading<u8> = Ok(3).into();
        assert_eq!(ok, Reading::Value(3));
        let back: Result<u8, Missing> = ok.into();
        assert_eq!(back, Ok(3));
        let err: Reading<u8> = Err(Missing::not_present("x")).into();
        assert!(err.is_unavailable());
    }

    #[test]
    fn io_mapping() {
        use std::io::{Error, ErrorKind};
        let m = Missing::from_io(&Error::from(ErrorKind::NotFound), "/p");
        assert_eq!(m.kind, Unavailable::NotPresent);
        let m = Missing::from_io(&Error::from(ErrorKind::PermissionDenied), "/p");
        assert_eq!(m.kind, Unavailable::PermissionDenied);
        for errno in [61, 95] {
            let m = Missing::from_io(&Error::from_raw_os_error(errno), "/p");
            assert_eq!((m.kind, m.detail.as_str()), (Unavailable::Unsupported, "/p"), "errno {errno}");
        }
        let m = Missing::from_io(&Error::other("boom"), "/p");
        assert_eq!(m.kind, Unavailable::Error);
        assert!(m.detail.contains("boom") && m.detail.contains("/p"));
    }
}
