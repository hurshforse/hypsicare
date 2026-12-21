//! Pressure Stall Information (`/proc/pressure/{cpu,memory,io}`) as a point-in-time snapshot.

use hypsicare_core::{Reading, SysRoot, Unavailable};
use serde::{Deserialize, Serialize};

/// One `some` or `full` line.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct PsiLine {
    /// Percent of the last 10 s some/all tasks were stalled.
    pub avg10: f64,
    /// Same over 60 s.
    pub avg60: f64,
    /// Same over 300 s.
    pub avg300: f64,
    /// Cumulative stall time in microseconds.
    pub total_us: u64,
}

/// Pressure of one resource. `full` is `Unavailable` for CPU on older kernels.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ResourcePressure {
    /// Some tasks stalled.
    pub some: Reading<PsiLine>,
    /// All non-idle tasks stalled.
    pub full: Reading<PsiLine>,
}

/// PSI for CPU, memory and I/O.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PressureSnapshot {
    /// CPU pressure.
    pub cpu: ResourcePressure,
    /// Memory pressure.
    pub memory: ResourcePressure,
    /// I/O pressure.
    pub io: ResourcePressure,
}

/// Parses the content of one `/proc/pressure/*` file.
#[must_use]
pub fn parse_psi(text: &str) -> ResourcePressure {
    let absent = || Reading::missing_with(Unavailable::Unsupported, "line not present");
    let mut r = ResourcePressure { some: absent(), full: absent() };
    for line in text.lines() {
        let mut it = line.split_whitespace();
        let slot = match it.next() {
            Some("some") => &mut r.some,
            Some("full") => &mut r.full,
            _ => continue,
        };
        let (mut a10, mut a60, mut a300, mut total) = (None, None, None, None);
        for kv in it {
            let Some((k, v)) = kv.split_once('=') else { continue };
            match k {
                "avg10" => a10 = v.parse::<f64>().ok().filter(|x| x.is_finite() && *x >= 0.0),
                "avg60" => a60 = v.parse::<f64>().ok().filter(|x| x.is_finite() && *x >= 0.0),
                "avg300" => a300 = v.parse::<f64>().ok().filter(|x| x.is_finite() && *x >= 0.0),
                "total" => total = v.parse::<u64>().ok(),
                _ => {}
            }
        }
        *slot = match (a10, a60, a300, total) {
            (Some(avg10), Some(avg60), Some(avg300), Some(total_us)) => {
                Reading::Value(PsiLine { avg10, avg60, avg300, total_us })
            }
            _ => Reading::missing_with(Unavailable::Error, "malformed pressure line"),
        };
    }
    r
}

/// Reads the three PSI files below `root`. The whole snapshot is `Unavailable` when `/proc/pressure` does
/// not exist (kernel without PSI) or is not readable.
#[must_use]
pub fn read_pressure(root: &SysRoot) -> Reading<PressureSnapshot> {
    let read = |name: &str| root.read_to_string(format!("/proc/pressure/{name}"));
    let cpu = read("cpu");
    // The kernel exposes all or none; judge availability on the first file.
    if let Reading::Unavailable(m) = &cpu {
        let kind = if m.kind == Unavailable::NotPresent { Unavailable::Unsupported } else { m.kind };
        return Reading::missing_with(kind, format!("/proc/pressure: {m}"));
    }
    let conv = |r: Reading<String>| match r {
        Reading::Value(t) => parse_psi(&t),
        Reading::Unavailable(m) => {
            ResourcePressure { some: Reading::Unavailable(m.clone()), full: Reading::Unavailable(m) }
        }
    };
    Reading::Value(PressureSnapshot { cpu: conv(cpu), memory: conv(read("memory")), io: conv(read("io")) })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_some_and_full() {
        let r = parse_psi(
            "some avg10=1.50 avg60=0.75 avg300=0.10 total=12345\nfull avg10=0.00 avg60=0.00 avg300=0.00 total=77\n",
        );
        assert_eq!(r.some.value().unwrap().avg10, 1.5);
        assert_eq!(r.full.value().unwrap().total_us, 77);
    }

    #[test]
    fn cpu_without_full_line() {
        let r = parse_psi("some avg10=0.00 avg60=0.00 avg300=0.00 total=0\n");
        assert!(r.some.is_value());
        assert_eq!(r.full.missing_reason().unwrap().kind, Unavailable::Unsupported);
    }

    #[test]
    fn malformed_is_error_not_zero() {
        let r = parse_psi("some avg10=NaN avg60=0 avg300=0 total=0\nfull avg10=-1 avg60=0 avg300=0 total=0\n");
        assert_eq!(r.some.missing_reason().unwrap().kind, Unavailable::Error);
        assert_eq!(r.full.missing_reason().unwrap().kind, Unavailable::Error);
    }

    #[test]
    fn fixture_tree_and_missing_tree() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("proc/pressure");
        std::fs::create_dir_all(&p).unwrap();
        std::fs::write(p.join("cpu"), "some avg10=0.00 avg60=0.00 avg300=0.00 total=1\n").unwrap();
        std::fs::write(
            p.join("memory"),
            "some avg10=2.00 avg60=1.00 avg300=0.50 total=9\nfull avg10=1.00 avg60=0.50 avg300=0.25 total=3\n",
        )
        .unwrap();
        let snap = read_pressure(&SysRoot::new(d.path())).into_value().unwrap();
        assert!(snap.memory.full.is_value());
        assert!(snap.io.some.is_unavailable());
        let empty = tempfile::tempdir().unwrap();
        assert_eq!(read_pressure(&SysRoot::new(empty.path())).missing_reason().unwrap().kind, Unavailable::Unsupported);
    }
}
