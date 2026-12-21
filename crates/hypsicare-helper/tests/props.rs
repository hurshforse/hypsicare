//! Property tests: accepted names stay inside the allow-list, and attacker text never reaches argv except as the validated token.
#![allow(clippy::unwrap_used)]

mod common;

use common::{FakeExec, Harness};
use hypsicare_helper::args::{Invocation, parse_args};
use hypsicare_helper::error::ProbeError;
use hypsicare_helper::names::DeviceName;
use hypsicare_helper::plan::{plan_command, validate_request};
use hypsicare_helper::probe::{DevNum, DeviceProbe, NodeKind, NodeStat, SysScope};
use proptest::prelude::*;

/// Accepts every syntactically valid name with the right node type, so each parsed device reaches `plan_command`.
struct AcceptAll;

fn is_controller(name: &str) -> bool {
    name.strip_prefix("nvme").is_some_and(|r| !r.is_empty() && r.bytes().all(|b| b.is_ascii_digit()))
}

impl DeviceProbe for AcceptAll {
    fn sysfs_devnum(&self, _: SysScope, _: &str) -> Result<Option<DevNum>, ProbeError> {
        Ok(Some(DevNum { major: 8, minor: 0 }))
    }

    fn stat_node(&self, name: &str) -> Result<NodeStat, ProbeError> {
        let kind = if is_controller(name) { NodeKind::Char } else { NodeKind::Block };
        Ok(NodeStat { kind, rdev: DevNum { major: 8, minor: 0 } })
    }
}

fn device_like() -> impl Strategy<Value = String> {
    prop_oneof![
        "sd[a-z]{1,2}",
        "vd[a-z]{1,2}",
        "hd[a-z]",
        "mmcblk[0-9]{1,2}",
        "nvme[0-9]{1,3}n[0-9]{1,2}",
        "nvme[0-9]{1,3}",
        "[a-z][a-z0-9]{0,30}",
    ]
}

fn any_text() -> impl Strategy<Value = String> {
    prop_oneof![".{0,300}", "[ -~]{0,40}", "[a-z0-9./;&|$`\\\\ \n\t-]{0,40}", "(sd|nvme|loop|vd|mmcblk)[0-9a-z]{0,6}",]
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(2000))]

    #[test]
    fn accepted_device_names_use_only_the_allow_list(s in any_text()) {
        if let Ok(d) = DeviceName::parse(&s) {
            prop_assert_eq!(d.as_str(), s.as_str());
            prop_assert!(!s.is_empty() && s.len() <= 31);
            prop_assert!(s.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit()));
            prop_assert!(s.as_bytes()[0].is_ascii_lowercase());
            prop_assert!(d.dev_path().starts_with("/dev/"));
            prop_assert!(!d.dev_path()[5..].contains('/'));
        }
    }

    #[test]
    fn argv_only_contains_constants_or_the_validated_token(verb in prop_oneof![Just("smart-read"), Just("nvme-log"), Just("smart-selftest"), Just("dmi-read")], a in any_text(), b in any_text()) {
        let h = Harness::new(FakeExec::ok("{}"));
        let argv_in: Vec<&str> = match verb {
            "dmi-read" => vec![verb],
            "smart-selftest" => vec![verb, &a, &b],
            _ => vec![verb, &a],
        };
        let Ok(Invocation::Run(req)) = parse_args(argv_in.iter().copied()) else { return Ok(()); };
        let Ok(v) = validate_request(req, &AcceptAll) else { return Ok(()); };
        let plan = plan_command(&v, &h.tools).unwrap();
        const CONSTANTS: [&str; 12] = ["--json", "-a", "-n", "standby", "-t", "short", "long", "-X", "smart-log", "-o", "json", "memory"];
        for arg in &plan.argv {
            let fixed = CONSTANTS.contains(&arg.as_str());
            let dev = arg.strip_prefix("/dev/").is_some_and(|n| DeviceName::parse(n).is_ok() && (argv_in.contains(&n)));
            prop_assert!(fixed || dev, "unexpected argv element {arg:?} from {argv_in:?}");
        }
        prop_assert!(!plan.argv.iter().any(|s| s.starts_with('-') && !CONSTANTS.contains(&s.as_str())));
    }

    /// Device verbs: every generated device-shaped name that the parser accepts reaches `plan_command`, and the
    /// argv is exactly the constants plus `/dev/<token>`.
    #[test]
    fn device_verbs_reach_a_plan_with_exactly_the_expected_argv(
        name in device_like(),
        kind in prop_oneof![Just("short"), Just("extended"), Just("abort")],
        verb in prop_oneof![Just("smart-read"), Just("smart-selftest"), Just("nvme-log")],
    ) {
        let tools = common::FakeTools::all();
        let argv_in: Vec<&str> = if verb == "smart-selftest" { vec![verb, &name, kind] } else { vec![verb, &name] };
        let Ok(Invocation::Run(req)) = parse_args(argv_in.iter().copied()) else { return Ok(()); };
        let Ok(v) = validate_request(req, &AcceptAll) else { return Ok(()); };
        let plan = plan_command(&v, &tools).unwrap();
        let dev = format!("/dev/{name}");
        let expected: Vec<String> = match (verb, kind) {
            ("smart-read", _) => ["--json", "-a", "-n", "standby", &dev].map(String::from).to_vec(),
            ("nvme-log", _) => ["smart-log", &dev, "-o", "json"].map(String::from).to_vec(),
            (_, "short") => ["--json", "-t", "short", &dev].map(String::from).to_vec(),
            (_, "extended") => ["--json", "-t", "long", &dev].map(String::from).to_vec(),
            _ => ["--json", "-X", &dev].map(String::from).to_vec(),
        };
        prop_assert_eq!(plan.argv, expected);
    }

    #[test]
    fn device_verbs_with_arbitrary_text_reach_plans_often_enough(a in any_text(), b in any_text()) {
        // Any text that parses as a device and verifies must yield an argv whose only attacker-derived element is /dev/<a>.
        let tools = common::FakeTools::all();
        for argv_in in [vec!["smart-read", &a], vec!["nvme-log", &a], vec!["smart-selftest", &a, &b]] {
            let Ok(Invocation::Run(req)) = parse_args(argv_in.iter().map(|s| &**s)) else { continue };
            let Ok(v) = validate_request(req, &AcceptAll) else { continue };
            let plan = plan_command(&v, &tools).unwrap();
            let dev = format!("/dev/{a}");
            prop_assert!(plan.argv.contains(&dev));
            prop_assert!(plan.argv.iter().filter(|s| s.starts_with("/dev/")).all(|s| *s == dev));
        }
    }

    #[test]
    fn parse_args_never_panics(args in proptest::collection::vec(any_text(), 0..6)) {
        let _ = parse_args(args.iter());
    }
}

#[test]
fn typical_device_names_always_reach_a_plan() {
    let tools = common::FakeTools::all();
    for (verb, name) in [
        ("smart-read", "sda"),
        ("smart-read", "sdab"),
        ("smart-read", "vda"),
        ("smart-read", "mmcblk0"),
        ("smart-read", "nvme0n1"),
        ("nvme-log", "nvme0"),
        ("nvme-log", "nvme12n3"),
        ("smart-selftest", "sdc"),
    ] {
        let args: Vec<&str> = if verb == "smart-selftest" { vec![verb, name, "short"] } else { vec![verb, name] };
        let Ok(Invocation::Run(req)) = parse_args(args.iter().copied()) else { panic!("{args:?} must parse") };
        let v = validate_request(req, &AcceptAll).unwrap();
        assert!(plan_command(&v, &tools).unwrap().argv.contains(&format!("/dev/{name}")));
    }
}
