//! Pagination cursors of the event search.

use super::types::EventCursor;
use crate::error::{AnalyzeError, Result};
use crate::scope::{Scope, fnv1a};
use hypsicare_core::{EventFilter, SessionId};
use hypsicare_store::{Order, RecordPos};

/// Digest of everything that must stay the same between pages of one search.
pub(crate) fn query_digest(scope: &Scope, session: &SessionId, filter: &EventFilter, order: Order) -> u64 {
    let text = serde_json::to_string(&(scope.fingerprint(), session, filter, order)).unwrap_or_default();
    fnv1a(text.as_bytes())
}

/// Encodes a position as a cursor bound to `digest`.
pub(crate) fn encode(session: &SessionId, pos: RecordPos, digest: u64) -> EventCursor {
    EventCursor(format!("ev1.{}.{}.{}.{digest:016x}", session.as_str(), pos.segment, pos.offset))
}

/// Decodes and checks a cursor. Everything in it is untrusted: the session must be the one searched and the
/// digest must match this query; the position itself is validated by the store.
pub(crate) fn decode(cursor: &EventCursor, session: &SessionId, digest: u64) -> Result<RecordPos> {
    let bad = |why: &str| AnalyzeError::InvalidCursor(why.to_string());
    let text = cursor.as_str();
    if text.len() > 200 {
        return Err(bad("too long"));
    }
    let parts: Vec<&str> = text.split('.').collect();
    let [tag, sid, seg, off, fp] = parts.as_slice() else { return Err(bad("malformed")) };
    if *tag != "ev1" {
        return Err(bad("unknown cursor version"));
    }
    if *sid != session.as_str() {
        return Err(bad("cursor was issued for another session"));
    }
    if fp.len() != 16 || u64::from_str_radix(fp, 16).map_err(|_| bad("malformed"))? != digest {
        return Err(bad("cursor was issued for a different query or scope"));
    }
    let segment: u32 = seg.parse().map_err(|_| bad("malformed"))?;
    let offset: u64 = off.parse().map_err(|_| bad("malformed"))?;
    Ok(RecordPos { segment, offset })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sid() -> SessionId {
        SessionId::new(1_700_000_000_000, 7)
    }

    #[test]
    fn roundtrip_and_rejections() {
        let pos = RecordPos { segment: 3, offset: 4096 };
        let c = encode(&sid(), pos, 0xdead_beef);
        assert_eq!(decode(&c, &sid(), 0xdead_beef).unwrap(), pos);
        assert!(decode(&c, &sid(), 1).is_err());
        assert!(decode(&c, &SessionId::new(1_700_000_001_000, 8), 0xdead_beef).is_err());
        for junk in ["", "ev1", "ev1....", "ev2.a.1.2.0000000000000000", "ev1.x.y.z.w", "\u{0}", &"a.".repeat(500)] {
            assert!(decode(&EventCursor(junk.into()), &sid(), 0).is_err(), "{junk:?}");
        }
        let neg = format!("ev1.{}.-1.5.{:016x}", sid(), 0xdead_beef_u64);
        assert!(decode(&EventCursor(neg), &sid(), 0xdead_beef).is_err());
    }
}
