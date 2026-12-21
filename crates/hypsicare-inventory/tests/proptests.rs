//! Property tests: every parser of untrusted text must terminate without panicking, and parsed
//! structures keep their invariants. Case counts are modest to stay well under the 2 s budget.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use hypsicare_inventory::cpu::parse_cpuinfo;
use hypsicare_inventory::firmware::parse_fwupd_devices;
use hypsicare_inventory::gpu::{
    gpu_cmdline_params, parse_nvidia_gpu_info, parse_nvidia_smi, parse_nvidia_version, parse_vulkaninfo_summary,
};
use hypsicare_inventory::ids::{PciIds, UsbIds};
use hypsicare_inventory::kernel::{decode_taint, parse_lockdown};
use hypsicare_inventory::memory::{decode_ddr4_spd, parse_dmidecode_memory, parse_meminfo_kb};
use hypsicare_inventory::modules::parse_proc_modules;
use hypsicare_inventory::network::{parse_ethtool_info, parse_ethtool_supported_speeds};
use hypsicare_inventory::os::parse_os_release;
use hypsicare_inventory::pci::{evaluate_degradation, is_pci_address, parse_link_speed};
use proptest::prelude::*;

/// Text biased towards the shapes the parsers look for, so the interesting branches are reached.
fn structured_text() -> impl Strategy<Value = String> {
    let piece = prop_oneof![
        Just("Handle 0x0030, DMI type 17, 40 bytes\n".to_string()),
        Just("Memory Device\n".to_string()),
        Just("Physical Memory Array\n".to_string()),
        Just("\tSize: ".to_string()),
        Just("\tLocator: ".to_string()),
        Just("\tSpeed: ".to_string()),
        Just("\tConfigured Voltage: ".to_string()),
        Just("GPU0:\n".to_string()),
        Just("vendorID = 0x".to_string()),
        Just("processor\t: ".to_string()),
        Just("flags\t: ".to_string()),
        Just("Supported link modes:   ".to_string()),
        Just("1000baseT/Full ".to_string()),
        Just("\t\t".to_string()),
        Just("C 03  ".to_string()),
        Just("NVRM version: ".to_string()),
        "\\PC{0,12}",
        "[0-9a-fA-F: .xGBMV/=\\[\\]\"]{0,16}",
        Just("\n".to_string()),
    ];
    proptest::collection::vec(piece, 0..24).prop_map(|v| v.concat())
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(96))]

    #[test]
    fn nvidia_smi_survives_unicode_first_field(first in "\\PC{0,24}", rest in "\\PC{0,20}") {
        let _ = parse_nvidia_smi(&format!("{first}, {rest}, 1, 2, 3\n"));
        let _ = hypsicare_inventory::gpu::normalise_bus_id(&first);
    }

    #[test]
    fn text_parsers_never_panic(t in structured_text()) {
        let _ = parse_cpuinfo(&t);
        let dm = parse_dmidecode_memory(&t);
        prop_assert!(dm.modules.len() as u32 <= dm.slots_total);
        let _ = parse_meminfo_kb(&t, "MemTotal");
        let _ = parse_os_release(&t);
        let _ = parse_nvidia_version(&t);
        let _ = parse_nvidia_gpu_info(&t);
        let _ = parse_nvidia_smi(&t);
        let _ = parse_vulkaninfo_summary(&t);
        let _ = gpu_cmdline_params(&t);
        let _ = parse_ethtool_info(&t);
        let _ = parse_ethtool_supported_speeds(&t);
        let _ = parse_fwupd_devices(&t);
        let _ = parse_proc_modules(&t);
        let _ = parse_lockdown(&t);
        let _ = PciIds::parse(&t);
        let _ = UsbIds::parse(&t);
    }

    #[test]
    fn arbitrary_unicode_never_panics(t in "\\PC{0,200}") {
        let _ = parse_dmidecode_memory(&t);
        let _ = PciIds::parse(&t);
        let _ = UsbIds::parse(&t);
        let _ = parse_os_release(&t);
        let _ = parse_cpuinfo(&t);
    }

    #[test]
    fn modules_have_safe_names(t in structured_text()) {
        for (name, _) in parse_proc_modules(&t) {
            prop_assert!(!name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-'));
        }
    }

    #[test]
    fn spd_decode_total_on_any_bytes(mut b in proptest::collection::vec(any::<u8>(), 0..300), ddr4 in any::<bool>()) {
        if ddr4 && b.len() > 2 { b[2] = 0x0c; }
        if let Some(t) = decode_ddr4_spd(&b) {
            prop_assert!(t.tck_min_ps > 0 && t.taa_min_ps > 0);
            prop_assert!(t.cas_latencies.windows(2).all(|w| w[0] < w[1]));
        }
    }

    #[test]
    fn taint_roundtrip(mask in any::<u64>()) {
        let flags = decode_taint(mask);
        let rebuilt = flags.iter().fold(0u64, |m, f| m | (1u64 << f.bit));
        prop_assert_eq!(rebuilt, mask);
        prop_assert!(flags.windows(2).all(|w| w[0].bit < w[1].bit));
    }

    #[test]
    fn link_speed_parser_is_total(t in "\\PC{0,24}") {
        if let Some(v) = parse_link_speed(&t) { prop_assert!((100..=1_000_000).contains(&v)); }
        let _ = is_pci_address(&t);
    }

    #[test]
    fn degradation_is_monotone(cur in 1u32..40, dev in 1u32..40, up in proptest::option::of(1u32..40)) {
        let d = evaluate_degradation(Some(cur), Some(dev), up).unwrap();
        let shared_max = up.map_or(dev, |u| u.min(dev));
        prop_assert_eq!(d, cur < shared_max);
        // Running at (or above) the shared maximum is never degraded.
        prop_assert!(!evaluate_degradation(Some(shared_max), Some(dev), up).unwrap());
    }
}
