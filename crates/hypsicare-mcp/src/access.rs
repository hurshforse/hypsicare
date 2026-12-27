//! Turning the active grants into what the query layer may be asked.
//!
//! The analysis layer binds a [`Query`](hypsicare_analyze::Query) to one [`Scope`]. Several grants are
//! combined here as a *union*, per session:
//!
//! * any `All` grant makes everything readable under [`Scope::All`];
//! * otherwise each session gets the widest scope any grant gives it: `Session` beats `CurrentView`;
//! * several `CurrentView` grants of one session are merged **exactly** where one view can express their
//!   union ([`merge_views`]): a view that covers another one (wider-or-equal range, superset of metrics,
//!   same or looser event filter) absorbs it; views with the same filter and metrics whose ranges overlap
//!   or touch become one view over the joined range; views with the same filter and range get the union of
//!   their metrics. Anything else cannot be written as one view without widening it (a joined range with
//!   different metric lists would expose a metric outside the range it was shared for), so the newest
//!   remaining view is used and the others are listed in [`Access::unmerged_views`]. That fails closed:
//!   the user sees less, never more. `get_sharing_scope` reports it.
//!
//! Cross-session analyses (`compare_runs`) need one scope that covers both sides; see
//! [`Access::scope_for_all_of`].

use crate::grants::{Grant, Redaction};
use hypsicare_analyze::Scope;
use hypsicare_analyze::scope::ViewScope;
use hypsicare_core::SessionId;
use std::collections::{BTreeMap, BTreeSet};

/// What one grant contributes to a session.
#[derive(Debug, Clone)]
struct PerSession {
    scope: Scope,
    grants: Vec<String>,
}

/// The union of the active grants.
#[derive(Debug, Clone, Default)]
pub struct Access {
    all: Option<Vec<String>>,
    sessions: BTreeMap<SessionId, PerSession>,
    /// Grant ids whose `CurrentView` could not be merged into the view used for their session.
    unmerged: Vec<String>,
    grant_ids: Vec<String>,
    redaction: Redaction,
}

/// Identifying details are shown only if there is a grant and **every** one of `grants` says so: one grant that
/// asks for redaction redacts everything, whichever grant makes a row readable.
#[must_use]
pub fn combined_redaction<'a>(grants: impl IntoIterator<Item = &'a Grant>) -> Redaction {
    let mut grants = grants.into_iter().peekable();
    if grants.peek().is_some() && grants.all(|g| g.redaction == Redaction::Off) {
        Redaction::Off
    } else {
        Redaction::On
    }
}

fn metric_set(v: &ViewScope) -> BTreeSet<&str> {
    v.metrics.iter().map(hypsicare_core::MetricId::as_str).collect()
}

/// `true` if `a` shows everything `b` shows.
fn covers(a: &ViewScope, b: &ViewScope) -> bool {
    a.session == b.session
        && a.range.start_ms <= b.range.start_ms
        && a.range.end_ms >= b.range.end_ms
        && metric_set(b).is_subset(&metric_set(a))
        && (a.filter == b.filter || a.filter == hypsicare_analyze::scope::ViewFilter::default())
}

/// The single view equal to the union of `a` and `b`, if one exists.
#[must_use]
pub fn merge_views(a: &ViewScope, b: &ViewScope) -> Option<ViewScope> {
    if a.session != b.session {
        return None;
    }
    if covers(a, b) {
        return Some(a.clone());
    }
    if covers(b, a) {
        return Some(b.clone());
    }
    if a.filter != b.filter {
        return None;
    }
    let touching = a.range.start_ms <= b.range.end_ms && b.range.start_ms <= a.range.end_ms;
    if touching && metric_set(a) == metric_set(b) {
        let mut v = a.clone();
        v.range.start_ms = a.range.start_ms.min(b.range.start_ms);
        v.range.end_ms = a.range.end_ms.max(b.range.end_ms);
        return Some(v);
    }
    if a.range == b.range {
        let mut v = a.clone();
        let union: BTreeSet<&str> = metric_set(a).union(&metric_set(b)).copied().collect();
        v.metrics = union.into_iter().map(hypsicare_core::MetricId::new).collect();
        return Some(v);
    }
    None
}

impl Access {
    /// Combines `grants` (which must already be filtered to the active ones).
    #[must_use]
    pub fn from_grants(grants: &[&Grant]) -> Self {
        let mut a = Self { redaction: combined_redaction(grants.iter().copied()), ..Self::default() };
        // Newest first, so "the newest view wins" is a plain first-come rule.
        let mut sorted: Vec<&Grant> = grants.to_vec();
        sorted.sort_by(|x, y| y.created_ms.cmp(&x.created_ms).then_with(|| x.id.cmp(&y.id)));
        let mut by_session: BTreeMap<SessionId, Vec<&Grant>> = BTreeMap::new();
        for g in &sorted {
            a.grant_ids.push(g.id.clone());
            match &g.scope {
                Scope::All => a.all.get_or_insert_with(Vec::new).push(g.id.clone()),
                Scope::Session { id } => by_session.entry(id.clone()).or_default().push(g),
                Scope::CurrentView(v) => by_session.entry(v.session.clone()).or_default().push(g),
            }
        }
        for (id, gs) in by_session {
            let ids: Vec<String> = gs.iter().map(|g| g.id.clone()).collect();
            if gs.iter().any(|g| matches!(g.scope, Scope::Session { .. })) {
                // A whole-session grant dominates every view of the same session.
                a.sessions.insert(id.clone(), PerSession { scope: Scope::Session { id }, grants: ids });
                continue;
            }
            // Merge the views to a fixpoint; what cannot be merged is left out (newest first wins).
            let mut views: Vec<(ViewScope, Vec<String>)> = gs
                .iter()
                .filter_map(|g| match &g.scope {
                    Scope::CurrentView(v) => Some((v.clone(), vec![g.id.clone()])),
                    _ => None,
                })
                .collect();
            let mut changed = true;
            while changed {
                changed = false;
                'scan: for i in 0..views.len() {
                    for j in (i + 1)..views.len() {
                        if let Some(m) = merge_views(&views[i].0, &views[j].0) {
                            let mut grants = std::mem::take(&mut views[i].1);
                            grants.append(&mut views[j].1);
                            views[i] = (m, grants);
                            views.remove(j);
                            changed = true;
                            break 'scan;
                        }
                    }
                }
            }
            let mut it = views.into_iter();
            if let Some((v, grants)) = it.next() {
                a.sessions.insert(id, PerSession { scope: Scope::CurrentView(v), grants });
            }
            for (_, left) in it {
                a.unmerged.extend(left);
            }
        }
        a
    }

    /// `true` if no grant is active.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.grant_ids.is_empty()
    }

    /// `true` if an `All` grant is active.
    #[must_use]
    pub fn is_all(&self) -> bool {
        self.all.is_some()
    }

    /// Whether results are redacted under these grants ([`combined_redaction`]).
    #[must_use]
    pub fn redaction(&self) -> Redaction {
        self.redaction
    }

    /// Ids of every active grant (newest first).
    #[must_use]
    pub fn grant_ids(&self) -> &[String] {
        &self.grant_ids
    }

    /// Grants whose view could not be merged into the one used for its session.
    #[must_use]
    pub fn unmerged_views(&self) -> &[String] {
        &self.unmerged
    }

    /// The scope under which `session` may be read, if any grant allows it.
    #[must_use]
    pub fn scope_for(&self, session: &SessionId) -> Option<Scope> {
        if self.all.is_some() {
            return Some(Scope::All);
        }
        self.sessions.get(session).map(|p| p.scope.clone())
    }

    /// Ids of the grants that make `session` readable.
    #[must_use]
    pub fn grants_for(&self, session: &SessionId) -> Vec<String> {
        match (&self.all, self.sessions.get(session)) {
            (Some(all), _) => all.clone(),
            (None, Some(p)) => p.grants.clone(),
            (None, None) => Vec::new(),
        }
    }

    /// One scope per distinct query needed to cover everything shared: `[All]`, or one per session.
    #[must_use]
    pub fn scopes(&self) -> Vec<Scope> {
        if self.all.is_some() {
            return vec![Scope::All];
        }
        self.sessions.values().map(|p| p.scope.clone()).collect()
    }

    /// The sessions named by single-session grants (empty when `All` is active).
    #[must_use]
    pub fn named_sessions(&self) -> Vec<SessionId> {
        self.sessions.keys().cloned().collect()
    }

    /// A scope that allows reading **every** one of `sessions`, if one exists: `All`; the scope of the
    /// session when they are one and the same; or, for different sessions that are each granted as a
    /// whole (`Session` scope, never a view), `All` as a *carrier*: the cross-session analysis
    /// (`compare_runs`) reads only the sessions it is asked about, which `tests/authz.rs` checks with a third,
    /// ungranted session. A view of any side has no such scope (its clipping could not be applied to both
    /// sides at once), so a comparison across a view is refused.
    #[must_use]
    pub fn scope_for_all_of(&self, sessions: &[&SessionId]) -> Option<Scope> {
        if self.all.is_some() {
            return Some(Scope::All);
        }
        let first = sessions.first()?;
        if sessions.iter().all(|s| s == first) {
            return self.scope_for(first);
        }
        sessions.iter().all(|s| matches!(self.scope_for(s), Some(Scope::Session { .. }))).then_some(Scope::All)
    }

    /// A digest of everything that determines what may be shown. Pagination cursors are bound to it, so a
    /// cursor issued under wider grants is refused under narrower ones.
    #[must_use]
    pub fn fingerprint(&self) -> u64 {
        let mut h = Fnv::new();
        if self.all.is_some() {
            h.write(b"all");
        }
        // A filtered cursor is a position among matches of the text as shown.
        if self.redaction == Redaction::Off {
            h.write(b"unredacted");
        }
        for (id, p) in &self.sessions {
            h.write(id.as_str().as_bytes());
            h.write(&p.scope.fingerprint().to_le_bytes());
        }
        h.finish()
    }

    /// Grant ids joined for audit lines.
    #[must_use]
    pub fn describe_grants(&self) -> Vec<String> {
        self.grant_ids.clone()
    }
}

/// `true` if every grant in `used` is still among the `active` ones: revoking or expiring a grant takes effect
/// on a call that is already running (it returns nothing instead of data the grant no longer covers).
#[must_use]
pub fn grants_still_active(used: &[String], active: &[String]) -> bool {
    used.iter().all(|g| active.contains(g))
}

/// FNV-1a 64 (a consistency digest, not a security primitive: cursors never authorise anything).
#[derive(Debug, Clone, Copy)]
pub(crate) struct Fnv(u64);

impl Fnv {
    pub(crate) fn new() -> Self {
        Self(0xcbf2_9ce4_8422_2325)
    }
    pub(crate) fn write(&mut self, bytes: &[u8]) {
        for b in bytes {
            self.0 ^= u64::from(*b);
            self.0 = self.0.wrapping_mul(0x0000_0100_0000_01b3);
        }
        // Separator so ("ab","c") and ("a","bc") differ.
        self.0 ^= 0xff;
        self.0 = self.0.wrapping_mul(0x0000_0100_0000_01b3);
    }
    pub(crate) fn finish(self) -> u64 {
        self.0
    }
}
