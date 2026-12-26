//! Wording that more than one screen shows and that must stay the same everywhere.

/// What happens to a recording when the window closes, the machine restarts or shuts down (one sentence).
pub const RECORDING_CONTINUITY_SHORT: &str = "Recording continues when this window closes.";

/// The same, in full: after a restart the recorder only starts again with start on login, and a shutdown ends
/// the session.
pub const RECORDING_CONTINUITY: &str = "Recording continues when this window closes. After a restart it only starts again if start on login is on, and a shutdown ends the session.";

/// The welcome text's version.
pub const RECORDING_CONTINUITY_WELCOME: &str = "Start recording before you test. It continues when you close this window. After a restart it only starts again if start on login is on (Settings > Recorder), and a shutdown ends the session.";

/// The keyboard shortcuts that exist, as `(keys, what it does)`, in the order Settings lists them. The one
/// place that says which shortcuts there are; `state::shortcut_action` implements them, and the shell those of
/// the Hypsi Bench stage.
pub const SHORTCUTS: [(&str, &str); 8] = [
    ("Ctrl+1 to Ctrl+8", "go to a rail group; press again to step through its views"),
    ("Ctrl+R", "start or stop recording"),
    ("Ctrl+F", "search (the view's own search field)"),
    ("Ctrl+.", "stop all running tests"),
    ("Ctrl++ / Ctrl+-", "larger or smaller interface (Ctrl+= also enlarges)"),
    ("Ctrl+0", "automatic interface size"),
    ("Esc", "close a dialog or the menu, or go back to a list; in Hypsi Bench, one step back"),
    ("F11", "Hypsi Bench in full screen and back"),
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn continuity_text_never_promises_survival_of_a_restart() {
        for t in [RECORDING_CONTINUITY_SHORT, RECORDING_CONTINUITY, RECORDING_CONTINUITY_WELCOME] {
            assert!(!t.contains("keeps going") && !t.contains("keeps running"), "{t}");
            assert!(!t.contains("machine restarts"), "{t}");
        }
        for t in [RECORDING_CONTINUITY, RECORDING_CONTINUITY_WELCOME] {
            assert!(t.contains("start on login") && t.contains("shutdown ends the session"), "{t}");
        }
    }

    #[test]
    fn shortcuts_name_exactly_the_rail_groups_that_exist() {
        let groups = crate::nav::RailGroup::ALL.len();
        assert_eq!(groups, 8);
        assert!(SHORTCUTS[0].0.ends_with(&groups.to_string()), "{}", SHORTCUTS[0].0);
    }

    #[test]
    fn the_keys_of_the_hypsi_bench_stage_are_listed() {
        for key in ["F11", "Esc"] {
            let what = SHORTCUTS.iter().find(|(k, _)| *k == key).map(|(_, what)| *what);
            assert!(what.is_some_and(|w| w.contains("Hypsi Bench")), "{key}: {what:?}");
        }
    }
}
