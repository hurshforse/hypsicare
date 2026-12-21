//! Prints this machine's real storage map, an unprivileged health view of each physical disk and the
//! board evidence snapshot. Read-only: it never runs pkexec, never starts a self-test and uses
//! `smartctl -n standby` so sleeping drives are not woken.

use hypsicare_core::{CancelToken, Reading, RealCommandRunner, SysRoot};
use hypsicare_health::HEALTH_DISCLAIMER;
use hypsicare_health::board::{BOARD_DISCLAIMER, BoardCollector, SensorKind, board_findings};
use hypsicare_health::smart::{FindingContext, HealthReader, assess_drive};
use hypsicare_health::storage::{StatvfsProvider, scan_storage};

fn fmt<T: std::fmt::Display>(r: &Reading<T>) -> String {
    match r {
        Reading::Value(v) => v.to_string(),
        Reading::Unavailable(m) => format!("<{m}>"),
    }
}

fn main() {
    let root = SysRoot::real();
    let map = scan_storage(&root, &StatvfsProvider);
    println!("== storage map ==");
    print!("{}", map.render_tree());
    println!(
        "({} idle loop/ram devices hidden, {} other mounts)",
        map.hidden_idle_virtual_devices,
        map.other_mounts.len()
    );

    println!("\n== unprivileged health view ==");
    let runner = RealCommandRunner::new();
    let reader = HealthReader::new(&root, &runner);
    let cancel = CancelToken::new();
    for d in map.devices.iter().filter(|d| d.class.is_physical()) {
        let rep = reader.read(&d.name, &cancel);
        println!("-- {} ({})", d.name, d.class.label());
        for a in &rep.attempts {
            println!("   ran: {}  -> {}", a.argv.join(" "), a.outcome);
        }
        match &rep.health {
            Reading::Value(h) => {
                println!(
                    "   assessment: {:?}  temp: {}  power-on h: {}",
                    h.assessment,
                    fmt(&h.temperature_c),
                    fmt(&h.power_on_hours)
                );
                for f in assess_drive(h, &FindingContext { previous: None, hwmon: rep.hwmon.value() }) {
                    println!("   finding [{:?}/{:?}] {}", f.severity, f.confidence, f.title);
                }
            }
            Reading::Unavailable(m) => println!("   health: {m}"),
        }
        if let Some(u) = &rep.unlock {
            println!("   would be unlocked by (NOT run): {}", u.display());
        }
        println!("   hwmon temperature (no tool needed): {}", fmt(&rep.hwmon.clone().and_then(|t| t.composite_c)));
        println!("   best temperature: {}", fmt(&rep.temperature_c));
    }
    println!("\n{HEALTH_DISCLAIMER}");

    println!("\n== board ==");
    let snap = BoardCollector::new(&root).snapshot();
    for line in snap.coverage() {
        println!("   {line}");
    }
    if let Reading::Value(h) = &snap.hwmon {
        for (kind, chans) in h.grouped() {
            println!("   {}:", kind.heading());
            for (chip, ch) in chans {
                let unit = match kind {
                    SensorKind::Temperature => "C",
                    SensorKind::Fan => "RPM",
                    SensorKind::Voltage => "V",
                    SensorKind::Power => "W",
                    SensorKind::Current => "A",
                };
                println!(
                    "     {}/{} = {} {unit}  [{:?}: {}]",
                    chip.name,
                    ch.display_name,
                    fmt(&ch.value),
                    ch.mapping_confidence,
                    ch.mapping_note
                );
            }
        }
    }
    let findings = board_findings(&snap, None);
    println!("   board findings: {}", if findings.is_empty() { "none".to_string() } else { String::new() });
    for f in findings {
        println!("   [{:?}/{:?}] {}", f.severity, f.confidence, f.title);
    }
    println!("\n{BOARD_DISCLAIMER}");
}
