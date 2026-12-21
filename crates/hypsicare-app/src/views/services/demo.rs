//! Synthetic services for `--demo` and the tests: a made-up machine with running, failed, masked and
//! unreadable units. Nothing here reads the real system; `execute` of the fake manager only records.

use super::ManagerBackend;
use hypsicare_core::{Event, EventOrigin, EventSource, Missing, Reading, Severity, Timestamp, Unavailable};
use hypsicare_sysmgmt::services::{
    ActiveState, FakeServiceManager, LoadState, ResourceUse, RestartHistory, ServiceScope, ServiceUnit, StartupState,
    UnitDetails,
};
use std::sync::Arc;

fn unit(
    name: &str,
    desc: &str,
    scope: ServiceScope,
    active: ActiveState,
    sub: &str,
    startup: StartupState,
) -> ServiceUnit {
    let ty = name.rsplit('.').next().unwrap_or("service").to_string();
    let load = if startup == StartupState::Masked { LoadState::Masked } else { LoadState::Loaded };
    ServiceUnit {
        name: name.into(),
        scope,
        unit_type: ty,
        description: desc.into(),
        load: Reading::Value(load),
        active: Reading::Value(active),
        sub: Reading::Value(sub.into()),
        startup: Reading::Value(startup),
    }
}

fn res(mem: Option<u64>, cpu_s: Option<f64>, tasks: Option<u64>) -> ResourceUse {
    let acct = |what: &str| Missing::unsupported(format!("{what} accounting is off for this unit"));
    ResourceUse {
        memory_bytes: mem.map_or_else(|| Reading::Unavailable(acct("memory")), Reading::Value),
        cpu_nsec: cpu_s.map_or_else(|| Reading::Unavailable(acct("CPU")), |s| Reading::Value((s * 1e9) as u64)),
        tasks: tasks.map_or_else(|| Reading::Unavailable(acct("task")), Reading::Value),
    }
}

#[allow(clippy::too_many_arguments)]
fn details(
    u: &ServiceUnit,
    path: Option<&str>,
    requires: &[&str],
    wants: &[&str],
    after: &[&str],
    wanted_by: &[&str],
    resources: ResourceUse,
    restarts: Reading<u64>,
    pid: Option<u32>,
    result: &str,
) -> UnitDetails {
    let v = |s: &[&str]| s.iter().map(|x| (*x).to_string()).collect::<Vec<_>>();
    UnitDetails {
        unit: u.clone(),
        fragment_path: path.map(str::to_string),
        requires: v(requires),
        wants: v(wants),
        after: v(after),
        before: Vec::new(),
        conflicts: if u.name == "demo-indexer.service" { v(&["demo-legacy.service"]) } else { Vec::new() },
        required_by: Vec::new(),
        wanted_by: v(wanted_by),
        resources,
        restarts,
        main_pid: pid,
        result: Some(result.to_string()),
        active_enter_monotonic_us: Reading::Unavailable(Missing::not_sampled()),
    }
}

fn is_failed_unit(u: &ServiceUnit) -> bool {
    matches!(u.active.value(), Some(ActiveState::Failed))
}

fn log(now: i64, ago_s: i64, sev: Severity, unit_name: &str, msg: &str, n: usize) -> Event {
    let mut e = Event::new(
        Timestamp::new(now - ago_s * 1000, 0),
        sev,
        EventSource::Journal,
        msg,
        EventOrigin::new("demo", format!("svc:{unit_name}:{n}")),
    );
    e.unit = Some(unit_name.to_string());
    e.component = Some("systemd".into());
    e
}

/// The demo backend: a fake systemd on a made-up machine, with times relative to `now_ms`.
pub(super) fn backend(now_ms: i64) -> ManagerBackend {
    use ActiveState::{Active, Failed, Inactive};
    use StartupState::{Disabled, Enabled, Masked, Static};
    let sys = ServiceScope::System;
    let usr = ServiceScope::User;
    let mut units = vec![
        unit("NetworkManager.service", "Network Manager", sys, Active, "running", Enabled),
        unit("avahi-daemon.service", "Avahi mDNS/DNS-SD Stack", sys, Active, "running", Enabled),
        unit("bluetooth.service", "Bluetooth service", sys, Active, "running", Enabled),
        unit("containerd.service", "containerd container runtime", sys, Active, "running", Enabled),
        unit("cups.service", "CUPS Scheduler", sys, Active, "running", Enabled),
        unit("demo-indexer.service", "Demo file indexer (synthetic)", sys, Failed, "failed", Enabled),
        unit("demo-legacy.service", "Demo legacy daemon (synthetic, masked)", sys, Inactive, "dead", Masked),
        unit("demo-uploader.service", "Demo crash-report uploader (synthetic)", sys, Failed, "failed", Enabled),
        unit("docker.service", "Docker application container engine", sys, Active, "running", Enabled),
        unit("docker.socket", "Docker socket for the API", sys, Active, "running", Enabled),
        unit("firewalld.service", "firewalld, dynamic firewall daemon", sys, Active, "running", Enabled),
        unit("fstrim.service", "Discard unused filesystem blocks", sys, Inactive, "dead", Static),
        unit("fstrim.timer", "Discard unused filesystem blocks once a week", sys, Active, "waiting", Enabled),
        unit("gdm.service", "GNOME Display Manager", sys, Active, "running", Enabled),
        unit("lm_sensors.service", "Hardware Monitoring Sensors", sys, Active, "exited", Enabled),
        unit("ModemManager.service", "Modem Manager", sys, Active, "running", Enabled),
        unit("polkit.service", "Authorization Manager", sys, Active, "running", Static),
        unit("rtkit-daemon.service", "RealtimeKit Scheduling Policy Service", sys, Active, "running", Enabled),
        unit("smartd.service", "Self Monitoring and Reporting Technology daemon", sys, Inactive, "dead", Disabled),
        unit("sshd.service", "OpenSSH server daemon", sys, Active, "running", Enabled),
        unit("systemd-journald.service", "Journal Service", sys, Active, "running", Static),
        unit("systemd-logind.service", "User Login Management", sys, Active, "running", Static),
        unit("systemd-resolved.service", "Network Name Resolution", sys, Active, "running", Enabled),
        unit("systemd-timesyncd.service", "Network Time Synchronization", sys, Active, "running", Enabled),
        unit("tuned.service", "Dynamic System Tuning Daemon", sys, Active, "running", Enabled),
        unit("udisks2.service", "Disk Manager", sys, Active, "running", Enabled),
        unit("upower.service", "Daemon for power management", sys, Active, "running", Enabled),
        unit("wpa_supplicant.service", "WPA supplicant", sys, Inactive, "dead", Disabled),
    ];
    // states that are not a value: the manager could not read them
    let mut unreadable =
        unit("demo-telemetry.service", "Demo telemetry (synthetic, state unreadable)", sys, Active, "running", Enabled);
    unreadable.active =
        Reading::missing_with(Unavailable::Error, "systemctl: could not read the unit state (synthetic)");
    unreadable.startup = Reading::missing_with(
        Unavailable::PermissionDenied,
        "the unit file state is readable only by root (synthetic)",
    );
    units.push(unreadable);
    let mut starting =
        unit("demo-warmup.service", "Demo cache warm-up (synthetic)", sys, ActiveState::Activating, "start", Enabled);
    starting.load = Reading::Value(LoadState::Loaded);
    units.push(starting);
    let user_units = vec![
        unit("dbus.service", "D-Bus User Message Bus", usr, Active, "running", Static),
        unit("demo-sync.service", "Demo cloud sync (synthetic)", usr, Failed, "failed", Enabled),
        unit("gvfs-daemon.service", "Virtual filesystem service", usr, Active, "running", Static),
        unit("pipewire.service", "PipeWire Multimedia Service", usr, Active, "running", Enabled),
        unit("wireplumber.service", "Multimedia Service Session Manager", usr, Active, "running", Enabled),
        unit("xdg-desktop-portal.service", "Portal service", usr, Active, "running", Static),
    ];
    let find = |name: &str, list: &[ServiceUnit]| list.iter().find(|u| u.name == name).cloned();
    let mut fake = FakeServiceManager::new();
    let mk = |fake: FakeServiceManager, d: UnitDetails| fake.with_details(d);
    let g = |n: &str| find(n, &units).unwrap_or_else(|| unit(n, "", sys, Active, "running", Enabled));
    let u = g("NetworkManager.service");
    fake = mk(
        fake,
        details(
            &u,
            Some("/usr/lib/systemd/system/NetworkManager.service"),
            &["dbus.socket", "sysinit.target"],
            &["network.target"],
            &["network-pre.target", "dbus.service"],
            &["multi-user.target"],
            res(Some(41_500_000), Some(38.4), Some(4)),
            Reading::Value(0),
            Some(1204),
            "success",
        ),
    );
    let u = g("sshd.service");
    fake = mk(
        fake,
        details(
            &u,
            Some("/usr/lib/systemd/system/sshd.service"),
            &["sshd-keygen.target"],
            &[],
            &["network.target", "sshd-keygen.target"],
            &["multi-user.target"],
            res(Some(8_800_000), Some(0.9), Some(1)),
            Reading::Value(0),
            Some(1388),
            "success",
        ),
    );
    let u = g("docker.service");
    fake = mk(
        fake,
        details(
            &u,
            Some("/usr/lib/systemd/system/docker.service"),
            &["docker.socket", "containerd.service"],
            &["network-online.target"],
            &["network-online.target", "docker.socket", "firewalld.service"],
            &["multi-user.target"],
            res(Some(212_000_000), Some(412.0), Some(37)),
            Reading::Value(1),
            Some(1650),
            "success",
        ),
    );
    let u = g("gdm.service");
    fake = mk(
        fake,
        details(
            &u,
            Some("/usr/lib/systemd/system/gdm.service"),
            &[],
            &["dbus.socket"],
            &["systemd-user-sessions.service", "plymouth-quit.service"],
            &["graphical.target"],
            res(Some(96_000_000), Some(120.5), Some(9)),
            Reading::Value(0),
            Some(1711),
            "success",
        ),
    );
    let u = g("demo-indexer.service");
    fake = mk(
        fake,
        details(
            &u,
            Some("/etc/systemd/system/demo-indexer.service"),
            &["local-fs.target"],
            &["network.target"],
            &["local-fs.target"],
            &["multi-user.target"],
            res(None, None, None),
            Reading::Value(5),
            None,
            "exit-code",
        ),
    );
    let u = g("demo-uploader.service");
    fake = mk(
        fake,
        details(
            &u,
            Some("/etc/systemd/system/demo-uploader.service"),
            &[],
            &["network-online.target"],
            &["network-online.target"],
            &["multi-user.target"],
            res(None, None, None),
            Reading::Value(3),
            None,
            "oom-kill",
        ),
    );
    let u = g("systemd-journald.service");
    fake = mk(
        fake,
        details(
            &u,
            Some("/usr/lib/systemd/system/systemd-journald.service"),
            &["systemd-journald.socket"],
            &[],
            &["systemd-journald.socket", "systemd-journald-dev-log.socket"],
            &["sysinit.target"],
            res(Some(31_000_000), Some(210.2), Some(1)),
            Reading::Value(0),
            Some(702),
            "success",
        ),
    );
    let u = g("bluetooth.service");
    fake = mk(
        fake,
        details(
            &u,
            Some("/usr/lib/systemd/system/bluetooth.service"),
            &[],
            &["dbus.service"],
            &["dbus.service"],
            &["bluetooth.target"],
            res(Some(5_100_000), Some(1.2), Some(1)),
            Reading::Unavailable(Missing::unsupported("NRestarts is not exposed by this systemd (synthetic)")),
            Some(1290),
            "success",
        ),
    );
    // a unit whose details cannot be read at all
    // (demo-warmup has no details entry: the panel then shows "not present")
    for (name, hist_n, hist_counter) in [("demo-indexer.service", 5_u64, 5_u64), ("demo-uploader.service", 3, 3)] {
        let mut events = Vec::new();
        for i in 0..hist_n as usize {
            let ago = 1_800 - (i as i64) * 240;
            events.push(log(
                now_ms,
                ago,
                Severity::Warning,
                name,
                &format!("Scheduled restart job, restart counter is at {}.", i + 1),
                i,
            ));
        }
        events.push(log(now_ms, 70, Severity::Error, name, "Failed with result 'exit-code'.", 90));
        fake = fake.with_history(
            sys,
            name,
            RestartHistory { n_restarts: Reading::Value(hist_n), journal_restart_counter: Some(hist_counter), events },
        );
    }
    fake = fake.with_history(
        sys,
        "docker.service",
        RestartHistory {
            n_restarts: Reading::Value(1),
            journal_restart_counter: Some(1),
            events: vec![log(
                now_ms,
                86_000,
                Severity::Info,
                "docker.service",
                "Scheduled restart job, restart counter is at 1.",
                0,
            )],
        },
    );
    fake = fake.with_history(
        sys,
        "sshd.service",
        RestartHistory { n_restarts: Reading::Value(0), journal_restart_counter: None, events: Vec::new() },
    );
    fake = fake.with_logs(
        sys,
        "demo-indexer.service",
        vec![
            log(now_ms, 1_900, Severity::Info, "demo-indexer.service", "Started Demo file indexer (synthetic).", 1),
            log(now_ms, 1_880, Severity::Warning, "demo-indexer.service", "index shard 14 is corrupt, rebuilding", 2),
            log(
                now_ms,
                1_700,
                Severity::Error,
                "demo-indexer.service",
                "demo-indexer: cannot open /var/lib/demo-indexer/shard-14.db: input/output error",
                3,
            ),
            log(
                now_ms,
                1_699,
                Severity::Error,
                "demo-indexer.service",
                "demo-indexer.service: Main process exited, code=exited, status=1/FAILURE",
                4,
            ),
            log(
                now_ms,
                1_698,
                Severity::Error,
                "demo-indexer.service",
                "demo-indexer.service: Failed with result 'exit-code'.",
                5,
            ),
            log(
                now_ms,
                610,
                Severity::Error,
                "demo-indexer.service",
                "demo-indexer.service: Start request repeated too quickly.",
                6,
            ),
        ],
    );
    fake = fake.with_logs(
        sys,
        "sshd.service",
        vec![
            log(now_ms, 7_200, Severity::Info, "sshd.service", "Server listening on 0.0.0.0 port 22.", 1),
            log(
                now_ms,
                3_100,
                Severity::Notice,
                "sshd.service",
                "Invalid user demo-guest from 192.0.2.7 port 41022 (documentation address, synthetic)",
                2,
            ),
        ],
    );
    // the journal is not installed for this unit: the tool-absent state
    fake = fake.with_logs(sys, "docker.service", Vec::new());
    // every other unit gets generic, deterministic details so the table has numbers to show
    let have: std::collections::HashSet<String> = [
        "NetworkManager.service",
        "sshd.service",
        "docker.service",
        "gdm.service",
        "demo-indexer.service",
        "demo-uploader.service",
        "systemd-journald.service",
        "bluetooth.service",
    ]
    .iter()
    .map(|s| (*s).to_string())
    .collect();
    for u in units.iter().chain(user_units.iter()) {
        if have.contains(&u.name) {
            continue;
        }
        let h = u.name.bytes().fold(7_u64, |a, b| a.wrapping_mul(31).wrapping_add(u64::from(b)));
        let up = matches!(u.active.value(), Some(ActiveState::Active | ActiveState::Activating));
        let accounting = up && u.sub.value().is_some_and(|s| s == "running");
        let resources = if accounting {
            res(Some(3_000_000 + (h % 90) * 1_048_576), Some((h % 700) as f64 / 10.0), Some(1 + h % 12))
        } else {
            res(None, None, None)
        };
        let after: &[&str] = &["basic.target"];
        let wanted: &[&str] =
            if matches!(u.startup.value(), Some(StartupState::Enabled)) { &["multi-user.target"] } else { &[] };
        let pid = accounting.then_some(1000 + (h % 5000) as u32);
        let result = if is_failed_unit(u) { "exit-code" } else { "success" };
        fake = fake.with_details(details(
            u,
            Some(&format!("/usr/lib/systemd/system/{}", u.name)),
            &[],
            &[],
            after,
            wanted,
            resources,
            Reading::Value(if is_failed_unit(u) { 2 } else { 0 }),
            pid,
            result,
        ));
    }
    for u in units.into_iter().chain(user_units) {
        fake = fake.with_unit(u);
    }
    ManagerBackend::demo(Arc::new(fake))
}
