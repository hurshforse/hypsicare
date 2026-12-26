//! Making untrusted text inert Markdown.
//!
//! Everything that came from a log, a unit name, a process name, a device string or an analysis result is
//! hostile until proven otherwise (`docs/ARCHITECTURE.md` rule 7). The functions here are pure and know
//! nothing about redaction; [`crate::Scrub`] chains them in the right order:
//!
//! 1. [`neutralise`]: strip ANSI/OSC escape sequences, visualise control, bidirectional-override,
//!    zero-width and private-use characters.
//! 2. redaction (by the caller). The redactor is run on a copy from which every character that step 1 would
//!    visualise has been removed ([`remove_hidden`]), so a hidden character cannot be used to split a value
//!    so that the redactor does not match it. When something was redacted the removed characters are named
//!    in a note instead of being shown in place (their positions no longer mean anything); when nothing was
//!    redacted the visualised text of step 1 is used, so the output is not changed by this precaution.
//! 3. [`single_line`]: newlines and tabs become visible markers, so no line-start construct (heading,
//!    list, block quote, setext underline, table row, fence) can ever be formed by log content.
//! 4. [`truncate`]: long text is cut and says so.
//! 5. [`escape_inline`] or [`code_span`]: the text can no longer be read as Markdown.
//!
//! The output never contains raw HTML of its own and never a character that the export uses for its own
//! link placeholders.

use std::borrow::Cow;

/// Longest field (in characters) rendered into a table cell or a sentence.
pub const MAX_TEXT_CHARS: usize = 2000;
/// Longest line (in characters) inside a fenced block.
pub const MAX_BLOCK_LINE_CHARS: usize = 400;
/// Most lines inside one fenced block.
pub const MAX_BLOCK_LINES: usize = 200;
/// Marker for a newline inside single-line text.
pub const NEWLINE_MARK: &str = "\u{21b5}";
/// Longest escape sequence (in characters) that is stripped as one unit; longer garbage is cut at the
/// introducer so a stray ESC cannot swallow a whole log line.
const MAX_ESCAPE_CHARS: usize = 4096;

/// Visible stand-in for a character that must not appear raw, for example `⟨U+202E⟩`.
fn mark(c: char) -> String {
    match c {
        '\0' => "\u{27e8}NUL\u{27e9}".to_string(),
        '\u{1b}' => "\u{27e8}ESC\u{27e9}".to_string(),
        _ => format!("\u{27e8}U+{:04X}\u{27e9}", u32::from(c)),
    }
}

/// `true` for characters that are invisible or reorder text and so can disguise content.
fn is_hidden_format(c: char) -> bool {
    matches!(c,
        '\u{ad}' | '\u{61c}' | '\u{180e}'
        | '\u{200b}'..='\u{200f}'
        | '\u{202a}'..='\u{202e}'
        | '\u{2060}'..='\u{206f}'
        | '\u{feff}'
        | '\u{fff9}'..='\u{fffb}'
        | '\u{e0000}'..='\u{e007f}'
    )
}

/// `true` for private-use code points and non-characters. The export itself uses two private-use
/// characters as link placeholders, so hostile text must never contain them.
fn is_private_or_noncharacter(c: char) -> bool {
    matches!(c,
        '\u{e000}'..='\u{f8ff}' | '\u{f0000}'..='\u{ffffd}' | '\u{100000}'..='\u{10fffd}'
        | '\u{fdd0}'..='\u{fdef}' | '\u{fffe}' | '\u{ffff}'
    ) || (u32::from(c) & 0xfffe) == 0xfffe
}

/// Removes ANSI escape sequences (CSI, OSC, DCS/SOS/PM/APC strings and two-byte escapes).
#[must_use]
pub fn strip_ansi(s: &str) -> Cow<'_, str> {
    if !s.contains(['\u{1b}', '\u{9b}', '\u{9d}', '\u{90}', '\u{98}', '\u{9e}', '\u{9f}']) {
        return Cow::Borrowed(s);
    }
    let chars: Vec<char> = s.chars().collect();
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        match c {
            '\u{1b}' => {
                i += 1;
                match chars.get(i) {
                    Some('[') => i = skip_csi(&chars, i + 1),
                    Some(']' | 'P' | 'X' | '^' | '_') => i = skip_string(&chars, i + 1),
                    Some(n) if (' '..='/').contains(n) => {
                        // nF escape: intermediates then a final byte.
                        let mut j = i;
                        while chars.get(j).is_some_and(|x| (' '..='/').contains(x)) {
                            j += 1;
                        }
                        i = (j + 1).min(chars.len());
                    }
                    Some(n) if ('@'..='_').contains(n) || ('`'..='~').contains(n) => i += 1,
                    _ => {}
                }
            }
            '\u{9b}' => i = skip_csi(&chars, i + 1),
            '\u{9d}' | '\u{90}' | '\u{98}' | '\u{9e}' | '\u{9f}' => i = skip_string(&chars, i + 1),
            _ => {
                out.push(c);
                i += 1;
            }
        }
    }
    Cow::Owned(out)
}

/// Index after a CSI sequence whose parameters start at `i`; `i` itself if it is not a well-formed one.
fn skip_csi(chars: &[char], start: usize) -> usize {
    let mut j = start;
    while chars.get(j).is_some_and(|c| ('0'..='?').contains(c)) && j - start < MAX_ESCAPE_CHARS {
        j += 1;
    }
    while chars.get(j).is_some_and(|c| (' '..='/').contains(c)) && j - start < MAX_ESCAPE_CHARS {
        j += 1;
    }
    match chars.get(j) {
        Some(c) if ('@'..='~').contains(c) => j + 1,
        _ => start,
    }
}

/// `true` for a character that starts an escape sequence of its own (ESC or a C1 introducer).
fn is_introducer(c: char) -> bool {
    matches!(c, '\u{1b}' | '\u{90}' | '\u{98}' | '\u{9b}' | '\u{9d}' | '\u{9e}' | '\u{9f}')
}

/// Index after a string-type sequence (OSC and friends) terminated by BEL, ST or ESC `\`; `start` if it
/// is not terminated within [`MAX_ESCAPE_CHARS`] or before the next introducer.
///
/// The scan stops at the next introducer: a string sequence cannot contain one, and stopping there keeps
/// the whole of [`strip_ansi`] linear in the input. Without it, `ESC ]` repeated a hundred thousand times
/// rescans up to [`MAX_ESCAPE_CHARS`] characters from every introducer.
fn skip_string(chars: &[char], start: usize) -> usize {
    let mut j = start;
    while j < chars.len() && j - start < MAX_ESCAPE_CHARS {
        match chars[j] {
            '\u{7}' | '\u{9c}' => return j + 1,
            '\u{1b}' if chars.get(j + 1) == Some(&'\\') => return j + 2,
            c if is_introducer(c) => return start,
            _ => j += 1,
        }
    }
    start
}

/// `true` for a character that [`neutralise`] replaces by a visible stand-in: control characters (except
/// newline, carriage return and tab), hidden-format characters and private-use code points.
#[must_use]
pub fn is_hidden(c: char) -> bool {
    (c.is_control() && !matches!(c, '\n' | '\r' | '\t')) || is_hidden_format(c) || is_private_or_noncharacter(c)
}

/// `s` without ANSI sequences and without any [`is_hidden`] character, and the characters that were removed
/// (in order). Used to give the redactor text in which hidden characters cannot split a value.
#[must_use]
pub fn remove_hidden(s: &str) -> (String, Vec<char>) {
    let stripped = strip_ansi(s);
    let mut removed = Vec::new();
    let mut out = String::with_capacity(stripped.len());
    for c in stripped.chars() {
        if is_hidden(c) {
            removed.push(c);
        } else {
            out.push(c);
        }
    }
    (out, removed)
}

/// A short, visible description of removed characters, such as `\u{27e8}2 hidden characters removed: U+200B,
/// U+202E\u{27e9}` (at most eight distinct code points are named).
#[must_use]
pub fn hidden_note(removed: &[char]) -> String {
    let mut names: Vec<String> = removed
        .iter()
        .map(|c| match c {
            '\0' => "NUL".to_string(),
            '\u{1b}' => "ESC".to_string(),
            c => format!("U+{:04X}", u32::from(*c)),
        })
        .collect();
    names.sort();
    names.dedup();
    let extra = names.len().saturating_sub(8);
    names.truncate(8);
    let more = if extra > 0 { format!(" and {extra} more") } else { String::new() };
    let what = crate::fmt::counted(removed.len(), "hidden character", "hidden characters");
    format!("\u{27e8}{what} removed: {}{more}\u{27e9}", names.join(", "))
}

/// Step 1: strips ANSI sequences and visualises control, hidden-format and private-use characters.
/// Newlines, carriage returns and tabs are kept (see [`single_line`]).
#[must_use]
pub fn neutralise(s: &str) -> Cow<'_, str> {
    let stripped = strip_ansi(s);
    let needs = stripped.chars().any(is_hidden);
    if !needs {
        return stripped;
    }
    let mut out = String::with_capacity(stripped.len() + 16);
    for c in stripped.chars() {
        if is_hidden(c) {
            out.push_str(&mark(c));
        } else {
            out.push(c);
        }
    }
    Cow::Owned(out)
}

/// Step 3: one visible line. `\r\n`, `\n`, `\r` and the Unicode line separators become
/// [`NEWLINE_MARK`]; a tab becomes a space.
#[must_use]
pub fn single_line(s: &str) -> Cow<'_, str> {
    if !s.contains(['\n', '\r', '\t', '\u{2028}', '\u{2029}', '\u{85}']) {
        return Cow::Borrowed(s);
    }
    let mut out = String::with_capacity(s.len());
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        match c {
            '\r' => {
                if it.peek() == Some(&'\n') {
                    it.next();
                }
                out.push_str(NEWLINE_MARK);
            }
            '\n' | '\u{2028}' | '\u{2029}' | '\u{85}' => out.push_str(NEWLINE_MARK),
            '\t' => out.push(' '),
            _ => out.push(c),
        }
    }
    Cow::Owned(out)
}

/// Step 4: at most `max` characters, cut at a character boundary and never inside a redaction placeholder
/// such as `<host-1>`. The marker states how many characters were left out.
#[must_use]
pub fn truncate(s: &str, max: usize) -> Cow<'_, str> {
    truncate_with_extra(s, max, 0)
}

/// As [`truncate`], for text that was already cut before this step: `extra` more characters existed after
/// `s` and are counted in the marker (and force one even if `s` itself is short enough).
#[must_use]
pub fn truncate_with_extra(s: &str, max: usize, extra: usize) -> Cow<'_, str> {
    let cut = s.char_indices().nth(max).map(|(i, _)| i);
    if cut.is_none() && extra == 0 {
        return Cow::Borrowed(s);
    }
    let total = s.chars().count();
    let mut end = cut.unwrap_or(s.len());
    // Do not leave half a placeholder such as `<ip4-priv`.
    let head = &s[..end];
    if let Some(lt) = head.rfind('<')
        && !head[lt..].contains('>')
        && head.len() - lt <= 32
    {
        end = lt;
    }
    let kept = s[..end].chars().count();
    Cow::Owned(format!("{}\u{2026}\u{27e8}truncated, {} more characters\u{27e9}", &s[..end], total - kept + extra))
}

/// Step 5, plain text: backslash-escapes everything Markdown can act on and defangs bare links, so the
/// text renders as itself and as nothing else. The input must already be single-line.
#[must_use]
pub fn escape_inline(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + s.len() / 8);
    let chars: Vec<char> = s.chars().collect();
    for (i, &c) in chars.iter().enumerate() {
        match c {
            '\\' | '`' | '*' | '_' | '[' | ']' | '<' | '>' | '!' | '#' | '|' | '&' | '~' | '$' | '@' | '{' | '}' => {
                out.push('\\');
                out.push(c);
            }
            // `scheme://` would be turned into a link by many renderers.
            ':' if chars.get(i + 1) == Some(&'/') => out.push_str("\\:"),
            // `www.example.com` likewise.
            '.' if i >= 3
                && chars[i - 3..i].iter().collect::<String>().eq_ignore_ascii_case("www")
                && (i == 3 || !chars[i - 4].is_alphanumeric()) =>
            {
                out.push_str("\\.");
            }
            _ => out.push(c),
        }
    }
    out
}

/// Step 5, code: a code span whose delimiter is longer than any backtick run inside, so the content
/// cannot close it. The input must already be single-line. Empty text gives `(empty)`.
#[must_use]
pub fn code_span(s: &str) -> String {
    if s.is_empty() {
        return "(empty)".to_string();
    }
    let delim = "`".repeat(longest_backtick_run(s) + 1);
    // CommonMark strips one space from each side when both are present, so such text is padded.
    let pad = s.starts_with('`') || s.ends_with('`') || (s.starts_with(' ') && s.ends_with(' '));
    if pad { format!("{delim} {s} {delim}") } else { format!("{delim}{s}{delim}") }
}

/// Longest run of consecutive backticks in `s`.
#[must_use]
pub fn longest_backtick_run(s: &str) -> usize {
    let (mut best, mut cur) = (0, 0);
    for c in s.chars() {
        if c == '`' {
            cur += 1;
            best = best.max(cur);
        } else {
            cur = 0;
        }
    }
    best
}

/// A fenced block around `body`: the fence is longer than any backtick run in the body (at least three)
/// and the info string is a fixed word chosen by the caller, never text from the data. Lines are cut at
/// [`MAX_BLOCK_LINE_CHARS`], and at most [`MAX_BLOCK_LINES`] lines are kept.
#[must_use]
pub fn fenced_block(body: &str, info: &str) -> String {
    let mut lines: Vec<String> = Vec::new();
    let mut cut_lines = 0_usize;
    for (n, l) in body.split('\n').enumerate() {
        if n >= MAX_BLOCK_LINES {
            cut_lines += 1;
            continue;
        }
        let l = l.trim_end_matches('\r');
        lines.push(truncate(l, MAX_BLOCK_LINE_CHARS).into_owned());
    }
    if cut_lines > 0 {
        lines.push(format!("\u{2026}\u{27e8}{cut_lines} more lines not shown\u{27e9}"));
    }
    let joined = lines.join("\n");
    let fence = "`".repeat((longest_backtick_run(&joined) + 1).max(3));
    let info: String = info.chars().filter(char::is_ascii_alphanumeric).collect();
    format!("{fence}{info}\n{joined}\n{fence}\n")
}

/// GitHub-style heading slug for headings made only of ASCII letters, digits, spaces and hyphens (the only
/// kind this crate generates): lower case, spaces to hyphens, anything else dropped.
#[must_use]
pub fn slug(heading: &str) -> String {
    heading
        .chars()
        .filter_map(|c| match c {
            ' ' => Some('-'),
            '-' | '_' => Some(c),
            c if c.is_alphanumeric() => Some(c.to_ascii_lowercase()),
            _ => None,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ansi_sequences_are_removed() {
        assert_eq!(strip_ansi("\u{1b}[31mred\u{1b}[0m text"), "red text");
        assert_eq!(strip_ansi("a\u{1b}]0;title\u{7}b"), "ab");
        assert_eq!(strip_ansi("a\u{1b}]8;;http://x\u{1b}\\link\u{1b}]8;;\u{1b}\\"), "alink");
        assert_eq!(strip_ansi("x\u{9b}1;2Hy"), "xy");
        // An unterminated OSC does not eat the rest of the line.
        assert_eq!(strip_ansi("a\u{1b}]never ends"), "anever ends");
        // A lone ESC at the end is dropped.
        assert_eq!(strip_ansi("end\u{1b}"), "end");
    }

    #[test]
    fn hostile_escape_floods_are_scanned_in_linear_time() {
        // Each of these took seconds when every unterminated introducer rescanned the next 4096 characters.
        let floods = [
            "\u{1b}]".repeat(130_000),
            "\u{9d}".repeat(260_000),
            "\u{1b}P".repeat(130_000),
            "\u{1b}]x".repeat(90_000),
            "\u{1b}[".repeat(130_000),
            format!("{}{}", "\u{1b}]".repeat(65_000), "\u{9b}".repeat(65_000)),
            "\u{1b} ".repeat(130_000),
        ];
        for f in &floods {
            let t = std::time::Instant::now();
            let n = neutralise(f);
            assert!(!n.chars().any(is_hidden));
            assert!(t.elapsed() < std::time::Duration::from_millis(400), "{:?} for {} chars", t.elapsed(), f.len());
        }
    }

    #[test]
    fn hidden_characters_are_removed_for_redaction_and_named() {
        let (clean, removed) = remove_hidden("ab\u{200b}c\0d\u{1b}[1me\n");
        assert_eq!(clean, "abcde\n");
        assert_eq!(removed, ['\u{200b}', '\0']);
        let note = hidden_note(&removed);
        assert!(note.contains("2 hidden") && note.contains("NUL") && note.contains("U+200B"), "{note}");
    }

    #[test]
    fn controls_and_bidi_are_visualised() {
        let n = neutralise("a\0b\u{7}c\u{202e}d\u{200b}e\u{e000}f\u{7f}");
        assert!(!n.chars().any(|c| c.is_control() || is_hidden_format(c) || is_private_or_noncharacter(c)));
        assert!(n.contains("\u{27e8}NUL\u{27e9}"));
        assert!(n.contains("\u{27e8}U+202E\u{27e9}"));
        assert!(n.contains("\u{27e8}U+E000\u{27e9}"));
        assert_eq!(neutralise("plain \u{e9}\u{4e2d}\u{1f600}"), "plain \u{e9}\u{4e2d}\u{1f600}");
    }

    #[test]
    fn newlines_become_markers() {
        assert_eq!(single_line("a\nb\r\nc\rd\te"), format!("a{NEWLINE_MARK}b{NEWLINE_MARK}c{NEWLINE_MARK}d e"));
        assert_eq!(single_line("one line"), "one line");
    }

    #[test]
    fn truncation_is_marked_and_keeps_placeholders_whole() {
        assert_eq!(truncate("short", 10), "short");
        let t = truncate("abcdefghij", 4);
        assert!(t.starts_with("abcd\u{2026}"));
        assert!(t.contains("6 more characters"));
        let t = truncate("ab <host-12345> cd", 8);
        assert!(!t.contains("<host"), "{t}");
        let t = truncate("\u{e9}\u{e9}\u{e9}\u{e9}", 2);
        assert!(t.starts_with("\u{e9}\u{e9}\u{2026}"));
    }

    #[test]
    fn escaping_neutralises_markdown() {
        let e = escape_inline("# h [a](http://x) ![i](y) <b> `c` *d* _e_ a|b &amp; ~~s~~ $m$ a@b.c www.evil.com");
        for forbidden in ["[a](http", "![", " <b>"] {
            assert!(!e.contains(forbidden), "{e}");
        }
        assert!(e.contains("\\[a\\]") && e.contains("\\&amp;"));
        assert!(e.contains("http\\://x"));
        assert!(e.contains("www\\.evil"));
        assert_eq!(escape_inline("plain text 1-1: ok."), "plain text 1-1: ok.");
    }

    #[test]
    fn code_span_delimiter_beats_any_backtick_run() {
        for body in ["a", "`", "``", "a`b", "a``b```c", "`a`", " x ", "  "] {
            let s = code_span(body);
            let delim: String = s.chars().take_while(|c| *c == '`').collect();
            assert!(delim.len() > longest_backtick_run(body), "{s}");
            assert!(s.ends_with(&delim));
        }
        assert_eq!(code_span(""), "(empty)");
        assert_eq!(code_span("abc"), "`abc`");
    }

    #[test]
    fn fenced_block_is_longer_than_content_and_bounded() {
        let b = fenced_block("x\n```\ny\n`````\nz", "json");
        assert!(b.starts_with("``````json\n"), "{b}");
        let big = "l\n".repeat(500);
        let b = fenced_block(&big, "text");
        assert!(b.contains("more lines not shown"));
        let b = fenced_block(&"x".repeat(5000), "te`xt");
        assert!(b.starts_with("```text\n"));
        assert!(b.len() < 1000);
    }

    #[test]
    fn slug_matches_generated_headings() {
        assert_eq!(slug("Session S1 events 003"), "session-s1-events-003");
        assert_eq!(slug("Session 20251009T085320Z-00000001 summary"), "session-20251009t085320z-00000001-summary");
    }
}
