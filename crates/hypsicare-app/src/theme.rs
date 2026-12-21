//! Theme tokens (`docs/UI_DESIGN.md` section 2) and their application to egui.
//!
//! Two complete themes exist: dark "Night plumage" (default) and light "Eggshell". Every colour a view
//! draws must come from [`Tokens`] or [`SeriesColors`]; nothing else hard-codes a colour. The hex values
//! are checked against the design document by a test, so a drift between code and document fails the build.
//!
//! Switching the theme at runtime is [`Theme::apply`] on the egui context; the selected kind is part of
//! the persisted settings.

use egui::{Color32, Context, CornerRadius, FontFamily, FontId, Stroke, TextStyle, Visuals};
use serde::{Deserialize, Serialize};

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
pub const MIN_WINDOW: (f32, f32) = (1100.0, 700.0);
/// The text style used for section headings.
pub const SECTION_STYLE: &str = "Section";

const THEME_MEMORY_ID: &str = "hypsicare-active-theme";

/// The theme most recently applied to `ctx` with [`Theme::apply`] (dark if none was applied yet).
#[must_use]
pub fn current(ctx: &Context) -> Theme {
    ctx.data(|d| d.get_temp::<Theme>(egui::Id::unique(THEME_MEMORY_ID))).unwrap_or_default()
}

/// The text style for section headings, see [`SIZE_SECTION`].
#[must_use]
pub fn section_style() -> TextStyle {
    TextStyle::Name(SECTION_STYLE.into())
}

/// Which of the two themes is active. Persisted in `config.toml` as `dark` / `light`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum ThemeKind {
    /// "Night plumage", the default.
    #[default]
    Dark,
    /// "Eggshell".
    Light,
}

impl ThemeKind {
    /// Both kinds, dark first.
    pub const ALL: [ThemeKind; 2] = [ThemeKind::Dark, ThemeKind::Light];

    /// Human name of the theme.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Dark => "Night plumage (dark)",
            Self::Light => "Eggshell (light)",
        }
    }

    /// The other theme.
    #[must_use]
    pub fn toggled(self) -> Self {
        match self {
            Self::Dark => Self::Light,
            Self::Light => Self::Dark,
        }
    }

    /// Parses `dark` / `light` (case-insensitive).
    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "dark" => Some(Self::Dark),
            "light" => Some(Self::Light),
            _ => None,
        }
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

/// Series colours; the same hue in both themes, only the lightness differs.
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

fn light_series() -> SeriesColors {
    let a = |c| adjust_lightness(c, LIGHT_SERIES_LIGHTNESS_DELTA);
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
                text: hex(0xf1ecdd),
                text_dim: hex(0xa3b4b8),
                text_faint: hex(0x6b808c),
                accent: hex(0xf0a92e),
                accent_2: hex(0x3fb58a),
                ok: hex(0x5fc98b),
                warn: hex(0xf08c3a),
                crit: hex(0xef5b5b),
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
                text: hex(0x0f2233),
                text_dim: hex(0x465a68),
                text_faint: hex(0x7b8a92),
                accent: hex(0xa86a05),
                accent_2: hex(0x16795a),
                ok: hex(0x1e8a4f),
                warn: hex(0xb85a08),
                crit: hex(0xc22f2f),
                info: hex(0x2563b8),
            },
            series: light_series(),
        }
    }

    /// The theme of a kind.
    #[must_use]
    pub fn of(kind: ThemeKind) -> Self {
        match kind {
            ThemeKind::Dark => Self::dark(),
            ThemeKind::Light => Self::light(),
        }
    }

    /// The colour for a series kind.
    #[must_use]
    pub fn series_color(&self, kind: SeriesKind) -> Color32 {
        self.series.get(kind)
    }

    /// `true` for the dark theme.
    #[must_use]
    pub fn is_dark(&self) -> bool {
        self.kind == ThemeKind::Dark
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
        style.spacing.button_padding = egui::vec2(2.0 * SPACE, SPACE);
        style.spacing.window_margin = egui::Margin::same(CARD_PADDING as i8);
        style.spacing.interact_size.y = 22.0;

        let mut v = if self.is_dark() { Visuals::dark() } else { Visuals::light() };
        let r = CornerRadius::same(CARD_RADIUS);
        v.panel_fill = t.bg_window;
        v.window_fill = t.bg_panel;
        v.window_stroke = Stroke::new(1.0, t.line);
        v.window_corner_radius = r;
        v.menu_corner_radius = r;
        v.window_shadow = egui::Shadow::NONE;
        v.popup_shadow = egui::Shadow::NONE;
        v.extreme_bg_color = t.bg_raised;
        v.faint_bg_color = Self::alpha(t.bg_raised, 120);
        v.override_text_color = Some(t.text);
        v.hyperlink_color = t.accent_2;
        v.warn_fg_color = t.warn;
        v.error_fg_color = t.crit;
        v.selection.bg_fill = Self::alpha(t.accent, 70);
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
        v.widgets.inactive.bg_stroke = Stroke::new(1.0, t.line);
        v.widgets.inactive.fg_stroke = Stroke::new(1.0, t.text);
        v.widgets.hovered.bg_fill = t.bg_hover;
        v.widgets.hovered.weak_bg_fill = t.bg_hover;
        v.widgets.hovered.bg_stroke = Stroke::new(1.0, t.accent);
        v.widgets.hovered.fg_stroke = Stroke::new(1.5, t.text);
        v.widgets.active.bg_fill = t.bg_hover;
        v.widgets.active.weak_bg_fill = t.bg_hover;
        v.widgets.active.bg_stroke = Stroke::new(1.0, t.accent);
        v.widgets.active.fg_stroke = Stroke::new(2.0, t.text);
        v.widgets.open.bg_fill = t.bg_hover;
        v.widgets.open.weak_bg_fill = t.bg_hover;
        v.widgets.open.bg_stroke = Stroke::new(1.0, t.line);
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

    /// Parses the token table of section 2 into (token, dark, light).
    fn token_rows() -> Vec<(String, Color32, Color32)> {
        let sec = DOC.split("## 2. Theme tokens").nth(1).expect("section 2");
        let sec = sec.split("\n## 3.").next().expect("section 2 end");
        sec.lines()
            .filter(|l| l.starts_with("| `"))
            .map(|l| {
                let cells: Vec<&str> = l.split('|').map(str::trim).collect();
                (cells[1].trim_matches('`').to_string(), parse_hex(cells[2]), parse_hex(cells[3]))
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
        assert_eq!(rows.len(), 14, "the design document lists 14 tokens");
        for (name, dark, light) in rows {
            assert_eq!(token_of(&Theme::dark().tokens, &name), dark, "dark {name}");
            assert_eq!(token_of(&Theme::light().tokens, &name), light, "light {name}");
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
        assert_eq!(MIN_WINDOW, (1100.0, 700.0));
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
