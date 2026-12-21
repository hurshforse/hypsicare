//! [`FakeServiceManager`]: an in-memory [`ServiceManager`] for tests of code that lists or controls
//! services (GUI view models, the recorder). It never touches the system; `execute` only records the
//! action it was given and reports the configured outcome.

use super::systemd::plan_systemctl;
use super::{
    ActionOutcome, InitSystem, ResourceUse, RestartHistory, ServiceAction, ServiceError, ServiceManager,
    ServiceRequest, ServiceScope, ServiceUnit, UnitDetails,
};
use hypsicare_core::{CancelToken, Event, Missing, Reading};
use parking_lot::Mutex;
use std::collections::HashMap;

/// In-memory service manager. Build it with the `with_*` methods; inspect what a caller asked it to run
/// with [`FakeServiceManager::executed`].
#[derive(Debug, Default)]
pub struct FakeServiceManager {
    units: Vec<ServiceUnit>,
    details: HashMap<(ServiceScope, String), UnitDetails>,
    history: HashMap<(ServiceScope, String), RestartHistory>,
    logs: HashMap<(ServiceScope, String), Vec<Event>>,
    list_error: Option<Missing>,
    outcome: Option<ActionOutcome>,
    executed: Mutex<Vec<ServiceAction>>,
}

impl FakeServiceManager {
    /// An empty manager that lists no units.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds a unit to the listing.
    #[must_use]
    pub fn with_unit(mut self, unit: ServiceUnit) -> Self {
        self.units.push(unit);
        self
    }

    /// Adds details for a unit (keyed by the unit's scope and name).
    #[must_use]
    pub fn with_details(mut self, d: UnitDetails) -> Self {
        self.details.insert((d.unit.scope, d.unit.name.clone()), d);
        self
    }

    /// Adds restart history for a unit.
    #[must_use]
    pub fn with_history(mut self, scope: ServiceScope, name: &str, h: RestartHistory) -> Self {
        self.history.insert((scope, name.to_string()), h);
        self
    }

    /// Adds related log events for a unit.
    #[must_use]
    pub fn with_logs(mut self, scope: ServiceScope, name: &str, events: Vec<Event>) -> Self {
        self.logs.insert((scope, name.to_string()), events);
        self
    }

    /// Makes every listing fail with this reason.
    #[must_use]
    pub fn with_list_error(mut self, m: Missing) -> Self {
        self.list_error = Some(m);
        self
    }

    /// Outcome `execute` reports (default: success, exit code 0).
    #[must_use]
    pub fn with_outcome(mut self, o: ActionOutcome) -> Self {
        self.outcome = Some(o);
        self
    }

    /// Actions passed to `execute`, in order.
    #[must_use]
    pub fn executed(&self) -> Vec<ServiceAction> {
        self.executed.lock().clone()
    }
}

impl ServiceManager for FakeServiceManager {
    fn init_system(&self) -> InitSystem {
        InitSystem::Systemd
    }

    fn list_units(&self, scope: ServiceScope) -> Reading<Vec<ServiceUnit>> {
        if let Some(m) = &self.list_error {
            return Reading::Unavailable(m.clone());
        }
        Reading::Value(self.units.iter().filter(|u| u.scope == scope).cloned().collect())
    }

    fn unit_details(&self, scope: ServiceScope, name: &str) -> Reading<UnitDetails> {
        match self.details.get(&(scope, name.to_string())) {
            Some(d) => Reading::Value(d.clone()),
            None => Reading::Unavailable(Missing::not_present(format!("unit {name}"))),
        }
    }

    fn resource_use(&self, scope: ServiceScope, names: &[String]) -> Reading<Vec<(String, ResourceUse)>> {
        Reading::Value(
            names
                .iter()
                .filter_map(|n| self.details.get(&(scope, n.clone())).map(|d| (n.clone(), d.resources.clone())))
                .collect(),
        )
    }

    fn restart_history(
        &self,
        scope: ServiceScope,
        name: &str,
        _limit: usize,
        _cancel: &CancelToken,
    ) -> Reading<RestartHistory> {
        match self.history.get(&(scope, name.to_string())) {
            Some(h) => Reading::Value(h.clone()),
            None => Reading::Unavailable(Missing::not_present(format!("restart history of {name}"))),
        }
    }

    fn related_logs(
        &self,
        scope: ServiceScope,
        name: &str,
        limit: usize,
        _cancel: &CancelToken,
    ) -> Reading<Vec<Event>> {
        match self.logs.get(&(scope, name.to_string())) {
            Some(v) => Reading::Value(v.iter().rev().take(limit).rev().cloned().collect()),
            None => Reading::Unavailable(Missing::not_present(format!("logs of {name}"))),
        }
    }

    fn plan(&self, request: &ServiceRequest) -> Result<ServiceAction, ServiceError> {
        plan_systemctl(request)
    }

    fn execute(&self, action: &ServiceAction, _cancel: &CancelToken) -> Result<ActionOutcome, ServiceError> {
        if self.plan(&action.request)? != *action {
            return Err(ServiceError::ActionMismatch);
        }
        self.executed.lock().push(action.clone());
        Ok(self.outcome.clone().unwrap_or(ActionOutcome {
            success: true,
            exit_code: Some(0),
            message: String::new(),
            failure: None,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::{ActiveState, LoadState, ServiceOp, StartupState};

    fn unit(name: &str, scope: ServiceScope, active: ActiveState) -> ServiceUnit {
        ServiceUnit {
            name: name.into(),
            scope,
            unit_type: "service".into(),
            description: "d".into(),
            load: Reading::Value(LoadState::Loaded),
            active: Reading::Value(active),
            sub: Reading::Value("x".into()),
            startup: Reading::Value(StartupState::Enabled),
        }
    }

    #[test]
    fn lists_by_scope_and_filters_failed() {
        let m = FakeServiceManager::new()
            .with_unit(unit("a.service", ServiceScope::System, ActiveState::Active))
            .with_unit(unit("b.service", ServiceScope::System, ActiveState::Failed))
            .with_unit(unit("c.service", ServiceScope::User, ActiveState::Failed));
        assert_eq!(m.list_units(ServiceScope::System).value().unwrap().len(), 2);
        let f = m.failed_units(ServiceScope::System).into_value().unwrap();
        assert_eq!(f.len(), 1);
        assert_eq!(f[0].name, "b.service");
        assert!(m.unit_details(ServiceScope::System, "a.service").is_unavailable());
        let m = FakeServiceManager::new().with_list_error(Missing::service_absent("systemctl"));
        assert!(m.list_units(ServiceScope::User).is_unavailable());
    }

    #[test]
    fn execute_records_only_valid_planned_actions() {
        let m = FakeServiceManager::new();
        let req = ServiceRequest {
            scope: ServiceScope::System,
            unit: "foo.service".into(),
            op: ServiceOp::Restart,
            now: false,
        };
        let action = m.plan(&req).unwrap();
        assert_eq!(action.proposed.argv, ["systemctl", "restart", "--", "foo.service"]);
        assert!(m.execute(&action, &CancelToken::new()).unwrap().success);
        assert_eq!(m.executed().len(), 1);
        let mut tampered = action;
        tampered.proposed.argv.push("evil".into());
        assert_eq!(m.execute(&tampered, &CancelToken::new()), Err(ServiceError::ActionMismatch));
        assert_eq!(m.executed().len(), 1);
        let bad = ServiceRequest { unit: "../x; reboot".into(), ..req };
        assert!(matches!(m.plan(&bad), Err(ServiceError::InvalidUnitName(_))));
    }
}
