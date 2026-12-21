//! Helpers for forward-compatible decoding of persisted enums (see [`crate::Record`], [`crate::Verdict`]).

use serde_json::Value;

/// The externally-tagged variant name of `v`: the string itself for a unit variant, the only key of a
/// one-entry object otherwise.
pub(crate) fn tag_of(v: &Value) -> Option<&str> {
    match v {
        Value::String(s) => Some(s),
        Value::Object(m) if m.len() == 1 => m.keys().next().map(String::as_str),
        _ => None,
    }
}

/// `true` if `v` is tagged with one of `known`.
pub(crate) fn has_known_tag(v: &Value, known: &[&str]) -> bool {
    tag_of(v).is_some_and(|t| known.contains(&t))
}

/// Implements `Serialize`/`Deserialize` for a unit-variant enum that carries `#[serde(remote = "Self")]`
/// and a `#[serde(other)] Unknown` variant. Unlike plain `#[serde(other)]`, this also maps a value that a
/// newer version wrote with *data* (`{"Future":{"x":1}}`) to `Unknown` instead of failing the whole
/// record. Needs a self-describing encoding, like [`crate::Record`].
macro_rules! lenient_unit_enum {
    ($t:ident) => {
        impl serde::Serialize for $t {
            fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                Self::serialize(self, serializer)
            }
        }

        impl<'de> serde::Deserialize<'de> for $t {
            fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                let raw = <serde_json::Value as serde::Deserialize>::deserialize(deserializer)?;
                Ok(Self::deserialize(raw).unwrap_or(Self::Unknown))
            }
        }
    };
}
pub(crate) use lenient_unit_enum;

#[cfg(test)]
mod tests {
    use crate::{Confidence, EndReason, EventSource, EventTag, Novelty, TestKind, Unavailable, Unit};

    macro_rules! check {
        ($($t:ty),*) => {$(
            for future in [r#""FromTheFuture""#, r#"{"FromTheFuture":{"x":1}}"#, r#"{"FromTheFuture":[1,2]}"#, "7", "null"] {
                let v: $t = serde_json::from_str(future).unwrap_or_else(|e| panic!("{}: {future}: {e}", stringify!($t)));
                assert_eq!(v, <$t>::Unknown, "{} {future}", stringify!($t));
            }
            // A known name still decodes to itself and re-encodes as the bare string.
            let known = serde_json::to_string(&<$t>::Unknown).unwrap();
            assert_eq!(known, "\"Unknown\"");
        )*};
    }

    #[test]
    fn unit_enums_absorb_future_shapes() {
        check!(Unavailable, EventSource, EventTag, Confidence, Novelty, Unit, TestKind, EndReason);
        assert_eq!(serde_json::from_str::<EventTag>("\"Mce\"").unwrap(), EventTag::Mce);
        assert_eq!(
            serde_json::from_str::<EventTag>(r#"{"Future":{"x":1}}"#).unwrap(),
            EventTag::Unknown,
            "data-carrying future variant must not be a hard error"
        );
    }
}
