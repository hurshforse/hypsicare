//! The redaction policy: one source for everything that removes identifiers before text leaves the machine.
//!
//! The policy is edited in Settings > Privacy and stored in the `[privacy]` table of `config.toml`. The
//! shell keeps the current policy in a [`PrivacyHandle`] ([`crate::state::AppState::privacy`]); Settings
//! replaces it after a successful save, and Export, the AI-access preview and every "Copy as Markdown" read
//! it from there at the moment they run, so a change takes effect without restarting anything.
//!
//! # What `hypsicare-mcp` takes from it
//!
//! Nothing. The MCP server builds its own redactor from this machine's names and the patterns every
//! redactor knows, and always masks every address except loopback; a grant (`sharing.json`) has no field for
//! a policy and rejects unknown fields. Whether the server redacts at all is each grant's own setting
//! (`hypsicare_mcp::grants::Redaction`). [`PrivacyPolicy::mcp_gap`] and [`MCP_LIMITATION`] say so, and the
//! AI-access preview shows what the MCP server really applies, never the stricter policy of exports.

use hypsicare_core::{IpPolicy, Missing, Paths, RedactionContext, Redactor};
use parking_lot::Mutex;
use std::sync::Arc;

/// The sentence Settings and AI access show: what AI clients get compared to the policy.
pub const MCP_LIMITATION: &str = "AI clients connect through hypsicare-mcp, which does not read this policy in this version. For a grant that hides identifying details, it removes this machine's own names and everything that looks like an identifier, and masks every address except loopback; for other grants it shows them as recorded. The names you add here, and keeping private addresses readable, apply to exports and to Copy as Markdown only.";

/// The redaction policy: how IP addresses are treated and which extra names are always removed.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PrivacyPolicy {
    /// What to do with private and link-local addresses.
    pub ip: IpPolicy,
    /// Host names to remove wherever they appear, besides this machine's own.
    pub hostnames: Vec<String>,
    /// User names to remove, besides the current user.
    pub usernames: Vec<String>,
    /// Wi-Fi network names to remove.
    pub ssids: Vec<String>,
}

/// What a policy asks for that `hypsicare-mcp` does not do.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct McpGap {
    /// The extra names (host, user and Wi-Fi) the MCP server does not know.
    pub extra_names: Vec<String>,
    /// The policy keeps private addresses readable; the MCP server masks them.
    pub keeps_private_addresses: bool,
}

impl McpGap {
    /// `true` when the MCP server does everything the policy asks.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.extra_names.is_empty() && !self.keeps_private_addresses
    }
}

fn ip_policy_name(p: IpPolicy) -> &'static str {
    match p {
        IpPolicy::MaskAll => "mask_all",
        IpPolicy::KeepNonPublic => "keep_non_public",
    }
}

impl PrivacyPolicy {
    /// The detected identity of the machine plus the user's extra names.
    #[must_use]
    pub fn context(&self, detected: &RedactionContext) -> RedactionContext {
        let mut c = detected.clone();
        c.hostnames.extend(self.hostnames.iter().cloned());
        c.usernames.extend(self.usernames.iter().cloned());
        c.ssids.extend(self.ssids.iter().cloned());
        c
    }

    /// A redactor that applies this policy on top of `detected`.
    #[must_use]
    pub fn redactor(&self, detected: &RedactionContext) -> Redactor {
        Redactor::with_context(&self.context(detected)).with_ip_policy(self.ip)
    }

    /// Makes an export's redaction policy follow this one: the extra names join the request's context and
    /// the address treatment is replaced. `enabled` is left as the caller set it.
    pub fn apply_to(&self, r: &mut hypsicare_report::RedactionPolicy) {
        r.context = self.context(&r.context);
        r.ip_policy = self.ip;
    }

    /// What this policy asks for that `hypsicare-mcp` does not do (see the module documentation).
    #[must_use]
    pub fn mcp_gap(&self) -> McpGap {
        let mut extra_names: Vec<String> =
            self.hostnames.iter().chain(&self.usernames).chain(&self.ssids).cloned().collect();
        extra_names.sort();
        extra_names.dedup();
        McpGap { extra_names, keeps_private_addresses: self.ip == IpPolicy::KeepNonPublic }
    }

    /// The `[privacy]` table for `config.toml`.
    #[must_use]
    pub fn to_table(&self) -> toml::Table {
        let list = |v: &[String]| toml::Value::Array(v.iter().cloned().map(toml::Value::String).collect());
        let mut t = toml::Table::new();
        t.insert("ip_policy".into(), toml::Value::String(ip_policy_name(self.ip).into()));
        t.insert("extra_hostnames".into(), list(&self.hostnames));
        t.insert("extra_usernames".into(), list(&self.usernames));
        t.insert("extra_ssids".into(), list(&self.ssids));
        t
    }

    /// Reads the `[privacy]` table; a key that cannot be read keeps its default and is named in the
    /// returned problem text.
    #[must_use]
    pub fn from_table(t: &toml::Table) -> (Self, Option<String>) {
        let mut p = Self::default();
        let mut problems = Vec::new();
        match t.get("ip_policy").map(toml::Value::as_str) {
            None => {}
            Some(Some("mask_all")) => p.ip = IpPolicy::MaskAll,
            Some(Some("keep_non_public")) => p.ip = IpPolicy::KeepNonPublic,
            Some(_) => problems.push("ip_policy".to_string()),
        }
        for (key, dst) in [
            ("extra_hostnames", &mut p.hostnames),
            ("extra_usernames", &mut p.usernames),
            ("extra_ssids", &mut p.ssids),
        ] {
            match t.get(key) {
                None => {}
                Some(toml::Value::Array(a)) if a.iter().all(toml::Value::is_str) => {
                    *dst = a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect();
                }
                Some(_) => problems.push(key.to_string()),
            }
        }
        let problem = (!problems.is_empty())
            .then(|| format!("[privacy] could not be read for {}; defaults are shown", problems.join(", ")));
        (p, problem)
    }

    /// Reads the policy from `config.toml` under `paths`. A missing file or table is the default policy; a
    /// file that cannot be read or parsed is the default policy too, and the second value says why (the
    /// default is the strictest treatment of addresses, and adds no names).
    #[must_use]
    pub fn load(paths: &Paths) -> (Self, Option<String>) {
        let file = paths.config_file();
        let text = match std::fs::read_to_string(&file) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return (Self::default(), None),
            Err(e) => {
                let why = Missing::from_io(&e, &file.display().to_string());
                return (Self::default(), Some(format!("the privacy policy could not be read ({why})")));
            }
        };
        match text.parse::<toml::Table>() {
            Err(e) => (
                Self::default(),
                Some(format!(
                    "{} is not valid TOML ({}); the default privacy policy is used",
                    file.display(),
                    e.to_string().lines().next().unwrap_or("parse error")
                )),
            ),
            Ok(doc) => match doc.get("privacy") {
                None => (Self::default(), None),
                Some(toml::Value::Table(t)) => Self::from_table(t),
                Some(_) => (Self::default(), Some("[privacy] must be a table; the default policy is used".into())),
            },
        }
    }
}

/// The policy in force, shared by the shell, Settings and every job that redacts. Cloning shares it.
#[derive(Debug, Clone, Default)]
pub struct PrivacyHandle(Arc<Mutex<PrivacyPolicy>>);

impl PrivacyHandle {
    /// A handle holding `policy`.
    #[must_use]
    pub fn new(policy: PrivacyPolicy) -> Self {
        Self(Arc::new(Mutex::new(policy)))
    }

    /// The policy now.
    #[must_use]
    pub fn get(&self) -> PrivacyPolicy {
        self.0.lock().clone()
    }

    /// Replaces the policy (Settings, after a successful save).
    pub fn set(&self, policy: PrivacyPolicy) {
        *self.0.lock() = policy;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy() -> PrivacyPolicy {
        PrivacyPolicy {
            ip: IpPolicy::KeepNonPublic,
            hostnames: vec!["oldbox".into()],
            usernames: vec!["carol".into()],
            ssids: vec!["CafeNet".into()],
        }
    }

    #[test]
    fn the_policy_round_trips_through_its_table_and_the_file() {
        let p = policy();
        assert_eq!(PrivacyPolicy::from_table(&p.to_table()), (p.clone(), None));
        let dir = tempfile::tempdir().expect("tempdir");
        let paths = Paths::under(dir.path());
        std::fs::create_dir_all(paths.config_dir()).expect("mkdir");
        let mut doc = toml::Table::new();
        doc.insert("privacy".into(), toml::Value::Table(p.to_table()));
        std::fs::write(paths.config_file(), toml::to_string_pretty(&doc).expect("toml")).expect("write");
        assert_eq!(PrivacyPolicy::load(&paths), (p, None));
    }

    #[test]
    fn a_missing_or_broken_file_gives_the_strict_default_and_says_why() {
        let dir = tempfile::tempdir().expect("tempdir");
        let paths = Paths::under(dir.path());
        assert_eq!(PrivacyPolicy::load(&paths), (PrivacyPolicy::default(), None));
        std::fs::create_dir_all(paths.config_dir()).expect("mkdir");
        std::fs::write(paths.config_file(), "privacy = [[[").expect("write");
        let (p, why) = PrivacyPolicy::load(&paths);
        assert_eq!(p, PrivacyPolicy::default());
        assert!(why.is_some_and(|w| w.contains("not valid TOML")));
        std::fs::write(paths.config_file(), "[privacy]\nip_policy = \"everything\"\n").expect("write");
        let (p, why) = PrivacyPolicy::load(&paths);
        assert_eq!(p.ip, IpPolicy::MaskAll, "an unknown address treatment never loosens the default");
        assert!(why.is_some_and(|w| w.contains("ip_policy")));
    }

    #[test]
    fn an_export_request_follows_the_policy() {
        let mut r = hypsicare_report::RedactionPolicy::default();
        policy().apply_to(&mut r);
        assert_eq!(r.ip_policy, IpPolicy::KeepNonPublic);
        assert!(r.context.hostnames.contains(&"oldbox".to_string()));
        assert!(r.context.usernames.contains(&"carol".to_string()));
        assert!(r.context.ssids.contains(&"CafeNet".to_string()));
        assert!(r.enabled, "applying the policy never switches redaction off");
    }

    #[test]
    fn the_redactor_removes_the_extra_names() {
        let red = policy().redactor(&RedactionContext::new());
        let out = red.redact("connected to CafeNet as carol on oldbox").into_owned();
        for secret in ["CafeNet", "carol", "oldbox"] {
            assert!(!out.contains(secret), "{out}");
        }
    }

    #[test]
    fn the_gap_to_the_mcp_server_names_what_it_does_not_do() {
        assert!(PrivacyPolicy::default().mcp_gap().is_empty());
        let g = policy().mcp_gap();
        assert_eq!(g.extra_names, ["CafeNet", "carol", "oldbox"]);
        assert!(g.keeps_private_addresses);
        assert!(MCP_LIMITATION.contains("does not read this policy"));
    }

    #[test]
    fn the_handle_shares_one_policy() {
        let a = PrivacyHandle::default();
        let b = a.clone();
        b.set(policy());
        assert_eq!(a.get(), policy());
    }
}
