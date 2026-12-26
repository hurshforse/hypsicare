//! Service-change tracking: polls the service manager and records every state transition as
//! `Record::ServiceChange`.

use crate::clock::Clock;
use crate::live::Emitter;
use crate::writer::recorder_event;
use hypsicare_core::{CancelToken, Reading, Record, Severity};
use hypsicare_sysmgmt::services::{ServiceManager, ServiceScope, ServiceUnit};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

/// Most individual changes recorded per poll; the rest are summarised (a boot or a mass restart).
const MAX_CHANGES_PER_POLL: usize = 200;

/// `active/running`, `failed/failed`, or a marker for a state that cannot be read.
fn state_of(u: &ServiceUnit) -> String {
    let active = match &u.active {
        Reading::Value(a) => format!("{a:?}").to_ascii_lowercase(),
        Reading::Unavailable(m) => format!("unknown({})", m.kind.label()),
    };
    let sub = match &u.sub {
        Reading::Value(s) => s.clone(),
        Reading::Unavailable(_) => "unknown".into(),
    };
    format!("{active}/{sub}")
}

/// Differences between two observations of the unit table.
#[must_use]
pub fn diff_states(prev: &BTreeMap<String, String>, now: &BTreeMap<String, String>) -> Vec<(String, String, String)> {
    let mut out = Vec::new();
    for (name, to) in now {
        match prev.get(name) {
            Some(from) if from == to => {}
            Some(from) => out.push((name.clone(), from.clone(), to.clone())),
            None => out.push((name.clone(), "absent".into(), to.clone())),
        }
    }
    for (name, from) in prev {
        if !now.contains_key(name) {
            out.push((name.clone(), from.clone(), "absent".into()));
        }
    }
    out
}

fn snapshot(units: &[ServiceUnit]) -> BTreeMap<String, String> {
    units.iter().map(|u| (u.name.clone(), state_of(u))).collect()
}

/// Thread body. The first successful poll only establishes the baseline.
pub(crate) fn run_service_tracker(
    mgr: &Arc<dyn ServiceManager>,
    emitter: &Emitter,
    cancel: &CancelToken,
    poll: Duration,
    clock: &Arc<dyn Clock>,
) {
    let mut prev: Option<BTreeMap<String, String>> = None;
    let mut announced = false;
    loop {
        if cancel.is_cancelled() {
            return;
        }
        match mgr.list_units(ServiceScope::System) {
            Reading::Value(units) => {
                announced = false;
                let now = snapshot(&units);
                if let Some(p) = &prev {
                    let changes = diff_states(p, &now);
                    let total = changes.len();
                    let ts = clock.read().ts;
                    for (unit, from, to) in changes.into_iter().take(MAX_CHANGES_PER_POLL) {
                        if !emitter.record(Record::ServiceChange { ts, unit, from, to }) {
                            return;
                        }
                    }
                    if total > MAX_CHANGES_PER_POLL {
                        let e = recorder_event(
                            ts,
                            Severity::Notice,
                            format!(
                                "{} in one poll not recorded individually (limit {MAX_CHANGES_PER_POLL} per poll)",
                                crate::counted(
                                    total - MAX_CHANGES_PER_POLL,
                                    "further service state change was",
                                    "further service state changes were"
                                )
                            ),
                            "services:overflow",
                        );
                        emitter.record(Record::Event(e));
                    }
                }
                prev = Some(now);
            }
            Reading::Unavailable(m) => {
                if !announced {
                    announced = true;
                    emitter.live().note(format!("service tracking unavailable: {m}"));
                    let e = recorder_event(
                        clock.read().ts,
                        Severity::Notice,
                        format!(
                            "service state tracking is unavailable ({m}): service changes are missing from the recording"
                        ),
                        "services:unavailable",
                    );
                    emitter.record(Record::Event(e));
                }
            }
        }
        if cancel.sleep(poll) {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn m(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs.iter().map(|(a, b)| ((*a).to_string(), (*b).to_string())).collect()
    }

    #[test]
    fn diff_finds_changes_additions_and_removals() {
        let a = m(&[("a.service", "active/running"), ("b.service", "active/running"), ("c.service", "inactive/dead")]);
        let b = m(&[("a.service", "active/running"), ("b.service", "failed/failed"), ("d.service", "active/running")]);
        let d = diff_states(&a, &b);
        assert!(d.contains(&("b.service".into(), "active/running".into(), "failed/failed".into())));
        assert!(d.contains(&("d.service".into(), "absent".into(), "active/running".into())));
        assert!(d.contains(&("c.service".into(), "inactive/dead".into(), "absent".into())));
        assert_eq!(d.len(), 3);
        assert!(diff_states(&a, &a).is_empty());
    }
}
