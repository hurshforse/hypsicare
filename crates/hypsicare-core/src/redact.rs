//! [`Redactor`]: removes identifying and secret data from text before it leaves the machine
//! (Markdown export, MCP results). Shared by `hypsicare-report` and `hypsicare-mcp`.
//!
//! ## Guarantees
//! * **Stable placeholders.** Within one `Redactor` instance the same original value always maps to the
//!   same placeholder (`<host-1>`, `<mac-2>`, `<user-1>`, ...), so correlation across a whole export survives.
//!   Numbers are per placeholder family and start at 1.
//! * **Counts.** [`Redactor::counts`] reports, per [`RedactionCategory`], how many replacements were made and
//!   how many distinct values they covered. This feeds the export preview.
//! * **Linear time, no panics.** Every pattern is a `regex`-crate pattern (finite automata, no
//!   backtracking), candidate validation is O(match length), and overlap resolution is a sort plus one sweep.
//!   Input is untrusted: arbitrary bytes-as-UTF-8, invalid-looking tokens and megabyte-long lines are fine.
//! * **No re-matching.** All matches are found on the *original* text and replaced in one pass, so a
//!   placeholder can never be mangled by a later rule. Overlapping matches are merged into one replacement
//!   (the partially overlapping region is never left half-visible).
//! * **Conservative.** When in doubt it over-redacts (for example `token=...` in any key spelling), but a
//!   few high-volume lookalikes are deliberately spared because they are everywhere in diagnostic text and
//!   identify nobody: systemd template units (`user@1000.service`), four-part version numbers after a
//!   version word (`firmware version 1.0.0.5`), checksums after `md5`/`sha256`/`checksum`, plural token
//!   counts (`max_tokens`), `bypass=`/`compass=`, prose such as "SSID scan results", and a distribution's
//!   default hostname or account name (`fedora`, `deck`) used as a bare word. A dotted run of six hex bytes
//!   (`12:34:56:78:90:12`) is a valid MAC and is always redacted, whatever the preceding word.
//! * **JSON keeps context.** [`Redactor::redact_json`] classifies object keys (`password`, `serial`,
//!   `hostname`, `ssid`, `user`, ...), redacts whole values under them, and redacts the keys themselves.
//!
//! ## Categories and what detects them
//! * `Secret`: PEM private keys, `Bearer`/`Basic` credentials, `password|token|secret|api key|...` key/value
//!   pairs (plain, quoted, JSON, CLI flags), URL credentials (`scheme://user:pass@`), cookies, JWTs, and
//!   well-known token formats (GitHub, Slack, Google, AWS access key ids, `sk-...`, npm, GitLab).
//! * `Email`, `MacAddress` (also BSSIDs, colon/dash/Cisco forms, EUI-64), `Uuid` (36-char UUIDs and 32-hex
//!   machine/boot ids).
//! * `IpAddress`: public IPv4/IPv6 -> `<ip4-N>`/`<ip6-N>`. RFC1918/CGNAT/ULA -> `<ip4-private-N>`/`<ip6-private-N>`,
//!   link-local -> `<ip4-linklocal-N>`/`<ip6-linklocal-N>`: the address *class* is kept in the placeholder, the
//!   host bits are masked. Loopback, unspecified, multicast and broadcast carry no information and are left
//!   untouched. [`IpPolicy::KeepNonPublic`] additionally leaves private and link-local addresses visible.
//! * `HomePath` (`/home/<u>`, `/var/home/<u>`, `/Users/<u>`, `/run/media/<u>`, `/media/<u>`),
//!   `Username`, `Hostname`, `SerialNumber`, `Ssid`: by `key=value` / log-phrase patterns plus the literal
//!   values supplied in a [`RedactionContext`] (the machine's own hostname, user, serial numbers, SSIDs).

use crate::availability::Reading;
use crate::metrics::MetricId;
use crate::sysroot::SysRoot;
use parking_lot::{Mutex, RwLock};
use regex::{Regex, RegexBuilder};
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::cmp::Reverse;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::str::FromStr;
use std::sync::LazyLock;

/// What kind of identifying data was replaced.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum RedactionCategory {
    /// Machine hostname.
    Hostname,
    /// User or account name.
    Username,
    /// A home-directory path (contains the user name).
    HomePath,
    /// MAC address or BSSID.
    MacAddress,
    /// IP address.
    IpAddress,
    /// Hardware serial number or disk/WWN identifier.
    SerialNumber,
    /// UUID or machine/boot id.
    Uuid,
    /// Wi-Fi network name.
    Ssid,
    /// Email address.
    Email,
    /// Tokens, passwords, keys, credentials in URLs.
    Secret,
}

impl RedactionCategory {
    /// Every category, in report order.
    pub const ALL: [RedactionCategory; 10] = [
        Self::Hostname,
        Self::Username,
        Self::HomePath,
        Self::MacAddress,
        Self::IpAddress,
        Self::SerialNumber,
        Self::Uuid,
        Self::Ssid,
        Self::Email,
        Self::Secret,
    ];

    /// Human label for previews.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Hostname => "hostnames",
            Self::Username => "usernames",
            Self::HomePath => "home paths",
            Self::MacAddress => "MAC addresses",
            Self::IpAddress => "IP addresses",
            Self::SerialNumber => "serial numbers",
            Self::Uuid => "UUIDs",
            Self::Ssid => "Wi-Fi names",
            Self::Email => "email addresses",
            Self::Secret => "secrets",
        }
    }

    fn tag(self) -> &'static str {
        match self {
            Self::Hostname => "host",
            Self::Username => "user",
            Self::HomePath => "home",
            Self::MacAddress => "mac",
            Self::IpAddress => "ip",
            Self::SerialNumber => "serial",
            Self::Uuid => "uuid",
            Self::Ssid => "ssid",
            Self::Email => "email",
            Self::Secret => "secret",
        }
    }

    /// Lower number wins when overlapping matches are merged.
    fn priority(self) -> u8 {
        match self {
            Self::Secret => 0,
            Self::Email => 1,
            Self::HomePath => 2,
            Self::MacAddress => 3,
            Self::Uuid => 4,
            Self::IpAddress => 5,
            Self::SerialNumber => 6,
            Self::Ssid => 7,
            Self::Username => 8,
            Self::Hostname => 9,
        }
    }
}

/// What to do with non-public IP addresses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum IpPolicy {
    /// Mask every IP address except loopback/unspecified/multicast/broadcast. Private and link-local
    /// addresses become class-tagged placeholders such as `<ip4-private-1>`. This is the default.
    #[default]
    MaskAll,
    /// Mask public addresses only; RFC1918/CGNAT/ULA and link-local addresses stay readable.
    KeepNonPublic,
}

/// Literal values that are specific to this machine and therefore cannot be recognised by shape alone.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RedactionContext {
    /// This machine's hostnames.
    pub hostnames: Vec<String>,
    /// Local user names.
    pub usernames: Vec<String>,
    /// Home directories (full paths).
    pub home_dirs: Vec<String>,
    /// Serial numbers and similar hardware identifiers.
    pub serials: Vec<String>,
    /// Wi-Fi network names.
    pub ssids: Vec<String>,
}

/// Placeholders that firmware puts into DMI fields instead of real data.
const DMI_JUNK: [&str; 10] = [
    "to be filled by o.e.m.",
    "default string",
    "not specified",
    "not applicable",
    "none",
    "n/a",
    "unknown",
    "system serial number",
    "0",
    "123456789",
];

impl RedactionContext {
    /// An empty context (pattern-based redaction only).
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds a hostname.
    #[must_use]
    pub fn with_hostname(mut self, v: impl Into<String>) -> Self {
        self.hostnames.push(v.into());
        self
    }

    /// Adds a username.
    #[must_use]
    pub fn with_username(mut self, v: impl Into<String>) -> Self {
        self.usernames.push(v.into());
        self
    }

    /// Adds a home directory.
    #[must_use]
    pub fn with_home_dir(mut self, v: impl Into<String>) -> Self {
        self.home_dirs.push(v.into());
        self
    }

    /// Adds a serial number.
    #[must_use]
    pub fn with_serial(mut self, v: impl Into<String>) -> Self {
        self.serials.push(v.into());
        self
    }

    /// Adds an SSID.
    #[must_use]
    pub fn with_ssid(mut self, v: impl Into<String>) -> Self {
        self.ssids.push(v.into());
        self
    }

    /// Collects this machine's identifiers: hostname (`/proc/sys/kernel/hostname`, `/etc/hostname`),
    /// DMI serials where readable, the serial numbers and WWIDs of block devices, NVMe controllers and USB
    /// devices from sysfs (`/sys/block/*/device/{serial,wwid}`, `/sys/block/*/wwid`,
    /// `/sys/class/nvme/*/serial`, `/sys/bus/usb/devices/*/serial`), the names of saved Wi-Fi profiles where the
    /// profile directories are readable (NetworkManager `*.nmconnection`, iwd `*.psk`/`*.open`/`*.8021x`), and
    /// the current user and home from `USER`/`LOGNAME`/`HOME`. Anything unreadable is simply skipped (it cannot
    /// leak what is not known).
    ///
    /// The *live* Wi-Fi name is not read here (it needs `iw` or D-Bus, which a `SysRoot` cannot read): callers
    /// that know it (the `hypsicare-net` crate) add it with [`RedactionContext::with_ssid`], and the log-phrase
    /// patterns learn names from the text itself (see [`Redactor::learn_text`]).
    #[must_use]
    pub fn detect(root: &SysRoot) -> Self {
        let mut c = Self::new();
        for p in ["/proc/sys/kernel/hostname", "/etc/hostname"] {
            if let Reading::Value(h) = root.read_trimmed(p) {
                c.hostnames.push(h);
            }
        }
        for p in
            ["/sys/class/dmi/id/product_serial", "/sys/class/dmi/id/board_serial", "/sys/class/dmi/id/chassis_serial"]
        {
            if let Reading::Value(s) = root.read_trimmed(p) {
                c.serials.push(s);
            }
        }
        c.serials.extend(device_serials(root));
        c.ssids.extend(saved_wifi_profiles(root));
        for k in ["USER", "LOGNAME"] {
            if let Ok(u) = std::env::var(k) {
                c.usernames.push(u);
            }
        }
        if let Ok(h) = std::env::var("HOME") {
            c.home_dirs.push(h);
        }
        c
    }

    /// The serial numbers, WWIDs and Wi-Fi names in an inventory snapshot: values under a key that names a
    /// serial number or WWID (`serial`, `serial_number`, `wwid`, `product_serial`, ...) or an SSID, whatever the
    /// nesting (`Reading::Value` wrappers are looked through, `Unavailable` ones are skipped). Host names are
    /// not collected: sessions carry their own identity record for those.
    #[must_use]
    pub fn from_inventory_json(v: &serde_json::Value) -> Self {
        let mut c = Self::new();
        collect_identifiers(v, None, 0, &mut c);
        c.serials.truncate(MAX_LITERALS);
        c.ssids.truncate(MAX_LITERALS);
        c
    }

    /// Merges another context into this one.
    #[must_use]
    pub fn merged(mut self, other: RedactionContext) -> Self {
        self.hostnames.extend(other.hostnames);
        self.usernames.extend(other.usernames);
        self.home_dirs.extend(other.home_dirs);
        self.serials.extend(other.serials);
        self.ssids.extend(other.ssids);
        self
    }
}

/// Serial numbers and WWIDs of this machine's storage devices and USB devices, from sysfs.
fn device_serials(root: &SysRoot) -> Vec<String> {
    const MAX_ENTRIES: usize = 256;
    let mut out = Vec::new();
    let mut read = |path: String| {
        if let Reading::Value(v) = root.read_trimmed(&path)
            && learnable_serial(&v)
        {
            out.push(v);
        }
    };
    for dir in ["/sys/block", "/sys/class/nvme", "/sys/bus/usb/devices"] {
        let Reading::Value(names) = root.list_dir(dir) else { continue };
        for name in names.into_iter().take(MAX_ENTRIES) {
            match dir {
                "/sys/block" => {
                    read(format!("{dir}/{name}/device/serial"));
                    read(format!("{dir}/{name}/device/wwid"));
                    read(format!("{dir}/{name}/wwid"));
                }
                _ => read(format!("{dir}/{name}/serial")),
            }
        }
    }
    out
}

/// Names of saved Wi-Fi profiles (the default NetworkManager connection name is the SSID).
fn saved_wifi_profiles(root: &SysRoot) -> Vec<String> {
    let mut out = Vec::new();
    for (dir, suffixes) in [
        ("/etc/NetworkManager/system-connections", &[".nmconnection"][..]),
        ("/var/lib/iwd", &[".psk", ".open", ".8021x"][..]),
    ] {
        let Reading::Value(names) = root.list_dir(dir) else { continue };
        for n in names.into_iter().take(256) {
            if let Some(stem) = suffixes.iter().find_map(|s| n.strip_suffix(s))
                && learnable_ssid(stem)
            {
                out.push(stem.to_string());
            }
        }
    }
    out
}

fn collect_identifiers(
    v: &serde_json::Value,
    under: Option<RedactionCategory>,
    depth: usize,
    out: &mut RedactionContext,
) {
    use serde_json::Value;
    if depth > MAX_JSON_DEPTH {
        return;
    }
    match v {
        Value::String(s) => match under {
            Some(RedactionCategory::SerialNumber) if learnable_serial(s) => {
                out.serials.push(s.trim().to_string());
                // A WWID embeds the serial; its separate long parts are identifiers too.
                for part in s.split(['.', '-', ' ']).filter(|p| p.len() >= 10 && learnable_serial(p)) {
                    out.serials.push(part.to_string());
                }
            }
            Some(RedactionCategory::Ssid) if learnable_ssid(s) => out.ssids.push(s.trim().to_string()),
            _ => {}
        },
        Value::Array(a) => a.iter().for_each(|x| collect_identifiers(x, under, depth + 1, out)),
        Value::Object(o) => {
            // `Reading`: `{"Value": x}` carries the value, `{"Unavailable": {..}}` only a reason.
            if under.is_some() && o.len() == 1 {
                if let Some(x) = o.get("Value") {
                    return collect_identifiers(x, under, depth + 1, out);
                }
                if o.contains_key("Unavailable") {
                    return;
                }
            }
            for (k, x) in o {
                let cat = classify_json_key(k)
                    .filter(|c| matches!(c, RedactionCategory::SerialNumber | RedactionCategory::Ssid));
                collect_identifiers(x, cat.or(under), depth + 1, out);
            }
        }
        _ => {}
    }
}

/// How many replacements were made, per category.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RedactionCounts {
    occurrences: BTreeMap<RedactionCategory, u64>,
    unique: BTreeMap<RedactionCategory, u64>,
}

impl RedactionCounts {
    /// Number of replacements in `c`.
    #[must_use]
    pub fn occurrences(&self, c: RedactionCategory) -> u64 {
        self.occurrences.get(&c).copied().unwrap_or(0)
    }

    /// Number of distinct original values replaced in `c` (those beyond the internal cap are not counted).
    #[must_use]
    pub fn unique(&self, c: RedactionCategory) -> u64 {
        self.unique.get(&c).copied().unwrap_or(0)
    }

    /// Total replacements over all categories.
    #[must_use]
    pub fn total(&self) -> u64 {
        self.occurrences.values().sum()
    }

    /// Non-empty categories as `(category, occurrences, unique)`, in report order.
    #[must_use]
    pub fn rows(&self) -> Vec<(RedactionCategory, u64, u64)> {
        RedactionCategory::ALL
            .iter()
            .filter_map(|c| {
                let o = self.occurrences(*c);
                (o > 0).then(|| (*c, o, self.unique(*c)))
            })
            .collect()
    }
}

/// Distinct values remembered per instance; beyond this new values share `<tag-many>`.
const MAX_REMEMBERED: usize = 100_000;
/// Longest run examined as a potential IPv6 address.
const MAX_IPV6_RUN: usize = 80;
/// Literal list entries per category that are compiled into matchers.
const MAX_LITERALS: usize = 256;
/// Deepest JSON nesting `redact_json` will descend into.
const MAX_JSON_DEPTH: usize = 128;

#[derive(Debug, Default)]
struct State {
    placeholders: HashMap<(RedactionCategory, String), String>,
    next: HashMap<String, u32>,
    occurrences: BTreeMap<RedactionCategory, u64>,
    unique: BTreeMap<RedactionCategory, u64>,
}

impl State {
    fn placeholder(&mut self, cat: RedactionCategory, tag: &str, key: String) -> String {
        *self.occurrences.entry(cat).or_insert(0) += 1;
        let k = (cat, format!("{tag}\u{0}{key}"));
        if let Some(p) = self.placeholders.get(&k) {
            return p.clone();
        }
        if self.placeholders.len() >= MAX_REMEMBERED {
            return format!("<{tag}-many>");
        }
        let n = self.next.entry(tag.to_string()).or_insert(0);
        *n += 1;
        let p = format!("<{tag}-{n}>");
        self.placeholders.insert(k, p.clone());
        *self.unique.entry(cat).or_insert(0) += 1;
        p
    }
}

#[derive(Debug, Clone)]
struct Cand {
    start: usize,
    end: usize,
    cat: RedactionCategory,
    /// Set for IP candidates: the parsed address (for classing and canonical keys).
    ip: Option<IpAddr>,
    /// A container match (a whole by-id name, a UDisks2 drive path component) that gives way to a literal of
    /// the same category found inside it: the literal then replaces just the identifier, so the same serial
    /// has one placeholder wherever it appears.
    soft: bool,
}

/// Decides whether a regex match is kept: `(text, match_start, match_end)`; `false` drops it.
type Guard = fn(&str, usize, usize) -> bool;

struct Rule {
    re: Regex,
    cat: RedactionCategory,
    /// Named capture groups; the first one that participated is the region to replace. Empty = whole match.
    groups: &'static [&'static str],
    /// Optional post-filter for matches a regex alone cannot classify (no look-around in `regex`).
    guard: Option<Guard>,
    /// Optional filter on the captured value alone: `false` drops the match.
    vguard: Option<fn(&str) -> bool>,
    /// See [`Cand::soft`].
    soft: bool,
}

struct Patterns {
    rules: Vec<Rule>,
    ipv4: Regex,
    ipv6_run: Regex,
}

fn build(pat: &str) -> Regex {
    RegexBuilder::new(pat)
        .size_limit(32 * 1024 * 1024)
        .build()
        // A compile failure is a programming error in a constant pattern; the unit tests build every rule.
        .unwrap_or_else(|e| panic!("redaction pattern failed to compile: {e}\n{pat}"))
}

const SECRET_KEYS: &str = r"(?:password|passwd|passphrase|secret|token|api[_-]?key|apikey|access[_-]?key|private[_-]?key|credential|authorization|auth[_-]?key|session[_-]?id|client[_-]?secret|signature)";
/// Body of a double-quoted string: any non-quote character or a backslash escape (`\"`).
const DQ: &str = r#"(?:[^"\\\r\n]|\\.)*"#;
/// Body of a single-quoted string, with backslash escapes.
const SQ: &str = r"(?:[^'\\\r\n]|\\.)*";

/// Prefix of a keyed value: the word is not glued to a preceding letter or digit.
const WORD_START: &str = r"(?:^|[^A-Za-z0-9])";

/// Tags of the placeholders this module issues. Only text of the form `<tag-N>` with one of these is
/// treated as "already redacted" (see [`is_placeholder`]); `<hunter-2>` is a real value.
const OWN_TAGS: [&str; 16] = [
    "host",
    "user",
    "home",
    "mac",
    "ip",
    "serial",
    "uuid",
    "ssid",
    "email",
    "secret",
    "ip4",
    "ip6",
    "ip4-private",
    "ip4-linklocal",
    "ip6-private",
    "ip6-linklocal",
];

/// systemd unit types: `user@1000.service` is a template instance, not an email address.
const UNIT_SUFFIXES: [&str; 11] =
    ["service", "socket", "target", "mount", "timer", "slice", "scope", "path", "swap", "device", "automount"];
/// Words that precede a hash digest: a 32-hex digest after them is a checksum, not a machine id.
const HASH_WORDS: [&str; 14] = [
    "md5",
    "md5sum",
    "sha1",
    "sha1sum",
    "sha256",
    "sha256sum",
    "sha512",
    "sha512sum",
    "hash",
    "checksum",
    "digest",
    "crc",
    "cksum",
    "etag",
];
/// Words that mark a dotted four-number string as a version, not an IPv4 address.
const VERSION_WORDS: [&str; 30] = [
    "version",
    "ver",
    "v",
    "firmware",
    "fw",
    "bios",
    "uefi",
    "vbios",
    "agesa",
    "microcode",
    "driver",
    "mesa",
    "release",
    "rel",
    "rev",
    "revision",
    "build",
    "kernel",
    "libc",
    "glibc",
    "gcc",
    "clang",
    "llvm",
    "python",
    "vulkan",
    "opengl",
    "cuda",
    "nvidia",
    "amdgpu",
    "systemd",
];

/// The alphanumeric word that ends right before `pos`, skipping blanks and `=`/`:`/quotes, on the same line.
fn prev_word(text: &str, pos: usize) -> String {
    let before = &text[..pos];
    let line = before.rsplit('\n').next().unwrap_or("");
    let trimmed = line.trim_end_matches([' ', '\t', '=', ':', '"', '\'']);
    let word: String = trimmed
        .chars()
        .rev()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    word.to_ascii_lowercase()
}

fn guard_email(text: &str, s: usize, e: usize) -> bool {
    let Some((_, domain)) = text[s..e].rsplit_once('@') else { return true };
    let tld = domain.rsplit('.').next().unwrap_or("");
    !(tld.chars().all(|c| c.is_ascii_digit()) || UNIT_SUFFIXES.iter().any(|u| tld.eq_ignore_ascii_case(u)))
}

fn guard_uuid(text: &str, s: usize, e: usize) -> bool {
    // No letter or digit may touch the id (`_` and `-` may: `luks-<uuid>`, `sda_<uuid>`), so a 64-hex digest
    // does not yield a "machine id" and a longer hex run is not carved up.
    let glued = |c: char| c.is_alphanumeric();
    if text[..s].chars().next_back().is_some_and(glued) || text[e..].chars().next().is_some_and(glued) {
        return false;
    }
    e - s != 32 || !HASH_WORDS.contains(&prev_word(text, s).as_str())
}

fn guard_home_path(text: &str, s: usize, _e: usize) -> bool {
    !text[..s].chars().next_back().is_some_and(|c| c.is_alphanumeric() || c == '-' || c == '_')
}

/// Plural count keys (`tokens`, `max_tokens`, `prompt_tokens`) are not credentials; `access_tokens` is.
fn guard_secret_key(text: &str, s: usize, e: usize) -> bool {
    let m = &text[s..e];
    let key_end = m.find([':', '=']).unwrap_or(m.len());
    let key = m[..key_end].trim_end_matches(['"', '\'', ' ', '\t']).to_ascii_lowercase();
    let credential_like =
        ["access", "refresh", "auth", "api", "session", "bearer", "secret", "csrf", "oauth", "jwt", "id_"];
    // `pam_unix(passwd:chauthtok)`: PAM names the service and the operation, there is no value.
    let after_key = m[key_end..].trim_start_matches([':', '=', ' ', '\t']);
    let word_len = after_key.bytes().take_while(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-')).count();
    let pam_service = text[..s].ends_with('(') && word_len > 0 && after_key[word_len..].starts_with(')');
    !pam_service && !(key.ends_with("tokens") && !credential_like.iter().any(|w| key.contains(w)))
}

/// An account-key match that ended in a `=` took the next key (`ruser= rhost=...` and `new user: name=bob`
/// give `rhost` and `name`) for the value: it is not a value.
fn guard_account_value(text: &str, s: usize, e: usize) -> bool {
    // `pam_unix(login:auth)` and `pam_systemd(login:session)` name a PAM service and a facility, and
    // `--user=mysql` in a COMMAND= is somebody's argument: neither is an account key.
    let before = text[..s].chars().next_back();
    !text[s..e].ends_with('=') && before != Some('(') && before != Some('-')
}

/// A word after "gkr-pam: ... for" that is not an account name.
fn plausible_account_word(v: &str) -> bool {
    let t = v.trim().trim_matches(['"', '\'']).to_ascii_lowercase();
    not_system_account(&t)
        && !matches!(
            t.as_str(),
            "the"
                | "a"
                | "an"
                | "this"
                | "that"
                | "login"
                | "keyring"
                | "session"
                | "user"
                | "from"
                | "your"
                | "it"
                | "has"
        )
}

/// `Basic <token>` is only a credential when the token looks like base64 of `user:password` (a digit, `+`, `/`
/// or `=` somewhere); prose such as "basic configuration" or "Basic Authentication" is left alone. The
/// `Authorization:` rule catches the header form whatever the token looks like.
fn guard_scheme_token(text: &str, s: usize, e: usize) -> bool {
    let m = &text[s..e];
    let scheme_is_basic = m.get(..5).is_some_and(|p| p.eq_ignore_ascii_case("basic"));
    !scheme_is_basic || m[5..].bytes().any(|b| b.is_ascii_digit() || matches!(b, b'+' | b'/' | b'='))
}

/// A word after `serial` is a serial number only when it looks like one: it has a digit, it is neither a
/// dotted version, a date nor a hexadecimal address, and a purely numeric token has at least 8 digits
/// (`serial 115200` is a baud rate, `serial 8250` a driver).
fn guard_serial_word(text: &str, s: usize, e: usize) -> bool {
    let word = text[s..e].rsplit([' ', '\t']).next().unwrap_or("");
    let digits = word.bytes().filter(u8::is_ascii_digit).count();
    if digits == 0 || word.len() < 6 {
        return false;
    }
    let lower = word.to_ascii_lowercase();
    if lower.starts_with("0x") || lower.chars().all(|c| c.is_ascii_digit() || matches!(c, '.' | '-' | '_' | '/')) {
        // Numbers, versions, dates, paths of digits: a serial only when it is a long plain digit string.
        return digits >= 8 && word.bytes().all(|b| b.is_ascii_digit());
    }
    true
}

/// A user or account name: starts with a letter or `_`, ends with a letter, digit or `_` (so the full stop
/// that ends a sentence is never part of the name: "of user bobby." and "of user bobby (x)" are one account).
const NAME: &str = r"[A-Za-z_](?:[A-Za-z0-9_.-]{0,62}[A-Za-z0-9_])?";
/// End of a systemd unit or device name that follows an identifier: an optional `-partN`, then a unit suffix
/// or the end of the token.
const UNIT_END: &str =
    r#"(?:-part[0-9]+)?(?:\.(?:device|mount|swap|automount|service|target)\b|\.?(?:[\s"'<>,;)\]]|\z))"#;
/// The identifier part of a unit or device name, as short as the terminator allows.
const UNIT_TAIL: &str = r#"[^\s"'<>/,;()\[\]]+?"#;

/// Accounts that exist, under the same name, on every machine: naming them identifies nobody.
fn not_system_account(v: &str) -> bool {
    let t = v.trim().trim_matches(['"', '\'']).to_ascii_lowercase();
    // `LOGIN` is login(1)'s own name in `logname=LOGIN` and `by LOGIN(uid=0)`, not an account.
    !matches!(t.as_str(), "root" | "nobody" | "daemon" | "login")
}

fn has_digit(v: &str) -> bool {
    v.bytes().any(|b| b.is_ascii_digit())
}

/// A connection or network name worth treating as a Wi-Fi name: not an interface name, not NetworkManager's
/// generic "Wired connection 1", not a placeholder.
fn plausible_network_name(v: &str) -> bool {
    let t = v.trim();
    if t.chars().count() < 3 || t.chars().count() > 64 || is_placeholder(t) {
        return false;
    }
    let lower = t.to_ascii_lowercase();
    let generic_prefixes = [
        "wired connection",
        "docker",
        "virbr",
        "veth",
        "br-",
        "lo",
        "eth",
        "enp",
        "eno",
        "ens",
        "enx",
        "wlan",
        "wlp",
        "wlx",
        "tun",
        "tap",
        "wg",
        "vboxnet",
        "vmnet",
        "system ",
    ];
    let is_iface_like = |p: &&str| {
        lower.starts_with(*p)
            && (lower.len() == p.len()
                || lower[p.len()..].bytes().all(|b| b.is_ascii_digit() || b == b' ' || b == b'p' || b == b's'))
    };
    !generic_prefixes.iter().any(is_iface_like)
}

/// `pwd=`/`pass=` is a credential, but `PWD=/srv` (sudo's and the shell's working directory) is a path: the
/// home-path rule handles whatever user name it contains.
fn guard_pass_value(text: &str, s: usize, e: usize) -> bool {
    let m = &text[s..e];
    let Some(sep) = m.find(['=', ':']) else { return true };
    let key = m[..sep].trim_matches(|c: char| !c.is_ascii_alphabetic()).to_ascii_lowercase();
    let value = m[sep + 1..].trim_start_matches([' ', '\t', '"', '\'']);
    !(key == "pwd" && value.starts_with(['/', '~']))
}

static PATTERNS: LazyLock<Patterns> = LazyLock::new(|| {
    use RedactionCategory as C;
    let value = format!(r#"(?:"(?P<v1>{DQ})"|'(?P<v2>{SQ})'|(?P<v3>[^\s"',;&]+))"#);
    let mut rules: Vec<Rule> = Vec::new();
    // pattern, category, value groups, whole-match guard, value guard, soft
    let mut rule = |pat: &str,
                    cat: C,
                    groups: &'static [&'static str],
                    guard: Option<Guard>,
                    vguard: Option<fn(&str) -> bool>,
                    soft: bool| {
        rules.push(Rule { re: build(pat), cat, groups, guard, vguard, soft });
    };
    rule(
        &format!(r#"(?i)[a-z0-9_.-]*{SECRET_KEYS}[a-z0-9_.-]*["']?[ \t]*[:=][ \t]*(?:(?:bearer|basic)[ \t]+)?{value}"#),
        C::Secret,
        &["v1", "v2", "v3"],
        Some(guard_secret_key),
        None,
        false,
    );
    rule(
        r"(?i)\b(?:bearer|basic)[ \t]+(?P<v>[A-Za-z0-9._~+/=-]{8,})",
        C::Secret,
        &["v"],
        Some(guard_scheme_token),
        None,
        false,
    );
    rule(
        r"(?i)\b(?:serial(?:[ _-]?(?:number|no\.?|num))?|s/n)[ \t]+(?:is[ \t]+)?(?P<v>[A-Za-z0-9](?:[A-Za-z0-9._/-]{3,62}[A-Za-z0-9])?)\b",
        C::SerialNumber,
        &["v"],
        Some(guard_serial_word),
        None,
        false,
    );
    rule(r"[\p{L}\p{N}._%+\-]+@[\p{L}\p{N}\-]+(?:\.[\p{L}\p{N}\-]+)+", C::Email, &[], Some(guard_email), None, false);
    // No `\b`: `_` is a word character, so `sda_<uuid>` and `luks_<uuid>` would hide the UUID from it. The guard
    // requires that no letter or digit touches the match instead.
    rule(
        r"(?:[0-9A-Fa-f]{8}[-_][0-9A-Fa-f]{4}[-_][0-9A-Fa-f]{4}[-_][0-9A-Fa-f]{4}[-_][0-9A-Fa-f]{12}|[0-9A-Fa-f]{32})",
        C::Uuid,
        &[],
        Some(guard_uuid),
        None,
        false,
    );
    rule(
        r#"/(?:(?:var/home|home|Users)/[^/\s:;,"'<>|\\)\]]+|(?:run/)?media/[^/\s:;,"'<>|\\)\]]+(?:/[^/\s:;,"'<>|\\)\]]+)?)"#,
        C::HomePath,
        &[],
        Some(guard_home_path),
        None,
        false,
    );

    // ---- secrets ----
    rule(
        r"(?s)-----BEGIN [A-Z0-9 ]{0,40}PRIVATE KEY(?: BLOCK)?-----.*?(?:-----END [A-Z0-9 ]{0,40}PRIVATE KEY(?: BLOCK)?-----|\z)",
        C::Secret,
        &[],
        None,
        None,
        false,
    );
    // Whatever the scheme (Token, Digest, AWS4-HMAC-SHA256, ...), the whole header value is the credential.
    rule(
        &format!(r#"(?i)\bauthorization["']?[ \t]*[:=][ \t]*(?:"(?P<v1>{DQ})"|'(?P<v2>{SQ})'|(?P<v3>[^\r\n]+))"#),
        C::Secret,
        &["v1", "v2", "v3"],
        None,
        None,
        false,
    );
    // `pass=` / `pwd=` (word-bounded: not `bypass`, `compass`, `passes`) and `"pass": ...` in JSON. A bare
    // `pass: 3` is a test counter, not a credential, and `PWD=/srv` is a directory.
    rule(
        &format!(r#"(?i){WORD_START}(?:(?:pass|pwd)[ \t]*=|["'](?:pass|pwd)["'][ \t]*:)[ \t]*{value}"#),
        C::Secret,
        &["v1", "v2", "v3"],
        Some(guard_pass_value),
        None,
        false,
    );
    rule(
        &format!(
            r#"(?i)--[a-z0-9_-]*(?:password|passwd|passphrase|secret|token|api-?key)[a-z0-9_-]*(?:=|[ \t]+)(?:"(?P<v1>{DQ})"|'(?P<v2>{SQ})'|(?P<v3>[^\s"']+))"#
        ),
        C::Secret,
        &["v1", "v2", "v3"],
        None,
        None,
        false,
    );
    rule(r"(?i)\b(?:set-)?cookie[ \t]*:[ \t]*(?P<v>[^\r\n]+)", C::Secret, &["v"], None, None, false);
    rule(r"(?i)\b[a-z][a-z0-9+.-]{1,15}://(?P<v>[^\s/@:?#]*:[^\s/@?#]+)@", C::Secret, &["v"], None, None, false);
    // Scheme-relative URL (`//user:password@host/`) and the `user:password` argument of curl-style flags
    // (`-u`, `--user`, `--proxy-user`, also `--user=`), quoted or not.
    rule(r#"(?:^|[\s"'(<=])//(?P<v>[^\s/@:?#"']+:[^\s/@?#"']+)@"#, C::Secret, &["v"], None, None, false);
    rule(
        r#"(?i)(?:^|[ \t])(?:-u|--user|--proxy-user)(?:[ \t]+|=)(?:"(?P<v1>[^"\r\n]*:[^"\r\n]*)"|'(?P<v2>[^'\r\n]*:[^'\r\n]*)'|(?P<v3>[^\s"':]*:[^\s"']+))"#,
        C::Secret,
        &["v1", "v2", "v3"],
        None,
        None,
        false,
    );
    rule(
        r"\b(?:(?:ghp|gho|ghu|ghs|ghr)_[A-Za-z0-9]{20,}|github_pat_[A-Za-z0-9_]{20,}|xox[abposr]-[A-Za-z0-9-]{10,}|sk-[A-Za-z0-9_-]{20,}|AIza[0-9A-Za-z_-]{35}|(?:AKIA|ASIA|AGPA|AIDA|AROA|ANPA|ANVA|AIPA)[A-Z0-9]{16}|glpat-[A-Za-z0-9_-]{20,}|npm_[A-Za-z0-9]{30,}|eyJ[A-Za-z0-9_-]{5,}\.[A-Za-z0-9_-]{5,}\.[A-Za-z0-9_-]*)",
        C::Secret,
        &[],
        None,
        None,
        false,
    );

    // ---- mac ----
    rule(r"\b(?:[0-9A-Fa-f]{2}[:-]){5,7}[0-9A-Fa-f]{2}\b", C::MacAddress, &[], None, None, false);
    rule(r"\b[0-9A-Fa-f]{4}\.[0-9A-Fa-f]{4}\.[0-9A-Fa-f]{4}\b", C::MacAddress, &[], None, None, false);
    // udev's predictable names embed the MAC: enx<mac>, wlx<mac>, ... Only the 12 hex digits are replaced, so
    // the placeholder is the same one the colon form of that address gets.
    rule(r"(?i)\b(?:enx|wlx|wwx|slx|ibx)(?P<v>[0-9a-f]{12})\b", C::MacAddress, &["v"], None, None, false);
    // A MAC folded into an identifier (`_` for `:`): six hex pairs that no letter or digit touches.
    rule(
        r"(?i)(?:^|[^0-9a-z])(?P<v>(?:[0-9a-f]{2}_){5}[0-9a-f]{2})(?:$|[^0-9a-z])",
        C::MacAddress,
        &["v"],
        None,
        None,
        false,
    );

    // ---- serial numbers ----
    rule(
        &format!(
            r#"(?i)\b(?:serial(?:[ _-]?(?:number|no\.?|num))?|product_serial|board_serial|chassis_serial|id_serial(?:_short)?|id_wwn|wwn|sn|s/n)["']?[ \t]*[:=][ \t]*(?:"(?P<v1>{DQ})"|'(?P<v2>{SQ})'|(?P<v3>[^\s"',;]+))"#
        ),
        C::SerialNumber,
        &["v1", "v2", "v3"],
        None,
        None,
        false,
    );
    // Device names that carry a serial number: `/dev/disk/by-id/<model>_<serial>-part1`, the same as a systemd
    // unit (`dev-disk-by-id-<model>_<serial>-part1.device`; the escapes are undone before matching), and the
    // UDisks2 object path of a drive (`/org/freedesktop/UDisks2/drives/<model>_<serial>`). They are *soft*: when
    // the serial itself is known as a literal only that is replaced.
    rule(r#"(?i)/by-id/(?P<v>[^\s"'/]*[A-Za-z0-9])"#, C::SerialNumber, &["v"], None, None, true);
    rule(
        &format!(r"(?i)\bdev-disk-by-(?:id|serial)-(?P<v>{UNIT_TAIL}){UNIT_END}"),
        C::SerialNumber,
        &["v"],
        None,
        None,
        true,
    );
    rule(
        r#"(?i)/org/freedesktop/UDisks2/drives/(?P<v>[^\s"'/<>,;:()\[\]]*[A-Za-z0-9])"#,
        C::SerialNumber,
        &["v"],
        None,
        Some(has_digit),
        true,
    );
    // Filesystem and partition ids (a FAT volume id such as `1A2B-3C4D` and an MBR `a1b2c3d4-02` are not
    // UUID-shaped).
    rule(r#"(?i)/by-(?:uuid|partuuid)/(?P<v>[^\s"'/]+)"#, C::Uuid, &["v"], None, None, false);
    rule(
        &format!(r"(?i)\bdev-disk-by-(?:uuid|partuuid)-(?P<v>{UNIT_TAIL}){UNIT_END}"),
        C::Uuid,
        &["v"],
        None,
        None,
        false,
    );
    // Path-escaped mount units name the mount point: `home-<user>.mount`, `run-media-<user>-<label>.mount`.
    rule(
        r"(?i)\b(?:var-home|home)-(?P<v>[A-Za-z_][A-Za-z0-9_.]*)(?:-[^\s]*)?\.(?:mount|automount)\b",
        C::HomePath,
        &["v"],
        None,
        Some(not_system_account),
        false,
    );
    rule(r"(?i)\b(?:run-media|media)-(?P<v>[^\s/]+?)\.(?:mount|automount)\b", C::HomePath, &["v"], None, None, false);

    // ---- ssid: needs `:`/`=` or a quote, so prose such as "SSID scan results" is left alone ----
    rule(
        &format!(
            r#"(?i)\b(?:e?ssid)\b["']?[ \t]*(?:[:=][ \t]*(?:"(?P<v1>{DQ})"|'(?P<v2>{SQ})'|(?P<v3>[^\r\n,;"']*[^\s,;"']))|"(?P<v4>{DQ})"|'(?P<v5>{SQ})')"#
        ),
        C::Ssid,
        &["v1", "v2", "v3", "v4", "v5"],
        None,
        None,
        false,
    );
    // NetworkManager, wpa_supplicant and iwd name the network by its connection or profile name, and the
    // default connection name *is* the SSID: `Activation: failed for connection 'Name'`, `Connected to wireless
    // network 'Name'`, `access point 'Name' has security`, `Associated with network "Name"`.
    rule(
        r#"(?i)\b(?:connection|access[ ]point|(?:wi-?fi|wireless)[ ]network|network[ ]name|profile)[ ]+(?:'(?P<v1>[^'\r\n]{1,64})'|"(?P<v2>[^"\r\n]{1,64})")"#,
        C::Ssid,
        &["v1", "v2"],
        None,
        Some(plausible_network_name),
        false,
    );
    rule(
        r#"(?i)\b(?:to|with|from)[ ]+network[ ]+(?:'(?P<v1>[^'\r\n]{1,64})'|"(?P<v2>[^"\r\n]{1,64})")"#,
        C::Ssid,
        &["v1", "v2"],
        None,
        Some(plausible_network_name),
        false,
    );

    // ---- usernames ----
    rule(
        &format!(
            r#"(?i)\b(?:ruser|user(?:name)?|login|logname|account)["']?(?:[ \t]*:[ \t]*|[ \t]*=)(?:"(?P<v1>{DQ})"|(?P<v3>[A-Za-z_](?:[A-Za-z0-9_.@-]{{0,62}}[A-Za-z0-9_])?)=?)"#
        ),
        C::Username,
        &["v1", "v3"],
        Some(guard_account_value),
        Some(not_system_account),
        false,
    );
    rule(
        &format!(r"(?i)\b(?:for|of|by)[ ]+(?:invalid[ ]+)?user[ ]+(?P<v>{NAME})"),
        C::Username,
        &["v"],
        None,
        Some(not_system_account),
        false,
    );
    // `Invalid user bobby from 203.0.113.5`, `password changed for bobby`, useradd's `new user: name=bobby, UID=...`
    // and the keyring's `gkr-pam: ... for bobby`.
    rule(
        &format!(r"(?i)\b(?:invalid|illegal)[ ]+user[ ]+(?P<v>{NAME})"),
        C::Username,
        &["v"],
        None,
        Some(plausible_account_word),
        false,
    );
    // login: util-linux `FAILED LOGIN 1 FROM tty2 FOR bobby, ...` and `FAILED LOGIN SESSION FROM tty2 FOR bobby`;
    // shadow-utils (the `login` of Debian-family systems) `FAILED LOGIN (1) on '/dev/tty2' FOR 'bobby', ...`,
    // `FAILED LOGIN (2) from 'host' FOR 'bobby'` and `TOO MANY LOGIN TRIES (3) on '/dev/tty2' FOR 'bobby'`.
    rule(
        &format!(
            r"(?i)\b(?:failed[ ]+login(?:[ ]+session[ ]+from[ ]+[^\s]+|[ ]+\(?[0-9]+\)?(?:[ ]+(?:on|from)[ ]+(?:'[^']*'|[^\s]+))?)|too[ ]+many[ ]+login[ ]+tries[ ]+\(?[0-9]+\)?(?:[ ]+(?:on|from)[ ]+(?:'[^']*'|[^\s]+))?)[ ]+for[ ]+'?(?P<v>{NAME})"
        ),
        C::Username,
        &["v"],
        None,
        Some(not_system_account),
        false,
    );
    // shadow-utils su: `Successful su for root by bobby`, `FAILED su for root by bobby`, and the `+ pts/3 bobby:root`
    // trace line.
    rule(
        &format!(r"(?i)\bsu[ ]+for[ ]+(?P<v>{NAME})[ ]+by[ ]"),
        C::Username,
        &["v"],
        None,
        Some(not_system_account),
        false,
    );
    rule(
        &format!(r"(?i)\bsu[ ]+for[ ]+{NAME}[ ]+by[ ]+(?P<v>{NAME})"),
        C::Username,
        &["v"],
        None,
        Some(not_system_account),
        false,
    );
    rule(
        &format!(
            r"(?m)(?:^|\bsu(?:\[[0-9]+\])?:)[ ]*[+-][ ]+(?:/dev/)?(?:pts/[0-9]+|tty[A-Za-z0-9]*|\?)[ ]+(?P<v>{NAME}):{NAME}"
        ),
        C::Username,
        &["v"],
        None,
        Some(not_system_account),
        false,
    );
    rule(
        &format!(
            r"(?m)(?:^|\bsu(?:\[[0-9]+\])?:)[ ]*[+-][ ]+(?:/dev/)?(?:pts/[0-9]+|tty[A-Za-z0-9]*|\?)[ ]+{NAME}:(?P<v>{NAME})"
        ),
        C::Username,
        &["v"],
        None,
        Some(not_system_account),
        false,
    );
    // sshd (OpenSSH 8+): `Connection closed by authenticating user bobby 203.0.113.9 port 22`, `Disconnecting
    // authenticating user bobby ...`, `Disconnected from user bobby ... port 22`, `User bobby from 203.0.113.9 not
    // allowed because ...`, `error: PAM: Authentication failure for bobby from ...`, `Postponed publickey for bobby`.
    rule(
        &format!(r"(?i)\bauthenticating[ ]+user[ ]+(?P<v>{NAME})"),
        C::Username,
        &["v"],
        None,
        Some(plausible_account_word),
        false,
    );
    rule(
        &format!(
            r"(?i)\b(?:disconnected[ ]+from|disconnecting|connection[ ]+(?:closed|reset)[ ]+by)[ ]+user[ ]+(?P<v>{NAME})[ ]+[^\s]+[ ]+port[ ]+[0-9]"
        ),
        C::Username,
        &["v"],
        None,
        Some(plausible_account_word),
        false,
    );
    rule(
        &format!(r"(?i)\buser[ ]+(?P<v>{NAME})[ ]+from[ ]+[^\s]+[ ]+not[ ]+allowed"),
        C::Username,
        &["v"],
        None,
        Some(plausible_account_word),
        false,
    );
    rule(
        &format!(r"(?i)\bauthentication[ ]+failure[ ]+for[ ]+(?:invalid[ ]+user[ ]+)?(?P<v>{NAME})"),
        C::Username,
        &["v"],
        None,
        Some(plausible_account_word),
        false,
    );
    rule(
        &format!(r"(?i)\bpostponed[ ]+[a-z/-]+[ ]+for[ ]+(?:invalid[ ]+user[ ]+)?(?P<v>{NAME})"),
        C::Username,
        &["v"],
        None,
        Some(plausible_account_word),
        false,
    );
    // PAM helpers: `unix_chkpwd: password check failed for user (bobby)`, `pam_tally2: user bobby (1000) tally 5`.
    rule(
        &format!(r"(?i)\bfor[ ]+user[ ]+\((?P<v>{NAME})\)"),
        C::Username,
        &["v"],
        None,
        Some(not_system_account),
        false,
    );
    rule(
        &format!(r"(?i)\buser[ ]+(?P<v>{NAME})[ ]+\([0-9]+\)[ ]+tally"),
        C::Username,
        &["v"],
        None,
        Some(plausible_account_word),
        false,
    );
    // cron: `(bobby) CMD (...)`, `(bobby) RELOAD (...)`, `(bobby) CMDOUT (...)`.
    rule(
        &format!(
            r"(?m)(?:^|[\s:\]])\((?P<v>{NAME})\)[ ]+(?:CMD|CMDOUT|CMDEND|RELOAD|BEGIN|END|REPLACE|LIST|DELETE|INFO|STARTUP|MAIL|ORPHAN|WRONG|FILE)\b"
        ),
        C::Username,
        &["v"],
        None,
        Some(not_system_account),
        false,
    );
    // The shadow-utils account tools: `chage: changed password expiry for bobby`, `usermod: change user 'bobby'
    // password`, `userdel: delete user 'bobby'`, `usermod: add 'bobby' to group 'wheel'`, `groupadd: group added to
    // /etc/group: name=bobby`.
    rule(
        &format!(r"(?i)\bchanged[ ]+password[ ]+expiry[ ]+for[ ]+(?P<v>{NAME})"),
        C::Username,
        &["v"],
        None,
        Some(not_system_account),
        false,
    );
    rule(
        &format!(r"(?i)\b(?:change|delete|lock|unlock|add)[ ]+user[ ]+'(?P<v>{NAME})'"),
        C::Username,
        &["v"],
        None,
        Some(not_system_account),
        false,
    );
    rule(
        &format!(r"(?i)\b(?:add|delete|remove)[ ]+'(?P<v>{NAME})'[ ]+(?:to|from)[ ]+(?:shadow[ ]+)?group"),
        C::Username,
        &["v"],
        None,
        Some(not_system_account),
        false,
    );
    // dovecot `user=<bobby>`, pkexec `bobby: Executing command`, groupmod/usermod `new name=bobby`.
    rule(
        &format!(r"(?i)\buser=<(?P<v>{NAME})>"),
        C::Username,
        &["v"],
        None,
        Some(|v| not_system_account(v) && !is_placeholder(&format!("<{v}>"))),
        false,
    );
    rule(
        &format!(r"(?m)\bpkexec(?:\[[0-9]+\])?:[ ]+(?P<v>{NAME}):[ ]+Executing[ ]+command"),
        C::Username,
        &["v"],
        None,
        Some(not_system_account),
        false,
    );
    rule(&format!(r"(?i)\bnew[ ]+name=(?P<v>{NAME})"), C::Username, &["v"], None, Some(not_system_account), false);
    // accounts-daemon (logged at Notice): `create user 'bobby'`, `change real name of user 'bobby' (1000) to 'Bobby
    // Plant'`; the new value of a name, real name, e-mail, home or shell change names a person too.
    rule(
        &format!(r"\b(?:create|delete|change[ ]+[a-z][a-z ]{{0,30}}?[ ]+of)[ ]+user[ ]+'(?P<v>{NAME})'"),
        C::Username,
        &["v"],
        None,
        Some(not_system_account),
        false,
    );
    rule(
        &format!(
            r"\bchange[ ]+(?:real[ ]+name|name|e-?mail|home[ ]+directory|shell|icon|language|location)[ ]+of[ ]+user[ ]+'{NAME}'(?:[ ]+\([0-9]+\))?[ ]+to[ ]+'(?P<v>[^'\r\n]{{1,128}})'"
        ),
        C::Username,
        &["v"],
        None,
        Some(|v| !v.starts_with('/') && !v.contains("nologin")),
        false,
    );
    // Every other accounts-daemon message that names the account in single quotes after the word `user`:
    // `enable automatic login for user 'bobby' (1000)`, `set password hint of user 'bobby'`, `lock account of user
    // 'bobby'`, `set password expiration policy of user 'bobby'`, `uncache user 'bobby'`, `user 'bobby' requested
    // previously but not present on system`.
    rule(&format!(r"\buser[ ]+'(?P<v>{NAME})'"), C::Username, &["v"], None, Some(not_system_account), false);
    rule(
        &format!(r"\bUSER[ ]+(?P<v>{NAME})[ ]+\((?:Login|login)[ ]+failed"),
        C::Username,
        &["v"],
        None,
        Some(not_system_account),
        false,
    );
    // OpenDoas (logged at Notice): `failed auth for bobby`, `command not permitted for bobby: ls`; at info
    // `bobby ran command ls as root from /srv`.
    rule(
        &format!(r"\b(?:failed[ ]+auth|command[ ]+not[ ]+permitted)[ ]+for[ ]+(?P<v>{NAME})"),
        C::Username,
        &["v"],
        None,
        Some(not_system_account),
        false,
    );
    rule(
        &format!(r"(?m)(?:^|[\s:\]])(?P<v>{NAME})[ ]+ran[ ]+command[ ]"),
        C::Username,
        &["v"],
        None,
        Some(not_system_account),
        false,
    );
    // proftpd `- USER bobby: Login successful.`
    rule(&format!(r"\bUSER[ ]+(?P<v>{NAME}):[ ]+Login"), C::Username, &["v"], None, Some(not_system_account), false);
    // shadow-utils and friends at info: `password for 'bobby' changed by 'root'`, `removed group 'bobby' owned by
    // 'bobby'`, newgrp `user 'bobby' (login 'bobby' on pts/0) switched to group 'x'`, systemd-homed `Home bobby is
    // now active.`, cupsd `Queued on "printer" by "bobby".`
    rule(
        &format!(r"\bpassword[ ]+for[ ]+'(?P<v>{NAME})'[ ]+changed[ ]+by"),
        C::Username,
        &["v"],
        None,
        Some(not_system_account),
        false,
    );
    rule(
        &format!(r"\b(?:removed|delete[d]?)[ ]+group[ ]+'(?P<v>{NAME})'"),
        C::Username,
        &["v"],
        None,
        Some(not_system_account),
        false,
    );
    rule(
        &format!(r"\bgroup[ ]+'{NAME}'[ ]+owned[ ]+by[ ]+'(?P<v>{NAME})'"),
        C::Username,
        &["v"],
        None,
        Some(not_system_account),
        false,
    );
    rule(
        &format!(r"\buser[ ]+'(?P<v>{NAME})'[ ]+\(login[ ]+'{NAME}'[ ]+on[ ]+[^)]{{1,40}}\)[ ]+switched"),
        C::Username,
        &["v"],
        None,
        Some(not_system_account),
        false,
    );
    rule(
        &format!(r"\buser[ ]+'{NAME}'[ ]+\(login[ ]+'(?P<v>{NAME})'[ ]+on[ ]+[^)]{{1,40}}\)[ ]+switched"),
        C::Username,
        &["v"],
        None,
        Some(not_system_account),
        false,
    );
    rule(
        &format!(r"\bHome[ ]+(?P<v>{NAME})[ ]+is[ ]+now[ ]+(?:active|inactive|locked|unlocked)"),
        C::Username,
        &["v"],
        None,
        Some(not_system_account),
        false,
    );
    rule(
        &format!(r#"\bQueued[ ]+on[ ]+"[^"\r\n]{{1,80}}"[ ]+by[ ]+"(?P<v>{NAME})""#),
        C::Username,
        &["v"],
        None,
        Some(not_system_account),
        false,
    );
    // gpasswd `user bobby added by root to group wheel`, postfix `sasl_username=bobby`, auditd `AUID="bobby"`,
    // sshd VERBOSE `Starting session: shell on pts/0 for bobby from 203.0.113.9 port 4000`.
    rule(
        &format!(r"\buser[ ]+(?P<v>{NAME})[ ]+(?:added|removed)[ ]+(?:by|from)[ ]"),
        C::Username,
        &["v"],
        None,
        Some(not_system_account),
        false,
    );
    rule(
        &format!(r#"\b(?:sasl_username=|(?:AUID|UID|EUID|SUID|FSUID|OUID)=")(?P<v>{NAME})"#),
        C::Username,
        &["v"],
        None,
        Some(not_system_account),
        false,
    );
    rule(
        &format!(r"\bStarting[ ]+session:[ ]+[^\r\n]{{1,80}}?[ ]+for[ ]+(?P<v>{NAME})[ ]+from[ ]"),
        C::Username,
        &["v"],
        None,
        Some(not_system_account),
        false,
    );
    // Per-account spool files: `/var/spool/cron/bobby`, `/var/spool/cron/crontabs/bobby`, `/var/mail/bobby`.
    rule(
        &format!(r"/var/(?:spool/cron(?:/crontabs)?|spool/mail|mail)/(?P<v>{NAME})"),
        C::Username,
        &["v"],
        None,
        Some(not_system_account),
        false,
    );
    rule(
        &format!(r"(?i)/etc/(?:passwd|shadow|group|gshadow):[ ]+name=(?P<v>{NAME})"),
        C::Username,
        &["v"],
        None,
        Some(not_system_account),
        false,
    );
    rule(
        &format!(r"(?i)\battempts[ ]+exceeded[ ]+for[ ]+(?:invalid[ ]+user[ ]+)?(?P<v>{NAME})"),
        C::Username,
        &["v"],
        None,
        Some(plausible_account_word),
        false,
    );
    rule(
        &format!(r"(?i)\bpassword[ ]+for[ ]+\[(?P<v>{NAME})\]"),
        C::Username,
        &["v"],
        None,
        Some(not_system_account),
        false,
    );
    rule(
        &format!(r"(?i)\baccount[ ]+(?P<v>{NAME})[ ]+has[ ]+expired"),
        C::Username,
        &["v"],
        None,
        Some(plausible_account_word),
        false,
    );
    rule(
        &format!(r#"(?i)\bacct=(?:"(?P<v1>[^"\r\n]{{1,64}})"|(?P<v2>{NAME}))"#),
        C::Username,
        &["v1", "v2"],
        None,
        Some(not_system_account),
        false,
    );
    rule(
        &format!(r"\(to[ ]+(?P<v>{NAME})\)[ ]+{NAME}[ ]+on[ ]"),
        C::Username,
        &["v"],
        None,
        Some(not_system_account),
        false,
    );
    rule(
        &format!(r"(?i)\bpassword[ ]+(?:changed|expired|unchanged)[ ]+for[ ]+(?P<v>{NAME})"),
        C::Username,
        &["v"],
        None,
        Some(not_system_account),
        false,
    );
    rule(
        &format!(r"(?i)\bnew[ ]+(?:user|group):[ ]+name=(?P<v>{NAME})"),
        C::Username,
        &["v"],
        None,
        Some(not_system_account),
        false,
    );
    rule(
        &format!(r#"(?i)\bgkr-pam:[^\r\n]{{0,160}}?\b(?:for|user)[ ]+['"]?(?P<v>{NAME})"#),
        C::Username,
        &["v"],
        None,
        Some(plausible_account_word),
        false,
    );
    rule(
        &format!(
            r"(?i)\b(?:accepted|failed)[ ]+(?:password|publickey|keyboard-interactive/pam|none)[ ]+for[ ]+(?:invalid[ ]+user[ ]+)?(?P<v>{NAME})"
        ),
        C::Username,
        &["v"],
        None,
        Some(not_system_account),
        false,
    );
    rule(
        r"\b(?:u|e|s|fs)?[ug]id=\d+\((?P<v>[^)\s]{1,64})\)",
        C::Username,
        &["v"],
        None,
        Some(not_system_account),
        false,
    );
    // sudo's log line is `<user> : TTY=pts/0 ; PWD=/srv ; USER=root ; COMMAND=...` (the journal message has no
    // `sudo:` prefix; syslog text does), and the failure variants put a reason between the user and `TTY=`.
    rule(
        &format!(
            r"(?m)(?:^|\bsudo(?:\[[0-9]+\])?:)[ \t]*(?P<v>{NAME})[ \t]+:[ \t][^\r\n]{{0,200}}?\b(?:TTY|PWD|USER|COMMAND)="
        ),
        C::Username,
        &["v"],
        None,
        Some(not_system_account),
        false,
    );
    // PAM: `session opened for user root(uid=0) by bobby(uid=1000)`; polkit: `authenticated as unix-user:bobby`;
    // su: `(to root) bobby on pts/0`; login: `ROOT LOGIN ON tty1 BY bobby`.
    rule(
        &format!(r"\bby[ ]+(?P<v>{NAME})\((?:uid|euid)=[0-9]+\)"),
        C::Username,
        &["v"],
        None,
        Some(not_system_account),
        false,
    );
    rule(&format!(r"\bunix-user:(?P<v>{NAME})\b"), C::Username, &["v"], None, Some(not_system_account), false);
    rule(
        &format!(r"\(to[ ]+{NAME}\)[ ]+(?P<v>{NAME})[ ]+on[ ]"),
        C::Username,
        &["v"],
        None,
        Some(not_system_account),
        false,
    );
    rule(
        &format!(r"(?i)\blogin[ ]+on[ ]+[^\s]+[ ]+by[ ]+(?P<v>{NAME})"),
        C::Username,
        &["v"],
        None,
        Some(not_system_account),
        false,
    );

    // ---- hostnames ----
    rule(
        &format!(
            r#"(?i)\b(?:static[ _]hostname|transient[ _]hostname|pretty[ _]hostname|hostname|host[ _]name|nodename)["']?[ \t]*[:=][ \t]*(?:"(?P<v1>{DQ})"|(?P<v3>[A-Za-z0-9](?:[A-Za-z0-9._-]*[A-Za-z0-9])?))"#
        ),
        C::Hostname,
        &["v1", "v3"],
        None,
        None,
        false,
    );
    rule(
        r"(?m)^[A-Z][a-z]{2}[ ]+[0-9]{1,2}[ ][0-9]{2}:[0-9]{2}:[0-9]{2}[ ]+(?P<v>[A-Za-z0-9][A-Za-z0-9._-]*)[ ]",
        C::Hostname,
        &["v"],
        None,
        None,
        false,
    );
    rule(
        r"(?m)^[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}:[0-9]{2}:[0-9]{2}(?:\.[0-9]+)?(?:Z|[+-][0-9]{2}:?[0-9]{2})[ ]+(?P<v>[A-Za-z0-9][A-Za-z0-9._-]*)[ ]",
        C::Hostname,
        &["v"],
        None,
        None,
        false,
    );

    Patterns { rules, ipv4: build(r"\b[0-9]{1,3}(?:\.[0-9]{1,3}){3}\b"), ipv6_run: build(r"[0-9A-Fa-f:.]{2,}") }
});

/// How a literal must be set off from the text around it.
#[derive(Debug, Clone, Copy)]
enum Edge {
    /// Regex word boundary semantics: a literal that starts (ends) with a letter, digit or `_` must not touch
    /// one. Hostnames and user names.
    Word,
    /// Only letters and digits glue a token together: `_` and `-` are separators. Serial numbers and Wi-Fi
    /// names, which appear inside `Samsung_SSD_970_S4EWNX0M999999` and `dev-disk-by-id-ata-<model>_<serial>`.
    Alnum,
}

/// Longest literal that is compiled (a longer value is not an identifier, it is text).
const MAX_LITERAL_CHARS: usize = 256;
/// A literal this long is specific enough to be matched inside any larger token (a glued
/// `...1TBS4EWNX0M999999` still names the drive).
const FREE_LITERAL_CHARS: usize = 8;

/// A set of literals compiled to one regex plus the edge rule.
#[derive(Debug)]
struct LiteralSet {
    re: Regex,
    edge: Edge,
    /// Literals with at least this many characters ignore the edge rule (`usize::MAX`: never).
    free_from: usize,
}

impl LiteralSet {
    fn accepts(&self, text: &str, s: usize, e: usize) -> bool {
        let matched = &text[s..e];
        if matched.chars().count() >= self.free_from {
            return true;
        }
        let glued = |c: char| match self.edge {
            Edge::Word => c.is_alphanumeric() || c == '_',
            Edge::Alnum => c.is_alphanumeric(),
        };
        let left_ok = !matched.chars().next().is_some_and(glued) || !text[..s].chars().next_back().is_some_and(glued);
        let right_ok = !matched.chars().next_back().is_some_and(glued) || !text[e..].chars().next().is_some_and(glued);
        left_ok && right_ok
    }

    /// Every accepted match. A rejected match is skipped by one character, so a valid match that overlaps it is
    /// still found; the cost stays linear (each step moves forward and a match is at most
    /// [`MAX_LITERAL_CHARS`] long).
    fn find_all(&self, text: &str, out: &mut Vec<(usize, usize)>) {
        let mut pos = 0;
        while pos < text.len() {
            let Some(m) = self.re.find_at(text, pos) else { break };
            if self.accepts(text, m.start(), m.end()) {
                out.push((m.start(), m.end()));
                pos = m.end().max(pos + 1);
            } else {
                pos = m.start() + text[m.start()..].chars().next().map_or(1, char::len_utf8);
            }
        }
    }
}

/// Machine-specific literal matchers built from a [`RedactionContext`].
#[derive(Debug, Default)]
struct Literals {
    /// What the matchers were built from (grows with [`Redactor::extend_context`]).
    ctx: RedactionContext,
    hostnames: Option<LiteralSet>,
    usernames: Option<LiteralSet>,
    homes: Option<LiteralSet>,
    serials: Option<LiteralSet>,
    ssids: Option<LiteralSet>,
    /// The same values as they appear inside identifiers (metric ids, finding ids, file names, unit names):
    /// lowercased, with every run of non-alphanumerics folded to `_` or `-` (or written as a systemd escape).
    folded: Vec<(RedactionCategory, LiteralSet)>,
}

/// What may stand between the parts of a value that an identifier folded: any run of punctuation, or a systemd
/// `\x2d`/`\x2f` escape (whose letters survive a fold as `x2d`).
const FOLD_SEP: &str = r"(?:[^A-Za-z0-9]*x2[df][^A-Za-z0-9]*|[^A-Za-z0-9]+)";

/// A matcher for the folded forms of `values`: the alphanumeric parts of each value, in order, with any
/// separator between them, case-insensitively and set off by non-alphanumerics (see [`Edge::Alnum`]).
fn folded_regex(values: &[String], min_len: usize, reject: &[&str], free_from: usize) -> Option<LiteralSet> {
    let mut alts: Vec<(usize, String)> = Vec::new();
    let mut seen: Vec<String> = Vec::new();
    for v in values {
        let t = v.trim();
        let lower = t.to_lowercase();
        let parts: Vec<&str> = t.split(|c: char| !c.is_alphanumeric()).filter(|p| !p.is_empty()).collect();
        let alnum: usize = parts.iter().map(|p| p.chars().count()).sum();
        if parts.is_empty()
            || alnum < min_len
            || t.chars().count() > MAX_LITERAL_CHARS
            || t.contains('\0')
            || reject.contains(&lower.as_str())
        {
            continue;
        }
        let key = parts.join("\u{1}").to_lowercase();
        if seen.contains(&key) {
            continue;
        }
        seen.push(key);
        alts.push((alnum, parts.iter().map(|p| regex::escape(p)).collect::<Vec<_>>().join(FOLD_SEP)));
        if alts.len() >= MAX_LITERALS {
            break;
        }
    }
    if alts.is_empty() {
        return None;
    }
    alts.sort_by_key(|a| Reverse(a.0));
    let pat: Vec<String> = alts.into_iter().map(|a| a.1).collect();
    let re = RegexBuilder::new(&pat.join("|")).case_insensitive(true).size_limit(32 * 1024 * 1024).build().ok()?;
    Some(LiteralSet { re, edge: Edge::Alnum, free_from })
}

fn literal_regex(
    values: &[String],
    min_len: usize,
    ignore_case: bool,
    junk: &[&str],
    reject: &[&str],
    edge: Edge,
    free_from: usize,
) -> Option<LiteralSet> {
    let mut seen: Vec<&str> = Vec::new();
    for v in values {
        let t = v.trim();
        let lower = t.to_lowercase();
        let chars = t.chars().count();
        if chars < min_len
            || chars > MAX_LITERAL_CHARS
            || t.contains('\0')
            || junk.contains(&lower.as_str())
            || reject.contains(&lower.as_str())
            || seen.contains(&t)
        {
            continue;
        }
        seen.push(t);
        if seen.len() >= MAX_LITERALS {
            break;
        }
    }
    if seen.is_empty() {
        return None;
    }
    // Longest first so a longer literal wins over its own prefix.
    seen.sort_by_key(|s| Reverse(s.len()));
    let alts: Vec<String> = seen.iter().map(|s| regex::escape(s)).collect();
    let re =
        RegexBuilder::new(&alts.join("|")).case_insensitive(ignore_case).size_limit(32 * 1024 * 1024).build().ok()?;
    Some(LiteralSet { re, edge, free_from })
}

/// Default hostnames shared by whole distributions or devices: as plain words they would wreck ordinary text
/// ("Fedora Linux 41") while identifying nobody. (`hostname=`/`Static hostname:` patterns still catch them.)
const GENERIC_HOSTNAMES: [&str; 17] = [
    "localhost",
    "localhost.localdomain",
    "localdomain",
    "fedora",
    "ubuntu",
    "debian",
    "arch",
    "archlinux",
    "linux",
    "opensuse",
    "nixos",
    "manjaro",
    "steamdeck",
    "raspberrypi",
    "host",
    "server",
    "workstation",
];
/// Account names that are the same on millions of machines (or ordinary English words).
const GENERIC_USERNAMES: [&str; 14] = [
    "root", "nobody", "user", "deck", "admin", "steam", "guest", "test", "default", "daemon", "pi", "ubuntu", "fedora",
    "debian",
];

impl Literals {
    fn new(ctx: &RedactionContext) -> Self {
        let word = Edge::Word;
        Self {
            ctx: ctx.clone(),
            hostnames: literal_regex(&ctx.hostnames, 3, true, &[], &GENERIC_HOSTNAMES, word, usize::MAX),
            usernames: literal_regex(&ctx.usernames, 3, false, &[], &GENERIC_USERNAMES, word, usize::MAX),
            homes: literal_regex(&ctx.home_dirs, 4, false, &[], &["/", "/root", "/home", "/tmp"], word, usize::MAX),
            serials: literal_regex(&ctx.serials, 4, true, &DMI_JUNK, &[], Edge::Alnum, FREE_LITERAL_CHARS),
            ssids: literal_regex(&ctx.ssids, 2, false, &[], &[], Edge::Alnum, usize::MAX),
            folded: [
                (RedactionCategory::Hostname, folded_regex(&ctx.hostnames, 3, &GENERIC_HOSTNAMES, usize::MAX)),
                (RedactionCategory::Username, folded_regex(&ctx.usernames, 3, &GENERIC_USERNAMES, usize::MAX)),
                (
                    RedactionCategory::HomePath,
                    folded_regex(&ctx.home_dirs, 4, &["/", "/root", "/home", "/tmp"], usize::MAX),
                ),
                (RedactionCategory::SerialNumber, folded_regex(&ctx.serials, 4, &DMI_JUNK, FREE_LITERAL_CHARS)),
                (RedactionCategory::Ssid, folded_regex(&ctx.ssids, 2, &[], usize::MAX)),
            ]
            .into_iter()
            .filter_map(|(cat, set)| set.map(|s| (cat, s)))
            .collect(),
        }
    }
}

/// Redacts untrusted text. Thread-safe: share one instance (for example behind an `Arc`) for an export.
#[derive(Debug)]
pub struct Redactor {
    literals: RwLock<Literals>,
    ip_policy: IpPolicy,
    /// The categories replaced; `None` = all of them.
    only: Option<&'static [RedactionCategory]>,
    state: Mutex<State>,
}

impl Default for Redactor {
    fn default() -> Self {
        Self::new()
    }
}

impl Redactor {
    /// A redactor using patterns only (no machine-specific literals).
    #[must_use]
    pub fn new() -> Self {
        Self::with_context(&RedactionContext::new())
    }

    /// A redactor that also removes the literal values in `ctx` wherever they appear.
    #[must_use]
    pub fn with_context(ctx: &RedactionContext) -> Self {
        Self {
            literals: RwLock::new(Literals::new(ctx)),
            ip_policy: IpPolicy::MaskAll,
            only: None,
            state: Mutex::new(State::default()),
        }
    }

    /// Sets the IP policy (builder style).
    #[must_use]
    pub fn with_ip_policy(mut self, p: IpPolicy) -> Self {
        self.ip_policy = p;
        self
    }

    /// Replaces values of `categories` only and leaves every other value as it is, including in JSON keys and
    /// in values that a key names (builder style).
    #[must_use]
    pub fn with_only(mut self, categories: &'static [RedactionCategory]) -> Self {
        self.only = Some(categories);
        self
    }

    fn hides(&self, category: RedactionCategory) -> bool {
        self.only.is_none_or(|o| o.contains(&category))
    }

    /// Replacement counts so far.
    #[must_use]
    pub fn counts(&self) -> RedactionCounts {
        let s = self.state.lock();
        RedactionCounts { occurrences: s.occurrences.clone(), unique: s.unique.clone() }
    }

    /// Redacts `text`. Returns the input unchanged (borrowed) when nothing matched.
    ///
    /// Identifiers inside the text are covered as well: a metric id written by an earlier build whose segment was
    /// built from a mount point, an interface or a device name is rewritten to its opaque form
    /// ([`MetricId::rewrite_legacy`]), and the machine's own names are found in the folded spelling an
    /// identifier gives them (`run_media_<user>_games`, `home-<user>`, a lowercased SSID, an underscored UUID).
    #[must_use]
    pub fn redact<'a>(&self, text: &'a str) -> Cow<'a, str> {
        // Metric ids built from names by earlier builds are identifiers, not secrets.
        if self.only.is_some() {
            return self.redact_core(text);
        }
        match rewrite_legacy_ids(text) {
            Cow::Borrowed(_) => self.redact_core(text),
            Cow::Owned(rewritten) => Cow::Owned(self.redact_core(&rewritten).into_owned()),
        }
    }

    /// Redacts one identifier (a metric id, a finding id, a key): [`Redactor::redact`], and an id of a family
    /// that earlier builds derived from names (`fs.`, `net.`, `disk.`, `hwmon.`) is made opaque whatever its
    /// last segment is. The same id always yields the same text, so a client can hand it back and the server can
    /// find the stored id again by redacting the candidates.
    #[must_use]
    pub fn redact_id(&self, id: &str) -> String {
        let base = MetricId::rewrite_legacy(id);
        self.redact(base.as_deref().unwrap_or(id)).into_owned()
    }

    fn redact_core<'a>(&self, text: &'a str) -> Cow<'a, str> {
        if text.is_empty() {
            return Cow::Borrowed(text);
        }
        let mut cands = self.collect(text);
        // A Wi-Fi name that a log phrase just gave away is also redacted where it stands bare, in this text.
        if self.learn_from_candidates(text, &cands) {
            cands = self.collect(text);
        }
        // Text that is already a placeholder (a second pass over redacted output) is left alone.
        cands.retain(|c| self.hides(c.cat) && !is_placeholder(&text[c.start..c.end]));
        if cands.is_empty() {
            return Cow::Borrowed(text);
        }
        cands.sort_by_key(|c| (c.start, Reverse(c.end), c.cat.priority()));

        // Merge overlapping candidates into groups; each group becomes one replacement.
        struct Group {
            start: usize,
            end: usize,
            best: usize,
            n: usize,
        }
        let mut groups: Vec<Group> = Vec::new();
        for (i, c) in cands.iter().enumerate() {
            match groups.last_mut() {
                Some(g) if c.start < g.end => {
                    // A candidate fully inside the winner and of the same category (an IPv4 inside an
                    // IPv4-mapped IPv6 run) adds nothing: the outer one decides the replacement.
                    let contained_twin = c.end <= g.end && c.cat == cands[g.best].cat;
                    g.end = g.end.max(c.end);
                    if !contained_twin {
                        if c.cat.priority() < cands[g.best].cat.priority() {
                            g.best = i;
                        }
                        g.n += 1;
                    }
                }
                _ => groups.push(Group { start: c.start, end: c.end, best: i, n: 1 }),
            }
        }

        let mut out = String::with_capacity(text.len());
        let mut cursor = 0;
        let mut state = self.state.lock();
        for g in &groups {
            let best = &cands[g.best];
            let region = &text[g.start..g.end];
            let (tag, key): (String, String) = if g.n == 1 && best.ip.is_some() {
                let Some(ip) = best.ip else { continue };
                match self.ip_class(ip) {
                    IpClass::Keep => continue,
                    IpClass::Mask(tag) => (tag.to_string(), ip.to_string()),
                }
            } else {
                (best.cat.tag().to_string(), normalize(best.cat, region))
            };
            out.push_str(&text[cursor..g.start]);
            out.push_str(&state.placeholder(best.cat, &tag, key));
            cursor = g.end;
        }
        out.push_str(&text[cursor..]);
        if cursor == 0 && out.len() == text.len() && out == text {
            return Cow::Borrowed(text);
        }
        Cow::Owned(out)
    }

    /// Adds literals to this redactor from now on. Placeholders already issued keep their meaning, and a value
    /// that a pattern had already replaced keeps its placeholder when the same value is later found as a literal
    /// (the placeholder key is the value). Returns `true` if anything new was added.
    ///
    /// Values are bounded: at most [`MAX_LITERALS`] per list are compiled.
    pub fn extend_context(&self, add: &RedactionContext) -> bool {
        fn merge(dst: &mut Vec<String>, src: &[String]) -> bool {
            let mut grew = false;
            for v in src {
                let t = v.trim();
                if t.is_empty() || dst.len() >= MAX_LITERALS * 2 || dst.iter().any(|d| d.trim() == t) {
                    continue;
                }
                dst.push(t.to_string());
                grew = true;
            }
            grew
        }
        let mut lit = self.literals.write();
        let mut ctx = std::mem::take(&mut lit.ctx);
        let mut grew = false;
        grew |= merge(&mut ctx.hostnames, &add.hostnames);
        grew |= merge(&mut ctx.usernames, &add.usernames);
        grew |= merge(&mut ctx.home_dirs, &add.home_dirs);
        grew |= merge(&mut ctx.serials, &add.serials);
        grew |= merge(&mut ctx.ssids, &add.ssids);
        if grew {
            *lit = Literals::new(&ctx);
        } else {
            lit.ctx = ctx;
        }
        grew
    }

    /// Every literal this redactor knows (the construction context plus what was added later or learned).
    #[must_use]
    pub fn context(&self) -> RedactionContext {
        self.literals.read().ctx.clone()
    }

    /// Wi-Fi names in the Ssid candidates of `text` become literals. `true` if one was new.
    fn learn_from_candidates(&self, text: &str, cands: &[Cand]) -> bool {
        let mut add = RedactionContext::new();
        for c in cands.iter().filter(|c| c.cat == RedactionCategory::Ssid) {
            let name = unescape_systemd(&text[c.start..c.end]);
            if learnable_ssid(&name) {
                add.ssids.push(name.into_owned());
            }
        }
        !add.ssids.is_empty() && self.extend_context(&add)
    }

    /// Reads Wi-Fi names out of `text` (`connection 'Name'`, `SSID="Name"`, ...) so that the same name is
    /// redacted wherever else it appears, in this and in every later text. Nothing is replaced.
    pub fn learn_text(&self, text: &str) {
        if text.len() < 6 {
            return;
        }
        let mut cands = Vec::new();
        self.pattern_candidates(text, Some(RedactionCategory::Ssid), &mut cands);
        self.learn_from_candidates(text, &cands);
        if let Some((decoded, _)) = decode_systemd(text) {
            let mut cands = Vec::new();
            self.pattern_candidates(&decoded, Some(RedactionCategory::Ssid), &mut cands);
            self.learn_from_candidates(&decoded, &cands);
        }
    }

    /// [`Redactor::learn_text`] for every string (and object key) of a JSON tree.
    pub fn learn_json(&self, v: &serde_json::Value) {
        self.learn_json_depth(v, 0);
    }

    fn learn_json_depth(&self, v: &serde_json::Value, depth: usize) {
        use serde_json::Value;
        if depth > MAX_JSON_DEPTH {
            return;
        }
        match v {
            Value::String(s) => self.learn_text(s),
            Value::Array(a) => a.iter().for_each(|x| self.learn_json_depth(x, depth + 1)),
            Value::Object(o) => {
                for (k, x) in o {
                    self.learn_text(k);
                    self.learn_json_depth(x, depth + 1);
                }
            }
            _ => {}
        }
    }

    /// A value that a JSON key says is a serial number or a Wi-Fi name is a literal from now on.
    fn learn_forced(&self, cat: RedactionCategory, value: &str) {
        let mut add = RedactionContext::new();
        match cat {
            RedactionCategory::Ssid if learnable_ssid(value) => add.ssids.push(value.to_string()),
            RedactionCategory::SerialNumber if learnable_serial(value) => add.serials.push(value.to_string()),
            _ => return,
        }
        self.extend_context(&add);
    }

    /// Redacts a JSON document, keeping its shape.
    ///
    /// * **Keys give context.** A key that names a secret (`password`, `api_key`, `accessToken`, ...), a serial
    ///   number, hostname, SSID, user name or email makes the *entire value* under it (nested objects and arrays
    ///   included) a placeholder of that category, because `"password": "hunter2"` has lost the word the text
    ///   rules need. Under secret and serial keys numbers are redacted as well; booleans and `null` are kept.
    ///   Keys are matched as whole words, so `max_tokens`, `users` and `user_time` are not sensitive.
    /// * **Keys are data.** Every object key also goes through [`Redactor::redact`] (MAC, IP, serial, home path,
    ///   ... as keys of an inventory map), and keys below a sensitive key are replaced outright.
    /// * **Collisions.** Two keys that redact to the same text (the same MAC in two spellings) are merged: when
    ///   both values are objects they are merged recursively, otherwise the values are collected into an array
    ///   (in key order). No value is dropped.
    /// * Nesting deeper than 128 levels is replaced by a `"<truncated>"` marker rather than recursed into.
    #[must_use]
    pub fn redact_json(&self, v: &serde_json::Value) -> serde_json::Value {
        // Names that a log line gives away are known before any string is replaced, whatever its position.
        self.learn_json(v);
        self.redact_json_depth(v, 0, None)
    }

    fn redact_json_depth(
        &self,
        v: &serde_json::Value,
        depth: usize,
        forced: Option<RedactionCategory>,
    ) -> serde_json::Value {
        use serde_json::Value;
        if depth > MAX_JSON_DEPTH {
            return Value::String("<truncated>".into());
        }
        match v {
            Value::String(s) => match forced {
                Some(cat) => {
                    self.learn_forced(cat, s);
                    Value::String(self.force(cat, s))
                }
                None => Value::String(self.redact(s).into_owned()),
            },
            Value::Number(n) => match forced {
                Some(cat @ (RedactionCategory::Secret | RedactionCategory::SerialNumber)) => {
                    Value::String(self.force(cat, &n.to_string()))
                }
                _ => v.clone(),
            },
            Value::Array(a) => Value::Array(a.iter().map(|x| self.redact_json_depth(x, depth + 1, forced)).collect()),
            Value::Object(o) => {
                let mut out = serde_json::Map::new();
                let mut collected = HashSet::new();
                for (k, x) in o {
                    let cat = forced.or_else(|| classify_json_key(k).filter(|c| self.hides(*c)));
                    let key = match forced {
                        Some(f) => self.force(f, k),
                        None => self.redact(k).into_owned(),
                    };
                    insert_merging(&mut out, &mut collected, key, self.redact_json_depth(x, depth + 1, cat));
                }
                Value::Object(out)
            }
            Value::Null | Value::Bool(_) => v.clone(),
        }
    }

    /// The old or new value of an inventory change at `path` (`bios.serial_number`,
    /// `network.interfaces[eth0].ssid`), redacted with the field names on the path as context: a value below a
    /// key that names a secret, a serial number, a host name, an SSID, a user or an e-mail address is replaced
    /// as a whole, exactly as [`Redactor::redact_json`] treats a snapshot. A path without field names falls back
    /// to plain text redaction.
    #[must_use]
    pub fn redact_value_at_path(&self, path: &str, value: &str) -> String {
        let names = path_field_names(path);
        if names.is_empty() || value.starts_with("<unavailable") {
            return self.redact(value).into_owned();
        }
        let mut v = serde_json::Value::String(value.to_string());
        for n in names.iter().rev() {
            let mut m = serde_json::Map::new();
            m.insert(n.clone(), v);
            v = serde_json::Value::Object(m);
        }
        let mut v = self.redact_json(&v);
        for _ in &names {
            v = match v {
                serde_json::Value::Object(o) => o.into_iter().next().map_or(serde_json::Value::Null, |(_, x)| x),
                other => other,
            };
        }
        match v {
            serde_json::Value::String(s) => s,
            _ => String::new(),
        }
    }

    /// `true` when a field name on the inventory change `path` marks its value as identifying (a secret, a
    /// serial number, a host name, an SSID, a user, an e-mail address): such a value must not be put into
    /// running text, where no rule could recognise it again.
    #[must_use]
    pub fn is_sensitive_path(path: &str) -> bool {
        path_field_names(path).iter().any(|n| classify_json_key(n).is_some())
    }

    /// The location of an inventory change with identifying text replaced. List keys are derived from field
    /// values by the inventory diff (a drive is keyed by `Model SERIAL`), and the key context a text pass would
    /// need is gone by then, so the serial in a `drives[...]` key is replaced explicitly.
    #[must_use]
    pub fn redact_change_path(&self, path: &str) -> String {
        let red = self.redact(path).into_owned();
        let mut out = String::with_capacity(red.len());
        let mut plain = String::new();
        let mut chars = red.chars();
        while let Some(c) = chars.next() {
            if c != '[' {
                out.push(c);
                plain.push(c);
                continue;
            }
            let (mut depth, mut key) = (1_u32, String::new());
            for k in chars.by_ref() {
                match k {
                    '[' => depth += 1,
                    ']' => {
                        depth -= 1;
                        if depth == 0 {
                            break;
                        }
                    }
                    _ => {}
                }
                key.push(k);
            }
            out.push('[');
            match (plain == "drives", key.rsplit_once(' ')) {
                (true, Some((model, tail))) => {
                    let (serial, suffix) =
                        tail.split_once('#').map_or((tail, String::new()), |(a, b)| (a, format!("#{b}")));
                    let ph = if is_placeholder(serial) {
                        serial.to_string()
                    } else {
                        self.force(RedactionCategory::SerialNumber, serial)
                    };
                    out.push_str(&format!("{model} {ph}{suffix}"));
                }
                _ => out.push_str(&key),
            }
            out.push(']');
        }
        out
    }

    /// Replaces a whole value known (from its key) to be of category `cat`. Empty text stays empty (there is
    /// nothing to hide) and this module's own placeholders are not wrapped twice.
    fn force(&self, cat: RedactionCategory, value: &str) -> String {
        if !self.hides(cat) || value.is_empty() || is_placeholder(value) {
            return value.to_string();
        }
        self.state.lock().placeholder(cat, cat.tag(), normalize(cat, value))
    }

    /// Runs the pattern rules (all of them, or only those of category `only`).
    fn pattern_candidates(&self, text: &str, only: Option<RedactionCategory>, out: &mut Vec<Cand>) {
        for rule in &PATTERNS.rules {
            if only.is_some_and(|c| c != rule.cat) {
                continue;
            }
            let keep = |s: usize, e: usize| rule.guard.is_none_or(|g| g(text, s, e));
            let keep_value = |s: usize, e: usize| rule.vguard.is_none_or(|g| g(&text[s..e]));
            let mut push = |start: usize, end: usize| {
                if end > start && keep_value(start, end) {
                    out.push(Cand { start, end, cat: rule.cat, ip: None, soft: rule.soft });
                }
            };
            if rule.groups.is_empty() {
                for m in rule.re.find_iter(text) {
                    if keep(m.start(), m.end()) {
                        push(m.start(), m.end());
                    }
                }
            } else {
                for caps in rule.re.captures_iter(text) {
                    let whole = caps.get(0).map_or((0, 0), |w| (w.start(), w.end()));
                    if let Some(m) = rule.groups.iter().find_map(|g| caps.name(g))
                        && keep(whole.0, whole.1)
                    {
                        push(m.start(), m.end());
                    }
                }
            }
        }
    }

    /// Candidates in `text` and, when it holds systemd `\xNN` escapes (`dev-disk-by\x2duuid-...`), in the
    /// unescaped text as well, mapped back to spans of the original.
    fn collect(&self, text: &str) -> Vec<Cand> {
        let mut out = self.collect_plain(text);
        if let Some((decoded, map)) = decode_systemd(text) {
            for c in self.collect_plain(&decoded) {
                let (start, end) = (map[c.start], map[c.end]);
                if end > start {
                    out.push(Cand { start, end, ..c });
                }
            }
        }
        out
    }

    fn collect_plain(&self, text: &str) -> Vec<Cand> {
        use RedactionCategory as C;
        let mut out: Vec<Cand> = Vec::new();
        self.pattern_candidates(text, None, &mut out);
        let push = |out: &mut Vec<Cand>, start: usize, end: usize, cat: C, ip: Option<IpAddr>| {
            if end > start {
                out.push(Cand { start, end, cat, ip, soft: false });
            }
        };

        // IPv4
        for m in PATTERNS.ipv4.find_iter(text) {
            let b = text.as_bytes();
            let digit = |i: usize| b.get(i).is_some_and(u8::is_ascii_digit);
            // Dotted numbers with more than four parts (versions) are not addresses.
            let dotted_before = m.start() >= 2 && b[m.start() - 1] == b'.' && digit(m.start() - 2);
            let dotted_after = b.get(m.end()) == Some(&b'.') && digit(m.end() + 1);
            if dotted_before || dotted_after {
                continue;
            }
            // "Firmware version 1.0.0.5", "mesa 24.2.8.1": the word before says it is a version.
            if VERSION_WORDS.contains(&prev_word(text, m.start()).as_str()) {
                continue;
            }
            if let Ok(ip) = Ipv4Addr::from_str(m.as_str()) {
                push(&mut out, m.start(), m.end(), C::IpAddress, Some(IpAddr::V4(ip)));
            } else if let Some(ip) = parse_v4_lenient(m.as_str()) {
                // Leading zeros (010.001.1.1) are rejected by std but still identify a host.
                push(&mut out, m.start(), m.end(), C::IpAddress, Some(IpAddr::V4(ip)));
            }
        }

        // IPv6: maximal runs of [0-9A-Fa-f:.], validated by the standard parser.
        for m in PATTERNS.ipv6_run.find_iter(text) {
            let mut run = m.as_str();
            if run.len() > MAX_IPV6_RUN || run.bytes().filter(|c| *c == b':').count() < 2 {
                continue;
            }
            let prev_word = text[..m.start()].chars().next_back().is_some_and(|c| c.is_alphanumeric() || c == '_');
            let mut next_word = text[m.end()..].chars().next().is_some_and(|c| c.is_alphanumeric() || c == '_');
            // A full stop that joins the address to a unit suffix (`x@2001:db8::77.service`) ends the address.
            if next_word && run.ends_with('.') {
                run = &run[..run.len() - 1];
                next_word = false;
            }
            if next_word {
                continue;
            }
            let bytes = run.as_bytes();
            // Where the address may start: the run itself, and just after a label glued on by one colon
            // ("addr:2001:db8::1", "src:2001:db8::5" where the `c` of `src` is a hex digit).
            let mut starts = Vec::with_capacity(2);
            if !prev_word {
                starts.push(0);
            }
            if let Some(i) = run.find(':').filter(|i| bytes.get(i + 1) != Some(&b':')) {
                starts.push(i + 1);
            }
            let parsed = starts.into_iter().find_map(|start| {
                let (mut s, mut e) = (start, run.len());
                loop {
                    if let Ok(ip) = Ipv6Addr::from_str(&run[s..e]) {
                        break Some((s, e, ip));
                    }
                    // Peel sentence punctuation that the run swallowed ("addr 2001:db8::1: refused").
                    if e > s && matches!(bytes[e - 1], b'.' | b':') {
                        e -= 1;
                    } else if s < e && (bytes[s] == b'.' || (bytes[s] == b':' && bytes.get(s + 1) != Some(&b':'))) {
                        s += 1;
                    } else {
                        // `address:port` without brackets (a socket-activated unit instance, a log line): drop trailing
                        // groups until the rest is an address.
                        let mut cut = e;
                        let mut found = None;
                        while let Some(i) = run[s..cut].rfind(':') {
                            if s + i <= s {
                                break;
                            }
                            let tail = &run[s + i + 1..cut];
                            cut = s + i;
                            // Only a decimal port may be dropped, and what is left must look like an address.
                            if tail.is_empty() || tail.len() > 5 || !tail.bytes().all(|b| b.is_ascii_digit()) {
                                break;
                            }
                            if run[s..cut].bytes().filter(|c| *c == b':').count() < 2 {
                                break;
                            }
                            if let Ok(ip) = Ipv6Addr::from_str(&run[s..cut]) {
                                found = Some((s, cut, ip));
                                break;
                            }
                        }
                        break found;
                    }
                }
            });
            if let Some((s, e, ip)) = parsed {
                push(&mut out, m.start() + s, m.start() + e, C::IpAddress, Some(IpAddr::V6(ip)));
            }
        }

        // Machine-specific literals
        let mut literal_spans: Vec<(usize, usize, C)> = Vec::new();
        {
            let lit = self.literals.read();
            for (set, cat) in [
                (&lit.hostnames, C::Hostname),
                (&lit.usernames, C::Username),
                (&lit.homes, C::HomePath),
                (&lit.serials, C::SerialNumber),
                (&lit.ssids, C::Ssid),
            ] {
                if let Some(set) = set {
                    let mut spans = Vec::new();
                    set.find_all(text, &mut spans);
                    for (start, end) in spans {
                        literal_spans.push((start, end, cat));
                        push(&mut out, start, end, cat, None);
                    }
                }
            }
        }
        // The same values folded into an identifier (`run_media_<user>_games`, `home-<user>`, a lowercased SSID).
        {
            let lit = self.literals.read();
            for (cat, set) in &lit.folded {
                let mut spans = Vec::new();
                set.find_all(text, &mut spans);
                for (start, end) in spans {
                    literal_spans.push((start, end, *cat));
                    push(&mut out, start, end, *cat, None);
                }
            }
        }
        // A container match (a whole by-id name) gives way to a literal of its category inside it.
        if out.iter().any(|c| c.soft) && !literal_spans.is_empty() {
            literal_spans.sort_unstable_by_key(|l| l.0);
            out.retain(|c| {
                if !c.soft {
                    return true;
                }
                let first = literal_spans.partition_point(|l| l.0 < c.start);
                !literal_spans[first..].iter().take_while(|l| l.0 < c.end).any(|l| l.2 == c.cat && l.1 <= c.end)
            });
        }
        out
    }

    fn ip_class(&self, ip: IpAddr) -> IpClass {
        classify_ip(ip, self.ip_policy)
    }
}

enum IpClass {
    Keep,
    Mask(&'static str),
}

fn classify_ip(ip: IpAddr, policy: IpPolicy) -> IpClass {
    let keep_nonpublic = policy == IpPolicy::KeepNonPublic;
    match ip {
        IpAddr::V4(v4) => classify_v4(v4, keep_nonpublic, "ip4"),
        IpAddr::V6(v6) => {
            if let Some(m) = v6.to_ipv4_mapped() {
                return classify_v4(m, keep_nonpublic, "ip6");
            }
            let seg0 = v6.segments()[0];
            if v6.is_loopback() || v6.is_unspecified() || v6.is_multicast() {
                IpClass::Keep
            } else if seg0 & 0xffc0 == 0xfe80 {
                if keep_nonpublic { IpClass::Keep } else { IpClass::Mask("ip6-linklocal") }
            } else if seg0 & 0xfe00 == 0xfc00 {
                if keep_nonpublic { IpClass::Keep } else { IpClass::Mask("ip6-private") }
            } else {
                IpClass::Mask("ip6")
            }
        }
    }
}

fn classify_v4(v4: Ipv4Addr, keep_nonpublic: bool, base: &'static str) -> IpClass {
    let o = v4.octets();
    if v4.is_loopback() || v4.is_unspecified() || v4.is_multicast() || v4.is_broadcast() {
        return IpClass::Keep;
    }
    let private = v4.is_private() || (o[0] == 100 && (64..128).contains(&o[1]));
    let tag = |class: &'static str, base: &'static str| match (base, class) {
        ("ip4", "private") => "ip4-private",
        ("ip4", "linklocal") => "ip4-linklocal",
        (_, "private") => "ip6-private",
        (_, "linklocal") => "ip6-linklocal",
        _ => "ip",
    };
    if private {
        if keep_nonpublic { IpClass::Keep } else { IpClass::Mask(tag("private", base)) }
    } else if v4.is_link_local() {
        if keep_nonpublic { IpClass::Keep } else { IpClass::Mask(tag("linklocal", base)) }
    } else {
        IpClass::Mask(base)
    }
}

/// `true` for text of the form `<tag-N>` / `<tag-many>` where `tag` is one this module issues.
/// A lookalike such as `<hunter-2>` is a real value and is not skipped.
/// Field names on an inventory change path, list keys in `[...]` dropped: `gpus[0].driver.name` gives
/// `gpus`, `driver`, `name`.
fn path_field_names(path: &str) -> Vec<String> {
    let mut names = Vec::new();
    let mut cur = String::new();
    let mut depth = 0_u32;
    for c in path.chars() {
        match c {
            '[' => depth += 1,
            ']' if depth > 0 => depth -= 1,
            '.' if depth == 0 => {
                if !cur.is_empty() {
                    names.push(std::mem::take(&mut cur));
                }
            }
            _ if depth == 0 => cur.push(c),
            _ => {}
        }
    }
    if !cur.is_empty() {
        names.push(cur);
    }
    names
}

/// Undoes systemd's `\xNN` escapes for printable ASCII (`\x2d` is `-`, `\x20` a blank). Returns the decoded
/// text and, for every byte of it plus one, the byte offset in `text` where it starts; `None` when there is
/// nothing to undo. Only ASCII is produced, so the result is valid UTF-8 whenever the input is.
fn decode_systemd(text: &str) -> Option<(String, Vec<usize>)> {
    if !text.contains("\\x") {
        return None;
    }
    let b = text.as_bytes();
    let hex = |i: usize| b.get(i).and_then(|c| char::from(*c).to_digit(16));
    let mut out = Vec::with_capacity(b.len());
    let mut map = Vec::with_capacity(b.len() + 1);
    let (mut i, mut changed) = (0, false);
    while i < b.len() {
        if b[i] == b'\\'
            && b.get(i + 1) == Some(&b'x')
            && let (Some(h), Some(l)) = (hex(i + 2), hex(i + 3))
            && let Ok(v) = u8::try_from(h * 16 + l)
            && (0x20..=0x7e).contains(&v)
        {
            out.push(v);
            map.push(i);
            i += 4;
            changed = true;
        } else {
            out.push(b[i]);
            map.push(i);
            i += 1;
        }
    }
    map.push(b.len());
    if !changed {
        return None;
    }
    String::from_utf8(out).ok().map(|d| (d, map))
}

fn unescape_systemd(s: &str) -> Cow<'_, str> {
    decode_systemd(s).map_or(Cow::Borrowed(s), |(d, _)| Cow::Owned(d))
}

/// Words that name a kind of connection, not a particular network: never promoted to a literal.
const GENERIC_NETWORK_WORDS: [&str; 24] = [
    "ethernet",
    "wired",
    "wifi",
    "wi-fi",
    "wireless",
    "network",
    "bluetooth",
    "vpn",
    "default",
    "auto",
    "loopback",
    "bridge",
    "connection",
    "tethering",
    "hotspot",
    "guest",
    "home",
    "office",
    "none",
    "unknown",
    "hidden",
    "open",
    "wlan",
    "lan",
];

/// A Wi-Fi name that is specific enough to be redacted as a bare word everywhere.
fn learnable_ssid(v: &str) -> bool {
    let t = v.trim();
    t.chars().count() >= 4
        && t.chars().count() <= 64
        && !t.contains(['\n', '\r', '\0'])
        && plausible_network_name(t)
        && !GENERIC_NETWORK_WORDS.contains(&t.to_ascii_lowercase().as_str())
}

fn learnable_serial(v: &str) -> bool {
    let t = v.trim();
    t.chars().count() >= 4
        && t.chars().count() <= MAX_LITERAL_CHARS
        && !t.contains(['\n', '\r', '\0'])
        && !DMI_JUNK.contains(&t.to_ascii_lowercase().as_str())
        && !is_placeholder(t)
}

fn is_placeholder(s: &str) -> bool {
    let Some(inner) = s.strip_prefix('<').and_then(|x| x.strip_suffix('>')) else {
        return false;
    };
    let Some((tag, n)) = inner.rsplit_once('-') else {
        return false;
    };
    OWN_TAGS.contains(&tag) && (n == "many" || (!n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())))
}

fn parse_v4_lenient(s: &str) -> Option<Ipv4Addr> {
    let mut o = [0_u8; 4];
    let mut it = s.split('.');
    for slot in &mut o {
        *slot = it.next()?.parse::<u8>().ok()?;
    }
    it.next().is_none().then(|| Ipv4Addr::from(o))
}

/// Metric ids of the families whose segments earlier builds derived from names, found inside `text`.
static LEGACY_ID: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?:^|[^A-Za-z0-9_.\-]|(?:thermal-ramp|voltage-sag|fan-stopped|memory-pressure)\.)(?P<id>(?:fs|net|disk|hwmon|cpu)(?:\.[A-Za-z0-9_\-]+){2,6})")
        .expect("legacy id regex")
});

fn rewrite_legacy_ids(text: &str) -> Cow<'_, str> {
    if !["fs.", "net.", "disk.", "hwmon.", "cpu."].iter().any(|p| text.contains(p)) {
        return Cow::Borrowed(text);
    }
    let mut out = String::new();
    let mut last = 0;
    for caps in LEGACY_ID.captures_iter(text) {
        let Some(m) = caps.name("id") else { continue };
        if let Some(new) = MetricId::rewrite_legacy(m.as_str()) {
            out.push_str(&text[last..m.start()]);
            out.push_str(&new);
            last = m.end();
        }
    }
    if last == 0 {
        return Cow::Borrowed(text);
    }
    out.push_str(&text[last..]);
    Cow::Owned(out)
}

/// Canonical key for "same original value": case/separator-insensitive where the category allows.
fn normalize(cat: RedactionCategory, region: &str) -> String {
    use RedactionCategory as C;
    // `dev-disk-by\x2duuid-...` and `dev-disk-by-uuid-...` are the same value.
    let region = unescape_systemd(region);
    let region: &str = &region;
    match cat {
        C::SerialNumber => serial_token(region).to_lowercase(),
        C::Uuid => region.to_lowercase().replace('_', "-"),
        C::Hostname => region.chars().filter(|c| !matches!(c, '_' | '-' | ' ')).flat_map(char::to_lowercase).collect(),
        C::Username | C::Email | C::Ssid => region.to_lowercase(),
        C::MacAddress => {
            let hex: String = region.chars().filter(char::is_ascii_hexdigit).map(|c| c.to_ascii_lowercase()).collect();
            hex.as_bytes().chunks(2).filter_map(|p| std::str::from_utf8(p).ok()).collect::<Vec<_>>().join(":")
        }
        _ => region.to_string(),
    }
}

/// The serial number inside a device name: `ata-Samsung_SSD_860_EVO_1TB_S3Z9NB0K123456X-part1` and the bare
/// `S3Z9NB0K123456X` name one drive, so they must share one placeholder. It is the last `_`/`-`-separated token
/// of six or more characters that mixes a digit with the rest (a `-partN` suffix is not one); a name with no
/// such token is its own key.
fn serial_token(region: &str) -> &str {
    let is_part =
        |t: &str| t.len() > 4 && t[..4].eq_ignore_ascii_case("part") && t[4..].bytes().all(|b| b.is_ascii_digit());
    region
        .rsplit(['_', '-', ' '])
        .find(|t| t.len() >= 6 && t.bytes().any(|b| b.is_ascii_digit()) && !is_part(t))
        .unwrap_or(region)
}

/// Splits a JSON key into lowercase words at `_`, `-`, `.`, spaces and camelCase humps.
fn key_words(key: &str) -> Vec<String> {
    let mut words: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut prev_lower = false;
    for ch in key.chars() {
        if ch.is_alphanumeric() {
            if ch.is_uppercase() && prev_lower && !cur.is_empty() {
                words.push(std::mem::take(&mut cur));
            }
            cur.extend(ch.to_lowercase());
            prev_lower = ch.is_lowercase() || ch.is_ascii_digit();
        } else {
            if !cur.is_empty() {
                words.push(std::mem::take(&mut cur));
            }
            prev_lower = false;
        }
    }
    if !cur.is_empty() {
        words.push(cur);
    }
    words
}

/// Which category an object key says its value belongs to, matching whole words only.
fn classify_json_key(key: &str) -> Option<RedactionCategory> {
    use RedactionCategory as C;
    let w = key_words(key);
    let has = |x: &str| w.iter().any(|y| y == x);
    let pair = |a: &str, b: &str| w.windows(2).any(|p| p[0] == a && p[1] == b);
    let last = w.last().map_or("", String::as_str);
    if [
        "password",
        "passwd",
        "passphrase",
        "pwd",
        "secret",
        "secrets",
        "token",
        "apikey",
        "credential",
        "credentials",
        "authorization",
        "cookie",
    ]
    .iter()
    .any(|x| has(x))
        || pair("api", "key")
        || pair("access", "key")
        || pair("private", "key")
        || pair("auth", "key")
        || pair("session", "id")
        || pair("session", "key")
    {
        Some(C::Secret)
    } else if matches!(last, "serial" | "wwn" | "wwid" | "nguid" | "sn")
        || (w.first().is_some_and(|f| f == "serial") && matches!(last, "number" | "no" | "num" | "id"))
    {
        Some(C::SerialNumber)
    } else if matches!(last, "hostname" | "nodename") || pair("host", "name") || pair("node", "name") {
        Some(C::Hostname)
    } else if matches!(last, "ssid" | "essid") {
        Some(C::Ssid)
    } else if matches!(last, "user" | "username" | "login" | "logname") || w == ["account"] {
        Some(C::Username)
    } else if last == "email" {
        Some(C::Email)
    } else {
        None
    }
}

/// Inserts `v` under `k`; on a collision merges objects and otherwise collects both values into an array.
/// `collected` names the keys whose array was itself built by collision (so a third value is appended to it
/// instead of nesting, and a genuine array value is never mistaken for one).
fn insert_merging(
    out: &mut serde_json::Map<String, serde_json::Value>,
    collected: &mut HashSet<String>,
    k: String,
    v: serde_json::Value,
) {
    use serde_json::Value;
    match out.remove(&k) {
        None => {
            out.insert(k, v);
        }
        Some(Value::Object(mut a)) if v.is_object() => {
            if let Value::Object(b) = v {
                let mut nested = HashSet::new();
                for (bk, bv) in b {
                    insert_merging(&mut a, &mut nested, bk, bv);
                }
            }
            out.insert(k, Value::Object(a));
        }
        Some(Value::Array(mut a)) if collected.contains(&k) => {
            a.push(v);
            out.insert(k, Value::Array(a));
        }
        Some(old) => {
            collected.insert(k.clone());
            out.insert(k, Value::Array(vec![old, v]));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use std::time::{Duration, Instant};

    fn r() -> Redactor {
        Redactor::new()
    }

    fn out(red: &Redactor, s: &str) -> String {
        red.redact(s).into_owned()
    }

    #[test]
    fn all_patterns_compile() {
        assert!(PATTERNS.rules.len() > 15);
    }

    #[test]
    fn clean_text_is_borrowed_and_untouched() {
        let red = r();
        for s in ["", "hello world", "kernel: usb 1-1: new high-speed USB device number 2", "cpu 12:34:56 load 0.5"] {
            assert!(matches!(red.redact(s), Cow::Borrowed(_)), "{s}");
        }
        assert_eq!(red.counts().total(), 0);
    }

    #[test]
    fn mac_addresses_stable_numbering() {
        let red = r();
        let o = out(
            &red,
            "wlan0: aa:bb:cc:dd:ee:ff -> 11:22:33:44:55:66, again AA:BB:CC:DD:EE:FF; dash 11-22-33-44-55-66; cisco aabb.ccdd.eeff",
        );
        assert!(!o.to_lowercase().contains("aa:bb:cc"), "{o}");
        // aa:bb.. in two cases plus the Cisco spelling of the same address share one placeholder.
        assert_eq!(o.matches("<mac-1>").count(), 3, "{o}");
        assert_eq!(o.matches("<mac-2>").count(), 2, "{o}");
        let c = red.counts();
        assert_eq!(c.occurrences(RedactionCategory::MacAddress), 5);
        assert_eq!(c.unique(RedactionCategory::MacAddress), 2);
    }

    #[test]
    fn eui64_and_short_forms() {
        let o = out(&r(), "id 00:11:22:ff:fe:33:44:55 end");
        assert_eq!(o, "id <mac-1> end");
    }

    #[test]
    fn emails() {
        let red = r();
        let o = out(&red, "contact Bob.Smith+tag@Example.co.uk or bob.smith+tag@example.co.uk, not a@b or @x.com");
        assert!(!o.to_lowercase().contains("bob.smith"));
        assert_eq!(o.matches("<email-1>").count(), 2);
        assert!(o.contains("a@b"));
    }

    #[test]
    fn uuids_and_machine_ids() {
        let o = out(&r(), "uuid=123e4567-e89b-12d3-a456-426614174000 mid 0123456789abcdef0123456789ABCDEF.");
        assert_eq!(o, "uuid=<uuid-1> mid <uuid-2>.");
    }

    #[test]
    fn ip_addresses_by_class() {
        let red = r();
        let o = out(
            &red,
            "pub 8.8.8.8 priv 192.168.1.20 10.0.0.5 172.20.1.1 cgnat 100.64.0.9 ll 169.254.3.4 lo 127.0.0.1 any 0.0.0.0 bc 255.255.255.255 pub again 8.8.8.8",
        );
        assert_eq!(
            o,
            "pub <ip4-1> priv <ip4-private-1> <ip4-private-2> <ip4-private-3> cgnat <ip4-private-4> ll <ip4-linklocal-1> lo 127.0.0.1 any 0.0.0.0 bc 255.255.255.255 pub again <ip4-1>"
        );
        let o = out(
            &red,
            "g 2001:db8::1 ula fd12:3456::7 ll fe80::1%eth0 lo ::1 un :: mcast ff02::1 mapped ::ffff:8.8.4.4 [2001:db8::2]:443 trail 2001:db8::3: refused",
        );
        assert_eq!(
            o,
            "g <ip6-1> ula <ip6-private-1> ll <ip6-linklocal-1>%eth0 lo ::1 un :: mcast ff02::1 mapped <ip6-2> [<ip6-3>]:443 trail <ip6-4>: refused"
        );
    }

    #[test]
    fn ip_false_positives_are_left_alone() {
        let o = out(
            &r(),
            "version 1.2.3.4.5 build 300.1.1.1 time 12:34:56.789 std::string a::b::c ratio 999.999.999.999 ipv4 1.2.3",
        );
        assert!(!o.contains('<'), "{o}");
        // Four-part versions are common in firmware/driver strings; the same line says what they are.
        let s = "Firmware version 1.0.0.5 BIOS 2.4.0.1 mesa 24.2.8.1 driver=550.54.14.2 ver: 3.1.4.1";
        assert_eq!(out(&r(), s), s);
        // ... but the same shape without a version word is still an address.
        assert_eq!(out(&r(), "peer 8.8.4.4 via gw"), "peer <ip4-1> via gw");
        // Context never leaks across lines.
        assert_eq!(out(&r(), "version\n8.8.4.4"), "version\n<ip4-1>");
    }

    #[test]
    fn ip_policy_keep_nonpublic() {
        let red = Redactor::new().with_ip_policy(IpPolicy::KeepNonPublic);
        let o = out(&red, "192.168.1.1 8.8.8.8 fe80::1 fd00::1");
        assert_eq!(o, "192.168.1.1 <ip4-1> fe80::1 fd00::1");
    }

    #[test]
    fn home_paths_and_users() {
        let red = Redactor::with_context(&RedactionContext::new().with_username("robinson"));
        let o = out(
            &red,
            "open /home/robin/.config/x /var/home/bob/y /run/media/robin/Games/z user=carol uid=1000(dave) Accepted publickey for erin from x; robinson logged in; for invalid user mallory",
        );
        for leak in ["robin/", "bob", "carol", "dave", "erin", "robinson", "mallory"] {
            assert!(!o.contains(leak), "leak {leak}: {o}");
        }
        assert!(o.contains("<home-1>/.config/x"), "{o}");
        assert_eq!(red.counts().occurrences(RedactionCategory::HomePath), 3);
    }

    #[test]
    fn hostnames_by_context_and_pattern() {
        let red = Redactor::with_context(&RedactionContext::new().with_hostname("Nobara-PC"));
        let o =
            out(&red, "Dec 19 22:29:00 other-box kernel: hi from nobara-pc and NOBARA-PC; Static hostname: myhost.lan");
        for leak in ["other-box", "obara-pc", "myhost"] {
            assert!(!o.to_lowercase().contains(leak), "leak {leak}: {o}");
        }
        // Same host in any case gets the same placeholder: "other-box" is host 1, "myhost.lan" host 3 (the
        // context literal "Nobara-PC" is host 2 in whatever case it appears), and nothing else is numbered.
        assert!(o.contains("kernel: hi from <host-"), "{o}");
        let nobara: Vec<&str> = o.match_indices("<host-").map(|(i, _)| &o[i..i + 8]).collect();
        assert_eq!(nobara.len(), 4, "{o}");
        assert_eq!(o.matches("<host-2>").count(), 2, "both spellings of Nobara-PC share one placeholder: {o}");
        assert_eq!(red.counts().unique(RedactionCategory::Hostname), 3, "{o}");
        assert!(!o.contains("<host-4>"), "{o}");
    }

    #[test]
    fn short_or_generic_literals_are_ignored() {
        let red = Redactor::with_context(
            &RedactionContext::new()
                .with_hostname("localhost")
                .with_username("root")
                .with_username("ab")
                .with_serial("Default String")
                .with_serial("123"),
        );
        let s = "root@localhost: default string ab 123 serial";
        assert_eq!(red.redact(s), s);
    }

    #[test]
    fn serials() {
        let red = Redactor::with_context(&RedactionContext::new().with_serial("PF3ABC12XY"));
        let o = out(
            &red,
            "Serial Number:    S3Z9NX0M123456A\n\"serial_number\": \"WD-WCC4E1234567\"\nID_SERIAL=Samsung_SSD_970_S4EWNX0M999999\nlink /dev/disk/by-id/nvme-Samsung_SSD_970_EVO_S4EWNX0M777777-part1 board pf3abc12xy SN=ZZ99887766",
        );
        for leak in ["S3Z9NX0M123456A", "WCC4E1234567", "S4EWNX0M999999", "S4EWNX0M777777", "pf3abc12xy", "ZZ99887766"]
        {
            assert!(!o.contains(leak), "leak {leak}: {o}");
        }
        // The by-id path keeps its structure and gets one placeholder for the serial-bearing name.
        assert!(o.contains("/dev/disk/by-id/<serial-"), "{o}");
        assert_eq!(red.counts().occurrences(RedactionCategory::SerialNumber), 6, "{o}");
    }

    #[test]
    fn ssids_and_bssids() {
        let red = Redactor::with_context(&RedactionContext::new().with_ssid("HomeNet 5G"));
        let o = out(
            &red,
            "SSID: My Cafe Wifi\nbssid=aa:bb:cc:00:11:22 ESSID:\"Guest Net\" wpa_supplicant: SSID 'Neighbour' and HomeNet 5G ok",
        );
        for leak in ["My Cafe", "aa:bb:cc", "Guest Net", "Neighbour", "HomeNet"] {
            assert!(!o.contains(leak), "leak {leak}: {o}");
        }
    }

    #[test]
    fn a_restricted_redactor_replaces_only_its_categories_in_text_keys_and_named_values() {
        let red = Redactor::with_context(&RedactionContext::new().with_hostname("oldbox"))
            .with_only(&[RedactionCategory::Secret]);
        let text = "oldbox 192.168.1.20 aa:bb:cc:dd:ee:ff net.wlp3s0.rx password=hunter2 token: abc123def";
        let o = red.redact(text).into_owned();
        assert!(o.starts_with("oldbox 192.168.1.20 aa:bb:cc:dd:ee:ff net.wlp3s0.rx password=<secret-"), "{o}");
        assert!(!o.contains("hunter2") && !o.contains("abc123def"), "{o}");
        let v = serde_json::json!({"serial_number": "SN123456", "hostname": "oldbox", "api_key": {"a": 12345}});
        let o = red.redact_json(&v);
        assert_eq!(o["serial_number"], "SN123456");
        assert_eq!(o["hostname"], "oldbox");
        assert!(!o.to_string().contains("12345,") && !o["api_key"].to_string().contains("12345"), "{o}");
        assert_eq!(red.redact_change_path("drives[Model SN123456].x"), "drives[Model SN123456].x");
        assert_eq!(red.redact_value_at_path("bios.serial_number", "SN123456"), "SN123456");
        let c = red.counts();
        assert_eq!(c.total(), c.occurrences(RedactionCategory::Secret));
    }

    #[test]
    fn secrets_of_many_shapes() {
        let red = r();
        let planted = [
            "hunter2hunter2",
            "ghp_0123456789abcdefghijABCDEFGHIJ012345",
            "AKIAIOSFODNN7EXAMPLE",
            "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
            "s3cr3tpassw0rd",
            "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.dBjftJeZ4CVPmB92K27uhbUJU1p1r_wW1gFWFOEjXk",
            "abcdef123456tokenvalue",
            "xoxb-123456789012-abcdefabcdef",
            "sk-abcdefghijklmnopqrstuvwxyz0123456789",
            "p4ssw0rdInUrl",
            "cookievalue123",
            "BASE64PRIVATEKEYBODYAAAA",
            "quotedsecretvalue",
            "flagsecret99",
        ];
        let text = format!(
            "Authorization: Bearer {} token={} API_KEY: \"{}\" aws_secret_access_key = {} password = {}\nGET /x?a=1&access_token={}&b=2\nJWT {}\nurl https://user:{}@example.org/path\nCookie: sid={}\n-----BEGIN RSA PRIVATE KEY-----\n{}\n-----END RSA PRIVATE KEY-----\n{{\"client_secret\": \"{}\"}} cmd --api-key {}",
            planted[1],
            planted[0],
            planted[4],
            planted[3],
            planted[4],
            planted[6],
            planted[5],
            planted[9],
            planted[10],
            planted[11],
            planted[12],
            planted[13]
        ) + &format!(" {} {} {}", planted[2], planted[7], planted[8]);
        let o = out(&red, &text);
        for p in planted {
            assert!(!o.contains(p), "leaked {p}\n{o}");
        }
        assert!(red.counts().occurrences(RedactionCategory::Secret) >= 10);
        assert!(o.contains("<secret-1>"));
    }

    #[test]
    fn private_key_without_end_is_redacted_to_end_of_text() {
        let o = out(&r(), "log\n-----BEGIN PRIVATE KEY-----\nMIIEvQIBADANBg\nmore");
        assert_eq!(o, "log\n<secret-1>");
    }

    #[test]
    fn placeholders_are_not_rematched_and_idempotent_in_shape() {
        let red = r();
        let once = out(&red, "mac aa:bb:cc:dd:ee:ff ip 8.8.8.8 mail a.b@c.de token=zzzzzzzz");
        let red2 = r();
        let twice = out(&red2, &once);
        // Placeholders contain nothing any rule matches, so a second pass changes nothing.
        assert_eq!(once, twice);
        assert_eq!(red2.counts().total(), 0);
    }

    #[test]
    fn overlapping_matches_merge_without_partial_leaks() {
        // Email inside an SSID line inside a URL credential: everything overlapping becomes one region.
        let o = out(&r(), "ssid=weird name aa:bb:cc:dd:ee:ff and x@y.zz");
        assert!(!o.contains("weird") && !o.contains("aa:bb") && !o.contains("x@y"), "{o}");
    }

    #[test]
    fn counts_rows_and_labels() {
        let red = r();
        let _ = red.redact("a@b.co c@d.co a@b.co 8.8.8.8");
        let rows = red.counts().rows();
        assert_eq!(rows, vec![(RedactionCategory::IpAddress, 1, 1), (RedactionCategory::Email, 3, 2)]);
        assert!(RedactionCategory::ALL.iter().all(|c| !c.label().is_empty()));
    }

    #[test]
    fn json_values_are_redacted_and_depth_is_capped() {
        let red = r();
        let v = serde_json::json!({"mac": "aa:bb:cc:dd:ee:ff", "n": 3, "list": ["x@y.zz", {"deep": "8.8.8.8"}]});
        let o = red.redact_json(&v);
        assert_eq!(o["mac"], "<mac-1>");
        assert_eq!(o["n"], 3);
        assert_eq!(o["list"][0], "<email-1>");
        assert_eq!(o["list"][1]["deep"], "<ip4-1>");
        let mut deep = serde_json::json!("8.8.8.8");
        for _ in 0..400 {
            deep = serde_json::json!([deep]);
        }
        let o = red.redact_json(&deep);
        let mut cur = &o;
        let mut levels = 0;
        while let serde_json::Value::Array(a) = cur {
            cur = &a[0];
            levels += 1;
        }
        assert_eq!(cur, "<truncated>", "depth cap marker must replace the too-deep value");
        assert!(levels <= MAX_JSON_DEPTH + 1, "{levels}");
    }

    #[test]
    fn placeholder_memory_is_capped() {
        let red = r();
        {
            let mut st = red.state.lock();
            for i in 0..MAX_REMEMBERED {
                st.placeholders.insert((RedactionCategory::Secret, format!("x\u{0}{i}")), "p".into());
            }
        }
        assert_eq!(out(&red, "mac aa:bb:cc:dd:ee:ff"), "mac <mac-many>");
    }

    #[test]
    fn unicode_and_boundaries_never_panic() {
        let red = r();
        for s in [
            "\u{202e}\u{0}\u{feff}aa:bb:cc:dd:ee:ff\u{1f980}",
            "\u{1f980}@\u{1f980}.\u{1f980}",
            "token=\u{e9}\u{e9}\u{e9}\u{e9}",
            "::::::::::::::::",
            "..........",
            "a@b.c@d.e@f.g",
            "\r\n\r\n-----BEGIN",
            "user=\"",
            "ssid",
            "SSID \u{1f980}",
        ] {
            let _ = red.redact(s);
        }
    }

    fn timed(f: impl FnOnce()) -> Duration {
        let t = Instant::now();
        f();
        t.elapsed()
    }

    #[test]
    fn adversarial_long_inputs_run_in_bounded_time() {
        // Debug builds are slow; the point is "does not blow up quadratically/exponentially".
        let red = Redactor::with_context(&RedactionContext::new().with_hostname("myhost").with_serial("SER123456"));
        let n = 200_000;
        let inputs: Vec<(&str, String)> = vec![
            ("one long word", "a".repeat(n)),
            ("hex run", "ab".repeat(n / 2)),
            ("colons", ":".repeat(n)),
            ("dots", ".".repeat(n)),
            ("hex-colon run", "a:".repeat(n / 2)),
            ("mac-like chain", "aa:".repeat(n / 3)),
            ("repeated keyword", "token".repeat(n / 5)),
            ("keyword spam", "token=a ".repeat(n / 8)),
            ("keyword no value", "password=".repeat(n / 9)),
            ("at signs", "a@".repeat(n / 2)),
            ("email spam", "a@b.c ".repeat(n / 6)),
            ("ip spam", "1.2.3.4 ".repeat(n / 8)),
            ("dotted digits", "1.".repeat(n / 2)),
            ("begin spam", "-----BEGIN PRIVATE KEY-----".repeat(n / 27)),
            ("ssid spam", "ssid ".repeat(n / 5)),
            ("quotes", "\"".repeat(n)),
            ("newlines", "\n".repeat(n)),
            ("unicode", "\u{1f980}".repeat(n / 4)),
            ("sep soup", "-:._@/ ".repeat(n / 7)),
        ];
        for (name, s) in inputs {
            let d = timed(|| {
                let _ = red.redact(&s);
            });
            assert!(d < Duration::from_secs(20), "{name} took {d:?}");
        }
    }

    #[test]
    fn detect_from_fixture_collects_and_then_redacts_planted_values() {
        let d = tempfile::tempdir().unwrap();
        let root = SysRoot::new(d.path());
        for (p, v) in [
            ("/proc/sys/kernel/hostname", "plantedbox\n"),
            ("/sys/class/dmi/id/product_serial", "PLANTEDSERIAL99\n"),
            ("/sys/class/dmi/id/board_serial", "To Be Filled By O.E.M.\n"),
        ] {
            let f = root.path(p);
            std::fs::create_dir_all(f.parent().unwrap()).unwrap();
            std::fs::write(f, v).unwrap();
        }
        let ctx = RedactionContext::detect(&root);
        assert!(ctx.hostnames.contains(&"plantedbox".to_string()), "{ctx:?}");
        assert!(ctx.serials.contains(&"PLANTEDSERIAL99".to_string()));
        let red = Redactor::with_context(&ctx);
        let o = out(&red, "host plantedbox disk PLANTEDSERIAL99 board To Be Filled By O.E.M.");
        assert!(!o.contains("plantedbox") && !o.contains("PLANTEDSERIAL99"), "{o}");
        assert!(o.contains("To Be Filled By O.E.M."), "firmware junk is not a serial: {o}");
        let none = RedactionContext::detect(&SysRoot::new(d.path().join("does-not-exist")));
        assert!(none.hostnames.is_empty() && none.serials.is_empty());
    }

    fn token(c: &'static str, len: std::ops::RangeInclusive<usize>) -> impl Strategy<Value = String> {
        proptest::string::string_regex(&format!("{c}{{{},{}}}", len.start(), len.end())).unwrap()
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(64))]

        #[test]
        fn never_panics_on_arbitrary_input(s in ".{0,400}") {
            let red = Redactor::with_context(&RedactionContext::new().with_hostname("hostx").with_username("userx").with_serial("SERIAL0001").with_ssid("ssidx"));
            let _ = red.redact(&s);
        }

        #[test]
        fn never_panics_on_structured_junk(s in "[a-fA-F0-9:.@=_/\\-\"' \\n\\t]{0,300}") {
            let _ = Redactor::new().redact(&s);
        }

        #[test]
        fn planted_mac_never_leaks(a in token("[0-9a-f]", 12..=12), pre in ".{0,40}", post in ".{0,40}") {
            let mac = a.as_bytes().chunks(2).map(|c| std::str::from_utf8(c).unwrap()).collect::<Vec<_>>().join(":");
            let text = format!("{pre} {mac} {post}");
            let o = Redactor::new().redact(&text).into_owned();
            prop_assert!(!o.contains(&mac), "{o}");
        }

        #[test]
        fn planted_email_never_leaks(local in token("[a-z][a-z0-9._]", 2..=12), dom in token("[a-z]", 3..=10), tld in prop::sample::select(vec!["com", "org", "co.uk", "io"]), pre in ".{0,40}", post in ".{0,40}") {
            let email = format!("{local}@{dom}.{tld}");
            let text = format!("{pre}\n{email}\n{post}");
            let o = Redactor::new().redact(&text).into_owned();
            prop_assert!(!o.contains(&email), "{o}");
        }

        #[test]
        fn planted_serial_never_leaks(serial in token("[A-Z0-9]", 8..=16), pre in ".{0,40}", post in ".{0,40}") {
            let text = format!("{pre}\nSerial Number: {serial}\n{post}");
            let o = Redactor::new().redact(&text).into_owned();
            prop_assert!(!o.contains(&serial), "{o}");
            // and as a context literal anywhere in a line
            let red = Redactor::with_context(&RedactionContext::new().with_serial(serial.clone()));
            let o = red.redact(&format!("{pre}\ndisk {serial} ok\n{post}")).into_owned();
            prop_assert!(!o.contains(&serial), "{o}");
        }

        #[test]
        fn planted_secret_never_leaks(val in token("[A-Za-z0-9]", 8..=24), key in prop::sample::select(vec!["password", "token", "api_key", "secret", "Authorization: Bearer"]), pre in ".{0,40}", post in ".{0,40}") {
            let text = if key.contains(' ') { format!("{pre}\n{key} {val}\n{post}") } else { format!("{pre}\n{key}={val}\n{post}") };
            let o = Redactor::new().redact(&text).into_owned();
            prop_assert!(!o.contains(&val), "{o}");
        }

        #[test]
        fn planted_public_ip_never_leaks(a in 20_u8..99, b in 0_u8..=255, c in 0_u8..=255, d in 0_u8..=255, pre in ".{0,40}", post in ".{0,40}") {
            let ip = format!("{a}.{b}.{c}.{d}");
            let text = format!("{pre}\n{ip}\n{post}");
            let o = Redactor::new().redact(&text).into_owned();
            // The original must not survive as a standalone token (substring of a longer dotted number in
            // arbitrary junk is not a leak of this address).
            prop_assert!(!o.lines().any(|l| l == ip), "{o}");
        }

        #[test]
        fn same_value_same_placeholder(a in token("[0-9a-f]", 12..=12), b in token("[0-9a-f]", 12..=12)) {
            prop_assume!(a != b);
            let fmt = |x: &str| x.as_bytes().chunks(2).map(|c| std::str::from_utf8(c).unwrap()).collect::<Vec<_>>().join(":");
            let red = Redactor::new();
            let o1 = red.redact(&format!("m {}", fmt(&a))).into_owned();
            let o2 = red.redact(&format!("m {}", fmt(&b))).into_owned();
            let o3 = red.redact(&format!("m {}", fmt(&a.to_uppercase()))).into_owned();
            prop_assert_eq!(&o1, "m <mac-1>");
            prop_assert_eq!(&o2, "m <mac-2>");
            prop_assert_eq!(&o3, "m <mac-1>");
        }
    }

    // ---- regression tests for the review findings -------------------------------------------

    fn leaks(o: &str, planted: &[&str]) -> Vec<String> {
        planted.iter().filter(|p| o.contains(**p)).map(|p| (*p).to_string()).collect()
    }

    #[test]
    fn json_object_keys_give_context_and_are_redacted_themselves() {
        let red = Redactor::new();
        let v = serde_json::json!({
            "password": "hunter2", "serial": "S3Z9NX0M123456A", "hostname": "mybox", "ssid": "HomeNet",
            "user": "carol", "aa:bb:cc:dd:ee:ff": {"/home/robin/x": 1},
            "nested": {"api_key": 12345678, "token": {"a": "plain", "b": [true, 7]}, "email": "someone"},
            "Authorization": "Token abc123secretvalue", "wifi_ssid": "Cafe Free", "current_user": "dave",
        });
        let o = red.redact_json(&v);
        let text = o.to_string();
        let planted = [
            "hunter2",
            "S3Z9NX0M123456A",
            "mybox",
            "HomeNet",
            "carol",
            "aa:bb:cc:dd:ee:ff",
            "/home/robin",
            "robin",
            "12345678",
            "plain",
            "abc123secretvalue",
            "Cafe Free",
            "dave",
            "someone",
        ];
        assert!(leaks(&text, &planted).is_empty(), "leaked {:?}\n{text}", leaks(&text, &planted));
        let is_secret =
            |v: &serde_json::Value| v.as_str().is_some_and(|s| s.starts_with("<secret-") && is_placeholder(s));
        assert!(is_secret(&o["password"]), "{o}");
        assert!(is_secret(&o["nested"]["api_key"]), "numbers under a sensitive key are redacted too: {o}");
        // Structure survives: container shape and non-sensitive-looking scalar types under a secret key become placeholders.
        let token = o["nested"]["token"].as_object().expect("container shape survives");
        assert_eq!(token.len(), 2, "{o}");
        let arr = token.values().find_map(|v| v.as_array()).expect("array shape survives");
        assert_eq!(arr[0], true, "booleans carry no secret and are kept: {o}");
        assert!(is_secret(&arr[1]), "numbers inside a secret are redacted: {o}");
    }

    #[test]
    fn json_keys_that_merely_contain_a_sensitive_word_are_kept() {
        let red = Redactor::new();
        let v = serde_json::json!({"max_tokens": 8192, "tokens": 4096, "users": 3, "user_time": 12.5, "hostnames_seen": 2, "passes": 4, "bypass": 1});
        assert_eq!(red.redact_json(&v), v);
        assert_eq!(red.counts().total(), 0);
    }

    #[test]
    fn json_key_collisions_merge_instead_of_losing_data() {
        let red = Redactor::new();
        // Same MAC spelled two ways: both keys become "<mac-1>".
        let v = serde_json::json!({"AA:BB:CC:DD:EE:FF": {"rx": 1}, "aa:bb:cc:dd:ee:ff": {"tx": 2}, "11:22:33:44:55:66": 5, "11-22-33-44-55-66": 6});
        let o = red.redact_json(&v);
        let map = o.as_object().unwrap();
        assert_eq!(map.len(), 2, "{o}");
        let merged = map.values().find(|v| v.is_object()).expect("objects merge");
        assert_eq!(merged, &serde_json::json!({"rx": 1, "tx": 2}), "{o}");
        let collected = map.values().find(|v| v.is_array()).and_then(|v| v.as_array()).expect("array");
        let mut nums: Vec<i64> = collected.iter().filter_map(serde_json::Value::as_i64).collect();
        nums.sort_unstable();
        assert_eq!(nums, [5, 6], "non-objects are collected into an array: {o}");
        assert!(map.keys().all(|k| k.starts_with("<mac-")), "{o}");
    }

    #[test]
    fn ipv6_after_a_label_colon_is_redacted() {
        for s in ["inet6 addr:2001:db8::1/64 Scope:Global", "src:2001:db8::5 dst 2001:db8::6", "gw=2001:db8:1::9"] {
            let o = out(&r(), s);
            assert!(!o.contains("2001:db8"), "{s} -> {o}");
        }
        assert_eq!(out(&r(), "std::string and a::b::c"), "std::string and a::b::c");
    }

    #[test]
    fn escaped_quotes_do_not_end_a_secret_early() {
        let o = out(&r(), r#"{"password": "a\"bcdefgh", "next": "kept"}"#);
        assert_eq!(o, r#"{"password": "<secret-1>", "next": "kept"}"#);
        let o = out(&r(), r"secret='it\'s-long-secret' done");
        assert_eq!(o, "secret='<secret-1>' done");
    }

    #[test]
    fn authorization_header_is_redacted_whatever_the_scheme() {
        for (s, secret) in [
            ("Authorization: Token abc123secretvalue", "abc123secretvalue"),
            ("authorization=Digest username=\"x\", response=\"deadbeefdeadbeef\"", "deadbeefdeadbeef"),
            (
                "Authorization: AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/20150830, Signature=5d672d79c15b13162d9279b0855cfba6789a8edb4c82c400e06b5924a6f2b5d7",
                "5d672d79c15b13162d9279b0855cfba6789a8edb4c82c400e06b5924a6f2b5d7",
            ),
            ("GET /x?X-Amz-Signature=0123456789abcdef&y=1", "0123456789abcdef"),
        ] {
            let o = out(&r(), s);
            assert!(!o.contains(secret), "{s} -> {o}");
        }
        // A quoted header value in single-line JSON must not swallow the rest of the document.
        let o = out(&r(), r#"{"Authorization": "Token abc123", "other": "visible-value"}"#);
        assert!(o.contains("visible-value") && !o.contains("abc123"), "{o}");
    }

    #[test]
    fn basic_auth_credentials_in_every_common_form_are_secrets() {
        let o = out(
            &r(),
            "curl --user alice:hunter2planted https://example.org/x; curl -u bob:s3cretpw1 http://h/; curl --user='carol:pw3planted' x; \
             wget //dave:pw4planted@mirror.example.org/f; GET https://erin:pw5planted@host.example.org/a; \
             Authorization: Basic YWxpY2U6aHVudGVyMg== ; Proxy-Authorization: Basic dXNlcjpwYXNzd29yZA==",
        );
        let l = leaks(
            &o,
            &["hunter2planted", "s3cretpw1", "pw3planted", "pw4planted", "pw5planted", "YWxpY2U6", "dXNlcjpwYXNz"],
        );
        assert!(l.is_empty(), "{l:?} in {o}");
        // The command shape stays readable.
        assert!(o.contains("curl --user <secret-") && o.contains("GET https://<secret-"), "{o}");
    }

    #[test]
    fn basic_auth_lookalikes_are_left_alone() {
        for s in [
            "basic configuration completed",
            "Basic Authentication is disabled",
            "tar -u archive.tar and --user alice",
            "use --user NAME to select the user",
            "see https://example.org/a:b/c and //cdn.example.org/lib.js and ssh://host/x@y",
            "mail me at a@b.example.org",
        ] {
            let o = out(&r(), s);
            assert!(!o.contains("<secret-"), "over-redacted {s:?}: {o}");
        }
    }

    #[test]
    fn serial_numbers_in_free_text_are_redacted_and_lookalikes_are_not() {
        let o = out(
            &r(),
            "drive reports serial SNPLANT12345X failing; S/N WD-WCC4E1234567 ok; the serial number 20241234567890 was read; serial is ZX81-QQ9921.",
        );
        let l = leaks(&o, &["SNPLANT12345X", "WCC4E1234567", "20241234567890", "QQ9921"]);
        assert!(l.is_empty(), "{l:?} in {o}");
        for s in [
            "serial console enabled",
            "serial port ttyS0 opened",
            "serial 115200 baud",
            "serial 8250 driver",
            "serial0 attached",
            "serial 1.2.3.4567 version",
            "serial 2024-01-02 build",
            "serial 0xdeadbeef address",
            "serial number of the card",
            "USB Serial Device converter now attached to ttyUSB0",
        ] {
            let o = out(&r(), s);
            assert!(!o.contains("<serial-"), "over-redacted {s:?}: {o}");
        }
    }

    #[test]
    fn a_drive_wwid_carries_the_serial_number_and_is_redacted_by_its_key() {
        let red = r();
        let wwid = "t10.ATA     PlantedModel Solid State Disk                   PLANT2025012304000667";
        let j = red.redact_json(&serde_json::json!({"drives": [{"model": "PlantedModel", "wwid": {"Value": wwid}}, {"nguid": "0123456789abcdef0123456789abcdef"}]}));
        let text = j.to_string();
        assert!(
            !text.contains("PLANT2025012304000667") && !text.contains("0123456789abcdef0123456789abcdef"),
            "{text}"
        );
        assert!(text.contains("PlantedModel"), "the model name is not a serial: {text}");
        assert!(Redactor::is_sensitive_path("drives[0].wwid") && Redactor::is_sensitive_path("drives[0].nguid"));
        assert!(!red.redact_value_at_path("drives[0].wwid", wwid).contains("PLANT2025"));
    }

    #[test]
    fn values_and_locations_of_inventory_changes_are_redacted_by_field_name() {
        let red = r();
        assert!(!red.redact_value_at_path("bios.serial_number", "SNPLANT12345X").contains("SNPLANT"));
        assert!(Redactor::is_sensitive_path("bios.serial_number") && Redactor::is_sensitive_path("identity.ssid"));
        assert!(!Redactor::is_sensitive_path("kernel.release") && !Redactor::is_sensitive_path("gpus[0].driver.name"));
        assert!(!red.redact_value_at_path("network.interfaces[wlan0].ssid", "PlantedWifiNet").contains("Planted"));
        assert_eq!(red.redact_value_at_path("kernel.release", "6.12.1"), "6.12.1");
        assert_eq!(red.redact_value_at_path("<unavailable: x>", "v"), "v");
        assert_eq!(red.redact_value_at_path("", "plain"), "plain");
        let p = red.redact_change_path("drives[Samsung SSD 970 S4EWNX0M999999#2].firmware_rev");
        assert!(
            !p.contains("S4EWNX0M999999")
                && p.starts_with("drives[Samsung SSD 970 <serial-")
                && p.ends_with("#2].firmware_rev"),
            "{p}"
        );
        let q = red.redact_change_path("drives[Samsung SSD 970 S4EWNX0M999999].size");
        let ph = &p[p.find("<serial-").unwrap()..p.find(">#2").unwrap() + 1];
        assert!(q.contains(ph), "same serial, same placeholder {ph}: {q}");
    }

    #[test]
    fn pass_and_pwd_keys_are_secrets_but_lookalike_words_are_not() {
        let o = out(&r(), "login pass=hunter2 pwd=hunter3 {\"pass\": \"hunter4\"}");
        assert!(leaks(&o, &["hunter2", "hunter3", "hunter4"]).is_empty(), "{o}");
        let s = "bypass=1 compass=north passes=4 pass: 3 fail: 0 pwd: /tmp";
        assert_eq!(out(&r(), s), s);
    }

    #[test]
    fn mac_inside_predictable_interface_names_is_redacted_consistently() {
        let red = r();
        let o = out(
            &red,
            "enx00e04c680123: renamed from eth0; wlx00e04c680123 up; mac 00:e0:4c:68:01:23; enp3s0 and wlp2s0 stay",
        );
        assert!(!o.contains("00e04c680123"), "{o}");
        assert_eq!(o.matches("<mac-1>").count(), 3, "all three spellings share one placeholder: {o}");
        assert!(o.contains("enp3s0") && o.contains("wlp2s0"), "{o}");
        assert_eq!(red.counts().unique(RedactionCategory::MacAddress), 1);
    }

    #[test]
    fn placeholder_lookalikes_that_this_module_did_not_issue_are_redacted() {
        let o = out(&r(), "password=<hunter-2> token=<secret-1> mac=<mac-7>");
        assert!(!o.contains("hunter"), "{o}");
        assert!(o.contains("token=<secret-1>") && o.contains("mac=<mac-7>"), "own placeholders are left alone: {o}");
    }

    #[test]
    fn systemd_template_units_are_not_emails() {
        let s = "Started user@1000.service. getty@tty1.service ... wg-quick@wg0.service failed; sshd@2-1.2.3.4:22.socket; systemd-fsck@dev-sda1.service";
        let o = out(&r(), s);
        assert!(!o.contains("<email"), "{o}");
        assert!(out(&r(), "mail bob@example.org now").contains("<email-1>"));
        assert!(out(&r(), "mail bob@service.example.org now").contains("<email-1>"));
    }

    #[test]
    fn ssid_word_without_separator_is_prose_not_a_name() {
        let s = "SSID scan results: 5 networks found, retry";
        let o = out(&r(), s);
        assert!(o.contains("retry") && o.contains("scan results"), "{o}");
        let o = out(&r(), "wpa: SSID 'Neighbour' ssid=Home Net 5G\nnext line");
        assert!(leaks(&o, &["Neighbour", "Home Net"]).is_empty() && o.contains("next line"), "{o}");
    }

    #[test]
    fn token_counts_are_not_secrets_but_token_values_are() {
        let s = "tokens: 4096 max_tokens=8192 prompt_tokens=12";
        assert_eq!(out(&r(), s), s);
        let o = out(&r(), "token=123456 access_tokens=abcdef12 refresh_token: zz9");
        assert!(leaks(&o, &["123456", "abcdef12", "zz9"]).is_empty(), "{o}");
        let o = out(&r(), "pin token=00112233");
        assert!(!o.contains("00112233"), "all-digit secrets still redacted: {o}");
    }

    #[test]
    fn home_path_rule_needs_a_path_start() {
        let s = "https://example.com/media/images/logo.png and /usr/share/media/x and a.b/home/x";
        assert_eq!(out(&r(), s), s);
        for (s, planted) in [
            ("PATH=/usr/bin:/home/robin/bin", "robin"),
            ("see file:///home/robin/doc", "robin"),
            ("cd '/home/robin' && x (/run/media/robin/Games)", "robin"),
            ("rel ../../home/robin/x", "robin"),
        ] {
            let o = out(&r(), s);
            assert!(!o.contains(planted), "{s} -> {o}");
        }
    }

    #[test]
    fn hash_digests_are_not_machine_ids() {
        let s = "md5 d41d8cd98f00b204e9800998ecf8427e sha1sum file; checksum=0123456789abcdef0123456789abcdef";
        assert_eq!(out(&r(), s), s);
        assert!(out(&r(), "machine-id 0123456789abcdef0123456789abcdef").contains("<uuid-1>"));
    }

    #[test]
    fn generic_distro_and_account_names_in_context_are_not_redacted_as_words() {
        let red = Redactor::with_context(&RedactionContext::new().with_hostname("fedora").with_username("deck"));
        let s = "PRETTY_NAME=\"Fedora Linux 41\" steam deck controller";
        assert_eq!(red.redact(s), s);
        // A distinctive name still is redacted.
        let red = Redactor::with_context(&RedactionContext::new().with_hostname("tuxbox").with_username("carolina"));
        let o = out(&red, "tuxbox: carolina logged in");
        assert!(leaks(&o, &["tuxbox", "carolina"]).is_empty(), "{o}");
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(64))]

        #[test]
        fn planted_values_under_json_keys_never_leak(
            val in token("[A-Za-z0-9]", 8..=20),
            key in prop::sample::select(vec!["password", "Password", "api_key", "apiKey", "client_secret", "access_token", "serial", "serial_number", "hostname", "ssid", "user", "username", "login", "authorization"]),
            depth in 0_usize..4,
        ) {
            let mut v = serde_json::json!({ key: val.clone() });
            for _ in 0..depth {
                v = serde_json::json!({"wrap": [v, {"other": 1}]});
            }
            let o = Redactor::new().redact_json(&v).to_string();
            prop_assert!(!o.contains(&val), "{o}");
        }

        #[test]
        fn planted_values_under_json_keys_also_numbers(n in 10_000_000_u64..99_999_999, key in prop::sample::select(vec!["password", "secret", "token", "serial"])) {
            let o = Redactor::new().redact_json(&serde_json::json!({ key: n })).to_string();
            prop_assert!(!o.contains(&n.to_string()), "{o}");
        }

        #[test]
        fn planted_ipv6_after_label_never_leaks(g in prop::collection::vec(0x1000_u16..0xffff, 3), label in prop::sample::select(vec!["addr", "src", "dst", "via", "inet6 addr"])) {
            let ip = format!("2001:{:x}:{:x}::{:x}", g[0], g[1], g[2]);
            let o = Redactor::new().redact(&format!("{label}:{ip}/64 up")).into_owned();
            prop_assert!(!o.contains(&ip), "{o}");
        }
    }
}

/// Regression tests for the release-gate security findings (drive serials and UUIDs in device and unit names,
/// Wi-Fi names, placeholder stability, other accounts in sudo/PAM/polkit lines).
#[cfg(test)]
mod gate_tests {
    use super::*;
    use proptest::prelude::*;

    fn out(red: &Redactor, s: &str) -> String {
        red.redact(s).into_owned()
    }

    const UDISKS: &str = "Error performing housekeeping for drive /org/freedesktop/UDisks2/drives/Samsung_SSD_970_EVO_Plus_1TB_S4EWNX0M999999: Error updating SMART data";
    const BYID_UNIT: &str = r"Timed out waiting for device dev-disk-by\x2did-ata\x2dSamsung_SSD_860_EVO_1TB_S3Z9NB0K123456X\x2dpart1.device";
    const UUID_UNIT: &str = r"Found device dev-disk-by\x2duuid-3f1d2c4b\x2d1111\x2d2222\x2d3333\x2d444455556666.device and systemd-cryptsetup@luks\x2d3f1d2c4b\x2d1111\x2d2222\x2d3333\x2d444455556666.service";

    #[test]
    fn udisks_object_paths_do_not_leak_the_drive_serial() {
        let o = out(&Redactor::new(), UDISKS);
        assert!(!o.contains("S4EWNX0M999999"), "{o}");
        assert!(o.contains("/org/freedesktop/UDisks2/drives/<serial-1>: Error updating"), "{o}");
        // With the serial known as a literal only the serial goes: the model stays readable.
        let red = Redactor::with_context(&RedactionContext::new().with_serial("S4EWNX0M999999"));
        let o = out(&red, UDISKS);
        assert!(!o.contains("S4EWNX0M999999"), "{o}");
        assert!(o.contains("drives/Samsung_SSD_970_EVO_Plus_1TB_<serial-1>:"), "{o}");
    }

    #[test]
    fn systemd_escaped_by_id_unit_names_do_not_leak_the_drive_serial() {
        let o = out(&Redactor::new(), BYID_UNIT);
        assert!(!o.contains("S3Z9NB0K123456X"), "{o}");
        assert!(o.starts_with("Timed out waiting for device "), "{o}");
        assert!(o.ends_with(r"<serial-1>\x2dpart1.device"), "the part and the unit suffix stay: {o}");
        let red = Redactor::with_context(&RedactionContext::new().with_serial("S3Z9NB0K123456X"));
        let o = out(&red, BYID_UNIT);
        assert!(!o.contains("S3Z9NB0K123456X"), "{o}");
        assert!(o.contains("Samsung_SSD_860_EVO_1TB_<serial-1>"), "{o}");
    }

    #[test]
    fn systemd_escaped_uuid_and_luks_unit_names_do_not_leak_the_uuid() {
        let o = out(&Redactor::new(), UUID_UNIT);
        assert!(!o.contains("3f1d2c4b") && !o.contains("444455556666"), "{o}");
        // One filesystem UUID, one placeholder, wherever it appears.
        assert_eq!(o.matches("<uuid-1>").count(), 2, "{o}");
        assert!(o.contains("dev-disk-by") && o.contains("systemd-cryptsetup@luks"), "{o}");
        let plain = out(&Redactor::new(), "x 3f1d2c4b-1111-2222-3333-444455556666 y");
        assert_eq!(plain, "x <uuid-1> y");
    }

    #[test]
    fn an_escaped_and_a_plain_spelling_of_one_value_share_a_placeholder() {
        let red = Redactor::new();
        let o = out(
            &red,
            r"a 3f1d2c4b-1111-2222-3333-444455556666 b dev-disk-by\x2duuid-3F1D2C4B\x2d1111\x2d2222\x2d3333\x2d444455556666.device c /dev/disk/by-uuid/3f1d2c4b-1111-2222-3333-444455556666",
        );
        assert_eq!(o.matches("<uuid-1>").count(), 3, "{o}");
        assert!(!o.contains("<uuid-2>"), "{o}");
    }

    #[test]
    fn one_serial_has_one_placeholder_in_every_spelling() {
        let serial = "S3Z9NB0K123456X";
        let red = Redactor::with_context(&RedactionContext::new().with_serial(serial));
        let o = out(
            &red,
            &format!(
                "bare {serial} | serial={serial} | /dev/disk/by-id/ata-Samsung_SSD_860_EVO_1TB_{serial}-part1 | dev-disk-by\\x2did-ata\\x2dSamsung_SSD_860_EVO_1TB_{serial}\\x2dpart1.device | /org/freedesktop/UDisks2/drives/Samsung_SSD_860_EVO_1TB_{serial} | glued 1TB{serial}"
            ),
        );
        assert!(!o.contains(serial), "{o}");
        assert_eq!(o.matches("<serial-1>").count(), 6, "{o}");
        assert!(!o.contains("<serial-2>"), "{o}");
        assert_eq!(red.counts().unique(RedactionCategory::SerialNumber), 1, "{o}");
    }

    #[test]
    fn serial_literals_match_inside_underscore_and_dash_joined_tokens_but_short_ones_keep_their_edges() {
        let red = Redactor::with_context(&RedactionContext::new().with_serial("S4EWNX0M999999").with_serial("AB12"));
        let o = out(&red, "x_S4EWNX0M999999_y -S4EWNX0M999999- aS4EWNX0M999999b AB12 _AB12_ xAB12 AB123");
        assert!(!o.contains("S4EWNX0M999999"), "{o}");
        assert_eq!(o, "x_<serial-1>_y -<serial-1>- a<serial-1>b <serial-2> _<serial-2>_ xAB12 AB123");
    }

    #[test]
    fn by_uuid_names_of_every_shape_are_redacted() {
        let o = out(
            &Redactor::new(),
            "mount /dev/disk/by-uuid/1A2B-3C4D and /dev/disk/by-partuuid/a1b2c3d4-02 and dev-disk-by\\x2dpartuuid-a1b2c3d4\\x2d02.device",
        );
        assert!(!o.contains("1A2B") && !o.contains("a1b2c3d4"), "{o}");
    }

    #[test]
    fn device_and_unit_lookalikes_stay_visible() {
        let red = Redactor::new();
        let s = "pci 0000:03:00.0 [1022:1483] ata1.00: configured for UDMA/133 nvme0n1p1 0x8086 [ 1234.567890] kernel: v6.12.1-201.fc41.x86_64 \
                 dev-disk-by\\x2dpath-pci\\x2d0000:03:00.0\\x2dnvme\\x2d1.device /org/freedesktop/UDisks2/block_devices/sda1 /org/freedesktop/UDisks2/drives/QEMU_HARDDISK \
                 systemd-fsck@dev-disk-by\\x2dlabel-EFI.service sha256 e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855 sda_part1 user@1000.service";
        assert_eq!(out(&red, s), s);
        assert_eq!(red.counts().total(), 0);
    }

    #[test]
    fn a_digest_is_not_carved_into_machine_ids() {
        let o = out(
            &Redactor::new(),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855 and 0123456789abcdef0123456789abcdef0",
        );
        assert!(!o.contains("<uuid"), "{o}");
    }

    #[test]
    fn name_captures_never_swallow_sentence_punctuation() {
        let red = Redactor::new();
        let o = out(
            &red,
            "New session 3 of user bobby. | session opened for user bobby(uid=1001) | Removed session 3 of user bobby (x) | of user bobby, then | by user bobby; done | user=bobby: ok | user=bobby- end",
        );
        assert!(!o.contains("bobby"), "{o}");
        assert_eq!(o.matches("<user-1>").count(), 7, "{o}");
        assert!(!o.contains("<user-2>"), "one account, one placeholder: {o}");
        assert!(o.contains("<user-1>. |") && o.contains("<user-1>, then") && o.contains("<user-1>; done"), "{o}");
        // A literal and the pattern agree.
        let red = Redactor::with_context(&RedactionContext::new().with_username("robinq"));
        let o = out(&red, "login robinq | New session 3 of user robinq.");
        assert_eq!(o, "login <user-1> | New session 3 of user <user-1>.");
    }

    #[test]
    fn hostname_captures_do_not_swallow_a_trailing_period_either() {
        let red = Redactor::new();
        let o = out(&red, "Static hostname: myhost.lan. then hostname=myhost.lan");
        assert_eq!(o, "Static hostname: <host-1>. then hostname=<host-1>");
    }

    #[test]
    fn sudo_lines_redact_the_invoking_user_but_not_root_and_not_the_working_directory() {
        let red = Redactor::new();
        let o = out(&red, "   bobbyplant : TTY=pts/0 ; PWD=/srv ; USER=root ; COMMAND=/usr/bin/ls");
        assert_eq!(o, "   <user-1> : TTY=pts/0 ; PWD=/srv ; USER=root ; COMMAND=/usr/bin/ls");
        assert_eq!(red.counts().occurrences(RedactionCategory::Secret), 0);
        let o = out(
            &red,
            "sudo[4242]:   bobbyplant : 3 incorrect password attempts ; TTY=pts/1 ; PWD=/home/bobbyplant/work ; USER=carolx ; COMMAND=/bin/true",
        );
        assert!(!o.contains("bobbyplant") && !o.contains("carolx"), "{o}");
        assert!(o.contains("PWD=<home-1>/work"), "home path inside PWD is redacted as a path: {o}");
        assert!(o.contains("USER=<user-2>"), "{o}");
        // `pwd=` as a credential key is still a secret; `PWD=/srv` is not.
        assert_eq!(out(&red, "connect pwd=hunter22x now"), "connect pwd=<secret-1> now");
        assert_eq!(out(&red, "PWD=/srv"), "PWD=/srv");
    }

    #[test]
    fn pam_polkit_su_and_login_lines_redact_account_names() {
        let red = Redactor::new();
        let o = out(
            &red,
            "pam_unix(sudo:session): session opened for user root(uid=0) by bobbyplant(uid=1000)\n\
             Operator of unix-session /org/freedesktop/login1/session/_32 successfully authenticated as unix-user:carolx to gain TEMPORARY authority\n\
             (to root) davidx on pts/2\n\
             login: ROOT LOGIN ON tty1 BY erinx\n\
             authentication failure; logname=frankx uid=1000 euid=0 tty=/dev/pts/0 ruser=frankx rhost=  user=root",
        );
        for leak in ["bobbyplant", "carolx", "davidx", "erinx", "frankx"] {
            assert!(!o.contains(leak), "{leak} leaked: {o}");
        }
        assert!(
            o.contains("for user root(uid=0)") && o.contains("(to root)") && o.contains("user=root"),
            "root stays: {o}"
        );
        assert!(o.contains("logname=<user-"), "{o}");
    }

    /// Release-gate re-check: an empty account value used to swallow the next key (`ruser= rhost=` became two fake
    /// accounts), `passwd:` inside `pam_unix(...)` was taken for a secret key, and other accounts leaked.
    #[test]
    fn pam_account_rules_keep_the_keys_and_catch_the_other_account_forms() {
        let red = Redactor::new();
        let o = out(
            &red,
            "pam_unix(sshd:auth): authentication failure; logname= uid=0 euid=0 tty=ssh ruser= rhost=203.0.113.5  user=bobbyplant",
        );
        for key in ["logname= uid=0 euid=0 tty=ssh ruser= rhost=", " user=<user-"] {
            assert!(o.contains(key), "{key}: {o}");
        }
        assert!(!o.contains("bobbyplant") && !o.contains("203.0.113.5"), "{o}");
        assert_eq!(o.matches("<user-").count(), 1, "one account, one placeholder: {o}");

        let o = out(&red, "pam_unix(passwd:chauthtok): password changed for bobbyplant");
        assert!(o.starts_with("pam_unix(passwd:chauthtok): password changed for <user-"), "{o}");

        let o = out(&red, "useradd[812]: new user: name=bobbyplant, UID=1001, GID=1001, home=/home/bobbyplant");
        assert!(o.contains("new user: name=<user-"), "{o}");
        assert!(!o.contains("bobbyplant"), "{o}");

        let o = out(&red, "sshd[9]: Invalid user adminplant from 203.0.113.9 port 4444");
        assert!(!o.contains("adminplant"), "{o}");
        assert!(o.contains("Invalid user <user-") && o.contains(" from "), "{o}");

        let o = out(&red, "gkr-pam: unlocked login keyring for bobbyplant");
        assert!(!o.contains("bobbyplant") && o.contains("login keyring"), "{o}");
        // Unrelated prose stays.
        let o = out(&red, "gkr-pam: the gnome-keyring-daemon started properly and unlocked the keyring");
        assert!(o.contains("started properly") && !o.contains("<user-"), "{o}");
        let o = out(&red, "pam_unix(sudo:session): session opened for user root(uid=0) by (uid=0)");
        assert!(o.contains("user root(uid=0)"), "root stays: {o}");
    }

    /// Release-gate re-check: the UDisks2 rule swallowed a sentence-final period, and one serial got a different
    /// placeholder in each spelling when no inventory literal was known.
    #[test]
    fn a_drive_serial_keeps_one_placeholder_without_a_known_literal_and_a_final_period_stays() {
        let red = Redactor::new();
        let a = out(&red, "drive /org/freedesktop/UDisks2/drives/Samsung_SSD_970_EVO_Plus_1TB_S4EWNX0M999999 gone");
        let b = out(&red, "drive /org/freedesktop/UDisks2/drives/Samsung_SSD_970_EVO_Plus_1TB_S4EWNX0M999999.");
        assert!(a.ends_with("drives/<serial-1> gone"), "{a}");
        assert_eq!(b, "drive /org/freedesktop/UDisks2/drives/<serial-1>.", "{b}");
        let o = out(
            &red,
            "Unit dev-disk-by\\x2did-ata\\x2dSamsung_SSD_860_EVO_1TB_S3Z9NB0K123456X.device\n\
             /dev/disk/by-id/ata-Samsung_SSD_860_EVO_1TB_S3Z9NB0K123456X-part1\n\
             smartd[1]: Device: /dev/sda [SAT], S/N:S3Z9NB0K123456X",
        );
        assert!(!o.contains("S3Z9NB0K123456X"), "{o}");
        assert_eq!(o.matches("<serial-2>").count(), 3, "{o}");
    }

    /// Re-check 2: the account-key rule ate PAM `service:facility` tags (`login:auth`), invented accounts from
    /// `LOGIN`, rewrote `--user=` arguments, and other accounts leaked from login, su, sshd, PAM and audit lines.
    #[test]
    fn pam_service_tags_stay_and_the_remaining_account_forms_are_redacted() {
        let red = Redactor::new();
        let o = out(
            &red,
            "pam_unix(login:auth): authentication failure; logname=LOGIN uid=0 euid=0 tty=tty2 ruser= rhost=  user=bobbyplant",
        );
        assert!(o.starts_with("pam_unix(login:auth): authentication failure; logname=LOGIN uid=0 euid=0 tty=tty2 ruser= rhost=  user=<user-"), "{o}");
        for kept in [
            "pam_unix(login:account): account root has expired",
            "pam_systemd(login:session): Failed to create session",
            "pam_unix(systemd-user:session): session opened for user root(uid=0) by LOGIN(uid=0)",
            "   deploy : TTY=pts/0 ; PWD=/srv ; USER=root ; COMMAND=/usr/bin/mysqld --user=mysql",
        ] {
            let o = out(&red, kept);
            for part in ["login:account", "login:session", "systemd-user:session", "by LOGIN(uid=0)", "--user=mysql"] {
                if kept.contains(part) {
                    assert!(o.contains(part), "{part} must stay: {o}");
                }
            }
        }
        for (line, name) in [
            ("login[512]: FAILED LOGIN 1 FROM tty2 FOR bobbyplant, Authentication failure", "bobbyplant"),
            ("su: (to bobbyplant) root on pts/3", "bobbyplant"),
            (
                "sshd[7]: error: maximum authentication attempts exceeded for bobbyplant from 203.0.113.4 port 22 ssh2",
                "bobbyplant",
            ),
            ("pam_unix(sshd:auth): auth could not identify password for [bobbyplant]", "bobbyplant"),
            ("pam_unix(login:account): account bobbyplant has expired (account expired)", "bobbyplant"),
            (
                r#"audit[1]: USER_AUTH pid=1 uid=0 auid=4294967295 msg='op=PAM:authentication acct="bobbyplant" exe="/usr/bin/sshd"'"#,
                "bobbyplant",
            ),
            ("audit[1]: USER_LOGIN acct=bobbyplant exe=/usr/sbin/sshd", "bobbyplant"),
        ] {
            let o = out(&red, line);
            assert!(!o.contains(name), "{name} leaked: {o}");
        }
        let o = out(&red, "audit[1]: USER_LOGIN acct=root exe=/usr/sbin/sshd");
        assert!(o.contains("acct=root"), "{o}");
    }

    /// Re-check 2: an IPv6 address glued to a unit name by `@` or `-` was not redacted.
    #[test]
    fn an_ipv6_address_in_a_unit_instance_name_is_redacted() {
        let red = Redactor::new();
        for text in [
            "x@2001:db8:abcd:12::77.service",
            "sshd@7-2001:db8:1::5:22-2001:db8:abcd:12::77:51234.service",
            "connect to 2001:db8:abcd:12::77:51234 failed",
        ] {
            let o = out(&red, text);
            assert!(!o.contains("2001:db8"), "{text} -> {o}");
        }
        let o = out(&red, "x@2001:db8:abcd:12::77.service");
        assert!(o.ends_with(".service") && o.contains("<ip6-"), "{o}");
        // Not addresses: a clock time, a MAC-like run and a plain word stay.
        assert_eq!(out(&red, "at 12:34:56 on sshd@host.service"), "at 12:34:56 on sshd@host.service");
    }

    #[test]
    fn network_manager_connection_names_are_redacted_and_learned() {
        let red = Redactor::new();
        let o = out(&red, "device (wlp3s0): Activation: failed for connection 'HomeNetPlanted'");
        assert_eq!(o, "device (wlp3s0): Activation: failed for connection '<ssid-1>'");
        // Learned: the bare name elsewhere (no quotes, no keyword) is gone as well, in later texts...
        let o = out(&red, "dhcp4 (wlp3s0): state changed for HomeNetPlanted and HomeNetPlanted_5G");
        assert!(!o.contains("HomeNetPlanted"), "{o}");
        // ... and within the very text that names it, even when the bare occurrence comes first.
        let red = Redactor::new();
        let o = out(&red, "roaming to OtherNetPlanted. Auto-activating connection 'OtherNetPlanted'");
        assert!(!o.contains("OtherNetPlanted"), "{o}");
        assert_eq!(o.matches("<ssid-1>").count(), 2, "{o}");
    }

    #[test]
    fn wifi_log_phrases_of_other_daemons_are_redacted() {
        let red = Redactor::new();
        let o = out(
            &red,
            "wlan0: Trying to associate with SSID 'CafeNetPlanted'\n\
             CTRL-EVENT-SSID-TEMP-DISABLED id=0 ssid=\"GuestPlantedNet\" auth_failures=1\n\
             NetworkManager: Connected to wireless network 'LoftPlantedNet'.  Scheduling DHCP\n\
             (wifi) access point 'AirportPlantedNet' has security, but secrets are required.\n\
             iwd: Connected to network \"IwdPlantedNet\"",
        );
        for leak in ["CafeNetPlanted", "GuestPlantedNet", "LoftPlantedNet", "AirportPlantedNet", "IwdPlantedNet"] {
            assert!(!o.contains(leak), "{leak} leaked: {o}");
        }
    }

    #[test]
    fn generic_connection_and_interface_names_are_not_wifi_names() {
        let red = Redactor::new();
        let s = "Activation: starting connection 'Wired connection 1' device (eth0): connection 'docker0' network 'lo' to network \"eth0\" Ethernet controller";
        assert_eq!(out(&red, s), s);
        // A generic word in a log phrase is redacted where it stands but never becomes a literal.
        let o = out(&red, "connection 'Ethernet' up");
        assert_eq!(o, "connection '<ssid-1>' up");
        assert_eq!(out(&red, "Intel Ethernet controller"), "Intel Ethernet controller");
        assert_eq!(out(&red, "ssid scan results"), "ssid scan results");
    }

    #[test]
    fn learning_sees_json_strings_and_keys_before_any_is_replaced() {
        let red = Redactor::new();
        let v = serde_json::json!({"a": "uses LaterNetPlanted here", "b": {"message": "connection 'LaterNetPlanted' failed"}});
        let o = red.redact_json(&v).to_string();
        assert!(!o.contains("LaterNetPlanted"), "{o}");
        // An inventory value under an `ssid` key is a literal for later text.
        let red = Redactor::new();
        let _ = red.redact_json(&serde_json::json!({"network": {"ssid": "InventoryNetPlanted"}}));
        assert!(!out(&red, "joined InventoryNetPlanted today").contains("InventoryNetPlanted"));
        let _ = red.redact_json(&serde_json::json!({"drives": [{"serial": "SERIALPLANTED99"}]}));
        assert!(!out(&red, "drive SERIALPLANTED99 failed").contains("SERIALPLANTED99"));
    }

    #[test]
    fn extend_context_adds_literals_without_renumbering() {
        let red = Redactor::new();
        assert_eq!(out(&red, "a 93.184.216.34"), "a <ip4-1>");
        assert!(red.extend_context(&RedactionContext::new().with_serial("LATEPLANTED77").with_ssid("LateNetPlanted")));
        assert!(!red.extend_context(&RedactionContext::new().with_serial("LATEPLANTED77")), "nothing new");
        let o = out(&red, "b 8.8.4.4 serial=LATEPLANTED77 and LATEPLANTED77 on LateNetPlanted, 93.184.216.34");
        assert_eq!(o, "b <ip4-2> serial=<serial-1> and <serial-1> on <ssid-1>, <ip4-1>");
        assert!(red.context().serials.contains(&"LATEPLANTED77".to_string()));
    }

    #[test]
    fn detect_reads_drive_usb_and_nvme_serials_and_saved_wifi_profiles_from_a_fixture() {
        let d = tempfile::tempdir().unwrap();
        let root = SysRoot::new(d.path());
        for (p, v) in [
            ("/sys/block/sda/device/serial", "WD-WCC4E1234567\n"),
            ("/sys/block/nvme0n1/wwid", "eui.0025385b21400000\n"),
            ("/sys/class/nvme/nvme0/serial", "S4EWNX0M999999\n"),
            ("/sys/bus/usb/devices/1-1/serial", "USBSERIAL0001\n"),
            ("/sys/block/sdb/device/serial", "unknown\n"),
            ("/etc/NetworkManager/system-connections/PlantedHomeWifi.nmconnection", "[connection]\n"),
            ("/etc/NetworkManager/system-connections/Wired connection 1.nmconnection", "[connection]\n"),
        ] {
            let f = root.path(p);
            std::fs::create_dir_all(f.parent().unwrap()).unwrap();
            std::fs::write(f, v).unwrap();
        }
        let ctx = RedactionContext::detect(&root);
        for want in ["WD-WCC4E1234567", "eui.0025385b21400000", "S4EWNX0M999999", "USBSERIAL0001"] {
            assert!(ctx.serials.iter().any(|s| s == want), "{want} missing: {ctx:?}");
        }
        assert!(!ctx.serials.iter().any(|s| s == "unknown"), "{ctx:?}");
        assert_eq!(ctx.ssids, vec!["PlantedHomeWifi".to_string()], "{ctx:?}");
        let red = Redactor::with_context(&ctx);
        let o = out(&red, &format!("{UDISKS} {BYID_UNIT} on PlantedHomeWifi"));
        assert!(!o.contains("S4EWNX0M999999") && !o.contains("PlantedHomeWifi"), "{o}");
    }

    #[test]
    fn identifiers_are_collected_from_an_inventory_snapshot() {
        let ctx = RedactionContext::from_inventory_json(&serde_json::json!({
            "drives": [
                {"name": "sda", "serial": {"Value": "WD-WCC4E1234567"}, "wwid": {"Value": "naa.5000c500a1b2c3d4"}, "model": {"Value": "WDC WD10"}},
                {"name": "sdb", "serial": {"Unavailable": {"kind": "PermissionDenied", "detail": "Permission denied"}}}
            ],
            "usb": [{"serial": {"Value": "USBSERIAL0001"}, "product": {"Value": "Flash"}}],
            "board": {"product_serial": {"Value": "BOARDSERIAL42"}},
            "identity": {"ssid": "InventoryNetPlanted", "hostname": {"Value": "plantedbox"}}
        }));
        for want in ["WD-WCC4E1234567", "naa.5000c500a1b2c3d4", "USBSERIAL0001", "BOARDSERIAL42"] {
            assert!(ctx.serials.iter().any(|s| s == want), "{want}: {ctx:?}");
        }
        assert!(!ctx.serials.iter().any(|s| s.contains("Permission") || s == "WDC WD10"), "{ctx:?}");
        assert_eq!(ctx.ssids, vec!["InventoryNetPlanted".to_string()]);
        assert!(ctx.hostnames.is_empty(), "host names come from the session identity record");
    }

    #[test]
    fn escape_and_literal_floods_run_in_linear_time() {
        use std::time::{Duration, Instant};
        let mut ctx = RedactionContext::new();
        for i in 0..300 {
            ctx.serials.push(format!("SERIAL{i:04}XYZ"));
            ctx.ssids.push(format!("NetName{i:04}"));
        }
        let red = Redactor::with_context(&ctx);
        let n = 200_000;
        let inputs: Vec<(&str, String)> = vec![
            ("x2d flood", "\\x2d".repeat(n / 4)),
            ("x escapes w/o hex", "\\x".repeat(n / 2)),
            ("unterminated connection quote", "connection '".repeat(n / 12)),
            ("unterminated connection quote long", format!("connection '{}", "a".repeat(n))),
            ("by-id flood", "dev-disk-by\\x2did-".repeat(n / 18)),
            ("udisks flood", "/org/freedesktop/UDisks2/drives/".repeat(n / 32)),
            ("underscore runs around a serial", "_SERIAL0001XYZ_".repeat(n / 15)),
            ("serial prefix flood", "SERIAL000".repeat(n / 9)),
            ("ssid prefix flood", "NetName000".repeat(n / 10)),
            ("hex runs", "0123456789abcdef".repeat(n / 16)),
            ("uuid-ish flood", "3f1d2c4b-1111-2222-3333-4444555566667 ".repeat(n / 38)),
            ("sudo shape", " : TTY=".repeat(n / 7)),
            ("sudo shape 2", format!("{} : ", "a".repeat(n))),
            ("user phrase flood", "of user a.".repeat(n / 10)),
            ("underscore soup", "a_-".repeat(n / 3)),
        ];
        for (name, s) in inputs {
            let t = Instant::now();
            let _ = red.redact(&s);
            red.learn_text(&s);
            let d = t.elapsed();
            assert!(d < Duration::from_secs(20), "{name} took {d:?}");
        }
    }

    fn name_strategy() -> impl Strategy<Value = String> {
        "[a-z][a-z0-9]{3,10}"
    }

    proptest! {
        #[test]
        fn one_user_one_placeholder_whatever_punctuation_follows(
            name in name_strategy(),
            p1 in prop::sample::select(vec![".", ",", ";", ":", ")", "'", "\"", "!", "?", " (x)", "(uid=1001)", "-", "..", " "]),
            p2 in prop::sample::select(vec![".", ",", ";", ":", ")", "'", "\"", "!", "?", " (x)", "(uid=1001)", "-", "..", " "]),
        ) {
            let red = Redactor::new();
            let a = red.redact(&format!("New session 3 of user {name}{p1}")).into_owned();
            let b = red.redact(&format!("session opened for user {name}{p2}")).into_owned();
            let c = red.redact(&format!("Removed session 3 of user {name}")).into_owned();
            prop_assert!(!a.contains(&name) && !b.contains(&name) && !c.contains(&name), "{a} | {b} | {c}");
            prop_assert_eq!(red.counts().unique(RedactionCategory::Username), 1, "{} | {} | {}", a, b, c);
            prop_assert!(a.starts_with("New session 3 of user <user-1>"), "{}", a);
            prop_assert!(a.ends_with(p1), "punctuation is kept: {}", a);
        }

        #[test]
        fn a_planted_serial_never_leaks_in_device_names(
            serial in "[A-Z0-9]{9,16}",
            model in "[A-Za-z]{3,8}_[A-Z]{3}_[0-9]{3}",
            shape in 0_usize..5,
            known in any::<bool>(),
        ) {
            prop_assume!(serial.bytes().any(|b| b.is_ascii_digit()));
            let ctx = if known { RedactionContext::new().with_serial(serial.clone()) } else { RedactionContext::new() };
            let red = Redactor::with_context(&ctx);
            let text = match shape {
                0 => format!("drive /org/freedesktop/UDisks2/drives/{model}_{serial}: failed"),
                1 => format!("device dev-disk-by\\x2did-ata\\x2d{model}_{serial}\\x2dpart1.device timed out"),
                2 => format!("link /dev/disk/by-id/nvme-{model}_{serial}-part2 gone"),
                3 => format!("serial={serial} again"),
                _ => format!("dev-disk-by\\x2did-ata\\x2d{model}_{serial}.device"),
            };
            let o = red.redact(&text).into_owned();
            prop_assert!(!o.contains(&serial), "{}", o);
        }
    }
}
