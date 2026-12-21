//! Operating-system inventory: distribution (`os-release`), display server (from the environment,
//! never by connecting to it) and init system.

use crate::util::some_or_absent;
use hypsicare_core::{Reading, SysRoot, Unavailable};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Display server family of the current session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DisplayServer {
    /// A Wayland session.
    Wayland,
    /// An X11 session.
    X11,
    /// A text console.
    Tty,
    /// Not recognised by this version.
    #[serde(other)]
    Unknown,
}

/// Init system (PID 1).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum InitSystem {
    /// systemd.
    Systemd,
    /// OpenRC.
    OpenRc,
    /// runit.
    Runit,
    /// s6 / s6-linux-init.
    S6,
    /// Something else; carries PID 1's command name.
    Other(String),
    /// Not recognised by this version.
    #[serde(other)]
    Unknown,
}

/// Distribution identity from `os-release`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Distro {
    /// `ID` (`fedora`).
    pub id: Reading<String>,
    /// `ID_LIKE`.
    pub id_like: Reading<String>,
    /// `NAME`.
    pub name: Reading<String>,
    /// `PRETTY_NAME`.
    pub pretty_name: Reading<String>,
    /// `VERSION`.
    pub version: Reading<String>,
    /// `VERSION_ID`.
    pub version_id: Reading<String>,
    /// `VARIANT_ID`.
    pub variant_id: Reading<String>,
    /// `BUILD_ID`.
    pub build_id: Reading<String>,
}

/// Graphical session as visible from the environment.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Display {
    /// Wayland / X11 / tty.
    pub server: Reading<DisplayServer>,
    /// `XDG_CURRENT_DESKTOP`.
    pub desktop: Reading<String>,
}

/// OS inventory.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OsInfo {
    /// Distribution.
    pub distro: Distro,
    /// Display server.
    pub display: Display,
    /// Init system.
    pub init: Reading<InitSystem>,
}

/// Parses `os-release` text into a key/value map. Handles quotes and the documented escapes; comments,
/// blank and malformed lines are skipped.
#[must_use]
pub fn parse_os_release(text: &str) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else { continue };
        let k = k.trim();
        if k.is_empty() || !k.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
            continue;
        }
        let v = v.trim();
        let value = if let Some(inner) = v.strip_prefix('"').and_then(|r| r.strip_suffix('"')) {
            unescape(inner)
        } else if let Some(inner) = v.strip_prefix('\'').and_then(|r| r.strip_suffix('\'')) {
            inner.to_string()
        } else {
            v.to_string()
        };
        map.insert(k.to_string(), crate::util::clip(&value, 256));
    }
    map
}

fn unescape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut it = s.chars();
    while let Some(c) = it.next() {
        if c == '\\' {
            match it.next() {
                Some(n @ ('"' | '\\' | '$' | '`')) => out.push(n),
                Some(n) => {
                    out.push('\\');
                    out.push(n);
                }
                None => out.push('\\'),
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// Detects the display server from environment values. `get` looks a variable up.
#[must_use]
pub fn detect_display(get: &dyn Fn(&str) -> Option<String>) -> Display {
    let non_empty = |k: &str| get(k).filter(|v| !v.is_empty());
    let session = non_empty("XDG_SESSION_TYPE").map(|s| s.to_ascii_lowercase());
    let server = match session.as_deref() {
        Some("wayland") => Reading::Value(DisplayServer::Wayland),
        Some("x11") => Reading::Value(DisplayServer::X11),
        Some("tty") => Reading::Value(DisplayServer::Tty),
        // "unspecified" / unknown values fall back to the sockets named in the environment.
        _ if non_empty("WAYLAND_DISPLAY").is_some() => Reading::Value(DisplayServer::Wayland),
        _ if non_empty("DISPLAY").is_some() => Reading::Value(DisplayServer::X11),
        Some(other) => {
            Reading::missing_with(Unavailable::Unsupported, format!("unrecognised XDG_SESSION_TYPE {other:?}"))
        }
        None => Reading::missing_with(
            Unavailable::NotPresent,
            "no XDG_SESSION_TYPE, WAYLAND_DISPLAY or DISPLAY in the environment (headless, service or ssh context)",
        ),
    };
    Display {
        server,
        desktop: some_or_absent(
            non_empty("XDG_CURRENT_DESKTOP").map(|d| crate::util::clip(&d, 64)),
            "XDG_CURRENT_DESKTOP not set",
        ),
    }
}

/// Detects the init system from PID 1's name and well-known runtime directories.
#[must_use]
pub fn detect_init(root: &SysRoot) -> Reading<InitSystem> {
    let comm = root.read_trimmed("/proc/1/comm");
    let by_dirs = || {
        if root.is_dir("/run/systemd/system") {
            Some(InitSystem::Systemd)
        } else if root.exists("/run/openrc") || root.exists("/sbin/openrc-run") {
            Some(InitSystem::OpenRc)
        } else if root.is_dir("/run/runit") || root.is_dir("/etc/runit") {
            Some(InitSystem::Runit)
        } else if root.is_dir("/run/s6") || root.is_dir("/run/service/.s6-svscan") || root.is_dir("/etc/s6") {
            Some(InitSystem::S6)
        } else {
            None
        }
    };
    match comm {
        Reading::Value(c) => match c.as_str() {
            "systemd" => Reading::Value(InitSystem::Systemd),
            "openrc-init" => Reading::Value(InitSystem::OpenRc),
            "runit" | "runit-init" => Reading::Value(InitSystem::Runit),
            "s6-svscan" | "s6-linux-init" | "s6-linux-init-" => Reading::Value(InitSystem::S6),
            "init" | "sh" | "bash" => match by_dirs() {
                Some(i) => Reading::Value(i),
                None => Reading::Value(InitSystem::Other(c)),
            },
            other => Reading::Value(InitSystem::Other(crate::util::clip(other, 32))),
        },
        Reading::Unavailable(m) => match by_dirs() {
            Some(i) => Reading::Value(i),
            None => Reading::Unavailable(m),
        },
    }
}

/// Collects the OS inventory. `env` supplies environment variables (never read from the process
/// directly, so tests are deterministic).
#[must_use]
pub fn collect(root: &SysRoot, env: &dyn Fn(&str) -> Option<String>) -> OsInfo {
    let text = match root.read_to_string("/etc/os-release") {
        Reading::Value(t) => Reading::Value(t),
        Reading::Unavailable(_) => root.read_to_string("/usr/lib/os-release"),
    };
    let map = text.map(|t| parse_os_release(&t));
    let field = |k: &str| match &map {
        Reading::Value(m) => {
            some_or_absent(m.get(k).filter(|v| !v.is_empty()).cloned(), &format!("{k} not set in os-release"))
        }
        Reading::Unavailable(m) => Reading::Unavailable(m.clone()),
    };
    OsInfo {
        distro: Distro {
            id: field("ID"),
            id_like: field("ID_LIKE"),
            name: field("NAME"),
            pretty_name: field("PRETTY_NAME"),
            version: field("VERSION"),
            version_id: field("VERSION_ID"),
            variant_id: field("VARIANT_ID"),
            build_id: field("BUILD_ID"),
        },
        display: detect_display(env),
        init: detect_init(root),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn os_release() {
        let m = parse_os_release(
            "# c\nNAME=\"Nobara Linux\"\nID=nobara\nID_LIKE=\"rhel centos fedora\"\nPRETTY_NAME=\"Say \\\"hi\\\"\"\nbad line\n=x\nA-B=1\nVERSION_ID='44'\n",
        );
        assert_eq!(m["NAME"], "Nobara Linux");
        assert_eq!(m["ID"], "nobara");
        assert_eq!(m["PRETTY_NAME"], "Say \"hi\"");
        assert_eq!(m["VERSION_ID"], "44");
        assert!(!m.contains_key("A-B"));
    }

    #[test]
    fn display_detection() {
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |k: &str| pairs.iter().find(|(n, _)| *n == k).map(|(_, v)| (*v).to_string())
        };
        assert_eq!(
            detect_display(&env(&[("XDG_SESSION_TYPE", "wayland")])).server,
            Reading::Value(DisplayServer::Wayland)
        );
        assert_eq!(detect_display(&env(&[("DISPLAY", ":0")])).server, Reading::Value(DisplayServer::X11));
        assert_eq!(
            detect_display(&env(&[("XDG_SESSION_TYPE", "unspecified"), ("WAYLAND_DISPLAY", "wayland-0")])).server,
            Reading::Value(DisplayServer::Wayland)
        );
        assert!(detect_display(&env(&[])).server.is_unavailable());
        assert_eq!(detect_display(&env(&[("XDG_SESSION_TYPE", "tty")])).server, Reading::Value(DisplayServer::Tty));
    }
}
