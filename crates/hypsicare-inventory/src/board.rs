//! Motherboard, system, BIOS/UEFI identity (DMI sysfs), firmware mode and Secure Boot state.

use crate::memory::clean_dmi_string;
use crate::util::read_text;
use hypsicare_core::{Reading, SysRoot, Unavailable};
use serde::{Deserialize, Serialize};

/// Whether the machine booted through UEFI or legacy BIOS.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum FirmwareMode {
    /// UEFI (`/sys/firmware/efi` exists).
    Uefi,
    /// Legacy BIOS/CSM boot.
    LegacyBios,
    /// Not recognised by this version.
    #[serde(other)]
    Unknown,
}

/// System, baseboard and chassis identity from `/sys/class/dmi/id`.
///
/// Serial numbers and the product UUID are root-only on most distributions and are reported as
/// `PermissionDenied` for an unprivileged user.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Board {
    /// System manufacturer.
    pub system_vendor: Reading<String>,
    /// Product name.
    pub product_name: Reading<String>,
    /// Product family.
    pub product_family: Reading<String>,
    /// Product version.
    pub product_version: Reading<String>,
    /// Product SKU.
    pub product_sku: Reading<String>,
    /// System serial number (root-only).
    pub product_serial: Reading<String>,
    /// System UUID (root-only).
    pub product_uuid: Reading<String>,
    /// Baseboard manufacturer.
    pub board_vendor: Reading<String>,
    /// Baseboard name.
    pub board_name: Reading<String>,
    /// Baseboard revision.
    pub board_version: Reading<String>,
    /// Baseboard serial number (root-only).
    pub board_serial: Reading<String>,
    /// Chassis type, decoded (`Desktop`, `Laptop`, ...).
    pub chassis_type: Reading<String>,
    /// Chassis manufacturer.
    pub chassis_vendor: Reading<String>,
    /// Chassis serial number (root-only).
    pub chassis_serial: Reading<String>,
}

/// BIOS/UEFI firmware identity and boot mode.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Bios {
    /// BIOS vendor.
    pub vendor: Reading<String>,
    /// BIOS version string.
    pub version: Reading<String>,
    /// BIOS release date as the firmware prints it (`MM/DD/YYYY`).
    pub date: Reading<String>,
    /// System BIOS major.minor release.
    pub release: Reading<String>,
    /// UEFI vs legacy.
    pub firmware_mode: Reading<FirmwareMode>,
    /// Secure Boot enabled (from the `SecureBoot` EFI variable).
    pub secure_boot: Reading<bool>,
    /// Secure Boot setup mode (keys not enrolled).
    pub setup_mode: Reading<bool>,
}

const EFI_GLOBAL: &str = "8be4df61-93ca-11d2-aa0d-00e098032b8c";

fn dmi(root: &SysRoot, name: &str) -> Reading<String> {
    let path = format!("/sys/class/dmi/id/{name}");
    read_text(root, &path).and_then(|t| match clean_dmi_string(&t) {
        Some(v) => Reading::Value(v),
        None => {
            Reading::missing_with(Unavailable::NotPresent, format!("{name}: firmware left it empty or a placeholder"))
        }
    })
}

/// Decodes an SMBIOS chassis type number.
#[must_use]
pub fn chassis_type_name(code: u32) -> &'static str {
    match code {
        1 => "Other",
        2 => "Unknown",
        3 => "Desktop",
        4 => "Low Profile Desktop",
        5 => "Pizza Box",
        6 => "Mini Tower",
        7 => "Tower",
        8 => "Portable",
        9 => "Laptop",
        10 => "Notebook",
        11 => "Hand Held",
        12 => "Docking Station",
        13 => "All In One",
        14 => "Sub Notebook",
        15 => "Space-saving",
        16 => "Lunch Box",
        17 => "Main Server Chassis",
        18 => "Expansion Chassis",
        19 => "Sub Chassis",
        20 => "Bus Expansion Chassis",
        21 => "Peripheral Chassis",
        22 => "RAID Chassis",
        23 => "Rack Mount Chassis",
        24 => "Sealed-case PC",
        30 => "Tablet",
        31 => "Convertible",
        32 => "Detachable",
        33 => "IoT Gateway",
        34 => "Embedded PC",
        35 => "Mini PC",
        36 => "Stick PC",
        _ => "Unrecognised",
    }
}

/// Reads a one-byte EFI boolean variable (4 attribute bytes then the value).
fn efi_flag(root: &SysRoot, name: &str) -> Reading<bool> {
    let path = format!("/sys/firmware/efi/efivars/{name}-{EFI_GLOBAL}");
    root.read_bytes(&path).and_then(|b| match b.as_slice() {
        [_, _, _, _, v] => Reading::Value(*v != 0),
        _ => Reading::missing_with(Unavailable::Error, format!("{path}: unexpected size {}", b.len())),
    })
}

/// Collects the board identity.
#[must_use]
pub fn collect_board(root: &SysRoot) -> Board {
    let chassis_type = read_text(root, "/sys/class/dmi/id/chassis_type").and_then(|t| match t.parse::<u32>() {
        Ok(c) => Reading::Value(chassis_type_name(c).to_string()),
        Err(_) => Reading::missing_with(Unavailable::Error, format!("chassis_type: not a number ({t:?})")),
    });
    Board {
        system_vendor: dmi(root, "sys_vendor"),
        product_name: dmi(root, "product_name"),
        product_family: dmi(root, "product_family"),
        product_version: dmi(root, "product_version"),
        product_sku: dmi(root, "product_sku"),
        product_serial: dmi(root, "product_serial"),
        product_uuid: dmi(root, "product_uuid"),
        board_vendor: dmi(root, "board_vendor"),
        board_name: dmi(root, "board_name"),
        board_version: dmi(root, "board_version"),
        board_serial: dmi(root, "board_serial"),
        chassis_type,
        chassis_vendor: dmi(root, "chassis_vendor"),
        chassis_serial: dmi(root, "chassis_serial"),
    }
}

/// Collects BIOS identity, firmware mode and Secure Boot state.
#[must_use]
pub fn collect_bios(root: &SysRoot) -> Bios {
    let mode = if root.is_dir("/sys/firmware/efi") {
        Reading::Value(FirmwareMode::Uefi)
    } else if root.is_dir("/sys/class/dmi/id") {
        Reading::Value(FirmwareMode::LegacyBios)
    } else {
        Reading::missing_with(Unavailable::Unsupported, "no /sys/firmware/efi and no DMI: firmware type cannot be told")
    };
    let (secure_boot, setup_mode) = match &mode {
        Reading::Value(FirmwareMode::Uefi) => (efi_flag(root, "SecureBoot"), efi_flag(root, "SetupMode")),
        Reading::Value(_) => {
            let m = Reading::missing_with(Unavailable::NotPresent, "legacy BIOS boot: no Secure Boot");
            (m.clone(), m)
        }
        Reading::Unavailable(m) => (Reading::Unavailable(m.clone()), Reading::Unavailable(m.clone())),
    };
    Bios {
        vendor: dmi(root, "bios_vendor"),
        version: dmi(root, "bios_version"),
        date: dmi(root, "bios_date"),
        release: dmi(root, "bios_release"),
        firmware_mode: mode,
        secure_boot,
        setup_mode,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chassis() {
        assert_eq!(chassis_type_name(3), "Desktop");
        assert_eq!(chassis_type_name(9), "Laptop");
        assert_eq!(chassis_type_name(9999), "Unrecognised");
    }
}
