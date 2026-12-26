//! Theme tokens (`docs/UI_DESIGN.md` section 2) and their application to egui.
//!
//! Three complete themes exist: dark "Night plumage" (default), light "Eggshell" and "Deep night", a black one for
//! those who want it darker. Every colour a view
//! draws must come from [`Tokens`] or [`SeriesColors`]; nothing else hard-codes a colour. The hex values
//! are checked against the design document by a test, so a drift between code and document fails the build.
//!
//! Switching the theme at runtime is [`Theme::apply`] on the egui context. What is persisted is the
//! [`ThemePreference`] (which may follow the desktop); [`ThemeKind`] is what it resolved to.
//!
//! The module also holds the interface scale ([`UiScale`]) and the contrast arithmetic the colour rules are
//! tested with ([`contrast`], [`composite`], [`Tokens::on_fill`]).

use egui::{Color32, Context, CornerRadius, FontFamily, FontId, Stroke, TextStyle, Visuals};
use serde::{Deserialize, Serialize};

/// The height of every button, checkbox and text field, points.
pub const BUTTON_HEIGHT: f32 = 24.0;

/// Room around the text of a button or field, points. Body text (14 high) fills [`BUTTON_HEIGHT`] with it: egui puts
/// the text of a field at the top of its room, so with room to spare it would stand higher than its neighbours.
pub const CONTROL_PADDING: egui::Vec2 = egui::Vec2::new(8.0, 5.0);

/// The height of the full-width button that starts tests (Stability, Hypsi Bench), points.
pub const MAIN_BUTTON_HEIGHT: f32 = 32.0;

/// The most a drop-down list shows before it scrolls, points: eleven entries, so that short lists do not scroll.
const COMBO_HEIGHT: f32 = 360.0;

/// Body text size in points.
pub const SIZE_BODY: f32 = 12.5;
/// Caption text size in points.
pub const SIZE_CAPTION: f32 = 11.0;
/// Section heading size in points.
pub const SIZE_SECTION: f32 = 15.0;
/// Page title size in points.
pub const SIZE_TITLE: f32 = 20.0;
/// Spacing unit (4 px); every gap is a multiple of it.
pub const SPACE: f32 = 4.0;
/// Card inner padding.
pub const CARD_PADDING: f32 = 12.0;
/// Card corner radius.
pub const CARD_RADIUS: u8 = 6;
/// Smallest window size (width, height) in points.
pub const MIN_WINDOW: (f32, f32) = (480.0, 480.0);
/// The size a new window opens at where the screen has room for it.
pub const FIRST_WINDOW: (f32, f32) = (1280.0, 800.0);
/// What a title bar and a panel take of the screen's height, in points at 100 %.
const DESKTOP_CHROME: f32 = 100.0;

/// For a screen of `monitor` points (at 100 %): `None` where a window of [`FIRST_WINDOW`] fits with its title
/// bar beside a panel, else the size the window should have before it is maximised (what it returns to).
#[must_use]
pub fn first_window_fit(monitor: egui::Vec2) -> Option<egui::Vec2> {
    let (w, h) = FIRST_WINDOW;
    let room = egui::vec2(monitor.x, monitor.y - DESKTOP_CHROME);
    if !(monitor.x > 0.0 && monitor.y > 0.0) || (room.x >= w && room.y >= h) {
        return None;
    }
    Some(egui::vec2(room.x.min(w), room.y.min(h)).max(egui::vec2(MIN_WINDOW.0, MIN_WINDOW.1)))
}
/// Alpha (of 255) of the accent tint behind selected rows and selected labels. Text stays 4.5:1 on it.
pub const SELECTION_ALPHA: u8 = 30;
/// Alpha (of 255) of the tint behind a filled chip. Its label stays 4.5:1 on it.
pub const CHIP_ALPHA: u8 = 36;
/// The text style used for section headings.
pub const SECTION_STYLE: &str = "Section";

/// Size of the monospace face against the proportional one. Its lines are a little taller, and rounded to whole
/// pixels that put numbers a pixel under the words beside them; at this size the two agree at body size.
const MONO_SCALE: f32 = 0.98;

/// Gives `ctx` the fonts of the interface: egui's own, the monospace one fitted to the other. Called once, before
/// the first text is laid out.
pub fn install_fonts(ctx: &Context) {
    let mut fonts = egui::FontDefinitions::default();
    let mono = fonts.families.get(&FontFamily::Monospace).and_then(|f| f.first()).cloned();
    if let Some(face) = mono.and_then(|name| fonts.font_data.get_mut(&name)) {
        std::sync::Arc::make_mut(face).tweak.scale = MONO_SCALE;
    }
    ctx.set_fonts(fonts);
}

const THEME_MEMORY_ID: &str = "hypsicare-active-theme";

/// The theme most recently applied to `ctx` with [`Theme::apply`] (dark if none was applied yet).
#[must_use]
pub fn current(ctx: &Context) -> Theme {
    ctx.data(|d| d.get_temp::<Theme>(egui::Id::unique(THEME_MEMORY_ID))).unwrap_or_default()
}

/// The corner colour of the Hypsi Bench studio backdrop: what surrounds the rendered picture, in every theme.
pub const BENCH_STUDIO: Color32 = Color32::from_rgb(0, 20, 54);

/// The text style for section headings, see [`SIZE_SECTION`].
#[must_use]
pub fn section_style() -> TextStyle {
    TextStyle::Name(SECTION_STYLE.into())
}

/// Which of the themes is active. Persisted in `config.toml` as `dark` / `light` / `black`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum ThemeKind {
    /// "Night plumage", the default.
    #[default]
    Dark,
    /// "Eggshell".
    Light,
    /// "Deep night": the dark theme on true black grounds.
    #[serde(alias = "darker")]
    Black,
}

impl ThemeKind {
    /// All kinds, the default first.
    pub const ALL: [ThemeKind; 3] = [ThemeKind::Dark, ThemeKind::Light, ThemeKind::Black];

    /// Human name of the theme.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Dark => "Night plumage (dark)",
            Self::Light => "Eggshell (light)",
            Self::Black => "Deep night (black)",
        }
    }

    /// The opposite theme: light for either dark one, and the default dark for light.
    #[must_use]
    pub fn toggled(self) -> Self {
        match self {
            Self::Dark | Self::Black => Self::Light,
            Self::Light => Self::Dark,
        }
    }

    /// Parses `dark` / `light` / `black` or `darker` (case-insensitive).
    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "dark" => Some(Self::Dark),
            "light" => Some(Self::Light),
            "black" | "darker" => Some(Self::Black),
            _ => None,
        }
    }
}

/// Which theme the user asked for. Persisted in `config.toml` under the key `theme` as `system`, `dark`,
/// `light` or `black`. [`ThemePreference::resolve`] turns it into the [`ThemeKind`] that is drawn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum ThemePreference {
    /// Follow the desktop's colour scheme.
    System,
    /// Always "Night plumage" (the default).
    #[default]
    Dark,
    /// Always "Eggshell".
    Light,
    /// Always "Deep night". Following the desktop never picks it.
    #[serde(alias = "darker")]
    Black,
}

impl ThemePreference {
    /// The choices in the order the switch shows them.
    pub const ALL: [ThemePreference; 4] = [Self::System, Self::Light, Self::Dark, Self::Black];

    /// The theme to draw, given what the desktop reports (`None`: unknown or no preference, which is dark).
    #[must_use]
    pub fn resolve(self, desktop: Option<ThemeKind>) -> ThemeKind {
        match self {
            Self::System => desktop.unwrap_or(ThemeKind::Dark),
            Self::Dark => ThemeKind::Dark,
            Self::Light => ThemeKind::Light,
            Self::Black => ThemeKind::Black,
        }
    }

    /// Parses `system` / `dark` / `light` / `black` or `darker` (case-insensitive).
    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "system" => Some(Self::System),
            other => ThemeKind::parse(other).map(Self::from),
        }
    }
}

impl From<ThemeKind> for ThemePreference {
    fn from(k: ThemeKind) -> Self {
        match k {
            ThemeKind::Dark => Self::Dark,
            ThemeKind::Light => Self::Light,
            ThemeKind::Black => Self::Black,
        }
    }
}

impl PartialEq<ThemeKind> for ThemePreference {
    fn eq(&self, k: &ThemeKind) -> bool {
        *self == Self::from(*k)
    }
}

/// The percentages the scale buttons and `Ctrl+` / `Ctrl-` step through.
pub const SCALE_STEPS: [u16; 9] = [75, 80, 90, 100, 110, 125, 150, 175, 200];

/// The interface scale the user asked for: `"auto"` or a percentage under the `config.toml` key `ui_scale`.
/// It is applied with egui's zoom factor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum UiScale {
    /// Picked from the window size, see [`auto_percent`].
    #[default]
    Auto,
    /// A fixed percentage, [`UiScale::MIN`] to [`UiScale::MAX`].
    Percent(u16),
}

impl UiScale {
    /// Smallest percentage accepted.
    pub const MIN: u16 = 50;
    /// Largest percentage accepted.
    pub const MAX: u16 = 300;

    /// Forces a percentage into the accepted range.
    #[must_use]
    pub fn sanitized(self) -> Self {
        match self {
            Self::Auto => Self::Auto,
            Self::Percent(p) => Self::Percent(p.clamp(Self::MIN, Self::MAX)),
        }
    }

    /// Parses `auto` or a percentage (`150` or `150%`) within the accepted range.
    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        let s = s.trim();
        if s.eq_ignore_ascii_case("auto") {
            return Some(Self::Auto);
        }
        let p: u16 = s.strip_suffix('%').unwrap_or(s).trim().parse().ok()?;
        (Self::MIN..=Self::MAX).contains(&p).then_some(Self::Percent(p))
    }

    /// The percentage asked for in a window of `native` points (the size at 100 %), before the window's
    /// limit ([`limit_percent`]). `previous` is the last automatic percentage, for the hysteresis of
    /// [`UiScale::Auto`]; it is `None` at the start and after a fixed choice.
    #[must_use]
    pub fn percent(self, native: egui::Vec2, previous: Option<u16>) -> u16 {
        match self.sanitized() {
            Self::Auto => auto_percent(native, previous),
            Self::Percent(p) => p,
        }
    }
}

impl Serialize for UiScale {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Auto => s.serialize_str("auto"),
            Self::Percent(p) => s.serialize_u16(*p),
        }
    }
}

impl<'de> Deserialize<'de> for UiScale {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl serde::de::Visitor<'_> for V {
            type Value = UiScale;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("\"auto\" or a percentage")
            }
            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<UiScale, E> {
                if v == "auto" { Ok(UiScale::Auto) } else { Err(E::custom("not \"auto\" or a percentage")) }
            }
            // out of range numbers are kept here and clamped by `Settings::sanitized`
            fn visit_i64<E: serde::de::Error>(self, v: i64) -> Result<UiScale, E> {
                Ok(UiScale::Percent(u16::try_from(v.max(0)).unwrap_or(u16::MAX)))
            }
            fn visit_u64<E: serde::de::Error>(self, v: u64) -> Result<UiScale, E> {
                Ok(UiScale::Percent(u16::try_from(v).unwrap_or(u16::MAX)))
            }
        }
        d.deserialize_any(V)
    }
}

/// The fewest points the shorter side of the window keeps when the interface is enlarged.
pub const MIN_SCALED_POINTS: f32 = 320.0;

/// The percentage actually drawn in a window of `native` points when `percent` is asked for: an enlargement
/// that would leave the shorter side under [`MIN_SCALED_POINTS`] is cut down to the largest step that does
/// not. Never cuts below 100 % and leaves 100 % and less alone. The saved choice is not changed.
#[must_use]
pub fn limit_percent(percent: u16, native: egui::Vec2) -> u16 {
    let short = native.x.min(native.y);
    // half a point of slack: the size comes back from egui with rounding error
    let room = (short + 0.5) / MIN_SCALED_POINTS * 100.0;
    if percent <= 100 || !room.is_finite() || f32::from(percent) <= room {
        return percent;
    }
    SCALE_STEPS.into_iter().rev().find(|s| *s <= percent && f32::from(*s) <= room).unwrap_or(100).max(100)
}

/// Window sizes (in points at 100 %) from which [`auto_percent`] enlarges the interface.
const AUTO_TIERS: [(u16, f32, f32); 2] = [(150, 3400.0, 1900.0), (125, 2200.0, 1200.0)];
/// How far below a threshold a window may shrink before the scale steps back down.
pub const AUTO_HYSTERESIS: f32 = 0.05;

fn auto_tier(w: f32, h: f32, slack: f32) -> u16 {
    AUTO_TIERS.iter().find(|(_, tw, th)| w >= tw * slack && h >= th * slack).map_or(100, |t| t.0)
}

/// The automatic scale for a window of `native` points: 100 % normally, 125 % from 2200x1200, 150 % from
/// 3400x1900, never under 100 %. A window already scaled up stays so until it is 5 % under the threshold,
/// so resizing across it does not flicker.
#[must_use]
pub fn auto_percent(native: egui::Vec2, previous: Option<u16>) -> u16 {
    let up = auto_tier(native.x, native.y, 1.0);
    // only a percentage Auto itself can pick holds anything
    let Some(prev) = previous.filter(|p| *p == 100 || AUTO_TIERS.iter().any(|t| t.0 == *p)) else { return up };
    let held = auto_tier(native.x, native.y, 1.0 - AUTO_HYSTERESIS);
    up.max(held.min(prev))
}

/// The next step above (`up`) or below `percent`; the end steps are kept.
#[must_use]
pub fn scale_step(percent: u16, up: bool) -> u16 {
    if up {
        SCALE_STEPS
            .into_iter()
            .find(|s| *s > percent)
            .unwrap_or_else(|| percent.max(SCALE_STEPS[SCALE_STEPS.len() - 1]))
    } else {
        SCALE_STEPS.into_iter().rev().find(|s| *s < percent).unwrap_or_else(|| percent.min(SCALE_STEPS[0]))
    }
}

/// WCAG relative luminance of an opaque colour.
#[must_use]
pub fn luminance(c: Color32) -> f32 {
    let f = |v: u8| {
        let v = f32::from(v) / 255.0;
        if v <= 0.040_45 { v / 12.92 } else { ((v + 0.055) / 1.055).powf(2.4) }
    };
    0.2126 * f(c.r()) + 0.7152 * f(c.g()) + 0.0722 * f(c.b())
}

/// WCAG contrast ratio of two opaque colours, 1 to 21.
#[must_use]
pub fn contrast(a: Color32, b: Color32) -> f32 {
    let (x, y) = (luminance(a), luminance(b));
    (x.max(y) + 0.05) / (x.min(y) + 0.05)
}

/// The colour seen when `fg` is painted with `alpha` (of 255) over the opaque `bg` (egui blends the stored
/// sRGB values).
#[must_use]
pub fn composite(fg: Color32, alpha: u8, bg: Color32) -> Color32 {
    let a = f32::from(alpha) / 255.0;
    let m = |f: u8, b: u8| (f32::from(f) * a + f32::from(b) * (1.0 - a)).round().clamp(0.0, 255.0) as u8;
    Color32::from_rgb(m(fg.r(), bg.r()), m(fg.g(), bg.g()), m(fg.b(), bg.b()))
}

impl Tokens {
    /// The label colour for a filled button or bar in `fill`: `text` or the window colour, whichever reads
    /// better.
    #[must_use]
    pub fn on_fill(&self, fill: Color32) -> Color32 {
        if contrast(self.text, fill) >= contrast(self.bg_window, fill) { self.text } else { self.bg_window }
    }

    /// An opaque fill for a progress bar in `color` with its label on it: as strong as it can be while
    /// `text` stays 4.5:1 on it. Use as `ProgressBar::new(f).fill(t.progress_fill(t.accent))`.
    #[must_use]
    pub fn progress_fill(&self, color: Color32) -> Color32 {
        (0..=24u8)
            .rev()
            .map(|k| composite(color, 8 + k * 8, self.bg_raised))
            .find(|c| contrast(self.text, *c) >= 4.6)
            .unwrap_or(self.bg_hover)
    }
}

/// The colour tokens of UI_DESIGN section 2.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Tokens {
    /// `bg.window`: the window.
    pub bg_window: Color32,
    /// `bg.panel`: side rail and panels.
    pub bg_panel: Color32,
    /// `bg.raised`: cards, table header, inputs.
    pub bg_raised: Color32,
    /// `bg.hover`: hover and selection.
    pub bg_hover: Color32,
    /// `line`: separators and grid.
    pub line: Color32,
    /// `line.control`: the outline of a button, checkbox, radio button or text field.
    pub line_control: Color32,
    /// `text.strong`: text marked strong (sub-headings, titles of findings); the bundled face has no bold.
    pub text_strong: Color32,
    /// `text`: primary text.
    pub text: Color32,
    /// `text.dim`: secondary text.
    pub text_dim: Color32,
    /// `text.faint`: captions and disabled text.
    pub text_faint: Color32,
    /// `accent`: primary action, selection, focus ring.
    pub accent: Color32,
    /// `accent.2`: links and secondary emphasis.
    pub accent_2: Color32,
    /// `ok`: completed with no errors detected.
    pub ok: Color32,
    /// `warn`: suspected / needs attention.
    pub warn: Color32,
    /// `crit`: verified error, failure.
    pub crit: Color32,
    /// `info`: neutral notice.
    pub info: Color32,
}

/// The kinds of series that have a fixed colour in every graph.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SeriesKind {
    /// CPU.
    Cpu,
    /// GPU.
    Gpu,
    /// System memory.
    Ram,
    /// Video memory.
    Vram,
    /// Disk.
    Disk,
    /// Network.
    Network,
    /// Temperature.
    Temperature,
    /// Power.
    Power,
    /// Fan.
    Fan,
}

impl SeriesKind {
    /// All kinds in the order of the design document.
    pub const ALL: [SeriesKind; 9] = [
        Self::Cpu,
        Self::Gpu,
        Self::Ram,
        Self::Vram,
        Self::Disk,
        Self::Network,
        Self::Temperature,
        Self::Power,
        Self::Fan,
    ];
}

/// Series colours; the same hue in every theme; only light darkens them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SeriesColors {
    /// CPU.
    pub cpu: Color32,
    /// GPU.
    pub gpu: Color32,
    /// RAM.
    pub ram: Color32,
    /// VRAM.
    pub vram: Color32,
    /// Disk.
    pub disk: Color32,
    /// Network.
    pub network: Color32,
    /// Temperature.
    pub temperature: Color32,
    /// Power.
    pub power: Color32,
    /// Fan.
    pub fan: Color32,
}

impl SeriesColors {
    /// The colour of one kind.
    #[must_use]
    pub fn get(&self, kind: SeriesKind) -> Color32 {
        match kind {
            SeriesKind::Cpu => self.cpu,
            SeriesKind::Gpu => self.gpu,
            SeriesKind::Ram => self.ram,
            SeriesKind::Vram => self.vram,
            SeriesKind::Disk => self.disk,
            SeriesKind::Network => self.network,
            SeriesKind::Temperature => self.temperature,
            SeriesKind::Power => self.power,
            SeriesKind::Fan => self.fan,
        }
    }
}

const fn hex(rgb: u32) -> Color32 {
    Color32::from_rgb((rgb >> 16) as u8, (rgb >> 8) as u8, rgb as u8)
}

/// The dark series colours exactly as in the design document.
const SERIES_DARK: SeriesColors = SeriesColors {
    cpu: hex(0x6aa9f0),
    gpu: hex(0x5fc98b),
    ram: hex(0xc58af9),
    vram: hex(0xf78fb3),
    disk: hex(0xe3aa3c),
    network: hex(0x4fd1d9),
    temperature: hex(0xef7a5b),
    power: hex(0xf2d35e),
    fan: hex(0x9fb4c0),
};

/// Lightness reduction applied to the series colours in the light theme (HSL lightness, absolute).
pub const LIGHT_SERIES_LIGHTNESS_DELTA: f32 = -0.17;

/// Converts to HSL (h in 0..360, s and l in 0..1).
#[must_use]
pub fn to_hsl(c: Color32) -> (f32, f32, f32) {
    let r = f32::from(c.r()) / 255.0;
    let g = f32::from(c.g()) / 255.0;
    let b = f32::from(c.b()) / 255.0;
    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    let l = (max + min) / 2.0;
    let d = max - min;
    if d == 0.0 {
        return (0.0, 0.0, l);
    }
    let s = d / (1.0 - (2.0 * l - 1.0).abs());
    let h = if max == r {
        60.0 * (((g - b) / d).rem_euclid(6.0))
    } else if max == g {
        60.0 * ((b - r) / d + 2.0)
    } else {
        60.0 * ((r - g) / d + 4.0)
    };
    (h, s, l)
}

/// Converts from HSL.
#[must_use]
pub fn from_hsl(h: f32, s: f32, l: f32) -> Color32 {
    let c = (1.0 - (2.0 * l - 1.0).abs()) * s;
    let hp = (h.rem_euclid(360.0)) / 60.0;
    let x = c * (1.0 - (hp.rem_euclid(2.0) - 1.0).abs());
    let (r1, g1, b1) = match hp as u32 {
        0 => (c, x, 0.0),
        1 => (x, c, 0.0),
        2 => (0.0, c, x),
        3 => (0.0, x, c),
        4 => (x, 0.0, c),
        _ => (c, 0.0, x),
    };
    let m = l - c / 2.0;
    let q = |v: f32| ((v + m).clamp(0.0, 1.0) * 255.0).round() as u8;
    Color32::from_rgb(q(r1), q(g1), q(b1))
}

/// Returns `c` with its HSL lightness changed by `delta` (hue and saturation kept).
#[must_use]
pub fn adjust_lightness(c: Color32, delta: f32) -> Color32 {
    let (h, s, l) = to_hsl(c);
    from_hsl(h, s, (l + delta).clamp(0.0, 1.0))
}

/// Contrast a graph line keeps against every light ground.
const SERIES_MIN_CONTRAST: f32 = 3.05;

/// `c` darkened by at least [`LIGHT_SERIES_LIGHTNESS_DELTA`], further where the line would still be too pale
/// on the light grounds.
fn light_series_color(c: Color32, grounds: &[Color32]) -> Color32 {
    let mut delta = LIGHT_SERIES_LIGHTNESS_DELTA;
    loop {
        let out = adjust_lightness(c, delta);
        if delta <= -0.6 || grounds.iter().all(|g| contrast(out, *g) >= SERIES_MIN_CONTRAST) {
            return out;
        }
        delta -= 0.01;
    }
}

fn light_series(grounds: &[Color32]) -> SeriesColors {
    let a = |c| light_series_color(c, grounds);
    let d = SERIES_DARK;
    SeriesColors {
        cpu: a(d.cpu),
        gpu: a(d.gpu),
        ram: a(d.ram),
        vram: a(d.vram),
        disk: a(d.disk),
        network: a(d.network),
        temperature: a(d.temperature),
        power: a(d.power),
        fan: a(d.fan),
    }
}

/// A theme: colour tokens plus series colours.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Theme {
    /// Which theme this is.
    pub kind: ThemeKind,
    /// Colour tokens.
    pub tokens: Tokens,
    /// Series colours.
    pub series: SeriesColors,
}

impl Theme {
    /// "Night plumage".
    #[must_use]
    pub fn dark() -> Self {
        Self {
            kind: ThemeKind::Dark,
            tokens: Tokens {
                bg_window: hex(0x07131f),
                bg_panel: hex(0x0b1c2b),
                bg_raised: hex(0x11283a),
                bg_hover: hex(0x193549),
                line: hex(0x213d52),
                line_control: hex(0x587890),
                text_strong: hex(0xfffbf0),
                text: hex(0xdedbce),
                text_dim: hex(0xb0bfc3),
                text_faint: hex(0x92a3ac),
                accent: hex(0xf0a92e),
                accent_2: hex(0x3fb58a),
                ok: hex(0x5fc98b),
                warn: hex(0xf08c3a),
                crit: hex(0xf37a7a),
                info: hex(0x6aa9f0),
            },
            series: SERIES_DARK,
        }
    }

    /// "Eggshell".
    #[must_use]
    pub fn light() -> Self {
        Self {
            kind: ThemeKind::Light,
            tokens: Tokens {
                bg_window: hex(0xf6f3ea),
                bg_panel: hex(0xfffdf7),
                bg_raised: hex(0xece8dc),
                bg_hover: hex(0xe0dccd),
                line: hex(0xd2cdbb),
                line_control: hex(0x807b69),
                text_strong: hex(0x000a14),
                text: hex(0x1f3344),
                text_dim: hex(0x3d4f5c),
                text_faint: hex(0x525d63),
                accent: hex(0x805104),
                accent_2: hex(0x13674d),
                ok: hex(0x17683c),
                warn: hex(0x904606),
                crit: hex(0xa82929),
                info: hex(0x2159a6),
            },
            series: light_series(&[hex(0xf6f3ea), hex(0xfffdf7), hex(0xece8dc)]),
        }
    }

    /// "Deep night": true black grounds and a slightly softer text than the dark theme, whose accent, state
    /// and series colours it keeps.
    #[must_use]
    pub fn black() -> Self {
        let dark = Self::dark();
        Self {
            kind: ThemeKind::Black,
            tokens: Tokens {
                bg_window: hex(0x000000),
                bg_panel: hex(0x04090e),
                bg_raised: hex(0x0a131b),
                bg_hover: hex(0x14222d),
                line: hex(0x1a2a36),
                text_strong: hex(0xf6f1e3),
                text: hex(0xd3d0c4),
                ..dark.tokens
            },
            series: dark.series,
        }
    }

    /// The theme of a kind.
    #[must_use]
    pub fn of(kind: ThemeKind) -> Self {
        match kind {
            ThemeKind::Dark => Self::dark(),
            ThemeKind::Light => Self::light(),
            ThemeKind::Black => Self::black(),
        }
    }

    /// The colour for a series kind.
    #[must_use]
    pub fn series_color(&self, kind: SeriesKind) -> Color32 {
        self.series.get(kind)
    }

    /// `true` for the dark and black themes.
    #[must_use]
    pub fn is_dark(&self) -> bool {
        self.kind != ThemeKind::Light
    }

    /// A translucent version of a colour (for fills and hatching).
    #[must_use]
    pub fn alpha(c: Color32, a: u8) -> Color32 {
        Color32::from_rgba_unmultiplied(c.r(), c.g(), c.b(), a)
    }

    /// Applies fonts sizes, spacing and colours to the egui context and remembers the theme so widgets can
    /// find it with [`current`]. Cheap enough to call on every theme switch; callers skip it when the theme
    /// did not change.
    pub fn apply(&self, ctx: &Context) {
        let me = *self;
        ctx.data_mut(|d| d.insert_temp(egui::Id::unique(THEME_MEMORY_ID), me));
        ctx.set_theme(if self.is_dark() { egui::Theme::Dark } else { egui::Theme::Light });
        let t = self.tokens;
        let mut style = (*ctx.global_style()).clone();
        style.text_styles = [
            (TextStyle::Body, FontId::new(SIZE_BODY, FontFamily::Proportional)),
            (TextStyle::Button, FontId::new(SIZE_BODY, FontFamily::Proportional)),
            (TextStyle::Small, FontId::new(SIZE_CAPTION, FontFamily::Proportional)),
            (TextStyle::Heading, FontId::new(SIZE_TITLE, FontFamily::Proportional)),
            (TextStyle::Monospace, FontId::new(SIZE_BODY, FontFamily::Monospace)),
            (section_style(), FontId::new(SIZE_SECTION, FontFamily::Proportional)),
        ]
        .into();
        style.spacing.item_spacing = egui::vec2(2.0 * SPACE, 2.0 * SPACE);
        style.spacing.button_padding = CONTROL_PADDING;
        style.spacing.window_margin = egui::Margin::same(CARD_PADDING as i8);
        style.spacing.interact_size.y = BUTTON_HEIGHT;
        style.spacing.combo_height = COMBO_HEIGHT;
        // the scroll bar runs in the margin beside the content, not over its edge: see `widgets::scroll_bar_room`
        style.spacing.scroll.bar_width = 8.0;
        style.spacing.scroll.bar_outer_margin = -5.0;

        let mut v = if self.is_dark() { Visuals::dark() } else { Visuals::light() };
        let r = CornerRadius::same(CARD_RADIUS);
        v.panel_fill = t.bg_window;
        v.window_fill = t.bg_panel;
        v.window_stroke = Stroke::new(1.0, t.line);
        v.window_corner_radius = r;
        v.menu_corner_radius = r;
        v.window_shadow = egui::Shadow::NONE;
        v.popup_shadow = egui::Shadow::NONE;
        // the track of a progress bar, which stands on cards as well as on the page
        v.extreme_bg_color = t.line;
        v.text_edit_bg_color = Some(t.bg_raised);
        v.faint_bg_color = Self::alpha(t.bg_raised, 120);
        v.override_text_color = Some(t.text);
        v.hyperlink_color = t.accent_2;
        v.warn_fg_color = t.warn;
        v.error_fg_color = t.crit;
        v.selection.bg_fill = Self::alpha(t.accent, SELECTION_ALPHA);
        v.selection.stroke = Stroke::new(1.0, t.accent);
        for w in [
            &mut v.widgets.noninteractive,
            &mut v.widgets.inactive,
            &mut v.widgets.hovered,
            &mut v.widgets.active,
            &mut v.widgets.open,
        ] {
            w.corner_radius = r;
        }
        v.widgets.noninteractive.bg_fill = t.bg_panel;
        v.widgets.noninteractive.weak_bg_fill = t.bg_panel;
        v.widgets.noninteractive.bg_stroke = Stroke::new(1.0, t.line);
        v.widgets.noninteractive.fg_stroke = Stroke::new(1.0, t.text);
        v.widgets.inactive.bg_fill = t.bg_raised;
        v.widgets.inactive.weak_bg_fill = t.bg_raised;
        v.widgets.inactive.bg_stroke = Stroke::new(1.0, t.line_control);
        v.widgets.inactive.fg_stroke = Stroke::new(1.0, t.text);
        v.widgets.hovered.bg_fill = t.bg_hover;
        v.widgets.hovered.weak_bg_fill = t.bg_hover;
        v.widgets.hovered.bg_stroke = Stroke::new(1.0, t.accent);
        v.widgets.hovered.fg_stroke = Stroke::new(1.5, t.text);
        v.widgets.active.bg_fill = t.bg_hover;
        v.widgets.active.weak_bg_fill = t.bg_hover;
        v.widgets.active.bg_stroke = Stroke::new(1.0, t.accent);
        // egui takes the colour of strong text from here
        v.widgets.active.fg_stroke = Stroke::new(2.0, t.text_strong);
        v.widgets.open.bg_fill = t.bg_hover;
        v.widgets.open.weak_bg_fill = t.bg_hover;
        v.widgets.open.bg_stroke = Stroke::new(1.0, t.line_control);
        v.widgets.open.fg_stroke = Stroke::new(1.0, t.text);
        style.visuals = v;
        ctx.set_global_style(style);
    }
}

impl Default for Theme {
    fn default() -> Self {
        Self::dark()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DOC: &str = include_str!("../../../docs/UI_DESIGN.md");

    fn parse_hex(s: &str) -> Color32 {
        let s = s.trim().trim_matches('`').trim_start_matches('#');
        let v = u32::from_str_radix(s, 16).expect("hex colour in the design document");
        hex(v)
    }

    /// Parses the token table of section 2 into (token, [dark, light, black]).
    fn token_rows() -> Vec<(String, [Color32; 3])> {
        let sec = DOC.split("## 2. Theme tokens").nth(1).expect("section 2");
        let sec = sec.split("\n## 3.").next().expect("section 2 end");
        sec.lines()
            .filter(|l| l.starts_with("| `"))
            .map(|l| {
                let cells: Vec<&str> = l.split('|').map(str::trim).collect();
                (cells[1].trim_matches('`').to_string(), [2, 3, 4].map(|i| parse_hex(cells[i])))
            })
            .collect()
    }

    fn token_of(t: &Tokens, name: &str) -> Color32 {
        match name {
            "bg.window" => t.bg_window,
            "bg.panel" => t.bg_panel,
            "bg.raised" => t.bg_raised,
            "bg.hover" => t.bg_hover,
            "line" => t.line,
            "line.control" => t.line_control,
            "text.strong" => t.text_strong,
            "text" => t.text,
            "text.dim" => t.text_dim,
            "text.faint" => t.text_faint,
            "accent" => t.accent,
            "accent.2" => t.accent_2,
            "ok" => t.ok,
            "warn" => t.warn,
            "crit" => t.crit,
            "info" => t.info,
            other => panic!("unknown token {other} in the design document"),
        }
    }

    #[test]
    fn tokens_match_the_design_document_exactly() {
        let rows = token_rows();
        assert_eq!(rows.len(), 16, "the design document lists 16 tokens");
        for (name, documented) in rows {
            for (kind, colour) in ThemeKind::ALL.into_iter().zip(documented) {
                assert_eq!(token_of(&Theme::of(kind).tokens, &name), colour, "{kind:?} {name}");
            }
        }
    }

    #[test]
    fn dark_series_colours_match_the_design_document() {
        let mut it = DOC.lines().skip_while(|l| !l.starts_with("Series colours"));
        let text = format!("{}\n{}", it.next().expect("series line"), it.next().expect("series line 2"));
        let find = |name: &str| -> Color32 {
            let i = text.find(&format!("{name} `#")).unwrap_or_else(|| panic!("series {name}"));
            let s = &text[i + name.len() + 2..];
            parse_hex(&s[..8])
        };
        let d = Theme::dark().series;
        assert_eq!(d.cpu, find("CPU"));
        assert_eq!(d.gpu, find("GPU"));
        assert_eq!(d.ram, find("RAM"));
        assert_eq!(d.vram, find("VRAM"));
        assert_eq!(d.disk, find("Disk"));
        assert_eq!(d.network, find("Network"));
        assert_eq!(d.temperature, find("Temperature"));
        assert_eq!(d.power, find("Power"));
        assert_eq!(d.fan, find("Fan"));
    }

    #[test]
    fn light_series_keep_their_hue_and_only_change_lightness() {
        for kind in SeriesKind::ALL {
            let d = to_hsl(Theme::dark().series_color(kind));
            let l = to_hsl(Theme::light().series_color(kind));
            assert!((d.0 - l.0).abs() < 4.0, "{kind:?} hue {} vs {}", d.0, l.0);
            assert!(l.2 < d.2, "{kind:?} must be darker on the light ground");
        }
    }

    #[test]
    fn type_scale_and_spacing_follow_the_design() {
        assert_eq!((SIZE_BODY, SIZE_CAPTION, SIZE_SECTION, SIZE_TITLE), (12.5, 11.0, 15.0, 20.0));
        assert_eq!((SPACE, CARD_PADDING, CARD_RADIUS), (4.0, 12.0, 6));
        assert_eq!(MIN_WINDOW, (480.0, 480.0));
    }

    #[test]
    fn apply_sets_the_text_styles_and_window_colour() {
        let ctx = Context::default();
        for kind in ThemeKind::ALL {
            let th = Theme::of(kind);
            th.apply(&ctx);
            let s = ctx.global_style();
            assert_eq!(s.text_styles[&TextStyle::Body].size, SIZE_BODY);
            assert_eq!(s.text_styles[&TextStyle::Small].size, SIZE_CAPTION);
            assert_eq!(s.text_styles[&section_style()].size, SIZE_SECTION);
            assert_eq!(s.text_styles[&TextStyle::Heading].size, SIZE_TITLE);
            assert_eq!(s.visuals.panel_fill, th.tokens.bg_window);
            assert_eq!(s.visuals.selection.stroke.color, th.tokens.accent);
        }
    }

    /// The colour rules of the design: every text token is 4.5:1 on every ground it is drawn on, including
    /// inside chips, selected rows, filled buttons and progress bars; graph lines are 3:1.
    #[test]
    fn contrast_rules_hold_in_every_theme() {
        for kind in ThemeKind::ALL {
            let th = Theme::of(kind);
            let t = th.tokens;
            let grounds = [("window", t.bg_window), ("panel", t.bg_panel), ("raised", t.bg_raised)];
            let check = |what: &str, fg: Color32, bg: Color32, min: f32| {
                let c = contrast(fg, bg);
                assert!(c >= min, "{kind:?} {what}: {c:.2} < {min}");
            };
            let texts = [
                ("text.strong", t.text_strong),
                ("text", t.text),
                ("text.dim", t.text_dim),
                ("text.faint", t.text_faint),
            ];
            for (name, c) in texts {
                for (g, bg) in grounds.iter().copied().chain([("hover", t.bg_hover)]) {
                    check(&format!("{name} on {g}"), c, bg, 4.5);
                }
            }
            for (g, bg) in grounds {
                check(&format!("control outline on {g}"), t.line_control, bg, 3.0);
                check(&format!("track of a progress bar on {g}"), t.line, bg, 1.2);
            }
            check("text on the track of a progress bar", t.text, t.line, 4.5);
            check("strong text beside normal text", t.text_strong, t.text, 1.3);
            let states = [
                ("accent", t.accent),
                ("accent.2", t.accent_2),
                ("ok", t.ok),
                ("warn", t.warn),
                ("crit", t.crit),
                ("info", t.info),
            ];
            for (name, c) in states {
                for (g, bg) in grounds {
                    check(&format!("{name} on {g}"), c, bg, 4.5);
                }
                check(&format!("label on a {name} button"), t.on_fill(c), c, 4.5);
                check(&format!("text on a {name} progress bar"), t.text, t.progress_fill(c), 4.5);
                check(&format!("{name} progress bar on its track"), t.progress_fill(c), t.line, 1.25);
            }
            for (name, c) in states.into_iter().chain([("text.faint", t.text_faint), ("text.dim", t.text_dim)]) {
                for (g, bg) in grounds {
                    check(&format!("{name} chip on {g}"), c, composite(c, CHIP_ALPHA, bg), 4.5);
                }
            }
            for (g, bg) in grounds {
                let row = composite(t.accent, SELECTION_ALPHA, bg);
                for (name, c) in [
                    ("text.strong", t.text_strong),
                    ("text", t.text),
                    ("text.dim", t.text_dim),
                    ("text.faint", t.text_faint),
                    ("accent", t.accent),
                    ("accent.2", t.accent_2),
                    ("warn", t.warn),
                    ("crit", t.crit),
                ] {
                    check(&format!("{name} in a selected row on {g}"), c, row, 4.5);
                }
                for k in SeriesKind::ALL {
                    check(&format!("{k:?} line on {g}"), th.series_color(k), bg, 3.0);
                }
            }
            if kind == ThemeKind::Black {
                check("control outline on hover", t.line_control, t.bg_hover, 3.0);
            }
            assert!(
                contrast(t.text_dim, t.bg_window) > contrast(t.text_faint, t.bg_window),
                "faint stays weaker than dim"
            );
        }
    }

    #[test]
    fn black_is_darker_than_dark_on_every_ground_and_is_still_a_dark_theme() {
        let (b, d) = (Theme::black(), Theme::dark());
        assert_eq!(b.tokens.bg_window, Color32::BLACK);
        for (black, dark) in [
            (b.tokens.bg_panel, d.tokens.bg_panel),
            (b.tokens.bg_raised, d.tokens.bg_raised),
            (b.tokens.bg_hover, d.tokens.bg_hover),
            (b.tokens.line, d.tokens.line),
            (b.tokens.text, d.tokens.text),
        ] {
            assert!(luminance(black) < luminance(dark), "{black:?} {dark:?}");
        }
        assert!(b.is_dark() && d.is_dark() && !Theme::light().is_dark());
    }

    #[test]
    fn switching_between_the_two_dark_themes_repaints_the_context() {
        // both are egui's dark theme underneath, so a switch must still replace the colours
        let ctx = Context::default();
        for kind in [ThemeKind::Dark, ThemeKind::Black, ThemeKind::Dark] {
            let th = Theme::of(kind);
            th.apply(&ctx);
            assert_eq!(current(&ctx).kind, kind);
            assert_eq!(ctx.global_style().visuals.panel_fill, th.tokens.bg_window);
        }
    }

    #[test]
    fn contrast_arithmetic() {
        assert!((contrast(Color32::BLACK, Color32::WHITE) - 21.0).abs() < 0.01);
        assert_eq!(composite(Color32::WHITE, 0, Color32::BLACK), Color32::BLACK);
        assert_eq!(composite(Color32::WHITE, 255, Color32::BLACK), Color32::WHITE);
    }

    #[test]
    fn auto_scale_steps_with_the_window_and_does_not_flicker() {
        let p = |w, h, prev| auto_percent(egui::vec2(w, h), prev);
        assert_eq!(p(480.0, 480.0, None), 100);
        assert_eq!(p(1920.0, 1080.0, None), 100);
        assert_eq!(p(2200.0, 1200.0, None), 125);
        assert_eq!(p(3440.0, 1440.0, None), 125, "wide but not tall enough for 150");
        assert_eq!(p(3840.0, 2160.0, None), 150);
        // just under a threshold: kept when coming from above, not granted when coming from below
        assert_eq!(p(2150.0, 1180.0, Some(125)), 125);
        assert_eq!(p(2150.0, 1180.0, Some(100)), 100);
        assert_eq!(p(2150.0, 1180.0, Some(150)), 125);
        assert_eq!(p(2000.0, 1100.0, Some(125)), 100);
        assert_eq!(p(3300.0, 1850.0, Some(150)), 150);
        assert_eq!(p(3300.0, 1850.0, Some(100)), 125);
        assert_eq!(p(10.0, 10.0, Some(200)), 100, "never under 100 %");
    }

    #[test]
    fn a_fixed_percentage_never_holds_the_automatic_scale() {
        for prev in [110, 130, 140, 175, 200] {
            for (w, h) in [(2150.0, 1180.0), (3300.0, 1850.0)] {
                let got = auto_percent(egui::vec2(w, h), Some(prev));
                assert_eq!(got, auto_percent(egui::vec2(w, h), None), "{prev} at {w}x{h}");
                assert!([100, 125, 150].contains(&got));
            }
        }
    }

    #[test]
    fn a_small_window_limits_an_enlargement() {
        let small = egui::vec2(480.0, 480.0);
        for (asked, drawn) in [(75, 75), (100, 100), (125, 125), (150, 150), (175, 150), (200, 150), (300, 150)] {
            assert_eq!(limit_percent(asked, small), drawn, "{asked}");
        }
        assert_eq!(limit_percent(200, egui::vec2(1280.0, 800.0)), 200);
        assert_eq!(limit_percent(200, egui::vec2(200.0, 200.0)), 100, "never cut below 100 %");
    }

    #[test]
    fn scale_parses_steps_and_clamps() {
        assert_eq!(UiScale::parse("auto"), Some(UiScale::Auto));
        assert_eq!(UiScale::parse("150%"), Some(UiScale::Percent(150)));
        for bad in ["", "49", "301", "-5", "1.5", "big"] {
            assert_eq!(UiScale::parse(bad), None, "{bad}");
        }
        assert_eq!(UiScale::Percent(1000).sanitized(), UiScale::Percent(300));
        assert_eq!(scale_step(100, true), 110);
        assert_eq!(scale_step(100, false), 90);
        assert_eq!(scale_step(200, true), 200);
        assert_eq!(scale_step(75, false), 75);
        assert_eq!(scale_step(130, true), 150);
        assert_eq!(scale_step(60, false), 60);
        assert_eq!(scale_step(260, true), 260);
    }

    #[test]
    fn theme_preference_resolves() {
        assert_eq!(ThemePreference::System.resolve(None), ThemeKind::Dark);
        assert_eq!(ThemePreference::System.resolve(Some(ThemeKind::Light)), ThemeKind::Light);
        assert_eq!(ThemePreference::Dark.resolve(Some(ThemeKind::Light)), ThemeKind::Dark);
        assert_eq!(ThemePreference::parse("System"), Some(ThemePreference::System));
        assert_eq!(ThemePreference::parse("neon"), None);
        assert_eq!(ThemePreference::Black.resolve(Some(ThemeKind::Light)), ThemeKind::Black);
        for name in ["black", "Darker"] {
            assert_eq!(ThemePreference::parse(name), Some(ThemePreference::Black), "{name}");
        }
        for desktop in [None, Some(ThemeKind::Dark), Some(ThemeKind::Light)] {
            assert_ne!(ThemePreference::System.resolve(desktop), ThemeKind::Black);
        }
        assert_eq!(ThemePreference::default(), ThemePreference::Dark);
    }

    #[test]
    fn hsl_round_trip_is_close() {
        for c in [hex(0x6aa9f0), hex(0xf0a92e), hex(0x07131f), hex(0xffffff)] {
            let (h, s, l) = to_hsl(c);
            let back = from_hsl(h, s, l);
            assert!((i32::from(back.r()) - i32::from(c.r())).abs() <= 1);
            assert!((i32::from(back.g()) - i32::from(c.g())).abs() <= 1);
            assert!((i32::from(back.b()) - i32::from(c.b())).abs() <= 1);
        }
    }
}
