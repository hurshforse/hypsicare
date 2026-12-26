//! Command-line parsing for the `hypsicare` binary.
//!
//! Hand-written because the surface is tiny and the parser must never panic on hostile input: every
//! malformed argument becomes a [`CliError`] with a message that names the flag.

use crate::nav::ViewId;
use crate::theme::{ThemePreference, UiScale};
use hypsicare_core::SessionId;
use std::ffi::OsString;
use std::path::PathBuf;

/// Largest screenshot edge accepted (keeps the offscreen texture within every adapter's limits).
pub const MAX_SHOT_EDGE: u32 = 4096;

/// Smallest screenshot edge accepted.
pub const MIN_SHOT_EDGE: u32 = 200;

/// Why the arguments were rejected.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CliError {
    /// A flag the program does not know.
    #[error("unknown option `{0}` (try --help)")]
    UnknownFlag(String),
    /// A flag that needs a value was last or followed by another flag.
    #[error("`{0}` needs a value")]
    MissingValue(&'static str),
    /// `--view` named no view.
    #[error("unknown view `{0}`; the views are: {1}")]
    UnknownView(String, String),
    /// `--theme` was not `system`, `dark`, `light` or `black`.
    #[error("unknown theme `{0}`; use `system`, `dark`, `light` or `black`")]
    UnknownTheme(String),
    /// `--scale` was not `auto` or a percentage in range.
    #[error("`{0}` is not a scale; use `auto` or a percentage from 50 to 300")]
    BadScale(String),
    /// `--session` was not a valid session id.
    #[error("`{0}` is not a valid session id")]
    BadSession(String),
    /// `--screenshot` size was not `WxH` within limits.
    #[error("`{0}` is not a size like 1280x720 (each edge {MIN_SHOT_EDGE} to {MAX_SHOT_EDGE})")]
    BadSize(String),
    /// A value that must be text contained bytes that are not valid UTF-8 (only `--home` and the
    /// `--screenshot` output may be arbitrary paths).
    #[error("the value of `{0}` is not valid text (it contains bytes that are not UTF-8)")]
    NotUnicode(&'static str),
    /// A flag was given twice or two modes were combined.
    #[error("{0}")]
    Conflict(String),
}

/// What to run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Mode {
    /// Open the window.
    Window,
    /// Print the version and exit.
    Version,
    /// Print the help and exit.
    Help,
    /// Render one view offscreen to a PNG and exit.
    Screenshot {
        /// The view to render.
        view: ViewId,
        /// Output file.
        out: PathBuf,
        /// Width in pixels.
        width: u32,
        /// Height in pixels.
        height: u32,
    },
}

/// Parsed command line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cli {
    /// What to do.
    pub mode: Mode,
    /// `--home`: data and settings directory (overrides `HYPSICARE_HOME`).
    pub home: Option<PathBuf>,
    /// `--session`: session to select.
    pub session: Option<SessionId>,
    /// `--view`: start view.
    pub view: Option<ViewId>,
    /// `--demo`: synthetic data.
    pub demo: bool,
    /// `--theme`: theme override.
    pub theme: Option<ThemePreference>,
    /// `--scale`: interface scale override.
    pub scale: Option<UiScale>,
}

fn view_names() -> String {
    ViewId::ALL.iter().map(|v| v.slug()).collect::<Vec<_>>().join(", ")
}

fn parse_view(s: &str) -> Result<ViewId, CliError> {
    ViewId::parse(s).ok_or_else(|| CliError::UnknownView(s.chars().take(40).collect(), view_names()))
}

fn parse_size(s: &str) -> Result<(u32, u32), CliError> {
    let bad = || CliError::BadSize(s.chars().take(40).collect());
    let (w, h) = s.split_once(['x', 'X']).ok_or_else(bad)?;
    let w: u32 = w.parse().map_err(|_| bad())?;
    let h: u32 = h.parse().map_err(|_| bad())?;
    let ok = |v: u32| (MIN_SHOT_EDGE..=MAX_SHOT_EDGE).contains(&v);
    if ok(w) && ok(h) { Ok((w, h)) } else { Err(bad()) }
}

impl Cli {
    /// Parses the arguments after the program name.
    ///
    /// # Errors
    /// [`CliError`] for the first problem found.
    pub fn parse<I, S>(args: I) -> Result<Self, CliError>
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self::parse_os(args.into_iter().map(|s| OsString::from(s.into())))
    }

    /// Parses raw arguments (`std::env::args_os().skip(1)`). Paths (`--home`, the screenshot output) may
    /// hold any bytes; flags and other values must be valid UTF-8, otherwise the result is a [`CliError`].
    /// Never panics.
    ///
    /// # Errors
    /// [`CliError`] for the first problem found.
    pub fn parse_os<I>(args: I) -> Result<Self, CliError>
    where
        I: IntoIterator<Item = OsString>,
    {
        let mut it = args.into_iter();
        let mut cli =
            Self { mode: Mode::Window, home: None, session: None, view: None, demo: false, theme: None, scale: None };
        let set_mode = |cli: &mut Self, m: Mode| -> Result<(), CliError> {
            if cli.mode != Mode::Window {
                return Err(CliError::Conflict("only one of --version, --help and --screenshot may be given".into()));
            }
            cli.mode = m;
            Ok(())
        };
        fn text(it: &mut impl Iterator<Item = OsString>, flag: &'static str) -> Result<String, CliError> {
            it.next().ok_or(CliError::MissingValue(flag))?.into_string().map_err(|_| CliError::NotUnicode(flag))
        }
        while let Some(raw) = it.next() {
            let Some(a) = raw.to_str() else {
                return Err(CliError::UnknownFlag(raw.to_string_lossy().chars().take(40).collect()));
            };
            match a {
                "--version" | "-V" => set_mode(&mut cli, Mode::Version)?,
                "--help" | "-h" => set_mode(&mut cli, Mode::Help)?,
                "--demo" => cli.demo = true,
                "--home" => cli.home = Some(PathBuf::from(it.next().ok_or(CliError::MissingValue("--home"))?)),
                "--session" => {
                    let v = text(&mut it, "--session")?;
                    cli.session = Some(
                        SessionId::try_from(v.clone())
                            .map_err(|_| CliError::BadSession(v.chars().take(60).collect()))?,
                    );
                }
                "--view" => cli.view = Some(parse_view(&text(&mut it, "--view")?)?),
                "--theme" => {
                    let v = text(&mut it, "--theme")?;
                    cli.theme = Some(match v.as_str() {
                        "system" => ThemePreference::System,
                        "dark" => ThemePreference::Dark,
                        "light" => ThemePreference::Light,
                        "black" | "darker" => ThemePreference::Black,
                        _ => return Err(CliError::UnknownTheme(v.chars().take(20).collect())),
                    });
                }
                "--scale" => {
                    let v = text(&mut it, "--scale")?;
                    cli.scale =
                        Some(UiScale::parse(&v).ok_or_else(|| CliError::BadScale(v.chars().take(20).collect()))?);
                }
                "--screenshot" => {
                    let view = parse_view(&text(&mut it, "--screenshot")?)?;
                    let out = PathBuf::from(it.next().ok_or(CliError::MissingValue("--screenshot <view> <out.png>"))?);
                    let size = it
                        .next()
                        .ok_or(CliError::MissingValue("--screenshot <view> <out.png> <WxH>"))?
                        .into_string()
                        .map_err(|_| CliError::NotUnicode("--screenshot"))?;
                    let (width, height) = parse_size(&size)?;
                    set_mode(&mut cli, Mode::Screenshot { view, out, width, height })?;
                }
                other => return Err(CliError::UnknownFlag(other.chars().take(40).collect())),
            }
        }
        Ok(cli)
    }
}

/// The `--help` text.
#[must_use]
pub fn help_text() -> String {
    format!(
        "hypsicare {version}\n\
         Measure, test and record this machine, and say plainly what cannot be measured.\n\n\
         USAGE:\n    hypsicare [OPTIONS]\n\n\
         OPTIONS:\n\
         \x20   --home <dir>                       Use <dir> for settings and data (default: HYPSICARE_HOME or XDG)\n\
         \x20   --session <id>                     Select a recorded session\n\
         \x20   --view <name>                      Start on a view: {views}\n\
         \x20   --demo                             Use synthetic data; nothing is read from or written to the machine\n\
         \x20   --theme system|dark|light|black    Override the saved theme for this run\n\
         \x20   --scale <percent|auto>             Override the saved interface scale for this run (50 to 300)\n\
         \x20   --screenshot <view> <out.png> <WxH>  Render a view offscreen (no window) and exit\n\
         \x20   --version, -V                      Print the version\n\
         \x20   --help, -h                         Print this help\n",
        version = env!("CARGO_PKG_VERSION"),
        views = view_names(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(a: &[&str]) -> Result<Cli, CliError> {
        Cli::parse(a.iter().map(|s| (*s).to_string()))
    }

    #[test]
    fn defaults_open_a_window() {
        let c = p(&[]).expect("parses");
        assert_eq!(c.mode, Mode::Window);
        assert!(!c.demo && c.home.is_none() && c.view.is_none());
    }

    #[test]
    fn all_flags_parse() {
        let c = p(&["--demo", "--home", "/tmp/x", "--view", "moose-bench", "--theme", "light"]).expect("parses");
        assert!(c.demo);
        assert_eq!(c.home, Some(PathBuf::from("/tmp/x")));
        assert_eq!(c.view, Some(ViewId::MooseBench));
        assert_eq!(c.theme, Some(ThemePreference::Light));
        assert_eq!(p(&["--theme", "system"]).expect("parses").theme, Some(ThemePreference::System));
        for name in ["black", "darker"] {
            assert_eq!(p(&["--theme", name]).expect("parses").theme, Some(ThemePreference::Black), "{name}");
        }
        assert!(help_text().contains("system|dark|light|black"));
        assert_eq!(p(&["--scale", "150"]).expect("parses").scale, Some(UiScale::Percent(150)));
        assert_eq!(p(&["--scale", "auto"]).expect("parses").scale, Some(UiScale::Auto));
        assert!(matches!(p(&["--scale", "9000"]), Err(CliError::BadScale(_))));
        assert!(matches!(p(&["--scale"]), Err(CliError::MissingValue(_))));
    }

    #[test]
    fn screenshot_parses_and_validates() {
        let c = p(&["--screenshot", "overview", "/tmp/o.png", "1280x720"]).expect("parses");
        assert_eq!(
            c.mode,
            Mode::Screenshot { view: ViewId::Overview, out: PathBuf::from("/tmp/o.png"), width: 1280, height: 720 }
        );
        assert!(matches!(p(&["--screenshot", "overview", "o.png", "9x9"]), Err(CliError::BadSize(_))));
        assert!(matches!(p(&["--screenshot", "overview", "o.png", "100000x720"]), Err(CliError::BadSize(_))));
        assert!(matches!(p(&["--screenshot", "overview", "o.png"]), Err(CliError::MissingValue(_))));
    }

    #[test]
    fn hostile_input_is_an_error_not_a_panic() {
        for bad in [
            vec!["--view"],
            vec!["--view", "\u{0}\u{1f600}"],
            vec!["--session", "../../etc/passwd"],
            vec!["--theme", "blue"],
            vec!["--nope"],
            vec!["--home"],
            vec!["--version", "--help"],
            vec!["--screenshot", "overview", "o.png", "x"],
        ] {
            assert!(p(&bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn non_utf8_arguments_are_errors_or_paths_never_panics() {
        use std::os::unix::ffi::OsStringExt;
        let bad = || OsString::from_vec(vec![b'/', b't', 0xff, 0xfe]);
        // --home is a path: any bytes are fine
        let c = Cli::parse_os([OsString::from("--home"), bad(), OsString::from("--version")]).expect("parses");
        assert_eq!(c.mode, Mode::Version);
        assert_eq!(c.home.map(|h| h.into_os_string()), Some(bad()));
        // a flag or a text value that is not UTF-8 is a CliError
        assert!(matches!(Cli::parse_os([bad()]), Err(CliError::UnknownFlag(_))));
        assert!(matches!(Cli::parse_os([OsString::from("--view"), bad()]), Err(CliError::NotUnicode("--view"))));
        assert!(matches!(Cli::parse_os([OsString::from("--theme"), bad()]), Err(CliError::NotUnicode(_))));
        assert!(matches!(
            Cli::parse_os([OsString::from("--screenshot"), OsString::from("overview"), bad(), bad()]),
            Err(CliError::NotUnicode(_))
        ));
        // the screenshot output is a path
        let ok = Cli::parse_os(
            ["--screenshot", "overview"].map(OsString::from).into_iter().chain([bad(), OsString::from("800x600")]),
        );
        assert!(ok.is_ok());
    }

    #[test]
    fn version_and_help() {
        assert_eq!(p(&["--version"]).expect("ok").mode, Mode::Version);
        assert_eq!(p(&["-h"]).expect("ok").mode, Mode::Help);
        assert!(help_text().contains("--screenshot"));
    }
}
