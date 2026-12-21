//! Tiny Markdown building blocks. Every argument is either crate-controlled text or output of
//! [`crate::Scrub`]; nothing here escapes on its own.

/// A table header with its separator line.
pub(crate) fn table_head(cols: &[&str]) -> String {
    let mut s = String::from("|");
    for c in cols {
        s.push(' ');
        s.push_str(c);
        s.push_str(" |");
    }
    s.push_str("\n|");
    for _ in cols {
        s.push_str(" --- |");
    }
    s.push('\n');
    s
}

/// One table row from already-inert cells.
pub(crate) fn table_row(cells: &[String]) -> String {
    let mut s = String::from("|");
    for c in cells {
        s.push(' ');
        s.push_str(if c.is_empty() { "\u{2014}" } else { c });
        s.push_str(" |");
    }
    s.push('\n');
    s
}

/// `#` heading of the given level followed by a blank line. `text` must be crate-controlled.
pub(crate) fn heading(level: usize, text: &str) -> String {
    format!("{} {text}\n\n", "#".repeat(level))
}

/// A whole table from a header and rows.
pub(crate) fn table(cols: &[&str], rows: &[Vec<String>]) -> String {
    let mut s = table_head(cols);
    for r in rows {
        s.push_str(&table_row(r));
    }
    s.push('\n');
    s
}

/// Note at the top of every piece after the first of a split body.
const CONTINUED: &str = "*Continued from the previous file of this section.*\n\n";

/// Number of leading backticks if `line` opens a fenced code block (three or more, no backtick in the info
/// string).
fn fence_open(line: &str) -> Option<usize> {
    let n = line.chars().take_while(|c| *c == '`').count();
    (n >= 3 && !line[n..].contains('`')).then_some(n)
}

/// `true` if `line` closes a fence of `n` backticks.
fn fence_close(line: &str, n: usize) -> bool {
    let t = line.trim_end_matches(['\n', '\r', ' ']);
    t.len() >= n && t.bytes().all(|b| b == b'`')
}

/// Splits `body` into pieces of at most `max` bytes, cutting only between lines. A table that is cut gets
/// its header and separator repeated in the next piece, and a fenced block that is cut is closed and reopened,
/// so every piece is well-formed Markdown on its own. A line that is longer than `max` by itself is never
/// cut, so a piece exceeds `max` by at most one line plus the repeated header. Every piece after the first
/// starts with a note saying so. A body that fits is returned unchanged.
pub(crate) fn split_body(body: &str, max: usize) -> Vec<String> {
    if body.len() <= max {
        return vec![body.to_string()];
    }
    let mut pieces = Vec::new();
    let mut cur = String::new();
    let mut prefix_len = 0;
    let mut fence: Option<(String, usize)> = None;
    let mut in_table = false;
    let mut head: Vec<String> = Vec::new();
    for line in body.split_inclusive('\n') {
        let is_row = fence.is_none() && line.starts_with('|');
        let closing = fence.as_ref().map_or(0, |(_, n)| n + 1);
        let splittable = cur.len() > prefix_len && !(in_table && head.len() < 2 && is_row);
        if splittable && cur.len() + line.len() + closing > max {
            if let Some((_, n)) = &fence {
                cur.push_str(&"`".repeat(*n));
                cur.push('\n');
            }
            pieces.push(std::mem::take(&mut cur));
            cur.push_str(CONTINUED);
            if let Some((opener, _)) = &fence {
                cur.push_str(opener);
            } else if is_row && in_table {
                for h in &head {
                    cur.push_str(h);
                }
            }
            prefix_len = cur.len();
        }
        cur.push_str(line);
        let with_newline = || if line.ends_with('\n') { line.to_string() } else { format!("{line}\n") };
        match &fence {
            Some((_, n)) => {
                if fence_close(line, *n) {
                    fence = None;
                }
            }
            None => {
                if let Some(n) = fence_open(line) {
                    fence = Some((with_newline(), n));
                    in_table = false;
                    head.clear();
                } else if line.starts_with('|') {
                    if !in_table {
                        in_table = true;
                        head.clear();
                    }
                    if head.len() < 2 {
                        head.push(with_newline());
                    }
                } else {
                    in_table = false;
                    head.clear();
                }
            }
        }
    }
    pieces.push(cur);
    pieces
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn small_bodies_are_not_split() {
        assert_eq!(split_body("a\nb\n", 100), vec!["a\nb\n".to_string()]);
    }

    #[test]
    fn a_split_table_repeats_its_header_and_a_split_fence_is_reopened() {
        let mut body = String::from("intro\n\n");
        body.push_str(&table_head(&["A", "B"]));
        for i in 0..40 {
            body.push_str(&table_row(&[format!("row{i:03}"), "x".repeat(30)]));
        }
        body.push_str("\n````text\n");
        for i in 0..40 {
            body.push_str(&format!("line {i:03} ```` not a closer\n"));
        }
        body.push_str("````\nafter\n");
        let pieces = split_body(&body, 400);
        assert!(pieces.len() > 5, "{}", pieces.len());
        for (i, p) in pieces.iter().enumerate() {
            assert!(p.len() <= 400 + 120, "piece {i} has {} bytes", p.len());
            if i > 0 {
                assert!(p.starts_with(CONTINUED), "{p}");
            }
            // Every piece is balanced: an even number of fence lines.
            let fences = p.lines().filter(|l| l.starts_with("````") && !l.contains("not a closer")).count();
            assert_eq!(fences % 2, 0, "{p}");
        }
        // Every row is in exactly one piece and each table piece starts with the header.
        let joined = pieces.join("");
        for i in 0..40 {
            assert_eq!(joined.matches(&format!("row{i:03}")).count(), 1);
        }
        for p in &pieces[1..] {
            if p.contains("| row") {
                assert!(p.contains("| A | B |\n| --- | --- |\n"), "{p}");
            }
        }
        assert!(pieces.last().unwrap().ends_with("after\n"));
    }

    #[test]
    fn a_single_long_line_is_kept_whole() {
        let body = format!("a\n{}\nb\n", "x".repeat(1000));
        let pieces = split_body(&body, 100);
        assert!(pieces.iter().any(|p| p.contains(&"x".repeat(1000))));
        assert_eq!(pieces.join("").matches('x').count(), 1000);
    }

    #[test]
    fn tables_have_matching_columns() {
        let t = table(&["a", "b"], &[vec!["1".into(), String::new()]]);
        assert_eq!(t, "| a | b |\n| --- | --- |\n| 1 | \u{2014} |\n\n");
    }
}
