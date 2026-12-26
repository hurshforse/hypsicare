//! The settings the Hypsi Bench view edits: presets, the individual quality controls, the run mode and the
//! estimate of video memory the choice needs.

use hypsicare_gpu::bench::{BenchConfig, LoadTransitions, StressConfig};
use hypsicare_gpu::moose::coat::DensityPreset;
use hypsicare_gpu::moose::mesh::MeshQuality;
use hypsicare_gpu::moose::settings::{
    BenchPreset, LightingQuality, QualitySettings, ReflectionMode, ShadowSettings, SimMode, memory_budget,
};

/// What the preset buttons select.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PresetChoice {
    /// One of the four fixed presets of the concept's table.
    Preset(BenchPreset),
    /// Individually chosen settings.
    Custom,
}

impl PresetChoice {
    /// The five buttons, in order.
    pub const ALL: [Self; 5] = [
        Self::Preset(BenchPreset::Calf),
        Self::Preset(BenchPreset::Yearling),
        Self::Preset(BenchPreset::Bull),
        Self::Preset(BenchPreset::Monarch),
        Self::Custom,
    ];

    /// Button label.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Preset(p) => p.name(),
            Self::Custom => "Custom",
        }
    }
}

/// What a run does.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Mode {
    /// A fixed number of frames, timed to GPU completion, then the integrity pass.
    Benchmark,
    /// The scene loops until stopped, optionally alternating full load and idle.
    Stress,
    /// Only the short integrity pass: one frame rendered twice and compared bit for bit.
    Integrity,
}

impl Mode {
    /// The mode switch, in order.
    pub const ALL: [Self; 3] = [Self::Benchmark, Self::Stress, Self::Integrity];

    /// Switch label.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Benchmark => "Benchmark",
            Self::Stress => "Stress",
            Self::Integrity => "Integrity pass",
        }
    }

    /// One sentence under the switch.
    #[must_use]
    pub fn explanation(self) -> &'static str {
        match self {
            Self::Benchmark => {
                "Renders a fixed number of frames offscreen at the preset resolution and reports FPS and frame-time lows."
            }
            Self::Stress => {
                "Loops the scene until you press Stop, for at most 1 hour, and stops itself if the GPU reaches 90 \u{b0}C. For checking stability, temperatures and power states."
            }
            Self::Integrity => {
                "Renders one small frame twice and compares the pictures bit for bit. A difference is a suspected, not verified, GPU or memory fault."
            }
        }
    }
}

/// Selectable render resolutions.
pub const RESOLUTIONS: [(u32, u32); 4] = [(1280, 720), (1920, 1080), (2560, 1440), (3840, 2160)];

/// Selectable shadow setups.
pub const SHADOWS: [ShadowSettings; 5] = [
    ShadowSettings { resolution: 1024, key_and_rims: false },
    ShadowSettings { resolution: 2048, key_and_rims: false },
    ShadowSettings { resolution: 4096, key_and_rims: false },
    ShadowSettings { resolution: 2048, key_and_rims: true },
    ShadowSettings { resolution: 4096, key_and_rims: true },
];

/// Selectable strand densities (`Extreme` is available only here, never in a preset).
pub const DENSITIES: [DensityPreset; 5] =
    [DensityPreset::Low, DensityPreset::Medium, DensityPreset::High, DensityPreset::Ultra, DensityPreset::Extreme];

/// Selectable MSAA sample counts.
pub const MSAA: [u32; 4] = [1, 2, 4, 8];

/// Range of the frame count of a custom benchmark.
pub const FRAMES_RANGE: std::ops::RangeInclusive<u32> = 300..=36_000;

/// Text of a shadow choice, for example `Key light 2048 px`.
#[must_use]
pub fn shadow_name(s: ShadowSettings) -> String {
    format!("{} {} px", if s.key_and_rims { "Key + rims" } else { "Key light" }, s.resolution)
}

/// A number with its thousands marked: `36,000`.
#[must_use]
pub fn grouped(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// An estimated amount of memory, no more exact than an estimate is: `250 MiB`, `1.3 GiB`.
#[must_use]
pub fn rough_bytes(bytes: u64) -> String {
    let tens = (bytes as f64 / (10.0 * 1_048_576.0)).round() as u64;
    match tens {
        1..100 => format!("{} MiB", tens * 10),
        _ => crate::units::format_bytes(bytes as f64),
    }
}

/// Text of a reflection choice.
#[must_use]
pub fn reflection_name(r: ReflectionMode) -> &'static str {
    match r {
        ReflectionMode::Off => "Off",
        ReflectionMode::Body => "Body only",
        ReflectionMode::BodyAndFur => "Body + barbs",
    }
}

/// Text of a simulation choice.
#[must_use]
pub fn sim_name(s: SimMode) -> &'static str {
    match s {
        SimMode::Off => "Off",
        SimMode::Guard => "Outer barbs",
        SimMode::Full => "Full",
    }
}

/// Text of a lighting choice.
#[must_use]
pub fn lighting_name(l: LightingQuality) -> &'static str {
    match l {
        LightingQuality::Basic => "Basic",
        LightingQuality::Standard => "Standard",
        LightingQuality::High => "High",
    }
}

/// Text of a resolution.
#[must_use]
pub fn resolution_name(w: u32, h: u32) -> String {
    format!("{w}\u{d7}{h}")
}

/// Everything the settings column edits.
#[derive(Debug, Clone, PartialEq)]
pub struct UiSettings {
    /// Which preset button is lit.
    pub preset: PresetChoice,
    /// The scene quality.
    pub quality: QualitySettings,
    /// Frames of a benchmark run.
    pub frames: u32,
    /// What a run does.
    pub mode: Mode,
    /// Stress mode: alternate full load and idle.
    pub transitions: bool,
    /// Stress mode: seconds of full load per cycle.
    pub load_seconds: f64,
    /// Stress mode: seconds of idle per cycle.
    pub idle_seconds: f64,
}

impl Default for UiSettings {
    fn default() -> Self {
        Self::from_preset(BenchPreset::Yearling)
    }
}

impl UiSettings {
    /// Settings of `p`, benchmark mode.
    #[must_use]
    pub fn from_preset(p: BenchPreset) -> Self {
        Self {
            preset: PresetChoice::Preset(p),
            quality: p.settings(),
            frames: p.frames(),
            mode: Mode::Benchmark,
            transitions: false,
            load_seconds: 20.0,
            idle_seconds: 10.0,
        }
    }

    /// Loads a preset button. `Custom` keeps the current values.
    pub fn choose(&mut self, c: PresetChoice) {
        match c {
            PresetChoice::Preset(p) => {
                self.quality = p.settings();
                self.frames = p.frames();
                self.preset = c;
            }
            PresetChoice::Custom => self.preset = PresetChoice::Custom,
        }
    }

    /// The preset the values equal exactly, if any.
    #[must_use]
    pub fn matching_preset(&self) -> Option<BenchPreset> {
        BenchPreset::ALL.into_iter().find(|p| p.settings() == self.quality && p.frames() == self.frames)
    }

    /// Call after an individual control changed: the buttons follow the values (a hand-made copy of a preset
    /// lights that preset, anything else is `Custom`).
    pub fn changed(&mut self) {
        self.preset = self.matching_preset().map_or(PresetChoice::Custom, PresetChoice::Preset);
    }

    /// The preset this run is reported under (`None` for custom settings).
    #[must_use]
    pub fn reported_preset(&self) -> Option<BenchPreset> {
        match self.preset {
            PresetChoice::Preset(p) => Some(p),
            PresetChoice::Custom => None,
        }
    }

    /// The name of the test as it appears in the top-bar chip and in Results.
    #[must_use]
    pub fn test_name(&self) -> String {
        let p = self.reported_preset().map_or("Custom", BenchPreset::name);
        match self.mode {
            Mode::Benchmark => format!("Hypsi Bench: {p}"),
            Mode::Stress => format!("Hypsi Bench stress: {p}"),
            Mode::Integrity => "Hypsi Bench integrity pass".to_string(),
        }
    }

    /// The transitions of a stress run, if switched on.
    #[must_use]
    pub fn load_transitions(&self) -> Option<LoadTransitions> {
        (self.mode == Mode::Stress && self.transitions)
            .then_some(LoadTransitions { load_seconds: self.load_seconds, idle_seconds: self.idle_seconds })
    }

    /// The configuration handed to `hypsicare-gpu`.
    #[must_use]
    pub fn to_config(&self, gen_threads: usize) -> BenchConfig {
        let mut c = BenchConfig::preset(self.reported_preset().unwrap_or(BenchPreset::Calf));
        c.preset = self.reported_preset();
        c.settings = self.quality;
        c.frames = self.frames;
        c.gen_threads = gen_threads.max(1);
        match self.mode {
            Mode::Benchmark | Mode::Integrity => {
                c.stress = None;
                c.integrity_pass = true;
            }
            Mode::Stress => {
                c.stress = Some(StressConfig { transitions: self.load_transitions() });
                c.integrity_pass = false;
            }
        }
        c
    }

    /// Estimated video memory of this choice in bytes (an integrity pass uses its own small frame).
    #[must_use]
    pub fn vram_estimate(&self) -> u64 {
        match self.mode {
            Mode::Integrity => memory_budget(&hypsicare_gpu::bench::integrity_settings(MeshQuality::High)).total(),
            _ => memory_budget(&self.quality).total(),
        }
    }

    /// One line describing the render, for the confirmation and the result card.
    #[must_use]
    pub fn summary(&self) -> String {
        let q = &self.quality;
        let parts = [
            resolution_name(q.width, q.height),
            format!("{} strand density", q.density.name().to_lowercase()),
            match q.sim {
                SimMode::Off => "no simulation",
                SimMode::Guard => "outer barbs simulated",
                SimMode::Full => "all barbs simulated",
            }
            .to_string(),
            format!(
                "{} shadows of {} px",
                if q.shadows.key_and_rims { "key and rim light" } else { "key light" },
                q.shadows.resolution
            ),
            match q.reflection {
                ReflectionMode::Off => "no reflections",
                ReflectionMode::Body => "body reflections",
                ReflectionMode::BodyAndFur => "body and barb reflections",
            }
            .to_string(),
            format!("{} lighting", lighting_name(q.lighting).to_lowercase()),
            format!("MSAA \u{d7}{}", q.msaa),
        ];
        // commas, not dots: this wraps, and a line must not start with a dot
        parts.join(", ")
    }
}

/// How the VRAM estimate compares with the adapter's memory.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum VramFit {
    /// The total is not known; nothing can be said.
    Unknown,
    /// The estimate fits with room to spare.
    Fits {
        /// Estimate divided by the total.
        ratio: f64,
    },
    /// Fits, but more than 85 % of the memory is needed.
    Tight {
        /// Estimate divided by the total.
        ratio: f64,
    },
    /// The estimate is larger than the adapter's memory.
    Exceeds {
        /// Estimate divided by the total.
        ratio: f64,
    },
}

/// Compares `estimate` with `total` bytes (`None` when the total is unavailable: never compared with 0).
#[must_use]
pub fn vram_fit(estimate: u64, total: Option<f64>) -> VramFit {
    match total {
        Some(t) if t.is_finite() && t > 0.0 => {
            let ratio = estimate as f64 / t;
            if ratio > 1.0 {
                VramFit::Exceeds { ratio }
            } else if ratio > 0.85 {
                VramFit::Tight { ratio }
            } else {
                VramFit::Fits { ratio }
            }
        }
        _ => VramFit::Unknown,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The texts that name the stress limits must match the limits the run really gets.
    #[test]
    fn the_stress_texts_name_the_hour_cap_and_the_temperature_limit() {
        assert_eq!(hypsicare_gpu::bench::DEFAULT_STRESS_MAX_DURATION.as_secs(), 3600);
        assert!((hypsicare_gpu::bench::DEFAULT_TEMP_LIMIT_C - 90.0).abs() < f64::EPSILON);
        let t = Mode::Stress.explanation();
        assert!(t.contains("at most 1 hour") && t.contains("90 \u{b0}C"), "{t}");
        assert!(!t.contains("until you press Stop,") || t.contains("at most"), "{t}");
    }

    #[test]
    fn presets_load_their_values_and_the_buttons_follow_edits() {
        let mut s = UiSettings::default();
        s.choose(PresetChoice::Preset(BenchPreset::Bull));
        assert_eq!(s.quality.width, 2560);
        assert_eq!(s.frames, 3600);
        s.quality.msaa = 8;
        s.changed();
        assert_eq!(s.preset, PresetChoice::Custom);
        assert_eq!(s.test_name(), "Hypsi Bench: Custom");
        s.quality.msaa = 4;
        s.changed();
        assert_eq!(s.preset, PresetChoice::Preset(BenchPreset::Bull), "an edit back to the preset lights it again");
    }

    #[test]
    fn the_config_follows_the_mode() {
        let mut s = UiSettings::from_preset(BenchPreset::Calf);
        let c = s.to_config(2);
        assert!(c.stress.is_none() && c.integrity_pass);
        assert_eq!(c.preset, Some(BenchPreset::Calf));
        s.mode = Mode::Stress;
        s.transitions = true;
        let c = s.to_config(2);
        assert!(!c.integrity_pass);
        assert_eq!(c.stress.and_then(|x| x.transitions).map(|t| t.load_seconds), Some(20.0));
        assert_eq!(s.test_name(), "Hypsi Bench stress: 720p");
        assert!(c.validate().is_ok());
    }

    #[test]
    fn the_vram_comparison_never_uses_a_missing_total() {
        assert_eq!(vram_fit(1 << 30, None), VramFit::Unknown);
        assert_eq!(vram_fit(1 << 30, Some(0.0)), VramFit::Unknown);
        assert_eq!(vram_fit(1 << 30, Some(f64::NAN)), VramFit::Unknown);
        assert!(matches!(vram_fit(1 << 30, Some(8.0 * 1073741824.0)), VramFit::Fits { .. }));
        assert!(matches!(vram_fit(7 << 30, Some(8.0 * 1073741824.0)), VramFit::Tight { .. }));
        assert!(matches!(vram_fit(9 << 30, Some(8.0 * 1073741824.0)), VramFit::Exceeds { .. }));
    }

    #[test]
    fn every_choice_validates() {
        for r in RESOLUTIONS {
            for m in MSAA {
                let mut s = UiSettings::default();
                s.quality.width = r.0;
                s.quality.height = r.1;
                s.quality.msaa = m;
                assert!(s.to_config(1).validate().is_ok());
            }
        }
        assert!(UiSettings::default().vram_estimate() > 0);
    }

    #[test]
    fn numbers_read_as_text() {
        for (n, text) in [(0, "0"), (999, "999"), (1800, "1,800"), (600_000, "600,000"), (1_234_567, "1,234,567")] {
            assert_eq!(grouped(n), text);
        }
        let mib = 1_048_576;
        for (bytes, text) in [(248 * mib, "250 MiB"), (12 * mib, "10 MiB"), (3 * mib, "3.0 MiB")] {
            assert_eq!(rough_bytes(bytes), text);
        }
        assert_eq!(rough_bytes(1300 * mib), "1.3 GiB");
        assert_eq!(rough_bytes(998 * mib), "998.0 MiB");
        let text = UiSettings::default().summary();
        assert!(text.contains("strand density") && text.contains("key light shadows of"), "{text}");
    }
}
