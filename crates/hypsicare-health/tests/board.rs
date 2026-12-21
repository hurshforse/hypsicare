//! Board evidence: hwmon grouping, EDAC, AER, machine-check, findings, event correlation.
#![allow(clippy::unwrap_used)]

mod common;

use common::*;
use hypsicare_core::{
    Confidence, Event, EventOrigin, EventSource, EventTag, Reading, Severity, Timestamp, Unavailable,
};
use hypsicare_health::board::{
    BOARD_DISCLAIMER, BoardCollector, SensorKind, board_findings, read_aer, read_edac, read_hwmon,
};

fn hwmon_tree(fx: &Fx) {
    // k10temp (authoritative labels)
    fx.put("/sys/class/hwmon/hwmon2/name", "k10temp\n");
    fx.put("/sys/class/hwmon/hwmon2/temp1_input", "62500\n");
    fx.put("/sys/class/hwmon/hwmon2/temp1_label", "Tctl\n");
    fx.put("/sys/class/hwmon/hwmon2/temp3_input", "51000\n");
    fx.put("/sys/class/hwmon/hwmon2/temp3_label", "Tccd1\n");
    fx.link_to("/sys/class/hwmon/hwmon2/device", "/sys/devices/pci0000:00/0000:00:18.3");
    // Super-I/O with unlabelled voltages, fans, a faulty sensor, an alarm.
    let sio = "/sys/class/hwmon/hwmon5";
    fx.put(&format!("{sio}/name"), "nct6798\n");
    fx.put(&format!("{sio}/in0_input"), "12096\n"); // 12.096 V
    fx.put(&format!("{sio}/in1_input"), "1008\n");
    fx.put(&format!("{sio}/in2_input"), "3312\n");
    fx.put(&format!("{sio}/in3_input"), "7900\n"); // matches no nominal rail
    fx.put(&format!("{sio}/in4_input"), "4999\n");
    fx.put(&format!("{sio}/in4_label"), "+5V\n");
    fx.put(&format!("{sio}/in5_input"), "3300\n");
    fx.put(&format!("{sio}/in5_alarm"), "1\n");
    fx.put(&format!("{sio}/fan1_input"), "1180\n");
    fx.put(&format!("{sio}/fan1_label"), "CPU Fan\n");
    fx.put(&format!("{sio}/fan2_input"), "0\n");
    fx.put(&format!("{sio}/temp1_input"), "34000\n");
    fx.put(&format!("{sio}/temp1_label"), "SYSTIN\n");
    fx.put(&format!("{sio}/temp1_max"), "80000\n");
    fx.put(&format!("{sio}/temp1_crit"), "90000\n");
    fx.put(&format!("{sio}/temp2_input"), "95000\n");
    fx.put(&format!("{sio}/temp2_label"), "CPUTIN\n");
    fx.put(&format!("{sio}/temp2_crit"), "90000\n");
    fx.put(&format!("{sio}/temp3_input"), "-128000\n");
    fx.put(&format!("{sio}/temp3_fault"), "1\n");
    fx.put(&format!("{sio}/power1_input"), "45500000\n");
    fx.put(&format!("{sio}/curr1_input"), "2500\n");
    fx.link_to(&format!("{sio}/device"), "/sys/devices/platform/nct6775.656");
    // Two identical chip names: ids must come from the device, not hwmonN.
    for (h, dev) in [("hwmon7", "0000:03:00.0"), ("hwmon8", "0000:04:00.0")] {
        fx.put(&format!("/sys/class/hwmon/{h}/name"), "nvme\n");
        fx.put(&format!("/sys/class/hwmon/{h}/temp1_input"), "30000\n");
        fx.link_to(&format!("/sys/class/hwmon/{h}/device"), &format!("/sys/devices/pci0000:00/{dev}/nvme/nvme9"));
    }
    // A chip that fails to read: ENODATA-style, here a directory where a file is expected.
    fx.put("/sys/class/hwmon/hwmon9/name", "weird\n");
    fx.put("/sys/class/hwmon/hwmon9/fan1_input", "not a number\n");
}

#[test]
fn hwmon_groups_labels_and_uncertain_rails() {
    let fx = Fx::new();
    hwmon_tree(&fx);
    let snap = read_hwmon(&fx.root).into_value().expect("hwmon");
    let groups = snap.grouped();
    assert_eq!(groups.iter().map(|g| g.0).collect::<Vec<_>>(), SensorKind::ALL.to_vec());
    let chip = |id: &str| {
        snap.chips
            .iter()
            .find(|c| c.id == id)
            .unwrap_or_else(|| panic!("{id}: {:?}", snap.chips.iter().map(|c| &c.id).collect::<Vec<_>>()))
    };

    let k = chip("k10temp");
    assert_eq!(k.bus, "pci");
    let tctl = &k.channels[0];
    assert_eq!(tctl.display_name, "Tctl");
    assert_eq!(tctl.value, Reading::Value(62.5));
    assert_eq!(tctl.mapping_confidence, Confidence::Verified);
    assert_eq!(tctl.metric.as_str(), "hwmon.k10temp.tctl");

    let n = chip("nct6798");
    assert_eq!(n.bus, "platform");
    let v: Vec<_> = n.channels.iter().filter(|c| c.kind == SensorKind::Voltage).collect();
    let in0 = v.iter().find(|c| c.index == 0).unwrap();
    assert_eq!(in0.value, Reading::Value(12.096));
    assert_eq!(in0.mapping_confidence, Confidence::Uncertain);
    let g = in0.rail_guess.as_ref().expect("12 V rail guess");
    assert_eq!(g.nominal_volts, 12.0);
    assert_eq!(g.confidence, Confidence::Uncertain);
    assert!(g.note.contains("Guess only"));
    assert!(v.iter().find(|c| c.index == 3).unwrap().rail_guess.is_none(), "7.9 V is near no rail");
    let in4 = v.iter().find(|c| c.index == 4).unwrap();
    assert_eq!(in4.display_name, "+5V");
    assert!(in4.rail_guess.is_none(), "a driver label needs no guess");
    assert_eq!(in4.mapping_confidence, Confidence::Suspected);
    let fan = n.channels.iter().find(|c| c.kind == SensorKind::Fan && c.index == 1).unwrap();
    assert_eq!((fan.display_name.as_str(), fan.value.clone()), ("CPU Fan", Reading::Value(1180.0)));
    let pw = n.channels.iter().find(|c| c.kind == SensorKind::Power).unwrap();
    assert_eq!(pw.value, Reading::Value(45.5));
    let cur = n.channels.iter().find(|c| c.kind == SensorKind::Current).unwrap();
    assert_eq!(cur.value, Reading::Value(2.5));
    let faulty = n.channels.iter().find(|c| c.kind == SensorKind::Temperature && c.index == 3).unwrap();
    assert_eq!(faulty.value.missing_reason().unwrap().kind, Unavailable::Error, "a sensor fault is not -128 degrees");

    // Duplicate chip names are told apart by device, stable across hwmonN renumbering.
    let ids: Vec<&str> = snap.chips.iter().map(|c| c.id.as_str()).collect();
    assert!(ids.contains(&"nvme_nvme9") || ids.iter().any(|i| i.starts_with("nvme_")), "{ids:?}");
    let nvme_ids: Vec<_> = snap.chips.iter().filter(|c| c.name == "nvme").map(|c| c.id.clone()).collect();
    assert_eq!(nvme_ids.len(), 2);
    assert_ne!(nvme_ids[0], nvme_ids[1]);
    // A malformed reading is an Error reading, not zero.
    let weird = chip("weird");
    assert_eq!(weird.channels[0].value.missing_reason().unwrap().kind, Unavailable::Error);
    // Metric ids are unique and well formed.
    let mut all: Vec<String> =
        snap.chips.iter().flat_map(|c| c.channels.iter().map(|ch| ch.metric.0.clone())).collect();
    assert!(all.iter().all(|m| hypsicare_core::MetricId::new(m.clone()).is_well_formed()), "{all:?}");
    let n_all = all.len();
    all.sort();
    all.dedup();
    assert_eq!(all.len(), n_all, "metric ids must be unique");
    // Descriptors and samples line up.
    let descs = snap.descriptors();
    assert_eq!(descs.len(), n_all);
    let samples = snap.samples(Timestamp::new(5, 6));
    assert_eq!(samples.len(), n_all);
    assert!(samples.iter().any(|s| s.value.is_unavailable()));
}

#[test]
fn hwmon_absent_is_not_present() {
    let fx = Fx::new();
    assert_eq!(read_hwmon(&fx.root).missing_reason().unwrap().kind, Unavailable::NotPresent);
    fx.mkdir("/sys/class/hwmon");
    assert_eq!(read_hwmon(&fx.root).missing_reason().unwrap().kind, Unavailable::NotPresent);
}

fn edac_tree(fx: &Fx) {
    let mc = "/sys/devices/system/edac/mc/mc0";
    fx.put(&format!("{mc}/mc_name"), "Zen3 Rev. UMC\n");
    fx.put(&format!("{mc}/size_mb"), "32768\n");
    fx.put(&format!("{mc}/seconds_since_reset"), "86400\n");
    fx.put(&format!("{mc}/ce_count"), "3\n");
    fx.put(&format!("{mc}/ue_count"), "1\n");
    fx.put(&format!("{mc}/ce_noinfo_count"), "0\n");
    fx.put(&format!("{mc}/ue_noinfo_count"), "0\n");
    fx.put(&format!("{mc}/dimm0/dimm_label"), "CPU_SrcID#0_Chan#1_DIMM#0\n");
    fx.put(&format!("{mc}/dimm0/dimm_ce_count"), "3\n");
    fx.put(&format!("{mc}/dimm0/dimm_ue_count"), "1\n");
    fx.put(&format!("{mc}/dimm0/size"), "16384\n");
    fx.put(&format!("{mc}/dimm0/dimm_mem_type"), "Unbuffered-DDR4\n");
    fx.put(&format!("{mc}/dimm1/dimm_ce_count"), "0\n");
    fx.put(&format!("{mc}/dimm1/dimm_ue_count"), "0\n");
    fx.put(&format!("{mc}/csrow0/ce_count"), "3\n");
    fx.put(&format!("{mc}/csrow0/ue_count"), "1\n");
    fx.put(&format!("{mc}/csrow0/ch0_ce_count"), "2\n");
    fx.put(&format!("{mc}/csrow0/ch1_ce_count"), "1\n");
    fx.put(&format!("{mc}/csrow0/size_mb"), "16384\n");
}

fn aer_tree(fx: &Fx) {
    let ok = "RxErr 0\nBadTLP 0\nBadDLLP 0\nRollover 0\nTimeout 0\nNonFatalErr 0\nCorrIntErr 0\nHeaderOF 0\nTOTAL_ERR_COR 0\n";
    let noisy = "RxErr 0\nBadTLP 14\nBadDLLP 2\nRollover 0\nTimeout 1\nNonFatalErr 0\nCorrIntErr 0\nHeaderOF 0\nTOTAL_ERR_COR 17\n";
    let zero_nf = "Undefined 0\nDLP 0\nSDES 0\nTLP 0\nFCP 0\nCmpltTO 0\nCmpltAbrt 0\nUnxCmplt 0\nRxOF 0\nMalfTLP 0\nECRC 0\nUnsupReq 0\nACSViol 0\nUncorrIntErr 0\nBlockedTLP 0\nAtomicOpBlocked 0\nTLPBlockedErr 0\nPoisonTLPBlocked 0\nTOTAL_ERR_NONFATAL 0\n";
    let fatal = "Undefined 0\nDLP 1\nSDES 0\nTLP 0\nFCP 0\nCmpltTO 0\nCmpltAbrt 0\nUnxCmplt 0\nRxOF 0\nMalfTLP 0\nECRC 0\nUnsupReq 0\nACSViol 0\nUncorrIntErr 0\nBlockedTLP 0\nAtomicOpBlocked 0\nTLPBlockedErr 0\nPoisonTLPBlocked 0\nTOTAL_ERR_FATAL 1\n";
    let zero_fatal = fatal.replace("DLP 1", "DLP 0").replace("TOTAL_ERR_FATAL 1", "TOTAL_ERR_FATAL 0");
    for (addr, class, cor, nf, fa) in [
        ("0000:01:00.0", "0x010802", noisy, zero_nf, zero_fatal.as_str()),
        ("0000:00:01.1", "0x060400", ok, zero_nf, fatal),
    ] {
        let p = format!("/sys/bus/pci/devices/{addr}");
        fx.put(&format!("{p}/aer_dev_correctable"), cor);
        fx.put(&format!("{p}/aer_dev_nonfatal"), nf);
        fx.put(&format!("{p}/aer_dev_fatal"), fa);
        fx.put(&format!("{p}/class"), &format!("{class}\n"));
        fx.put(&format!("{p}/vendor"), "0x144d\n");
        fx.put(&format!("{p}/device"), "0xa80a\n");
    }
    fx.put("/sys/bus/pci/devices/0000:00:01.1/aer_rootport_total_err_cor", "4\n");
    fx.put("/sys/bus/pci/devices/0000:00:01.1/aer_rootport_total_err_nonfatal", "0\n");
    fx.put("/sys/bus/pci/devices/0000:00:01.1/aer_rootport_total_err_fatal", "1\n");
    fx.put("/sys/bus/pci/devices/0000:00:14.0/class", "0x0c0330\n"); // no AER files
}

fn mce_tree(fx: &Fx, mce: u64, dfr: u64) {
    fx.put(
        "/proc/interrupts",
        &format!("            CPU0       CPU1\n  0:         10          0   IO-APIC   2-edge      timer\n TRM:          0          0  Thermal event interrupts\n THR:          0          0  Threshold APIC interrupts\n DFR:          {dfr}          0  Deferred Error APIC interrupts\n MCE:          {mce}          0  Machine check exceptions\n MCP:         18         18  Machine check polls\n"),
    );
    fx.mkdir("/sys/devices/system/machinecheck/machinecheck0/bank0");
    fx.mkdir("/sys/devices/system/machinecheck/machinecheck0/bank1");
    fx.mkdir("/sys/devices/system/machinecheck/machinecheck1");
    fx.put("/sys/devices/system/machinecheck/machinecheck0/check_interval", "300\n");
    fx.put("/sys/devices/system/machinecheck/machinecheck0/ignore_ce", "0\n");
}

#[test]
fn edac_counters_per_dimm_and_csrow() {
    let fx = Fx::new();
    edac_tree(&fx);
    let e = read_edac(&fx.root).into_value().unwrap();
    assert_eq!(e.controllers.len(), 1);
    let c = &e.controllers[0];
    assert_eq!((c.name.as_str(), c.index), ("mc0", 0));
    assert_eq!(c.ce_count, Reading::Value(3));
    assert_eq!(c.ue_count, Reading::Value(1));
    assert_eq!(c.dimms.len(), 2);
    assert_eq!(c.dimms[0].label.value().map(String::as_str), Some("CPU_SrcID#0_Chan#1_DIMM#0"));
    assert!(c.dimms[1].label.is_unavailable());
    assert_eq!(c.csrows[0].channel_ce, vec![(0, Reading::Value(2)), (1, Reading::Value(1))]);
}

#[test]
fn edac_without_controller_is_not_present_with_honest_detail() {
    let fx = Fx::new();
    fx.mkdir("/sys/devices/system/edac/mc/power");
    let r = read_edac(&fx.root);
    let m = r.missing_reason().unwrap();
    assert_eq!(m.kind, Unavailable::NotPresent);
    assert!(m.detail.contains("does not show the memory is healthy"));
    assert_eq!(read_edac(&Fx::new().root).missing_reason().unwrap().kind, Unavailable::NotPresent);
}

#[test]
fn aer_and_machine_check_snapshot_and_findings() {
    let fx = Fx::new();
    edac_tree(&fx);
    aer_tree(&fx);
    mce_tree(&fx, 1, 0);
    fx.put("/var/lib/rasdaemon/ras-mc_event.db", "");
    fx.put("/usr/sbin/rasdaemon", "");
    hwmon_tree(&fx);
    let snap = BoardCollector::new(&fx.root).snapshot_at(Some(Timestamp::new(1_000, 0)));

    let a = read_aer(&fx.root).into_value().unwrap();
    assert_eq!(a.devices.len(), 2);
    assert_eq!(a.devices_without_aer, 1);
    let nvme = a.devices.iter().find(|d| d.address == "0000:01:00.0").unwrap();
    assert_eq!(nvme.class_name.as_deref(), Some("NVMe controller"));
    assert_eq!(nvme.correctable.value().unwrap().effective_total(), 17);
    assert_eq!(nvme.correctable.value().unwrap().non_zero(), vec![("BadTLP", 14), ("BadDLLP", 2), ("Timeout", 1)]);
    let rp = a.devices.iter().find(|d| d.address == "0000:00:01.1").unwrap();
    assert_eq!(rp.rootport_totals.as_ref().unwrap().2, Reading::Value(1));
    assert!(nvme.rootport_totals.is_none());

    let m = &snap.machine_check;
    assert_eq!(m.counts.exceptions, Reading::Value(1));
    assert_eq!(m.counts.polls, Reading::Value(36));
    assert_eq!(m.sysfs_cpus, Reading::Value(2));
    assert_eq!(m.banks, Reading::Value(2));
    assert_eq!(m.check_interval_s, Reading::Value(300));
    assert!(m.tools.rasdaemon_installed && m.tools.rasdaemon_database && !m.tools.mcelog_installed);

    let f = board_findings(&snap, None);
    let id = |s: &str| {
        f.iter()
            .find(|x| x.id.contains(s))
            .unwrap_or_else(|| panic!("no {s}: {:?}", f.iter().map(|x| &x.id).collect::<Vec<_>>()))
    };
    assert_eq!(id("edac.mc0.ue").severity, Severity::Error);
    assert!(id("edac.mc0.ue").evidence[0].description.contains("CPU_SrcID#0_Chan#1_DIMM#0"));
    assert_eq!(id("edac.mc0.ce").severity, Severity::Notice);
    assert_eq!(id("0000_00_01_1.fatal").severity, Severity::Error);
    let cor = id("0000_01_00_0.correctable");
    assert_eq!(cor.confidence, Confidence::Uncertain, "no baseline: correctable counts alone are weak");
    assert!(cor.title.contains("evidence worth investigating"));
    assert!(cor.missing.iter().any(|x| x.contains("no earlier snapshot")));
    assert_eq!(id("mce.exceptions").severity, Severity::Error);
    assert!(f.iter().all(|x| x.confidence != Confidence::Verified), "board evidence is never Verified");
    assert!(f.iter().all(|x| x.summary.contains("evidence worth investigating")));
    // hwmon: alarm on a channel, a temperature past its driver-reported crit; rail guesses never raise findings.
    assert!(f.iter().any(|x| x.id.contains("board.hwmon.nct6798") && x.id.ends_with("alarm")));
    let crit = f.iter().find(|x| x.id.ends_with("over_crit")).expect("CPUTIN 95 C >= crit 90 C");
    assert!(crit.title.contains("driver-reported"));
    assert!(f.iter().all(|x| !x.id.contains("hwmon.nct6798.in0")), "no finding from an uncertain rail mapping");
    // No finding mentions certification claims.
    for x in &f {
        let t = format!("{} {}", x.title, x.summary).to_lowercase();
        assert!(!t.contains("faulty ram") && !t.contains("bad motherboard") && !t.contains("is broken"), "{t}");
    }
    assert!(BOARD_DISCLAIMER.contains("not a certification"));
    assert!(snap.coverage().iter().any(|c| c.starts_with("EDAC: 1 memory controller")));

    // Trend: previous snapshot with fewer errors upgrades correctable to Warning and notes the increase.
    let mut prev = snap.clone();
    if let Reading::Value(a) = &mut prev.aer {
        for d in &mut a.devices {
            if d.address == "0000:01:00.0" {
                d.correctable = hypsicare_health::board::parse_aer_counters("BadTLP 4\nTOTAL_ERR_COR 4\n");
            }
        }
    }
    let f2 = board_findings(&snap, Some(&prev));
    let cor = f2.iter().find(|x| x.id.contains("0000_01_00_0.correctable")).unwrap();
    assert_eq!(cor.severity, Severity::Warning);
    assert!(cor.title.contains("still rising"));
    assert_eq!(cor.confidence, Confidence::Suspected);
}

#[test]
fn quiet_machine_produces_no_findings_but_states_coverage() {
    let fx = Fx::new();
    mce_tree(&fx, 0, 0);
    fx.mkdir("/sys/devices/system/edac/mc");
    let snap = BoardCollector::new(&fx.root).snapshot_at(None);
    assert!(board_findings(&snap, None).is_empty());
    let cov = snap.coverage().join("\n");
    assert!(cov.contains("EDAC:") && cov.contains("cannot be observed"), "{cov}");
    assert!(cov.contains("PCIe AER:"));
    assert!(snap.edac.is_unavailable() && snap.aer.is_unavailable());
}

#[test]
fn events_fill_last_seen() {
    let fx = Fx::new();
    edac_tree(&fx);
    aer_tree(&fx);
    mce_tree(&fx, 0, 0);
    let mut snap = BoardCollector::new(&fx.root).snapshot_at(None);
    let mk = |ms: i64, msg: &str, tag: Option<EventTag>, loc: &str| {
        let mut e = Event::new(
            Timestamp::new(ms, 0),
            Severity::Warning,
            EventSource::Kernel,
            msg,
            EventOrigin::new("kmsg", loc),
        );
        if let Some(t) = tag {
            e.tags.push(t);
        }
        e
    };
    let events = vec![
        mk(
            10,
            "EDAC MC0: 1 CE on mc#0csrow#0channel#1 (csrow:0 channel:1 page:0x1 offset:0x0 grain:64)",
            Some(EventTag::Edac),
            "k:1",
        ),
        mk(30, "EDAC MC0: 1 CE again", None, "k:3"),
        mk(20, "EDAC MC1: 1 CE on another controller", None, "k:2"),
        mk(40, "pcieport 0000:00:01.1: AER: Corrected error received: 0000:01:00.0", Some(EventTag::PcieAer), "k:4"),
        mk(50, "mce: [Hardware Error]: Machine check events logged", Some(EventTag::Mce), "k:5"),
        mk(60, "unrelated: nothing here 0000:ff:ff.f", None, "k:6"),
    ];
    snap.correlate_events(&events);
    let c = &snap.edac.value().unwrap().controllers[0];
    assert_eq!(c.last_seen.as_ref().map(|l| l.ts.wall_ms), Some(30), "latest MC0 event wins, MC1 ignored");
    assert_eq!(c.last_seen.as_ref().unwrap().origin.locator, "k:3");
    let a = snap.aer.value().unwrap();
    assert_eq!(
        a.devices.iter().find(|d| d.address == "0000:01:00.0").unwrap().last_seen.as_ref().map(|l| l.ts.wall_ms),
        Some(40)
    );
    assert!(
        a.devices.iter().find(|d| d.address == "0000:00:01.1").is_some_and(|d| d.last_seen.is_some()),
        "the root port named in the message"
    );
    assert_eq!(snap.machine_check.last_seen.as_ref().map(|l| l.ts.wall_ms), Some(50));
    // last-seen events become evidence references in findings
    let f = board_findings(&snap, None);
    let ue = f.iter().find(|x| x.id.ends_with("edac.mc0.ue")).unwrap();
    assert!(ue.evidence[0].events.is_empty(), "only CE messages were seen: they must not be cited for the UE finding");
    let ce = f.iter().find(|x| x.id.ends_with("edac.mc0.ce")).unwrap();
    assert_eq!(ce.evidence[0].events.len(), 1);
    assert_eq!(ce.evidence[0].events[0].locator, "k:3");
}

fn kev(ms: i64, msg: &str) -> Event {
    Event::new(
        Timestamp::new(ms, 0),
        Severity::Notice,
        EventSource::Kernel,
        msg,
        EventOrigin::new("kmsg", format!("k:{ms}")),
    )
}

#[test]
fn boot_and_driver_load_messages_never_become_last_seen_evidence() {
    let fx = Fx::new();
    edac_tree(&fx);
    aer_tree(&fx);
    mce_tree(&fx, 1, 0);
    let mut snap = BoardCollector::new(&fx.root).snapshot_at(None);
    snap.correlate_events(&[
        kev(1, "EDAC MC0: Giving out device to module amd64_edac controller F19h: DRAM ECC enabled."),
        kev(2, "pcieport 0000:00:01.1: AER: enabled with IRQ 28"),
        kev(3, "pcieport 0000:00:01.1: PME: Signaling with IRQ 28"),
        kev(4, "mce: CPU0: Thermal monitoring enabled (TM1)"),
        kev(5, "MCE: In-kernel MCE decoding enabled."),
    ]);
    let c = &snap.edac.value().unwrap().controllers[0];
    assert!(c.last_seen.is_none() && c.last_ce_seen.is_none() && c.last_ue_seen.is_none());
    for d in &snap.aer.value().unwrap().devices {
        assert!(d.last_seen.is_none(), "{}", d.address);
    }
    assert!(snap.machine_check.last_seen.is_none());
    for f in board_findings(&snap, None) {
        assert!(f.evidence.iter().all(|e| e.events.is_empty()), "{}: cites a non-error event", f.id);
        assert!(!f.evidence.iter().any(|e| e.description.contains("last matching kernel event")), "{}", f.id);
    }
}

#[test]
fn ce_ue_and_aer_severities_keep_separate_last_seen() {
    let fx = Fx::new();
    edac_tree(&fx);
    aer_tree(&fx);
    mce_tree(&fx, 1, 0);
    let mut snap = BoardCollector::new(&fx.root).snapshot_at(None);
    snap.correlate_events(&[
        kev(10, "EDAC MC0: 1 UE memory read error on CPU_SrcID#0_Chan#1_DIMM#0 (mc#0)"),
        kev(20, "EDAC MC0: 2 CE memory read error on CPU_SrcID#0_Chan#1_DIMM#0"),
        kev(30, "pcieport 0000:00:01.1: AER: Uncorrected (Fatal) error received: 0000:00:01.1"),
        kev(40, "pcieport 0000:00:01.1: AER: Corrected error received: 0000:01:00.0"),
        kev(50, "nvme 0000:01:00.0: PCIe Bus Error: severity=Uncorrected (Non-Fatal), type=Transaction Layer"),
        kev(60, "mce: [Hardware Error]: Machine check events logged"),
    ]);
    let c = &snap.edac.value().unwrap().controllers[0];
    assert_eq!(c.last_ue_seen.as_ref().unwrap().ts.wall_ms, 10);
    assert_eq!(c.last_ce_seen.as_ref().unwrap().ts.wall_ms, 20);
    assert_eq!(c.last_seen.as_ref().unwrap().ts.wall_ms, 20);
    let a = snap.aer.value().unwrap();
    let rp = a.devices.iter().find(|d| d.address == "0000:00:01.1").unwrap();
    assert_eq!(rp.last_fatal_seen.as_ref().unwrap().ts.wall_ms, 30);
    // The root port also names itself in the "Corrected error received" line (event 40).
    assert_eq!(rp.last_correctable_seen.as_ref().unwrap().ts.wall_ms, 40);
    assert!(rp.last_nonfatal_seen.is_none());
    let nv = a.devices.iter().find(|d| d.address == "0000:01:00.0").unwrap();
    assert_eq!(nv.last_correctable_seen.as_ref().unwrap().ts.wall_ms, 40);
    assert_eq!(nv.last_nonfatal_seen.as_ref().unwrap().ts.wall_ms, 50);
    assert!(nv.last_fatal_seen.is_none());
    let f = board_findings(&snap, None);
    let loc = |id: &str| f.iter().find(|x| x.id.contains(id)).unwrap().evidence[0].events[0].locator.clone();
    assert_eq!(loc("edac.mc0.ue"), "k:10");
    assert_eq!(loc("edac.mc0.ce"), "k:20");
    assert_eq!(loc("0000_00_01_1.fatal"), "k:30");
    assert_eq!(loc("0000_01_00_0.correctable"), "k:40");
    assert_eq!(loc("mce.exceptions"), "k:60");
}

#[test]
fn first_time_corrected_errors_are_new_not_repeated() {
    use hypsicare_core::Novelty;
    let fx = Fx::new();
    edac_tree(&fx);
    let snap = BoardCollector::new(&fx.root).snapshot_at(None);
    let mut prev = snap.clone();
    if let Reading::Value(e) = &mut prev.edac {
        e.controllers[0].ce_count = Reading::Value(0);
        e.controllers[0].ue_count = Reading::Value(0);
    }
    let f = board_findings(&snap, Some(&prev));
    assert_eq!(f.iter().find(|x| x.id.ends_with("edac.mc0.ce")).unwrap().novelty, Novelty::New);
    assert_eq!(f.iter().find(|x| x.id.ends_with("edac.mc0.ue")).unwrap().novelty, Novelty::New);
    let f = board_findings(&snap, Some(&snap));
    assert_eq!(f.iter().find(|x| x.id.ends_with("edac.mc0.ce")).unwrap().novelty, Novelty::Repeated);
}

#[test]
fn machine_check_counts_are_keyed_by_cpu_number_when_cpus_are_offline() {
    let fx = Fx::new();
    // CPU1 is offline: the columns are CPU0 CPU2 CPU3.
    fx.put(
        "/proc/interrupts",
        "            CPU0       CPU2       CPU3\n MCE:          0          3          0  Machine check exceptions\n MCP:          1          1          1  Machine check polls\n",
    );
    let snap = BoardCollector::new(&fx.root).snapshot_at(None);
    assert_eq!(snap.machine_check.counts.exceptions_per_cpu, Reading::Value(vec![(0, 0), (2, 3), (3, 0)]));
    let f = board_findings(&snap, None);
    let m = f.iter().find(|x| x.id.ends_with("mce.exceptions")).unwrap();
    assert!(
        m.evidence[0].description.contains("cpu2=3") && !m.evidence[0].description.contains("cpu1"),
        "{}",
        m.evidence[0].description
    );
    // No header: counts cannot be attributed; the total is still read.
    fx.put("/proc/interrupts", " MCE: 0 3 0 Machine check exceptions\n");
    let c = read_machine_check_counts(&fx);
    assert_eq!(c.exceptions, Reading::Value(3));
    assert!(c.exceptions_per_cpu.is_unavailable());
}

fn read_machine_check_counts(fx: &Fx) -> hypsicare_health::board::MceCounts {
    hypsicare_health::board::read_machine_check(&fx.root).counts
}

#[test]
fn edac_rank_directories_are_read_like_dimms() {
    let fx = Fx::new();
    let mc = "/sys/devices/system/edac/mc/mc0";
    fx.put(&format!("{mc}/ce_count"), "2\n");
    fx.put(&format!("{mc}/ue_count"), "0\n");
    fx.put(&format!("{mc}/rank0/dimm_ce_count"), "2\n");
    fx.put(&format!("{mc}/rank0/dimm_ue_count"), "0\n");
    fx.put(&format!("{mc}/rank0/dimm_label"), "rank#0\n");
    fx.put(&format!("{mc}/rank1/dimm_ce_count"), "0\n");
    fx.put(&format!("{mc}/rank1/dimm_ue_count"), "0\n");
    let e = read_edac(&fx.root).into_value().unwrap();
    let c = &e.controllers[0];
    assert_eq!(c.dimms.iter().map(|d| d.name.as_str()).collect::<Vec<_>>(), vec!["rank0", "rank1"]);
    assert_eq!(c.dimms[0].ce_count, Reading::Value(2));
    let f = board_findings(&BoardCollector::new(&fx.root).snapshot_at(None), None);
    let ce = f.iter().find(|x| x.id.ends_with("edac.mc0.ce")).unwrap();
    assert!(ce.evidence[0].description.contains("rank#0 (2)"), "{}", ce.evidence[0].description);
}
