//! systemd through `systemctl`.

use super::{
    ActionOutcome, ActiveState, InitSystem, LoadState, ResourceUse, RestartHistory, ServiceAction, ServiceError,
    ServiceManager, ServiceOp, ServiceRequest, ServiceScope, ServiceUnit, StartupState, UnitDetails, valid_unit_name,
};
use crate::common::ProposedChange;
use crate::events::{EventQuery, EventSourceReader, JournalReader};
use hypsicare_core::{CancelToken, CommandOutput, CommandRunner, CommandSpec, Event, Missing, Reading, Unavailable};
use parking_lot::Mutex;
use serde_json::Value;
use std::collections::HashMap;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

/// How long the startup states of the units are used. Reading them makes the service manager read every unit file,
/// for one to two seconds of its processor time, while the list on screen is read again every few seconds.
const UNIT_FILES_TTL: Duration = Duration::from_secs(60);

/// Properties requested from `systemctl show` for one unit.
const DETAIL_PROPERTIES: &str = "Id,Description,LoadState,ActiveState,SubState,UnitFileState,FragmentPath,Requires,Wants,After,Before,Conflicts,RequiredBy,WantedBy,MemoryCurrent,CPUUsageNSec,TasksCurrent,NRestarts,MainPID,Result,ActiveEnterTimestampMonotonic";
const RESOURCE_PROPERTIES: &str = "Id,MemoryCurrent,CPUUsageNSec,TasksCurrent";
/// Units per `systemctl show` call, keeping argv and output bounded.
const SHOW_CHUNK: usize = 40;
const U64_MAX_TEXT: &str = "18446744073709551615";

/// Whether each unit file starts at boot, by unit name.
type StartupStates = HashMap<String, StartupState>;

/// The startup states that were read, for as long as they are used.
#[derive(Default)]
struct KnownStates {
    /// By scope, with when they were read.
    by_scope: HashMap<ServiceScope, (Instant, StartupStates)>,
    /// Counts [`ServiceManager::forget`]: an answer to a question from before it is not kept.
    generation: u64,
}

/// [`ServiceManager`] for systemd, driven through `systemctl`.
pub struct SystemdManager {
    runner: Arc<dyn CommandRunner>,
    unit_types: Vec<String>,
    timeout: Duration,
    control_timeout: Duration,
    /// Not locked while systemd is asked: one scope can take seconds, and neither the other nor an action waits.
    unit_files: Mutex<KnownStates>,
}

impl std::fmt::Debug for SystemdManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SystemdManager").field("unit_types", &self.unit_types).finish_non_exhaustive()
    }
}

impl SystemdManager {
    /// A manager listing services, sockets, timers, paths, mounts and targets.
    #[must_use]
    pub fn new(runner: Arc<dyn CommandRunner>) -> Self {
        Self {
            runner,
            unit_types: ["service", "socket", "timer", "path", "mount", "target"]
                .iter()
                .map(|s| (*s).to_string())
                .collect(),
            timeout: Duration::from_secs(15),
            control_timeout: Duration::from_secs(120),
            unit_files: Mutex::default(),
        }
    }

    /// Restricts listings to these unit types (`service`, `socket`, ...). Invalid names are dropped.
    #[must_use]
    pub fn with_unit_types<I: IntoIterator<Item = S>, S: Into<String>>(mut self, types: I) -> Self {
        self.unit_types = types
            .into_iter()
            .map(Into::into)
            .filter(|t: &String| !t.is_empty() && t.bytes().all(|b| b.is_ascii_lowercase()))
            .collect();
        self
    }

    fn base(scope: ServiceScope) -> Vec<String> {
        let mut a = Vec::new();
        if scope == ServiceScope::User {
            a.push("--user".to_string());
        }
        a.push("--no-pager".to_string());
        a
    }

    fn type_arg(&self) -> Option<String> {
        if self.unit_types.is_empty() { None } else { Some(format!("--type={}", self.unit_types.join(","))) }
    }

    fn run(
        &self,
        args: Vec<String>,
        timeout: Duration,
        cancel: Option<&CancelToken>,
    ) -> Result<CommandOutput, Missing> {
        let mut spec = CommandSpec::new("systemctl", args).timeout(timeout).output_cap(16 * 1024 * 1024);
        if let Some(c) = cancel {
            spec = spec.with_cancel(c.clone());
        }
        self.runner.run(&spec)
    }

    fn run_ok(&self, args: Vec<String>) -> Result<String, Missing> {
        let out = self.run(args, self.timeout, None)?;
        if out.timed_out {
            return Err(Missing::error("systemctl timed out"));
        }
        if out.stdout_truncated || out.output_incomplete {
            return Err(Missing::error("systemctl output exceeded the capture limit"));
        }
        if !out.exit.success() {
            return Err(systemctl_failure(&out.stderr_lossy()));
        }
        Ok(out.stdout_lossy())
    }

    /// The units of `scope` as systemd has them loaded, without their startup state.
    fn units(&self, scope: ServiceScope) -> Result<Vec<ServiceUnit>, Missing> {
        let mut args = Self::base(scope);
        args.push("--all".into());
        args.push("--output=json".into());
        args.extend(self.type_arg());
        args.push("list-units".into());
        parse_systemctl_units(&self.run_ok(args)?, scope)
    }

    /// Whether each unit starts at boot, read at most every [`UNIT_FILES_TTL`] and after an action.
    fn unit_files(&self, scope: ServiceScope) -> Reading<StartupStates> {
        let generation = {
            let known = self.unit_files.lock();
            if let Some((at, files)) = known.by_scope.get(&scope)
                && at.elapsed() < UNIT_FILES_TTL
            {
                return Reading::Value(files.clone());
            }
            known.generation
        };
        let files = self.read_unit_files(scope);
        if let Reading::Value(f) = &files {
            let mut known = self.unit_files.lock();
            if known.generation == generation {
                known.by_scope.insert(scope, (Instant::now(), f.clone()));
            }
        }
        files
    }

    fn read_unit_files(&self, scope: ServiceScope) -> Reading<StartupStates> {
        let mut args = Self::base(scope);
        args.push("--output=json".into());
        args.extend(self.type_arg());
        args.push("list-unit-files".into());
        match self.run_ok(args).and_then(|t| parse_systemctl_unit_files(&t)) {
            Ok(m) => Reading::Value(m),
            Err(m) => Reading::Unavailable(m),
        }
    }

    fn show_blocks(
        &self,
        scope: ServiceScope,
        props: &str,
        names: &[&str],
    ) -> Result<Vec<HashMap<String, String>>, Missing> {
        let mut args = Self::base(scope);
        args.push("show".into());
        args.push(format!("--property={props}"));
        args.push("--".into());
        args.extend(names.iter().map(|n| (*n).to_string()));
        Ok(parse_show_blocks(&self.run_ok(args)?))
    }

    fn journal(&self, scope: ServiceScope) -> JournalReader {
        JournalReader::new(Arc::clone(&self.runner)).user_scope(scope == ServiceScope::User)
    }

    fn check_name(name: &str) -> Result<(), Missing> {
        if valid_unit_name(name, false) {
            Ok(())
        } else {
            Err(Missing::error(format!("invalid unit name {name:.60?}")))
        }
    }
}

/// Classifies a failed `systemctl` by its stderr.
fn systemctl_failure(stderr: &str) -> Missing {
    let first: String = stderr.lines().find(|l| !l.trim().is_empty()).unwrap_or("").trim().chars().take(4096).collect();
    let low = first.to_ascii_lowercase();
    let kind = if low.contains("failed to connect to bus")
        || low.contains("system has not been booted with systemd")
        || low.contains("no medium found")
    {
        Unavailable::ServiceAbsent
    } else if low.contains("access denied") || low.contains("authentication") || low.contains("permission denied") {
        Unavailable::PermissionDenied
    } else {
        Unavailable::Error
    };
    Missing::with_detail(kind, format!("systemctl: {first}"))
}

fn unit_type(name: &str) -> String {
    name.rsplit_once('.').map_or_else(|| "service".to_string(), |(_, t)| t.to_string())
}

/// Parses `systemctl list-units --output=json`. Rows without a valid unit name are skipped.
///
/// # Errors
/// `Error` when the text is not a JSON array.
pub fn parse_systemctl_units(json: &str, scope: ServiceScope) -> Result<Vec<ServiceUnit>, Missing> {
    let v: Value =
        serde_json::from_str(json).map_err(|e| Missing::error(format!("systemctl list-units: bad JSON: {e}")))?;
    let arr = v.as_array().ok_or_else(|| Missing::error("systemctl list-units: expected a JSON array"))?;
    let s = |row: &Value, k: &str| row.get(k).and_then(Value::as_str).map(str::to_string);
    Ok(arr
        .iter()
        .filter_map(|row| {
            let name = s(row, "unit")?;
            if !valid_unit_name(&name, true) {
                return None;
            }
            Some(ServiceUnit {
                unit_type: unit_type(&name),
                description: s(row, "description").unwrap_or_default(),
                load: s(row, "load").map_or_else(
                    || Reading::missing_with(Unavailable::NotPresent, "no load state"),
                    |x| Reading::Value(LoadState::parse(&x)),
                ),
                active: s(row, "active").map_or_else(
                    || Reading::missing_with(Unavailable::NotPresent, "no active state"),
                    |x| Reading::Value(ActiveState::parse(&x)),
                ),
                sub: s(row, "sub")
                    .map_or_else(|| Reading::missing_with(Unavailable::NotPresent, "no sub state"), Reading::Value),
                startup: Reading::missing_with(Unavailable::NotSampled, "unit file state not queried"),
                name,
                scope,
            })
        })
        .collect())
}

/// Parses `systemctl list-unit-files --output=json` into `name -> startup state`.
///
/// # Errors
/// `Error` when the text is not a JSON array.
pub fn parse_systemctl_unit_files(json: &str) -> Result<HashMap<String, StartupState>, Missing> {
    let v: Value =
        serde_json::from_str(json).map_err(|e| Missing::error(format!("systemctl list-unit-files: bad JSON: {e}")))?;
    let arr = v.as_array().ok_or_else(|| Missing::error("systemctl list-unit-files: expected a JSON array"))?;
    Ok(arr
        .iter()
        .filter_map(|row| {
            let file = row.get("unit_file")?.as_str()?;
            // `unit_file` is a bare name; some versions print a path, keep the last component.
            let name = file.rsplit('/').next()?.to_string();
            let state = row.get("state")?.as_str()?;
            Some((name, StartupState::parse(state)))
        })
        .collect())
}

/// Parses `systemctl show` output: blocks of `Key=Value` lines separated by blank lines.
#[must_use]
pub fn parse_show_blocks(text: &str) -> Vec<HashMap<String, String>> {
    let mut blocks = Vec::new();
    let mut cur: HashMap<String, String> = HashMap::new();
    for line in text.lines() {
        if line.trim().is_empty() {
            if !cur.is_empty() {
                blocks.push(std::mem::take(&mut cur));
            }
            continue;
        }
        if let Some((k, v)) = line.split_once('=')
            && !k.is_empty()
            && k.bytes().all(|b| b.is_ascii_alphanumeric())
        {
            cur.insert(k.to_string(), v.to_string());
        }
    }
    if !cur.is_empty() {
        blocks.push(cur);
    }
    blocks
}

fn counter(block: &HashMap<String, String>, key: &str, what: &str) -> Reading<u64> {
    match block.get(key).map(String::as_str) {
        None => Reading::missing_with(Unavailable::NotPresent, format!("{key} not reported")),
        Some("" | "[not set]" | "[n/a]") => {
            Reading::missing_with(Unavailable::Unsupported, format!("{what} accounting is not enabled for this unit"))
        }
        Some(U64_MAX_TEXT) => {
            Reading::missing_with(Unavailable::Unsupported, format!("{what} accounting is not enabled for this unit"))
        }
        Some(t) => t.trim().parse::<u64>().map_or_else(
            |_| Reading::missing_with(Unavailable::Error, format!("{key} is not a number")),
            Reading::Value,
        ),
    }
}

fn names(block: &HashMap<String, String>, key: &str) -> Vec<String> {
    block
        .get(key)
        .map(|v| v.split_whitespace().filter(|n| valid_unit_name(n, true)).map(str::to_string).collect())
        .unwrap_or_default()
}

fn resource_from(block: &HashMap<String, String>) -> ResourceUse {
    ResourceUse {
        memory_bytes: counter(block, "MemoryCurrent", "memory"),
        cpu_nsec: counter(block, "CPUUsageNSec", "CPU"),
        tasks: counter(block, "TasksCurrent", "task"),
    }
}

fn details_from(
    block: &HashMap<String, String>,
    scope: ServiceScope,
    name: &str,
    startup_fallback: Option<StartupState>,
) -> UnitDetails {
    let get = |k: &str| block.get(k).map(String::as_str).filter(|v| !v.is_empty());
    let startup = get("UnitFileState").map(StartupState::parse).or(startup_fallback);
    let unit = ServiceUnit {
        name: name.to_string(),
        scope,
        unit_type: unit_type(name),
        description: get("Description").unwrap_or_default().to_string(),
        load: get("LoadState").map_or_else(
            || Reading::missing_with(Unavailable::NotPresent, "LoadState not reported"),
            |s| Reading::Value(LoadState::parse(s)),
        ),
        active: get("ActiveState").map_or_else(
            || Reading::missing_with(Unavailable::NotPresent, "ActiveState not reported"),
            |s| Reading::Value(ActiveState::parse(s)),
        ),
        sub: get("SubState").map_or_else(
            || Reading::missing_with(Unavailable::NotPresent, "SubState not reported"),
            |s| Reading::Value(s.to_string()),
        ),
        startup: startup.map_or_else(
            || Reading::missing_with(Unavailable::NotPresent, "no unit file state (transient unit or no unit file)"),
            Reading::Value,
        ),
    };
    UnitDetails {
        unit,
        fragment_path: get("FragmentPath").map(str::to_string),
        requires: names(block, "Requires"),
        wants: names(block, "Wants"),
        after: names(block, "After"),
        before: names(block, "Before"),
        conflicts: names(block, "Conflicts"),
        required_by: names(block, "RequiredBy"),
        wanted_by: names(block, "WantedBy"),
        resources: resource_from(block),
        restarts: if block.contains_key("NRestarts") {
            counter(block, "NRestarts", "restart")
        } else {
            Reading::missing_with(Unavailable::Unsupported, "only service units count restarts")
        },
        main_pid: get("MainPID").and_then(|p| p.parse::<u32>().ok()).filter(|p| *p != 0),
        result: get("Result").map(str::to_string),
        active_enter_monotonic_us: match get("ActiveEnterTimestampMonotonic").and_then(|v| v.parse::<u64>().ok()) {
            Some(0) | None => Reading::missing_with(Unavailable::NotPresent, "unit has not been active since boot"),
            Some(v) => Reading::Value(v),
        },
    }
}

/// Builds the exact `systemctl` action for `request` (pure; shared with the fake manager).
pub(super) fn plan_systemctl(request: &ServiceRequest) -> Result<ServiceAction, ServiceError> {
    if !valid_unit_name(&request.unit, false) {
        return Err(ServiceError::InvalidUnitName(request.unit.chars().take(60).collect()));
    }
    let mut argv = vec!["systemctl".to_string()];
    if request.scope == ServiceScope::User {
        argv.push("--user".into());
    }
    argv.push(request.op.verb().into());
    let toggles = matches!(request.op, ServiceOp::Enable | ServiceOp::Disable);
    if request.now && toggles {
        argv.push("--now".into());
    }
    argv.push("--".into());
    argv.push(request.unit.clone());
    let what = match request.op {
        ServiceOp::Start => "Start",
        ServiceOp::Stop => "Stop",
        ServiceOp::Restart => "Restart",
        ServiceOp::Enable => "Enable at boot",
        ServiceOp::Disable => "Disable at boot",
    };
    let now = if request.now && toggles { " and apply it immediately" } else { "" };
    let who = match request.scope {
        ServiceScope::System => "the system manager; systemd asks polkit to authorise it (no sudo)",
        ServiceScope::User => "your user manager; no extra privilege needed",
    };
    let description = format!("{what} {}{now} through {who}.", request.unit);
    Ok(ServiceAction {
        request: request.clone(),
        proposed: ProposedChange::new(description, argv, request.scope == ServiceScope::System),
    })
}

fn restart_regexes() -> &'static (regex::Regex, regex::Regex) {
    static R: OnceLock<(regex::Regex, regex::Regex)> = OnceLock::new();
    R.get_or_init(|| {
        (
            regex::Regex::new(r"Scheduled restart job, restart counter is at (\d+)").unwrap_or_else(|e| unreachable!("{e}")),
            regex::Regex::new(r"Scheduled restart job|Failed with result|Main process exited|Start request repeated too quickly|Service RestartSec=.* expired|Consumed .* CPU time|A process of this unit has been killed|Watchdog timeout")
                .unwrap_or_else(|e| unreachable!("{e}")),
        )
    })
}

impl ServiceManager for SystemdManager {
    fn init_system(&self) -> InitSystem {
        InitSystem::Systemd
    }

    fn forget(&self) {
        let mut known = self.unit_files.lock();
        known.generation += 1;
        known.by_scope.clear();
    }

    /// Asks for the units only. Whether each starts at boot, which nobody asks about here, makes the service
    /// manager read every unit file: up to two seconds of its processor time against almost none for the units.
    fn failed_units(&self, scope: ServiceScope) -> Reading<Vec<ServiceUnit>> {
        match self.units(scope) {
            Ok(u) => Reading::Value(u.into_iter().filter(|u| u.active.value() == Some(&ActiveState::Failed)).collect()),
            Err(m) => Reading::Unavailable(m),
        }
    }

    fn list_units(&self, scope: ServiceScope) -> Reading<Vec<ServiceUnit>> {
        let mut units = match self.units(scope) {
            Ok(u) => u,
            Err(m) => return Reading::Unavailable(m),
        };
        match self.unit_files(scope) {
            Reading::Value(files) => {
                for u in &mut units {
                    let state = files.get(&u.name).or_else(|| {
                        // Instances take the state of their template.
                        let (stem, rest) = u.name.split_once('@')?;
                        let (_, suffix) = rest.rsplit_once('.')?;
                        files.get(&format!("{stem}@.{suffix}"))
                    });
                    u.startup = state.cloned().map_or_else(
                        || {
                            Reading::missing_with(
                                Unavailable::NotPresent,
                                "no unit file (transient or generated at runtime)",
                            )
                        },
                        Reading::Value,
                    );
                }
            }
            Reading::Unavailable(m) => {
                for u in &mut units {
                    u.startup = Reading::Unavailable(m.clone());
                }
            }
        }
        Reading::Value(units)
    }

    fn unit_details(&self, scope: ServiceScope, name: &str) -> Reading<UnitDetails> {
        if let Err(m) = Self::check_name(name) {
            return Reading::Unavailable(m);
        }
        match self.show_blocks(scope, DETAIL_PROPERTIES, &[name]) {
            Ok(blocks) => blocks
                .first()
                .map(|b| Reading::Value(details_from(b, scope, name, None)))
                .unwrap_or_else(|| Reading::missing_with(Unavailable::Error, "systemctl show returned nothing")),
            Err(m) => Reading::Unavailable(m),
        }
    }

    fn resource_use(&self, scope: ServiceScope, names: &[String]) -> Reading<Vec<(String, ResourceUse)>> {
        let valid: Vec<&str> = names.iter().map(String::as_str).filter(|n| valid_unit_name(n, false)).collect();
        let mut out = Vec::new();
        for chunk in valid.chunks(SHOW_CHUNK) {
            match self.show_blocks(scope, RESOURCE_PROPERTIES, chunk) {
                Ok(blocks) => {
                    for b in blocks {
                        if let Some(id) = b.get("Id") {
                            out.push((id.clone(), resource_from(&b)));
                        }
                    }
                }
                Err(m) => return Reading::Unavailable(m),
            }
        }
        Reading::Value(out)
    }

    fn restart_history(
        &self,
        scope: ServiceScope,
        name: &str,
        limit: usize,
        cancel: &CancelToken,
    ) -> Reading<RestartHistory> {
        if let Err(m) = Self::check_name(name) {
            return Reading::Unavailable(m);
        }
        let n_restarts = match self.show_blocks(scope, "Id,NRestarts", &[name]) {
            Ok(b) => b.first().map_or_else(
                || Reading::missing_with(Unavailable::Error, "no data"),
                |b| {
                    if b.contains_key("NRestarts") {
                        counter(b, "NRestarts", "restart")
                    } else {
                        Reading::missing_with(Unavailable::Unsupported, "only service units count restarts")
                    }
                },
            ),
            Err(m) => Reading::Unavailable(m),
        };
        let q = EventQuery {
            units: vec![name.to_string()],
            limit: limit.saturating_mul(8).clamp(50, 5000),
            ..EventQuery::default()
        };
        let (counter_re, related_re) = restart_regexes();
        match self.journal(scope).read(&q, cancel) {
            Reading::Value(batch) => {
                let mut counter_max: Option<u64> = None;
                let mut events: Vec<Event> = batch
                    .events
                    .into_iter()
                    .filter(|e| {
                        if let Some(c) = counter_re
                            .captures(&e.message)
                            .and_then(|c| c.get(1))
                            .and_then(|m| m.as_str().parse::<u64>().ok())
                        {
                            counter_max = Some(counter_max.map_or(c, |m| m.max(c)));
                        }
                        related_re.is_match(&e.message)
                    })
                    .collect();
                if events.len() > limit {
                    let drop = events.len() - limit;
                    events.drain(..drop);
                }
                Reading::Value(RestartHistory { n_restarts, journal_restart_counter: counter_max, events })
            }
            Reading::Unavailable(m) => {
                // The counter alone is still useful; say the journal part is missing.
                if n_restarts.is_value() {
                    tracing::debug!(reason = %m, "journal unavailable for restart history; returning the counter only");
                    Reading::Value(RestartHistory { n_restarts, journal_restart_counter: None, events: Vec::new() })
                } else {
                    Reading::Unavailable(m)
                }
            }
        }
    }

    fn related_logs(&self, scope: ServiceScope, name: &str, limit: usize, cancel: &CancelToken) -> Reading<Vec<Event>> {
        if let Err(m) = Self::check_name(name) {
            return Reading::Unavailable(m);
        }
        let q = EventQuery { units: vec![name.to_string()], limit, ..EventQuery::default() };
        self.journal(scope).read(&q, cancel).map(|b| b.events)
    }

    fn plan(&self, request: &ServiceRequest) -> Result<ServiceAction, ServiceError> {
        plan_systemctl(request)
    }

    fn execute(&self, action: &ServiceAction, cancel: &CancelToken) -> Result<ActionOutcome, ServiceError> {
        let replanned = self.plan(&action.request)?;
        if replanned.proposed.argv != action.proposed.argv {
            return Err(ServiceError::ActionMismatch);
        }
        let args: Vec<String> = action.proposed.argv.iter().skip(1).cloned().collect();
        let ran = self.run(args, self.control_timeout, Some(cancel));
        self.forget(); // it may have enabled or disabled something, whatever it reports
        match ran {
            Ok(out) => {
                let failure = if out.timed_out {
                    Some("timed out waiting for systemctl (an authentication dialog may be open)".to_string())
                } else if out.cancelled {
                    Some("cancelled".to_string())
                } else {
                    None
                };
                Ok(ActionOutcome {
                    success: out.success(),
                    exit_code: out.exit.code,
                    message: out.stderr_lossy().chars().take(8192).collect(),
                    failure,
                })
            }
            Err(m) => Ok(ActionOutcome {
                success: false,
                exit_code: None,
                message: String::new(),
                failure: Some(m.to_string()),
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hypsicare_core::ScriptedCommandRunner;

    const UNITS_JSON: &str = r#"[
      {"unit":"sshd.service","load":"loaded","active":"active","sub":"running","description":"OpenSSH server daemon"},
      {"unit":"getty@tty1.service","load":"loaded","active":"active","sub":"running","description":"Getty on tty1"},
      {"unit":"broken.service","load":"loaded","active":"failed","sub":"failed","description":"Broken \u001b[31m thing"},
      {"unit":"ghost.service","load":"not-found","active":"inactive","sub":"dead","description":"ghost.service"},
      {"unit":"--evil.service","load":"loaded","active":"active","sub":"running","description":"x"},
      {"unit":"a b.service","load":"loaded","active":"active","sub":"running","description":"x"},
      {"load":"loaded"},
      {"unit":"odd.service","load":"weird","active":"zzz"}
    ]"#;
    const FILES_JSON: &str = r#"[
      {"unit_file":"sshd.service","state":"enabled","preset":"enabled"},
      {"unit_file":"getty@.service","state":"enabled","preset":null},
      {"unit_file":"broken.service","state":"disabled","preset":null}
    ]"#;

    fn mgr(r: &Arc<ScriptedCommandRunner>) -> SystemdManager {
        let runner: Arc<dyn CommandRunner> = r.clone();
        SystemdManager::new(runner)
    }

    fn scripted() -> Arc<ScriptedCommandRunner> {
        let r = Arc::new(ScriptedCommandRunner::new());
        let ty = "--type=service,socket,timer,path,mount,target";
        r.ok("systemctl", &["--no-pager", "--all", "--output=json", ty, "list-units"], UNITS_JSON);
        r.ok("systemctl", &["--no-pager", "--output=json", ty, "list-unit-files"], FILES_JSON);
        r
    }

    #[test]
    fn lists_units_joins_startup_state_and_skips_invalid_rows() {
        let r = scripted();
        let Reading::Value(u) = mgr(&r).list_units(ServiceScope::System) else { panic!("unavailable") };
        let names: Vec<_> = u.iter().map(|x| x.name.as_str()).collect();
        assert_eq!(names, ["sshd.service", "getty@tty1.service", "broken.service", "ghost.service", "odd.service"]);
        assert_eq!(u[0].startup.value(), Some(&StartupState::Enabled));
        assert_eq!(u[1].startup.value(), Some(&StartupState::Enabled), "instance inherits template state");
        assert_eq!(u[3].startup.missing_reason().map(|m| m.kind), Some(Unavailable::NotPresent));
        assert_eq!(u[2].description, "Broken \u{1b}[31m thing", "description is data, kept verbatim");
        assert_eq!(u[4].load.value(), Some(&LoadState::Other("weird".into())));
        assert_eq!(u[4].sub.missing_reason().map(|m| m.kind), Some(Unavailable::NotPresent));
    }

    #[test]
    fn failed_units_come_from_the_unit_list_alone() {
        let r = scripted();
        let Reading::Value(f) = mgr(&r).failed_units(ServiceScope::System) else { panic!("unavailable") };
        assert_eq!(f.iter().map(|u| u.name.as_str()).collect::<Vec<_>>(), ["broken.service"]);
        assert_eq!(r.calls().len(), 1, "no question about unit files: {:?}", r.calls());
        let r = Arc::new(ScriptedCommandRunner::new());
        r.absent("systemctl");
        assert!(mgr(&r).failed_units(ServiceScope::System).is_unavailable(), "a failed question is not 'none failed'");
    }

    #[test]
    fn startup_states_are_read_rarely_and_again_after_an_action_or_refresh() {
        let r = scripted();
        r.ok("systemctl", &["restart", "--", "sshd.service"], "");
        let m = mgr(&r);
        let files = || r.calls().iter().filter(|c| c.last().is_some_and(|a| a == "list-unit-files")).count();
        let first = m.list_units(ServiceScope::System);
        assert_eq!((m.list_units(ServiceScope::System), files()), (first, 1), "the same list, one reading");
        m.forget();
        let _ = m.list_units(ServiceScope::System);
        assert_eq!(files(), 2, "Refresh reads them again");
        let request = ServiceRequest {
            scope: ServiceScope::System,
            unit: "sshd.service".into(),
            op: ServiceOp::Restart,
            now: false,
        };
        assert!(m.execute(&m.plan(&request).expect("plan"), &CancelToken::new()).expect("outcome").success);
        let _ = m.list_units(ServiceScope::System);
        assert_eq!(files(), 3, "an action may have changed them");
    }

    #[test]
    fn startup_states_from_before_an_action_are_not_kept() {
        let r = scripted();
        let m = Arc::new(mgr(&r));
        let (acting, first) = (Arc::downgrade(&m), std::sync::atomic::AtomicBool::new(true));
        r.on_call(move |c| {
            if c.args.last().is_some_and(|a| a == "list-unit-files")
                && first.swap(false, std::sync::atomic::Ordering::SeqCst)
            {
                acting.upgrade().expect("in use").forget(); // as an action does that ends while they are being read
            }
        });
        let files = || r.calls().iter().filter(|c| c.last().is_some_and(|a| a == "list-unit-files")).count();
        for (listing, read) in [(1, 1), (2, 2), (3, 2)] {
            assert!(m.list_units(ServiceScope::System).is_value());
            assert_eq!(files(), read, "listing {listing}");
        }
    }

    #[test]
    fn a_slow_answer_for_one_scope_holds_up_neither_the_other_nor_an_action() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::mpsc::{RecvTimeoutError, channel};
        let r = scripted();
        let ty = "--type=service,socket,timer,path,mount,target";
        r.ok("systemctl", &["--user", "--no-pager", "--all", "--output=json", ty, "list-units"], UNITS_JSON);
        r.ok("systemctl", &["--user", "--no-pager", "--output=json", ty, "list-unit-files"], FILES_JSON);
        r.ok("systemctl", &["restart", "--", "sshd.service"], "");
        let ((tell, asked), (answer, may_answer)) = (channel(), channel::<()>());
        let (may_answer, waited_in_vain) = (Mutex::new(may_answer), Arc::new(AtomicBool::new(false)));
        let vain = Arc::clone(&waited_in_vain);
        r.on_call(move |c| {
            if c.args.first().is_some_and(|a| a == "--user") && c.args.last().is_some_and(|a| a == "list-unit-files") {
                let _ = tell.send(());
                let answered = may_answer.lock().recv_timeout(Duration::from_secs(5));
                vain.store(answered == Err(RecvTimeoutError::Timeout), Ordering::SeqCst);
            }
        });
        let m = mgr(&r);
        std::thread::scope(|s| {
            let user = s.spawn(|| m.list_units(ServiceScope::User));
            asked.recv().expect("asked");
            assert!(m.list_units(ServiceScope::System).is_value());
            let request = ServiceRequest {
                scope: ServiceScope::System,
                unit: "sshd.service".into(),
                op: ServiceOp::Restart,
                now: false,
            };
            assert!(m.execute(&m.plan(&request).expect("plan"), &CancelToken::new()).expect("outcome").success);
            let _ = answer.send(());
            assert!(user.join().expect("no panic").is_value());
        });
        assert!(!waited_in_vain.load(Ordering::SeqCst), "the others waited for the slow answer");
    }

    #[test]
    fn unit_file_failure_keeps_units_with_unavailable_startup() {
        let r = Arc::new(ScriptedCommandRunner::new());
        let ty = "--type=service,socket,timer,path,mount,target";
        r.ok("systemctl", &["--no-pager", "--all", "--output=json", ty, "list-units"], UNITS_JSON);
        r.exit("systemctl", &["--no-pager", "--output=json", ty, "list-unit-files"], 1, "", "boom");
        let Reading::Value(u) = mgr(&r).list_units(ServiceScope::System) else { panic!("unavailable") };
        assert!(u.iter().all(|x| x.startup.is_unavailable()));
    }

    #[test]
    fn user_scope_adds_user_flag_and_reports_missing_bus() {
        let r = Arc::new(ScriptedCommandRunner::new());
        let ty = "--type=service,socket,timer,path,mount,target";
        r.exit(
            "systemctl",
            &["--user", "--no-pager", "--all", "--output=json", ty, "list-units"],
            1,
            "",
            "Failed to connect to bus: No medium found\n",
        );
        let Reading::Unavailable(m) = mgr(&r).list_units(ServiceScope::User) else { panic!("value") };
        assert_eq!(m.kind, Unavailable::ServiceAbsent);
    }

    #[test]
    fn absent_systemctl_is_service_absent() {
        let r = Arc::new(ScriptedCommandRunner::new());
        r.absent("systemctl");
        let Reading::Unavailable(m) = mgr(&r).list_units(ServiceScope::System) else { panic!("value") };
        assert_eq!(m.kind, Unavailable::ServiceAbsent);
    }

    #[test]
    fn garbage_json_is_an_error_not_a_panic() {
        for bad in [
            "",
            "{}",
            "[1,2",
            "null",
            "\u{1b}[2J",
            "[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[",
        ] {
            assert!(parse_systemctl_units(bad, ServiceScope::System).is_err(), "{bad:?}");
            assert!(parse_systemctl_unit_files(bad).is_err());
        }
    }

    const SHOW_SSHD: &str = "Id=sshd.service\nDescription=OpenSSH server daemon\nLoadState=loaded\nActiveState=active\nSubState=running\nUnitFileState=enabled\nFragmentPath=/usr/lib/systemd/system/sshd.service\nRequires=sysinit.target system.slice\nWants=sshd-keygen.target\nAfter=network.target sshd-keygen.target $(evil) -x.service\nBefore=multi-user.target\nConflicts=shutdown.target\nRequiredBy=\nWantedBy=multi-user.target\nMemoryCurrent=512000\nCPUUsageNSec=1234567890\nTasksCurrent=1\nNRestarts=3\nMainPID=812\nResult=success\nActiveEnterTimestampMonotonic=9876543\n";

    #[test]
    fn details_parse_properties_and_drop_hostile_dependency_names() {
        let r = Arc::new(ScriptedCommandRunner::new());
        r.ok(
            "systemctl",
            &["--no-pager", "show", &format!("--property={DETAIL_PROPERTIES}"), "--", "sshd.service"],
            SHOW_SSHD,
        );
        let Reading::Value(d) = mgr(&r).unit_details(ServiceScope::System, "sshd.service") else {
            panic!("unavailable")
        };
        assert_eq!(d.unit.active.value(), Some(&ActiveState::Active));
        assert_eq!(d.unit.startup.value(), Some(&StartupState::Enabled));
        assert_eq!(d.requires, ["sysinit.target", "system.slice"]);
        assert_eq!(d.after, ["network.target", "sshd-keygen.target"]);
        assert_eq!(d.resources.memory_bytes.value(), Some(&512_000));
        assert_eq!(d.resources.cpu_nsec.value(), Some(&1_234_567_890));
        assert_eq!(d.resources.tasks.value(), Some(&1));
        assert_eq!(d.restarts.value(), Some(&3));
        assert_eq!(d.main_pid, Some(812));
        assert_eq!(d.active_enter_monotonic_us.value(), Some(&9_876_543));
        assert_eq!(d.fragment_path.as_deref(), Some("/usr/lib/systemd/system/sshd.service"));
    }

    #[test]
    fn accounting_off_and_missing_properties_are_unavailable_not_zero() {
        let block = parse_show_blocks(
            "Id=x.socket\nLoadState=loaded\nActiveState=inactive\nSubState=dead\nMemoryCurrent=[not set]\nCPUUsageNSec=[not set]\nTasksCurrent=18446744073709551615\nMainPID=0\nActiveEnterTimestampMonotonic=0\n",
        );
        let d = details_from(&block[0], ServiceScope::System, "x.socket", None);
        assert_eq!(d.resources.memory_bytes.missing_reason().map(|m| m.kind), Some(Unavailable::Unsupported));
        assert_eq!(d.resources.cpu_nsec.missing_reason().map(|m| m.kind), Some(Unavailable::Unsupported));
        assert_eq!(d.resources.tasks.missing_reason().map(|m| m.kind), Some(Unavailable::Unsupported));
        assert_eq!(d.restarts.missing_reason().map(|m| m.kind), Some(Unavailable::Unsupported));
        assert_eq!(d.main_pid, None);
        assert!(d.active_enter_monotonic_us.is_unavailable());
        assert!(d.unit.startup.is_unavailable());
    }

    #[test]
    fn invalid_names_never_reach_argv() {
        let r = Arc::new(ScriptedCommandRunner::new());
        let m = mgr(&r);
        for bad in ["--version", "a b.service", "x;y.service", "$(id).service", "../x.service"] {
            assert!(m.unit_details(ServiceScope::System, bad).is_unavailable());
            assert!(m.restart_history(ServiceScope::System, bad, 5, &CancelToken::new()).is_unavailable());
            assert!(m.related_logs(ServiceScope::System, bad, 5, &CancelToken::new()).is_unavailable());
            assert!(
                m.plan(&ServiceRequest {
                    scope: ServiceScope::System,
                    unit: bad.into(),
                    op: ServiceOp::Start,
                    now: false
                })
                .is_err()
            );
        }
        assert!(r.calls().is_empty(), "nothing may be executed for invalid names: {:?}", r.calls());
    }

    #[test]
    fn resource_use_chunks_and_keys_by_id() {
        let r = Arc::new(ScriptedCommandRunner::new());
        let names: Vec<String> = (0..45).map(|i| format!("u{i}.service")).collect();
        let first: Vec<&str> = names[..40].iter().map(String::as_str).collect();
        let second: Vec<&str> = names[40..].iter().map(String::as_str).collect();
        let prop = format!("--property={RESOURCE_PROPERTIES}");
        let mk = |ns: &[&str]| {
            ns.iter()
                .map(|n| format!("Id={n}\nMemoryCurrent=100\nCPUUsageNSec=5\nTasksCurrent=2\n"))
                .collect::<Vec<_>>()
                .join("\n")
        };
        let mut a = vec!["--no-pager", "show", prop.as_str(), "--"];
        a.extend(&first);
        r.ok("systemctl", &a, &mk(&first));
        let mut b = vec!["--no-pager", "show", prop.as_str(), "--"];
        b.extend(&second);
        r.ok("systemctl", &b, &mk(&second));
        let mut all = names.clone();
        all.push("bad name.service".into());
        let Reading::Value(v) = mgr(&r).resource_use(ServiceScope::System, &all) else { panic!("unavailable") };
        assert_eq!(v.len(), 45);
        assert_eq!(v[44].0, "u44.service");
        assert_eq!(v[0].1.memory_bytes.value(), Some(&100));
        assert_eq!(r.calls().len(), 2);
    }

    #[test]
    fn restart_history_combines_counter_and_journal() {
        use serde_json::json;
        let r = Arc::new(ScriptedCommandRunner::new());
        r.ok(
            "systemctl",
            &["--no-pager", "show", "--property=Id,NRestarts", "--", "flaky.service"],
            "Id=flaky.service\nNRestarts=4\n",
        );
        let entry = |i: u32, msg: &str| {
            json!({"__CURSOR": format!("s=a;i={i}"), "__REALTIME_TIMESTAMP": format!("{}", 1_700_000_000_000_000_u64 + u64::from(i) * 1_000_000), "__MONOTONIC_TIMESTAMP": "5", "_BOOT_ID": "189bff635f8a467082e6b9d112526aff", "PRIORITY": "6", "SYSLOG_IDENTIFIER": "systemd", "_PID": "1", "_SYSTEMD_UNIT": "init.scope", "UNIT": "flaky.service", "_TRANSPORT": "journal", "MESSAGE": msg}).to_string()
        };
        let out = [
            entry(1, "flaky.service: Main process exited, code=exited, status=1/FAILURE"),
            entry(2, "flaky.service: Failed with result 'exit-code'."),
            entry(3, "flaky.service: Scheduled restart job, restart counter is at 3."),
            entry(4, "Started flaky.service - Flaky."),
            entry(5, "flaky.service: Scheduled restart job, restart counter is at 4."),
        ]
        .join("\n");
        let q = EventQuery { units: vec!["flaky.service".into()], limit: 80, ..EventQuery::default() };
        let args = crate::events::journal_args(&q, false).expect("args");
        r.ok("journalctl", &args.iter().map(String::as_str).collect::<Vec<_>>(), &out);
        let Reading::Value(h) = mgr(&r).restart_history(ServiceScope::System, "flaky.service", 10, &CancelToken::new())
        else {
            panic!("unavailable")
        };
        assert_eq!(h.n_restarts.value(), Some(&4));
        assert_eq!(h.journal_restart_counter, Some(4));
        assert_eq!(h.events.len(), 4, "the plain 'Started' line is not restart history");
    }

    #[test]
    fn plan_builds_exact_argv_and_never_sudo() {
        let m = mgr(&Arc::new(ScriptedCommandRunner::new()));
        let a = m
            .plan(&ServiceRequest {
                scope: ServiceScope::System,
                unit: "sshd.service".into(),
                op: ServiceOp::Restart,
                now: false,
            })
            .expect("plan");
        assert_eq!(a.proposed.argv, ["systemctl", "restart", "--", "sshd.service"]);
        assert!(a.proposed.requires_privilege);
        assert!(a.proposed.description.contains("polkit"));
        let a = m
            .plan(&ServiceRequest {
                scope: ServiceScope::User,
                unit: "foo.service".into(),
                op: ServiceOp::Disable,
                now: true,
            })
            .expect("plan");
        assert_eq!(a.proposed.argv, ["systemctl", "--user", "disable", "--now", "--", "foo.service"]);
        assert!(!a.proposed.requires_privilege);
        let a = m
            .plan(&ServiceRequest {
                scope: ServiceScope::System,
                unit: "foo.service".into(),
                op: ServiceOp::Start,
                now: true,
            })
            .expect("plan");
        assert_eq!(
            a.proposed.argv,
            ["systemctl", "start", "--", "foo.service"],
            "--now only applies to enable/disable"
        );
        assert!(a.proposed.argv.iter().all(|x| x != "sudo" && x != "pkexec"));
    }

    #[test]
    fn execute_runs_only_the_planned_argv_and_reports_outcome() {
        let r = Arc::new(ScriptedCommandRunner::new());
        r.exit(
            "systemctl",
            &["restart", "--", "sshd.service"],
            1,
            "",
            "Failed to restart sshd.service: Access denied\n",
        );
        let m = mgr(&r);
        let a = m
            .plan(&ServiceRequest {
                scope: ServiceScope::System,
                unit: "sshd.service".into(),
                op: ServiceOp::Restart,
                now: false,
            })
            .expect("plan");
        let o = m.execute(&a, &CancelToken::new()).expect("outcome");
        assert!(!o.success);
        assert_eq!(o.exit_code, Some(1));
        assert!(o.message.contains("Access denied"));
        assert_eq!(
            r.calls(),
            vec![vec!["systemctl".to_string(), "restart".into(), "--".into(), "sshd.service".into()]]
        );

        // A tampered action is refused before anything runs.
        let mut bad = a.clone();
        bad.proposed.argv = vec!["systemctl".into(), "restart".into(), "--".into(), "other.service".into()];
        assert_eq!(m.execute(&bad, &CancelToken::new()), Err(ServiceError::ActionMismatch));
        let mut bad = a;
        bad.proposed.argv.insert(1, "--force".into());
        assert_eq!(m.execute(&bad, &CancelToken::new()), Err(ServiceError::ActionMismatch));
        assert_eq!(r.calls().len(), 1);

        let r2 = Arc::new(ScriptedCommandRunner::new());
        r2.absent("systemctl");
        let m2 = mgr(&r2);
        let a = m2
            .plan(&ServiceRequest {
                scope: ServiceScope::System,
                unit: "x.service".into(),
                op: ServiceOp::Stop,
                now: false,
            })
            .expect("plan");
        let o = m2.execute(&a, &CancelToken::new()).expect("outcome");
        assert!(!o.success && o.failure.is_some());
    }

    #[test]
    fn show_block_parser_handles_equals_in_values_and_garbage() {
        let b = parse_show_blocks("Id=a.service\nDescription=a=b=c\nnot a property\n=x\nBad Key=1\n\n\nId=b.service\n");
        assert_eq!(b.len(), 2);
        assert_eq!(b[0].get("Description").map(String::as_str), Some("a=b=c"));
        assert_eq!(b[0].len(), 2);
    }
}
