//! Loaded kernel modules with version, `srcversion` and in-tree flag.

use crate::util::read_text;
use hypsicare_core::{CancelToken, Cancelled, Reading, SysRoot, Unavailable};
use serde::{Deserialize, Serialize};

/// One loaded kernel module.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct KernelModule {
    /// Module name (unique key).
    pub name: String,
    /// Memory footprint in bytes (from `/proc/modules`).
    pub size_bytes: Reading<u64>,
    /// `/sys/module/<m>/version`; most in-tree modules have none.
    pub version: Reading<String>,
    /// `srcversion` hash of the module source.
    pub srcversion: Reading<String>,
    /// `true` for modules built with the kernel; `false` when the out-of-tree taint (`O`) is set.
    pub in_tree: Reading<bool>,
    /// Taint letters this module contributed (`OE`, `P`, ...).
    pub taint: Reading<String>,
}

/// Parses the `name size ...` prefix of `/proc/modules`, returning `(name, size)`.
/// Names are validated because they become path components.
#[must_use]
pub fn parse_proc_modules(text: &str) -> Vec<(String, Option<u64>)> {
    text.lines()
        .filter_map(|l| {
            let mut it = l.split_whitespace();
            let name = it.next()?;
            if name.is_empty()
                || name.len() > 64
                || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
            {
                return None;
            }
            Some((name.to_string(), it.next().and_then(|s| s.parse::<u64>().ok())))
        })
        .collect()
}

/// Collects loaded modules, sorted by name.
///
/// # Errors
/// [`Cancelled`] when `cancel` fires.
pub fn collect(root: &SysRoot, cancel: &CancelToken) -> Result<Reading<Vec<KernelModule>>, Cancelled> {
    let text = match root.read_to_string("/proc/modules") {
        Reading::Value(t) => t,
        Reading::Unavailable(m) => return Ok(Reading::Unavailable(m)),
    };
    let mut out = Vec::new();
    for (name, size) in parse_proc_modules(&text) {
        cancel.check()?;
        let base = format!("/sys/module/{name}");
        let taint = root.read_trimmed(format!("{base}/taint"));
        let in_tree = match &taint {
            Reading::Value(t) => Reading::Value(!t.contains('O')),
            Reading::Unavailable(m) => Reading::Unavailable(m.clone()),
        };
        out.push(KernelModule {
            size_bytes: size
                .map_or_else(|| Reading::missing_with(Unavailable::Error, "size column unreadable"), Reading::Value),
            version: read_text(root, &format!("{base}/version")),
            srcversion: read_text(root, &format!("{base}/srcversion")),
            in_tree,
            taint,
            name,
        });
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out.dedup_by(|a, b| a.name == b.name);
    Ok(Reading::Value(out))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proc_modules() {
        let m = parse_proc_modules(
            "nvidia 14000000 107 nvidia_modeset,nvidia_drm, Live 0x0\nbad/name 1 0 - Live 0\nloop 57344 0 - Live 0x0\n\n../x 1\n",
        );
        assert_eq!(m, vec![("nvidia".to_string(), Some(14_000_000)), ("loop".to_string(), Some(57_344))]);
    }
}
