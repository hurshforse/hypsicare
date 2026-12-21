//! Small helpers shared by every module: [`ProposedChange`], name validation and text caps.

use serde::{Deserialize, Serialize};

/// Longest event message kept verbatim. Longer messages are cut at a character boundary and end with a
/// marker that states how many bytes were dropped.
pub const MAX_MESSAGE_BYTES: usize = 64 * 1024;

/// A change this crate *suggests* but never performs.
///
/// `argv` is the exact argument vector (program first) that a privileged, user-approved path
/// (systemd's own polkit prompt, or the `hypsicare-helper`) would run. It never contains `sudo` and
/// never goes through a shell. Nothing in this crate executes it, except
/// `services::ServiceManager::execute`, which is only ever called for an action the GUI user approved.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProposedChange {
    /// Human readable explanation of what the change does and why it is suggested.
    pub description: String,
    /// Exact argv, program first.
    pub argv: Vec<String>,
    /// `true` if running it needs privileges the unprivileged GUI user does not have (polkit/helper).
    pub requires_privilege: bool,
}

impl ProposedChange {
    /// Builds a proposal.
    #[must_use]
    pub fn new<I, S>(description: impl Into<String>, argv: I, requires_privilege: bool) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self { description: description.into(), argv: argv.into_iter().map(Into::into).collect(), requires_privilege }
    }

    /// The argv rendered for display with POSIX-shell quoting. For display only; never execute the result.
    #[must_use]
    pub fn display_command(&self) -> String {
        self.argv.iter().map(|a| shell_quote(a)).collect::<Vec<_>>().join(" ")
    }
}

/// Quotes `s` so that a POSIX shell would read it back as one word (display helper).
#[must_use]
pub fn shell_quote(s: &str) -> String {
    let safe = !s.is_empty()
        && s.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'/' | b':' | b'@' | b'=' | b'+' | b',')
        });
    if safe { s.to_string() } else { format!("'{}'", s.replace('\'', "'\\''")) }
}

/// Cuts `s` to [`MAX_MESSAGE_BYTES`] at a character boundary, appending a truncation marker.
pub(crate) fn cap_message(mut s: String) -> String {
    if s.len() <= MAX_MESSAGE_BYTES {
        return s;
    }
    let total = s.len();
    let mut cut = MAX_MESSAGE_BYTES;
    while !s.is_char_boundary(cut) {
        cut -= 1;
    }
    s.truncate(cut);
    s.push_str(&format!(" [... {} bytes truncated]", total - cut));
    s
}

/// `true` for a kernel module name as it appears in `/sys/module` (letters, digits, `_`, `-`).
pub(crate) fn valid_module_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && !name.starts_with('-')
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// `true` for a package name as accepted by rpm/dpkg/pacman (conservative charset, no leading `-`).
pub(crate) fn valid_package_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && !name.starts_with(['-', '.', '+'])
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b'+'))
}

/// `true` for an absolute path made only of conservative characters (used before a path goes into argv).
pub(crate) fn valid_abs_path(p: &str) -> bool {
    p.starts_with('/')
        && p.len() <= 512
        && !p.split('/').any(|c| c == "..")
        && p.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'_' | b'-' | b'.' | b'+' | b'@' | b':' | b','))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn caps_long_messages_on_char_boundary() {
        let s = "\u{e9}".repeat(MAX_MESSAGE_BYTES);
        let c = cap_message(s);
        assert!(c.len() < MAX_MESSAGE_BYTES + 64);
        assert!(c.contains("bytes truncated"));
        assert_eq!(cap_message("short".into()), "short");
    }

    #[test]
    fn shell_quoting_is_inert() {
        assert_eq!(shell_quote("abc-1.2"), "abc-1.2");
        assert_eq!(shell_quote("a b"), "'a b'");
        assert_eq!(shell_quote("it's"), "'it'\\''s'");
        assert_eq!(shell_quote(""), "''");
        assert_eq!(shell_quote("$(id)"), "'$(id)'");
    }

    #[test]
    fn name_validation() {
        assert!(valid_module_name("snd_hda_intel"));
        assert!(!valid_module_name("-x"));
        assert!(!valid_module_name("a b"));
        assert!(!valid_module_name(""));
        assert!(valid_package_name("kmod-nvidia"));
        assert!(!valid_package_name("--help"));
        assert!(!valid_package_name("a;b"));
        assert!(valid_abs_path("/lib/modules/6.1/x.ko.xz"));
        assert!(!valid_abs_path("/lib/../etc"));
        assert!(!valid_abs_path("relative"));
        assert!(!valid_abs_path("/a b"));
    }
}
