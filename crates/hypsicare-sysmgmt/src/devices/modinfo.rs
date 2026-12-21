//! `modinfo` output parsing and firmware file presence checks.

use crate::common::valid_module_name;
use hypsicare_core::{CommandRunner, CommandSpec, Missing, Reading, SysRoot, Unavailable};
use serde::{Deserialize, Serialize};
use std::time::Duration;

/// Fields of `modinfo <module>` that matter here.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModInfo {
    /// `filename:` (absolute path of the `.ko` file); `(builtin)` modules have none.
    pub filename: Option<String>,
    /// `version:`.
    pub version: Option<String>,
    /// `srcversion:`.
    pub srcversion: Option<String>,
    /// `vermagic:`.
    pub vermagic: Option<String>,
    /// `license:`.
    pub license: Option<String>,
    /// `description:`. Untrusted text.
    pub description: Option<String>,
    /// `intree: Y` was present.
    pub intree: bool,
    /// `signer:` (module signature present).
    pub signer: Option<String>,
    /// Every `firmware:` entry.
    pub firmware: Vec<String>,
    /// `depends:` entries.
    pub depends: Vec<String>,
}

/// Parses `modinfo` text (`key:   value` lines).
#[must_use]
pub fn parse_modinfo(text: &str) -> ModInfo {
    let mut m = ModInfo::default();
    for line in text.lines() {
        let Some((k, v)) = line.split_once(':') else { continue };
        let v = v.trim();
        if v.is_empty() && k != "intree" {
            continue;
        }
        let some = || Some(v.chars().take(512).collect::<String>());
        match k {
            "filename" => m.filename = some(),
            "version" => m.version = some(),
            "srcversion" => m.srcversion = some(),
            "vermagic" => m.vermagic = some(),
            "license" => m.license = some(),
            "description" => m.description = some(),
            "signer" => m.signer = some(),
            "intree" => m.intree = v.eq_ignore_ascii_case("y"),
            "firmware" => {
                if m.firmware.len() < 4096 {
                    m.firmware.push(v.chars().take(256).collect());
                }
            }
            "depends" => {
                m.depends = v.split(',').filter(|d| !d.is_empty() && valid_module_name(d)).map(str::to_string).collect()
            }
            _ => {}
        }
    }
    m
}

/// Runs `modinfo <module>` through `runner`.
#[must_use]
pub fn fetch_modinfo(runner: &dyn CommandRunner, module: &str) -> Reading<ModInfo> {
    if !valid_module_name(module) {
        return Reading::missing_with(Unavailable::Error, "invalid module name");
    }
    let spec =
        CommandSpec::new("modinfo", [module.to_string()]).timeout(Duration::from_secs(5)).output_cap(2 * 1024 * 1024);
    match runner.run(&spec) {
        Ok(o) if o.success() => Reading::Value(parse_modinfo(&o.stdout_lossy())),
        Ok(o) if o.timed_out => Reading::missing_with(Unavailable::Error, "modinfo timed out"),
        Ok(o) => {
            let e = o.stderr_lossy();
            let first: String = e.lines().next().unwrap_or("").chars().take(160).collect();
            let kind = if first.contains("not found") { Unavailable::NotPresent } else { Unavailable::Error };
            Reading::Unavailable(Missing::with_detail(kind, format!("modinfo {module}: {first}")))
        }
        Err(m) => Reading::Unavailable(m),
    }
}

/// How many of a module's declared firmware files exist under `/lib/firmware` (also `.xz`, `.zst`, `.gz`).
/// Returns `(present, missing)`.
#[must_use]
pub fn firmware_presence(root: &SysRoot, files: &[String]) -> (usize, usize) {
    let mut present = 0;
    let mut missing = 0;
    for f in files {
        if f.is_empty() || f.starts_with('/') || f.split('/').any(|c| c == ".." || c.is_empty()) {
            missing += 1;
            continue;
        }
        let here = ["", ".xz", ".zst", ".gz"].iter().any(|ext| {
            ["/lib/firmware", "/usr/lib/firmware"].iter().any(|base| root.exists(format!("{base}/{f}{ext}")))
        });
        if here {
            present += 1;
        } else {
            missing += 1;
        }
    }
    (present, missing)
}

#[cfg(test)]
mod tests {
    use super::*;
    use hypsicare_core::ScriptedCommandRunner;

    const SAMPLE: &str = "filename:       /lib/modules/6.8.0/kernel/drivers/net/wireless/intel/iwlwifi/iwlwifi.ko.zst\nfirmware:       iwlwifi-so-a0-gf-a0-89.ucode\nfirmware:       iwlwifi-ty-a0-gf-a0-86.ucode\nlicense:        GPL\ndescription:    Intel(R) Wireless WiFi driver for Linux\nsrcversion:     0123456789ABCDEF01234567\ndepends:        cfg80211,\nintree:         Y\nname:           iwlwifi\nvermagic:       6.8.0 SMP preempt mod_unload\nsigner:         Fedora kernel signing key\n";

    #[test]
    fn parses_fields() {
        let m = parse_modinfo(SAMPLE);
        assert_eq!(m.firmware.len(), 2);
        assert!(m.intree);
        assert_eq!(m.depends, ["cfg80211"]);
        assert_eq!(m.signer.as_deref(), Some("Fedora kernel signing key"));
        assert!(m.filename.as_deref().is_some_and(|f| f.ends_with("iwlwifi.ko.zst")));
        let m = parse_modinfo("garbage\n:\nfilename:\nname: x\n");
        assert_eq!(m, ModInfo::default());
    }

    #[test]
    fn fetch_maps_failures() {
        let r = ScriptedCommandRunner::new();
        r.ok("modinfo", &["iwlwifi"], SAMPLE);
        r.exit("modinfo", &["ghost"], 1, "", "modinfo: ERROR: Module ghost not found.\n");
        r.absent("modinfo-missing");
        assert!(fetch_modinfo(&r, "iwlwifi").is_value());
        assert_eq!(fetch_modinfo(&r, "ghost").missing_reason().map(|m| m.kind), Some(Unavailable::NotPresent));
        assert!(fetch_modinfo(&r, "--help").is_unavailable());
        assert!(fetch_modinfo(&r, "a b").is_unavailable());
        assert_eq!(r.calls().len(), 2, "invalid names are never executed");
        let r2 = ScriptedCommandRunner::new();
        r2.absent("modinfo");
        assert_eq!(fetch_modinfo(&r2, "x").missing_reason().map(|m| m.kind), Some(Unavailable::ServiceAbsent));
    }

    #[test]
    fn firmware_presence_checks_compressed_variants_and_rejects_traversal() {
        let d = tempfile::tempdir().expect("tmp");
        let root = SysRoot::new(d.path());
        for p in ["/lib/firmware/a.bin", "/lib/firmware/sub/b.bin.zst", "/usr/lib/firmware/c.bin.xz"] {
            let path = root.path(p);
            std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
            std::fs::write(path, "x").expect("write");
        }
        let files: Vec<String> = ["a.bin", "sub/b.bin", "c.bin", "missing.bin", "../etc/passwd", "/etc/passwd", "a//b"]
            .iter()
            .map(|s| (*s).to_string())
            .collect();
        assert_eq!(firmware_presence(&root, &files), (3, 4));
    }
}
