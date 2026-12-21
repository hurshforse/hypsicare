//! Exhaustive validation tables: hostile and valid inputs for arguments and devices, plus the full flow with fakes.
#![allow(clippy::unwrap_used)]

mod common;

use common::{FakeExec, FakeProbe, FakeTools, Harness, json};
use hypsicare_helper::args::{Allowed, Class, Invocation, MAX_ARG_LEN, Request, Verb, parse_args};
use hypsicare_helper::error::{ArgsError, DeviceNameError, HelperError, ProbeError};
use hypsicare_helper::names::{DeviceClass, DeviceName};
use hypsicare_helper::plan::{FIXED_ENV, OutputKind, Tool, plan_command, validate_request};
use hypsicare_helper::probe::{DevNum, NodeKind, NodeStat};

fn dev_err(s: &str) -> DeviceNameError {
    DeviceName::parse(s).unwrap_err()
}

#[test]
fn hostile_device_names_are_rejected_with_specific_errors() {
    use DeviceNameError as E;
    let long = "a".repeat(32);
    let table: Vec<(String, E)> = vec![
        (String::new(), E::Empty),
        (long, E::TooLong),
        ("../sda".into(), E::BadFirstChar),
        ("/dev/sda".into(), E::BadFirstChar),
        ("-o".into(), E::BadFirstChar),
        ("--help".into(), E::BadFirstChar),
        ("0sda".into(), E::BadFirstChar),
        (".hidden".into(), E::BadFirstChar),
        (" sda".into(), E::BadFirstChar),
        ("\nsda".into(), E::BadFirstChar),
        ("\0sda".into(), E::BadFirstChar),
        ("Sda".into(), E::BadFirstChar),
        ("sda ".into(), E::BadChar { at: 3 }),
        ("sd a".into(), E::BadChar { at: 2 }),
        ("sda\n".into(), E::BadChar { at: 3 }),
        ("sda\0".into(), E::BadChar { at: 3 }),
        ("sda\0evil".into(), E::BadChar { at: 3 }),
        ("sda/..".into(), E::BadChar { at: 3 }),
        ("sda/../sdb".into(), E::BadChar { at: 3 }),
        ("sda;reboot".into(), E::BadChar { at: 3 }),
        ("sda&&id".into(), E::BadChar { at: 3 }),
        ("sda|id".into(), E::BadChar { at: 3 }),
        ("sda$(id)".into(), E::BadChar { at: 3 }),
        ("sda`id`".into(), E::BadChar { at: 3 }),
        ("sda-1".into(), E::BadChar { at: 3 }),
        ("sda_1".into(), E::BadChar { at: 3 }),
        ("sda.1".into(), E::BadChar { at: 3 }),
        ("sda:1".into(), E::BadChar { at: 3 }),
        ("sdA".into(), E::BadChar { at: 2 }),
        ("sd\u{430}".into(), E::BadChar { at: 2 }),   // Cyrillic a
        ("\u{455}da".into(), E::BadFirstChar),        // Cyrillic s
        ("sda\u{ff0f}".into(), E::BadChar { at: 3 }), // fullwidth solidus
        ("sda\u{202e}".into(), E::BadChar { at: 3 }), // RTL override
        ("sda\u{200b}".into(), E::BadChar { at: 3 }), // zero width space
        ("\u{ff53}da".into(), E::BadFirstChar),       // fullwidth s
        ("loop0".into(), E::VirtualDevice),
        ("ram0".into(), E::VirtualDevice),
        ("zram0".into(), E::VirtualDevice),
        ("nbd0".into(), E::VirtualDevice),
        ("md0".into(), E::VirtualDevice),
        ("dm0".into(), E::VirtualDevice),
        ("nvme".into(), E::MalformedNvmeName),
        ("nvme0n".into(), E::MalformedNvmeName),
        ("nvmen1".into(), E::MalformedNvmeName),
        ("nvme0n1p1".into(), E::MalformedNvmeName),
        ("nvme0c0n1".into(), E::MalformedNvmeName),
        ("nvmeabc".into(), E::MalformedNvmeName),
        ("nvme12345".into(), E::MalformedNvmeName),
    ];
    for (input, want) in table {
        assert_eq!(dev_err(&input), want, "input {input:?}");
    }
}

#[test]
fn valid_device_names() {
    for (n, class) in [
        ("sda", DeviceClass::Block),
        ("sdz", DeviceClass::Block),
        ("sdaa", DeviceClass::Block),
        ("vda", DeviceClass::Block),
        ("xvda", DeviceClass::Block),
        ("hdb", DeviceClass::Block),
        ("mmcblk0", DeviceClass::Block),
        ("sr0", DeviceClass::Block),
        ("nvme0", DeviceClass::NvmeController),
        ("nvme12", DeviceClass::NvmeController),
        ("nvme0n1", DeviceClass::NvmeNamespace),
        ("nvme10n12", DeviceClass::NvmeNamespace),
    ] {
        let d = DeviceName::parse(n).unwrap();
        assert_eq!(d.as_str(), n);
        assert_eq!(d.class(), class, "{n}");
        assert_eq!(d.dev_path(), format!("/dev/{n}"));
    }
    assert!(DeviceName::parse(&"a".repeat(31)).is_ok());
}

fn args(a: &[&str]) -> Result<Invocation, ArgsError> {
    parse_args(a.iter().map(std::ffi::OsString::from))
}

#[test]
fn argument_shape_rejections() {
    use ArgsError as E;
    let long = "a".repeat(MAX_ARG_LEN + 1);
    assert_eq!(args(&[]), Err(E::NoVerb));
    for bad in [
        "",
        "SMART-READ",
        "smart_read",
        "smart-read ",
        " smart-read",
        "--help",
        "-h",
        "-V",
        "--version=1",
        "help",
        "sh",
        "-c",
        "capability",
        "--",
        "-o",
        "/bin/sh",
        "../smart-read",
        "smart-read\n",
    ] {
        assert_eq!(args(&[bad]), Err(E::UnknownVerb), "verb {bad:?}");
    }
    assert_eq!(args(&[&long]), Err(E::ArgTooLong));
    assert_eq!(args(&["smart-read", &long]), Err(E::ArgTooLong));
    assert_eq!(args(&["smart\0-read"]), Err(E::ContainsNul));
    assert_eq!(args(&["smart-read", "sda\0"]), Err(E::ContainsNul));
    assert_eq!(args(&["--version", "x"]), Err(E::WrongArgCount { verb: "--version", expected: 0, got: 1 }));
    assert_eq!(args(&["capabilities", "x"]), Err(E::WrongArgCount { verb: "capabilities", expected: 0, got: 1 }));
    assert_eq!(args(&["dmi-read", "x"]), Err(E::WrongArgCount { verb: "dmi-read", expected: 0, got: 1 }));
    assert_eq!(args(&["smart-read"]), Err(E::WrongArgCount { verb: "smart-read", expected: 1, got: 0 }));
    assert_eq!(args(&["smart-read", "sda", "sdb"]), Err(E::WrongArgCount { verb: "smart-read", expected: 1, got: 2 }));
    assert_eq!(args(&["smart-read", "sda", "-o", "x", "y"]), Err(E::TooManyArgs));
    assert_eq!(args(&["smart-selftest", "sda"]), Err(E::WrongArgCount { verb: "smart-selftest", expected: 2, got: 1 }));
    assert_eq!(args(&["nvme-log"]), Err(E::WrongArgCount { verb: "nvme-log", expected: 1, got: 0 }));
    assert_eq!(args(&["smart-selftest", "sda", "long"]), Err(E::BadSelfTestKind));
    assert_eq!(args(&["smart-selftest", "sda", "Short"]), Err(E::BadSelfTestKind));
    assert_eq!(args(&["smart-selftest", "sda", "-X"]), Err(E::BadSelfTestKind));
    assert_eq!(args(&["smart-selftest", "sda", ""]), Err(E::BadSelfTestKind));
    assert_eq!(args(&["smart-read", "../etc"]), Err(E::Device(DeviceNameError::BadFirstChar)));
    assert_eq!(args(&["smart-read", "-o"]), Err(E::Device(DeviceNameError::BadFirstChar)));
}

#[cfg(unix)]
#[test]
fn non_utf8_argument_is_rejected() {
    use std::os::unix::ffi::OsStringExt;
    let bad = std::ffi::OsString::from_vec(vec![b's', b'd', 0xff]);
    assert_eq!(parse_args([std::ffi::OsString::from("smart-read"), bad.clone()]), Err(ArgsError::NotUtf8));
    assert_eq!(parse_args([bad]), Err(ArgsError::NotUtf8));
}

#[test]
fn valid_commands_parse() {
    assert_eq!(args(&["--version"]), Ok(Invocation::Version));
    assert_eq!(args(&["capabilities"]), Ok(Invocation::Capabilities));
    assert_eq!(args(&["dmi-read"]), Ok(Invocation::Run(Request::DmiRead)));
    let Ok(Invocation::Run(r)) = args(&["dmi-read"]) else { panic!() };
    assert_eq!(r.verb(), Verb::DmiRead);
    assert!(r.device().is_none());
}

fn plan_for(h: &Harness, a: &[&str]) -> Result<hypsicare_helper::plan::CommandPlan, HelperError> {
    let Invocation::Run(req) = args(a)? else { panic!("not a run") };
    let v = validate_request(req, &h.probe)?;
    plan_command(&v, &h.tools)
}

fn argv(p: &hypsicare_helper::plan::CommandPlan) -> Vec<&str> {
    p.argv.iter().map(String::as_str).collect()
}

#[test]
fn exact_argv_for_every_verb() {
    let h = Harness::new(FakeExec::ok("{}"));
    let p = plan_for(&h, &["smart-read", "sda"]).unwrap();
    assert_eq!(p.program.to_str(), Some("/usr/bin/smartctl"));
    assert_eq!(argv(&p), ["--json", "-a", "-n", "standby", "/dev/sda"]);
    assert_eq!(p.tool, Tool::Smartctl);
    assert_eq!(p.output, OutputKind::Json);

    let p = plan_for(&h, &["smart-read", "nvme0n1"]).unwrap();
    assert_eq!(argv(&p), ["--json", "-a", "-n", "standby", "/dev/nvme0n1"]);

    assert_eq!(
        argv(&plan_for(&h, &["smart-selftest", "sdb", "short"]).unwrap()),
        ["--json", "-t", "short", "/dev/sdb"]
    );
    assert_eq!(
        argv(&plan_for(&h, &["smart-selftest", "sdb", "extended"]).unwrap()),
        ["--json", "-t", "long", "/dev/sdb"]
    );
    assert_eq!(argv(&plan_for(&h, &["smart-selftest", "sdb", "abort"]).unwrap()), ["--json", "-X", "/dev/sdb"]);

    let p = plan_for(&h, &["nvme-log", "nvme0"]).unwrap();
    assert_eq!(p.program.to_str(), Some("/usr/bin/nvme"));
    assert_eq!(argv(&p), ["smart-log", "/dev/nvme0", "-o", "json"]);
    assert_eq!(argv(&plan_for(&h, &["nvme-log", "nvme0n1"]).unwrap()), ["smart-log", "/dev/nvme0n1", "-o", "json"]);

    let p = plan_for(&h, &["dmi-read"]).unwrap();
    assert_eq!(p.program.to_str(), Some("/usr/bin/dmidecode"));
    assert_eq!(argv(&p), ["-t", "memory"]);
    assert_eq!(p.output, OutputKind::Text);
}

#[test]
fn environment_is_exactly_the_fixed_one() {
    let h = Harness::new(FakeExec::ok("{}"));
    for a in [&["smart-read", "sda"][..], &["dmi-read"], &["nvme-log", "nvme0"]] {
        let p = plan_for(&h, a).unwrap();
        let env: Vec<(&str, &str)> = p.env.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
        assert_eq!(env, FIXED_ENV.to_vec());
        assert!(env.contains(&("LC_ALL", "C")));
        assert!(p.program.is_absolute());
        assert!(p.timeout.as_secs() > 0 && p.max_output > 0);
    }
}

#[test]
fn device_verification_rejections() {
    let mut h = Harness::new(FakeExec::ok("{}"));
    // symlinked /dev entry
    h.probe.add_block("sdc", 8, 32);
    h.probe.nodes.insert("sdc".into(), NodeStat { kind: NodeKind::Symlink, rdev: DevNum { major: 8, minor: 32 } });
    // regular file in /dev
    h.probe.add_block("sdd", 8, 48);
    h.probe.nodes.insert("sdd".into(), NodeStat { kind: NodeKind::Other, rdev: DevNum { major: 0, minor: 0 } });
    // char device where block expected
    h.probe.add_block("sde", 8, 64);
    h.probe.nodes.insert("sde".into(), NodeStat { kind: NodeKind::Char, rdev: DevNum { major: 8, minor: 64 } });
    // swapped device number
    h.probe.add_block("sdf", 8, 80);
    h.probe.nodes.insert("sdf".into(), NodeStat { kind: NodeKind::Block, rdev: DevNum { major: 8, minor: 0 } });
    // sysfs entry but no node
    h.probe.sys.insert((0, "sdg".into()), DevNum { major: 8, minor: 96 });
    // controller with a block node
    h.probe.add_ctrl("nvme1", 1);
    h.probe.nodes.insert("nvme1".into(), NodeStat { kind: NodeKind::Block, rdev: DevNum { major: 241, minor: 1 } });

    let dev = |a: &[&str]| plan_for(&h, a).unwrap_err();
    let rej = |e: ProbeError| HelperError::Device(e);
    assert_eq!(dev(&["smart-read", "sdc"]), rej(ProbeError::NodeIsSymlink));
    assert_eq!(dev(&["smart-read", "sdd"]), rej(ProbeError::WrongNodeType));
    assert_eq!(dev(&["smart-read", "sde"]), rej(ProbeError::WrongNodeType));
    assert_eq!(dev(&["smart-read", "sdf"]), rej(ProbeError::DevNumMismatch));
    assert_eq!(dev(&["smart-read", "sdg"]), rej(ProbeError::NodeMissing));
    assert_eq!(dev(&["smart-read", "sdz"]), rej(ProbeError::NotInSysfs));
    assert_eq!(dev(&["smart-read", "sda1"]), rej(ProbeError::NotInSysfs)); // partitions are not in /sys/block
    assert_eq!(dev(&["smart-selftest", "sdz", "short"]), rej(ProbeError::NotInSysfs));
    assert_eq!(dev(&["smart-read", "nvme0"]), rej(ProbeError::ControllerNotAllowed));
    assert_eq!(dev(&["smart-selftest", "nvme0", "short"]), rej(ProbeError::ControllerNotAllowed));
    assert_eq!(dev(&["nvme-log", "sda"]), rej(ProbeError::NotNvme));
    assert_eq!(dev(&["nvme-log", "nvme7"]), rej(ProbeError::NotInSysfs));
    assert_eq!(dev(&["nvme-log", "nvme7n1"]), rej(ProbeError::NotInSysfs));
    assert_eq!(dev(&["nvme-log", "nvme1"]), rej(ProbeError::WrongNodeType));
    // a controller name is not looked up in /sys/block and vice versa
    let mut p = FakeProbe::default();
    p.add_ctrl("nvme0", 0);
    let Invocation::Run(r) = args(&["nvme-log", "nvme0n1"]).unwrap() else { panic!() };
    assert_eq!(validate_request(r, &p).unwrap_err(), rej(ProbeError::NotInSysfs));
}

#[test]
fn missing_tool_is_reported() {
    let mut h = Harness::new(FakeExec::ok("{}"));
    h.tools = FakeTools(vec![Tool::Nvme]);
    assert_eq!(plan_for(&h, &["smart-read", "sda"]).unwrap_err(), HelperError::ToolMissing("smartctl"));
    assert_eq!(plan_for(&h, &["dmi-read"]).unwrap_err(), HelperError::ToolMissing("dmidecode"));
    assert!(plan_for(&h, &["nvme-log", "nvme0"]).is_ok());
}

#[test]
fn full_flow_success_envelopes() {
    let h = Harness::new(FakeExec::ok("{\"smartctl\":{\"exit_status\":0},\"model_name\":\"X\"}"));
    let o = h.run(&["smart-read", "sda"]);
    assert_eq!(o.exit_code, 0);
    let j = json(&o);
    assert_eq!(j["ok"], true);
    assert_eq!(j["verb"], "smart-read");
    assert_eq!(j["tool"], "smartctl");
    assert_eq!(j["exit_status"], 0);
    assert_eq!(j["data"]["model_name"], "X");
    assert!(j.get("error").is_none());
    assert_eq!(h.audit.0.borrow().as_slice(), ["pkexec_uid=1000 verb=smart-read dev=sda"]);
    assert_eq!(o.json.lines().count(), 1);

    let h = Harness::new(FakeExec::ok("Handle 0x1000\nMemory Device\n"));
    let j = json(&h.run(&["dmi-read"]));
    assert_eq!(j["data"], "Handle 0x1000\nMemory Device\n");
    assert_eq!(h.audit.0.borrow()[0], "pkexec_uid=1000 verb=dmi-read");

    let h = Harness::new(FakeExec::ok("{}"));
    h.run(&["smart-selftest", "sdb", "abort"]);
    assert_eq!(h.audit.0.borrow()[0], "pkexec_uid=1000 verb=smart-selftest dev=sdb kind=abort");
}

#[test]
fn tool_failure_modes() {
    // smartctl bit 1 (device open failed) with JSON: ok=false, data kept, exit code 1
    let h = Harness::new(FakeExec::exit(
        2,
        "{\"smartctl\":{\"messages\":[{\"string\":\"Device is in STANDBY mode\"}]}}",
        "noise",
    ));
    let o = h.run(&["smart-read", "sda"]);
    let j = json(&o);
    assert_eq!((o.exit_code, j["ok"].clone(), j["exit_status"].clone()), (1, false.into(), 2.into()));
    assert_eq!(j["error"]["code"], "tool_failed");
    assert!(j["data"]["smartctl"].is_object());
    // smartctl drive-health bits (>= bit 3) are not helper failures
    let h = Harness::new(FakeExec::exit(8, "{\"a\":1}", ""));
    let j = json(&h.run(&["smart-read", "sda"]));
    assert_eq!((j["ok"].clone(), j["exit_status"].clone()), (true.into(), 8.into()));
    // not JSON
    let h = Harness::new(FakeExec::ok("not json"));
    let o = h.run(&["nvme-log", "nvme0"]);
    assert_eq!(o.exit_code, 12);
    assert_eq!(json(&o)["error"]["code"], "bad_tool_output");
    // nvme non-zero
    let h = Harness::new(FakeExec::exit(1, "", "Permission denied\nsecond line"));
    let j = json(&h.run(&["nvme-log", "nvme0"]));
    assert_eq!(j["ok"], false);
    assert_eq!(j["error"]["message"], "nvme exited with status 1: Permission denied");
    // dmidecode failure has no data
    let h = Harness::new(FakeExec::exit(1, "partial", "nope"));
    let j = json(&h.run(&["dmi-read"]));
    assert_eq!(j["ok"], false);
    assert!(j.get("data").is_none());
    // killed by signal
    let h = Harness::new(FakeExec::err(HelperError::Timeout));
    let o = h.run(&["dmi-read"]);
    assert_eq!(o.exit_code, 7);
    assert_eq!(json(&o)["error"]["code"], "timeout");
    assert_eq!(json(&o)["tool"], "dmidecode");
    let h = Harness::new(FakeExec::err(HelperError::OutputTooLarge));
    assert_eq!(h.run(&["dmi-read"]).exit_code, 8);
}

#[test]
fn privilege_and_class_enforcement() {
    let mut h = Harness::new(FakeExec::ok("{}"));
    h.euid = 1000;
    let o = h.run(&["smart-read", "sda"]);
    assert_eq!(o.exit_code, 4);
    let j = json(&o);
    assert_eq!(j["error"]["code"], "not_privileged");
    assert!(j["error"]["message"].as_str().unwrap().contains("must be run as root via pkexec"));
    assert_eq!(h.exec.calls(), 0);
    // the refusal itself is audited (as root, with the escaped raw arguments), accepted-style lines are not written
    assert_eq!(
        h.audit.0.borrow().as_slice(),
        ["pkexec_uid=1000 REJECTED code=not_privileged verb=smart-read euid=1000 args=[\"smart-read\",\"sda\"]"]
    );
    // usage errors still reported; version and capabilities work
    assert_eq!(h.run(&["bogus"]).exit_code, 2);
    assert_eq!(h.run(&["--version"]).exit_code, 0);
    assert_eq!(h.run(&["capabilities"]).exit_code, 0);
    assert_eq!(json(&h.run(&["capabilities"]))["data"]["root"], false);

    let mut h = Harness::new(FakeExec::ok("{}"));
    h.allowed = Class::from_exe_name("hypsicare-helper-drive-read");
    assert_eq!(h.run(&["smart-read", "sda"]).exit_code, 0);
    assert_eq!(h.run(&["nvme-log", "nvme0"]).exit_code, 0);
    for bad in [&["smart-selftest", "sda", "short"][..], &["dmi-read"]] {
        let o = h.run(bad);
        assert_eq!(o.exit_code, 9, "{bad:?}");
        assert_eq!(json(&o)["error"]["code"], "verb_not_allowed");
    }
    assert_eq!(h.exec.calls(), 2);
    let caps = json(&h.run(&["capabilities"]));
    assert_eq!(caps["data"]["verbs"]["smart-read"]["usable"], true);
    assert_eq!(caps["data"]["verbs"]["dmi-read"]["usable"], false);
    assert_eq!(caps["data"]["installation"], "hypsicare-helper-drive-read");
}

#[test]
fn exe_name_classes_fail_closed() {
    assert_eq!(Class::from_exe_name("hypsicare-helper"), Allowed::All);
    assert_eq!(Class::from_exe_name("hypsicare-helper-dmi-read"), Allowed::Only(Class::Dmi));
    for bad in [
        "",
        "hypsicare-helper-",
        "hypsicare-helper-all",
        "hypsicare-helper (deleted)",
        "hypsicare_helper",
        "sh",
        "hypsicare-helper-drive-read.old",
        // The removed service class stays unknown: an installation that still has the old link gets nothing.
        "hypsicare-helper-service",
        "Hypsicare-helper",
    ] {
        assert_eq!(Class::from_exe_name(bad), Allowed::Nothing, "{bad:?}");
    }
    assert!(!Allowed::Nothing.permits(Class::Dmi));
    assert!(Allowed::All.permits(Class::Dmi));
    assert!(!Allowed::Only(Class::Dmi).permits(Class::DriveRead));
    for v in Verb::ALL {
        let c = v.class();
        assert!(Class::EXE_NAMES.iter().any(|(_, k)| *k == c));
    }
}

#[test]
fn capabilities_reports_tools() {
    let mut h = Harness::new(FakeExec::ok("{}"));
    h.tools = FakeTools(vec![Tool::Smartctl]);
    let j = json(&h.run(&["capabilities"]));
    assert_eq!(j["ok"], true);
    let v = &j["data"]["verbs"];
    assert_eq!(v["smart-read"]["usable"], true);
    assert_eq!(v["smart-selftest"]["usable"], true);
    assert_eq!(v["nvme-log"]["usable"], false);
    assert_eq!(v["nvme-log"]["reason"], "tool not found");
    assert_eq!(v["dmi-read"]["usable"], false);
    assert_eq!(j["data"]["tools"]["nvme"]["found"], false);
    assert_eq!(h.exec.calls(), 0);
}

#[test]
fn usage_error_json_and_exit_codes() {
    let h = Harness::new(FakeExec::ok("{}"));
    let o = h.run(&["--help"]);
    assert_eq!(o.exit_code, 2);
    let j = json(&o);
    assert_eq!(j["ok"], false);
    assert!(j["verb"].is_null());
    assert_eq!(j["error"]["code"], "usage");
    assert!(j["error"]["usage"].as_str().unwrap().starts_with("usage:"));
    assert_eq!(h.run(&["smart-read", "../x"]).exit_code, 3);
    assert_eq!(json(&h.run(&["smart-read", "../x"]))["error"]["code"], "invalid_device_name");
    assert_eq!(h.run(&["smart-read", "sdq"]).exit_code, 5);
    assert_eq!(h.exec.calls(), 0);
    // hostile text never reaches the output envelope
    let o = h.run(&["smart-read", "sda;reboot"]);
    assert!(!o.json.contains("reboot"));
}

#[test]
fn every_refusal_is_audited_with_escaped_arguments() {
    let h = Harness::new(FakeExec::ok("{}"));
    h.run(&["--help"]);
    h.run(&["smart-read", "sda;reboot\n<13>forged"]);
    h.run(&["smart-read", "sdq"]);
    let long = "a".repeat(300);
    h.run(&["smart-read", &long]);
    let mut t = Harness::new(FakeExec::ok("{}"));
    t.tools = FakeTools(vec![]);
    t.run(&["dmi-read"]);
    let mut c = Harness::new(FakeExec::ok("{}"));
    c.allowed = Class::from_exe_name("hypsicare-helper-dmi-read");
    c.run(&["smart-read", "sda"]);
    // read-only verbs are not audited
    h.run(&["--version"]);
    h.run(&["capabilities"]);
    let lines = h.audit.0.borrow();
    assert_eq!(lines.len(), 4, "{lines:?}");
    assert!(lines[0].contains("REJECTED code=usage verb=none"));
    assert!(lines[0].ends_with("args=[\"--help\"]"));
    assert!(lines[1].contains("code=invalid_device_name"));
    assert!(lines[1].contains("sda;reboot\\n<13>forged"), "newline must be escaped: {}", lines[1]);
    assert!(!lines[1].contains('\n'));
    assert!(lines[2].contains("code=device_rejected verb=smart-read"));
    assert!(lines[3].len() < 200, "bounded: {}", lines[3]);
    assert!(lines[3].contains("..."));
    assert!(t.audit.0.borrow()[0].contains("code=tool_missing verb=dmi-read"));
    assert!(c.audit.0.borrow()[0].contains("code=verb_not_allowed verb=smart-read"));
}

#[test]
fn selftest_refused_by_the_drive_is_a_failure() {
    // smartctl bit 2 ("some SMART or other ATA command to the disk failed") is how a refused -t/-X is reported.
    for args in [
        &["smart-selftest", "sda", "short"][..],
        &["smart-selftest", "sda", "extended"],
        &["smart-selftest", "sda", "abort"],
    ] {
        for status in [4, 6, 12] {
            let h =
                Harness::new(FakeExec::exit(status, "{\"smartctl\":{\"exit_status\":4}}", "Self-test already running"));
            let o = h.run(args);
            let j = json(&o);
            assert_eq!((o.exit_code, j["ok"].clone()), (1, false.into()), "{args:?} status {status}");
            assert_eq!(j["error"]["code"], "tool_failed");
            assert_eq!(j["exit_status"], status);
            assert!(j["data"]["smartctl"].is_object(), "data stays in the envelope");
        }
        // accepted: exit 0
        assert_eq!(json(&Harness::new(FakeExec::ok("{}")).run(args))["ok"], true);
    }
    // smart-read keeps treating bit 2 as partial data, not as a helper failure
    let h = Harness::new(FakeExec::exit(4, "{\"a\":1}", ""));
    let o = h.run(&["smart-read", "sda"]);
    assert_eq!((o.exit_code, json(&o)["ok"].clone()), (0, true.into()));
}

#[test]
fn exit_codes_are_distinct_per_failure_class() {
    let errs = [
        HelperError::ToolFailed(String::new()),
        HelperError::Args(ArgsError::NoVerb),
        HelperError::Args(ArgsError::Device(hypsicare_helper::error::DeviceNameError::Empty)),
        HelperError::NotPrivileged,
        HelperError::Device(ProbeError::NotInSysfs),
        HelperError::ToolMissing("x"),
        HelperError::Timeout,
        HelperError::OutputTooLarge,
        HelperError::VerbNotAllowed,
        HelperError::Spawn(String::new()),
        HelperError::Internal(String::new()),
        HelperError::BadToolOutput(String::new()),
    ];
    let mut codes: Vec<u8> = errs.iter().map(HelperError::exit_code).collect();
    codes.sort_unstable();
    assert_eq!(codes, (1..=12).collect::<Vec<u8>>());
    let mut names: Vec<&str> = errs.iter().map(HelperError::code).collect();
    names.sort_unstable();
    names.dedup();
    assert_eq!(names.len(), errs.len(), "codes are distinct too");
}

#[test]
fn log_escaping_is_ascii_and_bounded() {
    use hypsicare_helper::error::escape_for_log;
    assert_eq!(escape_for_log("a\nb\0\u{202e}"), "a\\nb\\u{0}\\u{202e}");
    let e = escape_for_log(&"x".repeat(500));
    assert_eq!(e.len(), 67);
    assert!(e.ends_with("..."));
    assert_eq!(hypsicare_helper::escape("ok"), "ok");
}

/// A probe that answers normally the first `swap_after` times and then reports a different node.
struct FlippingProbe {
    inner: FakeProbe,
    calls: std::cell::Cell<u32>,
    swap_after: u32,
    flipped: NodeStat,
}

impl hypsicare_helper::probe::DeviceProbe for FlippingProbe {
    fn sysfs_devnum(&self, s: hypsicare_helper::probe::SysScope, n: &str) -> Result<Option<DevNum>, ProbeError> {
        self.inner.sysfs_devnum(s, n)
    }

    fn stat_node(&self, n: &str) -> Result<NodeStat, ProbeError> {
        self.calls.set(self.calls.get() + 1);
        if self.calls.get() > self.swap_after { Ok(self.flipped) } else { self.inner.stat_node(n) }
    }
}

/// sysfs and the node both move to a different, mutually consistent device after the first verification.
struct SwappingProbe {
    sysfs_calls: std::cell::Cell<u32>,
}

impl hypsicare_helper::probe::DeviceProbe for SwappingProbe {
    fn sysfs_devnum(&self, _: hypsicare_helper::probe::SysScope, _: &str) -> Result<Option<DevNum>, ProbeError> {
        let n = self.sysfs_calls.get();
        self.sysfs_calls.set(n + 1);
        Ok(Some(if n == 0 { DevNum { major: 8, minor: 0 } } else { DevNum { major: 8, minor: 16 } }))
    }

    fn stat_node(&self, _: &str) -> Result<NodeStat, ProbeError> {
        let minor = if self.sysfs_calls.get() <= 1 { 0 } else { 16 };
        Ok(NodeStat { kind: NodeKind::Block, rdev: DevNum { major: 8, minor } })
    }
}

#[test]
fn consistent_device_swap_is_detected_by_the_recheck() {
    use hypsicare_helper::{Runtime, run};
    let probe = SwappingProbe { sysfs_calls: std::cell::Cell::new(0) };
    let (tools, exec, audit) = (FakeTools::all(), FakeExec::ok("{}"), common::MemAudit::default());
    let rt = Runtime {
        euid: 0,
        allowed: Allowed::All,
        invoking_uid: "1".into(),
        probe: &probe,
        tools: &tools,
        exec: &exec,
        audit: &audit,
    };
    let o = run(&rt, ["smart-read", "sda"]);
    assert_eq!(o.exit_code, 5);
    assert_eq!(json(&o)["error"]["code"], "device_rejected");
    assert!(json(&o)["error"]["message"].as_str().unwrap().contains("changed"));
    assert_eq!(exec.calls(), 0, "must not exec a swapped device");
}

#[test]
fn device_is_rechecked_right_before_exec() {
    use hypsicare_helper::{Runtime, run};
    for (flipped, code) in [
        (NodeStat { kind: NodeKind::Symlink, rdev: DevNum { major: 8, minor: 0 } }, ProbeError::NodeIsSymlink),
        (NodeStat { kind: NodeKind::Block, rdev: DevNum { major: 8, minor: 99 } }, ProbeError::DevNumMismatch),
        (NodeStat { kind: NodeKind::Other, rdev: DevNum { major: 8, minor: 0 } }, ProbeError::WrongNodeType),
    ] {
        let probe =
            FlippingProbe { inner: FakeProbe::typical(), calls: std::cell::Cell::new(0), swap_after: 1, flipped };
        let (tools, exec, audit) = (FakeTools::all(), FakeExec::ok("{}"), common::MemAudit::default());
        let rt = Runtime {
            euid: 0,
            allowed: Allowed::All,
            invoking_uid: "1".into(),
            probe: &probe,
            tools: &tools,
            exec: &exec,
            audit: &audit,
        };
        let o = run(&rt, ["smart-read", "sda"]);
        assert_eq!(o.exit_code, 5);
        assert_eq!(json(&o)["error"]["code"], "device_rejected");
        assert!(
            json(&o)["error"]["message"].as_str().unwrap().contains(&code.to_string())
                || code == ProbeError::DevNumMismatch
        );
        assert_eq!(exec.calls(), 0, "must not exec after the re-check fails");
        assert_eq!(probe.calls.get(), 2);
    }
    // stable device: exactly two checks, one exec
    let h = Harness::new(FakeExec::ok("{}"));
    assert_eq!(h.run(&["smart-read", "sda"]).exit_code, 0);
    assert_eq!(h.exec.calls(), 1);
}

/// Release-gate finding 9: `service` is not a verb any more, whatever follows it, and the class name that
/// used to carry it grants nothing.
#[test]
fn the_service_verb_is_gone() {
    for a in [
        &["service"][..],
        &["service", "start", "sshd.service"],
        &["service", "stop", "-x"],
        &["service", "enable", "a.service", "extra"],
    ] {
        assert!(matches!(args(a), Err(ArgsError::UnknownVerb | ArgsError::TooManyArgs)), "{a:?}: {:?}", args(a));
    }
    assert_eq!(args(&["service", "stop", "a.service"]), Err(ArgsError::UnknownVerb));
    assert_eq!(Class::from_exe_name("hypsicare-helper-service"), Allowed::Nothing);
    assert!(Verb::ALL.iter().all(|v| v.as_str() != "service"));
    let h = Harness::new(FakeExec::ok("{}"));
    let o = h.run(&["service", "restart", "sshd.service"]);
    assert_eq!(o.exit_code, 2);
    assert_eq!(json(&o)["error"]["code"], "usage");
    assert!(!json(&o)["error"]["usage"].as_str().unwrap().contains("service"));
    assert_eq!(h.exec.calls(), 0);
    let caps = json(&h.run(&["capabilities"]));
    assert!(caps["data"]["verbs"].get("service").is_none());
    assert!(caps["data"]["tools"].get("systemctl").is_none());
}
