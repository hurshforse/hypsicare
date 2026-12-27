//! Quality settings and the five benchmark presets (concept sections 7 and 9).

use super::coat::DensityPreset;
use super::mesh::MeshQuality;
use serde::{Deserialize, Serialize};

/// Fur simulation level.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SimMode {
    /// Static rest pose.
    Off,
    /// Guard hairs simulated, underfur static.
    Guard,
    /// Guard hairs simulated, underfur follows its nearest guards.
    Full,
}

/// Planar reflection content.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ReflectionMode {
    /// No reflection.
    Off,
    /// Body, antlers, hooves and eyes only.
    Body,
    /// Everything including the guard barbs (the underfur lies on its vanes and would not show in the blur).
    BodyAndFur,
}

/// Which lights cast shadows and at which resolution.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ShadowSettings {
    /// Shadow map edge in texels.
    pub resolution: u32,
    /// `false`: key light only; `true`: key and both rim lights.
    pub key_and_rims: bool,
}

/// Lighting detail: shadow filter width and strand lobes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum LightingQuality {
    /// Single shadow tap, R lobe only.
    Basic,
    /// Bilinear shadow filter, R and TRT lobes.
    Standard,
    /// 4x4 tent shadow filter, R and TRT lobes.
    High,
}

/// Everything that determines one Hypsi Bench picture and its workload.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct QualitySettings {
    /// Render width in pixels.
    pub width: u32,
    /// Render height in pixels.
    pub height: u32,
    /// Strand density preset.
    pub density: DensityPreset,
    /// Multiplier on the preset's strand count (1.0 in every real benchmark; tests and stills reduce it).
    pub strand_scale: f32,
    /// Fur simulation.
    pub sim: SimMode,
    /// Shadow maps.
    pub shadows: ShadowSettings,
    /// Planar reflection.
    pub reflection: ReflectionMode,
    /// Requested MSAA sample count (1, 2, 4 or 8), clamped to what the device supports.
    pub msaa: u32,
    /// Lighting detail.
    pub lighting: LightingQuality,
    /// CPU meshing quality of the animal.
    pub mesh: MeshQuality,
}

/// The five fixed benchmark presets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum BenchPreset {
    /// 1280x720, Low strands, 1800 frames.
    Calf,
    /// 1920x1080, Medium strands, 1800 frames.
    Yearling,
    /// 2560x1440, High strands, 3600 frames.
    Bull,
    /// 3840x2160, Ultra strands, 3600 frames.
    Monarch,
    /// 7680x4320, Extreme strands, 3600 frames.
    Colossus,
}

impl BenchPreset {
    /// All presets, lightest first.
    pub const ALL: [Self; 5] = [Self::Calf, Self::Yearling, Self::Bull, Self::Monarch, Self::Colossus];

    /// Display name.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Calf => "720p",
            Self::Yearling => "1080p",
            Self::Bull => "1440p",
            Self::Monarch => "4K",
            Self::Colossus => "8K",
        }
    }

    /// Frames rendered by a benchmark run (one revolution is 3600 frames).
    #[must_use]
    pub fn frames(self) -> u32 {
        match self {
            Self::Calf | Self::Yearling => 1800,
            Self::Bull | Self::Monarch | Self::Colossus => 3600,
        }
    }

    /// The preset's settings: the concept's table, and 8K beyond it.
    #[must_use]
    pub fn settings(self) -> QualitySettings {
        let (w, h, density, sim, shadows, reflection, msaa) = match self {
            Self::Calf => (
                1280,
                720,
                DensityPreset::Low,
                SimMode::Guard,
                ShadowSettings { resolution: 1024, key_and_rims: false },
                ReflectionMode::Off,
                2,
            ),
            Self::Yearling => (
                1920,
                1080,
                DensityPreset::Medium,
                SimMode::Guard,
                ShadowSettings { resolution: 2048, key_and_rims: false },
                ReflectionMode::Body,
                4,
            ),
            Self::Bull => (
                2560,
                1440,
                DensityPreset::High,
                SimMode::Full,
                ShadowSettings { resolution: 2048, key_and_rims: true },
                ReflectionMode::BodyAndFur,
                4,
            ),
            Self::Monarch => (
                3840,
                2160,
                DensityPreset::Ultra,
                SimMode::Full,
                ShadowSettings { resolution: 4096, key_and_rims: true },
                ReflectionMode::BodyAndFur,
                8,
            ),
            // MSAA x4, not 4K's x8: at this size the targets alone would take 3.3 GiB.
            Self::Colossus => (
                7680,
                4320,
                DensityPreset::Extreme,
                SimMode::Full,
                ShadowSettings { resolution: 4096, key_and_rims: true },
                ReflectionMode::BodyAndFur,
                4,
            ),
        };
        QualitySettings {
            width: w,
            height: h,
            density,
            strand_scale: 1.0,
            sim,
            shadows,
            reflection,
            msaa,
            lighting: if matches!(self, Self::Calf) { LightingQuality::Basic } else { LightingQuality::High },
            mesh: match self {
                Self::Calf => MeshQuality::Low,
                Self::Yearling => MeshQuality::Medium,
                Self::Bull => MeshQuality::High,
                Self::Monarch | Self::Colossus => MeshQuality::Ultra,
            },
        }
    }
}

impl QualitySettings {
    /// A small configuration for tests: 320x180, few strands, small shadow map, 4x MSAA.
    #[must_use]
    pub fn tiny_test() -> Self {
        Self {
            width: 320,
            height: 180,
            density: DensityPreset::Low,
            strand_scale: 0.04,
            sim: SimMode::Guard,
            shadows: ShadowSettings { resolution: 512, key_and_rims: true },
            reflection: ReflectionMode::BodyAndFur,
            msaa: 4,
            lighting: LightingQuality::Standard,
            mesh: MeshQuality::Low,
        }
    }

    /// Total strands after applying `strand_scale` (never fewer than 64).
    #[must_use]
    pub fn total_strands(&self) -> u64 {
        ((self.density.strands() as f64 * f64::from(self.strand_scale)) as u64).max(64)
    }
}

/// Estimated GPU memory of a renderer for these settings, in bytes, split by purpose. Documented in
/// `docs/SHADERS.md`; the test suite checks that 16 M strands stay under 3 GiB.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryBudget {
    /// Strand root records (64 B each).
    pub roots: u64,
    /// Simulated guide hair state (positions, previous positions, displacements).
    pub guides: u64,
    /// Shadow maps.
    pub shadows: u64,
    /// Multisampled colour + depth, resolve and output targets.
    pub targets: u64,
    /// Reflection target.
    pub reflection: u64,
    /// Meshes (estimate).
    pub meshes: u64,
}

impl MemoryBudget {
    /// Sum of all parts.
    #[must_use]
    pub fn total(&self) -> u64 {
        self.roots + self.guides + self.shadows + self.targets + self.reflection + self.meshes
    }
}

/// Computes the [`MemoryBudget`] of `s` (with `msaa` already clamped by the caller if desired).
#[must_use]
pub fn memory_budget(s: &QualitySettings) -> MemoryBudget {
    let strands = s.total_strands();
    let guard = (strands / 4).max(1);
    let guides = (guard / 8).clamp(guard.min(64), 262_144);
    let segs = u64::from(s.density.segments());
    let px = u64::from(s.width) * u64::from(s.height);
    let msaa = u64::from(s.msaa.max(1));
    let layers = if s.shadows.key_and_rims { 3 } else { 1 };
    let sh = u64::from(s.shadows.resolution);
    MemoryBudget {
        roots: strands * 64,
        guides: if s.sim == SimMode::Off { 0 } else { guides * (segs + 1) * 16 * 3 + guides * 64 },
        shadows: layers * sh * sh * 4,
        targets: px * msaa * (8 + 4) + px * 8 + px * 4,
        reflection: if s.reflection == ReflectionMode::Off { 0 } else { px / 4 * (8 + 4) },
        meshes: 64 * 1024 * 1024,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn presets_match_the_concept_table() {
        let c = BenchPreset::Calf.settings();
        assert_eq!((c.width, c.height, c.density, c.sim, c.msaa), (1280, 720, DensityPreset::Low, SimMode::Guard, 2));
        assert_eq!(c.shadows, ShadowSettings { resolution: 1024, key_and_rims: false });
        assert_eq!(c.reflection, ReflectionMode::Off);
        assert_eq!(BenchPreset::Calf.frames(), 1800);
        let y = BenchPreset::Yearling.settings();
        assert_eq!((y.width, y.height, y.density, y.msaa), (1920, 1080, DensityPreset::Medium, 4));
        assert_eq!(y.reflection, ReflectionMode::Body);
        assert_eq!(y.shadows.resolution, 2048);
        let b = BenchPreset::Bull.settings();
        assert_eq!((b.width, b.height, b.density, b.sim, b.msaa), (2560, 1440, DensityPreset::High, SimMode::Full, 4));
        assert_eq!(b.reflection, ReflectionMode::BodyAndFur);
        assert!(b.shadows.key_and_rims);
        assert_eq!(BenchPreset::Bull.frames(), 3600);
        let m = BenchPreset::Monarch.settings();
        assert_eq!((m.width, m.height, m.density, m.msaa), (3840, 2160, DensityPreset::Ultra, 8));
        assert_eq!(m.shadows, ShadowSettings { resolution: 4096, key_and_rims: true });
        assert_eq!(BenchPreset::Monarch.frames(), 3600);
        let k = BenchPreset::Colossus.settings();
        assert_eq!(
            (k.width, k.height, k.density, k.sim, k.msaa),
            (7680, 4320, DensityPreset::Extreme, SimMode::Full, 4)
        );
        assert_eq!(k.shadows, ShadowSettings { resolution: 4096, key_and_rims: true });
        assert_eq!((k.reflection, k.lighting), (ReflectionMode::BodyAndFur, LightingQuality::High));
        assert_eq!(k.mesh, MeshQuality::Ultra);
        assert_eq!(BenchPreset::Colossus.frames(), 3600);
    }

    #[test]
    fn density_presets_match_the_concept_table() {
        let t = [
            (DensityPreset::Low, 150_000, 4),
            (DensityPreset::Medium, 600_000, 6),
            (DensityPreset::High, 2_000_000, 8),
            (DensityPreset::Ultra, 6_000_000, 8),
            (DensityPreset::Extreme, 16_000_000, 12),
        ];
        for (d, n, s) in t {
            assert_eq!((d.strands(), d.segments()), (n, s));
        }
    }

    #[test]
    fn sixteen_million_strands_fit_in_three_gib() {
        let mut s = BenchPreset::Monarch.settings();
        s.density = DensityPreset::Extreme;
        let b = memory_budget(&s);
        assert!(b.total() < 3 * 1024 * 1024 * 1024, "{b:?} = {} MiB", b.total() / (1024 * 1024));
        assert_eq!(b.roots, 16_000_000 * 64);
    }
}
