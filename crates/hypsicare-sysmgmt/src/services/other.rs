//! Non-systemd init systems (read-only, best effort) and init detection.

use super::{
    ActionOutcome, ActiveState, InitSystem, LoadState, ResourceUse, RestartHistory, ServiceAction, ServiceError,
    ServiceManager, ServiceRequest, ServiceScope, ServiceUnit, StartupState, SystemdManager, UnitDetails,
};
use hypsicare_core::{CancelToken, CommandRunner, CommandSpec, Event, Missing, Reading, SysRoot, Unavailable};
use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

/// Detects the running init system from marker paths (`/run/systemd/system` is the same test as
/// `sd_booted()`).
#[must_use]
pub fn detect_init_system(root: &SysRoot) -> InitSystem {
    if root.is_dir("/run/systemd/system") {
        InitSystem::Systemd
    } else if root.is_dir("/run/openrc") || root.exists("/sbin/openrc-run") || root.exists("/usr/sbin/openrc-run") {
        InitSystem::OpenRc
    } else if root.is_dir("/run/runit") || root.is_dir("/etc/runit") || root.is_dir("/var/service") {
        InitSystem::Runit
    } else if root.is_dir("/run/s6") || root.is_dir("/run/s6-rc") || root.is_dir("/etc/s6") || root.is_dir("/etc/s6-rc")
    {
        InitSystem::S6
    } else {
        InitSystem::Unknown
    }
}

/// Picks the manager for this machine.
#[must_use]
pub fn service_manager_for(root: &SysRoot, runner: Arc<dyn CommandRunner>) -> Box<dyn ServiceManager> {
    match detect_init_system(root) {
        InitSystem::Systemd => Box::new(SystemdManager::new(runner)),
        init @ (InitSystem::OpenRc | InitSystem::Runit | InitSystem::S6) => {
            Box::new(OtherInitManager::new(root, init, runner))
        }
        InitSystem::Unknown => Box::new(UnsupportedManager::new(
            "no supported init system was detected (systemd, OpenRC, runit and s6 are recognised)",
        )),
    }
}

/// Read-only listing for OpenRC, runit and s6. Everything that needs the init's own tooling and cannot be
/// read from the filesystem is reported as unavailable with the reason.
pub struct OtherInitManager {
    root: SysRoot,
    init: InitSystem,
    runner: Arc<dyn CommandRunner>,
}

impl std::fmt::Debug for OtherInitManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OtherInitManager").field("init", &self.init).finish_non_exhaustive()
    }
}

fn plain_name(n: &str) -> bool {
    !n.is_empty()
        && n.len() <= 128
        && !n.starts_with(['-', '.'])
        && n.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b'@' | b'+'))
}

impl OtherInitManager {
    /// A manager for `init` (must be OpenRC, runit or s6).
    #[must_use]
    pub fn new(root: &SysRoot, init: InitSystem, runner: Arc<dyn CommandRunner>) -> Self {
        Self { root: root.clone(), init, runner }
    }

    fn unit(
        &self,
        name: &str,
        active: Reading<ActiveState>,
        sub: Reading<String>,
        startup: Reading<StartupState>,
    ) -> ServiceUnit {
        ServiceUnit {
            name: name.to_string(),
            scope: ServiceScope::System,
            unit_type: "service".into(),
            description: String::new(),
            load: Reading::Value(LoadState::Loaded),
            active,
            sub,
            startup,
        }
    }

    fn list_openrc(&self) -> Reading<Vec<ServiceUnit>> {
        let services = match self.root.list_dir("/etc/init.d") {
            Reading::Value(v) => v,
            Reading::Unavailable(m) => return Reading::Unavailable(m),
        };
        let mut enabled: BTreeSet<String> = BTreeSet::new();
        if let Reading::Value(levels) = self.root.list_dir("/etc/runlevels") {
            for lvl in levels.iter().filter(|l| plain_name(l)) {
                if let Reading::Value(names) = self.root.list_dir(format!("/etc/runlevels/{lvl}")) {
                    enabled.extend(names);
                }
            }
        }
        let state_dir = |d: &str, n: &str| self.root.exists(format!("/run/openrc/{d}/{n}"));
        let have_state = self.root.is_dir("/run/openrc");
        Reading::Value(
            services
                .into_iter()
                .filter(|n| plain_name(n))
                .map(|n| {
                    let (active, sub) = if !have_state {
                        (
                            Reading::missing_with(
                                Unavailable::NotPresent,
                                "/run/openrc is missing: OpenRC is not running",
                            ),
                            Reading::missing_with(Unavailable::NotPresent, "OpenRC is not running"),
                        )
                    } else if state_dir("failed", &n) {
                        (Reading::Value(ActiveState::Failed), Reading::Value("crashed".into()))
                    } else if state_dir("starting", &n) {
                        (Reading::Value(ActiveState::Activating), Reading::Value("starting".into()))
                    } else if state_dir("stopping", &n) {
                        (Reading::Value(ActiveState::Deactivating), Reading::Value("stopping".into()))
                    } else if state_dir("started", &n) {
                        (Reading::Value(ActiveState::Active), Reading::Value("started".into()))
                    } else if state_dir("inactive", &n) {
                        (Reading::Value(ActiveState::Inactive), Reading::Value("inactive".into()))
                    } else {
                        (Reading::Value(ActiveState::Inactive), Reading::Value("stopped".into()))
                    };
                    let startup = Reading::Value(if enabled.contains(&n) {
                        StartupState::Enabled
                    } else {
                        StartupState::Disabled
                    });
                    self.unit(&n, active, sub, startup)
                })
                .collect(),
        )
    }

    fn list_runit(&self) -> Reading<Vec<ServiceUnit>> {
        let defs = self.root.list_dir("/etc/sv");
        let enabled_dir = ["/var/service", "/etc/service", "/service"].into_iter().find(|d| self.root.is_dir(d));
        let enabled: BTreeSet<String> =
            enabled_dir.and_then(|d| self.root.list_dir(d).into_value()).unwrap_or_default().into_iter().collect();
        let all: BTreeSet<String> = match (&defs, enabled.is_empty()) {
            (Reading::Unavailable(m), true) => return Reading::Unavailable(m.clone()),
            (d, _) => d.value().cloned().unwrap_or_default().into_iter().chain(enabled.iter().cloned()).collect(),
        };
        Reading::Value(
            all.into_iter()
                .filter(|n| plain_name(n))
                .map(|n| {
                    let is_enabled = enabled.contains(&n);
                    let (active, sub) = if let (true, Some(dir)) = (is_enabled, enabled_dir) {
                        match self.root.read_trimmed(format!("{dir}/{n}/supervise/stat")) {
                            Reading::Value(s) if s == "run" => {
                                (Reading::Value(ActiveState::Active), Reading::Value("run".into()))
                            }
                            Reading::Value(s) if s == "down" => {
                                (Reading::Value(ActiveState::Inactive), Reading::Value("down".into()))
                            }
                            Reading::Value(s) if s == "finish" => {
                                (Reading::Value(ActiveState::Deactivating), Reading::Value("finish".into()))
                            }
                            Reading::Value(s) => (
                                Reading::missing_with(Unavailable::Error, "unrecognised supervise/stat"),
                                Reading::Value(s.chars().take(20).collect()),
                            ),
                            Reading::Unavailable(m) => (Reading::Unavailable(m.clone()), Reading::Unavailable(m)),
                        }
                    } else {
                        (Reading::Value(ActiveState::Inactive), Reading::Value("not enabled".into()))
                    };
                    let startup =
                        Reading::Value(if is_enabled { StartupState::Enabled } else { StartupState::Disabled });
                    self.unit(&n, active, sub, startup)
                })
                .collect(),
        )
    }

    fn list_s6(&self) -> Reading<Vec<ServiceUnit>> {
        let dir = ["/run/service", "/service", "/run/s6/services", "/run/s6-rc/servicedirs", "/etc/s6/service"]
            .into_iter()
            .find(|d| self.root.is_dir(d));
        let Some(dir) = dir else {
            return Reading::missing_with(Unavailable::NotPresent, "no s6 scan directory found");
        };
        let names = match self.root.list_dir(dir) {
            Reading::Value(v) => v,
            Reading::Unavailable(m) => return Reading::Unavailable(m),
        };
        Reading::Value(
            names
                .into_iter()
                .filter(|n| plain_name(n) && !n.starts_with(".s6"))
                .map(|n| {
                    let spec = CommandSpec::new("s6-svstat", [format!("{dir}/{n}")])
                        .timeout(Duration::from_secs(3))
                        .output_cap(4096);
                    let (active, sub) = match self.runner.run(&spec) {
                        Ok(o) if o.exit.success() => {
                            let t = o.stdout_lossy();
                            if t.starts_with("up") {
                                (Reading::Value(ActiveState::Active), Reading::Value("up".into()))
                            } else if t.starts_with("down") {
                                (Reading::Value(ActiveState::Inactive), Reading::Value("down".into()))
                            } else {
                                (
                                    Reading::missing_with(Unavailable::Error, "unrecognised s6-svstat output"),
                                    Reading::missing_with(Unavailable::Error, "unrecognised s6-svstat output"),
                                )
                            }
                        }
                        Ok(_) => (
                            Reading::missing_with(Unavailable::Error, "s6-svstat failed"),
                            Reading::missing_with(Unavailable::Error, "s6-svstat failed"),
                        ),
                        Err(m) => (Reading::Unavailable(m.clone()), Reading::Unavailable(m)),
                    };
                    self.unit(
                        &n,
                        active,
                        sub,
                        Reading::missing_with(
                            Unavailable::Unsupported,
                            "s6 startup state is defined by the s6-rc database, not read here",
                        ),
                    )
                })
                .collect(),
        )
    }

    fn unsupported<T>(&self, what: &str) -> Reading<T> {
        Reading::missing_with(
            Unavailable::Unsupported,
            format!("{what} is not implemented for {} (read-only listing only)", self.init.name()),
        )
    }
}

impl ServiceManager for OtherInitManager {
    fn init_system(&self) -> InitSystem {
        self.init
    }

    fn list_units(&self, scope: ServiceScope) -> Reading<Vec<ServiceUnit>> {
        if scope == ServiceScope::User {
            return Reading::missing_with(
                Unavailable::Unsupported,
                format!("{} has no per-user service manager here", self.init.name()),
            );
        }
        match self.init {
            InitSystem::OpenRc => self.list_openrc(),
            InitSystem::Runit => self.list_runit(),
            InitSystem::S6 => self.list_s6(),
            _ => self.unsupported("listing"),
        }
    }

    fn unit_details(&self, _scope: ServiceScope, _name: &str) -> Reading<UnitDetails> {
        self.unsupported("unit details")
    }

    fn resource_use(&self, _scope: ServiceScope, _names: &[String]) -> Reading<Vec<(String, ResourceUse)>> {
        self.unsupported("per-service resource accounting")
    }

    fn restart_history(
        &self,
        _scope: ServiceScope,
        _name: &str,
        _limit: usize,
        _cancel: &CancelToken,
    ) -> Reading<RestartHistory> {
        self.unsupported("restart history")
    }

    fn related_logs(
        &self,
        _scope: ServiceScope,
        _name: &str,
        _limit: usize,
        _cancel: &CancelToken,
    ) -> Reading<Vec<Event>> {
        self.unsupported("per-service logs")
    }

    fn plan(&self, _request: &ServiceRequest) -> Result<ServiceAction, ServiceError> {
        Err(ServiceError::Unsupported(format!("service control is not implemented for {}", self.init.name())))
    }

    fn execute(&self, _action: &ServiceAction, _cancel: &CancelToken) -> Result<ActionOutcome, ServiceError> {
        Err(ServiceError::Unsupported(format!("service control is not implemented for {}", self.init.name())))
    }
}

/// A manager that cannot do anything and says why.
#[derive(Debug, Clone)]
pub struct UnsupportedManager {
    reason: String,
}

impl UnsupportedManager {
    /// A manager that reports `reason` for every query.
    #[must_use]
    pub fn new(reason: impl Into<String>) -> Self {
        Self { reason: reason.into() }
    }

    fn missing<T>(&self) -> Reading<T> {
        Reading::Unavailable(Missing::with_detail(Unavailable::Unsupported, self.reason.clone()))
    }
}

impl ServiceManager for UnsupportedManager {
    fn init_system(&self) -> InitSystem {
        InitSystem::Unknown
    }
    fn list_units(&self, _scope: ServiceScope) -> Reading<Vec<ServiceUnit>> {
        self.missing()
    }
    fn unit_details(&self, _scope: ServiceScope, _name: &str) -> Reading<UnitDetails> {
        self.missing()
    }
    fn resource_use(&self, _scope: ServiceScope, _names: &[String]) -> Reading<Vec<(String, ResourceUse)>> {
        self.missing()
    }
    fn restart_history(
        &self,
        _scope: ServiceScope,
        _name: &str,
        _limit: usize,
        _cancel: &CancelToken,
    ) -> Reading<RestartHistory> {
        self.missing()
    }
    fn related_logs(
        &self,
        _scope: ServiceScope,
        _name: &str,
        _limit: usize,
        _cancel: &CancelToken,
    ) -> Reading<Vec<Event>> {
        self.missing()
    }
    fn plan(&self, _request: &ServiceRequest) -> Result<ServiceAction, ServiceError> {
        Err(ServiceError::Unsupported(self.reason.clone()))
    }
    fn execute(&self, _action: &ServiceAction, _cancel: &CancelToken) -> Result<ActionOutcome, ServiceError> {
        Err(ServiceError::Unsupported(self.reason.clone()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hypsicare_core::ScriptedCommandRunner;

    fn mk(files: &[(&str, &str)], dirs: &[&str]) -> (tempfile::TempDir, SysRoot) {
        let d = tempfile::tempdir().expect("tmp");
        let root = SysRoot::new(d.path());
        for dir in dirs {
            std::fs::create_dir_all(root.path(dir)).expect("mkdir");
        }
        for (p, c) in files {
            let path = root.path(p);
            std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
            std::fs::write(path, c).expect("write");
        }
        (d, root)
    }

    fn runner() -> Arc<dyn CommandRunner> {
        Arc::new(ScriptedCommandRunner::new())
    }

    #[test]
    fn detection_order() {
        assert_eq!(detect_init_system(&mk(&[], &["/run/systemd/system", "/run/openrc"]).1), InitSystem::Systemd);
        assert_eq!(detect_init_system(&mk(&[], &["/run/openrc"]).1), InitSystem::OpenRc);
        assert_eq!(detect_init_system(&mk(&[], &["/etc/runit"]).1), InitSystem::Runit);
        assert_eq!(detect_init_system(&mk(&[], &["/run/s6"]).1), InitSystem::S6);
        assert_eq!(detect_init_system(&mk(&[], &[]).1), InitSystem::Unknown);
    }

    #[test]
    fn factory_returns_matching_manager() {
        let (_d, r) = mk(&[], &["/run/systemd/system"]);
        assert_eq!(service_manager_for(&r, runner()).init_system(), InitSystem::Systemd);
        let (_d, r) = mk(&[], &[]);
        let m = service_manager_for(&r, runner());
        let Reading::Unavailable(x) = m.list_units(ServiceScope::System) else { panic!("value") };
        assert_eq!(x.kind, Unavailable::Unsupported);
        assert!(x.detail.contains("no supported init system"));
        assert!(
            m.plan(&ServiceRequest {
                scope: ServiceScope::System,
                unit: "a.service".into(),
                op: super::super::ServiceOp::Start,
                now: false
            })
            .is_err()
        );
    }

    #[test]
    fn openrc_listing_reads_runlevels_and_state_dirs() {
        let (_d, root) = mk(
            &[
                ("/etc/init.d/sshd", ""),
                ("/etc/init.d/cronie", ""),
                ("/etc/init.d/netmount", ""),
                ("/etc/init.d/bad name", ""),
                ("/etc/runlevels/default/sshd", ""),
                ("/etc/runlevels/boot/cronie", ""),
                ("/run/openrc/started/sshd", ""),
                ("/run/openrc/failed/cronie", ""),
            ],
            &[],
        );
        let m = OtherInitManager::new(&root, InitSystem::OpenRc, runner());
        let Reading::Value(u) = m.list_units(ServiceScope::System) else { panic!("unavailable") };
        let by = |n: &str| u.iter().find(|x| x.name == n).expect("unit");
        assert_eq!(u.len(), 3, "invalid names are skipped");
        assert_eq!(by("sshd").active.value(), Some(&ActiveState::Active));
        assert_eq!(by("sshd").startup.value(), Some(&StartupState::Enabled));
        assert_eq!(by("cronie").active.value(), Some(&ActiveState::Failed));
        assert_eq!(by("netmount").startup.value(), Some(&StartupState::Disabled));
        assert!(m.list_units(ServiceScope::User).is_unavailable());
        assert!(m.unit_details(ServiceScope::System, "sshd").is_unavailable());
        assert!(
            m.plan(&ServiceRequest {
                scope: ServiceScope::System,
                unit: "sshd.service".into(),
                op: super::super::ServiceOp::Stop,
                now: false
            })
            .is_err()
        );
    }

    #[test]
    fn runit_listing_reads_supervise_stat() {
        let (_d, root) = mk(
            &[
                ("/etc/sv/sshd/run", ""),
                ("/etc/sv/dhcpcd/run", ""),
                ("/var/service/sshd/supervise/stat", "run\n"),
                ("/var/service/nobody/supervise/stat", "down\n"),
            ],
            &[],
        );
        let m = OtherInitManager::new(&root, InitSystem::Runit, runner());
        let Reading::Value(u) = m.list_units(ServiceScope::System) else { panic!("unavailable") };
        let by = |n: &str| u.iter().find(|x| x.name == n).expect("unit");
        assert_eq!(by("sshd").active.value(), Some(&ActiveState::Active));
        assert_eq!(by("nobody").active.value(), Some(&ActiveState::Inactive));
        assert_eq!(by("dhcpcd").startup.value(), Some(&StartupState::Disabled));
    }

    #[test]
    fn s6_listing_uses_svstat_and_reports_missing_tool() {
        let (_d, root) = mk(&[("/run/service/sshd/run", ""), ("/run/service/.s6-svscan/x", "")], &[]);
        let r = Arc::new(ScriptedCommandRunner::new());
        r.ok("s6-svstat", &["/run/service/sshd"], "up (pid 123) 456 seconds\n");
        let runner: Arc<dyn CommandRunner> = r;
        let m = OtherInitManager::new(&root, InitSystem::S6, runner);
        let Reading::Value(u) = m.list_units(ServiceScope::System) else { panic!("unavailable") };
        assert_eq!(u.len(), 1);
        assert_eq!(u[0].active.value(), Some(&ActiveState::Active));

        let r = Arc::new(ScriptedCommandRunner::new());
        r.absent("s6-svstat");
        let runner: Arc<dyn CommandRunner> = r;
        let m = OtherInitManager::new(&root, InitSystem::S6, runner);
        let Reading::Value(u) = m.list_units(ServiceScope::System) else { panic!("unavailable") };
        assert_eq!(u[0].active.missing_reason().map(|x| x.kind), Some(Unavailable::ServiceAbsent));
    }
}
