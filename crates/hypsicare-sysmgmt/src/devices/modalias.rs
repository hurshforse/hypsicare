//! modalias to module matching (`modules.alias`, `modules.builtin.modinfo`) and module blacklists
//! (`modprobe.d`, kernel command line).

use hypsicare_core::{Reading, SysRoot};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// Longest alias pattern or modalias considered (anything longer is ignored, bounding match cost).
const MAX_ALIAS_LEN: usize = 256;

/// Shell-style match used for module aliases: `*`, `?`, `[set]`, `[!set]` and ranges `a-z`.
/// Iterative with single-star backtracking: no recursion, no exponential blow-up.
#[must_use]
pub fn glob_match(pattern: &str, text: &str) -> bool {
    let (p, t) = (pattern.as_bytes(), text.as_bytes());
    if p.len() > MAX_ALIAS_LEN || t.len() > MAX_ALIAS_LEN * 4 {
        return false;
    }
    let (mut pi, mut ti) = (0_usize, 0_usize);
    let mut star: Option<(usize, usize)> = None;
    while ti < t.len() {
        let step = match p.get(pi) {
            Some(b'*') => {
                star = Some((pi, ti));
                pi += 1;
                continue;
            }
            Some(b'?') => Some(pi + 1),
            Some(b'[') => class_match(p, pi, t[ti]),
            Some(c) if *c == t[ti] => Some(pi + 1),
            _ => None,
        };
        if let Some(next) = step {
            pi = next;
            ti += 1;
        } else if let Some((sp, st)) = star {
            pi = sp + 1;
            ti = st + 1;
            star = Some((sp, st + 1));
        } else {
            return false;
        }
    }
    while p.get(pi) == Some(&b'*') {
        pi += 1;
    }
    pi == p.len()
}

/// Matches `c` against the bracket expression starting at `p[start]`; returns the index after `]` on a match.
fn class_match(p: &[u8], start: usize, c: u8) -> Option<usize> {
    let mut i = start + 1;
    let negate = matches!(p.get(i), Some(b'!' | b'^'));
    if negate {
        i += 1;
    }
    let mut matched = false;
    let mut first = true;
    loop {
        let &b = p.get(i)?;
        if b == b']' && !first {
            break;
        }
        first = false;
        if p.get(i + 1) == Some(&b'-') && p.get(i + 2).is_some_and(|e| *e != b']') {
            let hi = p[i + 2];
            if b <= c && c <= hi {
                matched = true;
            }
            i += 3;
        } else {
            if b == c {
                matched = true;
            }
            i += 1;
        }
    }
    (matched != negate).then_some(i + 1)
}

/// One alias row.
#[derive(Debug, Clone, PartialEq, Eq)]
struct AliasRow {
    pattern: String,
    module: String,
    builtin: bool,
}

/// Index of module aliases, bucketed by the bus prefix before the first `:`.
#[derive(Debug, Clone, Default)]
pub struct AliasIndex {
    rows: Vec<AliasRow>,
    by_prefix: HashMap<String, Vec<usize>>,
}

/// A module that claims a modalias.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct AliasMatch {
    /// Module name (underscores).
    pub module: String,
    /// Compiled into the kernel (`modules.builtin.modinfo`), not a loadable module.
    pub builtin: bool,
    /// The alias pattern that matched.
    pub pattern: String,
}

/// Normalises a module name the way modprobe does (`-` and `_` are the same).
#[must_use]
pub fn normalize_module(name: &str) -> String {
    name.replace('-', "_")
}

impl AliasIndex {
    /// An empty index.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds one `alias <pattern> <module>` row.
    pub fn add(&mut self, pattern: &str, module: &str, builtin: bool) {
        if pattern.is_empty() || pattern.len() > MAX_ALIAS_LEN || module.is_empty() || module.len() > 64 {
            return;
        }
        let prefix = pattern.split(':').next().filter(|_| pattern.contains(':')).unwrap_or("").to_string();
        self.by_prefix.entry(prefix).or_default().push(self.rows.len());
        self.rows.push(AliasRow { pattern: pattern.to_string(), module: normalize_module(module), builtin });
    }

    /// Parses `modules.alias` text (`alias <pattern> <module>` lines).
    pub fn add_modules_alias(&mut self, text: &str) {
        for line in text.lines() {
            let mut it = line.split_whitespace();
            if it.next() != Some("alias") {
                continue;
            }
            if let (Some(p), Some(m), None) = (it.next(), it.next(), it.next()) {
                self.add(p, m, false);
            }
        }
    }

    /// Parses `modules.builtin.modinfo` (NUL separated `module.key=value` strings), adding built-in aliases.
    pub fn add_builtin_modinfo(&mut self, data: &[u8]) {
        for entry in data.split(|b| *b == 0) {
            let Ok(s) = std::str::from_utf8(entry) else { continue };
            let Some((module, rest)) = s.split_once('.') else { continue };
            if let Some(alias) = rest.strip_prefix("alias=") {
                self.add(alias, module, true);
            }
        }
    }

    /// Number of alias rows.
    #[must_use]
    pub fn len(&self) -> usize {
        self.rows.len()
    }

    /// `true` when empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    /// Every module whose alias matches `modalias`, loadable modules first, then built-in ones; each
    /// module appears once.
    #[must_use]
    pub fn lookup(&self, modalias: &str) -> Vec<AliasMatch> {
        if modalias.is_empty() || modalias.len() > MAX_ALIAS_LEN * 4 {
            return Vec::new();
        }
        let prefix = modalias.split(':').next().filter(|_| modalias.contains(':')).unwrap_or("");
        let mut out: Vec<AliasMatch> = Vec::new();
        for &i in self.by_prefix.get(prefix).into_iter().flatten() {
            let row = &self.rows[i];
            if glob_match(&row.pattern, modalias) && !out.iter().any(|m| m.module == row.module) {
                out.push(AliasMatch { module: row.module.clone(), builtin: row.builtin, pattern: row.pattern.clone() });
            }
        }
        out.sort_by_key(|m| (m.builtin, m.module.clone()));
        out
    }

    /// Loads `/lib/modules/<release>/modules.alias` and `modules.builtin.modinfo` through `root`
    /// (also tries `/usr/lib/modules`).
    #[must_use]
    pub fn load(root: &SysRoot, release: &str) -> Reading<AliasIndex> {
        if release.is_empty() || release.contains('/') || release.contains("..") {
            return Reading::missing_with(hypsicare_core::Unavailable::Error, "unusable kernel release string");
        }
        let mut idx = AliasIndex::new();
        let mut found = false;
        let mut first_err = None;
        for base in ["/lib/modules", "/usr/lib/modules"] {
            match root.read_to_string(format!("{base}/{release}/modules.alias")) {
                Reading::Value(t) => {
                    idx.add_modules_alias(&t);
                    if let Reading::Value(b) = root.read_bytes(format!("{base}/{release}/modules.builtin.modinfo")) {
                        idx.add_builtin_modinfo(&b);
                    }
                    found = true;
                    break;
                }
                Reading::Unavailable(m) => first_err = first_err.or(Some(m)),
            }
        }
        if found {
            Reading::Value(idx)
        } else {
            Reading::Unavailable(first_err.unwrap_or_else(|| hypsicare_core::Missing::not_present("modules.alias")))
        }
    }
}

/// How a module is blocked.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum BlacklistKind {
    /// `blacklist <m>`: only stops *automatic* loading by alias; `modprobe <m>` still works.
    AliasOnly,
    /// `install <m> /bin/false` (or `true`): every modprobe of the module is replaced and fails or does nothing.
    InstallOverride,
    /// `modprobe.blacklist=`, `module_blacklist=` or `rd.driver.blacklist=` on the kernel command line.
    KernelCmdline,
}

/// One blocking rule.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlacklistEntry {
    /// Module name (underscores).
    pub module: String,
    /// How it is blocked.
    pub kind: BlacklistKind,
    /// Where the rule is: `path:line` or `kernel command line`.
    pub source: String,
}

/// Parses one `modprobe.d` file.
#[must_use]
pub fn parse_modprobe_conf(text: &str, source: &str) -> Vec<BlacklistEntry> {
    let mut out = Vec::new();
    for (n, raw) in text.lines().enumerate() {
        let line = raw.split('#').next().unwrap_or("").trim();
        let mut it = line.split_whitespace();
        match it.next() {
            Some("blacklist") => {
                if let Some(m) = it.next() {
                    out.push(BlacklistEntry {
                        module: normalize_module(m),
                        kind: BlacklistKind::AliasOnly,
                        source: format!("{source}:{}", n + 1),
                    });
                }
            }
            Some("install") => {
                if let (Some(m), Some(cmd)) = (it.next(), it.next())
                    && matches!(cmd, "/bin/false" | "/bin/true" | "/usr/bin/false" | "/usr/bin/true" | "false" | "true")
                {
                    out.push(BlacklistEntry {
                        module: normalize_module(m),
                        kind: BlacklistKind::InstallOverride,
                        source: format!("{source}:{}", n + 1),
                    });
                }
            }
            _ => {}
        }
    }
    out
}

/// Parses `/proc/cmdline` blacklist parameters.
#[must_use]
pub fn parse_cmdline_blacklist(cmdline: &str) -> Vec<BlacklistEntry> {
    let mut out = Vec::new();
    for tok in cmdline.split_whitespace() {
        for key in ["modprobe.blacklist=", "module_blacklist=", "rd.driver.blacklist="] {
            if let Some(list) = tok.strip_prefix(key) {
                out.extend(list.split(',').filter(|m| !m.is_empty() && m.len() <= 64).map(|m| BlacklistEntry {
                    module: normalize_module(m),
                    kind: BlacklistKind::KernelCmdline,
                    source: "kernel command line".to_string(),
                }));
            }
        }
    }
    out
}

/// All blocking rules in effect.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlacklistSet {
    /// Entries in precedence order.
    pub entries: Vec<BlacklistEntry>,
    /// Directories or files that could not be read (reason text).
    pub unreadable: Vec<String>,
}

impl BlacklistSet {
    /// Reads `/etc/modprobe.d`, `/run/modprobe.d`, `/usr/local/lib/modprobe.d`, `/usr/lib/modprobe.d`,
    /// `/lib/modprobe.d` (a file name in an earlier directory shadows the same name in a later one) and
    /// the kernel command line.
    #[must_use]
    pub fn load(root: &SysRoot) -> Self {
        let mut set = Self::default();
        let mut seen: Vec<String> = Vec::new();
        for dir in [
            "/etc/modprobe.d",
            "/run/modprobe.d",
            "/usr/local/lib/modprobe.d",
            "/usr/lib/modprobe.d",
            "/lib/modprobe.d",
        ] {
            match root.list_dir(dir) {
                Reading::Value(names) => {
                    for n in names.into_iter().filter(|n| n.ends_with(".conf")) {
                        if seen.contains(&n) {
                            continue;
                        }
                        let path = format!("{dir}/{n}");
                        match root.read_to_string(&path) {
                            Reading::Value(t) => set.entries.extend(parse_modprobe_conf(&t, &path)),
                            Reading::Unavailable(m) => set.unreadable.push(format!("{path}: {m}")),
                        }
                        seen.push(n);
                    }
                }
                Reading::Unavailable(m) if m.kind == hypsicare_core::Unavailable::NotPresent => {}
                Reading::Unavailable(m) => set.unreadable.push(format!("{dir}: {m}")),
            }
        }
        match root.read_to_string("/proc/cmdline") {
            Reading::Value(t) => set.entries.extend(parse_cmdline_blacklist(&t)),
            Reading::Unavailable(m) => set.unreadable.push(format!("/proc/cmdline: {m}")),
        }
        set
    }

    /// Strongest rule blocking `module`, if any (install override beats cmdline beats alias-only).
    #[must_use]
    pub fn blocking(&self, module: &str) -> Option<&BlacklistEntry> {
        let m = normalize_module(module);
        let rank = |k: BlacklistKind| match k {
            BlacklistKind::InstallOverride => 0,
            BlacklistKind::KernelCmdline => 1,
            BlacklistKind::AliasOnly => 2,
        };
        self.entries.iter().filter(|e| e.module == m).min_by_key(|e| rank(e.kind))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn glob_basics() {
        assert!(glob_match(
            "pci:v00001022d00001480sv*sd*bc*sc*i*",
            "pci:v00001022d00001480sv00001022sd00001480bc06sc00i00"
        ));
        assert!(!glob_match("pci:v00001022d00001481*", "pci:v00001022d00001480sv0"));
        assert!(glob_match("a?c", "abc"));
        assert!(!glob_match("a?c", "ac"));
        assert!(glob_match("*", ""));
        assert!(glob_match(
            "usb:v046Dp*d*dc*dsc*dp*ic03isc01ip*in*",
            "usb:v046DpC52Bd1211dc00dsc00dp00ic03isc01ip02in00"
        ));
        assert!(glob_match("hid:b0003g*v0000046Dp0000C52B", "hid:b0003g0001v0000046Dp0000C52B"));
        assert!(glob_match("x[0-9]y", "x7y"));
        assert!(!glob_match("x[0-9]y", "xay"));
        assert!(glob_match("x[!0-9]y", "xay"));
        assert!(glob_match("x[]]y", "x]y"));
        assert!(!glob_match("x[abc", "xa"), "unterminated class never matches");
        assert!(glob_match("**a**", "bbab"));
    }

    #[test]
    fn glob_is_not_exponential() {
        let pat = format!("{}b", "*a".repeat(60));
        let text = "a".repeat(200);
        let t = std::time::Instant::now();
        assert!(!glob_match(&pat, &text));
        assert!(t.elapsed() < std::time::Duration::from_secs(1));
    }

    #[test]
    fn index_lookup_orders_and_dedups() {
        let mut idx = AliasIndex::new();
        idx.add_modules_alias("# comment\nalias pci:v00001022d00001480sv*sd*bc*sc*i* k10temp\nalias pci:v00001022d00001480sv*sd*bc*sc*i* k10temp\nalias pci:v*d*sv*sd*bc03sc*i* nouveau\nalias char-major-10-* misc\nalias bad line here extra\nalias usb:v1d6bp0002* usbcore\n");
        idx.add_builtin_modinfo(b"pcieport.alias=pci:v*d*sv*sd*bc06sc04i00\0pcieport.license=GPL\0\0garbage\0");
        assert_eq!(idx.len(), 6);
        let m = idx.lookup("pci:v00001022d00001480sv00001022sd00001480bc06sc00i00");
        assert_eq!(m.iter().map(|x| x.module.as_str()).collect::<Vec<_>>(), ["k10temp"]);
        let m = idx.lookup("pci:v000010DEd00002684sv0sd0bc03sc00i00");
        assert_eq!(m[0].module, "nouveau");
        let m = idx.lookup("pci:v00008086d00001234sv0sd0bc06sc04i00");
        assert_eq!(m.len(), 1);
        assert!(m[0].builtin);
        assert!(idx.lookup("").is_empty());
        assert!(idx.lookup("no-colon").is_empty());
    }

    #[test]
    fn modprobe_conf_parsing() {
        let t = "# c\nblacklist nouveau  # why\nblacklist  snd-hda-intel\ninstall bluetooth /bin/false\ninstall foo /usr/bin/modprobe --ignore-install foo\noptions x y=1\nblacklist\n";
        let e = parse_modprobe_conf(t, "/etc/modprobe.d/x.conf");
        assert_eq!(e.len(), 3);
        assert_eq!(
            e[0],
            BlacklistEntry {
                module: "nouveau".into(),
                kind: BlacklistKind::AliasOnly,
                source: "/etc/modprobe.d/x.conf:2".into()
            }
        );
        assert_eq!(e[1].module, "snd_hda_intel");
        assert_eq!(e[2].kind, BlacklistKind::InstallOverride);
        let c = parse_cmdline_blacklist(
            "ro quiet modprobe.blacklist=nouveau,nova-core rd.driver.blacklist=a module_blacklist=",
        );
        assert_eq!(c.iter().map(|x| x.module.as_str()).collect::<Vec<_>>(), ["nouveau", "nova_core", "a"]);
    }

    #[test]
    fn blacklist_load_shadowing_and_precedence() {
        let d = tempfile::tempdir().expect("tmp");
        let root = SysRoot::new(d.path());
        for (p, c) in [
            ("/etc/modprobe.d/50-x.conf", "blacklist nouveau\n"),
            ("/usr/lib/modprobe.d/50-x.conf", "blacklist shadowed\n"),
            ("/usr/lib/modprobe.d/60-y.conf", "install nouveau /bin/false\n"),
            ("/proc/cmdline", "ro modprobe.blacklist=nouveau\n"),
        ] {
            let path = root.path(p);
            std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
            std::fs::write(path, c).expect("write");
        }
        let set = BlacklistSet::load(&root);
        assert!(set.entries.iter().all(|e| e.module != "shadowed"));
        assert_eq!(set.blocking("nouveau").map(|e| e.kind), Some(BlacklistKind::InstallOverride));
        assert_eq!(set.blocking("nope"), None);
        assert!(set.unreadable.is_empty());
    }

    #[test]
    fn alias_load_prefers_lib_then_usr_lib_and_reports_missing() {
        let d = tempfile::tempdir().expect("tmp");
        let root = SysRoot::new(d.path());
        assert!(AliasIndex::load(&root, "6.1.0").is_unavailable());
        assert!(AliasIndex::load(&root, "../etc").is_unavailable());
        let p = root.path("/usr/lib/modules/6.1.0/modules.alias");
        std::fs::create_dir_all(p.parent().expect("parent")).expect("mkdir");
        std::fs::write(p, "alias pci:v1d2* foo\n").expect("write");
        let Reading::Value(i) = AliasIndex::load(&root, "6.1.0") else { panic!("unavailable") };
        assert_eq!(i.len(), 1);
    }
}
