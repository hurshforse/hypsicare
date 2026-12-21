//! Memory inventory: totals, DIMM modules (from `dmidecode` text), EDAC controllers and SPD timings.

use crate::util::{read_num, read_text};
use hypsicare_core::{CancelToken, Cancelled, Missing, Reading, SysRoot, Unavailable};
use serde::{Deserialize, Serialize};

/// Hint attached to the `PermissionDenied` reading for DIMM details.
pub const DMI_UNLOCK_HINT: &str = "SMBIOS tables are root-only. Run dmidecode through the privileged helper \
(`pkexec hypsicare-helper dmi-read`) after the user approves it in the GUI, or supply its output with \
`InventoryOptions::dmidecode_output`";

/// One populated memory module (from SMBIOS type 17).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MemoryModule {
    /// Stable slot key: `<bank locator>/<locator>` (or just the locator).
    pub slot: String,
    /// Locator string as the firmware names it (`DIMM_A1`).
    pub locator: Reading<String>,
    /// Bank locator (`P0 CHANNEL A`).
    pub bank_locator: Reading<String>,
    /// Module size in bytes.
    pub size_bytes: Reading<u64>,
    /// Memory type (`DDR4`, `DDR5`, `LPDDR5`, ...).
    pub mem_type: Reading<String>,
    /// Form factor (`DIMM`, `SODIMM`, ...).
    pub form_factor: Reading<String>,
    /// Rated speed in MT/s.
    pub speed_mts: Reading<u32>,
    /// Speed the module is actually configured to, MT/s (differs from `speed_mts` when XMP/EXPO is off).
    pub configured_speed_mts: Reading<u32>,
    /// Configured voltage in millivolts.
    pub configured_voltage_mv: Reading<u32>,
    /// Minimum rated voltage in millivolts.
    pub min_voltage_mv: Reading<u32>,
    /// Maximum rated voltage in millivolts.
    pub max_voltage_mv: Reading<u32>,
    /// Manufacturer.
    pub manufacturer: Reading<String>,
    /// Part number.
    pub part_number: Reading<String>,
    /// Serial number.
    pub serial_number: Reading<String>,
    /// Number of ranks.
    pub rank: Reading<u32>,
    /// Data width in bits.
    pub data_width_bits: Reading<u32>,
    /// Total width in bits (greater than the data width on ECC modules).
    pub total_width_bits: Reading<u32>,
}

/// Parsed result of the memory-related `dmidecode` output.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct DmiMemory {
    /// Populated modules.
    pub modules: Vec<MemoryModule>,
    /// Number of memory device slots, populated or not.
    pub slots_total: u32,
    /// Error correction type of the first physical memory array.
    pub ecc_type: Option<String>,
}

/// An EDAC DIMM or csrow label.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EdacDimm {
    /// Directory name (`dimm0`, `rank1`).
    pub id: String,
    /// Label (`CPU_SrcID#0_Ha#0_Chan#1_DIMM#0`) as the driver names it.
    pub label: Reading<String>,
    /// Location (`channel:1 slot:0`).
    pub location: Reading<String>,
    /// Size in MiB.
    pub size_mb: Reading<u64>,
    /// Memory type as EDAC reports it.
    pub mem_type: Reading<String>,
    /// EDAC mode (`SECDED`, `S4ECD4ED`, ...).
    pub edac_mode: Reading<String>,
    /// Corrected error counter (volatile: ignored by diffs).
    pub ce_count: Reading<u64>,
    /// Uncorrected error counter (volatile: ignored by diffs).
    pub ue_count: Reading<u64>,
}

/// An EDAC memory controller.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EdacController {
    /// Controller directory name (`mc0`).
    pub id: String,
    /// Driver-given controller name.
    pub mc_name: Reading<String>,
    /// Total size in MiB.
    pub size_mb: Reading<u64>,
    /// Corrected error counter (volatile).
    pub ce_count: Reading<u64>,
    /// Uncorrected error counter (volatile).
    pub ue_count: Reading<u64>,
    /// DIMMs (or ranks) behind it.
    pub dimms: Reading<Vec<EdacDimm>>,
}

/// Timing parameters decoded from a DDR4 SPD EEPROM (picoseconds, never floats).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpdTimings {
    /// Minimum clock period tCKmin, ps.
    pub tck_min_ps: u32,
    /// Supported CAS latencies.
    pub cas_latencies: Vec<u32>,
    /// tAAmin (CAS latency time), ps.
    pub taa_min_ps: u32,
    /// tRCDmin, ps.
    pub trcd_min_ps: u32,
    /// tRPmin, ps.
    pub trp_min_ps: u32,
    /// tRASmin, ps.
    pub tras_min_ps: u32,
    /// tRCmin, ps.
    pub trc_min_ps: u32,
}

/// One SPD EEPROM that could be read.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SpdDevice {
    /// I2C device (`0-0050`).
    pub device: String,
    /// JEDEC memory type from SPD byte 2 (`DDR4`, ...).
    pub mem_type: Reading<String>,
    /// Decoded JEDEC timings.
    pub timings: Reading<SpdTimings>,
}

/// Memory inventory.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Memory {
    /// Installed RAM visible to the kernel, bytes (`MemTotal`).
    pub total_bytes: Reading<u64>,
    /// Swap size, bytes.
    pub swap_total_bytes: Reading<u64>,
    /// Number of DIMM slots on the board.
    pub slots_total: Reading<u32>,
    /// Error correction type reported by the firmware (`None`, `Multi-bit ECC`, ...).
    pub ecc_type: Reading<String>,
    /// DIMMs from SMBIOS; `PermissionDenied` without root or the helper.
    pub modules: Reading<Vec<MemoryModule>>,
    /// EDAC controllers; `NotPresent` when no EDAC driver is loaded (typical on consumer boards).
    pub edac: Reading<Vec<EdacController>>,
    /// DDR4 SPD timings, where the EEPROMs can be read (root-only, needs the `ee1004` driver).
    pub spd: Reading<Vec<SpdDevice>>,
}

const PLACEHOLDERS: &[&str] = &[
    "not specified",
    "unknown",
    "to be filled by o.e.m.",
    "default string",
    "none",
    "n/a",
    "undefined",
    "not applicable",
    "not provided",
    "[empty]",
    "<out of spec>",
    "oem",
];

/// Cleans a DMI string: trims, rejects firmware placeholders (`To Be Filled By O.E.M.`, all zeros...).
#[must_use]
pub fn clean_dmi_string(text: &str) -> Option<String> {
    let t = text.trim();
    if t.is_empty() || PLACEHOLDERS.contains(&t.to_ascii_lowercase().as_str()) || t.bytes().all(|b| b == b'0') {
        return None;
    }
    Some(crate::util::clip(t, 128))
}

fn dmi_field(v: Option<&str>, what: &str) -> Reading<String> {
    match v.and_then(clean_dmi_string) {
        Some(s) => Reading::Value(s),
        None => {
            Reading::missing_with(Unavailable::NotPresent, format!("{what}: firmware left it empty or a placeholder"))
        }
    }
}

fn parse_number_with_unit(v: &str, unit: &str) -> Option<u32> {
    let (n, u) = v.trim().split_once(' ')?;
    if !u.trim().eq_ignore_ascii_case(unit) {
        return None;
    }
    n.parse().ok()
}

fn parse_size(v: &str) -> Option<u64> {
    let (n, u) = v.trim().split_once(' ')?;
    let n: u64 = n.parse().ok()?;
    let mult = match u.trim().to_ascii_uppercase().as_str() {
        "KB" | "KIB" => 1024,
        "MB" | "MIB" => 1024 * 1024,
        "GB" | "GIB" => 1024 * 1024 * 1024,
        "TB" | "TIB" => 1024_u64.pow(4),
        _ => return None,
    };
    n.checked_mul(mult)
}

fn parse_volts_mv(v: &str) -> Option<u32> {
    let (n, u) = v.trim().split_once(' ')?;
    if !u.trim().eq_ignore_ascii_case("v") {
        return None;
    }
    let volts: f64 = n.parse().ok()?;
    if !(0.0..100.0).contains(&volts) {
        return None;
    }
    // Rounded conversion of a small, validated number.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    Some((volts * 1000.0).round() as u32)
}

fn speed(v: &str) -> Option<u32> {
    parse_number_with_unit(v, "MT/s").or_else(|| parse_number_with_unit(v, "MHz"))
}

/// Parses `dmidecode -t memory` text output. Tolerates arbitrary garbage: blocks that are not memory
/// devices are ignored, unparsable fields become `Unavailable`.
#[must_use]
pub fn parse_dmidecode_memory(text: &str) -> DmiMemory {
    let mut out = DmiMemory::default();
    let mut section: Option<&str> = None;
    let mut fields: Vec<(&str, &str)> = Vec::new();
    let mut blocks: Vec<(&str, Vec<(&str, &str)>)> = Vec::new();
    for line in text.lines() {
        if line.starts_with("Handle ") {
            if let Some(s) = section.take() {
                blocks.push((s, std::mem::take(&mut fields)));
            }
            section = Some("");
            fields.clear();
            continue;
        }
        let Some(sec) = section else { continue };
        if sec.is_empty() && !line.starts_with('\t') && !line.trim().is_empty() {
            section = Some(line.trim());
            continue;
        }
        if line.starts_with('\t')
            && let Some((k, v)) = line.split_once(':')
        {
            fields.push((k.trim(), v.trim()));
        }
    }
    if let Some(s) = section.take() {
        blocks.push((s, fields));
    }
    let mut seen_slots: std::collections::BTreeMap<String, u32> = std::collections::BTreeMap::new();
    for (name, f) in blocks {
        let get = |key: &str| f.iter().find(|(k, _)| *k == key).map(|(_, v)| *v);
        match name {
            "Physical Memory Array" if out.ecc_type.is_none() => {
                // "None" is a real answer here (no ECC), so the placeholder filter must not apply.
                out.ecc_type = get("Error Correction Type")
                    .map(str::trim)
                    .filter(|v| !v.is_empty() && !v.eq_ignore_ascii_case("unknown"))
                    .map(|v| crate::util::clip(v, 64));
            }
            "Memory Device" => {
                out.slots_total = out.slots_total.saturating_add(1);
                let size_text = get("Size").unwrap_or("");
                // `Size: No Module Installed` (empty slot) and `Size: Unknown` carry no module.
                let size = parse_size(size_text);
                let populated =
                    size.is_some() || (!size_text.is_empty() && !size_text.to_ascii_lowercase().contains("no module"));
                if !populated {
                    continue;
                }
                let locator = get("Locator").and_then(clean_dmi_string);
                let bank = get("Bank Locator").and_then(clean_dmi_string);
                let base = match (&bank, &locator) {
                    (Some(b), Some(l)) => format!("{b}/{l}"),
                    (None, Some(l)) => l.clone(),
                    (Some(b), None) => b.clone(),
                    (None, None) => "unnamed".to_string(),
                };
                let n = seen_slots.entry(base.clone()).or_default();
                let slot = if *n == 0 { base } else { format!("{base}#{n}") };
                *n += 1;
                let vol = |k: &str| match get(k).and_then(parse_volts_mv) {
                    Some(v) => Reading::Value(v),
                    None => Reading::missing_with(Unavailable::NotPresent, format!("{k} not reported")),
                };
                let num = |k: &str, f: fn(&str) -> Option<u32>| match get(k).and_then(f) {
                    Some(v) => Reading::Value(v),
                    None => Reading::missing_with(Unavailable::NotPresent, format!("{k} not reported")),
                };
                out.modules.push(MemoryModule {
                    slot,
                    locator: dmi_field(locator.as_deref(), "Locator"),
                    bank_locator: dmi_field(bank.as_deref(), "Bank Locator"),
                    size_bytes: match size {
                        Some(s) => Reading::Value(s),
                        None => Reading::missing_with(Unavailable::Error, format!("unparsable Size {size_text:?}")),
                    },
                    mem_type: dmi_field(get("Type"), "Type"),
                    form_factor: dmi_field(get("Form Factor"), "Form Factor"),
                    speed_mts: num("Speed", speed),
                    configured_speed_mts: match get("Configured Memory Speed")
                        .or_else(|| get("Configured Clock Speed"))
                        .and_then(speed)
                    {
                        Some(v) => Reading::Value(v),
                        None => Reading::missing_with(Unavailable::NotPresent, "Configured Memory Speed not reported"),
                    },
                    configured_voltage_mv: vol("Configured Voltage"),
                    min_voltage_mv: vol("Minimum Voltage"),
                    max_voltage_mv: vol("Maximum Voltage"),
                    manufacturer: dmi_field(get("Manufacturer"), "Manufacturer"),
                    part_number: dmi_field(get("Part Number"), "Part Number"),
                    serial_number: dmi_field(get("Serial Number"), "Serial Number"),
                    rank: num("Rank", |v| v.trim().parse().ok()),
                    data_width_bits: num("Data Width", |v| parse_number_with_unit(v, "bits")),
                    total_width_bits: num("Total Width", |v| parse_number_with_unit(v, "bits")),
                });
            }
            _ => {}
        }
    }
    out
}

/// Parses `/proc/meminfo` values (kB) into bytes.
#[must_use]
pub fn parse_meminfo_kb(text: &str, key: &str) -> Option<u64> {
    text.lines().find_map(|l| {
        let (k, v) = l.split_once(':')?;
        if k.trim() != key {
            return None;
        }
        let v = v.trim();
        let n = v.strip_suffix("kB").unwrap_or(v).trim().parse::<u64>().ok()?;
        n.checked_mul(1024)
    })
}

fn collect_edac(root: &SysRoot, cancel: &CancelToken) -> Result<Reading<Vec<EdacController>>, Cancelled> {
    let base = "/sys/devices/system/edac/mc";
    let names = match root.list_dir(base) {
        Reading::Value(n) => n,
        Reading::Unavailable(m) if m.kind == Unavailable::NotPresent => {
            return Ok(Reading::missing_with(Unavailable::NotPresent, "no EDAC memory controller driver loaded"));
        }
        Reading::Unavailable(m) => return Ok(Reading::Unavailable(m)),
    };
    let mut mcs = Vec::new();
    for mc in names.iter().filter(|n| n.starts_with("mc") && n[2..].bytes().all(|b| b.is_ascii_digit()) && n.len() > 2)
    {
        cancel.check()?;
        let d = format!("{base}/{mc}");
        let dimms = root.list_dir(&d).map(|entries| {
            entries
                .iter()
                .filter(|e| {
                    (e.starts_with("dimm") || e.starts_with("rank"))
                        && e.len() > 4
                        && e[4..].bytes().all(|b| b.is_ascii_digit())
                })
                .map(|e| {
                    let p = format!("{d}/{e}");
                    EdacDimm {
                        id: e.clone(),
                        label: read_text(root, &format!("{p}/dimm_label")),
                        location: read_text(root, &format!("{p}/dimm_location")),
                        size_mb: read_num(root, &format!("{p}/size")),
                        mem_type: read_text(root, &format!("{p}/dimm_mem_type")),
                        edac_mode: read_text(root, &format!("{p}/dimm_edac_mode")),
                        ce_count: read_num(root, &format!("{p}/dimm_ce_count")),
                        ue_count: read_num(root, &format!("{p}/dimm_ue_count")),
                    }
                })
                .collect::<Vec<_>>()
        });
        mcs.push(EdacController {
            id: mc.clone(),
            mc_name: read_text(root, &format!("{d}/mc_name")),
            size_mb: read_num(root, &format!("{d}/size_mb")),
            ce_count: read_num(root, &format!("{d}/ce_count")),
            ue_count: read_num(root, &format!("{d}/ue_count")),
            dimms,
        });
    }
    Ok(if mcs.is_empty() {
        Reading::missing_with(Unavailable::NotPresent, "EDAC present but no memory controllers registered")
    } else {
        Reading::Value(mcs)
    })
}

/// Decodes a DDR4 SPD image (JEDEC 21-C annex L). Returns `None` when the image is not DDR4 or too short.
#[must_use]
pub fn decode_ddr4_spd(spd: &[u8]) -> Option<SpdTimings> {
    if spd.len() < 128 || spd[2] != 0x0c {
        return None;
    }
    // Time bases: MTB = 125 ps; FTB = 1 ps. Fine offsets are signed bytes.
    let mtb = |b: u8| i64::from(b) * 125;
    let fine = |b: u8| i64::from(i8::from_ne_bytes([b]));
    let combine = |coarse: i64, fine_off: i64| u32::try_from((coarse + fine_off).max(0)).ok();
    let tck = combine(mtb(spd[18]), fine(*spd.get(125)?))?;
    let taa = combine(mtb(spd[24]), fine(*spd.get(123)?))?;
    let trcd = combine(mtb(spd[25]), fine(*spd.get(122)?))?;
    let trp = combine(mtb(spd[26]), fine(*spd.get(121)?))?;
    let tras = combine(i64::from((u16::from(spd[27] & 0x0f) << 8) | u16::from(spd[28])) * 125, 0)?;
    let trc = combine(i64::from((u16::from(spd[27] >> 4) << 8) | u16::from(spd[29])) * 125, fine(*spd.get(120)?))?;
    let mut cas = Vec::new();
    for (byte_idx, base) in [(20_usize, 7_u32), (21, 15), (22, 23), (23, 31)] {
        let mut b = spd[byte_idx];
        if byte_idx == 23 {
            b &= 0x7f; // bit 7 selects the low CL range; not decoded.
        }
        for bit in 0..8 {
            if b & (1 << bit) != 0 {
                cas.push(base + bit);
            }
        }
    }
    if tck == 0 || taa == 0 {
        return None;
    }
    Some(SpdTimings {
        tck_min_ps: tck,
        cas_latencies: cas,
        taa_min_ps: taa,
        trcd_min_ps: trcd,
        trp_min_ps: trp,
        tras_min_ps: tras,
        trc_min_ps: trc,
    })
}

fn collect_spd(root: &SysRoot, cancel: &CancelToken) -> Result<Reading<Vec<SpdDevice>>, Cancelled> {
    let base = "/sys/bus/i2c/drivers/ee1004";
    let names = match root.list_dir(base) {
        Reading::Value(n) => n,
        Reading::Unavailable(m) if m.kind == Unavailable::NotPresent => {
            return Ok(Reading::missing_with(
                Unavailable::Unsupported,
                "ee1004 (DDR4 SPD) driver not loaded; module timings are not exposed",
            ));
        }
        Reading::Unavailable(m) => return Ok(Reading::Unavailable(m)),
    };
    let mut devices = Vec::new();
    let mut first_err: Option<Missing> = None;
    for n in names.iter().filter(|n| n.contains('-') && n.as_bytes().first().is_some_and(u8::is_ascii_digit)) {
        cancel.check()?;
        match root.read_bytes(format!("{base}/{n}/eeprom")) {
            Reading::Value(bytes) => {
                let is_ddr4 = bytes.get(2) == Some(&0x0c);
                devices.push(SpdDevice {
                    device: n.clone(),
                    mem_type: if bytes.len() > 2 {
                        Reading::Value(spd_type_name(bytes[2]))
                    } else {
                        Reading::missing_with(Unavailable::Error, "SPD image shorter than 3 bytes")
                    },
                    timings: match decode_ddr4_spd(&bytes) {
                        Some(t) => Reading::Value(t),
                        None if !is_ddr4 => {
                            Reading::missing_with(Unavailable::Unsupported, "only DDR4 SPD decoding is implemented")
                        }
                        None => Reading::missing_with(Unavailable::Error, "malformed DDR4 SPD image"),
                    },
                });
            }
            Reading::Unavailable(m) => first_err = first_err.or(Some(m)),
        }
    }
    Ok(match (devices.is_empty(), first_err) {
        (false, _) => Reading::Value(devices),
        (true, Some(m)) => Reading::Unavailable(m),
        (true, None) => Reading::missing_with(Unavailable::NotPresent, "ee1004 driver bound to no SPD devices"),
    })
}

fn spd_type_name(byte: u8) -> String {
    match byte {
        0x0b => "DDR3".into(),
        0x0c => "DDR4".into(),
        0x12 => "DDR5".into(),
        0x13 => "LPDDR4".into(),
        0x14 => "LPDDR4X".into(),
        0x15 => "LPDDR5".into(),
        other => format!("JEDEC type 0x{other:02x}"),
    }
}

/// Where the DIMM detail comes from.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum DmiSource {
    /// Run `program args...` (default: `dmidecode -t memory`).
    Command {
        /// Program name or path.
        program: String,
        /// Arguments.
        args: Vec<String>,
    },
    /// Output already obtained by the caller (for example via the privileged helper).
    Text(String),
    /// Do not collect DIMM details.
    Disabled,
    /// `dmidecode -t memory` (resolved lazily so `Default` stays trivial).
    #[default]
    Dmidecode,
}

/// Collects the memory inventory.
///
/// # Errors
/// [`Cancelled`] when `cancel` fires.
pub fn collect(
    root: &SysRoot,
    runner: &dyn hypsicare_core::CommandRunner,
    dmi: &DmiSource,
    cancel: &CancelToken,
) -> Result<Memory, Cancelled> {
    let meminfo = root.read_to_string("/proc/meminfo");
    let from_meminfo = |key: &str| match &meminfo {
        Reading::Value(t) => match parse_meminfo_kb(t, key) {
            Some(v) => Reading::Value(v),
            None => Reading::missing_with(Unavailable::Error, format!("/proc/meminfo has no usable {key}")),
        },
        Reading::Unavailable(m) => Reading::Unavailable(m.clone()),
    };

    let dmi_text: Reading<String> = match dmi {
        DmiSource::Text(t) => Reading::Value(t.clone()),
        DmiSource::Disabled => {
            Reading::missing_with(Unavailable::NotSampled, "DIMM collection disabled by configuration")
        }
        DmiSource::Command { program, args } => {
            let a: Vec<&str> = args.iter().map(String::as_str).collect();
            run_dmi(runner, cancel, program, &a)
        }
        DmiSource::Dmidecode => run_dmi(runner, cancel, "dmidecode", &["-t", "memory"]),
    };
    cancel.check()?;
    let (modules, slots_total, ecc_type) = match dmi_text {
        Reading::Value(t) => {
            let parsed = parse_dmidecode_memory(&t);
            if parsed.slots_total == 0 {
                let m =
                    Missing::unsupported("dmidecode output contains no Memory Device entries (no SMBIOS memory data)");
                (Reading::Unavailable(m.clone()), Reading::Unavailable(m.clone()), Reading::Unavailable(m))
            } else {
                (
                    Reading::Value(parsed.modules),
                    Reading::Value(parsed.slots_total),
                    match parsed.ecc_type {
                        Some(e) => Reading::Value(e),
                        None => Reading::missing_with(Unavailable::NotPresent, "no Error Correction Type reported"),
                    },
                )
            }
        }
        Reading::Unavailable(m) => {
            (Reading::Unavailable(m.clone()), Reading::Unavailable(m.clone()), Reading::Unavailable(m))
        }
    };

    Ok(Memory {
        total_bytes: from_meminfo("MemTotal"),
        swap_total_bytes: from_meminfo("SwapTotal"),
        slots_total,
        ecc_type,
        modules,
        edac: collect_edac(root, cancel)?,
        spd: collect_spd(root, cancel)?,
    })
}

fn run_dmi(
    runner: &dyn hypsicare_core::CommandRunner,
    cancel: &CancelToken,
    program: &str,
    args: &[&str],
) -> Reading<String> {
    match crate::util::run_tool(runner, cancel, program, args) {
        Err(m) if m.kind == Unavailable::ServiceAbsent => {
            Reading::missing_with(Unavailable::ServiceAbsent, format!("{program} is not installed ({DMI_UNLOCK_HINT})"))
        }
        Err(m) => Reading::Unavailable(m),
        Ok(out) if out.success() => Reading::Value(out.stdout_lossy()),
        Ok(out) => {
            let m = crate::util::classify_failure(program, &out);
            let denied = m.kind == Unavailable::PermissionDenied
                || out.stderr_lossy().to_ascii_lowercase().contains("/dev/mem")
                || out.exit.code == Some(1) && out.stdout.is_empty();
            if denied {
                Reading::missing_with(Unavailable::PermissionDenied, format!("{} ({DMI_UNLOCK_HINT})", m.detail))
            } else {
                Reading::Unavailable(m)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DMI: &str = "# dmidecode 3.6\nGetting SMBIOS data from sysfs.\nSMBIOS 3.3.0 present.\n\nHandle 0x002E, DMI type 16, 23 bytes\nPhysical Memory Array\n\tLocation: System Board Or Motherboard\n\tError Correction Type: None\n\tMaximum Capacity: 128 GB\n\nHandle 0x0030, DMI type 17, 40 bytes\nMemory Device\n\tTotal Width: 64 bits\n\tData Width: 64 bits\n\tSize: 16 GB\n\tForm Factor: DIMM\n\tLocator: DIMM 1\n\tBank Locator: P0 CHANNEL A\n\tType: DDR4\n\tSpeed: 3200 MT/s\n\tManufacturer: Corsair\n\tSerial Number: 0A1B2C3D\n\tPart Number: CMK32GX4M2B3200C16\n\tRank: 2\n\tConfigured Memory Speed: 2133 MT/s\n\tMinimum Voltage: 1.2 V\n\tMaximum Voltage: 1.35 V\n\tConfigured Voltage: 1.2 V\n\nHandle 0x0031, DMI type 17, 40 bytes\nMemory Device\n\tSize: No Module Installed\n\tLocator: DIMM 2\n\tBank Locator: P0 CHANNEL A\n\nHandle 0x0032, DMI type 17, 40 bytes\nMemory Device\n\tSize: 8192 MB\n\tLocator: DIMM 3\n\tBank Locator: P0 CHANNEL B\n\tType: DDR4\n\tSpeed: Unknown\n\tManufacturer: To Be Filled By O.E.M.\n\tSerial Number: 00000000\n";

    #[test]
    fn parses_modules() {
        let p = parse_dmidecode_memory(DMI);
        assert_eq!(p.slots_total, 3);
        assert_eq!(p.ecc_type.as_deref(), Some("None"));
        assert_eq!(p.modules.len(), 2);
        let m = &p.modules[0];
        assert_eq!(m.slot, "P0 CHANNEL A/DIMM 1");
        assert_eq!(m.size_bytes, Reading::Value(16 * 1024 * 1024 * 1024));
        assert_eq!(m.speed_mts, Reading::Value(3200));
        assert_eq!(m.configured_speed_mts, Reading::Value(2133));
        assert_eq!(m.configured_voltage_mv, Reading::Value(1200));
        assert_eq!(m.max_voltage_mv, Reading::Value(1350));
        assert_eq!(m.rank, Reading::Value(2));
        let m2 = &p.modules[1];
        assert_eq!(m2.size_bytes, Reading::Value(8 * 1024 * 1024 * 1024));
        assert!(m2.speed_mts.is_unavailable());
        assert!(m2.manufacturer.is_unavailable());
        assert!(m2.serial_number.is_unavailable());
    }

    #[test]
    fn malformed_dmidecode_is_harmless() {
        for text in [
            "",
            "garbage\n\tSize: 4 GB\n",
            "Handle 0x1\n\tSize: 4 GB\nMemory Device\n",
            "Handle\nMemory Device\n\tSize: banana\n",
        ] {
            let p = parse_dmidecode_memory(text);
            assert!(p.modules.iter().all(|m| m.size_bytes.is_unavailable() || m.size_bytes.is_value()));
        }
        let p = parse_dmidecode_memory("Handle 0x1, DMI type 17\nMemory Device\n\tSize: banana\n\tLocator: X\n");
        assert_eq!(p.modules.len(), 1);
        assert!(p.modules[0].size_bytes.is_unavailable());
    }

    #[test]
    fn meminfo() {
        assert_eq!(
            parse_meminfo_kb("MemTotal:       65800000 kB\nSwapTotal: 0 kB\n", "MemTotal"),
            Some(65_800_000 * 1024)
        );
        assert_eq!(parse_meminfo_kb("MemTotal: x kB\n", "MemTotal"), None);
        assert_eq!(parse_meminfo_kb("MemTotal: 18446744073709551615 kB\n", "MemTotal"), None);
    }

    #[test]
    fn ddr4_spd_decode() {
        let mut spd = vec![0_u8; 256];
        spd[2] = 0x0c;
        spd[18] = 0x08; // 1000 ps (DDR4-2000)... 8 * 125
        spd[24] = 0x6e; // 110 * 125 = 13750 ps
        spd[123] = 0xf6u8; // -10 ps -> 13740
        spd[25] = 0x6e;
        spd[26] = 0x6e;
        spd[27] = 0x11;
        spd[28] = 0x20;
        spd[29] = 0x08;
        spd[20] = 0b1111_1100; // CL 9..14
        let t = decode_ddr4_spd(&spd).expect("valid");
        assert_eq!(t.tck_min_ps, 1000);
        assert_eq!(t.taa_min_ps, 13_740);
        assert_eq!(t.cas_latencies, vec![9, 10, 11, 12, 13, 14]);
        assert_eq!(t.tras_min_ps, (0x120) * 125);
        assert_eq!(t.trc_min_ps, (0x108) * 125);
        assert!(decode_ddr4_spd(&spd[..64]).is_none());
        spd[2] = 0x12;
        assert!(decode_ddr4_spd(&spd).is_none());
    }
}
