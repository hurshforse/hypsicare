//! CPU inventory: identity, microcode, topology, caches, feature flags and frequency limits.

use crate::util::{format_cpu_list, parse_cpu_list, parse_size_suffix, read_num, read_text, some_or_absent};
use hypsicare_core::{CancelToken, Cancelled, Reading, SysRoot, Unavailable};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

/// CPU feature flags worth recording in an inventory (a small, stable subset of `/proc/cpuinfo` flags).
pub const FLAGS_OF_INTEREST: &[&str] = &[
    "adx",
    "aes",
    "amx_bf16",
    "amx_int8",
    "amx_tile",
    "avx",
    "avx2",
    "avx512_bf16",
    "avx512_vnni",
    "avx512bw",
    "avx512cd",
    "avx512dq",
    "avx512f",
    "avx512vl",
    "avx_vnni",
    "bmi1",
    "bmi2",
    "fma",
    "hypervisor",
    "pclmulqdq",
    "rdrand",
    "rdseed",
    "sev",
    "sev_es",
    "sgx",
    "sha_ni",
    "sse4_1",
    "sse4_2",
    "svm",
    "vaes",
    "vmx",
];

/// Kind of a CPU cache.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum CacheKind {
    /// Data cache.
    Data,
    /// Instruction cache.
    Instruction,
    /// Unified cache.
    Unified,
    /// A kind this version does not know.
    #[serde(other)]
    Unknown,
}

/// One distinct cache (shared caches appear once, not once per CPU).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CpuCache {
    /// Stable name: `L1d`, `L1i`, `L2`, `L3`, with `#<n>` appended when several instances exist (`L3#1`).
    pub name: String,
    /// Cache level (1..=4).
    pub level: Reading<u32>,
    /// Data / instruction / unified.
    pub kind: Reading<CacheKind>,
    /// Size of one instance in bytes.
    pub size_bytes: Reading<u64>,
    /// Cache line size in bytes.
    pub line_size: Reading<u64>,
    /// Associativity (ways).
    pub ways: Reading<u64>,
    /// CPUs sharing this instance, as a kernel cpu list (`0-1,16-17`).
    pub shared_cpus: Reading<String>,
}

/// One logical CPU in the topology.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CpuThread {
    /// Logical CPU number.
    pub cpu: u32,
    /// Whether the CPU is online.
    pub online: Reading<bool>,
    /// Physical package (socket) id.
    pub package: Reading<u32>,
    /// Die id inside the package.
    pub die: Reading<u32>,
    /// Core id (unique per package/die).
    pub core_id: Reading<u32>,
    /// Logical CPUs on the same core (SMT siblings, including itself).
    pub smt_siblings: Reading<Vec<u32>>,
    /// NUMA node.
    pub numa_node: Reading<u32>,
}

/// Performance/efficiency core split on hybrid CPUs (Intel `cpu_core`/`cpu_atom` PMU devices).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HybridCores {
    /// Logical CPUs that are performance cores.
    pub performance_cpus: Vec<u32>,
    /// Logical CPUs that are efficiency cores.
    pub efficiency_cpus: Vec<u32>,
}

/// CPU inventory.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Cpu {
    /// Vendor string (`GenuineIntel`, `AuthenticAMD`, ...).
    pub vendor: Reading<String>,
    /// Marketing model name.
    pub model_name: Reading<String>,
    /// CPU family (x86 `cpu family`).
    pub family: Reading<u32>,
    /// CPU model number.
    pub model: Reading<u32>,
    /// Stepping.
    pub stepping: Reading<u32>,
    /// Loaded microcode revision (text, as the kernel prints it, e.g. `0x8701034`).
    pub microcode: Reading<String>,
    /// Number of physical packages.
    pub sockets: Reading<u32>,
    /// Number of physical cores (all sockets).
    pub physical_cores: Reading<u32>,
    /// Number of online logical CPUs.
    pub threads: Reading<u32>,
    /// Whether SMT/hyper-threading is active.
    pub smt_active: Reading<bool>,
    /// Performance/efficiency split; `NotPresent` on non-hybrid CPUs.
    pub hybrid: Reading<HybridCores>,
    /// Per logical CPU topology.
    pub topology: Reading<Vec<CpuThread>>,
    /// Distinct caches.
    pub caches: Reading<Vec<CpuCache>>,
    /// Feature flags of interest that this CPU reports (sorted).
    pub flags_of_interest: Reading<Vec<String>>,
    /// Lowest frequency the cpufreq driver allows, kHz (limit, not a live reading).
    pub freq_min_khz: Reading<u64>,
    /// Highest frequency (boost) the cpufreq driver allows, kHz.
    pub freq_max_khz: Reading<u64>,
    /// Base (guaranteed) frequency, kHz, where the driver exposes it.
    pub freq_base_khz: Reading<u64>,
}

/// Identity fields parsed from the first block of `/proc/cpuinfo`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CpuInfo {
    /// Vendor id.
    pub vendor: Option<String>,
    /// Model name.
    pub model_name: Option<String>,
    /// Family.
    pub family: Option<u32>,
    /// Model.
    pub model: Option<u32>,
    /// Stepping.
    pub stepping: Option<u32>,
    /// Microcode.
    pub microcode: Option<String>,
    /// All feature flags of the first CPU.
    pub flags: BTreeSet<String>,
    /// Number of `processor` entries.
    pub processors: u32,
}

/// Parses `/proc/cpuinfo` (x86 and Arm layouts). Only the first CPU block provides identity; the
/// number of `processor` lines is counted. Unknown or malformed lines are ignored.
#[must_use]
pub fn parse_cpuinfo(text: &str) -> CpuInfo {
    let mut info = CpuInfo::default();
    let mut in_first = true;
    let mut seen_processor = false;
    for line in text.lines() {
        let Some((k, v)) = line.split_once(':') else {
            if line.trim().is_empty() && seen_processor {
                in_first = false;
            }
            continue;
        };
        let (k, v) = (k.trim(), v.trim());
        if k == "processor" {
            info.processors = info.processors.saturating_add(1);
            if info.processors > 1 {
                in_first = false;
            }
            seen_processor = true;
            continue;
        }
        if !in_first || v.is_empty() {
            continue;
        }
        match k {
            "vendor_id" => info.vendor = Some(v.to_string()),
            "model name" | "Model Name" => info.model_name = Some(v.to_string()),
            "cpu family" => info.family = v.parse().ok(),
            "model" => info.model = v.parse().ok(),
            "stepping" => info.stepping = v.parse().ok(),
            "microcode" => info.microcode = Some(v.to_string()),
            "flags" | "Features" => info.flags = v.split_whitespace().map(str::to_string).collect(),
            "CPU implementer" if info.vendor.is_none() => info.vendor = Some(format!("arm:{v}")),
            "CPU architecture" if info.family.is_none() => info.family = v.parse().ok(),
            "CPU part" if info.model.is_none() => info.model = crate::util::parse_hex(v),
            "CPU revision" if info.stepping.is_none() => info.stepping = v.parse().ok(),
            _ => {}
        }
    }
    info
}

fn num32(root: &SysRoot, path: &str) -> Reading<u32> {
    read_num(root, path).and_then(|v| match u32::try_from(v) {
        Ok(v) => Reading::Value(v),
        Err(_) => Reading::missing_with(Unavailable::Error, format!("{path}: value out of range")),
    })
}

fn cpu_list(root: &SysRoot, path: &str) -> Reading<Vec<u32>> {
    read_text(root, path).and_then(|t| match parse_cpu_list(&t) {
        Some(v) => Reading::Value(v),
        None => Reading::missing_with(Unavailable::Error, format!("{path}: malformed cpu list")),
    })
}

/// Lists logical CPU numbers from `/sys/devices/system/cpu/cpuN` directories.
fn cpu_ids(root: &SysRoot) -> Reading<Vec<u32>> {
    root.list_dir("/sys/devices/system/cpu").and_then(|names| {
        let mut v: Vec<u32> = names
            .iter()
            .filter_map(|n| n.strip_prefix("cpu").filter(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())))
            .filter_map(|s| s.parse().ok())
            .collect();
        v.sort_unstable();
        v.dedup();
        if v.is_empty() {
            Reading::missing_with(Unavailable::NotPresent, "no cpuN directories in /sys/devices/system/cpu")
        } else {
            Reading::Value(v)
        }
    })
}

fn collect_topology(root: &SysRoot, ids: &[u32], cancel: &CancelToken) -> Result<Vec<CpuThread>, Cancelled> {
    let mut out = Vec::with_capacity(ids.len());
    for &cpu in ids {
        cancel.check()?;
        let base = format!("/sys/devices/system/cpu/cpu{cpu}");
        // The kernel creates `online` only for hot-pluggable CPUs; a CPU without the file cannot be
        // offlined, and it is listed in cpuN so it is online.
        let online = if !root.exists(format!("{base}/online")) {
            Reading::Value(true)
        } else {
            read_text(root, &format!("{base}/online")).and_then(|t| match t.as_str() {
                "1" => Reading::Value(true),
                "0" => Reading::Value(false),
                other => {
                    Reading::missing_with(Unavailable::Error, format!("{base}/online: unexpected value {other:?}"))
                }
            })
        };
        let numa_node = root.list_dir(&base).and_then(|names| {
            let node = names.iter().find_map(|n| {
                n.strip_prefix("node").filter(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))?.parse().ok()
            });
            some_or_absent(node, "no nodeN link")
        });
        out.push(CpuThread {
            cpu,
            online,
            package: num32(root, &format!("{base}/topology/physical_package_id")),
            die: num32(root, &format!("{base}/topology/die_id")),
            core_id: num32(root, &format!("{base}/topology/core_id")),
            smt_siblings: cpu_list(root, &format!("{base}/topology/thread_siblings_list")),
            numa_node,
        });
    }
    Ok(out)
}

fn collect_caches(root: &SysRoot, ids: &[u32], cancel: &CancelToken) -> Result<Reading<Vec<CpuCache>>, Cancelled> {
    // (level, kind, shared list) -> first cpu/index that has it
    let mut seen: BTreeSet<(u32, CacheKind, String)> = BTreeSet::new();
    let mut found: Vec<(u32, CacheKind, String, String)> = Vec::new(); // level, kind, shared, dir
    let mut any_dir = false;
    for &cpu in ids {
        cancel.check()?;
        let dir = format!("/sys/devices/system/cpu/cpu{cpu}/cache");
        let Reading::Value(names) = root.list_dir(&dir) else { continue };
        for n in names.iter().filter(|n| n.starts_with("index")) {
            any_dir = true;
            let d = format!("{dir}/{n}");
            let level = num32(root, &format!("{d}/level"));
            let kind = read_text(root, &format!("{d}/type")).map(|t| parse_cache_kind(&t));
            let shared = read_text(root, &format!("{d}/shared_cpu_list"));
            let (Reading::Value(level), Reading::Value(kind)) = (level, kind) else { continue };
            // The sharing list normalises per instance; without one, key on the cpu so it stays distinct.
            let shared_key = match shared {
                Reading::Value(s) => s,
                Reading::Unavailable(_) => format!("cpu{cpu}"),
            };
            if seen.insert((level, kind, shared_key.clone())) {
                found.push((level, kind, shared_key, d));
            }
        }
    }
    if !any_dir {
        return Ok(Reading::missing_with(
            Unavailable::NotPresent,
            "no /sys/devices/system/cpu/cpuN/cache/index* directories",
        ));
    }
    found.sort_by(|a, b| {
        let first = |s: &str| parse_cpu_list(s).and_then(|v| v.first().copied()).unwrap_or(u32::MAX);
        (a.0, a.1, first(&a.2), &a.2).cmp(&(b.0, b.1, first(&b.2), &b.2))
    });
    let mut per_base: std::collections::BTreeMap<String, u32> = std::collections::BTreeMap::new();
    let mut totals: std::collections::BTreeMap<String, u32> = std::collections::BTreeMap::new();
    let base_name = |level: u32, kind: CacheKind| {
        let suffix = match kind {
            CacheKind::Data => "d",
            CacheKind::Instruction => "i",
            CacheKind::Unified | CacheKind::Unknown => "",
        };
        format!("L{level}{suffix}")
    };
    for (level, kind, ..) in &found {
        *totals.entry(base_name(*level, *kind)).or_default() += 1;
    }
    let mut caches = Vec::with_capacity(found.len());
    for (level, kind, shared, d) in found {
        let base = base_name(level, kind);
        let ordinal = per_base.entry(base.clone()).or_default();
        let name = if totals.get(&base).copied().unwrap_or(1) > 1 { format!("{base}#{ordinal}") } else { base };
        *ordinal += 1;
        caches.push(CpuCache {
            name,
            level: Reading::Value(level),
            kind: Reading::Value(kind),
            size_bytes: read_text(root, &format!("{d}/size")).and_then(|t| match parse_size_suffix(&t) {
                Some(v) => Reading::Value(v),
                None => Reading::missing_with(Unavailable::Error, format!("{d}/size: cannot parse {t:?}")),
            }),
            line_size: read_num(root, &format!("{d}/coherency_line_size")),
            ways: read_num(root, &format!("{d}/ways_of_associativity")),
            shared_cpus: if shared.starts_with("cpu") && parse_cpu_list(&shared).is_none() {
                Reading::missing_with(Unavailable::NotPresent, "shared_cpu_list not exposed")
            } else {
                Reading::Value(shared)
            },
        });
    }
    Ok(Reading::Value(caches))
}

fn parse_cache_kind(text: &str) -> CacheKind {
    match text.trim() {
        "Data" => CacheKind::Data,
        "Instruction" => CacheKind::Instruction,
        "Unified" => CacheKind::Unified,
        _ => CacheKind::Unknown,
    }
}

/// Splits CPUs into performance and efficiency groups by `cpu_capacity` (Arm big.LITTLE, AMD/Intel
/// heterogeneous parts that expose it). Equal capacities mean a homogeneous CPU.
fn capacity_split(
    root: &SysRoot,
    ids: &Reading<Vec<u32>>,
    cancel: &CancelToken,
) -> Result<Reading<HybridCores>, Cancelled> {
    let not_hybrid = || {
        Reading::missing_with(
            Unavailable::NotPresent,
            "not a hybrid CPU (no cpu_core/cpu_atom devices, uniform cpu_capacity)",
        )
    };
    let Reading::Value(ids) = ids else { return Ok(not_hybrid()) };
    let mut caps: Vec<(u32, u64)> = Vec::new();
    for &cpu in ids {
        cancel.check()?;
        if let Reading::Value(c) = read_num(root, &format!("/sys/devices/system/cpu/cpu{cpu}/cpu_capacity")) {
            caps.push((cpu, c));
        }
    }
    let (Some(max), Some(min)) = (caps.iter().map(|c| c.1).max(), caps.iter().map(|c| c.1).min()) else {
        return Ok(not_hybrid());
    };
    if max == min {
        return Ok(not_hybrid());
    }
    Ok(Reading::Value(HybridCores {
        performance_cpus: caps.iter().filter(|c| c.1 == max).map(|c| c.0).collect(),
        efficiency_cpus: caps.iter().filter(|c| c.1 != max).map(|c| c.0).collect(),
    }))
}

/// Collects the CPU inventory.
///
/// # Errors
/// [`Cancelled`] when `cancel` fires while walking the per-CPU directories.
pub fn collect(root: &SysRoot, cancel: &CancelToken) -> Result<Cpu, Cancelled> {
    let info = match root.read_to_string("/proc/cpuinfo") {
        Reading::Value(t) => Reading::Value(parse_cpuinfo(&t)),
        Reading::Unavailable(m) => Reading::Unavailable(m),
    };
    let ident = |f: fn(&CpuInfo) -> Option<String>, what: &str| match &info {
        Reading::Value(i) => some_or_absent(f(i), &format!("{what} not listed in /proc/cpuinfo")),
        Reading::Unavailable(m) => Reading::Unavailable(m.clone()),
    };
    let ident_u32 = |f: fn(&CpuInfo) -> Option<u32>, what: &str| match &info {
        Reading::Value(i) => some_or_absent(f(i), &format!("{what} not listed in /proc/cpuinfo")),
        Reading::Unavailable(m) => Reading::Unavailable(m.clone()),
    };
    let microcode = match ident(|i| i.microcode.clone(), "microcode") {
        Reading::Value(v) => Reading::Value(v),
        Reading::Unavailable(_) => read_text(root, "/sys/devices/system/cpu/cpu0/microcode/version"),
    };
    let flags_of_interest = match &info {
        Reading::Value(i) if i.flags.is_empty() => {
            Reading::missing_with(Unavailable::Unsupported, "no flags/Features line in /proc/cpuinfo")
        }
        Reading::Value(i) => Reading::Value(
            FLAGS_OF_INTEREST.iter().filter(|f| i.flags.contains(**f)).map(|f| (*f).to_string()).collect(),
        ),
        Reading::Unavailable(m) => Reading::Unavailable(m.clone()),
    };

    let ids = cpu_ids(root);
    let (topology, caches) = match &ids {
        Reading::Value(ids) => {
            (Reading::Value(collect_topology(root, ids, cancel)?), collect_caches(root, ids, cancel)?)
        }
        Reading::Unavailable(m) => (Reading::Unavailable(m.clone()), Reading::Unavailable(m.clone())),
    };

    let (sockets, cores, threads, smt) = match &topology {
        Reading::Value(t) => {
            let online: Vec<&CpuThread> = t.iter().filter(|c| c.online.value().copied().unwrap_or(false)).collect();
            let threads = u32::try_from(online.len())
                .map_or_else(|_| Reading::missing_with(Unavailable::Error, "too many CPUs"), Reading::Value);
            let no_topo = || Reading::<u32>::missing_with(Unavailable::Unsupported, "topology not exposed");
            let all_pkg = !online.is_empty() && online.iter().all(|c| c.package.is_value());
            let all_core = all_pkg && online.iter().all(|c| c.core_id.is_value());
            let pkgs: BTreeSet<u32> = online.iter().filter_map(|c| c.package.value().copied()).collect();
            let cores_set: BTreeSet<(u32, u32, u32)> = online
                .iter()
                .filter_map(|c| Some((*c.package.value()?, c.die.value().copied().unwrap_or(0), *c.core_id.value()?)))
                .collect();
            let sockets =
                if all_pkg { Reading::Value(u32::try_from(pkgs.len()).unwrap_or(u32::MAX)) } else { no_topo() };
            let cores =
                if all_core { Reading::Value(u32::try_from(cores_set.len()).unwrap_or(u32::MAX)) } else { no_topo() };
            let smt = match (&threads, &cores) {
                (Reading::Value(th), Reading::Value(c)) => Reading::Value(th > c),
                _ => Reading::missing_with(Unavailable::Unsupported, "topology not exposed"),
            };
            (sockets, cores, threads, smt)
        }
        Reading::Unavailable(m) => (
            Reading::Unavailable(m.clone()),
            Reading::Unavailable(m.clone()),
            Reading::Unavailable(m.clone()),
            Reading::Unavailable(m.clone()),
        ),
    };

    let intel_hybrid =
        match (cpu_list(root, "/sys/devices/cpu_core/cpus"), cpu_list(root, "/sys/devices/cpu_atom/cpus")) {
            (Reading::Value(p), Reading::Value(e)) => {
                Reading::Value(HybridCores { performance_cpus: p, efficiency_cpus: e })
            }
            (Reading::Unavailable(m), _) | (_, Reading::Unavailable(m)) => Reading::Unavailable(m),
        };
    let hybrid = match intel_hybrid {
        Reading::Value(h) => Reading::Value(h),
        Reading::Unavailable(m) if m.kind != Unavailable::NotPresent => Reading::Unavailable(m),
        Reading::Unavailable(_) => capacity_split(root, &ids, cancel)?,
    };

    // Frequency limits: widest range over all CPUs (hybrid parts have different limits per core type).
    let (mut fmin, mut fmax, mut fbase): (Option<u64>, Option<u64>, Option<u64>) = (None, None, None);
    let mut miss: [Option<hypsicare_core::Missing>; 2] = [None, None];
    if let Reading::Value(ids) = &ids {
        for &cpu in ids {
            cancel.check()?;
            let base = format!("/sys/devices/system/cpu/cpu{cpu}/cpufreq");
            match read_num(root, &format!("{base}/cpuinfo_max_freq")) {
                Reading::Value(v) => fmax = Some(fmax.map_or(v, |o| o.max(v))),
                Reading::Unavailable(m) => miss[0] = miss[0].take().or(Some(m)),
            }
            match read_num(root, &format!("{base}/cpuinfo_min_freq")) {
                Reading::Value(v) => fmin = Some(fmin.map_or(v, |o| o.min(v))),
                Reading::Unavailable(m) => miss[1] = miss[1].take().or(Some(m)),
            }
            if let Reading::Value(v) = read_num(root, &format!("{base}/base_frequency")) {
                fbase = Some(fbase.map_or(v, |o| o.min(v)));
            }
        }
    }
    let lim = |v: Option<u64>, why: Option<hypsicare_core::Missing>| match v {
        Some(v) => Reading::Value(v),
        None => Reading::Unavailable(why.unwrap_or_else(|| {
            hypsicare_core::Missing::not_present("no cpufreq driver (/sys/devices/system/cpu/cpuN/cpufreq)")
        })),
    };
    let base_missing = hypsicare_core::Missing::unsupported("cpufreq driver does not expose base_frequency");

    Ok(Cpu {
        vendor: ident(|i| i.vendor.clone(), "vendor_id"),
        model_name: ident(|i| i.model_name.clone(), "model name"),
        family: ident_u32(|i| i.family, "cpu family"),
        model: ident_u32(|i| i.model, "model"),
        stepping: ident_u32(|i| i.stepping, "stepping"),
        microcode,
        sockets,
        physical_cores: cores,
        threads,
        smt_active: smt,
        hybrid,
        topology,
        caches,
        flags_of_interest,
        freq_min_khz: lim(fmin, miss[1].take()),
        freq_max_khz: lim(fmax, miss[0].take()),
        freq_base_khz: lim(fbase, Some(base_missing)),
    })
}

/// Formats a cpu list for display (`0-15,32-47`).
#[must_use]
pub fn display_cpu_list(cpus: &[u32]) -> String {
    format_cpu_list(cpus)
}

#[cfg(test)]
mod tests {
    use super::*;

    const X86: &str = "processor\t: 0\nvendor_id\t: AuthenticAMD\ncpu family\t: 23\nmodel\t\t: 113\nmodel name\t: AMD Ryzen 9 3950X 16-Core Processor\nstepping\t: 0\nmicrocode\t: 0x8701034\nflags\t\t: fpu avx2 aes sse4_1 svm\n\nprocessor\t: 1\nvendor_id\t: Other\nflags\t\t: fpu\n\n";

    #[test]
    fn cpuinfo_first_block_only() {
        let i = parse_cpuinfo(X86);
        assert_eq!(i.vendor.as_deref(), Some("AuthenticAMD"));
        assert_eq!((i.family, i.model, i.stepping), (Some(23), Some(113), Some(0)));
        assert_eq!(i.microcode.as_deref(), Some("0x8701034"));
        assert_eq!(i.processors, 2);
        assert!(i.flags.contains("avx2") && !i.flags.contains("fpu_other"));
    }

    #[test]
    fn cpuinfo_garbage() {
        let i = parse_cpuinfo("::\nmodel\t: banana\nstepping: \u{0}\nprocessor\nflags : \n");
        assert_eq!(i.model, None);
        assert_eq!(i.processors, 0);
        assert_eq!(parse_cpuinfo(""), CpuInfo::default());
    }

    #[test]
    fn arm_layout() {
        let i = parse_cpuinfo(
            "processor : 0\nCPU implementer : 0x41\nCPU architecture: 8\nCPU part : 0xd08\nFeatures : fp asimd aes\n",
        );
        assert_eq!(i.vendor.as_deref(), Some("arm:0x41"));
        assert_eq!(i.model, Some(0xd08));
        assert!(i.flags.contains("aes"));
    }
}
