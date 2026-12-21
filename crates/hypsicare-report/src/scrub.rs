//! [`Scrub`]: the single door through which every piece of non-literal text enters the export.

use crate::text::{
    MAX_TEXT_CHARS, code_span, escape_inline, fenced_block, hidden_note, neutralise, remove_hidden, single_line,
    truncate_with_extra,
};
use hypsicare_core::{RedactionCounts, Redactor};
use serde_json::Value;
use std::borrow::Cow;

/// Longest input handed to the redactor. Only the first [`MAX_TEXT_CHARS`] characters of any field are
/// ever written, so cutting a hostile megabyte line here cannot let anything through; and it bounds the
/// work one field can cost, which keeps cancellation responsive (`docs/ARCHITECTURE.md` rule 6). The cut is
/// moved back to a whitespace boundary when there is one nearby, so a token is never cut in half.
const MAX_REDACTOR_INPUT_BYTES: usize = 16 * 1024;
/// How far back from the cut a whitespace boundary is looked for.
const CUT_BACKOFF_BYTES: usize = 256;

/// Applies the text pipeline (neutralise, redact, single line, truncate, escape or fence) with one shared
/// [`Redactor`], so placeholders are stable across every file of one export.
#[derive(Debug)]
pub struct Scrub<'r> {
    redactor: Holder<'r>,
    enabled: bool,
}

#[derive(Debug)]
#[allow(clippy::large_enum_variant)] // one short-lived value per export; boxing buys nothing
enum Holder<'r> {
    Owned(Redactor),
    Borrowed(&'r Redactor),
}

impl Scrub<'static> {
    /// A pipeline that owns `redactor`. With `enabled == false` text is still made inert but nothing is
    /// replaced (the export then says so in its index).
    #[must_use]
    pub fn new(redactor: Redactor, enabled: bool) -> Self {
        Self { redactor: Holder::Owned(redactor), enabled }
    }
}

impl<'r> Scrub<'r> {
    /// A pipeline that uses a caller-owned redactor (for single items copied to the clipboard); `None`
    /// means no redaction, only neutralising.
    #[must_use]
    pub fn borrowed(redactor: Option<&'r Redactor>) -> Self {
        match redactor {
            Some(r) => Self { redactor: Holder::Borrowed(r), enabled: true },
            None => Self { redactor: Holder::Owned(Redactor::new()), enabled: false },
        }
    }

    fn red(&self) -> &Redactor {
        match &self.redactor {
            Holder::Owned(r) => r,
            Holder::Borrowed(r) => r,
        }
    }

    /// `true` if identifying data is being replaced.
    #[must_use]
    pub fn redacting(&self) -> bool {
        self.enabled
    }

    /// Replacement counts so far.
    #[must_use]
    pub fn counts(&self) -> RedactionCounts {
        if self.enabled { self.red().counts() } else { RedactionCounts::default() }
    }

    /// The shared redactor, for callers that redact structured data themselves.
    #[must_use]
    pub fn redactor(&self) -> &Redactor {
        self.red()
    }

    /// Neutralised and redacted text, and the number of characters cut off the end of the input before
    /// redaction (only for hostile giants).
    fn redacted_counted(&self, s: &str) -> (String, usize) {
        let cut = cap_input(s, MAX_REDACTOR_INPUT_BYTES);
        let extra = s[cut.len()..].chars().count();
        (self.redact_text(cut), extra)
    }

    /// One redaction pass over `s`. The redactor sees a copy without hidden characters (zero-width, bidi,
    /// control, private-use) so that they cannot split a value; if it replaced something, the removed
    /// characters are named after the text, otherwise the usual visualised text is returned.
    fn redact_text(&self, s: &str) -> String {
        if !self.enabled {
            return neutralise(s).into_owned();
        }
        let (clean, removed) = remove_hidden(s);
        if removed.is_empty() {
            return self.red().redact(&clean).into_owned();
        }
        match self.red().redact(&clean) {
            Cow::Borrowed(_) => neutralise(s).into_owned(),
            Cow::Owned(r) => format!("{r} {}", hidden_note(&removed)),
        }
    }

    /// Neutralised, redacted, single-line and truncated text, not yet escaped.
    #[must_use]
    pub fn raw_line(&self, s: &str) -> String {
        self.raw_line_n(s, MAX_TEXT_CHARS)
    }

    /// As [`Scrub::raw_line`] with a caller-chosen limit in characters (narrow table columns).
    #[must_use]
    pub fn raw_line_n(&self, s: &str, max: usize) -> String {
        let (r, extra) = self.redacted_counted(s);
        truncate_with_extra(&single_line(&r), max.min(MAX_TEXT_CHARS), extra).into_owned()
    }

    /// Escaped plain text for prose and table cells.
    #[must_use]
    pub fn plain(&self, s: &str) -> String {
        escape_inline(&self.raw_line(s))
    }

    /// A code span.
    #[must_use]
    pub fn code(&self, s: &str) -> String {
        code_span(&self.raw_line(s))
    }

    /// Text for a table cell: a code span, or (when the text contains a pipe, which a code span cannot
    /// carry portably) escaped plain text.
    #[must_use]
    pub fn cell(&self, s: &str) -> String {
        self.cell_n(s, MAX_TEXT_CHARS)
    }

    /// As [`Scrub::cell`] with a limit in characters. Columns that carry identifiers rather than prose use a
    /// small limit so that one table row stays small however hostile the data is.
    #[must_use]
    pub fn cell_n(&self, s: &str, max: usize) -> String {
        let line = self.raw_line_n(s, max);
        if line.is_empty() {
            return String::new();
        }
        if line.contains('|') { escape_inline(&line) } else { code_span(&line) }
    }

    /// A fenced block of text with a fixed info word.
    #[must_use]
    pub fn block(&self, s: &str, info: &str) -> String {
        let (mut r, extra) = self.redacted_counted(s);
        if extra > 0 {
            // The cut happened before redaction; say so inside the block, on a line of its own.
            r.push_str(&format!("\n\u{2026}\u{27e8}truncated, {extra} more characters\u{27e9}"));
        }
        fenced_block(&r, info)
    }

    /// The location of an inventory change (`drives[Model SERIAL].firmware_rev`) with identifying text
    /// replaced. List keys are derived from field values by the inventory diff (a drive is keyed by model and
    /// serial number), and the key context a text pass would need is gone by then, so the serial in a drive
    /// key is replaced explicitly. Not yet single-line or escaped.
    #[must_use]
    pub fn change_path(&self, path: &str) -> String {
        let red = self.redact_text(cap_input(path, MAX_REDACTOR_INPUT_BYTES));
        if !self.enabled {
            return red;
        }
        let mut out = String::with_capacity(red.len());
        let mut plain = String::new(); // the path with all `[key]` groups removed
        let mut chars = red.chars().peekable();
        while let Some(c) = chars.next() {
            if c != '[' {
                out.push(c);
                plain.push(c);
                continue;
            }
            let mut depth = 1_u32;
            let mut key = String::new();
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
            if plain == "drives" {
                out.push_str(&self.drive_key(&key));
            } else {
                out.push_str(&key);
            }
            out.push(']');
        }
        out
    }

    /// `Model SERIAL` or `Model SERIAL#2` with the serial replaced; keys without a space are names only.
    fn drive_key(&self, key: &str) -> String {
        match key.rsplit_once(' ') {
            Some((model, tail)) => {
                let (serial, suffix) =
                    tail.split_once('#').map_or((tail, String::new()), |(a, b)| (a, format!("#{b}")));
                format!("{model} {}{suffix}", self.force_key("serial", serial))
            }
            None => key.to_string(),
        }
    }

    /// The whole of `value` replaced as the category that the object key `key` names (nothing if the key is
    /// not a sensitive one), by the redactor's own key rules.
    fn force_key(&self, key: &str, value: &str) -> String {
        let mut m = serde_json::Map::new();
        m.insert(key.to_string(), Value::String(value.to_string()));
        match self.red().redact_json(&Value::Object(m)) {
            Value::Object(o) => match o.into_iter().next() {
                Some((_, Value::String(s))) => s,
                _ => value.to_string(),
            },
            _ => value.to_string(),
        }
    }

    /// The old or new value of an inventory change at `path`, redacted with the field names on the path as
    /// context: a value below a key that names a secret, a serial number, a host name, an SSID, a user or an
    /// e-mail address is replaced as a whole (the same rule as [`Scrub::json`] applies to a snapshot).
    /// Not yet single-line or escaped.
    #[must_use]
    pub fn change_value(&self, path: &str, value: &str) -> String {
        if !self.enabled || value.starts_with("<unavailable") {
            return self.redact_text(value);
        }
        let names = field_names(path);
        if names.is_empty() {
            return self.redact_text(value);
        }
        let (clean, removed) = remove_hidden(cap_input(value, MAX_REDACTOR_INPUT_BYTES));
        let mut v = Value::String(clean.clone());
        for n in names.iter().rev() {
            let mut m = serde_json::Map::new();
            m.insert(n.clone(), v);
            v = Value::Object(m);
        }
        let mut v = self.red().redact_json(&v);
        for _ in &names {
            v = match v {
                Value::Object(o) => o.into_iter().next().map_or(Value::Null, |(_, x)| x),
                other => other,
            };
        }
        match v {
            Value::String(r) if removed.is_empty() => r,
            Value::String(r) if r == clean => neutralise(value).into_owned(),
            Value::String(r) => format!("{r} {}", hidden_note(&removed)),
            _ => String::new(),
        }
    }

    /// JSON with identifying values and keys replaced (a copy; the input is untouched).
    #[must_use]
    pub fn json(&self, v: &Value) -> Value {
        if self.enabled { self.red().redact_json(v) } else { v.clone() }
    }
}

/// Field names of a change path (`drives[M S].firmware_rev` gives `drives`, `firmware_rev`): the parts
/// between dots outside `[...]`, with the bracketed list keys removed.
fn field_names(path: &str) -> Vec<String> {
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

/// `s` cut to at most `max` bytes at a character boundary, moved back to the last whitespace within
/// [`CUT_BACKOFF_BYTES`] when the text had to be cut.
fn cap_input(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    let floor = end.saturating_sub(CUT_BACKOFF_BYTES);
    if let Some(i) = s[floor..end].rfind(char::is_whitespace) {
        end = floor + i;
    }
    &s[..end]
}

#[cfg(test)]
mod tests {
    use super::*;
    use hypsicare_core::RedactionContext;

    fn scrub() -> Scrub<'static> {
        Scrub::new(Redactor::with_context(&RedactionContext::new().with_hostname("buildbox-7")), true)
    }

    #[test]
    fn redacts_before_escaping_and_is_stable() {
        let s = scrub();
        let a = s.plain("link up on buildbox-7 mac aa:bb:cc:dd:ee:ff");
        assert!(!a.contains("buildbox-7") && !a.contains("aa:bb"), "{a}");
        assert!(a.contains("\\<host-1\\>"), "{a}");
        let b = s.code("again buildbox-7");
        assert!(b.contains("<host-1>"), "{b}");
        assert_eq!(s.counts().unique(hypsicare_core::RedactionCategory::Hostname), 1);
    }

    #[test]
    fn cells_with_pipes_fall_back_to_escaped_text() {
        let s = scrub();
        assert_eq!(s.cell("a b"), "`a b`");
        assert_eq!(s.cell("a|b"), "a\\|b");
        assert!(!s.cell("x\ny").contains('\n'));
    }

    #[test]
    fn disabled_redaction_still_neutralises() {
        let s = Scrub::new(Redactor::new(), false);
        let a = s.plain("host buildbox-7 \u{1b}[31m x\u{202e}");
        assert!(a.contains("buildbox-7"));
        assert!(!a.contains('\u{1b}') && !a.contains('\u{202e}'));
        assert_eq!(s.counts().total(), 0);
    }

    #[test]
    fn a_block_that_was_cut_before_redaction_says_so() {
        let s = scrub();
        let big = format!("{}\n", "word ".repeat(10_000));
        let b = s.block(&big, "json");
        assert!(b.contains("truncated"), "{}", &b[b.len().saturating_sub(200)..]);
        assert!(s.block("short", "json").lines().all(|l| !l.contains("truncated")));
    }

    #[test]
    fn huge_lines_are_cut() {
        let s = scrub();
        let big = "a".repeat(1_000_000);
        let out = s.plain(&big);
        assert!(out.len() < 3000);
        assert!(out.contains("truncated"));
    }
}
