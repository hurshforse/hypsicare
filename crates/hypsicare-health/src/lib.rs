//! `hypsicare-health`: storage and motherboard health.
//!
//! * [`storage`]: the storage map (disks, partitions, LUKS/dm/LVM/md/btrfs layers, filesystems, mounts, usage).
//! * [`smart`]: typed drive health from `smartctl --json` and `nvme-cli` JSON, access model with the
//!   privileged-helper fallback, self-test requests and progress, and evidence-framed findings.
//! * [`events`]: selecting the kernel events that concern one drive.
//! * [`board`]: hwmon sensors, EDAC memory-controller counters, PCIe AER counters, machine-check counts.
//!
//! Every measurement is a [`hypsicare_core::Reading`]: a missing value is never zero and never a pass.
//! Findings are phrased as evidence worth investigating, never as a verdict on a drive or a board; see
//! [`HEALTH_DISCLAIMER`] and [`board::BOARD_DISCLAIMER`].

#![forbid(unsafe_code)]

pub mod board;
pub mod events;
pub mod smart;
pub mod storage;
pub(crate) mod util;

/// Text the UI must show next to storage health findings.
pub const HEALTH_DISCLAIMER: &str = "Drive health information is what the drive itself reports (SMART / NVMe logs). It is evidence worth investigating, not a verdict: a drive can report no problems and still fail, and a drive that reports problems may keep working. This is not a certification of the drive. Keep backups of data you care about.";
