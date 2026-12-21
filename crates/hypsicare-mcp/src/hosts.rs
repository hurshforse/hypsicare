//! Which hostnames this machine had when each session was recorded.
//!
//! A hostname such as `oldname-box` cannot be recognised by its shape, so the redactor must be told. The
//! [`HostBook`] reads the `SessionStart` records of sessions (every session, not only the newest ones) and
//! remembers the names per session:
//!
//! * a session that is no longer written is read once and cached for good;
//! * a session that is still being written is read again after [`ACTIVE_REREAD_MS`];
//! * the listing sweep over all sessions runs at most every [`SWEEP_INTERVAL_MS`], and
//!   [`HostBook::ensure`] reads one named session at once, so a session that was created a moment ago is
//!   known before its text is returned;
//! * **fail closed:** a session whose `SessionStart` cannot be read (or holds no hostname record at all)
//!   is *unredactable*: calls that would return its text are refused ([`HostBook::ensure`] fails).
//!
//! The same read also collects the **serial numbers, WWIDs and Wi-Fi names** that the session's inventory
//! snapshots hold (`hypsicare_core::RedactionContext::from_inventory_json`), so that a drive serial in a log
//! line (`/org/freedesktop/UDisks2/drives/<model>_<serial>`) is redacted as the value it is, with the same
//! placeholder as the inventory's `serial` field. An inventory that cannot be read does not make the session
//! unredactable (the pattern rules still apply), it only means those literals are not known.
//!
//! The names are used only as redaction literals; they are never returned to a client.

use hypsicare_core::{CancelToken, Reading, RedactionContext, SessionId};
use hypsicare_store::Store;
use parking_lot::Mutex;
use std::collections::{BTreeSet, HashMap};

/// A session that is still being written is read again after this long.
pub const ACTIVE_REREAD_MS: i64 = 30_000;
/// Most serial numbers and Wi-Fi names remembered per session.
const MAX_IDENTS: usize = 512;
/// The sweep over all sessions runs at most this often.
pub const SWEEP_INTERVAL_MS: i64 = 5_000;

/// Why a session cannot be used.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostError {
    /// The identity record of the session cannot be read, so its text cannot be redacted safely.
    Unredactable,
    /// The call was cancelled or ran out of time while reading.
    Cancelled,
}

#[derive(Debug, Clone)]
struct Entry {
    hosts: BTreeSet<String>,
    /// Serial numbers and Wi-Fi names from the session's inventory snapshots.
    idents: BTreeSet<(bool, String)>,
    readable: bool,
    active: bool,
    read_ms: i64,
}

#[derive(Debug, Default)]
struct State {
    sessions: HashMap<SessionId, Entry>,
    last_sweep_ms: Option<i64>,
    /// Bumped whenever a name is added, so connections know when to feed their shield.
    version: u64,
}

/// The hostnames of all sessions seen so far.
#[derive(Debug, Default)]
pub struct HostBook {
    state: Mutex<State>,
}

impl HostBook {
    /// An empty book.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Every hostname known, and the version of the set (changes when it grows).
    #[must_use]
    pub fn snapshot(&self) -> (BTreeSet<String>, u64) {
        let (hosts, _, version) = self.snapshot_all();
        (hosts, version)
    }

    /// Hostnames, the serial numbers and Wi-Fi names of the inventories (as redaction literals; `hostnames`
    /// is empty, those are in the first element), and the version of the sets.
    #[must_use]
    pub fn snapshot_all(&self) -> (BTreeSet<String>, RedactionContext, u64) {
        let st = self.state.lock();
        let hosts = st.sessions.values().flat_map(|e| e.hosts.iter().cloned()).collect();
        let mut ctx = RedactionContext::new();
        let idents: BTreeSet<&(bool, String)> = st.sessions.values().flat_map(|e| e.idents.iter()).collect();
        for (is_ssid, v) in idents.into_iter().take(MAX_IDENTS * 2) {
            if *is_ssid {
                ctx.ssids.push(v.clone());
            } else {
                ctx.serials.push(v.clone());
            }
        }
        (hosts, ctx, st.version)
    }

    /// `Ok(None)`: no such session (nothing to learn, nothing cached).
    fn read(store: &Store, id: &SessionId, cancel: &CancelToken, now_ms: i64) -> Result<Option<Entry>, HostError> {
        let reader = match store.open_session_with(id, cancel) {
            Ok(r) => r,
            Err(hypsicare_store::StoreError::Cancelled(_)) => return Err(HostError::Cancelled),
            Err(hypsicare_store::StoreError::NotFound(_)) => return Ok(None),
            Err(_) => {
                return Ok(Some(Entry {
                    hosts: BTreeSet::new(),
                    idents: BTreeSet::new(),
                    readable: false,
                    active: false,
                    read_ms: now_ms,
                }));
            }
        };
        let active = reader.info().writer_active;
        let starts = match reader.session_starts(cancel) {
            Ok(s) => s,
            Err(hypsicare_store::StoreError::Cancelled(_)) => return Err(HostError::Cancelled),
            Err(_) => {
                return Ok(Some(Entry {
                    hosts: BTreeSet::new(),
                    idents: BTreeSet::new(),
                    readable: false,
                    active,
                    read_ms: now_ms,
                }));
            }
        };
        let mut hosts = BTreeSet::new();
        for s in &starts {
            if let Reading::Value(h) = &s.host.hostname
                && !h.trim().is_empty()
            {
                hosts.insert(h.trim().to_string());
            }
        }
        let idents = match reader.inventories(cancel) {
            Ok(list) => {
                let mut set = BTreeSet::new();
                for inv in &list {
                    let c = RedactionContext::from_inventory_json(&inv.snapshot.json);
                    set.extend(c.serials.into_iter().map(|v| (false, v)));
                    set.extend(c.ssids.into_iter().map(|v| (true, v)));
                    if set.len() >= MAX_IDENTS {
                        break;
                    }
                }
                set
            }
            Err(hypsicare_store::StoreError::Cancelled(_)) => return Err(HostError::Cancelled),
            Err(_) => BTreeSet::new(),
        };
        // No identity record at all: nothing says what to redact.
        Ok(Some(Entry { hosts, idents, readable: !starts.is_empty(), active, read_ms: now_ms }))
    }

    fn fresh(e: &Entry, now_ms: i64) -> bool {
        !e.active || now_ms.saturating_sub(e.read_ms) < ACTIVE_REREAD_MS
    }

    fn store_entry(&self, id: &SessionId, entry: Entry) -> bool {
        let mut st = self.state.lock();
        let grew = st
            .sessions
            .get(id)
            .is_none_or(|old| !entry.hosts.is_subset(&old.hosts) || !entry.idents.is_subset(&old.idents));
        if grew {
            st.version += 1;
        }
        st.sessions.insert(id.clone(), entry.clone());
        entry.readable
    }

    /// Makes sure the hostnames of session `id` are known.
    ///
    /// # Errors
    /// [`HostError::Unredactable`] if the session's identity record cannot be read; [`HostError::Cancelled`].
    pub fn ensure(&self, store: &Store, id: &SessionId, now_ms: i64, cancel: &CancelToken) -> Result<(), HostError> {
        let cached = self.state.lock().sessions.get(id).cloned();
        if let Some(e) = &cached
            && Self::fresh(e, now_ms)
        {
            return if e.readable { Ok(()) } else { Err(HostError::Unredactable) };
        }
        match Self::read(store, id, cancel, now_ms)? {
            // Unknown session: the query layer answers with the uniform "not shared" refusal.
            None => Ok(()),
            Some(entry) => {
                if self.store_entry(id, entry) {
                    Ok(())
                } else {
                    Err(HostError::Unredactable)
                }
            }
        }
    }

    /// Reads every session that is not known yet (throttled). Sessions that cannot be read are recorded as
    /// unredactable; they are not an error here.
    ///
    /// # Errors
    /// [`HostError::Cancelled`].
    pub fn sweep(&self, store: &Store, now_ms: i64, cancel: &CancelToken) -> Result<(), HostError> {
        {
            let mut st = self.state.lock();
            if st.last_sweep_ms.is_some_and(|t| now_ms.saturating_sub(t) < SWEEP_INTERVAL_MS) {
                return Ok(());
            }
            st.last_sweep_ms = Some(now_ms);
        }
        let infos = match store.list_sessions_with(cancel) {
            Ok(i) => i,
            Err(hypsicare_store::StoreError::Cancelled(_)) => {
                self.state.lock().last_sweep_ms = None;
                return Err(HostError::Cancelled);
            }
            Err(_) => return Ok(()),
        };
        for info in infos {
            let cached = self.state.lock().sessions.get(&info.id).cloned();
            if cached.as_ref().is_some_and(|e| Self::fresh(e, now_ms)) {
                continue;
            }
            match Self::read(store, &info.id, cancel, now_ms) {
                Ok(e) => {
                    if let Some(e) = e {
                        self.store_entry(&info.id, e);
                    }
                }
                Err(e) => {
                    self.state.lock().last_sweep_ms = None;
                    return Err(e);
                }
            }
        }
        Ok(())
    }

    /// `true` if the session is known and its identity record could not be read.
    #[must_use]
    pub fn is_unredactable(&self, id: &SessionId) -> bool {
        self.state.lock().sessions.get(id).is_some_and(|e| !e.readable)
    }
}
