//! Hostile text must never panic the UI: control characters, bidi marks, huge strings, characters the
//! bundled fonts cannot draw.

use hypsicare_app::widgets::sanitize_inline;

#[test]
fn sanitize_inline_removes_controls_and_bounds_length() {
    let nasty = format!("a\u{0}b\u{1b}[31mc\u{202e}d\n\te{}", "x".repeat(10_000));
    let s = sanitize_inline(&nasty, 60);
    assert!(s.chars().count() <= 61, "{}", s.chars().count());
    assert!(!s.chars().any(|c| c.is_control() || c == '\u{202e}'), "{s:?}");
    assert_eq!(sanitize_inline("", 10), "");
}
